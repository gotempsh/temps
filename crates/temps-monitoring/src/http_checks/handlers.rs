// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::{problemdetails::Problem, AuditContext, AuditOperation, RequestMetadata};
use temps_credential_checks::{provider_presets, ProviderPreset};
use utoipa::{IntoParams, OpenApi};

pub struct HttpChecksState {
    pub service: Arc<HttpChecksService>,
    pub audit: Arc<dyn temps_core::AuditLogger>,
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}
impl From<HttpChecksError> for Problem {
    fn from(error: HttpChecksError) -> Self {
        let (status, problem_type, title) = match &error {
            HttpChecksError::ProjectNotFound { project_id } => {
                return temps_core::api_problems::project_not_found(*project_id);
            }
            HttpChecksError::NotFound { .. } => (
                StatusCode::NOT_FOUND,
                "https://temps.sh/probs/http-check-not-found",
                "HTTP Check Not Found",
            ),
            HttpChecksError::SecretNotFound { .. } => (
                StatusCode::NOT_FOUND,
                "https://temps.sh/probs/secret-not-found",
                "Secret Not Found",
            ),
            HttpChecksError::Invalid { .. } | HttpChecksError::InvalidField { .. } => (
                StatusCode::BAD_REQUEST,
                "https://temps.sh/probs/invalid-http-check",
                "Invalid HTTP Check",
            ),
            HttpChecksError::Busy { .. } => (
                StatusCode::CONFLICT,
                "https://temps.sh/probs/http-check-busy",
                "HTTP Check Busy",
            ),
            HttpChecksError::Database { .. }
            | HttpChecksError::Encryption { .. }
            | HttpChecksError::SecretDecryption { .. }
            | HttpChecksError::Stored { .. }
            | HttpChecksError::HistoryStored { .. }
            | HttpChecksError::SecretHistoryStored { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "https://temps.sh/probs/http-check-failed",
                "HTTP check failed",
            ),
        };
        let mut builder = temps_core::error_builder::ErrorBuilder::new(status)
            .type_(problem_type)
            .title(title)
            .detail(error.to_string());
        if let HttpChecksError::InvalidField { field, .. } = &error {
            builder = builder.value("field", *field);
        }
        builder.build()
    }
}
/// `page` is 1-indexed; `0` is read as the first page. `page_size` defaults
/// to 20 and is clamped to 1-100.
#[derive(Deserialize, IntoParams)]
pub struct ListQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}
/// What an audited operation acted on; flattened so check events keep `check_id`.
#[derive(Serialize, Clone, Copy)]
#[serde(untagged)]
enum AuditTarget {
    Check { check_id: i32 },
    Variable { env_var_id: i32 },
    Secret { secret_id: i32 },
}
#[derive(Serialize)]
struct CheckAudit {
    context: AuditContext,
    project_id: i32,
    #[serde(flatten)]
    target: AuditTarget,
    operation: &'static str,
}
impl AuditOperation for CheckAudit {
    fn operation_type(&self) -> String {
        self.operation.into()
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
async fn audit(
    state: &HttpChecksState,
    user_id: i32,
    metadata: RequestMetadata,
    project_id: i32,
    target: AuditTarget,
    operation: &'static str,
) {
    let event = CheckAudit {
        context: AuditContext {
            user_id,
            ip_address: Some(metadata.ip_address),
            user_agent: metadata.user_agent,
        },
        project_id,
        target,
        operation,
    };
    if let Err(error) = state.audit.create_audit_log(&event).await {
        tracing::error!(project_id,operation,error=%error,"Could not record HTTP check audit event");
    }
}

#[utoipa::path(get, path="/projects/{project_id}/http-checks", tag="HTTP Checks", operation_id="listHttpChecks",
    params(("project_id"=i32,Path,description="Project ID"),ListQuery),
    responses((status=200,description="Success",body=HttpCheckList),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Check busy"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn list(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ListQuery>,
) -> Result<Json<HttpCheckList>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    Ok(Json(
        state
            .service
            .list(
                project_id,
                query.page.unwrap_or(1),
                temps_core::pagination::clamp_page_size(query.page_size),
            )
            .await?,
    ))
}

#[utoipa::path(get, path="/projects/{project_id}/http-checks/presets", tag="HTTP Checks", operation_id="listHttpCheckPresets",
    params(("project_id"=i32,Path,description="Project ID")),
    responses((status=200,description="Success",body=Vec<ProviderPreset>),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Check busy"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn presets(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path(project_id): Path<i32>,
) -> Result<Json<Vec<ProviderPreset>>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    Ok(Json(provider_presets()))
}

#[utoipa::path(post, path="/projects/{project_id}/env-vars/{env_var_id}/detect", tag="HTTP Checks", operation_id="detectEnvCredential",
    params(("project_id"=i32,Path,description="Project ID"),("env_var_id"=i32,Path,description="Environment variable ID")),
    responses((status=200,description="Success",body=DetectionView),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Check busy"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn detect(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, env_var_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<DetectionView>, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state.service.detect(project_id, env_var_id).await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        AuditTarget::Variable { env_var_id },
        "HTTP_CREDENTIAL_DETECTED",
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(post, path="/projects/{project_id}/http-checks", tag="HTTP Checks", operation_id="createHttpCheck",
    params(("project_id"=i32,Path,description="Project ID")),
    request_body=SaveHttpCheck,
    responses((status=200,description="Success",body=HttpCheckView),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Check busy"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn create(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(input): Json<SaveHttpCheck>,
) -> Result<Json<HttpCheckView>, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state.service.save(project_id, None, input).await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        AuditTarget::Check {
            check_id: result.id,
        },
        "HTTP_CHECK_CREATED",
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(get, path="/projects/{project_id}/http-checks/{check_id}", tag="HTTP Checks", operation_id="getHttpCheck",
    params(("project_id"=i32,Path,description="Project ID"),("check_id"=i32,Path,description="Check ID")),
    responses((status=200,description="The check, as listed (credentials are never returned)",body=HttpCheckView),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="No check with this ID in the project"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn get_one(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, check_id)): Path<(i32, i32)>,
) -> Result<Json<HttpCheckView>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    Ok(Json(state.service.get(project_id, check_id).await?))
}

#[utoipa::path(put, path="/projects/{project_id}/http-checks/{check_id}", tag="HTTP Checks", operation_id="updateHttpCheck",
    params(("project_id"=i32,Path,description="Project ID"),("check_id"=i32,Path,description="Check ID")),
    request_body=SaveHttpCheck,
    responses((status=200,description="Success",body=HttpCheckView),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Check busy"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn update(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, check_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(input): Json<SaveHttpCheck>,
) -> Result<Json<HttpCheckView>, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state
        .service
        .save(project_id, Some(check_id), input)
        .await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        AuditTarget::Check {
            check_id: result.id,
        },
        "HTTP_CHECK_UPDATED",
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(post, path="/projects/{project_id}/http-checks/{check_id}/run", tag="HTTP Checks", operation_id="runHttpCheck",
    params(("project_id"=i32,Path,description="Project ID"),("check_id"=i32,Path,description="Check ID")),
    responses((status=200,description="Success",body=HttpCheckView),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Check busy"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn run(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, check_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<HttpCheckView>, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        AuditTarget::Check { check_id },
        "HTTP_CHECK_REQUESTED",
    )
    .await;
    Ok(Json(state.service.run_now(project_id, check_id).await?))
}

#[utoipa::path(delete, path="/projects/{project_id}/http-checks/{check_id}", tag="HTTP Checks", operation_id="deleteHttpCheck",
    params(("project_id"=i32,Path,description="Project ID"),("check_id"=i32,Path,description="Check ID")),
    responses((status=200,description="Success"),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Check busy"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn delete(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, check_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<StatusCode, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    state.service.delete(project_id, check_id).await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        AuditTarget::Check { check_id },
        "HTTP_CHECK_DELETED",
    )
    .await;
    Ok(StatusCode::OK)
}

#[utoipa::path(get,path="/projects/{project_id}/http-checks/capabilities",tag="HTTP Checks",operation_id="getHttpChecksCapabilities",params(("project_id"=i32,Path)),responses((status=200,description="Capabilities",body=HttpChecksCapabilities),(status=401,description="Unauthorized"),(status=403,description="Forbidden")),security(("bearer_auth"=[])))]
pub async fn capabilities(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path(project_id): Path<i32>,
) -> Result<Json<HttpChecksCapabilities>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    Ok(Json(state.service.capabilities(project_id).await))
}
#[utoipa::path(patch,path="/projects/{project_id}/http-checks/{check_id}",tag="HTTP Checks",operation_id="setHttpCheckEnabled",params(("project_id"=i32,Path),("check_id"=i32,Path)),request_body=SetHttpCheckEnabled,responses((status=200,description="Updated check",body=HttpCheckView),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn set_enabled(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, check_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(body): Json<SetHttpCheckEnabled>,
) -> Result<Json<HttpCheckView>, Problem> {
    authorize_check_toggle(&auth, body.enabled)?;
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state
        .service
        .set_enabled(project_id, check_id, body.enabled)
        .await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        AuditTarget::Check { check_id },
        "HTTP_CHECK_ENABLED_CHANGED",
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(get,path="/projects/{project_id}/env-vars/{env_var_id}/history",tag="HTTP Checks",operation_id="listVariableHistory",params(("project_id"=i32,Path),("env_var_id"=i32,Path),ListQuery),responses((status=200,description="Variable activity and verification history",body=VariableHistoryList),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found")),security(("bearer_auth"=[])))]
pub async fn history(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, env_var_id)): Path<(i32, i32)>,
    Query(query): Query<ListQuery>,
) -> Result<Json<VariableHistoryList>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    Ok(Json(
        state
            .service
            .variable_history(
                project_id,
                env_var_id,
                query.page.unwrap_or(1),
                query
                    .page_size
                    .unwrap_or(15)
                    .clamp(1, temps_core::pagination::MAX_PAGE_SIZE),
            )
            .await?,
    ))
}
#[utoipa::path(post, path="/projects/{project_id}/secrets/{secret_id}/detect", tag="HTTP Checks", operation_id="detectSecretCredential",
    params(("project_id"=i32,Path,description="Project ID"),("secret_id"=i32,Path,description="Secret ID")),
    responses((status=200,description="Provider candidates and certificate detection; never the value",body=SecretDetectionView),(status=400,description="Secret is not in this project"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn detect_secret(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, secret_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<SecretDetectionView>, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    permission_guard!(auth, SecretsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state.service.detect_secret(project_id, secret_id).await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        AuditTarget::Secret { secret_id },
        "SECRET_CREDENTIAL_DETECTED",
    )
    .await;
    Ok(Json(result))
}

#[utoipa::path(get,path="/projects/{project_id}/secrets/{secret_id}/history",tag="HTTP Checks",operation_id="listSecretHistory",params(("project_id"=i32,Path),("secret_id"=i32,Path),ListQuery),responses((status=200,description="Secret activity and verification history; values are never recorded",body=VariableHistoryList),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Secret not found"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn secret_history(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<HttpChecksState>>,
    Path((project_id, secret_id)): Path<(i32, i32)>,
    Query(query): Query<ListQuery>,
) -> Result<Json<VariableHistoryList>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    Ok(Json(
        state
            .service
            .secret_history(
                project_id,
                secret_id,
                query.page.unwrap_or(1),
                temps_core::pagination::clamp_page_size(query.page_size),
            )
            .await?,
    ))
}
pub fn routes() -> Router<Arc<HttpChecksState>> {
    Router::new()
        .route(
            "/projects/{project_id}/env-vars/{env_var_id}/history",
            get(history),
        )
        .route("/projects/{project_id}/http-checks", get(list).post(create))
        .route("/projects/{project_id}/http-checks/presets", get(presets))
        .route(
            "/projects/{project_id}/http-checks/capabilities",
            get(capabilities),
        )
        .route(
            "/projects/{project_id}/http-checks/{check_id}",
            get(get_one).put(update).delete(delete).patch(set_enabled),
        )
        .route(
            "/projects/{project_id}/http-checks/{check_id}/run",
            post(run),
        )
        .route(
            "/projects/{project_id}/env-vars/{env_var_id}/detect",
            post(detect),
        )
        .route(
            "/projects/{project_id}/secrets/{secret_id}/history",
            get(secret_history),
        )
        .route(
            "/projects/{project_id}/secrets/{secret_id}/detect",
            post(detect_secret),
        )
}
#[derive(OpenApi)]
#[openapi(paths(list,get_one,presets,detect,create,update,run,delete,capabilities,set_enabled,history,detect_secret,secret_history),components(schemas(VariableHistoryDetails,VariableHistoryList,VariableHistoryEntry,HttpChecksCapabilities,SetHttpCheckEnabled,HttpCheckView,super::HttpCheckSpecView,HttpCheckList,SaveHttpCheck,DetectionView,SecretDetectionView,temps_credential_checks::Candidate,temps_credential_checks::ProviderPreset,temps_credential_checks::HttpCheckSpec,temps_credential_checks::LocalCheckSpec,temps_credential_checks::ExpiringArtifact,temps_credential_checks::ArtifactKind,temps_credential_checks::CheckKind,temps_credential_checks::VerificationResult)),tags((name="HTTP Checks",description="Credential checks for environment variables and secrets: provider HTTP verification and local expiry of certificates, SSH certificates, OpenPGP keys, kubeconfigs and JWTs")))]
pub struct HttpChecksApiDoc;

fn authorize_check_toggle(auth: &temps_authz::AuthContext, enabled: bool) -> Result<(), Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    if enabled {
        permission_guard!(auth, SecretsRead);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, response::IntoResponse};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::notifications::{EmailMessage, NotificationData, NotificationError};
    use tower::ServiceExt;

    const TEST_KEY: &str = "test-only-not-a-live-credential";
    fn session(role: temps_authz::Role) -> temps_authz::AuthContext {
        temps_authz::AuthContext::new_session(test_user(), role)
    }
    fn test_user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Test".into(),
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
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }
    #[test]
    fn resuming_requires_secret_permission_but_pausing_does_not() {
        let auth = session(temps_authz::Role::User);
        assert!(authorize_check_toggle(&auth, false).is_ok());
        assert_eq!(
            authorize_check_toggle(&auth, true)
                .unwrap_err()
                .into_response()
                .status(),
            StatusCode::FORBIDDEN
        );
        let admin = session(temps_authz::Role::Admin);
        assert!(authorize_check_toggle(&admin, true).is_ok());
    }

    struct NoAudit;
    #[async_trait::async_trait]
    impl temps_core::AuditLogger for NoAudit {
        async fn create_audit_log(&self, _: &dyn AuditOperation) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }
    struct NoNotifications;
    #[async_trait::async_trait]
    impl NotificationService for NoNotifications {
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(false)
        }
    }
    fn stored_secret(value: &str) -> temps_entities::secrets::Model {
        temps_entities::secrets::Model {
            id: 5,
            project_id: 10,
            environment_id: None,
            key: "DEPLOY_TOKEN".into(),
            value: EncryptionService::new_from_password(TEST_KEY)
                .encrypt_string(value)
                .unwrap(),
            include_in_preview: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }
    async fn call(
        db: MockDatabase,
        auth: Option<temps_authz::AuthContext>,
        method: &str,
        uri: &str,
    ) -> (StatusCode, String) {
        let service = HttpChecksService::new(
            Arc::new(db.into_connection()),
            Arc::new(EncryptionService::new_from_password(TEST_KEY)),
            Arc::new(NoNotifications),
        )
        .unwrap();
        let state = Arc::new(HttpChecksState {
            service: Arc::new(service),
            audit: Arc::new(NoAudit),
            project_access_checker: None,
        });
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(RequestMetadata {
            ip_address: "127.0.0.1".into(),
            user_agent: "test".into(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".into(),
            scheme: "http".into(),
            host: "localhost".into(),
            is_secure: false,
        });
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = routes().with_state(state).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }
    /// The recipe [`check_row`] stores, encrypted the way the service stores it.
    fn stored_spec() -> temps_credential_checks::HttpCheckSpec {
        temps_credential_checks::provider_presets().remove(0).spec
    }
    fn check_row(id: i32) -> temps_entities::http_checks::Model {
        let now = Utc::now();
        let encryption = EncryptionService::new_from_password(TEST_KEY);
        temps_entities::http_checks::Model {
            id,
            project_id: 10,
            env_var_id: None,
            secret_id: None,
            kind: "http".into(),
            name: "Example endpoint".into(),
            automatic_provider: None,
            encrypted_spec: encryption
                .encrypt_string(&serde_json::to_string(&stored_spec()).unwrap())
                .unwrap(),
            encrypted_credential: Some(encryption.encrypt_string("credential-value").unwrap()),
            enabled: true,
            interval_seconds: 86400,
            next_check_at: now,
            lease_until: None,
            lease_token: None,
            last_result: None,
            last_checked_at: None,
            last_notified_fingerprint: String::new(),
            consecutive_unknowns: 0,
            created_at: now,
            updated_at: now,
        }
    }
    #[tokio::test]
    async fn reading_one_check_requires_authentication_and_environments_read() {
        let (status, _) = call(
            MockDatabase::new(DatabaseBackend::Postgres),
            None,
            "GET",
            "/projects/10/http-checks/1",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let no_read = temps_authz::AuthContext::new_api_key(
            test_user(),
            None,
            Some(vec![temps_authz::Permission::EnvironmentsWrite]),
            "ci".into(),
            3,
        );
        let (status, _) = call(
            MockDatabase::new(DatabaseBackend::Postgres),
            Some(no_read),
            "GET",
            "/projects/10/http-checks/1",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    #[tokio::test]
    async fn reading_one_check_returns_it_or_a_404_naming_it() {
        let (status, body) = call(
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![check_row(1)]]),
            Some(session(temps_authz::Role::User)),
            "GET",
            "/projects/10/http-checks/1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["id"], 1);
        // #2113: the recipe reads back, the credential does not.
        assert_eq!(view["spec"]["url"], stored_spec().url, "{body}");
        assert_eq!(view["has_credential"], true, "{body}");
        assert!(!body.contains("credential-value"), "{body}");

        let (status, body) = call(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::http_checks::Model>::new()]),
            Some(session(temps_authz::Role::User)),
            "GET",
            "/projects/10/http-checks/7",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains('7') && body.contains("10"), "{body}");
    }
    #[tokio::test]
    async fn secret_endpoints_require_authentication() {
        for (method, uri) in [
            ("GET", "/projects/10/secrets/5/history"),
            ("POST", "/projects/10/secrets/5/detect"),
        ] {
            let (status, _) = call(
                MockDatabase::new(DatabaseBackend::Postgres),
                None,
                method,
                uri,
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }
    #[tokio::test]
    async fn secret_detection_requires_secret_read_and_never_returns_the_value() {
        let (status, _) = call(
            MockDatabase::new(DatabaseBackend::Postgres),
            Some(session(temps_authz::Role::User)),
            "POST",
            "/projects/10/secrets/5/detect",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let (status, body) = call(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![stored_secret(token)]]),
            Some(session(temps_authz::Role::Admin)),
            "POST",
            "/projects/10/secrets/5/detect",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["secret_id"], 5);
        assert_eq!(view["local_artifacts"], serde_json::json!([]));
        assert!(!body.contains(token));
    }
    #[tokio::test]
    async fn secret_history_reports_missing_secrets_as_not_found() {
        let (status, body) = call(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::secrets::Model>::new()]),
            Some(session(temps_authz::Role::User)),
            "GET",
            "/projects/10/secrets/5/history",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(
            body.contains("Secret 5 was not found in project 10"),
            "{body}"
        );
    }
    #[test]
    fn check_audit_events_keep_their_original_shape() {
        let event = CheckAudit {
            context: AuditContext {
                user_id: 1,
                ip_address: None,
                user_agent: "test".into(),
            },
            project_id: 10,
            target: AuditTarget::Check { check_id: 3 },
            operation: "HTTP_CHECK_CREATED",
        };
        let json: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&event).unwrap()).unwrap();
        assert_eq!(json["check_id"], 3);
        let event = CheckAudit {
            target: AuditTarget::Secret { secret_id: 5 },
            ..event
        };
        let json: serde_json::Value =
            serde_json::from_str(&AuditOperation::serialize(&event).unwrap()).unwrap();
        assert_eq!(json["secret_id"], 5);
        assert!(json.get("check_id").is_none());
    }
    /// #2435: `page_size=0` is served as one and echoed as one; 101 as 100.
    #[tokio::test]
    async fn the_list_serves_and_echoes_the_clamped_page_size() {
        for (requested, served) in [(0u64, 1u64), (101, 100)] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![maplit::btreemap! {
                    "id" => sea_orm::Value::Int(Some(10)),
                }]])
                .append_query_results([[maplit::btreemap! {
                    "num_items" => sea_orm::Value::BigInt(Some(0)),
                }]])
                .append_query_results([Vec::<temps_entities::http_checks::Model>::new()]);
            let (status, body) = call(
                db,
                Some(session(temps_authz::Role::Admin)),
                "GET",
                &format!("/projects/10/http-checks?page_size={requested}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let json: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(json["page_size"], served, "requested {requested}");
        }
    }
}
