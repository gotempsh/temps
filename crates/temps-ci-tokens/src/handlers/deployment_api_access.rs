// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a project's deployments may do in the Temps API.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    response::IntoResponse,
    Extension, Json,
};
use temps_auth::{permission_guard, project_access_guard, require_sensitive_action, RequireAuth};
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, RequestMetadata, SensitiveAction};
use temps_entities::project_deployment_api_access::{
    permissions_for, DeploymentApiAccess, SetDeploymentApiAccessRequest,
};
use tracing::error;

use super::audit::DeploymentApiAccessChangedAudit;
use super::deployment_tokens::{enforce_permission_ceiling, DeploymentTokenAppState};
use crate::services::deployment_token_service::DeploymentApiAccessResponse;

/// What the project's deployments may do in the Temps API
#[utoipa::path(
    tag = "Deployment Tokens",
    get,
    path = "/projects/{project_id}/deployment-access",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "The project's choice, the default it was created with, or full access when neither is stored", body = DeploymentApiAccessResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn get_deployment_api_access(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DeploymentTokenAppState>>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentTokensRead);
    project_access_guard!(auth, project_id, app_state.project_access_checker);

    let access = app_state
        .deployment_token_service
        .deployment_api_access(project_id)
        .await
        .map_err(|e| e.to_problem())?;
    Ok(Json(access))
}

/// Choose what the project's deployments may do in the Temps API
///
/// Applies at once to the token running deployments hold, and to the next
/// deploys. With `none`, deploys stop injecting `TEMPS_API_TOKEN`, and the
/// token already handed out can only send telemetry. A token that was
/// deactivated or has expired stays that way. The caller must hold every
/// permission the choice gives.
#[utoipa::path(
    tag = "Deployment Tokens",
    put,
    path = "/projects/{project_id}/deployment-access",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = SetDeploymentApiAccessRequest,
    responses(
        (status = 200, description = "The choice was stored and applied", body = DeploymentApiAccessResponse),
        (status = 400, description = "No feature chosen, or features listed with another mode"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or the choice gives more than the caller holds"),
        (status = 404, description = "Project not found"),
        (status = 428, description = "This installation asks for the second factor before deployments are given access; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn set_deployment_api_access(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<DeploymentTokenAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(project_id): Path<i32>,
    Json(request): Json<SetDeploymentApiAccessRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentTokensWrite);
    project_access_guard!(auth, project_id, app_state.project_access_checker);
    // Choosing none only takes away, so it asks for nothing more.
    if request.mode != DeploymentApiAccess::NoToken {
        // Held to the whole choice, not to what it adds: a token may have been
        // narrowed by hand since, and storing the same choice again widens it.
        enforce_permission_ceiling(&auth, &permissions_for(request.mode, &request.features))?;
        // For the same reason this asks whenever the choice gives anything.
        require_sensitive_action(
            app_state.sensitive_action_authorizer.as_ref(),
            &auth,
            SensitiveAction::AllowDeploymentApiAccess {
                project_id: Some(project_id),
            },
        )
        .await?;
    }

    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // On its own task: a client that disconnects cannot stop it between the
    // change and its audit entry.
    let access = run_to_completion(
        format!("change the API access of project {project_id}'s deployments"),
        set_and_audit(app_state, project_id, request, context),
    )
    .await?;
    Ok(Json(access))
}

async fn set_and_audit(
    app_state: Arc<DeploymentTokenAppState>,
    project_id: i32,
    request: SetDeploymentApiAccessRequest,
    context: AuditContext,
) -> Result<DeploymentApiAccessResponse, Problem> {
    let change = app_state
        .deployment_token_service
        .set_deployment_api_access(project_id, request)
        .await
        .map_err(|e| {
            error!(project_id, error = %e, "Failed to change deployment API access");
            e.to_problem()
        })?;

    let audit = DeploymentApiAccessChangedAudit {
        context,
        project_id,
        previous_mode: change.previous_mode.as_str(),
        mode: change.access.mode.as_str(),
        features: change
            .access
            .features
            .iter()
            .map(|feature| feature.as_str())
            .collect(),
        updated_tokens: change.updated_tokens,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!(project_id, error = %e, "Failed to audit a deployment API access change");
    }
    Ok(change.access)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_auth::{AuthContext, Role};
    use tower::ServiceExt;

    use crate::handlers::deployment_tokens::configure_routes;
    use crate::services::deployment_token_service::DeploymentTokenService;

    /// Answers every sensitive action the same way.
    struct Decide(temps_core::SensitiveActionDecision);

    #[async_trait::async_trait]
    impl temps_core::SensitiveActionAuthorizer for Decide {
        async fn authorize(
            &self,
            action: &SensitiveAction,
            _: &temps_core::SensitiveActionPrincipal,
        ) -> Result<
            temps_core::SensitiveActionDecision,
            temps_core::SensitiveActionAuthorizationError,
        > {
            assert!(
                matches!(action, SensitiveAction::AllowDeploymentApiAccess { .. }),
                "{action:?}"
            );
            Ok(self.0.clone())
        }
    }

    const ALLOW: temps_core::SensitiveActionDecision = temps_core::SensitiveActionDecision::Allow;

    struct NoAudit;

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for NoAudit {
        async fn create_audit_log(
            &self,
            _: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    /// Stored, as a sign-in is: any other session is refused.
    fn session(role: Role) -> AuthContext {
        let now = chrono::Utc::now();
        AuthContext::new_persisted_session(
            temps_entities::users::Model {
                id: 42,
                name: "Test User".to_string(),
                email: "user42@example.com".to_string(),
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
            },
            role,
            7,
        )
    }

    /// The status of a request, over a database that answers nothing: a
    /// request that gets past the guards ends in a 500.
    async fn status(auth: Option<AuthContext>, method: &str, body: &str) -> StatusCode {
        status_when(ALLOW, auth, method, body).await
    }

    async fn status_when(
        decision: temps_core::SensitiveActionDecision,
        auth: Option<AuthContext>,
        method: &str,
        body: &str,
    ) -> StatusCode {
        let service = DeploymentTokenService::new(
            Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "test-only-key",
            )),
        );
        send(service, Arc::new(NoAudit), decision, 5, auth, method, body).await
    }

    /// The status of an error, after checking that a client can read it: every
    /// one is Problem Details with a title and a detail.
    async fn problem_status(response: axum::response::Response) -> StatusCode {
        let status = response.status();
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "application/problem+json",
            "{status}"
        );
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        for field in ["title", "detail"] {
            assert!(
                body[field].as_str().is_some_and(|text| !text.is_empty()),
                "{field}: {body}"
            );
        }
        status
    }

    async fn send(
        service: DeploymentTokenService,
        audit_service: Arc<dyn temps_core::AuditLogger>,
        decision: temps_core::SensitiveActionDecision,
        project_id: i32,
        auth: Option<AuthContext>,
        method: &str,
        body: &str,
    ) -> StatusCode {
        let state = Arc::new(DeploymentTokenAppState {
            deployment_token_service: Arc::new(service),
            audit_service,
            project_access_checker: None,
            sensitive_action_authorizer: Arc::new(Decide(decision)),
        });
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/projects/{project_id}/deployment-access"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        request.extensions_mut().insert(RequestMetadata {
            ip_address: "192.0.2.1".to_string(),
            user_agent: "test".to_string(),
            headers: Default::default(),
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
        let response = configure_routes()
            .with_state(state)
            .oneshot(request)
            .await
            .unwrap();
        if response.status().is_success() {
            response.status()
        } else {
            problem_status(response).await
        }
    }

    const FULL: &str = r#"{"mode":"full"}"#;

    #[tokio::test]
    async fn signing_in_is_required() {
        for (method, body) in [("GET", ""), ("PUT", FULL)] {
            assert_eq!(status(None, method, body).await, StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn a_choice_cannot_give_more_than_the_caller_holds() {
        for body in [FULL, r#"{"mode":"features","features":["visitors"]}"#] {
            assert_eq!(
                status(Some(session(Role::User)), "PUT", body).await,
                StatusCode::FORBIDDEN,
                "{body}"
            );
        }
        // Within the caller's own permissions it reaches the service.
        for body in [
            r#"{"mode":"none"}"#,
            r#"{"mode":"features","features":["analytics"]}"#,
        ] {
            assert_eq!(
                status(Some(session(Role::User)), "PUT", body).await,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{body}"
            );
        }
        assert_eq!(
            status(Some(session(Role::Admin)), "PUT", FULL).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// Choosing none gives nothing, not even telemetry a token did not send
    /// before, so whoever may write tokens may choose it.
    #[tokio::test]
    async fn taking_access_away_needs_nothing_the_choice_would_give() {
        let key = || {
            AuthContext::new_api_key(
                session(Role::User).user.unwrap(),
                None,
                Some(vec![temps_auth::Permission::DeploymentTokensWrite]),
                "tokens only".to_string(),
                3,
            )
        };
        for (body, expected) in [
            (r#"{"mode":"none"}"#, StatusCode::INTERNAL_SERVER_ERROR),
            (
                r#"{"mode":"features","features":["analytics"]}"#,
                StatusCode::FORBIDDEN,
            ),
        ] {
            assert_eq!(status(Some(key()), "PUT", body).await, expected, "{body}");
        }
    }

    /// Giving access waits for the second factor. Taking it away does not, and
    /// reaches the service.
    #[tokio::test]
    async fn giving_access_waits_for_the_second_factor() {
        let ask = || temps_core::SensitiveActionDecision::RequireVerification {
            mfa_setup_required: false,
        };
        for (body, expected) in [
            (FULL, StatusCode::PRECONDITION_REQUIRED),
            (
                r#"{"mode":"features","features":["analytics"]}"#,
                StatusCode::PRECONDITION_REQUIRED,
            ),
            (r#"{"mode":"none"}"#, StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            assert_eq!(
                status_when(ask(), Some(session(Role::Admin)), "PUT", body).await,
                expected,
                "{body}"
            );
        }
    }

    /// An app cannot widen what it may do with the token it was given.
    #[tokio::test]
    async fn a_deployment_token_cannot_change_or_read_it() {
        let token = || {
            AuthContext::new_deployment_token(
                5,
                None,
                None,
                1,
                "app".to_string(),
                vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
            )
        };
        for (method, body) in [("GET", ""), ("PUT", FULL)] {
            assert_eq!(
                status(Some(token()), method, body).await,
                StatusCode::FORBIDDEN
            );
        }
    }

    /// An audit log that waits, so the request can be dropped meanwhile.
    #[derive(Default)]
    struct SlowAudit {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        recorded: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for SlowAudit {
        async fn create_audit_log(
            &self,
            _: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.entered.notify_one();
            self.release.notified().await;
            self.recorded.notify_one();
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_client_that_disconnects_does_not_stop_the_audit() {
        let Some((_db, service, project)) =
            crate::services::deployment_token_service::tests::setup_test_env().await
        else {
            return;
        };
        let audit = Arc::new(SlowAudit::default());
        let mut request = tokio::spawn(send(
            service,
            audit.clone(),
            ALLOW,
            project.id,
            Some(session(Role::Admin)),
            "PUT",
            FULL,
        ));
        tokio::select! {
            () = audit.entered.notified() => {}
            early = &mut request => panic!("answered before the audit: {early:?}"),
        }
        request.abort();
        assert!(request.await.expect_err("aborted").is_cancelled());
        audit.release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            audit.recorded.notified(),
        )
        .await
        .expect("the audit is still recorded");
    }
}
