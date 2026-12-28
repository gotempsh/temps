// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The commands behind [`ServiceOperation`], and running one in a managed
//! service's container.
//!
//! [`service_operation_command`] is the only place that turns an operation
//! into a command line. A worker's agent calls it for what the control plane
//! asks of it (through [`crate::node_runtime::ProvidersNodeRuntime`]) and
//! the control plane calls it for containers on its own host, so both run the
//! same command. The worker does not trust the sender to have validated
//! anything: every parameter is checked here, against what the program that
//! reads it would do with it (ADR-135 §5).

use temps_providers_postgres::cluster_membership::{drop_node_command, MonitorDrop};
use temps_providers_postgres::postgres::project_login::{
    cluster_start_guard_installer, project_login_identity_command, project_login_read_command,
    project_login_write_command, ProjectLoginAccess,
};
use temps_providers_postgres::postgres::project_login_handover::{
    end_membership_sql, handover_sql, release_sql, settle_sql,
};
use temps_providers_postgres::postgres::project_login_preview::{
    database_preview_sql, server_preview_sql,
};
use temps_providers_postgres::postgres_cluster_tls::{
    served_certificate_command, server_tls_apply_command, ClusterServerCertificate,
    CLUSTER_TLS_CERT_ENV, CLUSTER_TLS_KEY_ENV,
};
use temps_service_protocol::operation::{BackupTools, ClusterAuthStep, SwitchoverToken};
use temps_service_protocol::{ServiceOperation, ServiceOperationCommand, ServiceOperationRefusal};

use super::archive_key::WALG_ENV_PATH;
use super::cluster_backup::{build_walg_env, write_walg_env_script, WALG_ENV_VAR};
use super::restored_databases::inventory_command;
use crate::externalsvc::postgres_cluster::{
    AuthUpgradeStep, ClusterAuthSecrets, PostgresClusterService,
};
use crate::externalsvc::postgres_cluster_walg_backup::CLUSTER_PGDATA;
use crate::externalsvc::postgres_switchover::fence::{
    catch_up_script, fence_script, lift_standby_fence_script, restore_if_fenced_script,
    unfence_script, FenceToken,
};
use crate::externalsvc::postgres_walg_backup::ownership_repair_command;
use crate::externalsvc::tcp_probe::{connect_probe_script, probe_env, CONNECT_PROBE_TIMEOUT_SECS};
use crate::externalsvc::worker_data::s3_credentials;
use crate::remote_service_client::RemoteServiceClient;
use crate::services::{ExternalServiceError, ExternalServiceManager};

/// Shell test that exits 0 only if every MariaDB physical PITR tool resolves.
/// `mariadb-binlog` and `mysqlbinlog` are the same tool (symlink); either
/// counts, as do `mariadb-backup` and `mariabackup`.
pub const MARIADB_PITR_TOOLS_PROBE: &str = "command -v wal-g >/dev/null 2>&1; w=$?; \
     command -v mariadb-backup >/dev/null 2>&1 || command -v mariabackup >/dev/null 2>&1; \
     a=$?; \
     command -v mariadb-binlog >/dev/null 2>&1 || command -v mysqlbinlog >/dev/null 2>&1; \
     b=$?; \
     [ $w -eq 0 ] && [ $a -eq 0 ] && [ $b -eq 0 ]";

/// Longest text parameter accepted: room for a temporary S3 session token,
/// and all of an operation's within the 128 KiB Linux passes in one argument.
const MAX_TEXT_BYTES: usize = 16 * 1024;
/// Longest statement passed to `psql -c`: the longest argument Linux takes,
/// 128 KiB with its closing NUL.
const MAX_STATEMENT_BYTES: usize = 128 * 1024 - 1;
/// Longest PEM accepted: a certificate chain or a private key.
const MAX_PEM_BYTES: usize = 64 * 1024;
const PROJECT_DATABASE_RULE: &str = "must be a project database name: lowercase letters, digits \
     and '_', not starting with a digit, up to 63 characters";

/// The checks on one operation's parameters. A refusal names the parameter
/// and the rule, never the value.
struct Check(&'static str);

type Checked = Result<(), ServiceOperationRefusal>;

impl Check {
    fn rule(&self, holds: bool, parameter: &'static str, rule: impl Into<String>) -> Checked {
        if holds {
            return Ok(());
        }
        Err(self.invalid(parameter, rule))
    }

    fn invalid(&self, parameter: &'static str, rule: impl Into<String>) -> ServiceOperationRefusal {
        ServiceOperationRefusal::InvalidParameter {
            operation: self.0,
            parameter,
            rule: rule.into(),
        }
    }

    /// The id of a Temps login, which its role name is made from.
    fn login(
        &self,
        parameter: &'static str,
        value: &str,
    ) -> Result<uuid::Uuid, ServiceOperationRefusal> {
        uuid::Uuid::parse_str(value).map_err(|_| self.invalid(parameter, "must be a UUID"))
    }

    /// Text that reaches its program as one whole argument or environment
    /// value, so nothing in it is interpreted. Only a NUL would end it early.
    fn text(&self, parameter: &'static str, value: &str) -> Checked {
        self.rule(!value.contains('\0'), parameter, "must not contain a NUL")?;
        self.rule(
            value.len() <= MAX_TEXT_BYTES,
            parameter,
            format!("must not exceed {MAX_TEXT_BYTES} bytes"),
        )
    }

    /// A database for `psql -d`, which reads anything holding an `=` or
    /// starting as a connection URI as a whole connection string: it could
    /// send the password to another server, or name local files to read.
    fn psql_database(&self, parameter: &'static str, value: &str) -> Checked {
        self.text(parameter, value)?;
        self.rule(
            !value.contains('=')
                && !value.starts_with("postgres://")
                && !value.starts_with("postgresql://"),
            parameter,
            "must be a database name, not a connection string",
        )
    }

    /// A host the connection probe passes to `/dev/tcp/<host>/<port>` or
    /// `nc`: a `/` would open a file instead, a leading `-` is an option.
    fn host(&self, parameter: &'static str, value: &str) -> Checked {
        self.rule(
            (1..=255).contains(&value.len())
                && !value.starts_with('-')
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)),
            parameter,
            "must be a host name or an IP address",
        )
    }

    fn port(&self, parameter: &'static str, value: u16) -> Checked {
        self.rule(value != 0, parameter, "must not be 0")
    }

    /// A pg_auto_failover node name: the member's container name.
    fn node_name(&self, parameter: &'static str, value: &str) -> Checked {
        self.rule(
            value.len() <= 255
                && value.starts_with(|c: char| c.is_ascii_alphanumeric())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            parameter,
            "must start with a letter or a digit and hold only letters, digits, '.', '_' and '-'",
        )
    }

    /// An infrastructure password as Temps generates them. The scripts write
    /// it into `.pgpass`, pg_autoctl's configuration and SQL.
    fn cluster_secret(&self, parameter: &'static str, value: &str) -> Checked {
        self.rule(
            (1..=256).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric()),
            parameter,
            "must hold only letters and digits",
        )
    }

    fn pem(&self, parameter: &'static str, value: &str, label: &str) -> Checked {
        self.rule(
            value.len() <= MAX_PEM_BYTES,
            parameter,
            format!("must not exceed {MAX_PEM_BYTES} bytes"),
        )?;
        let first_line = value.lines().next().unwrap_or_default();
        self.rule(
            value.is_ascii()
                && !value.contains('\0')
                && first_line.starts_with("-----BEGIN ")
                && first_line.ends_with(&format!("{label}-----")),
            parameter,
            format!("must be a PEM {}", label.to_ascii_lowercase()),
        )
    }

    /// `<system identifier>` or `<system identifier>:<start time>`.
    fn server_identity(&self, parameter: &'static str, value: &str) -> Checked {
        let number =
            |part: &str| (1..=20).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit());
        let holds = match value.split_once(':') {
            Some((system, started)) => number(system) && number(started),
            None => number(value),
        };
        self.rule(holds, parameter, "must be a PostgreSQL server identity")
    }
}

/// The service administrator an operation runs psql as, checked.
struct Admin<'a> {
    check: &'a Check,
    user: &'a str,
    password: &'a str,
    port: u16,
}

impl Check {
    fn admin<'a>(
        &'a self,
        user: &'a str,
        password: &'a str,
        port: u16,
    ) -> Result<Admin<'a>, ServiceOperationRefusal> {
        self.text("admin_user", user)?;
        self.text("admin_password", password)?;
        self.port("port", port)?;
        Ok(Admin {
            check: self,
            user,
            password,
            port,
        })
    }

    /// `sql` fits the one argument psql gets it in; `parameter` is what makes
    /// it long.
    fn statement(&self, parameter: &'static str, sql: &str) -> Checked {
        self.rule(
            sql.len() <= MAX_STATEMENT_BYTES,
            parameter,
            format!("must not make a statement longer than {MAX_STATEMENT_BYTES} bytes"),
        )
    }
}

impl Admin<'_> {
    /// `sql`, whose length `parameter` decides, in `database`.
    fn read(
        &self,
        database: &str,
        parameter: &'static str,
        sql: &str,
    ) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
        self.check.statement(parameter, sql)?;
        let (argv, environment) =
            project_login_read_command(self.user, self.password, self.port, database, sql);
        Ok(command(argv, environment, Some("postgres")))
    }

    /// `sql` in `database`, which it was built for: building it fails only
    /// for a name Temps gives no project database.
    fn write(
        &self,
        database: &str,
        sql: temps_providers_core::externalsvc::error::Result<String>,
    ) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
        let sql = sql.map_err(|_| self.check.invalid("database", PROJECT_DATABASE_RULE))?;
        let (argv, environment) =
            project_login_write_command(self.user, self.password, self.port, database, &sql);
        Ok(command(argv, environment, Some("postgres")))
    }

    fn preview_server(
        &self,
        databases: &[String],
    ) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
        // Any name a server can hold, so not the stricter rule of a database
        // Temps creates.
        for name in databases {
            self.check.text("databases", name)?;
        }
        let names: Vec<&str> = databases.iter().map(String::as_str).collect();
        self.read("postgres", "databases", &server_preview_sql(&names))
    }

    fn preview_database(
        &self,
        database: &str,
        owner: &str,
    ) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
        self.check.psql_database("database", database)?;
        self.check.text("owner", owner)?;
        self.read(database, "owner", &database_preview_sql(owner))
    }

    fn release(
        &self,
        database: &str,
        previous_login: &str,
        still_members: &[String],
    ) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
        let previous = self.check.login("previous_login", previous_login)?;
        let members = still_members
            .iter()
            .map(|login| self.check.login("still_members", login))
            .collect::<Result<Vec<_>, _>>()?;
        let sql = release_sql(database, previous, &members);
        if let Ok(sql) = &sql {
            self.check.statement("still_members", sql)?;
        }
        self.write(database, sql)
    }

    fn install_access(
        &self,
        login_id: &str,
        databases: &[String],
        server_identity: &str,
    ) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
        self.check
            .server_identity("server_identity", server_identity)?;
        let login_id = self.check.login("login_id", login_id)?;
        // The role and the pg_hba.conf rules are made here from the login and
        // its databases; the sender never supplies a rule.
        let access = ProjectLoginAccess::new(login_id, databases.iter().map(String::as_str))
            .map_err(|_| self.check.invalid("databases", PROJECT_DATABASE_RULE))?;
        let (argv, mut environment) = access.install_command(self.user, self.password, self.port);
        environment.insert("TEMPS_KEEP_PROJECT_HBA".into(), "1".into());
        environment.insert(
            "TEMPS_PROJECT_POSTGRES_IDENTITY".into(),
            server_identity.to_string(),
        );
        Ok(command(argv, environment, Some("postgres")))
    }
}

fn command(
    command: Vec<String>,
    environment: impl IntoIterator<Item = (String, String)>,
    user: Option<&'static str>,
) -> ServiceOperationCommand {
    // Sorted, so one operation always builds one command.
    let mut environment: Vec<(String, String)> = environment.into_iter().collect();
    environment.sort();
    ServiceOperationCommand {
        command,
        environment,
        user,
    }
}

/// `script` through `sh -c`.
fn shell(script: String, user: Option<&'static str>) -> ServiceOperationCommand {
    command(vec!["sh".into(), "-c".into(), script], [], user)
}

fn strings<const N: usize>(words: [&str; N]) -> Vec<String> {
    words.map(str::to_string).to_vec()
}

impl From<FenceToken> for SwitchoverToken {
    fn from(token: FenceToken) -> Self {
        Self {
            process: token.process,
            issued: token.issued,
        }
    }
}

impl From<SwitchoverToken> for FenceToken {
    fn from(token: SwitchoverToken) -> Self {
        Self {
            process: token.process,
            issued: token.issued,
        }
    }
}

/// The wire name of `step`.
pub(super) fn auth_step(step: AuthUpgradeStep) -> ClusterAuthStep {
    match step {
        AuthUpgradeStep::MonitorPrepare => ClusterAuthStep::MonitorPrepare,
        AuthUpgradeStep::NodePrepare => ClusterAuthStep::NodePrepare,
        AuthUpgradeStep::NodeEnforce => ClusterAuthStep::NodeEnforce,
        AuthUpgradeStep::MonitorEnforce => ClusterAuthStep::MonitorEnforce,
    }
}

fn auth_upgrade_step(step: ClusterAuthStep) -> AuthUpgradeStep {
    match step {
        ClusterAuthStep::MonitorPrepare => AuthUpgradeStep::MonitorPrepare,
        ClusterAuthStep::NodePrepare => AuthUpgradeStep::NodePrepare,
        ClusterAuthStep::NodeEnforce => AuthUpgradeStep::NodeEnforce,
        ClusterAuthStep::MonitorEnforce => AuthUpgradeStep::MonitorEnforce,
    }
}

/// The command for `operation`, or why its parameters are refused. Nothing
/// runs here.
pub fn service_operation_command(
    operation: &ServiceOperation,
) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
    let check = Check(operation.name());
    Ok(match operation {
        ServiceOperation::CheckBackupTools { tools } => match tools {
            BackupTools::WalG => command(strings(["which", "wal-g"]), [], None),
            BackupTools::MariadbPitr => shell(MARIADB_PITR_TOOLS_PROBE.to_string(), None),
        },
        ServiceOperation::CheckS3Reach { host, port } => {
            check.host("host", host)?;
            check.port("port", *port)?;
            command(
                vec![
                    "sh".into(),
                    "-c".into(),
                    connect_probe_script(CONNECT_PROBE_TIMEOUT_SECS),
                ],
                probe_env(host, *port).iter().filter_map(|line| {
                    let (key, value) = line.split_once('=')?;
                    Some((key.to_string(), value.to_string()))
                }),
                None,
            )
        }
        ServiceOperation::ListPostgresDatabases {
            username,
            password,
            database,
            over_tcp,
        } => {
            check.text("username", username)?;
            check.text("password", password)?;
            check.psql_database("database", database)?;
            command(
                inventory_command(username, database, *over_tcp),
                (!password.is_empty()).then(|| ("PGPASSWORD".to_string(), password.clone())),
                None,
            )
        }
        ServiceOperation::DropClusterNode { node_name, force } => {
            check.node_name("node_name", node_name)?;
            let mode = if *force {
                MonitorDrop::Force
            } else {
                MonitorDrop::Graceful
            };
            command(drop_node_command(node_name, mode), [], Some("postgres"))
        }
        ServiceOperation::UpgradeClusterAuth {
            step,
            autoctl_node_password,
            replication_password,
        } => {
            check.cluster_secret("autoctl_node_password", autoctl_node_password)?;
            check.cluster_secret("replication_password", replication_password)?;
            let auth = ClusterAuthSecrets {
                autoctl_node_password: autoctl_node_password.clone(),
                replication_password: replication_password.clone(),
            };
            command(
                PostgresClusterService::auth_upgrade_command(auth_upgrade_step(*step)),
                auth.env(),
                None,
            )
        }
        ServiceOperation::RepairClusterSuperuser {
            username,
            password,
            database,
        } => {
            check.text("username", username)?;
            check.text("password", password)?;
            check.text("database", database)?;
            command(
                PostgresClusterService::superuser_repair_command(),
                PostgresClusterService::superuser_repair_env(username, password, database),
                None,
            )
        }
        ServiceOperation::WriteWalgSettings {
            destination,
            walg_prefix,
        } => {
            check.rule(
                walg_prefix.starts_with("s3://"),
                "walg_prefix",
                "must be an s3:// location",
            )?;
            for (parameter, value) in [
                ("walg_prefix", walg_prefix.as_str()),
                ("destination.region", &destination.region),
                ("destination.access_key_id", &destination.access_key_id),
                (
                    "destination.secret_access_key",
                    &destination.secret_access_key,
                ),
            ] {
                check.text(parameter, value)?;
            }
            for (parameter, value) in [
                ("destination.endpoint", &destination.endpoint),
                ("destination.session_token", &destination.session_token),
            ] {
                check.text(parameter, value.as_deref().unwrap_or_default())?;
            }
            let credentials = s3_credentials(destination);
            // `build_walg_env` quotes every value for the shell that sources
            // the file and refuses a line break, so no value can end its own
            // line or the quoting.
            let lines = build_walg_env(&credentials, walg_prefix, credentials.endpoint.as_deref())
                .map_err(|reason| ServiceOperationRefusal::InvalidParameter {
                    operation: operation.name(),
                    parameter: "destination",
                    rule: format!("is not usable: {reason}"),
                })?;
            // As postgres, whose home directory it is: the archiver and the
            // backups read the file as that user, and a lock file of root
            // would shut them out. The contents go in the environment, which
            // keeps the credentials off the command line.
            command(
                strings(["sh", "-c", &write_walg_env_script(WALG_ENV_PATH)]),
                [(WALG_ENV_VAR.to_string(), lines.join("\n"))],
                Some("postgres"),
            )
        }
        ServiceOperation::PushClusterBaseBackup {} => shell(
            // The same settings file `archive_command` sources, so backups
            // and WAL go to one repository.
            ". /var/lib/postgresql/walg.env && wal-g backup-push /var/lib/postgresql/pgdata"
                .to_string(),
            Some("postgres"),
        ),
        ServiceOperation::EnableClusterWalArchiving {
            username,
            password,
            database,
        } => {
            check.text("username", username)?;
            check.text("password", password)?;
            check.psql_database("database", database)?;
            command(
                enable_archiving_command(username, database),
                // Not on the command line, where `ps` would show it.
                [("PGPASSWORD".to_string(), password.clone())],
                Some("postgres"),
            )
        }
        ServiceOperation::ReadServedCertificate {} => {
            command(served_certificate_command(), [], None)
        }
        ServiceOperation::UseManagedCertificate {
            certificate_pem,
            private_key_pem,
        } => {
            check.pem("certificate_pem", certificate_pem, "CERTIFICATE")?;
            check.pem("private_key_pem", private_key_pem, "PRIVATE KEY")?;
            command(
                server_tls_apply_command(ClusterServerCertificate::Managed),
                [
                    (CLUSTER_TLS_CERT_ENV.to_string(), certificate_pem.clone()),
                    (CLUSTER_TLS_KEY_ENV.to_string(), private_key_pem.clone()),
                ],
                None,
            )
        }
        ServiceOperation::UseSelfSignedCertificate {} => command(
            server_tls_apply_command(ClusterServerCertificate::SelfSigned),
            [],
            None,
        ),
        ServiceOperation::ReadPostgresIdentity {
            admin_user,
            admin_password,
            port,
        } => {
            check.text("admin_user", admin_user)?;
            check.text("admin_password", admin_password)?;
            check.port("port", *port)?;
            let (argv, environment) =
                project_login_identity_command(admin_user, admin_password, *port);
            command(argv, environment, Some("postgres"))
        }
        ServiceOperation::InstallProjectLoginGuard {} => {
            shell(cluster_start_guard_installer(), Some("0"))
        }
        ServiceOperation::InstallProjectLoginAccess {
            login_id,
            databases,
            admin_user,
            admin_password,
            port,
            server_identity,
        } => check
            .admin(admin_user, admin_password, *port)?
            .install_access(login_id, databases, server_identity)?,
        ServiceOperation::PreviewProjectLoginServer {
            databases,
            admin_user,
            admin_password,
            port,
        } => check
            .admin(admin_user, admin_password, *port)?
            .preview_server(databases)?,
        ServiceOperation::PreviewProjectLoginDatabase {
            database,
            owner,
            admin_user,
            admin_password,
            port,
        } => check
            .admin(admin_user, admin_password, *port)?
            .preview_database(database, owner)?,
        ServiceOperation::HandOverLoginDatabase {
            database,
            previous_login,
            next_login,
            admin_user,
            admin_password,
            port,
        } => {
            let previous = check.login("previous_login", previous_login)?;
            let next = check.login("next_login", next_login)?;
            check
                .admin(admin_user, admin_password, *port)?
                .write(database, handover_sql(database, previous, next))?
        }
        ServiceOperation::SettleLoginHandover {
            database,
            previous_login,
            next_login,
            admin_user,
            admin_password,
            port,
        } => {
            let previous = check.login("previous_login", previous_login)?;
            let next = check.login("next_login", next_login)?;
            check
                .admin(admin_user, admin_password, *port)?
                .write(database, settle_sql(database, previous, next))?
        }
        ServiceOperation::ReleaseLoginDatabase {
            database,
            previous_login,
            still_members,
            admin_user,
            admin_password,
            port,
        } => check.admin(admin_user, admin_password, *port)?.release(
            database,
            previous_login,
            still_members,
        )?,
        ServiceOperation::EndLoginMembership {
            previous_login,
            next_login,
            admin_user,
            admin_password,
            port,
        } => {
            let previous = check.login("previous_login", previous_login)?;
            let next = check.login("next_login", next_login)?;
            check
                .admin(admin_user, admin_password, *port)?
                .write("postgres", Ok(end_membership_sql(previous, next)))?
        }
        ServiceOperation::FencePrimary { token } => {
            shell(fence_script((*token).into()), Some("postgres"))
        }
        ServiceOperation::LiftPrimaryFence { token } => {
            shell(unfence_script((*token).into()), Some("postgres"))
        }
        ServiceOperation::RestoreFencedPrimary { token } => {
            shell(restore_if_fenced_script((*token).into()), Some("postgres"))
        }
        ServiceOperation::LiftStandbyFence { token } => {
            shell(lift_standby_fence_script((*token).into()), Some("postgres"))
        }
        ServiceOperation::CheckStandbyCatchUp {
            standby_node_id,
            fence_lsn,
        } => shell(
            catch_up_script(*standby_node_id, *fence_lsn),
            Some("postgres"),
        ),
        // As root: only root can give back what root owns.
        ServiceOperation::RepairDataOwnership {} => {
            shell(ownership_repair_command(CLUSTER_PGDATA), Some("root"))
        }
    })
}

/// Point `archive_command` at WAL-G, with the settings file
/// [`ServiceOperation::WriteWalgSettings`] writes. `archive_mode` takes effect
/// only at the next server restart: pg_auto_failover tolerates one, and until
/// then WAL stays on the member.
fn enable_archiving_command(username: &str, database: &str) -> Vec<String> {
    strings([
        "psql",
        "-U",
        username,
        "-d",
        database,
        "-c",
        "ALTER SYSTEM SET archive_command = '. /var/lib/postgresql/walg.env && wal-g wal-push %p'",
        "-c",
        "ALTER SYSTEM SET archive_mode = 'on'",
        "-c",
        "ALTER SYSTEM SET wal_level = 'replica'",
        "-c",
        "SELECT pg_reload_conf()",
    ])
}

/// The command of `operation`, built for a worker's container too: parameters
/// its agent would refuse are not sent.
fn built_operation(
    container: &str,
    operation: &ServiceOperation,
) -> Result<ServiceOperationCommand, ExternalServiceError> {
    service_operation_command(operation).map_err(|source| {
        ExternalServiceError::InvalidServiceOperation {
            container: container.to_string(),
            source,
        }
    })
}

/// What the exit code of [`ServiceOperation::CheckBackupTools`] says. `None`:
/// nothing, a signal ended it (128 and up) or Docker has no code for it (-1).
fn tools_installed(exit_code: i64) -> Option<bool> {
    match exit_code {
        0 => Some(true),
        1..=127 => Some(false),
        _ => None,
    }
}

/// What the PostgreSQL write guard runs in a cluster member. Its own type, so
/// that nothing else can reach an older agent's free-form exec route:
/// [`RemoteServiceClient::run_write_guard_step`](crate::remote_service_client::RemoteServiceClient::run_write_guard_step).
#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteGuardStep {
    /// Stop a member the monitor is demoting from taking writes.
    Fence(SwitchoverToken),
    /// Lift a fence left on the settled primary.
    Restore(SwitchoverToken),
}

impl WriteGuardStep {
    pub(crate) fn operation(self) -> ServiceOperation {
        match self {
            Self::Fence(token) => ServiceOperation::FencePrimary { token },
            Self::Restore(token) => ServiceOperation::RestoreFencedPrimary { token },
        }
    }
}

impl ExternalServiceManager {
    /// Run a step of the write guard in `container`, on this host or by the
    /// agent of worker `node_id`, an older one included.
    pub(super) async fn run_write_guard_step(
        &self,
        node_id: Option<i32>,
        container: &str,
        step: WriteGuardStep,
    ) -> Result<(i64, String, String), ExternalServiceError> {
        let Some(node_id) = node_id else {
            return self
                .run_service_operation(None, container, &step.operation())
                .await;
        };
        let result = self
            .get_remote_client(node_id)
            .await?
            .run_write_guard_step(container, step)
            .await?;
        Ok((result.exit_code, result.stdout, result.stderr))
    }

    /// Run `operation` in `container`, on this host or, for a container on
    /// worker `node_id`, by that node's agent, which builds the command
    /// itself. Returns the exit code, stdout and stderr.
    pub(super) async fn run_service_operation(
        &self,
        node_id: Option<i32>,
        container: &str,
        operation: &ServiceOperation,
    ) -> Result<(i64, String, String), ExternalServiceError> {
        let built = built_operation(container, operation)?;
        let worker = match node_id {
            Some(node_id) => Some(self.get_remote_client(node_id).await?),
            None => None,
        };
        self.run_built_operation(worker.as_ref(), container, operation, built)
            .await
    }

    /// [`Self::run_service_operation`] in the very container that has the name
    /// `container_name` now, by Docker's ID of it: a request that is held up on
    /// its way never reaches one that takes the name meanwhile. `confirm` is
    /// awaited between the look-up and the request, which its error stops.
    pub(super) async fn run_operation_in_the_container_found(
        &self,
        node_id: Option<i32>,
        container_name: &str,
        operation: &ServiceOperation,
        confirm: impl std::future::Future<Output = Result<(), ExternalServiceError>>,
    ) -> Result<(i64, String, String), ExternalServiceError> {
        let built = built_operation(container_name, operation)?;
        let (worker, container_id) = match node_id {
            Some(node_id) => {
                let worker = self.get_remote_client(node_id).await?;
                let id = worker.container_id_for(container_name, operation).await?;
                (Some(worker), id)
            }
            None => (None, self.local_container_id(container_name).await?),
        };
        confirm.await?;
        self.run_built_operation(worker.as_ref(), &container_id, operation, built)
            .await
    }

    /// Run `operation`, whose command here is `built`, in `container` by the
    /// agent of `worker`, or on this host.
    async fn run_built_operation(
        &self,
        worker: Option<&RemoteServiceClient>,
        container: &str,
        operation: &ServiceOperation,
        built: ServiceOperationCommand,
    ) -> Result<(i64, String, String), ExternalServiceError> {
        let Some(worker) = worker else {
            let environment = built.environment_lines();
            let environment = (!environment.is_empty())
                .then(|| environment.iter().map(String::as_str).collect::<Vec<_>>());
            return self
                .exec_in_local_container_with_env(
                    container,
                    &built.command,
                    built.user,
                    environment,
                )
                .await;
        };
        let result = worker.run_service_operation(container, operation).await?;
        Ok((result.exit_code, result.stdout, result.stderr))
    }

    /// Whether the image of `container` on worker `node_id` bundles `tools`,
    /// asked of that node's agent. `Ok(false)` only when the check itself said
    /// so: one that was killed, as when the container stops, found nothing out.
    pub async fn worker_has_backup_tools(
        &self,
        node_id: i32,
        container: &str,
        tools: BackupTools,
    ) -> Result<bool, ExternalServiceError> {
        let (exit_code, _, _) = self
            .run_service_operation(
                Some(node_id),
                container,
                &ServiceOperation::CheckBackupTools { tools },
            )
            .await?;
        tools_installed(exit_code).ok_or_else(|| ExternalServiceError::InternalError {
            reason: format!(
                "The backup tool check in '{container}' on node {node_id} was stopped before it \
                 finished (exit code {exit_code})"
            ),
        })
    }
}

#[cfg(test)]
mod tests;
