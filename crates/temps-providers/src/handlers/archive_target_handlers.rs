// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "Test archive target" for a PostgreSQL service's continuous WAL archiving,
//! and whether its archiving alarms would notify anyone.
//!
//! ```text
//! POST /external-services/{id}/wal-archive/test            run WAL-G's write check (audited)
//! GET  /external-services/{id}/wal-archive/alarm-coverage  whether the archiving alarms reach a destination
//! ```
//!
//! WAL-G writes a small probe object to one fixed key in the service's own
//! WAL-G prefix, with exactly the settings `walg.env` holds, then tries to
//! remove it (best effort: a credential that may write but not delete still
//! passes, and the next check overwrites the same key). A target that
//! refuses is a `200` with `ok: false` and WAL-G's error, so the console can
//! show it next to the button.

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use temps_auth::{permission_guard, RequireAuth};
use temps_core::error_builder::internal_server_error;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

use crate::handlers::types::AppState;
use crate::services::{ArchiveTargetTestError, ArchiveTargetTestOutcome};

/// What WAL-G said about a service's archive target.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ArchiveTargetTestResponse {
    /// Whether WAL-G could write a probe object to the archive target, which
    /// is what `archive_command` needs. The object is never read back, and
    /// its removal afterwards is best effort: `ok` says nothing about read
    /// or delete permission.
    pub ok: bool,
    /// The S3 source WAL is archived to.
    pub s3_source_id: i32,
    pub s3_source_name: String,
    /// `AWS_ENDPOINT` exactly as WAL-G receives it.
    #[schema(example = "http://10.0.0.5:9000")]
    pub endpoint: String,
    /// `http`, `https`, or `aws` for AWS S3 itself.
    #[schema(example = "http")]
    pub scheme: String,
    /// Whether WAL-G uses path-style addressing.
    pub force_path_style: bool,
    /// Why path style has that value.
    #[schema(example = "forced: the endpoint is an IP address")]
    pub path_style_reason: String,
    /// A confirmation, or WAL-G's error with credentials redacted.
    pub message: String,
    /// Set when the running container's `walg.env` differs from these
    /// settings: PostgreSQL archives with that file, so archiving can be
    /// failing even when this check passes. Says how to fix it.
    pub live_settings_drift: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub checked_at: DateTime<Utc>,
}

impl From<ArchiveTargetTestOutcome> for ArchiveTargetTestResponse {
    fn from(outcome: ArchiveTargetTestOutcome) -> Self {
        Self {
            ok: outcome.ok,
            s3_source_id: outcome.s3_source_id,
            s3_source_name: outcome.s3_source_name,
            endpoint: outcome.endpoint,
            scheme: outcome.scheme,
            force_path_style: outcome.force_path_style,
            path_style_reason: outcome.path_style_reason,
            message: outcome.message,
            live_settings_drift: outcome.live_settings_drift,
            checked_at: outcome.checked_at,
        }
    }
}

impl From<ArchiveTargetTestError> for Problem {
    fn from(error: ArchiveTargetTestError) -> Self {
        match error {
            ArchiveTargetTestError::ServiceNotFound { .. } => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Service Not Found")
                    .with_detail(error.to_string())
            }
            ArchiveTargetTestError::UnsupportedEngine { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Not a PostgreSQL Service")
                    .with_detail(error.to_string())
            }
            ArchiveTargetTestError::Cluster { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("No Continuous Archiving On Clusters")
                .with_detail(error.to_string()),
            ArchiveTargetTestError::LocalWorkloadsDisabled { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Local Workloads Disabled")
                    .with_detail(error.to_string())
            }
            ArchiveTargetTestError::NotConfigured { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("WAL Archiving Not Configured")
                    // The backups section of the service page, where a
                    // backup turns archiving on.
                    .with_value("setup_path", "#backups")
                    .with_detail(error.to_string())
            }
            ArchiveTargetTestError::SourceNotFound { .. } => {
                problemdetails::new(StatusCode::CONFLICT)
                    .with_title("Archive Target Missing")
                    .with_detail(error.to_string())
            }
            ArchiveTargetTestError::WorkerNode { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Archive Target Check Not Available On Worker Nodes")
                .with_detail(error.to_string()),
            ArchiveTargetTestError::Decryption { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Archive Target Credentials Unreadable")
                    .with_detail(error.to_string())
            }
            ArchiveTargetTestError::Database { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Database Error")
                    .with_detail(error.to_string())
            }
            ArchiveTargetTestError::Engine { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Archive Target Check Could Not Run")
                    .with_detail(error.to_string())
            }
        }
    }
}

/// An operator ran the archive target check, which writes a probe object to
/// the service's WAL-G prefix and tries to remove it. Records the outcome and the
/// settings checked; never a credential.
#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceArchiveTargetTestedAudit {
    pub context: AuditContext,
    pub service_id: i32,
    pub s3_source_id: i32,
    pub ok: bool,
    pub endpoint: String,
    pub scheme: String,
    pub force_path_style: bool,
}

impl AuditOperation for ExternalServiceArchiveTargetTestedAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_ARCHIVE_TARGET_TESTED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[utoipa::path(
    tag = "External Services",
    post,
    path = "/external-services/{id}/wal-archive/test",
    params(("id" = i32, Path, description = "External service ID")),
    responses(
        (status = 200, description = "The check ran; `ok` says whether WAL-G could write to the archive target", body = ArchiveTargetTestResponse),
        (status = 400, description = "The service is not PostgreSQL", body = temps_core::problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Service not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 409, description = "Archiving is not set up, its S3 source is gone, the service runs on a worker node, it is a cluster (no continuous archiving), or local workloads are disabled", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "The check could not run", body = temps_core::problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn test_wal_archive_target(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    // The check writes (and tries to delete) an object in the service's
    // archive.
    permission_guard!(auth, ExternalServicesWrite);
    super::metrics_handlers::assert_service_permission_for_caller(
        id,
        &auth,
        &app_state,
        temps_auth::Permission::ExternalServicesWrite,
    )
    .await?;
    let outcome = app_state
        .external_service_manager
        .test_wal_archive_target(id)
        .await?;
    Ok(audited_response(&app_state, &auth, &metadata, id, outcome).await)
}

/// Audit a completed check, passed or refused, and build its response.
async fn audited_response(
    app_state: &AppState,
    auth: &temps_auth::AuthContext,
    metadata: &RequestMetadata,
    id: i32,
    outcome: ArchiveTargetTestOutcome,
) -> Json<ArchiveTargetTestResponse> {
    let audit = ExternalServiceArchiveTargetTestedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        service_id: id,
        s3_source_id: outcome.s3_source_id,
        ok: outcome.ok,
        endpoint: outcome.endpoint.clone(),
        scheme: outcome.scheme.clone(),
        force_path_style: outcome.force_path_style,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(
            service_id = id,
            "Failed to create audit log for a WAL archive target check: {}", e
        );
    }
    Json(ArchiveTargetTestResponse::from(outcome))
}

/// How many of a database's linked projects the alarm coverage asks about.
/// Linked to more, the rest are reported as not checked, never as covered.
const MAX_ALARM_COVERAGE_PROJECTS: usize = 20;

/// Whether a database's WAL archiving alarms would notify anyone.
///
/// Each enabled "WAL archiving failing" or "WAL backlog" rule of the service
/// raises a metric alert at the severity that rule stores, for one of the
/// projects the database is linked to, any of them, with no environment;
/// linked to none, it carries no project. A route for another severity,
/// filtered to other projects or to other kinds of notification does not
/// deliver it, so the answer holds only when every alarm that can be raised
/// has a destination, for every project it can be raised for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct WalAlarmCoverageResponse {
    /// Whether the alarms reach a destination whichever rule raises them and
    /// whichever linked project they are raised for.
    pub configured: bool,
    /// When `configured` is false: true when the alarms may still reach a
    /// destination (some of them have one, or not every case could be
    /// checked), false when they reach nobody.
    pub uncertain: bool,
    /// Whether the database is linked to a project. Linked to none, its
    /// alarms carry no project, and only a route without a project filter
    /// delivers them.
    pub linked: bool,
    /// Whether a WAL archiving alarm is raised at all: false when neither
    /// alert rule of the service is on. No route delivers an alarm that is
    /// never raised, so `configured` is false too, and `setup_path` leads to
    /// the service's alert rules instead of the notification routes.
    pub raised: bool,
    /// Why the alarms may not be delivered, when `configured` is false.
    pub reason: Option<String>,
    /// Console path that fixes the gap, when `configured` is false.
    pub setup_path: Option<String>,
}

impl WalAlarmCoverageResponse {
    /// Neither WAL archiving rule of service `service_id` is on; `linked`
    /// says whether it is linked to a project all the same.
    fn not_raised(service_id: i32, linked: bool) -> Self {
        Self {
            configured: false,
            uncertain: false,
            linked,
            raised: false,
            reason: Some(
                "No WAL archiving alert rule of this database is on, so no alarm is raised"
                    .to_string(),
            ),
            setup_path: Some(format!("/storage/{service_id}/monitoring")),
        }
    }

    /// From the destinations counted for each alarm that can be raised: one
    /// case per severity an enabled rule has and project the alarm can be
    /// raised for (a single "no project" per severity when `linked` is
    /// false). A count of `None` could not be established, and `unchecked`
    /// says the database is linked to more projects than were asked about:
    /// neither is ever read as covered.
    fn from_counts(
        linked: bool,
        cases: &[(temps_alarms::AlarmSeverity, Option<usize>)],
        unchecked: bool,
    ) -> Self {
        let uncovered: Vec<temps_alarms::AlarmSeverity> = cases
            .iter()
            .filter(|(_, count)| *count == Some(0))
            .map(|(severity, _)| *severity)
            .collect();
        let unknown = unchecked || cases.iter().any(|(_, count)| count.is_none());
        let configured = uncovered.is_empty() && !unknown;
        let nobody = !unknown && uncovered.len() == cases.len();
        let reason = if configured {
            None
        } else if uncovered.is_empty() {
            Some(
                "Could not check a notification destination for every project this database is linked to"
                    .to_string(),
            )
        } else {
            // The severities with no destination, each named once, and
            // whether any of them has one for another linked project.
            let mut severities: Vec<&'static str> = Vec::new();
            for severity in &uncovered {
                if !severities.contains(&severity.as_str()) {
                    severities.push(severity.as_str());
                }
            }
            let everywhere = cases
                .iter()
                .filter(|(severity, _)| uncovered.contains(severity))
                .all(|(_, count)| *count == Some(0));
            Some(format!(
                "No enabled notification route sends {} metric alerts to an enabled provider{}",
                severities.join(" or "),
                if everywhere {
                    ""
                } else {
                    " for some of the projects this database is linked to"
                }
            ))
        };
        Self {
            configured,
            uncertain: !configured && !nobody,
            linked,
            raised: true,
            reason,
            setup_path: (!configured).then(|| "/settings/notifications?tab=routes".to_string()),
        }
    }
}

/// What a WAL archiving alarm raised for `project_id` carries.
fn wal_alarm_scope(project_id: Option<i32>) -> temps_core::notifications::NotificationScope {
    temps_core::notifications::NotificationScope {
        project_id,
        environment_id: None,
        source: Some(temps_core::notifications::NotificationSource::MetricAlert),
    }
}

#[utoipa::path(
    tag = "External Services",
    get,
    path = "/external-services/{id}/wal-archive/alarm-coverage",
    operation_id = "getWalAlarmCoverage",
    params(("id" = i32, Path, description = "External service ID")),
    responses(
        (status = 200, description = "Whether the service's WAL archiving alarms would notify anyone", body = WalAlarmCoverageResponse),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Service not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_wal_alarm_coverage(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<Json<WalAlarmCoverageResponse>, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    crate::handlers::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state)
        .await?;
    // The severity each alarm is raised at is the one its rule stores now,
    // not the one the rules were first created with.
    let severities = app_state
        .external_service_manager
        .wal_alarm_severities(id)
        .await
        .map_err(|e| {
            error!(service_id = id, error = %e, "Failed to load the WAL archiving alert rules of a service for its alarm coverage");
            internal_server_error()
                .title("Failed to check alarm coverage")
                .detail(format!(
                    "Could not load the WAL archiving alert rules of service {id}"
                ))
                .build()
        })?;
    // Every linked project, also the ones this caller cannot list: the alarm
    // is raised for any of them. Only a yes or no about them is returned.
    let mut project_ids = app_state
        .external_service_manager
        .alarm_project_ids(id, MAX_ALARM_COVERAGE_PROJECTS as u64 + 1)
        .await
        .map_err(|e| {
            error!(service_id = id, error = %e, "Failed to load the linked projects of a service for its alarm coverage");
            internal_server_error()
                .title("Failed to check alarm coverage")
                .detail(format!(
                    "Could not load the projects service {id} is linked to"
                ))
                .build()
        })?;
    let unchecked = project_ids.len() > MAX_ALARM_COVERAGE_PROJECTS;
    project_ids.truncate(MAX_ALARM_COVERAGE_PROJECTS);
    let linked = !project_ids.is_empty();
    if severities.is_empty() {
        return Ok(Json(WalAlarmCoverageResponse::not_raised(id, linked)));
    }
    let raised_for: Vec<Option<i32>> = if linked {
        project_ids.into_iter().map(Some).collect()
    } else {
        vec![None]
    };
    // Every severity for every project, asked in one go: the notification
    // service answers them from one read of the routes, however many.
    let asked: Vec<(temps_alarms::AlarmSeverity, Option<i32>)> = severities
        .iter()
        .flat_map(|severity| raised_for.iter().map(|project_id| (*severity, *project_id)))
        .collect();
    let cases: Vec<(String, temps_core::notifications::NotificationScope)> = asked
        .iter()
        .map(|(severity, project_id)| (severity.as_str().to_string(), wal_alarm_scope(*project_id)))
        .collect();
    let counts = match app_state
        .notification_service
        .destination_counts(&cases)
        .await
    {
        Ok(counts) if counts.len() == cases.len() => counts,
        Ok(counts) => {
            tracing::warn!(
                service_id = id,
                asked = cases.len(),
                answered = counts.len(),
                "The destinations of a WAL archiving alarm were not counted for every case"
            );
            vec![None; cases.len()]
        }
        Err(e) => {
            tracing::warn!(service_id = id, error = %e, "Could not count the destinations of a WAL archiving alarm");
            vec![None; cases.len()]
        }
    };
    let counted: Vec<(temps_alarms::AlarmSeverity, Option<usize>)> = asked
        .iter()
        .zip(counts)
        .map(|((severity, _), count)| (*severity, count))
        .collect();
    Ok(Json(WalAlarmCoverageResponse::from_counts(
        linked, &counted, unchecked,
    )))
}

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/external-services/{id}/wal-archive/test",
            post(test_wal_archive_target),
        )
        .route(
            "/external-services/{id}/wal-archive/alarm-coverage",
            get(get_wal_alarm_coverage),
        )
}

#[derive(OpenApi)]
#[openapi(
    paths(test_wal_archive_target, get_wal_alarm_coverage),
    components(schemas(ArchiveTargetTestResponse, WalAlarmCoverageResponse))
)]
pub struct ArchiveTargetApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Mutex;
    use temps_auth::AuthContext;
    use temps_entities::{external_services, project_services};
    use tower::ServiceExt;

    #[derive(Clone, Default)]
    struct RecordingAuditLogger {
        operations: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.operations
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(operation.operation_type());
            Ok(())
        }
    }

    fn auth(role: temps_auth::Role) -> AuthContext {
        let now = Utc::now();
        let user = temps_entities::users::Model {
            id: 42,
            name: "Database Operator".to_string(),
            email: "operator@example.test".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        };
        AuthContext::new_session(user, role)
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "198.51.100.7".to_string(),
            user_agent: "archive-target-test".to_string(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://temps.example.test".to_string(),
            scheme: "https".to_string(),
            host: "temps.example.test".to_string(),
            is_secure: true,
        }
    }

    fn service(service_type: &str) -> external_services::Model {
        let mut model = crate::externalsvc::test_utils::create_mock_external_service(
            "orders".to_string(),
            service_type,
            "18",
        );
        model.id = 7;
        model.node_id = None;
        model.continuous_archive_s3_source_id = None;
        model
    }

    fn state(db: MockDatabase, audit: RecordingAuditLogger) -> Arc<AppState> {
        state_with_project_roles(db, audit, None)
    }

    fn state_with_project_roles(
        db: MockDatabase,
        audit: RecordingAuditLogger,
        project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    ) -> Arc<AppState> {
        state_with_policy(db, audit, project_access_checker, true)
    }

    fn state_with_policy(
        db: MockDatabase,
        audit: RecordingAuditLogger,
        project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
        local_workloads_enabled: bool,
    ) -> Arc<AppState> {
        state_with_notifications(
            db,
            audit,
            project_access_checker,
            local_workloads_enabled,
            Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        )
    }

    fn state_with_notifications(
        db: MockDatabase,
        audit: RecordingAuditLogger,
        project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
        local_workloads_enabled: bool,
        notification_service: Arc<dyn temps_core::notifications::NotificationService>,
    ) -> Arc<AppState> {
        state_on(
            Arc::new(db.into_connection()),
            audit,
            project_access_checker,
            local_workloads_enabled,
            notification_service,
        )
    }

    fn state_on(
        db: Arc<sea_orm::DatabaseConnection>,
        audit: RecordingAuditLogger,
        project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
        local_workloads_enabled: bool,
        notification_service: Arc<dyn temps_core::notifications::NotificationService>,
    ) -> Arc<AppState> {
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "archive-target-handler-test",
        ));
        let docker = Arc::new(temps_core::DockerHandle::disabled(
            "control-plane",
            "archive target handler test",
        ));
        let manager = Arc::new(crate::services::ExternalServiceManager::new_with_handle(
            db.clone(),
            encryption,
            docker,
            local_workloads_enabled,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        Arc::new(AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: Arc::new(audit),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker,
            application_network_reconciler: None,
            notification_service,
        })
    }

    /// The batches of cases the notification service was asked about, each
    /// case as its severity and project.
    type Asked = Vec<Vec<(String, Option<i32>)>>;

    /// Destinations per alarm that can be raised, by its severity and the
    /// project it is raised for; a case not listed cannot be counted. Every
    /// batch asked is recorded, and a count is only ever given for a batch.
    struct DestinationsByCase {
        counts: std::collections::HashMap<(&'static str, Option<i32>), usize>,
        batches: Mutex<Asked>,
    }

    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for DestinationsByCase {
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }

        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }

        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(true)
        }

        async fn destination_counts(
            &self,
            cases: &[(String, temps_core::notifications::NotificationScope)],
        ) -> Result<Vec<Option<usize>>, temps_core::notifications::NotificationError> {
            let mut batch = Vec::new();
            let mut counts = Vec::new();
            for (severity, scope) in cases {
                assert_eq!(scope.environment_id, None);
                assert_eq!(
                    scope.source,
                    Some(temps_core::notifications::NotificationSource::MetricAlert)
                );
                batch.push((severity.clone(), scope.project_id));
                counts.push(
                    self.counts
                        .iter()
                        .find(|((known, project_id), _)| {
                            *known == severity && *project_id == scope.project_id
                        })
                        .map(|(_, count)| *count),
                );
            }
            self.batches
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(batch);
            Ok(counts)
        }
    }

    /// The ownership check of an unlinked service's creator is not what is
    /// under test: an administrator's read, then the severities of the
    /// service's enabled WAL rules, then the linked projects.
    fn owned_then_linked(
        service: &external_services::Model,
        rule_severities: &[&str],
        project_ids: &[i32],
    ) -> MockDatabase {
        use sea_orm::IntoMockRow;
        let severities: Vec<_> = rule_severities
            .iter()
            .map(|severity| {
                std::collections::BTreeMap::from([("severity", sea_orm::Value::from(*severity))])
                    .into_mock_row()
            })
            .collect();
        let projects: Vec<_> = project_ids
            .iter()
            .map(|project_id| {
                std::collections::BTreeMap::from([(
                    "project_id",
                    sea_orm::Value::from(*project_id),
                )])
                .into_mock_row()
            })
            .collect();
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![service.clone()]])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([severities])
            .append_query_results([projects])
    }

    /// The coverage of a service whose enabled WAL rules store
    /// `rule_severities`, linked to `project_ids`, and every batch of cases
    /// the notification service was asked about.
    async fn alarm_coverage(
        rule_severities: &[&str],
        project_ids: &[i32],
        counts: &[((&'static str, Option<i32>), usize)],
    ) -> (StatusCode, serde_json::Value, Asked) {
        let notifications = Arc::new(DestinationsByCase {
            counts: counts.iter().copied().collect(),
            batches: Mutex::new(Vec::new()),
        });
        let app = state_with_notifications(
            owned_then_linked(&service("postgres"), rule_severities, project_ids),
            RecordingAuditLogger::default(),
            None,
            true,
            notifications.clone(),
        );
        let (status, body) = body_json(
            get_wal_alarm_coverage(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(app),
                Path(7),
            )
            .await,
        )
        .await;
        let asked = notifications.batches.lock().unwrap().clone();
        (status, body, asked)
    }

    /// Both rules as they are first created.
    const SEEDED: [&str; 2] = ["critical", "critical"];

    #[tokio::test]
    async fn the_alarm_coverage_route_requires_authentication() {
        let app = configure_routes().with_state(state(
            MockDatabase::new(DatabaseBackend::Postgres),
            RecordingAuditLogger::default(),
        ));
        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/external-services/7/wal-archive/alarm-coverage")
            .extension(metadata())
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn alarm_coverage_needs_permission_to_read_services() {
        let user = auth(temps_auth::Role::Admin).user.expect("a session user");
        let key = AuthContext::new_api_key(
            user,
            None,
            Some(vec![temps_auth::Permission::NotificationProvidersRead]),
            "no services".to_string(),
            1,
        );
        // No query results: any database access would be a 500.
        let app = state(
            MockDatabase::new(DatabaseBackend::Postgres),
            RecordingAuditLogger::default(),
        );
        let (status, body) =
            body_json(get_wal_alarm_coverage(RequireAuth(key), State(app), Path(7)).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body["detail"].is_string(), "Problem Details body: {body}");
    }

    /// Neither the alert rules nor the linked projects could be read: the
    /// answer says which, and is a typed problem like any other error.
    #[tokio::test]
    async fn alarm_coverage_that_cannot_be_read_is_a_typed_problem() {
        use sea_orm::IntoMockRow;
        let failed = || sea_orm::DbErr::Custom("connection lost".to_string());
        let owned = || {
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service("postgres")]])
                .append_query_results([Vec::<project_services::Model>::new()])
        };
        let severity =
            std::collections::BTreeMap::from([("severity", sea_orm::Value::from("critical"))])
                .into_mock_row();
        for (db, what) in [
            (
                owned().append_query_errors([failed()]),
                "alert rules of service 7",
            ),
            (
                owned()
                    .append_query_results([vec![severity]])
                    .append_query_errors([failed()]),
                "projects service 7 is linked to",
            ),
        ] {
            let app = state(db, RecordingAuditLogger::default());
            let (status, body) = body_json(
                get_wal_alarm_coverage(
                    RequireAuth(auth(temps_auth::Role::Admin)),
                    State(app),
                    Path(7),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert_eq!(
                body["type"], "https://temps.sh/probs/internal-server-error",
                "{body}"
            );
            assert!(
                body["detail"].as_str().is_some_and(|d| d.contains(what)),
                "{body}"
            );
        }
    }

    /// The alarm is raised for any linked project, so one linked project
    /// without a destination is a warning however many others have one: the
    /// newest links being covered does not make the oldest one covered.
    #[tokio::test]
    async fn alarm_coverage_asks_about_every_linked_project() {
        let linked: Vec<i32> = (1..=21).rev().collect();
        let covered: Vec<((&'static str, Option<i32>), usize)> =
            (2..=20).map(|id| (("critical", Some(id)), 1)).collect();
        let mut some_uncovered = covered.clone();
        some_uncovered.push((("critical", Some(1)), 0));
        let (status, body, asked) = alarm_coverage(&SEEDED, &linked[1..], &some_uncovered).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(asked.len(), 1, "one read answers every project: {asked:?}");
        assert_eq!(asked[0].len(), 20, "every linked project is asked about");
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(body["uncertain"], true, "{body}");
        assert_eq!(body["linked"], true, "{body}");
        assert_eq!(body["raised"], true, "{body}");
        assert_eq!(body["setup_path"], "/settings/notifications?tab=routes");
        assert!(
            body["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("some of the projects")),
            "{body}"
        );

        let mut all_covered = covered.clone();
        all_covered.push((("critical", Some(1)), 2));
        let (_, body, _) = alarm_coverage(&SEEDED, &linked[1..], &all_covered).await;
        assert_eq!(body["configured"], true, "{body}");
        assert_eq!(body["uncertain"], false, "{body}");
        assert!(
            body["reason"].is_null() && body["setup_path"].is_null(),
            "{body}"
        );

        // Linked to more projects than are asked about: never "covered".
        all_covered.push((("critical", Some(21)), 1));
        let (_, body, asked) = alarm_coverage(&SEEDED, &linked, &all_covered).await;
        assert_eq!(asked[0].len(), MAX_ALARM_COVERAGE_PROJECTS);
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(body["uncertain"], true, "{body}");
    }

    #[tokio::test]
    async fn alarm_coverage_of_an_unlinked_database_asks_about_no_project() {
        let (status, body, asked) = alarm_coverage(&SEEDED, &[], &[(("critical", None), 0)]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(asked, vec![vec![("critical".to_string(), None)]]);
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(body["uncertain"], false, "it reaches nobody: {body}");
        assert_eq!(body["linked"], false, "{body}");

        let (_, body, _) = alarm_coverage(&SEEDED, &[], &[(("critical", None), 3)]).await;
        assert_eq!(body["configured"], true, "{body}");

        // A count that cannot be established is not a "yes".
        let (_, body, _) = alarm_coverage(&SEEDED, &[4], &[]).await;
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(body["uncertain"], true, "{body}");
        assert!(
            body["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("Could not check")),
            "{body}"
        );
    }

    /// A route for critical alerts only, for project 3.
    const CRITICAL_ONLY: [((&str, Option<i32>), usize); 2] =
        [(("critical", Some(3)), 1), (("warning", Some(3)), 0)];

    /// Coverage is about the severity the rules store now. Both retuned to
    /// warning, a route for critical alerts delivers neither alarm.
    #[tokio::test]
    async fn alarm_coverage_asks_at_the_severity_the_rules_store() {
        let (status, body, asked) =
            alarm_coverage(&["warning", "Warning"], &[3], &CRITICAL_ONLY).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(asked, vec![vec![("warning".to_string(), Some(3))]]);
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(
            body["uncertain"], false,
            "neither alarm is delivered: {body}"
        );
        assert_eq!(
            body["reason"],
            "No enabled notification route sends warning metric alerts to an enabled provider",
            "{body}"
        );
    }

    /// The two rules are retuned independently: one at each severity, both
    /// are asked about, and the one without a destination is the one named.
    #[tokio::test]
    async fn alarm_coverage_counts_each_rules_own_severity() {
        let (_, body, asked) = alarm_coverage(&["warning", "critical"], &[3], &CRITICAL_ONLY).await;
        assert_eq!(
            asked,
            vec![vec![
                ("warning".to_string(), Some(3)),
                ("critical".to_string(), Some(3)),
            ]]
        );
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(
            body["uncertain"], true,
            "one of the two is delivered: {body}"
        );
        assert_eq!(
            body["reason"],
            "No enabled notification route sends warning metric alerts to an enabled provider",
            "{body}"
        );
    }

    /// The reverse: rules at warning with a route for warnings are covered,
    /// although nothing delivers a critical alert.
    #[tokio::test]
    async fn alarm_coverage_does_not_ask_for_a_severity_no_rule_has() {
        let warning_only = [(("critical", Some(3)), 0), (("warning", Some(3)), 1)];
        let (_, body, asked) = alarm_coverage(&["warning", "warning"], &[3], &warning_only).await;
        assert_eq!(asked, vec![vec![("warning".to_string(), Some(3))]]);
        assert_eq!(body["configured"], true, "{body}");
        assert!(body["reason"].is_null(), "{body}");
    }

    /// With neither rule on no alarm is raised: that is what is said, not
    /// that a route is missing, and not that someone is notified.
    #[tokio::test]
    async fn alarm_coverage_says_when_no_rule_raises_an_alarm() {
        let (status, body, asked) = alarm_coverage(&[], &[3], &CRITICAL_ONLY).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(asked.is_empty(), "nothing to ask about: {asked:?}");
        assert_eq!(body["raised"], false, "{body}");
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(body["uncertain"], false, "{body}");
        assert_eq!(body["setup_path"], "/storage/7/monitoring", "{body}");
        assert!(
            body["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("no alarm is raised")),
            "{body}"
        );
        // Whether the database is linked does not depend on its rules.
        assert_eq!(body["linked"], true, "{body}");
        let (_, body, _) = alarm_coverage(&[], &[], &CRITICAL_ONLY).await;
        assert_eq!(body["raised"], false, "{body}");
        assert_eq!(body["linked"], false, "{body}");
    }

    /// Two severities for twenty projects are forty cases, asked in one
    /// batch: the route table is read once, not once per case.
    #[tokio::test]
    async fn alarm_coverage_asks_every_case_in_one_batch() {
        let linked: Vec<i32> = (1..=20).collect();
        let counts: Vec<((&'static str, Option<i32>), usize)> = linked
            .iter()
            .flat_map(|id| [(("critical", Some(*id)), 1), (("warning", Some(*id)), 1)])
            .collect();
        let (_, body, asked) = alarm_coverage(&["critical", "warning"], &linked, &counts).await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].len(), 40);
        assert_eq!(body["configured"], true, "{body}");
    }

    /// Against the real tables: only a rule that is on counts, at the
    /// severity it stores, and switching both off raises no alarm.
    #[tokio::test]
    async fn alarm_coverage_reads_the_enabled_rules_of_the_service() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
        use temps_alarms::default_rules::{PG_ARCHIVING_FAILING_METRIC, PG_WAL_BACKLOG_METRIC};
        use temps_entities::monitoring_alert_rules;
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping WAL alarm coverage test: {error}");
                return;
            }
            Err(error) => panic!("WAL alarm coverage test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let stored = external_services::ActiveModel {
            name: Set("orders".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            topology: Set("standalone".to_string()),
            consecutive_health_failures: Set(0),
            metrics_enabled: Set(true),
            default_backup_provisioned: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert external service");
        let service_id = stored.id;
        temps_alarms::seed_default_rules(db.as_ref(), service_id, "postgres")
            .await
            .expect("seed the default rules");
        let set_rule = |metric: &'static str, severity: &'static str, enabled: bool| {
            let db = db.clone();
            async move {
                monitoring_alert_rules::Entity::update_many()
                    .col_expr(
                        monitoring_alert_rules::Column::Severity,
                        sea_orm::sea_query::Expr::value(severity),
                    )
                    .col_expr(
                        monitoring_alert_rules::Column::Enabled,
                        sea_orm::sea_query::Expr::value(enabled),
                    )
                    .filter(monitoring_alert_rules::Column::ServiceId.eq(service_id))
                    .filter(monitoring_alert_rules::Column::MetricName.eq(metric))
                    .exec(db.as_ref())
                    .await
                    .expect("update the rule");
            }
        };
        let coverage = |counts: Vec<((&'static str, Option<i32>), usize)>| {
            let db = db.clone();
            async move {
                let notifications = Arc::new(DestinationsByCase {
                    counts: counts.into_iter().collect(),
                    batches: Mutex::new(Vec::new()),
                });
                let app = state_on(
                    db,
                    RecordingAuditLogger::default(),
                    None,
                    true,
                    notifications.clone(),
                );
                let (status, body) = body_json(
                    get_wal_alarm_coverage(
                        RequireAuth(auth(temps_auth::Role::Admin)),
                        State(app),
                        Path(service_id),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                let asked = notifications.batches.lock().unwrap().clone();
                (body, asked)
            }
        };
        // A route for critical alerts that carry no project.
        let critical_only = vec![(("critical", None), 1), (("warning", None), 0)];

        // As seeded, both rules are critical: covered.
        let (body, asked) = coverage(critical_only.clone()).await;
        assert_eq!(asked, vec![vec![("critical".to_string(), None)]]);
        assert_eq!(body["configured"], true, "{body}");

        // The failing rule retuned to warning, the backlog rule switched off:
        // only the warning alarm is raised, and nothing delivers it.
        set_rule(PG_ARCHIVING_FAILING_METRIC, "warning", true).await;
        set_rule(PG_WAL_BACKLOG_METRIC, "critical", false).await;
        let (body, asked) = coverage(critical_only.clone()).await;
        assert_eq!(asked, vec![vec![("warning".to_string(), None)]]);
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(body["raised"], true, "{body}");

        // Both off: no alarm is raised, and nothing is asked.
        set_rule(PG_ARCHIVING_FAILING_METRIC, "warning", false).await;
        let (body, asked) = coverage(critical_only).await;
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(body["raised"], false, "{body}");
        assert_eq!(body["configured"], false, "{body}");
    }

    /// The ownership check, then the service lookup of the check itself.
    fn owned_then_loaded(service: &external_services::Model) -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![service.clone()]])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([vec![service.clone()]])
    }

    async fn body_json(
        result: Result<impl IntoResponse, Problem>,
    ) -> (StatusCode, serde_json::Value) {
        let response = match result {
            Ok(response) => response.into_response(),
            Err(problem) => problem.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn the_route_requires_authentication() {
        let app = configure_routes().with_state(state(
            MockDatabase::new(DatabaseBackend::Postgres),
            RecordingAuditLogger::default(),
        ));
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/external-services/7/wal-archive/test")
            .extension(metadata())
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn read_only_roles_cannot_run_the_check() {
        for role in [temps_auth::Role::Reader, temps_auth::Role::ApiReader] {
            let audit = RecordingAuditLogger::default();
            // No query results: any database access would be a 500, so a
            // 403 shows the refusal comes first.
            let app = state(MockDatabase::new(DatabaseBackend::Postgres), audit.clone());
            let (status, body) = body_json(
                test_wal_archive_target(
                    RequireAuth(auth(role.clone())),
                    State(app),
                    Path(7),
                    Extension(metadata()),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role:?}");
            assert!(body["detail"].is_string(), "Problem Details body: {body}");
            assert!(audit.operations.lock().unwrap().is_empty());
        }
    }

    /// Scoped project roles: a member of every project whose role there
    /// grants only reading external services.
    struct ReadOnlyProjectRole;

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for ReadOnlyProjectRole {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(true)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(Some(vec![
                temps_auth::Permission::ExternalServicesRead.to_string()
            ]))
        }
    }

    #[tokio::test]
    async fn a_read_only_role_in_the_linked_project_cannot_run_the_check() {
        let audit = RecordingAuditLogger::default();
        let svc = service("postgres");
        let link = project_services::Model {
            id: 1,
            project_id: 99,
            service_id: 7,
            database_provisioning_mode: "shared".into(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        // Only the ownership lookups: loading the service for the check
        // would run out of mock results and fail with a 500, not a 403.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![svc]])
            .append_query_results([vec![link]]);
        let app = state_with_project_roles(db, audit.clone(), Some(Arc::new(ReadOnlyProjectRole)));
        // An instance User holds ExternalServicesWrite and passes the
        // instance-level guard; the project role must still refuse.
        let (status, body) = body_json(
            test_wal_archive_target(
                RequireAuth(auth(temps_auth::Role::User)),
                State(app),
                Path(7),
                Extension(metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body["detail"].is_string(), "Problem Details body: {body}");
        assert!(audit.operations.lock().unwrap().is_empty());
    }

    fn checked_outcome(ok: bool) -> ArchiveTargetTestOutcome {
        ArchiveTargetTestOutcome {
            ok,
            s3_source_id: 3,
            s3_source_name: "archive".to_string(),
            endpoint: "http://10.0.0.5:9000".to_string(),
            scheme: "http".to_string(),
            force_path_style: true,
            path_style_reason: "Forced: the endpoint is an IP address".to_string(),
            message: if ok {
                "WAL-G wrote a probe object to the archive target".to_string()
            } else {
                "server gave HTTP response to HTTPS client".to_string()
            },
            live_settings_drift: None,
            checked_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn a_completed_check_is_audited_and_returned_passed_or_refused() {
        for ok in [true, false] {
            let audit = RecordingAuditLogger::default();
            let app = state(MockDatabase::new(DatabaseBackend::Postgres), audit.clone());
            let response = audited_response(
                &app,
                &auth(temps_auth::Role::Admin),
                &metadata(),
                7,
                checked_outcome(ok),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["ok"], ok);
            assert_eq!(body["endpoint"], "http://10.0.0.5:9000");
            assert_eq!(body["scheme"], "http");
            assert_eq!(body["force_path_style"], true);
            assert_eq!(body["s3_source_id"], 3);
            assert!(body["live_settings_drift"].is_null());
            assert!(body["checked_at"].as_str().unwrap().ends_with('Z'));
            assert_eq!(
                *audit.operations.lock().unwrap(),
                vec!["EXTERNAL_SERVICE_ARCHIVE_TARGET_TESTED".to_string()]
            );
        }
    }

    #[tokio::test]
    async fn without_docker_the_check_is_a_500_and_nothing_is_audited() {
        let audit = RecordingAuditLogger::default();
        let mut svc = service("postgres");
        svc.continuous_archive_s3_source_id = Some(3);
        let encryption =
            temps_core::EncryptionService::new_from_password("archive-target-handler-test");
        let now = Utc::now();
        let source = temps_entities::s3_sources::Model {
            id: 3,
            name: "archive".to_string(),
            bucket_name: "archive".to_string(),
            region: "us-east-1".to_string(),
            endpoint: Some("http://10.0.0.5:9000".to_string()),
            bucket_path: "pg".to_string(),
            access_key_id: encryption.encrypt_string("test-access").unwrap(),
            secret_key: encryption.encrypt_string("test-secret").unwrap(),
            session_token: None,
            credentials_expire_at: None,
            force_path_style: None,
            is_default: false,
            managed_by_cloud: false,
            lifecycle_reconcile_failed_at: None,
            lifecycle_reconcile_generation: 0,
            created_at: now,
            updated_at: now,
            backing_service_id: None,
            worker_credentials: temps_entities::s3_sources::WORKER_CREDENTIALS_SCOPED.to_string(),
        };
        let db = owned_then_loaded(&svc).append_query_results([vec![source]]);
        let app = state(db, audit.clone());
        let (status, body) = body_json(
            test_wal_archive_target(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(app),
                Path(7),
                Extension(metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(
            body["detail"].as_str().unwrap().contains("service 7"),
            "{body}"
        );
        assert!(audit.operations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_service_without_archiving_says_how_to_set_it_up() {
        let audit = RecordingAuditLogger::default();
        let app = state(owned_then_loaded(&service("postgres")), audit.clone());
        let (status, body) = body_json(
            test_wal_archive_target(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(app),
                Path(7),
                Extension(metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["title"], "WAL Archiving Not Configured");
        assert!(body["detail"].as_str().unwrap().contains("run a backup"));
        assert_eq!(body["setup_path"], "#backups");
        // Nothing was checked, so nothing is audited.
        assert!(audit.operations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_cluster_is_refused_before_any_container_is_touched() {
        let audit = RecordingAuditLogger::default();
        let mut cluster = service("postgres");
        cluster.topology = "cluster".to_string();
        // Even with a pinned source, the check never reaches the source,
        // Docker or a container.
        cluster.continuous_archive_s3_source_id = Some(3);
        let app = state(owned_then_loaded(&cluster), audit.clone());
        let (status, body) = body_json(
            test_wal_archive_target(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(app),
                Path(7),
                Extension(metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["title"], "No Continuous Archiving On Clusters");
        assert!(body["detail"]
            .as_str()
            .unwrap()
            .contains("service 7 is a cluster"));
        assert!(audit.operations.lock().unwrap().is_empty());
    }

    /// With local workloads disabled (and no Docker either), the operator
    /// sees the policy, not a capability error.
    #[tokio::test]
    async fn a_profile_without_local_workloads_is_refused_as_policy() {
        let audit = RecordingAuditLogger::default();
        let mut svc = service("postgres");
        svc.continuous_archive_s3_source_id = Some(3);
        let app = state_with_policy(owned_then_loaded(&svc), audit.clone(), None, false);
        let (status, body) = body_json(
            test_wal_archive_target(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(app),
                Path(7),
                Extension(metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["title"], "Local Workloads Disabled");
        assert!(body["detail"]
            .as_str()
            .unwrap()
            .contains("local workloads disabled"));
        assert!(audit.operations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_non_postgres_service_is_a_bad_request() {
        let app = state(
            owned_then_loaded(&service("redis")),
            RecordingAuditLogger::default(),
        );
        let (status, body) = body_json(
            test_wal_archive_target(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(app),
                Path(7),
                Extension(metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("'redis'"));
    }

    #[test]
    fn every_error_maps_to_a_problem_with_a_detail() {
        let cases = [
            (
                ArchiveTargetTestError::ServiceNotFound { service_id: 7 },
                StatusCode::NOT_FOUND,
            ),
            (
                ArchiveTargetTestError::WorkerNode {
                    service_id: 7,
                    node_id: 2,
                },
                StatusCode::CONFLICT,
            ),
            (
                ArchiveTargetTestError::Cluster { service_id: 7 },
                StatusCode::CONFLICT,
            ),
            (
                ArchiveTargetTestError::LocalWorkloadsDisabled { service_id: 7 },
                StatusCode::CONFLICT,
            ),
            (
                ArchiveTargetTestError::SourceNotFound {
                    service_id: 7,
                    s3_source_id: 3,
                },
                StatusCode::CONFLICT,
            ),
            (
                ArchiveTargetTestError::Engine {
                    service_id: 7,
                    reason: "Docker unavailable".to_string(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (error, expected) in cases {
            let detail = error.to_string();
            let response = Problem::from(error).into_response();
            assert_eq!(response.status(), expected, "{detail}");
        }
    }

    #[test]
    fn the_audit_entry_carries_no_credential() {
        let audit = ExternalServiceArchiveTargetTestedAudit {
            context: AuditContext {
                user_id: 42,
                ip_address: None,
                user_agent: "test".to_string(),
            },
            service_id: 7,
            s3_source_id: 3,
            ok: false,
            endpoint: "http://10.0.0.5:9000".to_string(),
            scheme: "http".to_string(),
            force_path_style: true,
        };
        let body = AuditOperation::serialize(&audit).unwrap();
        assert!(body.contains("http://10.0.0.5:9000"));
        assert!(!body.contains("secret"));
        assert_eq!(
            audit.operation_type(),
            "EXTERNAL_SERVICE_ARCHIVE_TARGET_TESTED"
        );
    }
}
