// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether performance issues are being detected for a project (ADR 111, D2).

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    routing::get,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

use super::audit::AuditContext;
use super::types::AppState;
use crate::services::performance::thresholds::{
    PerformanceThresholds, MAX_N_PLUS_ONE_REPEATS, MAX_N_PLUS_ONE_TOTAL_MS, MIN_N_PLUS_ONE_REPEATS,
};
use crate::services::performance::{self, detectors};

#[derive(OpenApi)]
#[openapi(
    paths(
        get_performance_issue_status,
        get_performance_thresholds,
        update_performance_thresholds
    ),
    components(schemas(
        PerformanceIssueStatusResponse,
        PerformanceDetectorResponse,
        PerformanceThresholdsResponse,
        UpdatePerformanceThresholdsRequest
    )),
    tags((name = "error-tracking", description = "Performance issues"))
)]
pub struct PerformanceApiDoc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/performance-issues/status",
            get(get_performance_issue_status),
        )
        .route(
            "/projects/{project_id}/performance-issues/thresholds",
            get(get_performance_thresholds).put(update_performance_thresholds),
        )
}

/// A project's N+1 query detector thresholds and their allowed ranges.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PerformanceThresholdsResponse {
    /// Iterations in a row that make a loop of queries an N+1.
    pub n_plus_one_min_repeats: i32,
    /// Milliseconds the loop's queries must add up to; faster loops are
    /// not reported.
    pub n_plus_one_min_total_ms: i32,
    pub min_repeats: i32,
    pub max_repeats: i32,
    pub max_total_ms: i32,
    /// The values a project that never changed them uses.
    pub default_min_repeats: i32,
    pub default_min_total_ms: i32,
}

impl From<PerformanceThresholds> for PerformanceThresholdsResponse {
    fn from(thresholds: PerformanceThresholds) -> Self {
        let defaults = PerformanceThresholds::default();
        Self {
            n_plus_one_min_repeats: thresholds.n_plus_one_min_repeats,
            n_plus_one_min_total_ms: thresholds.n_plus_one_min_total_ms,
            min_repeats: MIN_N_PLUS_ONE_REPEATS,
            max_repeats: MAX_N_PLUS_ONE_REPEATS,
            max_total_ms: MAX_N_PLUS_ONE_TOTAL_MS,
            default_min_repeats: defaults.n_plus_one_min_repeats,
            default_min_total_ms: defaults.n_plus_one_min_total_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdatePerformanceThresholdsRequest {
    /// 2 to 100.
    pub n_plus_one_min_repeats: i32,
    /// 0 to 60,000.
    pub n_plus_one_min_total_ms: i32,
}

/// Audit event for a change to a project's performance detector thresholds.
#[derive(Debug, Clone, Serialize)]
pub struct PerformanceThresholdsAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub n_plus_one_min_repeats: i32,
    pub n_plus_one_min_total_ms: i32,
}

impl AuditOperation for PerformanceThresholdsAudit {
    fn operation_type(&self) -> String {
        "PERFORMANCE_THRESHOLDS_UPDATED".to_string()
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

/// Read the project's N+1 query detector thresholds
#[utoipa::path(
    get,
    path = "/projects/{project_id}/performance-issues/thresholds",
    tag = "error-tracking",
    operation_id = "getPerformanceThresholds",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "The thresholds in use", body = PerformanceThresholdsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_performance_thresholds(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
) -> Result<Json<PerformanceThresholdsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let thresholds = state
        .error_tracking_service
        .performance_thresholds(project_id)
        .await?;
    Ok(Json(thresholds.into()))
}

/// Change the project's N+1 query detector thresholds; the next scan uses
/// them
#[utoipa::path(
    put,
    path = "/projects/{project_id}/performance-issues/thresholds",
    tag = "error-tracking",
    operation_id = "updatePerformanceThresholds",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = UpdatePerformanceThresholdsRequest,
    responses(
        (status = 200, description = "The saved thresholds", body = PerformanceThresholdsResponse),
        (status = 400, description = "A threshold is out of range"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_performance_thresholds(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdatePerformanceThresholdsRequest>,
) -> Result<Json<PerformanceThresholdsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let saved = state
        .error_tracking_service
        .set_performance_thresholds(
            project_id,
            PerformanceThresholds {
                n_plus_one_min_repeats: request.n_plus_one_min_repeats,
                n_plus_one_min_total_ms: request.n_plus_one_min_total_ms,
            },
        )
        .await?;
    let entry = PerformanceThresholdsAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        n_plus_one_min_repeats: saved.n_plus_one_min_repeats,
        n_plus_one_min_total_ms: saved.n_plus_one_min_total_ms,
    };
    if let Err(e) = state.audit_service.create_audit_log(&entry).await {
        error!(
            project_id,
            "Failed to create audit log for PERFORMANCE_THRESHOLDS_UPDATED: {e}"
        );
    }
    Ok(Json(saved.into()))
}

/// One detector and what it looks for.
#[derive(Debug, Serialize, ToSchema)]
pub struct PerformanceDetectorResponse {
    /// `n_plus_one_query`, `slow_db_query`, `sequential_http` or
    /// `oversized_payload`.
    pub key: String,
    /// The issue type it files, e.g. `N+1 Query`.
    pub title: String,
    pub description: String,
}

/// Whether traces of the project are checked for performance issues, and
/// what the last check did.
#[derive(Debug, Serialize, ToSchema)]
pub struct PerformanceIssueStatusResponse {
    /// True once a check has read at least one trace of the project.
    pub configured: bool,
    /// Why nothing is detected yet, when `configured` is false.
    pub reason: Option<String>,
    /// The console page, relative to the project, that sets up what is
    /// missing.
    pub setup_path: Option<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_run_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Traces started before this have been considered.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub scanned_until: Option<chrono::DateTime<chrono::Utc>>,
    pub traces_scanned: i64,
    pub issues_found: i64,
    /// The last check's failure, if it failed.
    pub last_error: Option<String>,
    /// Traces checked per project per check: the slowest, plus
    /// `random_traces_per_check` picked at random.
    pub traces_per_check: u64,
    /// Of `traces_per_check`, how many are picked at random.
    pub random_traces_per_check: u64,
    /// Minutes between checks.
    pub check_interval_minutes: u64,
    pub detectors: Vec<PerformanceDetectorResponse>,
}

fn detector_list() -> Vec<PerformanceDetectorResponse> {
    use detectors::DetectorKind::*;
    [
        (
            NPlusOneQuery,
            format!(
                "The same database query, or the same short cycle of spans with one, \
                 {} or more times in a row under one parent span, taking {:.0} ms or more \
                 in all (by default; set per project)",
                detectors::N_PLUS_ONE_MIN_REPEATS,
                detectors::N_PLUS_ONE_MIN_TOTAL_MS
            ),
        ),
        (
            SlowDbQuery,
            format!(
                "A database span of {:.0} ms or more",
                detectors::SLOW_DB_SPAN_MS
            ),
        ),
        (
            SequentialHttp,
            format!(
                "{} or more HTTP calls of {:.0} ms or more, one after another, that could run in parallel",
                detectors::SEQUENTIAL_HTTP_MIN_CALLS,
                detectors::SEQUENTIAL_HTTP_MIN_CALL_MS
            ),
        ),
        (
            OversizedPayload,
            format!(
                "A request or response body of {} MB or more",
                detectors::OVERSIZED_PAYLOAD_BYTES / 1_000_000
            ),
        ),
    ]
    .into_iter()
    .map(|(kind, description)| PerformanceDetectorResponse {
        key: kind.key().to_string(),
        title: kind.title().to_string(),
        description,
    })
    .collect()
}

/// Whether performance issues are detected for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/performance-issues/status",
    responses(
        (status = 200, description = "Detection status", body = PerformanceIssueStatusResponse),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "Missing error_tracking:read or project access"),
        (status = 500, description = "Internal server error")
    ),
    params(("project_id" = i32, Path, description = "Project ID")),
    tag = "error-tracking",
    security(("bearer_auth" = []))
)]
pub async fn get_performance_issue_status(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
) -> Result<Json<PerformanceIssueStatusResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let scan = state
        .error_tracking_service
        .performance_scan_state(project_id)
        .await?;
    let configured = scan.as_ref().is_some_and(|scan| scan.traces_scanned > 0);
    let reason = (!configured).then(|| match &scan {
        None => "Traces of this project have not been checked yet; checks run every few minutes once the project sends traces".to_string(),
        Some(_) => "No traces have been received from this project. Send traces with OpenTelemetry or a Sentry SDK with tracing enabled".to_string(),
    });
    Ok(Json(PerformanceIssueStatusResponse {
        configured,
        reason,
        setup_path: (!configured).then(|| "traces".to_string()),
        last_run_at: scan.as_ref().map(|scan| scan.last_run_at),
        scanned_until: scan.as_ref().map(|scan| scan.scanned_until),
        traces_scanned: scan.as_ref().map_or(0, |scan| scan.traces_scanned),
        issues_found: scan.as_ref().map_or(0, |scan| scan.issues_found),
        last_error: scan.and_then(|scan| scan.last_error),
        traces_per_check: performance::TRACES_PER_PROJECT,
        random_traces_per_check: performance::RANDOM_TRACES_PER_PROJECT as u64,
        check_interval_minutes: performance::TICK.as_secs() / 60,
        detectors: detector_list(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::group_workflow_handler::tests::{
        app_state, metadata, seed, test_user, RecordingAuditLogger,
    };
    use temps_authz::Role;

    #[test]
    fn every_detector_is_described() {
        let list = detector_list();
        assert_eq!(list.len(), 4);
        assert!(list
            .iter()
            .any(|d| d.key == "n_plus_one_query" && d.description.contains("5 or more")));
    }

    #[tokio::test]
    async fn without_a_token_the_thresholds_are_401() {
        use tower::ServiceExt;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = app_state(&db, Arc::new(RecordingAuditLogger::default()));
        for method in ["GET", "PUT"] {
            let response = routes()
                .with_state(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri("/projects/1/performance-issues/thresholds")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            r#"{"n_plus_one_min_repeats":5,"n_plus_one_min_total_ms":50}"#,
                        ))
                        .expect("request"),
                )
                .await
                .expect("the router answers");
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNAUTHORIZED,
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn a_reader_cannot_change_the_thresholds() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = app_state(&db, recorder.clone());
        let problem = update_performance_thresholds(
            State(state),
            RequireAuth(test_user(9, Role::Reader)),
            Path(1),
            Extension(metadata()),
            Json(UpdatePerformanceThresholdsRequest {
                n_plus_one_min_repeats: 3,
                n_plus_one_min_total_ms: 10,
            }),
        )
        .await
        .expect_err("a reader must be refused");
        assert_eq!(problem.status_code, axum::http::StatusCode::FORBIDDEN);
        assert!(problem.body.contains_key("title"), "{:?}", problem.body);
        assert!(recorder.entries.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn thresholds_default_save_audit_and_refuse_out_of_range_values() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping performance thresholds handler test: {error}");
                return;
            }
            Err(error) => panic!("performance thresholds handler test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, _, _) = seed(db.as_ref()).await;
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = app_state(&db, recorder.clone());
        let read = |project: i32| {
            get_performance_thresholds(
                State(state.clone()),
                RequireAuth(test_user(9, Role::Reader)),
                Path(project),
            )
        };
        let update = |repeats, total_ms| {
            update_performance_thresholds(
                State(state.clone()),
                RequireAuth(test_user(7, Role::Admin)),
                Path(project_id),
                Extension(metadata()),
                Json(UpdatePerformanceThresholdsRequest {
                    n_plus_one_min_repeats: repeats,
                    n_plus_one_min_total_ms: total_ms,
                }),
            )
        };

        let defaults = read(project_id).await.expect("defaults").0;
        assert_eq!(defaults.n_plus_one_min_repeats, 5);
        assert_eq!(defaults.n_plus_one_min_total_ms, 50);

        let saved = update(8, 200).await.expect("save").0;
        assert_eq!(saved.n_plus_one_min_repeats, 8);
        assert_eq!(
            read(project_id)
                .await
                .expect("read")
                .0
                .n_plus_one_min_total_ms,
            200
        );

        for (repeats, total_ms) in [(1, 50), (101, 50), (5, -1), (5, 60_001)] {
            let invalid = update(repeats, total_ms).await.expect_err("out of range");
            assert_eq!(
                invalid.status_code,
                axum::http::StatusCode::BAD_REQUEST,
                "{repeats}, {total_ms}"
            );
            assert!(invalid.body.contains_key("detail"), "{:?}", invalid.body);
        }
        let missing = read(project_id + 1000).await.expect_err("no such project");
        assert_eq!(missing.status_code, axum::http::StatusCode::NOT_FOUND);

        // Auto-resolve on the same row is left alone.
        state
            .error_tracking_service
            .workflow
            .set_auto_resolve(project_id, Some(24))
            .await
            .expect("auto-resolve");
        let _saved = update(6, 100).await.expect("save again");
        let auto = state
            .error_tracking_service
            .workflow
            .auto_resolve_setting(project_id, None)
            .await
            .expect("auto-resolve setting");
        assert_eq!(auto.after_hours, Some(24));

        let entries = recorder.entries.lock().expect("lock");
        assert_eq!(entries.len(), 2, "only successful writes are audited");
        assert_eq!(entries[0].0, "PERFORMANCE_THRESHOLDS_UPDATED");
        assert_eq!(entries[0].1["n_plus_one_min_repeats"], 8);
        assert_eq!(entries[0].1["project_id"], project_id);
    }

    #[tokio::test]
    async fn a_project_never_checked_explains_why_and_links_to_setup() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results::<sea_orm::MockRow, _, _>([Vec::<sea_orm::MockRow>::new()])
                .into_connection(),
        );
        let state = app_state(&db, Arc::new(RecordingAuditLogger::default()));
        let status = get_performance_issue_status(
            State(state),
            RequireAuth(test_user(3, Role::Reader)),
            Path(1),
        )
        .await
        .expect("status")
        .0;
        assert!(!status.configured);
        assert!(status
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("not been checked")));
        assert_eq!(status.setup_path.as_deref(), Some("traces"));
        assert_eq!(status.traces_scanned, 0);
    }

    /// Every route of this module: 401 without a credential, 403 (Problem
    /// Details) without error-tracking permission, for a reader on a write,
    /// and for a key scoped to another project.
    #[tokio::test]
    async fn every_route_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{
            expect_each, no_error_tracking_key, other_project_key, reader, Call,
        };
        use axum::http::StatusCode;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = crate::handlers::group_workflow_handler::tests::app_state(
            &db,
            Arc::new(
                crate::handlers::group_workflow_handler::tests::RecordingAuditLogger::default(),
            ),
        );
        let router = routes().with_state(state);
        let read = || {
            vec![Call::new(
                "GET",
                "/projects/1/performance-issues/thresholds",
                r#"{}"#,
            )]
        };
        let write = || {
            vec![Call::new(
                "PUT",
                "/projects/1/performance-issues/thresholds",
                r#"{"n_plus_one_min_repeats":5,"n_plus_one_min_total_ms":100}"#,
            )]
        };
        let all = || [read(), write()].concat();
        expect_each(&router, &all(), None, StatusCode::UNAUTHORIZED).await;
        expect_each(
            &router,
            &all(),
            Some(&no_error_tracking_key()),
            StatusCode::FORBIDDEN,
        )
        .await;
        // A reader may read, not change.
        expect_each(&router, &write(), Some(&reader()), StatusCode::FORBIDDEN).await;
        expect_each(
            &router,
            &all(),
            Some(&other_project_key(2)),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
}
