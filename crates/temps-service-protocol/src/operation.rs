// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The commands the control plane may have a worker run inside a managed
//! service's container (ADR-135 §5).
//!
//! The control plane never sends a command line. It names one operation of
//! this closed set with its parameters, and the worker builds the command
//! itself ([`crate::NodeServiceRuntime::service_operation_command`]) after
//! validating every parameter. A worker whose host policy denies
//! `container_exec` can therefore still run managed-service maintenance:
//! what runs is code this worker ships, not text it was sent.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::WorkerS3Destination;

/// The agent route that runs one [`ServiceOperation`].
pub const SERVICE_OPERATION_PATH: &str = "/agent/services/operation";

/// `POST /agent/services/operation` as the control plane sends it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServiceOperationRequest {
    /// Container name or ID.
    pub container_name: String,
    pub operation: ServiceOperation,
}

/// The backup tools an image may bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupTools {
    /// `wal-g`, for PostgreSQL, MongoDB and Redis.
    WalG,
    /// `mariadb-backup` and WAL-G's MySQL build, for MariaDB.
    MariadbPitr,
}

/// One phase of moving a running PostgreSQL cluster to SCRAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterAuthStep {
    MonitorPrepare,
    NodePrepare,
    NodeEnforce,
    MonitorEnforce,
}

/// Who issued a switchover fence or a lift: the Temps process and the number
/// it gave the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SwitchoverToken {
    pub process: u64,
    pub issued: u64,
}

/// One command a worker runs inside a managed service's container.
///
/// Every variant is a fixed command; its fields are the only things that
/// vary, and the worker checks each before it builds the command line. Adding
/// maintenance that has to run in a container means adding a variant here.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServiceOperation {
    /// Whether the image bundles `tools`. Read-only.
    CheckBackupTools { tools: BackupTools },
    /// Try one TCP connection to an S3 endpoint from the container.
    CheckS3Reach { host: String, port: u16 },
    /// List a PostgreSQL server's databases and roles. Read-only.
    ListPostgresDatabases {
        username: String,
        password: String,
        database: String,
        /// Over local TCP instead of the server's socket.
        over_tcp: bool,
    },
    /// Remove a data member from the cluster's failover monitor.
    DropClusterNode { node_name: String, force: bool },
    /// Run one step of the cluster's move to SCRAM authentication.
    UpgradeClusterAuth {
        step: ClusterAuthStep,
        autoctl_node_password: String,
        replication_password: String,
    },
    /// Set the managed superuser's stored password again.
    RepairClusterSuperuser {
        username: String,
        password: String,
        database: String,
    },
    /// Write the member's WAL-G settings file.
    WriteWalgSettings {
        destination: WorkerS3Destination,
        /// `s3://bucket/path` of the WAL-G repository.
        walg_prefix: String,
    },
    /// Push a base backup with the settings [`Self::WriteWalgSettings`] wrote.
    PushClusterBaseBackup {},
    /// Point the primary's `archive_command` at WAL-G.
    EnableClusterWalArchiving {
        username: String,
        password: String,
        database: String,
    },
    /// Print the fingerprint of the TLS certificate the member serves.
    ReadServedCertificate {},
    /// Serve this certificate, issued by the managed-service authority.
    UseManagedCertificate {
        certificate_pem: String,
        private_key_pem: String,
    },
    /// Go back to the member's own self-signed certificate.
    UseSelfSignedCertificate {},
    /// Print the running server's identity.
    ReadPostgresIdentity {
        admin_user: String,
        admin_password: String,
        port: u16,
    },
    /// Install the startup guard that keeps project logins restricted.
    InstallProjectLoginGuard {},
    /// Let one project login reach only its own databases.
    InstallProjectLoginAccess {
        /// The login's UUID; the role name derives from it.
        login_id: String,
        databases: Vec<String>,
        admin_user: String,
        admin_password: String,
        port: u16,
        /// What [`Self::ReadPostgresIdentity`] printed, whole or only its
        /// system identifier.
        server_identity: String,
    },
    /// Read what a project-login switch needs to know about the server: its
    /// version, its `pg_hba.conf` layout and who owns `databases`. Read-only.
    PreviewProjectLoginServer {
        databases: Vec<String>,
        admin_user: String,
        admin_password: String,
        port: u16,
    },
    /// Read what a project-login switch would change in one database, among
    /// the objects of `owner`. Read-only.
    PreviewProjectLoginDatabase {
        database: String,
        owner: String,
        admin_user: String,
        admin_password: String,
        port: u16,
    },
    /// Make one Temps login the owner of a database in place of another,
    /// which keeps its access.
    HandOverLoginDatabase {
        database: String,
        /// Login UUIDs; the role names derive from them.
        previous_login: String,
        next_login: String,
        admin_user: String,
        admin_password: String,
        port: u16,
    },
    /// Transfer what the previous login created since
    /// [`Self::HandOverLoginDatabase`].
    SettleLoginHandover {
        database: String,
        previous_login: String,
        next_login: String,
        admin_user: String,
        admin_password: String,
        port: u16,
    },
    /// Give a login's database back to the administrator.
    ReleaseLoginDatabase {
        database: String,
        previous_login: String,
        /// Logins that keep their membership in the previous one.
        still_members: Vec<String>,
        admin_user: String,
        admin_password: String,
        port: u16,
    },
    /// End the access the previous login has through the next one.
    EndLoginMembership {
        previous_login: String,
        next_login: String,
        admin_user: String,
        admin_password: String,
        port: u16,
    },
    /// Make the primary read-only for a switchover.
    FencePrimary { token: SwitchoverToken },
    /// Undo [`Self::FencePrimary`].
    LiftPrimaryFence { token: SwitchoverToken },
    /// Undo a fence a finished or abandoned switchover left on a primary.
    RestoreFencedPrimary { token: SwitchoverToken },
    /// Undo a fence on a member that came back as a standby.
    LiftStandbyFence { token: SwitchoverToken },
    /// How far a standby has flushed, against the primary's last write.
    CheckStandbyCatchUp {
        standby_node_id: i64,
        fence_lsn: u64,
    },
    /// Give the member's data directory back to the `postgres` user.
    RepairDataOwnership {},
}

impl ServiceOperation {
    /// Every operation's wire name.
    pub const NAMES: [&'static str; 27] = [
        "check_backup_tools",
        "check_s3_reach",
        "list_postgres_databases",
        "drop_cluster_node",
        "upgrade_cluster_auth",
        "repair_cluster_superuser",
        "write_walg_settings",
        "push_cluster_base_backup",
        "enable_cluster_wal_archiving",
        "read_served_certificate",
        "use_managed_certificate",
        "use_self_signed_certificate",
        "read_postgres_identity",
        "install_project_login_guard",
        "install_project_login_access",
        "preview_project_login_server",
        "preview_project_login_database",
        "hand_over_login_database",
        "settle_login_handover",
        "release_login_database",
        "end_login_membership",
        "fence_primary",
        "lift_primary_fence",
        "restore_fenced_primary",
        "lift_standby_fence",
        "check_standby_catch_up",
        "repair_data_ownership",
    ];

    /// The operation's wire name, which is also how logs and refusals name
    /// it: the parameters can hold credentials.
    pub fn name(&self) -> &'static str {
        match self {
            Self::CheckBackupTools { .. } => "check_backup_tools",
            Self::CheckS3Reach { .. } => "check_s3_reach",
            Self::ListPostgresDatabases { .. } => "list_postgres_databases",
            Self::DropClusterNode { .. } => "drop_cluster_node",
            Self::UpgradeClusterAuth { .. } => "upgrade_cluster_auth",
            Self::RepairClusterSuperuser { .. } => "repair_cluster_superuser",
            Self::WriteWalgSettings { .. } => "write_walg_settings",
            Self::PushClusterBaseBackup {} => "push_cluster_base_backup",
            Self::EnableClusterWalArchiving { .. } => "enable_cluster_wal_archiving",
            Self::ReadServedCertificate {} => "read_served_certificate",
            Self::UseManagedCertificate { .. } => "use_managed_certificate",
            Self::UseSelfSignedCertificate {} => "use_self_signed_certificate",
            Self::ReadPostgresIdentity { .. } => "read_postgres_identity",
            Self::InstallProjectLoginGuard {} => "install_project_login_guard",
            Self::InstallProjectLoginAccess { .. } => "install_project_login_access",
            Self::PreviewProjectLoginServer { .. } => "preview_project_login_server",
            Self::PreviewProjectLoginDatabase { .. } => "preview_project_login_database",
            Self::HandOverLoginDatabase { .. } => "hand_over_login_database",
            Self::SettleLoginHandover { .. } => "settle_login_handover",
            Self::ReleaseLoginDatabase { .. } => "release_login_database",
            Self::EndLoginMembership { .. } => "end_login_membership",
            Self::FencePrimary { .. } => "fence_primary",
            Self::LiftPrimaryFence { .. } => "lift_primary_fence",
            Self::RestoreFencedPrimary { .. } => "restore_fenced_primary",
            Self::LiftStandbyFence { .. } => "lift_standby_fence",
            Self::CheckStandbyCatchUp { .. } => "check_standby_catch_up",
            Self::RepairDataOwnership {} => "repair_data_ownership",
        }
    }

    /// Read an operation off the wire. The error never quotes the body: it
    /// can hold a credential, and the answer it goes into is not sealed.
    pub fn from_wire(operation: serde_json::Value) -> Result<Self, ServiceOperationRefusal> {
        let name = operation.get("name").and_then(serde_json::Value::as_str);
        let Some(known) = name.and_then(|name| Self::NAMES.into_iter().find(|n| *n == name)) else {
            return Err(ServiceOperationRefusal::Unsupported);
        };
        serde_json::from_value(operation)
            .map_err(|_| ServiceOperationRefusal::Malformed { operation: known })
    }
}

/// Only the name: the parameters can hold credentials.
impl std::fmt::Debug for ServiceOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ServiceOperation({})", self.name())
    }
}

/// Why no command was built for an operation. Nothing ran. The messages name
/// the parameter and the rule, never the value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServiceOperationRefusal {
    /// A control plane newer than this agent asked for something it has no
    /// command for.
    #[error(
        "this node's agent does not know the requested managed-service operation; update the \
         node's agent to the control plane's version"
    )]
    Unsupported,
    #[error(
        "the parameters of managed-service operation '{operation}' do not have the shape this \
         node's agent expects; update the node's agent to the control plane's version"
    )]
    Malformed { operation: &'static str },
    #[error("managed-service operation '{operation}': parameter '{parameter}' {rule}")]
    InvalidParameter {
        operation: &'static str,
        parameter: &'static str,
        rule: String,
    },
}

/// The command a worker built for an operation, ready for `docker exec`.
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceOperationCommand {
    pub command: Vec<String>,
    pub environment: Vec<(String, String)>,
    /// `None`: the container's default user.
    pub user: Option<&'static str>,
}

impl ServiceOperationCommand {
    /// The environment as `KEY=VALUE` lines.
    pub fn environment_lines(&self) -> Vec<String> {
        self.environment
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect()
    }
}

/// Never the command or a value: either can hold a credential.
impl std::fmt::Debug for ServiceOperationCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let variables: Vec<&str> = self
            .environment
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        f.debug_struct("ServiceOperationCommand")
            .field("argc", &self.command.len())
            .field("environment", &variables)
            .field("user", &self.user)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> SwitchoverToken {
        SwitchoverToken {
            process: u64::MAX,
            issued: 3,
        }
    }

    /// One of each, with a marker in every field that can hold a credential.
    fn every_operation() -> Vec<ServiceOperation> {
        let secret = || "s3cr3t-marker".to_string();
        let text = || "app".to_string();
        vec![
            ServiceOperation::CheckBackupTools {
                tools: BackupTools::WalG,
            },
            ServiceOperation::CheckS3Reach {
                host: "s3.example.com".into(),
                port: 443,
            },
            ServiceOperation::ListPostgresDatabases {
                username: text(),
                password: secret(),
                database: text(),
                over_tcp: true,
            },
            ServiceOperation::DropClusterNode {
                node_name: text(),
                force: true,
            },
            ServiceOperation::UpgradeClusterAuth {
                step: ClusterAuthStep::NodeEnforce,
                autoctl_node_password: secret(),
                replication_password: secret(),
            },
            ServiceOperation::RepairClusterSuperuser {
                username: text(),
                password: secret(),
                database: text(),
            },
            ServiceOperation::WriteWalgSettings {
                destination: WorkerS3Destination {
                    bucket: text(),
                    region: text(),
                    endpoint: None,
                    force_path_style: false,
                    access_key_id: secret(),
                    secret_access_key: secret(),
                    session_token: Some(secret()),
                },
                walg_prefix: "s3://app/walg".into(),
            },
            ServiceOperation::PushClusterBaseBackup {},
            ServiceOperation::EnableClusterWalArchiving {
                username: text(),
                password: secret(),
                database: text(),
            },
            ServiceOperation::ReadServedCertificate {},
            ServiceOperation::UseManagedCertificate {
                certificate_pem: text(),
                private_key_pem: secret(),
            },
            ServiceOperation::UseSelfSignedCertificate {},
            ServiceOperation::ReadPostgresIdentity {
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
            },
            ServiceOperation::InstallProjectLoginGuard {},
            ServiceOperation::InstallProjectLoginAccess {
                login_id: text(),
                databases: vec![text()],
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
                server_identity: "1".into(),
            },
            ServiceOperation::PreviewProjectLoginServer {
                databases: vec![text()],
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
            },
            ServiceOperation::PreviewProjectLoginDatabase {
                database: text(),
                owner: text(),
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
            },
            ServiceOperation::HandOverLoginDatabase {
                database: text(),
                previous_login: text(),
                next_login: text(),
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
            },
            ServiceOperation::SettleLoginHandover {
                database: text(),
                previous_login: text(),
                next_login: text(),
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
            },
            ServiceOperation::ReleaseLoginDatabase {
                database: text(),
                previous_login: text(),
                still_members: vec![text()],
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
            },
            ServiceOperation::EndLoginMembership {
                previous_login: text(),
                next_login: text(),
                admin_user: text(),
                admin_password: secret(),
                port: 5432,
            },
            ServiceOperation::FencePrimary { token: token() },
            ServiceOperation::LiftPrimaryFence { token: token() },
            ServiceOperation::RestoreFencedPrimary { token: token() },
            ServiceOperation::LiftStandbyFence { token: token() },
            ServiceOperation::CheckStandbyCatchUp {
                standby_node_id: 2,
                fence_lsn: u64::MAX,
            },
            ServiceOperation::RepairDataOwnership {},
        ]
    }

    /// `NAMES`, `name()` and the serialized tag are three spellings of one
    /// list; a new variant missing from any of them fails here.
    #[test]
    fn every_operation_round_trips_under_its_listed_name() {
        let operations = every_operation();
        let names: Vec<&str> = operations.iter().map(ServiceOperation::name).collect();
        assert_eq!(names, ServiceOperation::NAMES);
        for operation in operations {
            let wire = serde_json::to_value(&operation).unwrap();
            assert_eq!(wire["name"], operation.name());
            assert_eq!(ServiceOperation::from_wire(wire).unwrap(), operation);
        }
    }

    #[test]
    fn neither_a_request_nor_a_command_prints_a_credential() {
        for operation in every_operation() {
            let request = ServiceOperationRequest {
                container_name: "postgres-orders-1".into(),
                operation: operation.clone(),
            };
            let printed = format!("{request:?}");
            assert!(printed.contains(operation.name()), "{printed}");
            assert!(!printed.contains("s3cr3t-marker"), "{printed}");
        }
        let command = ServiceOperationCommand {
            command: vec!["sh".into(), "s3cr3t-marker".into()],
            environment: vec![("PGPASSWORD".into(), "s3cr3t-marker".into())],
            user: None,
        };
        let printed = format!("{command:?}");
        assert!(printed.contains("PGPASSWORD"), "{printed}");
        assert!(!printed.contains("s3cr3t-marker"), "{printed}");
    }

    #[test]
    fn an_operation_from_a_newer_control_plane_is_unsupported() {
        for wire in [
            serde_json::json!({"name": "run_command", "command": ["sh"]}),
            serde_json::json!({"command": ["sh", "-c", "id"]}),
            serde_json::json!("fence_primary"),
            serde_json::json!(null),
        ] {
            assert_eq!(
                ServiceOperation::from_wire(wire),
                Err(ServiceOperationRefusal::Unsupported)
            );
        }
    }

    /// A field this agent does not know could change what the operation
    /// means, so it is refused rather than dropped, on operations without
    /// parameters too. The refusal does not quote the body.
    #[test]
    fn an_unknown_or_mistyped_field_is_refused_without_quoting_it() {
        for (wire, operation) in [
            (
                serde_json::json!({"name": "push_cluster_base_backup", "command": "s3cr3t-marker"}),
                "push_cluster_base_backup",
            ),
            (
                serde_json::json!({
                    "name": "read_postgres_identity",
                    "admin_user": "app",
                    "admin_password": "p",
                    "port": "s3cr3t-marker"
                }),
                "read_postgres_identity",
            ),
            (
                serde_json::json!({"name": "check_backup_tools", "tools": "s3cr3t-marker"}),
                "check_backup_tools",
            ),
        ] {
            let refusal = ServiceOperation::from_wire(wire).unwrap_err();
            assert_eq!(refusal, ServiceOperationRefusal::Malformed { operation });
            assert!(!refusal.to_string().contains("s3cr3t-marker"));
        }
    }
}
