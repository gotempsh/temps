// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How an environment's deployments receive credentials (ADR-137).
//!
//! - `GET /projects/{project_id}/environments/{environment_id}/credential-delivery`:
//!   the mode, and whether `file` can be selected (and if not, why).
//! - `PUT` the same path with `{"mode": "file"}`: select a mode.
//!   Audit-logged with the previous and the new mode.
//!
//! These are the environment's URLs and the environment's authorization
//! (the project's `EnvironmentsRead`/`EnvironmentsWrite`). What a mode does
//! to a container's variables is `temps_workload_env::deliver_credentials`.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use temps_auth::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_entities::environment_credential_delivery::EnvironmentCredentialDelivery;
use utoipa::{OpenApi, ToSchema};

use crate::handlers::audit::EnvironmentCredentialDeliveryChangedAudit;
use crate::handlers::lifecycle_task::run_to_completion;
use crate::services::credential_delivery::{
    CredentialDeliveryError, CredentialDeliveryStatus, CredentialDeliveryUnsupported,
    EnvironmentCredentialDeliveryService,
};

pub struct CredentialDeliveryAppState {
    pub service: Arc<EnvironmentCredentialDeliveryService>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Team-based project access, when a plugin provides it.
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

impl From<CredentialDeliveryError> for Problem {
    fn from(error: CredentialDeliveryError) -> Self {
        let (status, title) = match &error {
            CredentialDeliveryError::EnvironmentNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Environment Not Found")
            }
            CredentialDeliveryError::ProjectNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Project Not Found")
            }
            CredentialDeliveryError::Unsupported { .. } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "File Delivery Not Available",
            ),
            CredentialDeliveryError::Database { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Credential Delivery Storage Failed",
            ),
        };
        problemdetails::new(status)
            .with_title(title)
            .with_detail(error.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCredentialDeliveryBody {
    /// `env`: every variable is part of the container's configured
    /// environment. `file`: variables that hold a credential are delivered
    /// only as files under `/run/secrets`.
    pub mode: EnvironmentCredentialDelivery,
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_environment_credential_delivery,
        set_environment_credential_delivery
    ),
    components(schemas(
        CredentialDeliveryStatus,
        CredentialDeliveryUnsupported,
        EnvironmentCredentialDelivery,
        SetCredentialDeliveryBody
    ))
)]
pub struct CredentialDeliveryApiDoc;

/// How the environment's deployments receive credentials.
///
/// `file_supported: false` says `file` cannot be selected for this
/// environment, with `unsupported_reason_code` and `unsupported_reason`.
#[utoipa::path(
    tag = "Environments",
    get,
    path = "/projects/{project_id}/environments/{environment_id}/credential-delivery",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "Credential delivery", body = CredentialDeliveryStatus),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Environment not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_environment_credential_delivery(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CredentialDeliveryAppState>>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsRead,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let status = state.service.status(project_id, environment_id).await?;
    Ok(Json(status))
}

/// Choose how the environment's deployments receive credentials.
///
/// With `env` (the default) every variable is part of the container's
/// configured environment, where anything able to read the container's
/// configuration sees it.
///
/// With `file`, a variable that holds a credential is delivered only as the
/// file `/run/secrets/<NAME>` (read-only, mode 0400, owned by the image's
/// user), the way secrets already are, and is absent from the configured
/// environment. A variable holds a credential when its name says so
/// (`PASSWORD`, `SECRET`, `TOKEN`, `KEY` or `URL` in the name, except
/// `*_FILE` paths and browser-bundle prefixes such as `NEXT_PUBLIC_`), when
/// its value is a URL with a password or a private key, or when its value
/// contains another credential. That includes the variables Temps sets
/// itself: the deployment's `TEMPS_API_TOKEN`, `CRON_SECRET` and the OTLP
/// exporter headers. For each one `<NAME>_FILE` is set to the file's path.
///
/// The application has to read those files: one that only reads its
/// environment stops finding them. It applies to containers created after
/// the change, so redeploy the environment; the deployment log names every
/// variable delivered as a file. Selecting `file` fails with 422 for a
/// Docker Compose environment, whose compose file decides which variable
/// reaches which service.
#[utoipa::path(
    tag = "Environments",
    put,
    path = "/projects/{project_id}/environments/{environment_id}/credential-delivery",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = SetCredentialDeliveryBody,
    responses(
        (status = 200, description = "Credential delivery updated", body = CredentialDeliveryStatus),
        (status = 400, description = "Invalid body", body = temps_core::problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Environment not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 422, description = "File delivery is not available for this environment", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn set_environment_credential_delivery(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CredentialDeliveryAppState>>,
    Extension(metadata): Extension<temps_core::RequestMetadata>,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Json(body): Json<SetCredentialDeliveryBody>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        EnvironmentsWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);

    // The change and its audit entry run on their own task: a client that
    // disconnects after the mode is stored must not leave it unaudited.
    let user_id = auth.user_id();
    let status = run_to_completion(
        format!(
            "credential delivery change of environment {environment_id} in project {project_id}"
        ),
        async move {
            let (previous, status) = state
                .service
                .set_mode(project_id, environment_id, body.mode)
                .await?;
            let event = EnvironmentCredentialDeliveryChangedAudit {
                context: temps_core::AuditContext {
                    user_id,
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                project_id,
                environment_id,
                previous_mode: previous.as_str().to_string(),
                mode: status.mode.as_str().to_string(),
            };
            if let Err(e) = state.audit_service.create_audit_log(&event).await {
                tracing::error!(
                    user_id,
                    project_id,
                    environment_id,
                    "environment credential delivery: failed to write audit log: {e}"
                );
            }
            Ok(status)
        },
    )
    .await?;
    Ok(Json(status))
}

pub fn routes() -> Router<Arc<CredentialDeliveryAppState>> {
    Router::new().route(
        "/projects/{project_id}/environments/{environment_id}/credential-delivery",
        get(get_environment_credential_delivery).put(set_environment_credential_delivery),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::egress_recording::tests::{
        fixture, Fixture, ELSEWHERE, OTHER_PROJECT, PRODUCTION, PROJECT,
    };
    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use sea_orm::ConnectionTrait;
    use std::sync::Mutex;
    use temps_auth::{AuthContext, Role};
    use temps_entities::users;
    use tower::ServiceExt;

    fn member() -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id: 6101,
            name: "Member".to_string(),
            email: "member@example.com".to_string(),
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

    #[derive(Default)]
    struct RecordingAudit(Mutex<Vec<(String, String)>>);

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0
                .lock()
                .unwrap()
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    fn app(f: &Fixture, audit: Arc<RecordingAudit>) -> Router {
        routes().with_state(Arc::new(CredentialDeliveryAppState {
            service: Arc::new(EnvironmentCredentialDeliveryService::new(
                f.db.connection_arc(),
            )),
            audit_service: audit,
            project_access_checker: None,
        }))
    }

    async fn send(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
        auth: Option<AuthContext>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map(|b| Body::from(b.to_string())).unwrap_or_default())
            .unwrap();
        request
            .extensions_mut()
            .insert(temps_core::RequestMetadata {
                ip_address: "198.51.100.20".to_string(),
                user_agent: "credential-delivery-test".to_string(),
                headers: HeaderMap::new(),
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
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    fn uri(project: i32, environment: i32) -> String {
        format!("/projects/{project}/environments/{environment}/credential-delivery")
    }

    /// Records an entry only once released, so a test can drop the request
    /// while the audit write is still pending.
    struct GatedAudit {
        release: tokio::sync::Semaphore,
        entries: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for GatedAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let entry = operation.operation_type();
            let _permit = self.release.acquire().await;
            self.entries.lock().unwrap().push(entry);
            Ok(())
        }
    }

    /// A client that disconnects after the mode is stored, while its audit
    /// entry is being written, does not leave the change unaudited.
    #[tokio::test]
    async fn a_change_is_audited_even_when_the_client_leaves_first() {
        let Some(f) = fixture().await else { return };
        let audit = Arc::new(GatedAudit {
            release: tokio::sync::Semaphore::new(0),
            entries: Mutex::new(Vec::new()),
        });
        let app = routes().with_state(Arc::new(CredentialDeliveryAppState {
            service: Arc::new(EnvironmentCredentialDeliveryService::new(
                f.db.connection_arc(),
            )),
            audit_service: audit.clone(),
            project_access_checker: None,
        }));
        let user = AuthContext::new_session(member(), Role::User);
        let uri = uri(PROJECT, PRODUCTION);
        let request = send(app, "PUT", &uri, Some(r#"{"mode":"file"}"#), Some(user));
        // The client gives up while the audit write is held.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), request)
                .await
                .is_err(),
            "the audit write is still held"
        );
        audit.release.add_permits(1);
        for _ in 0..200 {
            if !audit.entries.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            *audit.entries.lock().unwrap(),
            vec!["ENVIRONMENT_CREDENTIAL_DELIVERY_CHANGED".to_string()],
            "the change was cut short with its request"
        );
    }

    #[tokio::test]
    async fn the_mode_needs_a_session_and_write_permission_and_is_audited() {
        let Some(f) = fixture().await else { return };
        let audit = Arc::new(RecordingAudit::default());
        let app = app(&f, audit.clone());
        let file = Some(r#"{"mode":"file"}"#);
        let uri = uri(PROJECT, PRODUCTION);

        let (status, _) = send(app.clone(), "GET", &uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send(app.clone(), "PUT", &uri, file, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let ingest_only = AuthContext::new_session(member(), Role::MetricsIngest);
        let (status, body) = send(app.clone(), "GET", &uri, None, Some(ingest_only)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["required_permission"], "environments:read", "{body}");

        let reader = AuthContext::new_session(member(), Role::Reader);
        let (status, body) = send(app.clone(), "PUT", &uri, file, Some(reader.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["required_permission"], "environments:write", "{body}");
        let (status, body) = send(app.clone(), "GET", &uri, None, Some(reader)).await;
        assert_eq!(status, StatusCode::OK, "readers may look: {body}");
        assert_eq!(body["environment_id"], PRODUCTION);
        assert_eq!(body["project_id"], PROJECT);
        assert_eq!(body["mode"], "env", "the default: {body}");
        assert_eq!(body["file_supported"], true);
        assert_eq!(body["secrets_dir"], "/run/secrets");
        assert!(audit.0.lock().unwrap().is_empty());

        let user = AuthContext::new_session(member(), Role::User);
        let (status, body) = send(app.clone(), "PUT", &uri, file, Some(user.clone())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["mode"], "file");
        let entries = audit.0.lock().unwrap().clone();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "ENVIRONMENT_CREDENTIAL_DELIVERY_CHANGED");
        let logged: serde_json::Value = serde_json::from_str(&entries[0].1).unwrap();
        assert_eq!(logged["project_id"], PROJECT);
        assert_eq!(logged["environment_id"], PRODUCTION);
        assert_eq!(
            (logged["previous_mode"].clone(), logged["mode"].clone()),
            ("env".into(), "file".into())
        );
        assert_eq!(logged["context"]["ip_address"], "198.51.100.20");

        let (status, body) = send(app.clone(), "GET", &uri, None, Some(user.clone())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["mode"], "file", "the write is what a read returns");

        for invalid in [
            r#"{"mode":"wrapper"}"#,
            r#"{"mode":"file","extra":true}"#,
            r#"{}"#,
        ] {
            let (status, _) =
                send(app.clone(), "PUT", &uri, Some(invalid), Some(user.clone())).await;
            assert!(status.is_client_error(), "{invalid} is refused: {status}");
        }
        assert_eq!(
            audit.0.lock().unwrap().len(),
            1,
            "refused writes are not audited"
        );
    }

    #[tokio::test]
    async fn another_projects_environment_is_a_404_with_problem_details() {
        let Some(f) = fixture().await else { return };
        let audit = Arc::new(RecordingAudit::default());
        let app = app(&f, audit.clone());
        let user = AuthContext::new_session(member(), Role::User);

        // The caller is authorized for PROJECT; ELSEWHERE belongs to another.
        let cross = uri(PROJECT, ELSEWHERE);
        let (status, body) = send(app.clone(), "GET", &cross, None, Some(user.clone())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["title"], "Environment Not Found");
        assert_eq!(
            body["detail"],
            format!("Environment {ELSEWHERE} was not found in project {PROJECT}")
        );
        let (status, body) = send(
            app.clone(),
            "PUT",
            &cross,
            Some(r#"{"mode":"file"}"#),
            Some(user.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(audit.0.lock().unwrap().is_empty());

        // Through its own project it is still on the default.
        let (status, body) =
            send(app, "GET", &uri(OTHER_PROJECT, ELSEWHERE), None, Some(user)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["mode"], "env");
    }

    #[tokio::test]
    async fn a_compose_environment_answers_422_and_explains_itself() {
        let Some(f) = fixture().await else { return };
        f.db.connection()
            .execute_unprepared(&format!(
                "UPDATE projects SET preset = 'docker-compose' WHERE id = {OTHER_PROJECT}"
            ))
            .await
            .expect("make it a compose project");
        let audit = Arc::new(RecordingAudit::default());
        let app = app(&f, audit.clone());
        let user = AuthContext::new_session(member(), Role::User);
        let uri = uri(OTHER_PROJECT, ELSEWHERE);

        let (status, body) = send(app.clone(), "GET", &uri, None, Some(user.clone())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["file_supported"], false);
        assert_eq!(body["unsupported_reason_code"], "compose_stack");

        let (status, body) = send(app, "PUT", &uri, Some(r#"{"mode":"file"}"#), Some(user)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["title"], "File Delivery Not Available");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("Docker Compose")),
            "{body}"
        );
        assert!(audit.0.lock().unwrap().is_empty());
    }
}
