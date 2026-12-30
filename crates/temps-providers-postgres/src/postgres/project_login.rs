// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Admission policy for the login a project uses on a managed PostgreSQL
//! service. Database grants are additive in PostgreSQL. A role inherits
//! PUBLIC's CONNECT even when it has no explicit per-database grant.

use super::{restored_login::login_secret, EngineError, PostgresService, Result};
use crate::externalsvc::ServiceConfig;
use bollard::Docker;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use temps_providers_core::externalsvc::exec_util::run_exec_as;
use tokio_postgres::Client;
use uuid::Uuid;

const INSTALL_HBA: &str = concat!(
    include_str!("replay_lock.sh"),
    "\n",
    include_str!("project_login_hba_guard.sh"),
    "\n",
    include_str!("project_login_hba.sh")
);
pub(super) const ADOPT_DATABASE_OBJECTS: &str = include_str!("project_login_adopt.sql");
pub(super) const COPY_DEFAULT_GRANTS: &str = include_str!("project_login_default_grants.sql");
pub(super) const ADOPT_DATABASE_CONNECT: &str = include_str!("project_login_adopt_connect.sql");
pub(super) const ROLE_PREFIX: &str = "temps_project_";
const GUARD_ROLE: &str = "temps_project_login_guard";
const STANDALONE_PORT: u16 = 5432;
/// Opens the file the replay of a dump locks for as long as it runs, as file
/// descriptor 8. A restart of the container ends the replay and with it the lock.
const OPEN_REPLAY_LOCK: &str = include_str!("replay_lock.sh");
/// Run a command under that lock, shared with everything but a replay, after a
/// line with the replays so far. When `TEMPS_PROJECT_REPLAYS` is set, it has to be
/// that line. An image that cannot lock the file runs no replay either.
const WITHOUT_A_REPLAY: &str = concat!(
    include_str!("replay_lock.sh"),
    r#"
if command -v flock >/dev/null && (project_login_open_replay_lock) 2>/dev/null; then
    project_login_open_replay_lock
    if ! flock -s -n 8; then
        echo 'A restore may still be writing into this database, so project logins stay closed until it ended' >&2
        exit 1
    fi
fi
replays=$(project_login_replays_so_far)
if [ "${TEMPS_PROJECT_REPLAYS-$replays}" != "$replays" ]; then
    echo 'Another restore wrote into this database meanwhile, so project logins stay closed until their access is read again' >&2
    exit 1
fi
printf 'replays=%s\n' "$replays"
exec "$@"
"#
);
pub(super) const MIN_PROJECT_LOGIN_MAJOR: u32 = 16;
pub(super) const INITIALIZING_DATABASE_PREFIX: &str = "temps_project_init_";
pub(super) const INSTALL_COMMON_EXTENSIONS: &str = r#"
    DO $temps$
    DECLARE
        extension_name text;
    BEGIN
        PERFORM pg_catalog.set_config('search_path', 'pg_catalog', true);
        FOR extension_name IN
            SELECT name FROM pg_available_extensions
            WHERE name IN ('pgcrypto', 'uuid-ossp', 'pg_trgm', 'vector')
            ORDER BY name
        LOOP
            EXECUTE format('CREATE EXTENSION IF NOT EXISTS %I WITH SCHEMA public', extension_name);
        END LOOP;
    END
    $temps$;
"#;
const SERVER_IDENTITY_SQL: &str = concat!(
    "SELECT system_identifier::text || ':' || ",
    "(EXTRACT(EPOCH FROM pg_catalog.pg_postmaster_start_time()) * 1000000)::bigint::text ",
    "FROM pg_catalog.pg_control_system()"
);

pub fn project_login_identity_command(
    admin_user: &str,
    admin_password: &str,
    port: u16,
) -> (Vec<String>, HashMap<String, String>) {
    (
        vec![
            "env".into(),
            "-u".into(),
            "PGSERVICE".into(),
            "psql".into(),
            "-XwAt".into(),
            "-d".into(),
            "postgres".into(),
            "-c".into(),
            SERVER_IDENTITY_SQL.into(),
        ],
        local_admin_environment(admin_user, admin_password, port),
    )
}

/// A role name as an SQL literal. The name is hexadecimal by construction.
pub(super) fn project_role_literal(login_id: Uuid) -> String {
    format!("'{}'", ProjectLoginAccess::role_name(login_id))
}

/// Run one read-only statement inside the container as the service
/// administrator and print its single value.
pub fn project_login_read_command(
    admin_user: &str,
    admin_password: &str,
    port: u16,
    database: &str,
    statement: &str,
) -> (Vec<String>, HashMap<String, String>) {
    let (command, mut environment) =
        project_login_write_command(admin_user, admin_password, port, database, statement);
    environment.insert(
        "PGOPTIONS".into(),
        "-c statement_timeout=10s -c default_transaction_read_only=on".into(),
    );
    (command, environment)
}

/// Run statements inside the container as the service administrator, as one
/// simple query, which PostgreSQL applies as one transaction.
pub fn project_login_write_command(
    admin_user: &str,
    admin_password: &str,
    port: u16,
    database: &str,
    statement: &str,
) -> (Vec<String>, HashMap<String, String>) {
    (
        vec![
            "env".into(),
            "-u".into(),
            "PGSERVICE".into(),
            "psql".into(),
            "-XwAtq".into(),
            "-v".into(),
            "ON_ERROR_STOP=1".into(),
            "-d".into(),
            database.into(),
            "-c".into(),
            statement.into(),
        ],
        local_admin_environment(admin_user, admin_password, port),
    )
}

fn local_admin_environment(
    admin_user: &str,
    admin_password: &str,
    port: u16,
) -> HashMap<String, String> {
    HashMap::from([
        ("PGUSER".into(), admin_user.into()),
        ("PGPASSWORD".into(), admin_password.into()),
        ("PGPORT".into(), port.to_string()),
        ("PGCONNECT_TIMEOUT".into(), "5".into()),
        ("PGOPTIONS".into(), "-c statement_timeout=10s".into()),
        // These commands address the PostgreSQL server *inside* the
        // container, even when an imported container sets libpq defaults.
        ("PGHOST".into(), String::new()),
        ("PGHOSTADDR".into(), String::new()),
    ])
}

fn exec_environment(environment: HashMap<String, String>) -> Vec<String> {
    environment
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect()
}

/// Install the start guard on a managed HA member without restarting it.
/// The container startup script also runs this before a new member joins.
pub fn cluster_start_guard_installer() -> String {
    format!(
        r#"temps_install_project_login_guard() (
    exec 8>>/tmp/temps-project-guard-install.lock
    flock -w 15 8 || exit 1
    installed=0
    for candidate in /usr/lib/postgresql/*/bin/pg_ctl; do
        [ -x "$candidate" ] || continue
        if [ ! -e "$candidate.temps-project-real" ]; then
            cp -p "$candidate" "$candidate.temps-project-real" || exit 1
        fi
        wrapper=$(mktemp "$candidate.temps-project-tmp.XXXXXX") || exit 1
        cat > "$wrapper" <<'TEMPS_PROJECT_PG_CTL'
#!/bin/sh
{guard}
{body}
TEMPS_PROJECT_PG_CTL
        if cmp -s "$wrapper" "$candidate"; then
            rm -f -- "$wrapper"
        elif ! chmod 755 "$wrapper" || ! mv -f "$wrapper" "$candidate"; then
            rm -f -- "$wrapper"
            exit 1
        fi
        installed=1
    done
    [ "$installed" = 1 ]
)
temps_install_project_login_guard || {{
    echo 'Could not install the project login guard for PostgreSQL startup' >&2
    exit 1
}}
"#,
        guard = include_str!("project_login_hba_guard.sh"),
        body = include_str!("project_login_pg_ctl.sh"),
    )
}

/// The role identifier is allocated by Temps and shared across all the
/// project's databases on this service. Neither slug nor database name
/// identifies the role.
pub struct ProjectLoginAccess {
    login_id: Uuid,
    databases: Vec<String>,
    role: String,
    hba_rules: String,
}

/// The databases each project login owns, and the replays there had been when
/// they were read.
pub(super) struct OwnedDatabases {
    replays: String,
    by_role: HashMap<String, Vec<String>>,
}

/// Interpret the version tag stored for a managed PostgreSQL service.
/// Provisioning also verifies the running server's version before any write.
pub fn project_login_supported_by_tag(tag: &str) -> Option<bool> {
    crate::postgres_upgrade::postgres_major_from_tag(tag)
        .map(|major| major >= MIN_PROJECT_LOGIN_MAJOR)
}

pub struct ProjectLoginServer<'a> {
    pub service: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub admin_user: &'a str,
    pub admin_password: &'a str,
    pub admin_database: &'a str,
}

/// Why no project login may own `database`, when it is one PostgreSQL or Temps
/// administers the server through.
pub fn reserved_database_reason(database: &str, admin_database: &str) -> Option<String> {
    (database == admin_database
        || matches!(database, "postgres" | "template0" | "template1")
        || database.starts_with(INITIALIZING_DATABASE_PREFIX))
    .then(|| format!("Database '{database}' is reserved for PostgreSQL administration"))
}

pub struct PreparedProjectLogin {
    /// Holds the PostgreSQL advisory lock through the HBA updates and login
    /// activation. Dropping the connection releases the lock on every path.
    bootstrap: Client,
    pub access: ProjectLoginAccess,
}

impl PreparedProjectLogin {
    pub async fn enable(self, password: &str) -> Result<()> {
        self.access.enable_login(&self.bootstrap, password).await
    }
}

impl ProjectLoginServer<'_> {
    /// Provision the PostgreSQL role and database on the writer. Each
    /// endpoint must load the resulting rules before enabling the login.
    pub async fn prepare(
        &self,
        database: &str,
        login_id: Uuid,
        adopt_existing: bool,
        expected_identity: &str,
    ) -> Result<PreparedProjectLogin> {
        if let Some(reason) = reserved_database_reason(database, self.admin_database) {
            return Err(EngineError::conflict(self.service, reason));
        }
        let bootstrap = self.connect("postgres").await?;
        let version: i32 = bootstrap
            .query_one("SELECT current_setting('server_version_num')::integer", &[])
            .await
            .and_then(|row| row.try_get(0))
            .map_err(|error| {
                EngineError::failed(
                    self.service,
                    format!("Could not determine the PostgreSQL server version: {error}"),
                )
            })?;
        if version < MIN_PROJECT_LOGIN_MAJOR as i32 * 10_000 {
            return Err(EngineError::conflict(
                self.service,
                "Project logins require PostgreSQL 16 or newer",
            ));
        }
        let identity: String = bootstrap
            .query_one(SERVER_IDENTITY_SQL, &[])
            .await
            .and_then(|row| row.try_get(0))
            .map_err(|error| {
                EngineError::failed(
                    self.service,
                    format!("Could not identify the PostgreSQL deployment endpoint: {error}"),
                )
            })?;
        if identity != expected_identity {
            return Err(EngineError::conflict(
                self.service,
                "The PostgreSQL deployment endpoint did not match the managed container",
            ));
        }
        let layout = bootstrap
            .query_one(
                "SELECT current_setting('data_directory'), current_setting('hba_file')",
                &[],
            )
            .await
            .and_then(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, String>(1)?)))
            .map_err(|error| {
                EngineError::failed(
                    self.service,
                    format!("Could not verify PostgreSQL authentication file layout: {error}"),
                )
            })?;
        if Path::new(&layout.1) != Path::new(&layout.0).join("pg_hba.conf") {
            return Err(EngineError::conflict(
                self.service,
                "Project logins require pg_hba.conf in the managed PostgreSQL data directory",
            ));
        }
        let login = ProjectLoginAccess::new(login_id, [])?;
        bootstrap
            .query_one(
                "SELECT pg_catalog.pg_advisory_lock(pg_catalog.hashtextextended($1, 0))",
                &[&login.role()],
            )
            .await
            .map_err(|error| {
                EngineError::failed(
                    self.service,
                    format!(
                        "Could not lock project login '{}' for deployment: {error}",
                        login.role()
                    ),
                )
            })?;
        login.ensure_role(&bootstrap).await?;
        login
            .prepare_database(self, &bootstrap, database, adopt_existing)
            .await?;
        let databases = bootstrap
            .query(
                // A login keeps a database it is handing over until the
                // containers using it are gone (`project_login_handover`).
                "SELECT datname::text FROM pg_catalog.pg_database WHERE datdba IN ( \
                    SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1 \
                    UNION ALL SELECT m.roleid FROM pg_catalog.pg_auth_members m \
                    JOIN pg_catalog.pg_roles member ON member.oid = m.member \
                    WHERE member.rolname = $1) \
                 AND datallowconn AND NOT datistemplate \
                 AND NOT pg_catalog.starts_with(datname::text, $2)",
                &[&login.role(), &INITIALIZING_DATABASE_PREFIX],
            )
            .await
            .and_then(|rows| {
                rows.into_iter()
                    .map(|row| row.try_get::<_, String>(0))
                    .collect::<std::result::Result<Vec<_>, _>>()
            })
            .map_err(|error| {
                EngineError::failed(
                    self.service,
                    format!(
                        "Could not verify databases owned by project login '{}': {error}",
                        login.role()
                    ),
                )
            })?;
        let access = ProjectLoginAccess::new(login_id, databases.iter().map(String::as_str))?;
        Ok(PreparedProjectLogin { bootstrap, access })
    }

    async fn connect(&self, database: &str) -> Result<Client> {
        let client = crate::query::connect_with_private_tls_ladder(
            self.host,
            self.port,
            self.admin_user,
            self.admin_password,
            database,
        )
        .await
        .map_err(|error| {
            EngineError::connection(
                self.service,
                format!("Could not connect to PostgreSQL database '{database}': {error}"),
            )
        })?;
        client
            .batch_execute("SET lock_timeout = '5s'; SET statement_timeout = '30s'")
            .await
            .map_err(|error| {
                EngineError::failed(
                    self.service,
                    format!(
                        "Could not set a deadline on PostgreSQL database '{database}': {error}"
                    ),
                )
            })?;
        Ok(client)
    }
}

impl PostgresService {
    /// Provision a scoped database on the standalone server and return
    /// credentials only after its admission rules are active.
    pub async fn project_runtime_env_vars(
        &self,
        service_config: ServiceConfig,
        database: &str,
        login_id: Uuid,
        password: &str,
        adopt_existing: bool,
    ) -> Result<HashMap<String, String>> {
        let config = self.get_postgres_config(service_config.clone())?;
        let port = config.port.parse().map_err(|_| {
            EngineError::invalid_input(
                &self.name,
                format!("Invalid PostgreSQL port '{}'", config.port),
            )
        })?;
        let container = self.get_live_container_name(&config);
        let server = ProjectLoginServer {
            service: &self.name,
            host: &config.host,
            port,
            admin_user: &config.username,
            admin_password: &config.password,
            admin_database: &config.database,
        };
        let identity = ProjectLoginAccess::container_identity(
            &self.docker,
            &container,
            &config.username,
            &config.password,
        )
        .await?;
        let prepared = server
            .prepare(database, login_id, adopt_existing, &identity)
            .await?;
        prepared
            .access
            .install(
                &self.docker,
                &container,
                &config.username,
                &config.password,
                STANDALONE_PORT,
                Some(&identity),
            )
            .await?;
        let role = prepared.access.role().to_string();
        prepared.enable(password).await?;

        let mut variables = self.build_runtime_env_vars(service_config, database)?;
        variables.insert("POSTGRES_USER".to_string(), role.clone());
        variables.insert("POSTGRES_PASSWORD".to_string(), password.to_string());
        variables.insert(
            "POSTGRES_URL".to_string(),
            crate::app_connection::single_host_app_url(
                &role,
                password,
                &container,
                i32::from(STANDALONE_PORT),
                database,
            ),
        );
        Ok(variables)
    }
}

impl ProjectLoginAccess {
    pub fn role_name(login_id: Uuid) -> String {
        format!("{ROLE_PREFIX}{}", login_id.simple())
    }

    pub fn new<'a>(login_id: Uuid, databases: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let role = Self::role_name(login_id);
        let databases: BTreeSet<_> = databases.into_iter().collect();
        for database in &databases {
            PostgresService::validate_database_name(database)?;
        }
        let databases: Vec<String> = databases.into_iter().map(str::to_string).collect();
        let database_selector = if databases.is_empty() {
            "all".to_string()
        } else {
            let alternatives = databases.join("|");
            format!("\"/^(?!({alternatives})$)\"")
        };
        let hba_rules = format!(
            "local {database_selector} {role} reject\n\
             host {database_selector} {role} all reject\n\
             local replication {role} reject\n\
             host replication {role} all reject"
        );
        Ok(Self {
            login_id,
            databases,
            role,
            hba_rules,
        })
    }

    pub fn login_id(&self) -> Uuid {
        self.login_id
    }

    /// The databases the login may reach, sorted. With
    /// [`Self::login_id`], everything [`Self::new`] needs to make the same
    /// access again on the node that applies it.
    pub fn databases(&self) -> &[String] {
        &self.databases
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    async fn prepare_database(
        &self,
        server: &ProjectLoginServer<'_>,
        bootstrap: &Client,
        database: &str,
        adopt_existing: bool,
    ) -> Result<()> {
        PostgresService::validate_database_name(database)?;
        let service = server.service;
        let failed = |error: tokio_postgres::Error| {
            EngineError::failed(
                service,
                format!("Could not prepare PostgreSQL database '{database}': {error}"),
            )
        };
        let owner = bootstrap
            .query_opt(super::sandbox::DATABASE_OWNER_QUERY, &[&database])
            .await
            .and_then(|row| row.map(|row| row.try_get::<_, String>(0)).transpose())
            .map_err(failed)?;
        super::sandbox::check_deployment_database(database, owner.as_deref())?;
        match owner {
            Some(owner) if adopt_existing && (owner == server.admin_user || owner == self.role) => {
                let mut admin = server.connect(database).await?;
                return self
                    .adopt_database(&mut admin, database, server.admin_user)
                    .await;
            }
            Some(owner) if owner == self.role => return Ok(()),
            Some(_) => {
                return Err(EngineError::conflict(
                    service,
                    format!("Database '{database}' already exists under a different owner"),
                ));
            }
            None => {}
        }

        // The target name cannot become visible until extensions are ready.
        // A retry can resume a scratch database already owned by this role.
        // It has a reserved name and is excluded from all login rules.
        let token: String = bootstrap
            .query_one(
                "SELECT left(encode(sha256(convert_to($1 || ':' || $2, 'UTF8')), 'hex'), 32)",
                &[&self.role, &database],
            )
            .await
            .and_then(|row| row.try_get(0))
            .map_err(failed)?;
        let staging = format!("{INITIALIZING_DATABASE_PREFIX}{token}");
        let staging_owner = bootstrap
            .query_opt(super::sandbox::DATABASE_OWNER_QUERY, &[&staging])
            .await
            .and_then(|row| row.map(|row| row.try_get::<_, String>(0)).transpose())
            .map_err(failed)?;
        match staging_owner {
            Some(owner) if owner == self.role => {}
            Some(_) => {
                return Err(EngineError::conflict(
                    service,
                    format!(
                        "The initialization database for '{database}' belongs to a different role"
                    ),
                ));
            }
            None => {
                bootstrap
                    .batch_execute(&format!(
                        "CREATE DATABASE \"{staging}\" OWNER \"{}\"",
                        self.role
                    ))
                    .await
                    .map_err(failed)?;
            }
        }
        let outcome = async {
            bootstrap
                .batch_execute(&format!(
                    "REVOKE CONNECT ON DATABASE \"{staging}\" FROM PUBLIC"
                ))
                .await
                .map_err(failed)?;
            let admin = server.connect(&staging).await?;
            Self::install_extensions(&admin, &staging).await?;
            drop(admin);
            bootstrap
                .batch_execute(&format!(
                    "ALTER DATABASE \"{staging}\" RENAME TO \"{database}\""
                ))
                .await
                .map_err(failed)
        }
        .await;
        if outcome.is_err() {
            if let Err(error) = bootstrap
                .batch_execute(&format!(
                    "DROP DATABASE IF EXISTS \"{staging}\" WITH (FORCE)"
                ))
                .await
            {
                tracing::warn!(service, database, staging, %error, "Could not remove the failed PostgreSQL preparation database");
            }
        }
        outcome
    }

    /// Create the role before reserving databases. A role created by a
    /// previous operation continues to work while another database is set up.
    pub async fn ensure_role(&self, admin: &Client) -> Result<()> {
        admin
            .batch_execute(
                "DO $temps$
                 BEGIN
                     PERFORM pg_advisory_xact_lock(hashtext('temps_project_login_guard'));
                     IF NOT EXISTS (
                         SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = 'temps_project_login_guard'
                     ) THEN
                         CREATE ROLE temps_project_login_guard NOLOGIN NOINHERIT NOSUPERUSER
                             NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;
                     END IF;
                     IF EXISTS (
                         SELECT 1 FROM pg_catalog.pg_roles r
                         WHERE rolname = 'temps_project_login_guard'
                           AND (rolcanlogin OR rolsuper OR rolcreaterole OR rolcreatedb
                                OR rolreplication OR rolbypassrls OR EXISTS (
                                    SELECT 1 FROM pg_catalog.pg_auth_members WHERE member = r.oid
                                ))
                     ) THEN
                         RAISE EXCEPTION 'The project login guard role has unexpected privileges';
                     END IF;
                 END
                 $temps$;",
            )
            .await
            .map_err(|error| {
                EngineError::engine_failure(
                    super::sandbox::ENGINE,
                    format!("Could not prepare PostgreSQL project login guard: {error}"),
                )
            })?;
        let role = admin
            .query_opt(
                "SELECT NOT (rolsuper OR rolcreaterole OR rolcreatedb OR rolreplication OR rolbypassrls) \
                    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m \
                                    JOIN pg_catalog.pg_roles parent ON parent.oid = m.roleid \
                                    WHERE m.member = r.oid AND parent.rolname <> $2 \
                                    AND parent.rolname !~ '^temps_project_[0-9a-f]{32}$') \
                 FROM pg_catalog.pg_roles r WHERE rolname = $1",
                &[&self.role, &GUARD_ROLE],
            )
            .await
            .and_then(|row| row.map(|row| row.try_get::<_, bool>(0)).transpose())
            .map_err(|error| {
                EngineError::engine_failure(
                    super::sandbox::ENGINE,
                    format!("Could not inspect project login '{}': {error}", self.role),
                )
            })?;
        match role {
            Some(true) => Ok(()),
            Some(false) => Err(EngineError::conflict(
                super::sandbox::ENGINE,
                format!("Project login '{}' has unexpected role grants", self.role),
            )),
            None => admin
                .batch_execute(&format!(
                    "CREATE ROLE \"{}\" NOLOGIN INHERIT NOSUPERUSER NOCREATEDB \
                     NOCREATEROLE NOREPLICATION NOBYPASSRLS",
                    self.role
                ))
                .await
                .map_err(|error| {
                    EngineError::engine_failure(
                        super::sandbox::ENGINE,
                        format!("Could not create project login '{}': {error}", self.role),
                    )
                }),
        }
    }

    /// Enable login only after the access rules have been loaded on every
    /// member. Set the same password on retry, including after a restore.
    pub async fn enable_login(&self, admin: &Client, password: &str) -> Result<()> {
        let verifier = login_secret(password)
            .ok()
            .filter(|secret| {
                secret.starts_with("SCRAM-SHA-256$")
                    && secret
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-:$+/=".contains(&byte))
            })
            .ok_or_else(|| {
                EngineError::engine_failure(
                    super::sandbox::ENGINE,
                    format!(
                        "Could not generate the SCRAM verifier for project login '{}'",
                        self.role
                    ),
                )
            })?;
        // Never propagate complete SQL errors from a password statement.
        admin
            .batch_execute(&format!(
                "GRANT {GUARD_ROLE} TO \"{0}\"; ALTER ROLE \"{0}\" LOGIN INHERIT PASSWORD '{verifier}'",
                self.role
            ))
            .await
            .map_err(|_| {
                EngineError::engine_failure(
                    super::sandbox::ENGINE,
                    format!("Could not enable project login '{}'", self.role),
                )
            })
    }

    /// The caller connects as the administrator to a fresh database before
    /// allowing the project login to connect to it. Do not retry on a live
    /// project database where application roles can already create objects.
    pub async fn install_extensions(admin: &Client, database: &str) -> Result<()> {
        // PostgreSQL uses the extension name "vector" for pgvector. Images
        // can omit individual extension control files.
        admin
            .batch_execute(INSTALL_COMMON_EXTENSIONS)
            .await
            .map_err(|error| {
                EngineError::engine_failure(
                    super::sandbox::ENGINE,
                    format!(
                        "Could not install common extensions in database '{database}': {error}"
                    ),
                )
            })
    }

    /// Transfer the application's existing objects. The caller must be on the
    /// verified database itself and have established ownership of the database
    /// through the control plane. All the DDL commits or rolls back together.
    pub async fn adopt_database(
        &self,
        admin: &mut Client,
        database: &str,
        previous_owner: &str,
    ) -> Result<()> {
        PostgresService::validate_database_name(database)?;
        let failed = |error: tokio_postgres::Error| {
            EngineError::engine_failure(
                super::sandbox::ENGINE,
                format!("Could not transfer objects in database '{database}': {error}"),
            )
        };
        let transaction = admin.transaction().await.map_err(failed)?;
        transaction
            .batch_execute(
                "SET LOCAL search_path = pg_catalog;
                 SET LOCAL lock_timeout = '2s';
                 SET LOCAL statement_timeout = '10s'",
            )
            .await
            .map_err(failed)?;
        let current_owner = transaction
            .query_opt(
                "SELECT pg_catalog.pg_get_userbyid(datdba)::text
                 FROM pg_catalog.pg_database WHERE datname = $1 AND datname = current_database()
                    AND NOT datistemplate",
                &[&database],
            )
            .await
            .and_then(|row| row.map(|row| row.try_get::<_, String>(0)).transpose())
            .map_err(failed)?;
        super::sandbox::check_deployment_database(database, current_owner.as_deref())?;
        if matches!(database, "postgres" | "template0" | "template1")
            || !current_owner
                .as_deref()
                .is_some_and(|owner| owner == previous_owner || owner == self.role)
        {
            return Err(EngineError::conflict(
                super::sandbox::ENGINE,
                format!("Database '{database}' cannot be transferred from '{previous_owner}'"),
            ));
        }
        let objects = transaction
            .query(ADOPT_DATABASE_OBJECTS, &[&previous_owner, &self.role])
            .await
            .map_err(failed)?;
        for object in objects {
            let command: Option<String> = object.try_get("command").map_err(failed)?;
            let Some(command) = command else {
                let kind: String = object.try_get("type").map_err(failed)?;
                let name: String = object.try_get("identity").map_err(failed)?;
                return Err(EngineError::conflict(
                    super::sandbox::ENGINE,
                    format!(
                        "Database '{database}' contains {kind} {name} whose ownership must be transferred by an administrator"
                    ),
                ));
            };
            transaction.batch_execute(&command).await.map_err(failed)?;
        }
        if current_owner.as_deref() == Some(previous_owner) {
            let grants = transaction
                .query(COPY_DEFAULT_GRANTS, &[&previous_owner, &self.role])
                .await
                .map_err(failed)?;
            for grant in grants {
                let command: String = grant.try_get("command").map_err(failed)?;
                transaction.batch_execute(&command).await.map_err(failed)?;
            }
        }
        transaction
            .batch_execute(&format!(
                "ALTER DATABASE \"{database}\" OWNER TO \"{}\"",
                self.role
            ))
            .await
            .map_err(failed)?;
        transaction
            .batch_execute(ADOPT_DATABASE_CONNECT)
            .await
            .map_err(failed)?;
        transaction.commit().await.map_err(failed)
    }

    /// Apply on every PostgreSQL server that can accept this login, before it
    /// is created on the primary. PostgreSQL does not replicate HBA files.
    pub async fn install(
        &self,
        docker: &Docker,
        container: &str,
        admin_user: &str,
        admin_password: &str,
        server_port: u16,
        expected_identity: Option<&str>,
    ) -> Result<()> {
        let (command, mut env) = self.install_command(admin_user, admin_password, server_port);
        if let Some(identity) = expected_identity {
            env.insert("TEMPS_PROJECT_POSTGRES_IDENTITY".into(), identity.into());
        }
        self.run_install(docker, container, command, env).await
    }

    async fn run_install(
        &self,
        docker: &Docker,
        container: &str,
        command: Vec<String>,
        env: HashMap<String, String>,
    ) -> Result<()> {
        run_exec_as(
            docker,
            container,
            command,
            Some(exec_environment(env)),
            Duration::from_secs(60),
            Some("postgres"),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            EngineError::failed(
                container,
                format!(
                    "Could not apply PostgreSQL connection restrictions for role '{}': {error}",
                    self.role
                ),
            )
        })
    }

    pub fn install_command(
        &self,
        admin_user: &str,
        admin_password: &str,
        server_port: u16,
    ) -> (Vec<String>, HashMap<String, String>) {
        let mut environment = local_admin_environment(admin_user, admin_password, server_port);
        environment.extend([
            ("TEMPS_PROJECT_ROLE".into(), self.role.clone()),
            ("TEMPS_PROJECT_HBA_RULES".into(), self.hba_rules.clone()),
        ]);
        (
            vec!["sh".into(), "-c".into(), INSTALL_HBA.into()],
            environment,
        )
    }

    async fn container_identity(
        docker: &Docker,
        container: &str,
        admin_user: &str,
        admin_password: &str,
    ) -> Result<String> {
        let (command, env) =
            project_login_identity_command(admin_user, admin_password, STANDALONE_PORT);
        let result = run_exec_as(
            docker,
            container,
            command,
            Some(exec_environment(env)),
            Duration::from_secs(30),
            Some("postgres"),
        )
        .await?;
        Ok(result.output.trim().to_string())
    }

    /// Put the deny-by-default rule on a fresh server before restoring a
    /// logical backup, which can restore roles and their passwords before
    /// the provider has had a chance to verify the databases they own.
    pub async fn install_restore_guard(
        docker: &Docker,
        container: &str,
        admin_user: &str,
        admin_password: &str,
    ) -> Result<()> {
        let mut environment = local_admin_environment(admin_user, admin_password, STANDALONE_PORT);
        environment.extend([
            ("TEMPS_PROJECT_ROLE".into(), String::new()),
            ("TEMPS_PROJECT_HBA_RULES".into(), String::new()),
            ("TEMPS_RESET_PROJECT_HBA".into(), "1".into()),
        ]);
        run_exec_as(
            docker,
            container,
            vec!["sh".into(), "-c".into(), INSTALL_HBA.into()],
            Some(exec_environment(environment)),
            Duration::from_secs(60),
            Some("postgres"),
        )
        .await
        .map(|_| ())
    }

    /// Run the guard inside the same exec as a logical replay so a Docker
    /// failure creating or starting that exec leaves the current HBA intact.
    /// The dump arrives on that exec's standard input, so the guard gets none.
    /// `TEMPS_RESTORE_HAS_PROJECT_LOGINS=1` in the exec's environment makes the
    /// guard refuse a server that cannot restrict those logins.
    ///
    /// To be passed to [`Self::locked_dump_command`].
    pub(super) fn guarded_cluster_dump_command(replay: &str) -> String {
        format!(
            "set -e\n(export TEMPS_PROJECT_ROLE='' TEMPS_PROJECT_HBA_RULES='' \
             TEMPS_RESET_PROJECT_HBA=1\n{INSTALL_HBA}\n) </dev/null\nset +e\n{replay}"
        )
    }

    /// Run `replay` only while no other replay runs, and only if it starts by
    /// `TEMPS_RESTORE_START_BY` (in seconds since 1970).
    ///
    /// Every process of the replay holds the lock until it ends, so
    /// [`Self::replay_holds_lock`] can tell without the exec's ID. Because the
    /// replay never starts late, one that holds no lock after that time ended or
    /// will never run.
    pub(super) fn locked_dump_command(replay: &str) -> String {
        format!(
            "{OPEN_REPLAY_LOCK}
command -v flock >/dev/null || {{
    echo 'The database image has no flock command, which a restore needs. Nothing was changed' >&2
    exit 1
}}
project_login_open_replay_lock || exit 1
# Access rules being written hold it for a moment.
attempt=0
until flock -n 8; do
    attempt=$((attempt + 1))
    if [ \"$attempt\" -ge 60 ]; then
        echo 'Another restore is still running in this database. Nothing was changed' >&2
        exit 1
    fi
    sleep 0.25
done
if [ \"$(date +%s)\" -gt \"$TEMPS_RESTORE_START_BY\" ]; then
    echo 'The restore did not start in time, so Temps no longer waits for it. Nothing was changed' >&2
    exit 1
fi
if ! project_login_note_replay; then
    echo 'Could not note the restore in /tmp of the database container. Nothing was changed' >&2
    exit 1
fi
{replay}"
        )
    }

    /// Whether a replay started by [`Self::locked_dump_command`] is still
    /// running in `container`.
    pub(super) async fn replay_holds_lock(docker: &Docker, container: &str) -> Result<bool> {
        // A shared lock: access rules being written are not a replay.
        let probe = format!(
            "{OPEN_REPLAY_LOCK}
# An image without flock runs no replay (`locked_dump_command` refuses to).
command -v flock >/dev/null || {{ echo ended; exit 0; }}
project_login_open_replay_lock || exit 1
if flock -s -n 8; then echo ended; else echo running; fi"
        );
        let result = run_exec_as(
            docker,
            container,
            vec!["sh".into(), "-c".into(), probe],
            None,
            Duration::from_secs(30),
            Some("postgres"),
        )
        .await?;
        match result.output.trim() {
            "ended" => Ok(false),
            "running" => Ok(true),
            other => Err(EngineError::failed(
                container,
                format!("Could not tell whether a restore is still running: {other}"),
            )),
        }
    }

    /// WAL and logical dumps preserve role membership and database ownership,
    /// which reconstruct the allowed names even when the file is older.
    ///
    /// No replay runs from the moment the ownership is read until the last rule is
    /// written, or this fails: each step holds the replay's lock, and refuses when
    /// a replay ran since the first one.
    pub async fn restore_database_rules(
        docker: &Docker,
        container: &str,
        admin_user: &str,
        admin_password: &str,
        admin_database: &str,
    ) -> Result<()> {
        let owned = Self::read_owned_databases(
            docker,
            container,
            admin_user,
            admin_password,
            admin_database,
        )
        .await?;
        Self::install_owned_rules(docker, container, admin_user, admin_password, owned).await
    }

    pub(super) async fn read_owned_databases(
        docker: &Docker,
        container: &str,
        admin_user: &str,
        admin_password: &str,
        admin_database: &str,
    ) -> Result<OwnedDatabases> {
        let output = run_exec_as(
            docker,
            container,
            vec![
                "sh".into(),
                "-c".into(),
                WITHOUT_A_REPLAY.into(),
                "sh".into(),
                "env".into(),
                "-u".into(),
                "PGSERVICE".into(),
                "psql".into(),
                "-XwAt".into(),
                "-v".into(),
                "ON_ERROR_STOP=1".into(),
                "-d".into(),
                admin_database.into(),
                "-c".into(),
                "SELECT coalesce(json_object_agg(rolname, databases), '{}'::json)
                 FROM (
                    SELECT r.rolname, array_agg(d.datname::text ORDER BY d.datname) AS databases
                    FROM pg_catalog.pg_database d
                    -- A login keeps a database it is handing over until the
                    -- containers using it are gone (`project_login_handover`).
                    JOIN pg_catalog.pg_roles r ON r.oid = d.datdba OR EXISTS (
                        SELECT 1 FROM pg_catalog.pg_auth_members handover
                        WHERE handover.roleid = d.datdba AND handover.member = r.oid)
                    JOIN pg_catalog.pg_auth_members m ON m.member = r.oid
                    JOIN pg_catalog.pg_roles guard ON guard.oid = m.roleid
                    WHERE guard.rolname = 'temps_project_login_guard'
                      AND r.rolname ~ '^temps_project_[0-9a-f]{32}$'
                      AND NOT d.datistemplate AND d.datallowconn AND d.datname <> 'postgres'
                      AND NOT pg_catalog.starts_with(d.datname::text, 'temps_project_init_')
                      AND NOT (r.rolsuper OR r.rolreplication OR r.rolcreaterole OR r.rolcreatedb OR r.rolbypassrls)
                    GROUP BY r.rolname
                 ) apps".into(),
            ],
            Some(exec_environment(local_admin_environment(
                admin_user, admin_password, STANDALONE_PORT,
            ))),
            Duration::from_secs(30),
            Some("postgres"),
        )
        .await?;
        let (replays, owned) = output
            .output
            .strip_prefix("replays=")
            .and_then(|output| output.split_once('\n'))
            .ok_or_else(|| {
                EngineError::failed(container, "Could not tell which restores ran before")
            })?;
        Ok(OwnedDatabases {
            replays: replays.to_string(),
            by_role: serde_json::from_str(owned.trim()).map_err(|error| {
                EngineError::failed(
                    container,
                    format!("Could not parse PostgreSQL project ownership after recovery: {error}"),
                )
            })?,
        })
    }

    pub(super) async fn install_owned_rules(
        docker: &Docker,
        container: &str,
        admin_user: &str,
        admin_password: &str,
        owned: OwnedDatabases,
    ) -> Result<()> {
        let replays = ("TEMPS_PROJECT_REPLAYS".to_string(), owned.replays);
        for (role, databases) in owned.by_role {
            let id = role
                .strip_prefix(ROLE_PREFIX)
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| {
                    EngineError::failed(
                        container,
                        format!("Invalid restored PostgreSQL project login '{role}'"),
                    )
                })?;
            let access = Self::new(id, databases.iter().map(String::as_str))?;
            let (command, mut env) =
                access.install_command(admin_user, admin_password, STANDALONE_PORT);
            env.extend([replays.clone()]);
            access.run_install(docker, container, command, env).await?;
        }
        // Also when no login owns a database: a replay could have brought one.
        run_exec_as(
            docker,
            container,
            vec![
                "sh".into(),
                "-c".into(),
                WITHOUT_A_REPLAY.into(),
                "sh".into(),
                "true".into(),
            ],
            Some(exec_environment(HashMap::from([replays]))),
            Duration::from_secs(30),
            Some("postgres"),
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_import::{DataImportEngine, TargetPreparation};
    use temps_test_containers::TestContainerExt;
    use testcontainers::{
        core::{ContainerPort, WaitFor},
        runners::AsyncRunner,
        GenericImage, ImageExt,
    };
    use tokio_postgres::NoTls;

    #[test]
    fn allowlist_is_exact_and_rejects_physical_replication() {
        let access = ProjectLoginAccess::new(Uuid::nil(), ["app_preview", "app", "app"]).unwrap();
        let role = "temps_project_00000000000000000000000000000000";
        assert_eq!(access.role(), role);
        assert_eq!(
            access.hba_rules,
            format!(
                "local \"/^(?!(app|app_preview)$)\" {role} reject\n\
                 host \"/^(?!(app|app_preview)$)\" {role} all reject\n\
                 local replication {role} reject\n\
                 host replication {role} all reject"
            )
        );
    }

    #[test]
    fn administration_databases_are_reserved() {
        for reserved in [
            "postgres",
            "template0",
            "template1",
            "main",
            "temps_project_init_1",
        ] {
            assert!(
                reserved_database_reason(reserved, "main").is_some_and(|r| r.contains(reserved)),
                "{reserved}"
            );
        }
        assert_eq!(reserved_database_reason("shop", "main"), None);
    }

    #[test]
    fn no_database_means_no_login() {
        let access = ProjectLoginAccess::new(Uuid::nil(), []).unwrap();
        assert!(access.hba_rules.starts_with("local all "));
    }

    #[test]
    fn database_identifiers_cannot_change_the_rules() {
        for database in ["", "app|neighbor", "app$", "app neighbor", "\"all\"", "a\n"] {
            assert!(ProjectLoginAccess::new(Uuid::nil(), [database]).is_err());
        }
    }

    async fn connect(
        port: u16,
        user: &str,
        password: &str,
        database: &str,
    ) -> std::result::Result<Client, tokio_postgres::Error> {
        let (client, connection) = tokio_postgres::Config::new()
            .host("127.0.0.1")
            .port(port)
            .user(user)
            .password(password)
            .dbname(database)
            .connect_timeout(Duration::from_secs(5))
            .connect(NoTls)
            .await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(client)
    }

    async fn check_scoped_logins(tag: &str) {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            eprintln!("Skipping project login test: Docker client unavailable");
            return;
        };
        if docker.ping().await.is_err() {
            eprintln!("Skipping project login test: Docker daemon unavailable");
            return;
        }
        let container = GenericImage::new("postgres", tag)
            .with_exposed_port(ContainerPort::Tcp(5432))
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "test-admin-password")
            .with_startup_timeout(Duration::from_secs(120))
            .with_test_labels()
            .start()
            .await
            .unwrap();
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let root = connect(port, "postgres", "test-admin-password", "postgres")
            .await
            .unwrap();
        let run = |script: &'static str| {
            run_exec_as(
                &docker,
                container.id(),
                vec!["sh".into(), "-c".into(), script.into()],
                None,
                Duration::from_secs(30),
                Some("postgres"),
            )
        };
        run("cp \"$PGDATA/pg_hba.conf\" /tmp/temps-original-hba")
            .await
            .unwrap();
        let server = ProjectLoginServer {
            service: "test-postgres",
            host: "127.0.0.1",
            port,
            admin_user: "postgres",
            admin_password: "test-admin-password",
            admin_database: "postgres",
        };
        let identity = ProjectLoginAccess::container_identity(
            &docker,
            container.id(),
            "postgres",
            "test-admin-password",
        )
        .await
        .unwrap();
        if tag.starts_with("15") {
            let error = server
                .prepare("alpha", Uuid::from_u128(1), false, &identity)
                .await
                .err()
                .expect("older server must refuse scoped provisioning");
            assert!(error.to_string().contains("PostgreSQL 16 or newer"));
            ProjectLoginAccess::install_restore_guard(
                &docker,
                container.id(),
                "postgres",
                "test-admin-password",
            )
            .await
            .unwrap();
            run("cmp \"$PGDATA/pg_hba.conf\" /tmp/temps-original-hba")
                .await
                .unwrap();
            root.batch_execute("CREATE DATABASE alpha").await.unwrap();
            assert!(connect(port, "postgres", "test-admin-password", "alpha")
                .await
                .is_ok());
            return;
        }
        assert!(server
            .prepare("wrong_server", Uuid::from_u128(4), false, "other")
            .await
            .is_err());
        assert!(root
            .query_opt(
                super::super::sandbox::DATABASE_OWNER_QUERY,
                &[&"wrong_server"]
            )
            .await
            .unwrap()
            .is_none());
        let alpha =
            ProjectLoginAccess::new(Uuid::from_u128(1), ["alpha", "alpha_preview"]).unwrap();
        let beta = ProjectLoginAccess::new(Uuid::from_u128(2), ["beta"]).unwrap();
        for (id, database) in [
            (Uuid::from_u128(1), "alpha"),
            (Uuid::from_u128(1), "alpha_preview"),
            (Uuid::from_u128(2), "beta"),
        ] {
            let prepared = server
                .prepare(database, id, false, &identity)
                .await
                .unwrap();
            prepared
                .access
                .install(
                    &docker,
                    container.id(),
                    "postgres",
                    "test-admin-password",
                    5432,
                    Some(&identity),
                )
                .await
                .unwrap();
            prepared.enable("test-scoped-password").await.unwrap();
        }
        assert!(server
            .prepare("beta", Uuid::from_u128(1), false, &identity)
            .await
            .is_err());

        let alpha_client = connect(port, alpha.role(), "test-scoped-password", "alpha")
            .await
            .unwrap();
        alpha_client
            .batch_execute(
                "CREATE TABLE example (value text); INSERT INTO example VALUES ('alpha')",
            )
            .await
            .unwrap();
        assert!(alpha_client
            .query_one("SELECT encode(digest('abc', 'sha256'), 'hex')", &[])
            .await
            .is_ok());
        assert!(
            connect(port, alpha.role(), "test-scoped-password", "alpha_preview")
                .await
                .is_ok()
        );
        root.batch_execute("CREATE DATABASE later").await.unwrap();
        for (access, forbidden) in [
            (&alpha, "beta"),
            (&alpha, "later"),
            (&alpha, "postgres"),
            (&beta, "alpha"),
        ] {
            let error = connect(port, access.role(), "test-scoped-password", forbidden)
                .await
                .unwrap_err();
            assert_eq!(
                error.code(),
                Some(&tokio_postgres::error::SqlState::INVALID_AUTHORIZATION_SPECIFICATION)
            );
        }
        let unchanged_admin = connect(port, "postgres", "test-admin-password", "alpha")
            .await
            .unwrap();
        assert_eq!(
            unchanged_admin
                .query_one("SELECT value FROM example", &[])
                .await
                .unwrap()
                .get::<_, String>(0),
            "alpha"
        );

        root.batch_execute("CREATE DATABASE legacy").await.unwrap();
        let legacy = connect(port, "postgres", "test-admin-password", "legacy")
            .await
            .unwrap();
        legacy
            .batch_execute(
                "CREATE ROLE reporting LOGIN PASSWORD 'test-reporting-password';
                 CREATE SCHEMA application;
                 GRANT USAGE ON SCHEMA application TO reporting;
                 ALTER DEFAULT PRIVILEGES IN SCHEMA application GRANT SELECT ON TABLES TO reporting;
                 CREATE TABLE application.existing (
                    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY
                 );
                 CREATE PUBLICATION application_updates FOR TABLE application.existing;
                 INSERT INTO application.existing DEFAULT VALUES;",
            )
            .await
            .unwrap();
        // The preview counts what the switch below transfers, names what
        // would stop it, and changes nothing.
        async fn preview<T: serde::de::DeserializeOwned>(client: &Client, sql: String) -> T {
            let value: serde_json::Value = client.query_one(&sql, &[]).await.unwrap().get(0);
            serde_json::from_value(value).unwrap()
        }
        use super::super::project_login_preview::{
            database_preview_sql, server_preview_sql, DatabasePreview, ServerPreview,
        };
        let server_view: ServerPreview =
            preview(&legacy, server_preview_sql(&["legacy", "beta", "missing"])).await;
        assert!(server_view.supports_project_logins() && server_view.managed_hba);
        assert_eq!(
            server_view.owners,
            HashMap::from([
                ("legacy".to_string(), "postgres".to_string()),
                ("beta".to_string(), beta.role().to_string()),
            ])
        );
        assert!(server_view.templates.is_empty());
        root.batch_execute("CREATE DATABASE model IS_TEMPLATE true")
            .await
            .unwrap();
        let server_view: ServerPreview =
            preview(&legacy, server_preview_sql(&["legacy", "model"])).await;
        assert_eq!(server_view.templates, ["model"]);
        // DROP DATABASE cannot share a statement batch.
        for sql in [
            "ALTER DATABASE model IS_TEMPLATE false",
            "DROP DATABASE model",
        ] {
            root.batch_execute(sql).await.unwrap();
        }
        let clean: DatabasePreview = preview(&legacy, database_preview_sql("postgres")).await;
        // The schema, the table and the publication. The identity sequence
        // follows its table.
        assert_eq!((clean.transferable, clean.blocked), (3, 0), "{clean:?}");
        legacy
            .batch_execute(
                "CREATE TEXT SEARCH CONFIGURATION application.words (COPY = simple);
                 CREATE EXTENSION file_fdw;
                 CREATE EXTENSION pgcrypto;",
            )
            .await
            .unwrap();
        let extended: DatabasePreview = preview(&legacy, database_preview_sql("postgres")).await;
        assert_eq!(
            (extended.transferable, extended.blocked),
            (4, 0),
            "{extended:?}"
        );
        // pgcrypto is trusted, and still the administrator's to update.
        assert_eq!(extended.administrator_extensions, ["file_fdw", "pgcrypto"]);
        assert_eq!(
            root.query_one(super::super::sandbox::DATABASE_OWNER_QUERY, &[&"legacy"])
                .await
                .unwrap()
                .get::<_, String>(0),
            "postgres"
        );

        let switched = server
            .prepare("legacy", Uuid::from_u128(3), true, &identity)
            .await
            .unwrap();
        let role = switched.access.role().to_string();
        switched
            .access
            .install(
                &docker,
                container.id(),
                "postgres",
                "test-admin-password",
                5432,
                Some(&identity),
            )
            .await
            .unwrap();
        switched.enable("test-scoped-password").await.unwrap();
        let scoped = connect(port, &role, "test-scoped-password", "legacy")
            .await
            .unwrap();
        scoped
            .batch_execute(
                "ALTER TABLE application.existing ADD COLUMN migrated boolean NOT NULL DEFAULT true;
                 INSERT INTO application.existing DEFAULT VALUES;
                 CREATE TABLE application.after_switch (value text);
                 ALTER PUBLICATION application_updates ADD TABLE application.after_switch;
                 INSERT INTO application.after_switch VALUES ('after switch');
                 CREATE EXTENSION hstore;",
            )
            .await
            .unwrap();
        assert!(scoped
            .batch_execute("ALTER EXTENSION pgcrypto UPDATE")
            .await
            .is_err());
        scoped
            .batch_execute("ALTER EXTENSION hstore UPDATE")
            .await
            .unwrap();
        let switched_view: DatabasePreview =
            preview(&legacy, database_preview_sql("postgres")).await;
        assert_eq!(
            switched_view.administrator_extensions,
            ["file_fdw", "pgcrypto"]
        );
        assert_eq!((switched_view.transferable, switched_view.blocked), (0, 0));
        let reporting = connect(port, "reporting", "test-reporting-password", "legacy")
            .await
            .unwrap();
        assert_eq!(
            reporting
                .query_one("SELECT value FROM application.after_switch", &[])
                .await
                .unwrap()
                .get::<_, String>(0),
            "after switch"
        );
        // The connection that was open during the switch keeps its old
        // credentials. A deployment that rolls back can also reconnect as
        // the administrator, including to tables the project now owns.
        let restored = connect(port, "postgres", "test-admin-password", "legacy")
            .await
            .unwrap();
        for connection in [&legacy, &restored] {
            assert_eq!(
                connection
                    .query_one("SELECT count(*) FROM application.existing", &[])
                    .await
                    .unwrap()
                    .get::<_, i64>(0),
                2
            );
        }

        run("cp /tmp/temps-original-hba \"$PGDATA/pg_hba.conf\"")
            .await
            .unwrap();
        ProjectLoginAccess::install_restore_guard(
            &docker,
            container.id(),
            "postgres",
            "test-admin-password",
        )
        .await
        .unwrap();
        assert!(connect(port, alpha.role(), "test-scoped-password", "alpha")
            .await
            .is_err());
        assert!(connect(port, alpha.role(), "test-scoped-password", "beta")
            .await
            .is_err());
        ProjectLoginAccess::restore_database_rules(
            &docker,
            container.id(),
            "postgres",
            "test-admin-password",
            "postgres",
        )
        .await
        .unwrap();
        assert!(connect(port, alpha.role(), "test-scoped-password", "alpha")
            .await
            .is_ok());
        assert!(connect(port, alpha.role(), "test-scoped-password", "beta")
            .await
            .is_err());

        root.batch_execute("DROP DATABASE alpha WITH (FORCE)")
            .await
            .unwrap();
        let replacement = server
            .prepare("alpha", Uuid::from_u128(4), false, &identity)
            .await
            .unwrap();
        replacement
            .access
            .install(
                &docker,
                container.id(),
                "postgres",
                "test-admin-password",
                5432,
                Some(&identity),
            )
            .await
            .unwrap();
        replacement.enable("test-scoped-password").await.unwrap();
        let old_owner_can_connect = root
            .query_one(
                "SELECT has_database_privilege($1, 'alpha', 'CONNECT')",
                &[&alpha.role()],
            )
            .await
            .unwrap()
            .get::<_, bool>(0);
        assert!(!old_owner_can_connect);
        assert!(connect(port, alpha.role(), "test-scoped-password", "alpha")
            .await
            .is_err());

        let service =
            PostgresService::new("test-postgres".into(), std::sync::Arc::new(docker.clone()));
        let config = ServiceConfig {
            name: "test-postgres".into(),
            service_type: crate::externalsvc::ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "host": "127.0.0.1",
                "port": port.to_string(),
                "database": "postgres",
                "username": "postgres",
                "password": "test-admin-password",
            }),
        };
        service
            .prepare_target(&config, "alpha_preview", TargetPreparation::Recreate, None)
            .await
            .unwrap();
        root.batch_execute("CREATE DATABASE import_source")
            .await
            .unwrap();
        let source = connect(port, "postgres", "test-admin-password", "import_source")
            .await
            .unwrap();
        source
            .batch_execute(
                "CREATE SCHEMA app_extensions;
             CREATE EXTENSION pgcrypto WITH SCHEMA app_extensions;
             COMMENT ON EXTENSION pgcrypto IS 'source extension comment';
             CREATE TABLE restored (value int);
             CREATE VIEW restored_hash AS SELECT app_extensions.digest('sample', 'sha256') AS hash;
             COMMENT ON TABLE restored IS 'source table comment';",
            )
            .await
            .unwrap();
        use super::super::data_import::{consumer, PRODUCER};
        let consumer = consumer();
        run_exec_as(
            &docker,
            container.id(),
            vec!["sh".into(), "-c".into(), format!("{{ {PRODUCER}; }} | {{ {consumer}; }}")],
            Some(vec![
                "TEMPS_IMPORT_TARGET=postgres://postgres:test-admin-password@127.0.0.1:5432/alpha_preview".into(),
                "TEMPS_IMPORT_SOURCE=postgres://postgres:test-admin-password@127.0.0.1:5432/import_source".into(),
            ]),
            Duration::from_secs(30),
            Some("postgres"),
        )
        .await
        .unwrap();
        let imported = connect(port, alpha.role(), "test-scoped-password", "alpha_preview")
            .await
            .unwrap();
        imported
            .batch_execute("ALTER TABLE restored ADD COLUMN notes text")
            .await
            .unwrap();
        let comments = imported
            .query_one(
                "SELECT pg_catalog.obj_description(e.oid, 'pg_extension'),
                    pg_catalog.obj_description('restored'::regclass, 'pg_class')
             FROM pg_catalog.pg_extension e WHERE e.extname = 'pgcrypto'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(comments.get::<_, String>(0), "source extension comment");
        assert_eq!(comments.get::<_, String>(1), "source table comment");

        imported
            .query_one("SELECT hash FROM restored_hash", &[])
            .await
            .unwrap();

        // On PostgreSQL 16+, the managed rules never copy an operator
        // admission. An edit and reload takes effect for an existing role.
        run("sed -i '/^# temps-project-login guard end$/a host all temps_project_00000000000000000000000000000001 all reject' \"$PGDATA/pg_hba.conf\" && psql -d postgres -Atc 'SELECT pg_reload_conf()'")
            .await.unwrap();
        for _ in 0..20 {
            if connect(port, alpha.role(), "test-scoped-password", "alpha_preview")
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("a project login must inherit a later operator policy change");
    }

    #[tokio::test]
    async fn project_login_preserves_legacy_access_on_postgres_15() {
        check_scoped_logins("15-alpine").await;
    }

    #[tokio::test]
    async fn project_login_isolation_and_adoption_on_postgres_18() {
        check_scoped_logins("18-alpine").await;
    }
}
