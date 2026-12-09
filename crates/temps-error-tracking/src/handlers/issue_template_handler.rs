// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The template issues opened from a project's errors follow (ADR 111, D5),
//! by a person or by an alert rule.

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
use crate::services::source_control::template::{
    IssueTemplate, MAX_BODY_FOOTER_CHARS, MAX_ISSUE_LABELS, MAX_LABEL_CHARS, MAX_TITLE_PREFIX_CHARS,
};

#[derive(OpenApi)]
#[openapi(
    paths(get_error_issue_template, update_error_issue_template),
    components(schemas(ErrorIssueTemplateResponse, UpdateErrorIssueTemplateRequest)),
    tags((name = "error-tracking", description = "Issues opened from errors"))
)]
pub struct IssueTemplateApiDoc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/projects/{project_id}/error-issue-template",
        get(get_error_issue_template).put(update_error_issue_template),
    )
}

/// The template every issue opened from the project's errors follows, and
/// its limits.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ErrorIssueTemplateResponse {
    /// Put before every issue title, e.g. `[prod]`.
    pub title_prefix: Option<String>,
    /// Labels every issue is opened with. A label the repository does not
    /// have is created by GitHub and GitLab.
    pub labels: Vec<String>,
    /// Markdown added at the end of every issue body.
    pub body_footer: Option<String>,
    pub max_title_prefix_chars: usize,
    pub max_labels: usize,
    pub max_label_chars: usize,
    pub max_body_footer_chars: usize,
}

impl From<IssueTemplate> for ErrorIssueTemplateResponse {
    fn from(template: IssueTemplate) -> Self {
        Self {
            title_prefix: template.title_prefix,
            labels: template.labels,
            body_footer: template.body_footer,
            max_title_prefix_chars: MAX_TITLE_PREFIX_CHARS,
            max_labels: MAX_ISSUE_LABELS,
            max_label_chars: MAX_LABEL_CHARS,
            max_body_footer_chars: MAX_BODY_FOOTER_CHARS,
        }
    }
}

/// The whole template: an omitted or `null` field is cleared.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct UpdateErrorIssueTemplateRequest {
    /// At most 50 characters, on one line.
    #[schema(max_length = 50)]
    pub title_prefix: Option<String>,
    /// At most 10 labels of at most 50 characters, without commas.
    #[serde(default)]
    pub labels: Vec<String>,
    /// At most 2,000 characters of Markdown.
    #[schema(max_length = 2000)]
    pub body_footer: Option<String>,
}

/// Audit event for a change to a project's issue template.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorIssueTemplateAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub title_prefix: Option<String>,
    pub labels: Vec<String>,
    /// Whether a footer is set; the footer itself is not recorded.
    pub has_body_footer: bool,
}

impl AuditOperation for ErrorIssueTemplateAudit {
    fn operation_type(&self) -> String {
        "ERROR_ISSUE_TEMPLATE_UPDATED".to_string()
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

/// Read the template issues opened from the project's errors follow
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-issue-template",
    tag = "error-tracking",
    operation_id = "getErrorIssueTemplate",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "The project's issue template", body = ErrorIssueTemplateResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_error_issue_template(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
) -> Result<Json<ErrorIssueTemplateResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let template = state
        .error_tracking_service
        .source_control
        .issue_template(project_id)
        .await?;
    Ok(Json(template.into()))
}

/// Change the template issues opened from the project's errors follow;
/// issues opened from now on use it
#[utoipa::path(
    put,
    path = "/projects/{project_id}/error-issue-template",
    tag = "error-tracking",
    operation_id = "updateErrorIssueTemplate",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = UpdateErrorIssueTemplateRequest,
    responses(
        (status = 200, description = "The saved template", body = ErrorIssueTemplateResponse),
        (status = 400, description = "A value is too long, a label is blank, repeated or has a comma, or there are too many labels"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_error_issue_template(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateErrorIssueTemplateRequest>,
) -> Result<Json<ErrorIssueTemplateResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let saved = state
        .error_tracking_service
        .source_control
        .set_issue_template(
            project_id,
            IssueTemplate {
                title_prefix: request.title_prefix,
                labels: request.labels,
                body_footer: request.body_footer,
            },
        )
        .await?;
    let entry = ErrorIssueTemplateAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        title_prefix: saved.title_prefix.clone(),
        labels: saved.labels.clone(),
        has_body_footer: saved.body_footer.is_some(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&entry).await {
        error!(
            project_id,
            "Failed to create audit log for ERROR_ISSUE_TEMPLATE_UPDATED: {e}"
        );
    }
    Ok(Json(saved.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::group_workflow_handler::tests::{
        app_state, metadata, seed, test_user, RecordingAuditLogger,
    };
    use temps_authz::Role;

    #[tokio::test]
    async fn without_a_token_the_template_is_401() {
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
                        .uri("/projects/1/error-issue-template")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(r#"{"labels":["bug"]}"#))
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
    async fn a_reader_cannot_change_the_template() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = app_state(&db, recorder.clone());
        let problem = update_error_issue_template(
            State(state),
            RequireAuth(test_user(9, Role::Reader)),
            Path(1),
            Extension(metadata()),
            Json(UpdateErrorIssueTemplateRequest::default()),
        )
        .await
        .expect_err("a reader must be refused");
        assert_eq!(problem.status_code, axum::http::StatusCode::FORBIDDEN);
        assert!(problem.body.contains_key("title"), "{:?}", problem.body);
        assert!(recorder.entries.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn the_template_saves_audits_and_refuses_invalid_labels() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping issue template handler test: {error}");
                return;
            }
            Err(error) => panic!("issue template handler test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, _, _) = seed(db.as_ref()).await;
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = app_state(&db, recorder.clone());
        let read = |project: i32| {
            get_error_issue_template(
                State(state.clone()),
                RequireAuth(test_user(9, Role::Reader)),
                Path(project),
            )
        };
        let update = |request: UpdateErrorIssueTemplateRequest| {
            update_error_issue_template(
                State(state.clone()),
                RequireAuth(test_user(7, Role::Admin)),
                Path(project_id),
                Extension(metadata()),
                Json(request),
            )
        };

        let empty = read(project_id).await.expect("default").0;
        assert_eq!(empty.title_prefix, None);
        assert!(empty.labels.is_empty());
        assert_eq!(empty.max_labels, MAX_ISSUE_LABELS);

        let saved = update(UpdateErrorIssueTemplateRequest {
            title_prefix: Some("[prod]".into()),
            labels: vec!["bug".into(), " from-temps ".into()],
            body_footer: Some("Triage weekly.".into()),
        })
        .await
        .expect("save")
        .0;
        assert_eq!(saved.labels, ["bug", "from-temps"]);
        let stored = read(project_id).await.expect("read").0;
        assert_eq!(stored.title_prefix.as_deref(), Some("[prod]"));
        assert_eq!(stored.body_footer.as_deref(), Some("Triage weekly."));

        let invalid = update(UpdateErrorIssueTemplateRequest {
            labels: vec!["a,b".into()],
            ..UpdateErrorIssueTemplateRequest::default()
        })
        .await
        .expect_err("a comma in a label");
        assert_eq!(invalid.status_code, axum::http::StatusCode::BAD_REQUEST);
        assert!(invalid.body.contains_key("detail"), "{:?}", invalid.body);

        let missing = read(project_id + 1000).await.expect_err("no such project");
        assert_eq!(missing.status_code, axum::http::StatusCode::NOT_FOUND);

        let entries = recorder.entries.lock().expect("lock");
        assert_eq!(entries.len(), 1, "only successful writes are audited");
        assert_eq!(entries[0].0, "ERROR_ISSUE_TEMPLATE_UPDATED");
        assert_eq!(entries[0].1["project_id"], project_id);
        assert_eq!(entries[0].1["labels"][1], "from-temps");
        assert_eq!(entries[0].1["has_body_footer"], true);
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
                "/projects/1/error-issue-template",
                r#"{}"#,
            )]
        };
        let write = || {
            vec![Call::new(
                "PUT",
                "/projects/1/error-issue-template",
                r#"{"labels":["bug"]}"#,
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
