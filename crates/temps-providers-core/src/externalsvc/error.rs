// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The error every [`super::ExternalService`] engine returns.
//!
//! Variants say what kind of failure this is, so the HTTP layer can answer
//! with its own status instead of a blanket 500: bad input is a 400, a missing
//! resource a 404, a refused change a 409. Engines know the name of the
//! service they run; the numeric service ID is added by the manager in
//! `ExternalServiceError::Engine`.
//!
//! Driver and exec output can quote a connection string or a `password=` pair,
//! so every constructor below passes its text through
//! [`temps_core::console_startup::redact_secrets`]. Build variants through
//! them rather than with a struct literal.

use axum::http::StatusCode;
use temps_core::console_startup::redact_secrets;
use temps_core::problemdetails::{self, Problem};
use temps_docker_util::DockerUtilError;

use super::managed_s3::ManagedS3Error;
use super::recreate_guard::RecreateGuardError;
use super::restore_staging::StagingError;
use super::{RestoreCancelled, ServiceType, StagedRestoreStillRunning};
use crate::sandbox_namespace::SandboxNamespaceConflict;

/// Rejections from same-version-only [`PostgresService::upgrade`]. Carried as
/// [`EngineError::UpgradeRejected`], so callers match on it instead of on the
/// wording of the message.
#[derive(Debug, thiserror::Error)]
pub enum PostgresUpgradeRejected {
    #[error("This service already uses the selected PostgreSQL image ({image}). Choose a different image to upgrade.")]
    AlreadySelected { image: String },

    #[error("Cannot downgrade PostgreSQL (from {from} to {to})")]
    Downgrade { from: u32, to: u32 },

    #[error(
        "Cannot change PostgreSQL major version via this endpoint (from {from} to {to}). \
         Use the major-version upgrade API (POST /external-services/{{id}}/upgrades) instead, \
         which performs a real pg_dumpall/restore with a retained rollback volume and a \
         mandatory pre-upgrade backup."
    )]
    MajorVersionChange { from: u32, to: u32 },
}

/// Enabling WAL archiving would restart PostgreSQL, and the caller did not
/// agree to a restart (a manual backup run without `confirm_restart`).
/// Decided before anything is changed, or with the change undone.
#[derive(Debug, thiserror::Error)]
#[error(
    "Enabling WAL archiving for PostgreSQL service '{service_name}' needs a restart (archive_mode \
     is off), and a restart was not confirmed. Nothing was restarted. Run the backup again and \
     confirm the restart"
)]
pub struct PostgresRestartNotConfirmed {
    pub service_name: String,
}

/// `Result` over [`EngineError`], the return type of the engine code.
pub type Result<T, E = EngineError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The caller's configuration or request cannot be used.
    #[error("Invalid request for service '{service}': {reason}")]
    InvalidInput { service: String, reason: String },

    /// A value rejected by a helper that runs without a service at hand.
    #[error("Invalid {engine} value: {reason}")]
    InvalidValue {
        engine: &'static str,
        reason: String,
    },

    /// This engine does not implement the operation.
    #[error("{operation} not supported for service type {service_type} (service '{service}')")]
    Unsupported {
        service: String,
        service_type: ServiceType,
        operation: &'static str,
    },

    /// Something the operation needs does not exist.
    #[error("Service '{service}': {resource}")]
    NotFound { service: String, resource: String },

    /// The current state of the service forbids the change. Nothing was changed.
    #[error("Service '{service}': {reason}")]
    Conflict { service: String, reason: String },

    /// The engine instance has no configuration yet: a caller skipped `init`.
    #[error("Service '{service}' is not initialized: {reason}")]
    NotInitialized { service: String, reason: String },

    /// The service could not be reached. `reason` never holds credentials.
    #[error("Cannot connect to service '{service}': {reason}")]
    ConnectionFailed { service: String, reason: String },

    /// An operation on a known service failed.
    #[error("Service '{service}': {reason}")]
    OperationFailed { service: String, reason: String },

    /// A failure in a helper that runs without a service at hand.
    #[error("{engine}: {reason}")]
    EngineFailure {
        engine: &'static str,
        reason: String,
    },

    /// A command run inside a container failed.
    #[error("Container '{container}': {reason}")]
    ContainerExec { container: String, reason: String },

    /// The service's container could not connect to a backup or archive
    /// target. Final: retrying only waits on the same target again, so the
    /// operation fails at once and says which endpoint to fix.
    #[error("{reason}")]
    TargetUnreachable { service: String, reason: String },

    #[error("Docker operation failed: {0}")]
    Docker(#[from] bollard::errors::Error),

    #[error("I/O operation failed: {0}")]
    Io(#[from] std::io::Error),

    #[error("Could not serialize or parse JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Database operation failed: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("Could not encrypt or decrypt a credential: {0}")]
    Encryption(#[from] temps_core::EncryptionError),

    #[error(transparent)]
    ManagedS3(#[from] ManagedS3Error),

    #[error(transparent)]
    RestoreStaging(#[from] StagingError),

    #[error(transparent)]
    DockerUtil(#[from] DockerUtilError),

    /// Boxed: it carries up to seven strings, and every engine call returns it.
    #[error(transparent)]
    RecreateGuard(Box<RecreateGuardError>),

    /// Changed environment overrides could not be applied to an existing
    /// container: the recreate guard refused or rolled the replacement back,
    /// or the image could not be pulled before anything was touched. The
    /// original container was started unchanged. Final: a caller never
    /// retries it by re-initialising, which would attempt the same
    /// replacement again.
    #[error(
        "Environment overrides were not applied to container '{container}' of service \
         '{service}': {reason}. The original container was started unchanged; remove the \
         overrides or resolve the cause, then restart the service"
    )]
    EnvOverridesNotApplied {
        service: String,
        container: String,
        reason: String,
    },

    /// A service's edited host port could not be applied to its existing
    /// container: the recreate guard refused the replacement, or rolled it
    /// back, so the container still answers on its previous port while the
    /// service is stored with the new one (#2454). `ports` says which port
    /// moved, from what to what. Final, like [`Self::EnvOverridesNotApplied`]:
    /// re-initialising would attempt the same replacement again.
    #[error(
        "The edited host port of service '{service}' was not applied ({ports}): {reason}. \
         Its container '{container}' was kept on its previous port. Set the port back, or \
         resolve the cause and save the service's configuration again to retry; starting the \
         service does not apply the port"
    )]
    HostPortNotApplied {
        service: String,
        container: String,
        ports: String,
        reason: String,
    },

    /// An update that edited a service's host port failed after its
    /// container was stopped, and the edit was rolled back: the service is
    /// stored with `restored` (each host port parameter and the value it has
    /// again) and its original container answers there, or the reason says
    /// why it does not. `reason` is what failed. Unlike
    /// [`Self::HostPortNotApplied`], the edited port is not stored: a client
    /// keeps it as an unsaved edit and sends it again to retry (#2555
    /// review). An image edited with the port is stored as it was too
    /// (`restored_image`, empty for the engine's default), which its
    /// original container runs.
    #[error(
        "The edited host port of service '{service}' was rolled back: it is stored with {}{} \
         again, where its container '{container}' was. What failed: {reason}. Save the port \
         again to retry",
        restored_ports_text(restored),
        restored_image_text(restored_image.as_deref())
    )]
    PortChangeRolledBack {
        service: String,
        container: String,
        restored: std::collections::BTreeMap<String, String>,
        /// Boxed: keeps every engine error within the size clippy allows
        /// for an `Err` variant.
        restored_image: Option<Box<str>>,
        reason: String,
    },

    /// An update that edited the environment overrides of a service on a
    /// worker failed after its container was stopped, with its original
    /// container back in place: the overrides were not applied, and the
    /// service is stored with its previous overrides again, the ones that
    /// container runs. A worker's container cannot be read from this server,
    /// so overrides left stored would look applied to a retry sending them
    /// again, which then answered 200 (#2555 review). `reason` is what
    /// failed. A client keeps the edit unsaved and sends it again to retry.
    #[error(
        "The edited environment overrides of service '{service}' were rolled back: it is \
         stored with its previous overrides again, the ones its container '{container}' runs. \
         What failed: {reason}. Save the overrides again to retry"
    )]
    EnvOverridesRolledBack {
        service: String,
        container: String,
        reason: String,
    },

    /// The image of a stopped service was upgraded (its replacement runs the
    /// new image, which is saved), but the replacement the engine started
    /// could not be stopped again, or not shown to be. The service is
    /// recorded `running`, as it is serving; the request fails so nobody
    /// reads it as the stopped service they had (#2555 review).
    #[error(
        "The image of service '{service}' was upgraded, but the service could not be stopped \
         again: its container '{container}' is running (or cannot be shown not to be) and the \
         service is recorded running. Stop the service to have it stopped"
    )]
    UpgradedButNotStopped { service: String, container: String },

    /// An update replaced a service's container (another container than
    /// the original now holds its name), then failed: storing what the
    /// replacement runs with, starting it, or anything else after the
    /// replacement. The change is live and is not rolled back: `stored` are
    /// the host ports the replacement publishes, as stored after the failure
    /// (empty when they could not be stored either). `reason` is what failed,
    /// and what the service is recorded as (#2555 review).
    #[error(
        "The update of service '{service}' was applied: its container '{container}' was \
         replaced by one created from the new configuration, but the update did not complete: \
         {reason}. {}",
        applied_ports_text(stored)
    )]
    AppliedButNotRecorded {
        service: String,
        container: String,
        stored: std::collections::BTreeMap<String, String>,
        reason: String,
    },

    /// The control plane was about to connect to a managed service with its
    /// credentials, at the host port the service is stored with, and could
    /// not confirm that its own container answers there: the container is
    /// not running, could not be inspected, or does not publish that port
    /// (#2555 review). Nothing was connected to; whatever else may listen on
    /// that port never sees the credentials.
    #[error(
        "Service '{service}' was not connected to: {reason}. Its container '{container}' must be \
         running and publish the stored host port before Temps uses its credentials there"
    )]
    EndpointNotVerified {
        service: String,
        container: String,
        reason: String,
    },

    #[error(transparent)]
    RestoreCancelled(#[from] RestoreCancelled),

    #[error(transparent)]
    StagedRestoreStillRunning(#[from] StagedRestoreStillRunning),

    #[error(transparent)]
    UpgradeRejected(#[from] PostgresUpgradeRejected),

    #[error(transparent)]
    RestartNotConfirmed(#[from] PostgresRestartNotConfirmed),

    #[error(transparent)]
    SandboxNamespace(#[from] SandboxNamespaceConflict),
}

impl From<RecreateGuardError> for EngineError {
    fn from(error: RecreateGuardError) -> Self {
        Self::RecreateGuard(Box::new(error))
    }
}

impl From<temps_service_protocol::ServiceTypeParseError> for EngineError {
    fn from(error: temps_service_protocol::ServiceTypeParseError) -> Self {
        Self::invalid_value(
            "service",
            format!("Invalid service type: {}", error.service_type),
        )
    }
}

impl EngineError {
    pub fn invalid_input(service: impl Into<String>, reason: impl AsRef<str>) -> Self {
        Self::InvalidInput {
            service: service.into(),
            reason: redact_secrets(reason.as_ref()),
        }
    }

    pub fn invalid_value(engine: &'static str, reason: impl AsRef<str>) -> Self {
        Self::InvalidValue {
            engine,
            reason: redact_secrets(reason.as_ref()),
        }
    }

    pub fn unsupported(
        service: impl Into<String>,
        service_type: ServiceType,
        operation: &'static str,
    ) -> Self {
        Self::Unsupported {
            service: service.into(),
            service_type,
            operation,
        }
    }

    pub fn not_found(service: impl Into<String>, resource: impl AsRef<str>) -> Self {
        Self::NotFound {
            service: service.into(),
            resource: redact_secrets(resource.as_ref()),
        }
    }

    pub fn conflict(service: impl Into<String>, reason: impl AsRef<str>) -> Self {
        Self::Conflict {
            service: service.into(),
            reason: redact_secrets(reason.as_ref()),
        }
    }

    pub fn not_initialized(service: impl Into<String>, reason: impl AsRef<str>) -> Self {
        Self::NotInitialized {
            service: service.into(),
            reason: redact_secrets(reason.as_ref()),
        }
    }

    pub fn connection(service: impl Into<String>, reason: impl AsRef<str>) -> Self {
        Self::ConnectionFailed {
            service: service.into(),
            reason: redact_secrets(reason.as_ref()),
        }
    }

    pub fn failed(service: impl Into<String>, reason: impl AsRef<str>) -> Self {
        Self::OperationFailed {
            service: service.into(),
            reason: redact_secrets(reason.as_ref()),
        }
    }

    pub fn engine_failure(engine: &'static str, reason: impl AsRef<str>) -> Self {
        Self::EngineFailure {
            engine,
            reason: redact_secrets(reason.as_ref()),
        }
    }

    pub fn container_exec(container: impl Into<String>, reason: impl AsRef<str>) -> Self {
        Self::ContainerExec {
            container: container.into(),
            reason: redact_secrets(reason.as_ref()),
        }
    }

    /// Whether the caller can act on this error (the request, not the server,
    /// is what has to change). The manager keeps these typed so they reach the
    /// client with their own status; every other error stays a 500.
    pub fn is_client_error(&self) -> bool {
        Problem::from(self).status_code.is_client_error()
    }
}

impl From<&EngineError> for Problem {
    fn from(error: &EngineError) -> Self {
        let (status, title) = match error {
            EngineError::InvalidInput { .. } | EngineError::InvalidValue { .. } => {
                (StatusCode::BAD_REQUEST, "Invalid Service Request")
            }
            EngineError::Unsupported { .. } => (StatusCode::BAD_REQUEST, "Operation Not Supported"),
            EngineError::UpgradeRejected(_) => (StatusCode::BAD_REQUEST, "Upgrade Rejected"),
            EngineError::NotFound { .. } => (StatusCode::NOT_FOUND, "Service Resource Not Found"),
            EngineError::Conflict { .. } => (StatusCode::CONFLICT, "Service Conflict"),
            EngineError::RestoreCancelled(_) => (StatusCode::CONFLICT, "Restore Cancelled"),
            EngineError::RestartNotConfirmed(_) => (StatusCode::CONFLICT, "Restart Not Confirmed"),
            EngineError::SandboxNamespace(_) => {
                (StatusCode::CONFLICT, "Database Belongs To Something Else")
            }
            EngineError::RecreateGuard(guard) if guard.is_refusal() => {
                (StatusCode::CONFLICT, "Change Would Lose Data")
            }
            EngineError::RecreateGuard(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Container Replacement Failed",
            ),
            EngineError::EnvOverridesNotApplied { .. } => {
                (StatusCode::CONFLICT, "Environment Overrides Not Applied")
            }
            EngineError::HostPortNotApplied { .. } => {
                (StatusCode::CONFLICT, "Host Port Not Applied")
            }
            EngineError::UpgradedButNotStopped { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Upgrade Applied, Service Not Stopped",
            ),
            EngineError::PortChangeRolledBack { .. } => {
                (StatusCode::CONFLICT, PORT_CHANGE_ROLLED_BACK_TITLE)
            }
            EngineError::EnvOverridesRolledBack { .. } => {
                (StatusCode::CONFLICT, "Environment Overrides Rolled Back")
            }
            EngineError::AppliedButNotRecorded { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Update Applied, Not Completed",
            ),
            EngineError::EndpointNotVerified { .. } => {
                (StatusCode::CONFLICT, "Service Endpoint Not Verified")
            }
            EngineError::StagedRestoreStillRunning(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Staged Restore Still Running",
            ),
            EngineError::NotInitialized { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Service Not Initialized")
            }
            EngineError::ConnectionFailed { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Service Connection Failed",
            ),
            EngineError::TargetUnreachable { .. } => {
                (StatusCode::BAD_GATEWAY, "Backup Target Unreachable")
            }
            EngineError::OperationFailed { .. }
            | EngineError::EngineFailure { .. }
            | EngineError::ContainerExec { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Service Operation Failed",
            ),
            EngineError::ManagedS3(
                ManagedS3Error::UnsupportedBackend { .. }
                | ManagedS3Error::BackendNotAString { .. }
                | ManagedS3Error::DeprecatedBackend
                | ManagedS3Error::BucketsNotAList { .. }
                | ManagedS3Error::InvalidBucketName { .. }
                | ManagedS3Error::TooManyBuckets { .. }
                | ManagedS3Error::InvalidConfig { .. }
                | ManagedS3Error::Unsupported { .. },
            ) => (StatusCode::BAD_REQUEST, "Invalid Managed Storage Request"),
            EngineError::ManagedS3(
                ManagedS3Error::Admin { .. }
                | ManagedS3Error::NotReady { .. }
                | ManagedS3Error::Docker { .. }
                | ManagedS3Error::Mirror { .. },
            ) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Managed Storage Operation Failed",
            ),
            EngineError::RestoreStaging(_) | EngineError::DockerUtil(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Restore Transfer Failed")
            }
            EngineError::Docker(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Docker Operation Failed")
            }
            EngineError::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "I/O Operation Failed"),
            EngineError::Json(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Invalid Stored Data"),
            EngineError::Database(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database Operation Failed",
            ),
            EngineError::Encryption(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Credential Operation Failed",
            ),
        };
        let problem = problemdetails::new(status)
            .with_title(title)
            .with_detail(redact_secrets(&error.to_string()));
        // Which ports are stored again, as structured data: a client keeps
        // its edit of them unsaved, and never reads the detail.
        // `restored_parameters` adds an image edited with them, stored as it
        // was too, so a retry sends it again (#2555 review).
        let EngineError::PortChangeRolledBack {
            restored,
            restored_image,
            ..
        } = error
        else {
            return problem;
        };
        let ports: serde_json::Map<String, serde_json::Value> = restored
            .iter()
            .map(|(parameter, port)| (parameter.clone(), serde_json::Value::String(port.clone())))
            .collect();
        let mut parameters = ports.clone();
        if let Some(image) = restored_image {
            parameters.insert(
                "docker_image".to_string(),
                serde_json::Value::String(image.to_string()),
            );
        }
        problem
            .with_value("restored_ports", serde_json::Value::Object(ports))
            .with_value("restored_parameters", serde_json::Value::Object(parameters))
    }
}

/// The Problem title of [`EngineError::PortChangeRolledBack`]: a client tells
/// a rolled-back port (stored as before) from a saved edit by it.
pub const PORT_CHANGE_ROLLED_BACK_TITLE: &str = "Port Change Rolled Back";

/// What [`EngineError::AppliedButNotRecorded`] says about the host ports
/// stored for the replacement.
fn applied_ports_text(stored: &std::collections::BTreeMap<String, String>) -> String {
    if stored.is_empty() {
        "The host ports its container publishes could not be stored either, so the stored \
         ports may not match the container"
            .to_string()
    } else {
        format!(
            "It is stored with the host ports its container publishes ({})",
            restored_ports_text(stored)
        )
    }
}

/// `, and image 'mariadb:11.4'`: the image a rolled-back edit stored again.
fn restored_image_text(image: Option<&str>) -> String {
    match image {
        None => String::new(),
        Some("") => ", and the engine's default image,".to_string(),
        Some(image) => format!(", and image '{image}',"),
    }
}

/// `port 5432, admin_port 3903`: each restored host port parameter and its
/// value.
fn restored_ports_text(restored: &std::collections::BTreeMap<String, String>) -> String {
    restored
        .iter()
        .map(|(parameter, port)| format!("{parameter} {port}"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl From<EngineError> for Problem {
    fn from(error: EngineError) -> Self {
        Problem::from(&error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cr3t-pw";

    fn status(error: EngineError) -> StatusCode {
        Problem::from(error).status_code
    }

    /// Review of #2555: a rolled-back port is told apart from a saved edit
    /// by its title, and the ports stored again are structured data.
    #[test]
    fn a_rolled_back_port_is_its_own_conflict_naming_the_restored_ports() {
        let problem = Problem::from(EngineError::PortChangeRolledBack {
            service: "media".to_string(),
            container: "garage-media".to_string(),
            restored: std::collections::BTreeMap::from([
                ("admin_port".to_string(), "3903".to_string()),
                ("port".to_string(), "3900".to_string()),
            ]),
            restored_image: None,
            reason: "inspecting its container failed".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_value(&problem.body).expect("a problem body");
        assert_eq!(body["title"], PORT_CHANGE_ROLLED_BACK_TITLE, "{body}");
        assert_eq!(
            body["restored_ports"],
            serde_json::json!({ "admin_port": "3903", "port": "3900" }),
            "{body}"
        );
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("admin_port 3903, port 3900"), "{detail}");
    }

    /// Review of #2555: a port and image edit that was rolled back stored
    /// both as they were, but the 409 named only the ports, so a client kept
    /// the image it sent as saved and a retry silently dropped it. The image
    /// stored again is in `restored_parameters`, with the ports.
    #[test]
    fn a_rolled_back_image_is_named_with_the_ports() {
        let problem = Problem::from(EngineError::PortChangeRolledBack {
            service: "orders".to_string(),
            container: "mariadb-orders".to_string(),
            restored: std::collections::BTreeMap::from([("port".to_string(), "3306".to_string())]),
            restored_image: Some("mariadb:11.4".into()),
            reason: "creating the replacement failed".to_string(),
        });
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_value(&problem.body).expect("a problem body");
        assert_eq!(
            body["restored_parameters"],
            serde_json::json!({ "port": "3306", "docker_image": "mariadb:11.4" }),
            "{body}"
        );
        assert_eq!(
            body["restored_ports"],
            serde_json::json!({ "port": "3306" }),
            "older clients read the ports alone: {body}"
        );
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("image 'mariadb:11.4'"), "{detail}");
    }

    #[test]
    fn invalid_input_is_a_400_naming_the_service() {
        let error = EngineError::invalid_input("orders", "Missing port parameter");
        assert!(error.to_string().contains("orders"), "{error}");
        assert_eq!(status(error), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn invalid_value_is_a_400() {
        let error = EngineError::invalid_value("MariaDB", "password too long");
        assert_eq!(status(error), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn unsupported_is_a_400_naming_the_operation_and_service() {
        let error = EngineError::unsupported("orders", ServiceType::Redis, "Cluster mode");
        let message = error.to_string();
        assert!(
            message.contains("Cluster mode") && message.contains("orders"),
            "{message}"
        );
        assert_eq!(status(error), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn upgrade_rejected_is_a_400() {
        let error = EngineError::from(PostgresUpgradeRejected::Downgrade { from: 17, to: 16 });
        assert_eq!(status(error), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn not_found_is_a_404_naming_the_resource() {
        let error = EngineError::not_found("orders", "Imported container 'pg' not found");
        assert!(error.to_string().contains("'pg'"), "{error}");
        assert_eq!(status(error), StatusCode::NOT_FOUND);
    }

    #[test]
    fn conflict_is_a_409() {
        let error = EngineError::conflict("orders", "a service with that name already exists");
        assert_eq!(status(error), StatusCode::CONFLICT);
    }

    #[test]
    fn restore_cancelled_is_a_409() {
        let error = EngineError::from(RestoreCancelled {
            target: "postgres-orders".into(),
        });
        assert_eq!(status(error), StatusCode::CONFLICT);
    }

    #[test]
    fn restart_not_confirmed_is_a_409() {
        let error = EngineError::from(PostgresRestartNotConfirmed {
            service_name: "orders".into(),
        });
        assert_eq!(status(error), StatusCode::CONFLICT);
    }

    #[test]
    fn sandbox_namespace_conflict_is_a_409() {
        let conflict = crate::sandbox_namespace::check_deployment_database(
            "MariaDB",
            "orders",
            Some("the sandbox user exists".to_string()),
        )
        .unwrap_err();
        assert_eq!(status(EngineError::from(conflict)), StatusCode::CONFLICT);
    }

    #[test]
    fn a_recreate_refusal_is_a_409_and_a_failed_recreate_a_500() {
        let engine = super::super::recreate_guard::ManagedEngine::Postgres;
        let refusal = RecreateGuardError::DataInContainerLayer {
            engine,
            service: "orders".into(),
            container: "postgres-orders".into(),
            operation: "a test".into(),
            data_dir: "/data".into(),
        };
        assert_eq!(status(EngineError::from(refusal)), StatusCode::CONFLICT);
        let failure = RecreateGuardError::DataNotPreserved {
            engine,
            service: "orders".into(),
            container: "postgres-orders".into(),
            operation: "a test".into(),
            reason: "identity changed".into(),
            rollback: "rolled back".into(),
            original_in_place: true,
        };
        assert_eq!(
            status(EngineError::from(failure)),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn managed_storage_validation_is_a_400_and_its_failures_a_500() {
        assert_eq!(
            status(EngineError::from(ManagedS3Error::DeprecatedBackend)),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(EngineError::from(ManagedS3Error::Mirror {
                service: "orders".into(),
                operation: "list".into(),
                reason: "timed out".into(),
            })),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn server_side_failures_stay_500s() {
        let failures = vec![
            EngineError::not_initialized("orders", "Redis not configured"),
            EngineError::connection("orders", "connection refused"),
            EngineError::failed("orders", "Failed to pull image"),
            EngineError::engine_failure("MariaDB", "decompression failed"),
            EngineError::container_exec("postgres-orders", "exited with code 1"),
            EngineError::from(bollard::errors::Error::RequestTimeoutError),
            EngineError::from(std::io::Error::other("disk full")),
            EngineError::from(serde_json::from_str::<u8>("x").unwrap_err()),
            EngineError::from(sea_orm::DbErr::Custom("gone".into())),
            EngineError::from(StagedRestoreStillRunning {
                target: "postgres-orders".into(),
                reason: "docker unreachable".into(),
            }),
        ];
        for error in failures {
            let shown = error.to_string();
            assert_eq!(status(error), StatusCode::INTERNAL_SERVER_ERROR, "{shown}");
        }
    }

    #[test]
    fn only_errors_the_caller_can_act_on_count_as_client_errors() {
        assert!(EngineError::invalid_input("orders", "bad").is_client_error());
        assert!(EngineError::not_found("orders", "gone").is_client_error());
        assert!(EngineError::conflict("orders", "busy").is_client_error());
        assert!(!EngineError::failed("orders", "broke").is_client_error());
        assert!(!EngineError::connection("orders", "refused").is_client_error());
    }

    #[test]
    fn a_problem_carries_the_message_as_its_detail() {
        let problem = Problem::from(EngineError::not_found("orders", "backup 7"));
        assert_eq!(
            problem.body.get("detail").and_then(|v| v.as_str()),
            Some("Service 'orders': backup 7")
        );
    }

    fn assert_no_secret(error: &EngineError) {
        let display = error.to_string();
        let debug = format!("{error:?}");
        assert!(!display.contains(SECRET), "Display leaked: {display}");
        assert!(!debug.contains(SECRET), "Debug leaked: {debug}");
        let body = serde_json::to_string(&Problem::from(error).body).unwrap();
        assert!(!body.contains(SECRET), "Problem leaked: {body}");
    }

    /// Text a driver may build from the URL it was given, through every
    /// constructor that takes free-form text.
    #[test]
    fn no_constructor_lets_a_connection_string_or_password_pair_through() {
        for text in [
            format!("connect redis://default:{SECRET}@10.0.0.1:6379/0 failed"),
            format!("connect postgres://app:{SECRET}@db:5432/app: refused"),
            format!("connect mongodb://root:{SECRET}@db:27017/?authSource=admin failed"),
            format!("connect mysql://root:{SECRET}@db:3306/app failed"),
            format!("connect failed: host=db user=app password={SECRET}"),
            format!("connect failed: password: {SECRET}"),
        ] {
            for error in [
                EngineError::connection("orders", &text),
                EngineError::invalid_input("orders", &text),
                EngineError::invalid_value("Redis", &text),
                EngineError::not_found("orders", &text),
                EngineError::conflict("orders", &text),
                EngineError::not_initialized("orders", &text),
                EngineError::failed("orders", &text),
                EngineError::engine_failure("Redis", &text),
                EngineError::container_exec("redis-orders", &text),
            ] {
                assert_no_secret(&error);
            }
        }
    }

    /// The real drivers, refused on a closed loopback port with a password in
    /// the URL: what they report must not bring the password along.
    #[tokio::test]
    async fn real_driver_connection_failures_carry_no_secret() {
        let redis_error = redis::Client::open(format!("redis://:{SECRET}@127.0.0.1:1/0"))
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .map(|_| ())
            .unwrap_err();
        assert_no_secret(&EngineError::connection("orders", redis_error.to_string()));

        let postgres_error = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect(&format!("postgres://app:{SECRET}@127.0.0.1:1/app"))
            .await
            .map(|_| ())
            .unwrap_err();
        assert_no_secret(&EngineError::connection(
            "orders",
            postgres_error.to_string(),
        ));

        let mysql_error = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect(&format!("mysql://root:{SECRET}@127.0.0.1:1/app"))
            .await
            .map(|_| ())
            .unwrap_err();
        assert_no_secret(&EngineError::connection("orders", mysql_error.to_string()));

        let mongo_error = mongodb::options::ClientOptions::parse(format!(
            "mongodb://root:{SECRET}@127.0.0.1:1/?authMechanism=NOT-A-MECHANISM"
        ))
        .await
        .map(|_| ())
        .unwrap_err();
        assert_no_secret(&EngineError::connection("orders", mongo_error.to_string()));
    }
}
