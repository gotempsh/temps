// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP surface of the insights API (ADR-126).
//!
//! Every endpoint is written for an agent: a stable `operation_id`, a
//! description that says what question it answers with an example, typed
//! responses, bounded windows and paginated lists.

pub mod ai_cost;
pub mod audit;
pub mod capabilities;
pub mod errors;
pub mod experiments;
pub mod exports;
pub mod funnels;
pub mod impact;
pub mod incidents;
pub mod persons;
pub mod retention;
#[cfg(test)]
mod route_coverage;
pub mod saved_insights;
pub mod what_changed;

use std::sync::Arc;

use axum::http::StatusCode;
use axum::Router;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditLogger, ProjectAccessChecker, RequestMetadata};
use utoipa::OpenApi;

use crate::ai_cost::AiCostService;
use crate::capabilities::CapabilityService;
use crate::error::InsightsError;
use crate::errors::ErrorImpactService;
use crate::experiments::ExperimentService;
use crate::exports::ExportService;
use crate::funnels::DropOffService;
use crate::impact::ImpactService;
use crate::incidents::IncidentImpactService;
use crate::persons::{PersonDeletionService, PersonService};
use crate::retention::RetentionService;
use crate::saved_insights::SavedInsightService;
use crate::what_changed::WhatChangedService;

/// `Retry-After` on a 429 for too many concurrent exports: a stalled
/// export frees its slot within a minute.
pub const BUSY_RETRY_AFTER_SECS: u64 = 60;

pub struct InsightsAppState {
    pub persons: Arc<PersonService>,
    pub deletions: Arc<PersonDeletionService>,
    pub capabilities: Arc<CapabilityService>,
    pub impact: Arc<ImpactService>,
    pub drop_off: Arc<DropOffService>,
    pub error_impact: Arc<ErrorImpactService>,
    pub experiments: Arc<ExperimentService>,
    pub ai_cost: Arc<AiCostService>,
    pub incidents: Arc<IncidentImpactService>,
    pub what_changed: Arc<WhatChangedService>,
    pub retention: Arc<RetentionService>,
    pub saved_insights: Arc<SavedInsightService>,
    pub exports: Arc<ExportService>,
    pub audit_service: Arc<dyn AuditLogger>,
    /// Team-based project access checker (`None` in plain OSS, where the
    /// guard is a no-op).
    pub project_access_checker: Option<Arc<dyn ProjectAccessChecker>>,
}

#[derive(OpenApi)]
#[openapi(
    tags(
        (name = "Insights", description = "Analytics joined with deployments, errors, revenue, flags, replays and AI cost, for agents"),
        (name = "Persons", description = "People behind visitors: search, profile, timeline, unlink and deletion"),
        (name = "Experiments", description = "A/B tests on flag variants, with results and safety checks that can stop them"),
    )
)]
pub struct InsightsApiDoc;

/// The whole insights API document: tags plus every feature's paths.
pub fn openapi() -> utoipa::openapi::OpenApi {
    let mut doc = InsightsApiDoc::openapi();
    doc.merge(persons::PersonsApiDoc::openapi());
    doc.merge(capabilities::CapabilitiesApiDoc::openapi());
    doc.merge(impact::ImpactApiDoc::openapi());
    doc.merge(funnels::FunnelsApiDoc::openapi());
    doc.merge(errors::ErrorsApiDoc::openapi());
    doc.merge(experiments::ExperimentsApiDoc::openapi());
    doc.merge(ai_cost::AiCostApiDoc::openapi());
    doc.merge(incidents::IncidentsApiDoc::openapi());
    doc.merge(what_changed::WhatChangedApiDoc::openapi());
    doc.merge(retention::RetentionApiDoc::openapi());
    doc.merge(saved_insights::SavedInsightsApiDoc::openapi());
    doc.merge(exports::ExportsApiDoc::openapi());
    doc
}

pub fn configure_routes() -> Router<Arc<InsightsAppState>> {
    Router::new()
        .merge(persons::routes())
        .merge(capabilities::routes())
        .merge(impact::routes())
        .merge(funnels::routes())
        .merge(errors::routes())
        .merge(experiments::routes())
        .merge(ai_cost::routes())
        .merge(incidents::routes())
        .merge(what_changed::routes())
        .merge(retention::routes())
        .merge(saved_insights::routes())
        .merge(exports::routes())
}

pub(crate) fn audit_context(
    auth: &temps_authz::AuthContext,
    metadata: &RequestMetadata,
) -> audit::AuditContext {
    audit::AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

impl From<InsightsError> for Problem {
    fn from(error: InsightsError) -> Self {
        match error {
            InsightsError::ProjectNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Project Not Found")
                .with_detail(error.to_string()),
            InsightsError::PersonNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Person Not Found")
                .with_detail(error.to_string()),
            InsightsError::VisitorNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Visitor Not Found")
                .with_detail(error.to_string()),
            InsightsError::DeletionNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Person Deletion Not Found")
                .with_detail(error.to_string()),
            InsightsError::ResourceNotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Not Found")
                .with_detail(error.to_string()),
            InsightsError::Validation { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Insights Request")
                .with_detail(error.to_string()),
            InsightsError::InvalidCursor { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Cursor")
                .with_detail(error.to_string()),
            InsightsError::Conflict { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("Conflict")
                .with_detail(error.to_string()),
            InsightsError::NotSupportedOnBackend { .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_title("Not Supported On This Storage Backend")
                    .with_detail(error.to_string())
            }
            InsightsError::NotConfigured { ref setup_path, .. } => {
                // The console route that fixes it, for a client to link to.
                let setup_path = setup_path.clone();
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_title("Not Configured")
                    .with_detail(error.to_string())
                    .with_value("setup_path", setup_path)
            }
            InsightsError::CookielessProject { feature, .. } => {
                problemdetails::new(StatusCode::UNPROCESSABLE_ENTITY)
                    .with_type(format!(
                        "https://temps.sh/probs/{}-unavailable-cookieless",
                        feature.to_lowercase().replace(' ', "-")
                    ))
                    .with_title("Unavailable In Cookieless Mode")
                    .with_detail(error.to_string())
            }
            // A stalled export frees its slot within a minute.
            InsightsError::Busy { .. } => problemdetails::new(StatusCode::TOO_MANY_REQUESTS)
                .with_title("Too Many Exports Running")
                .with_detail(error.to_string())
                .with_retry_after(BUSY_RETRY_AFTER_SECS),
            InsightsError::Database { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail(error.to_string())
            }
            InsightsError::ClickHouse { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("ClickHouse Error")
                    .with_detail(error.to_string())
            }
            InsightsError::Dependency { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Dependency Error")
                    .with_detail(error.to_string())
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Router harness shared by the handler tests.

    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
    use temps_authz::{AuthContext, Role};
    use temps_core::{AuditOperation, AuditResult};
    use tower::ServiceExt;

    use crate::common::StorageProfile;

    pub struct NoopAuditLogger;

    #[async_trait::async_trait]
    impl AuditLogger for NoopAuditLogger {
        async fn create_audit_log(&self, _operation: &dyn AuditOperation) -> AuditResult<()> {
            Ok(())
        }
    }

    /// Keeps every audit entry written, as `(operation, JSON)`.
    #[derive(Default)]
    pub struct RecordingAuditLogger {
        pub entries: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    }

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(&self, operation: &dyn AuditOperation) -> AuditResult<()> {
            let json = operation.serialize()?;
            let value = serde_json::from_str(&json).unwrap_or(serde_json::Value::String(json));
            self.entries
                .lock()
                .expect("audit entries")
                .push((operation.operation_type(), value));
            Ok(())
        }
    }

    pub fn test_user() -> temps_entities::users::Model {
        let now = chrono::Utc::now();
        temps_entities::users::Model {
            id: 1,
            name: "Test User".into(),
            email: "test@example.com".into(),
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
        }
    }

    /// Request traffic with 10,000 requests per window: 1% errors in a
    /// window that ends more than 36 hours ago, 2% in a later one.
    pub struct StubTraffic;

    #[async_trait::async_trait]
    impl crate::impact::RequestTraffic for StubTraffic {
        async fn window(
            &self,
            _project_id: i32,
            _start: chrono::DateTime<chrono::Utc>,
            end: chrono::DateTime<chrono::Utc>,
        ) -> Result<crate::impact::service::RequestWindow, String> {
            let earlier = end < chrono::Utc::now() - chrono::Duration::hours(36);
            Ok(crate::impact::service::RequestWindow {
                requests: 10_000,
                errors: if earlier { 100 } else { 200 },
                p95_ms: Some(120.0),
            })
        }
    }

    pub fn state(db: MockDatabase) -> Arc<InsightsAppState> {
        state_on(Arc::new(db.into_connection()))
    }

    /// The handlers' state, writing audit entries to `audit`.
    pub fn state_with_audit(
        db: MockDatabase,
        audit: Arc<dyn AuditLogger>,
    ) -> Arc<InsightsAppState> {
        let state = state_on(Arc::new(db.into_connection()));
        let mut state = Arc::try_unwrap(state).unwrap_or_else(|_| unreachable!("fresh state"));
        state.audit_service = audit;
        Arc::new(state)
    }

    /// The handlers' state over any connection, a real database included.
    pub fn state_on(db: Arc<DatabaseConnection>) -> Arc<InsightsAppState> {
        let goals = Arc::new(temps_analytics_funnels::goals::AnalyticsGoalService::new(
            db.clone(),
        ));
        let events =
            Arc::new(temps_analytics_events::services::AnalyticsEventsService::new(db.clone()));
        let impact = Arc::new(ImpactService::new(
            db.clone(),
            goals.clone(),
            events.clone(),
            Arc::new(StubTraffic),
        ));
        Arc::new(InsightsAppState {
            what_changed: Arc::new(WhatChangedService::new(
                db.clone(),
                impact.clone(),
                events.clone(),
                Arc::new(StubTraffic),
            )),
            retention: Arc::new(RetentionService::new(
                db.clone(),
                events.clone(),
                StorageProfile::postgres_only(),
            )),
            incidents: Arc::new(IncidentImpactService::new(db.clone(), impact.clone())),
            impact,
            drop_off: Arc::new(DropOffService::new(
                db.clone(),
                Arc::new(temps_analytics_funnels::services::FunnelService::new(
                    db.clone(),
                )),
                StorageProfile::postgres_only(),
            )),
            error_impact: Arc::new(ErrorImpactService::new(db.clone(), goals.clone())),
            experiments: Arc::new(ExperimentService::new(
                db.clone(),
                Arc::new(temps_flags::FlagService::new(db.clone())),
                goals.clone(),
                Arc::new(temps_analytics_funnels::services::FunnelService::new(
                    db.clone(),
                )),
                Arc::new(crate::experiments::ExposureRecorder::new().0),
                StorageProfile::postgres_only(),
            )),
            ai_cost: Arc::new(AiCostService::new(db.clone())),
            saved_insights: Arc::new(SavedInsightService::new(db.clone())),
            exports: Arc::new(ExportService::new(
                db.clone(),
                events.clone(),
                Arc::new(temps_analytics_funnels::services::FunnelService::new(
                    db.clone(),
                )),
            )),
            persons: Arc::new(PersonService::new(db.clone(), goals)),
            deletions: Arc::new(PersonDeletionService::new(db.clone(), None)),
            capabilities: Arc::new(CapabilityService::new(
                db,
                StorageProfile::postgres_only(),
                Arc::new(temps_core::analytics_series::AnalyticsAlertWiring::new()),
            )),
            audit_service: Arc::new(NoopAuditLogger),
            project_access_checker: None,
        })
    }

    pub fn empty_db() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
    }

    pub fn reader() -> AuthContext {
        AuthContext::new_session(test_user(), Role::Reader)
    }

    pub fn admin() -> AuthContext {
        AuthContext::new_session(test_user(), Role::Admin)
    }

    pub fn deployment_token(project_id: i32) -> AuthContext {
        AuthContext::new_deployment_token(
            project_id,
            Some(1),
            None,
            1,
            "app".to_string(),
            vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
        )
    }

    /// Send a request through the routes. `auth: None` sends no credentials.
    pub async fn send(
        state: Arc<InsightsAppState>,
        method: &str,
        uri: &str,
        auth: Option<AuthContext>,
        body: Option<&str>,
        ai_tool_call: bool,
    ) -> (StatusCode, serde_json::Value) {
        let router = configure_routes().with_state(state);
        let mut request = Request::builder().method(method).uri(uri);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let mut request = request
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .expect("request");
        request.extensions_mut().insert(RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        });
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        if ai_tool_call {
            request
                .extensions_mut()
                .insert(temps_core::ai_tool_call::AiToolCall);
        }
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }
}

#[cfg(test)]
mod problem_tests {
    use super::*;
    use axum::response::IntoResponse;

    #[test]
    fn too_many_exports_says_when_to_retry() {
        let problem = Problem::from(InsightsError::Busy {
            project_id: 4,
            operation: "Event export",
            limit: 2,
        });
        assert_eq!(problem.status_code, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(problem.retry_after_secs(), Some(BUSY_RETRY_AFTER_SECS));
        let response = problem.into_response();
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("60")
        );
    }
}
