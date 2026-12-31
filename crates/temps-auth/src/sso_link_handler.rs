// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The link between an account and the identity it signs in with through
//! single sign-on: reading your own, allowing your next sign-in to link one,
//! and an administrator resetting another user's.
//!
//! A sign-in links an identity to an account once and never replaces it. On a
//! provider that confirms admin access (`confirm_privileged_roles`, other than
//! the Temps Cloud one) it also never links one to an account that holds a
//! privileged role by itself (see `crate::oidc_service`); other providers
//! link by email as they always did. These endpoints are the deliberate
//! decisions that path asks for.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::{ApprovedChange, AuditContext, RequestMetadata, SensitiveAction, UtcDateTime};
use tracing::{error, info};
use utoipa::ToSchema;

use crate::context::{AuthContext, AuthSource};
use crate::handlers::{account_approval, authorize_admin_target};
use crate::sso_audit::{SsoLinkAllowedAudit, SsoLinkResetAudit};
use crate::state::AuthState;
use crate::{HeldTarget, RequireAuth};

/// One identity the caller signs in with.
#[derive(Debug, Serialize, ToSchema)]
pub struct SsoLinkedIdentity {
    pub provider_id: i32,
    #[schema(example = "Company directory")]
    pub provider_name: String,
    /// When the identity was linked to the account.
    #[schema(value_type = String, format = DateTime, example = "2026-01-15T10:30:00Z")]
    pub linked_at: UtcDateTime,
}

/// The caller's single sign-on link.
#[derive(Debug, Serialize, ToSchema)]
pub struct SsoLinkStatusResponse {
    /// The identities linked to the account, one per provider at most.
    pub identities: Vec<SsoLinkedIdentity>,
    /// When the account holds a privileged role: the enabled providers that
    /// confirm admin access (`confirm_privileged_roles`) and have no identity
    /// linked to it. Signing in through one links an identity only after
    /// `POST /users/me/sso-link/allow` for that provider, or an
    /// administrator's reset of the link there.
    pub withheld: Vec<SsoWithheldLink>,
}

/// A provider whose sign-in does not link to the caller's account by itself.
#[derive(Debug, Serialize, ToSchema)]
pub struct SsoWithheldLink {
    pub provider_id: i32,
    #[schema(example = "Contractor directory")]
    pub provider_name: String,
    /// Set while the next sign-in through this provider may link an identity.
    #[schema(value_type = Option<String>, format = DateTime, example = "2026-01-15T11:30:00Z")]
    pub link_allowed_until: Option<UtcDateTime>,
}

/// Which provider may link an identity to the caller's account.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AllowSsoLinkRequest {
    #[schema(example = 3)]
    pub provider_id: i32,
}

/// Returned when the caller allows their next sign-in through a provider to
/// link an identity.
#[derive(Debug, Serialize, ToSchema)]
pub struct AllowSsoLinkResponse {
    pub provider_id: i32,
    #[schema(example = "Contractor directory")]
    pub provider_name: String,
    /// The sign-in must complete before this instant.
    #[schema(value_type = String, format = DateTime, example = "2026-01-15T11:30:00Z")]
    pub link_allowed_until: UtcDateTime,
}

/// Returned when an administrator resets another user's single sign-on link
/// at one provider.
#[derive(Debug, Serialize, ToSchema)]
pub struct ResetUserSsoLinkResponse {
    /// How many identities were unlinked from the user: one, or none when
    /// they had no link at that provider.
    #[schema(example = 1)]
    pub identities_removed: u64,
    /// How many of the user's sessions were signed out by the reset.
    #[schema(example = 2)]
    pub sessions_revoked: u64,
    /// Whether a role the user was waiting to have confirmed was withdrawn.
    /// Their next sign-in asks for it again if the claims still name it.
    #[schema(example = false)]
    pub role_request_withdrawn: bool,
    /// The user's next sign-in through the provider links an identity again
    /// if it completes before this instant (an hour after the reset). After it, a sign-in
    /// still links by email, except into an account with a privileged role
    /// through a provider that confirms admin access
    /// (`confirm_privileged_roles`, other than the Temps Cloud one): that one
    /// needs another reset, or the user allowing the link themselves.
    #[schema(value_type = String, format = DateTime, example = "2026-01-15T11:30:00Z")]
    pub link_allowed_until: UtcDateTime,
}

/// The signed-in user behind an interactive session.
///
/// Changing which identity may sign in to an account is the account holder's
/// own, interactive decision: a leaked API key, CLI token or deployment token
/// must not be able to open the account to a new identity.
fn require_session_user(auth: &AuthContext) -> Result<&temps_entities::users::Model, Problem> {
    match (&auth.source, auth.user.as_ref()) {
        (AuthSource::Session { .. }, Some(user)) => Ok(user),
        (AuthSource::Session { .. }, None)
        | (AuthSource::CliToken { .. }, _)
        | (AuthSource::ApiKey { .. }, _)
        | (AuthSource::DeploymentToken { .. }, _) => Err(problem_new(StatusCode::FORBIDDEN)
            .with_title("Interactive Session Required")
            .with_detail(
                "Managing your single sign-on link requires a signed-in user session. \
                 API keys, CLI tokens and deployment tokens cannot do it.",
            )),
    }
}

/// The caller's own single sign-on link.
#[utoipa::path(
    tag = "Users",
    get,
    path = "/users/me/sso-link",
    operation_id = "get_own_sso_link",
    responses(
        (status = 200, description = "The identities linked to the caller's account", body = SsoLinkStatusResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn get_own_sso_link(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<SsoLinkStatusResponse>, Problem> {
    let user = require_session_user(&auth)?;
    let status = app_state.oidc_service.sso_link_status(user.id).await?;
    Ok(Json(SsoLinkStatusResponse {
        identities: status
            .identities
            .into_iter()
            .map(|identity| SsoLinkedIdentity {
                provider_id: identity.provider_id,
                provider_name: identity.provider_name,
                linked_at: identity.linked_at,
            })
            .collect(),
        withheld: status
            .withheld
            .into_iter()
            .map(|link| SsoWithheldLink {
                provider_id: link.provider_id,
                provider_name: link.provider_name,
                link_allowed_until: link.link_allowed_until,
            })
            .collect(),
    }))
}

/// Allow the caller's next single sign-on through one provider to link an
/// identity to their account.
///
/// Signing in through a provider links an identity to an account that has the
/// same email. The exception is an account that holds a privileged role,
/// signing in through a provider that confirms admin access
/// (`confirm_privileged_roles`; the Temps Cloud provider is exempt): then the
/// account holder decides first, here, from a session they are already signed
/// in to. The decision is for the provider it names and no other, stays open for an
/// hour and is spent by the first link there. It removes nothing and ends no session.
#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/me/sso-link/allow",
    operation_id = "allow_own_sso_link",
    request_body = AllowSsoLinkRequest,
    responses(
        (status = 200, description = "The next sign-in through the provider may link an identity", body = AllowSsoLinkResponse),
        (status = 422, description = "The body does not name a provider"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 404, description = "Provider not found"),
        (status = 428, description = "Recent identity verification (step-up) required"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn allow_own_sso_link(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<AllowSsoLinkRequest>,
) -> Result<Json<AllowSsoLinkResponse>, Problem> {
    let user = require_session_user(&auth)?;
    crate::require_sensitive_action(
        app_state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::AllowOwnSsoLink,
    )
    .await?;

    let context = AuditContext {
        user_id: user.id,
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };
    let username = user.name.clone();
    let user_id = user.id;
    let provider_id = request.provider_id;
    // The permit and its audit entry run to the end even if the client leaves.
    let (provider_name, link_allowed_until) =
        crate::handler_task::run_to_completion("allow a single sign-on link", async move {
            let (provider_name, link_allowed_until) = app_state
                .oidc_service
                .allow_sso_link(user_id, provider_id)
                .await?;
            let audit = SsoLinkAllowedAudit {
                context,
                username,
                provider_id,
                provider_name: provider_name.clone(),
                link_allowed_until,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!(user_id, "Failed to create audit log: {e}");
            }
            Ok((provider_name, link_allowed_until))
        })
        .await?;

    Ok(Json(AllowSsoLinkResponse {
        provider_id,
        provider_name,
        link_allowed_until,
    }))
}

/// Reset another user's single sign-on link at one provider (admin only).
///
/// For a user whose identity at the provider was replaced: the identity
/// linked to their account there is removed, every session they have is
/// revoked, a pending first-login password change and a role request are
/// cancelled, and their next sign-in through that provider links an identity
/// again if it completes within the hour. Their links at other providers,
/// password, second factor, roles and API keys are left alone.
///
/// Gated exactly like `DELETE /users/{user_id}/mfa`: `users:manage`, not on
/// yourself, and a recent step-up for an MFA-enrolled administrator. While
/// approvals are on it waits for a second person.
#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/{user_id}/sso-link/{provider_id}",
    operation_id = "reset_user_sso_link",
    responses(
        (status = 200, description = "Identity unlinked and the user's sessions revoked", body = ResetUserSsoLinkResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "users:manage required, attempted to reset your own link, or a second person must approve it first (`APPROVAL_REQUIRED`)"),
        (status = 404, description = "User or provider not found"),
        (status = 409, description = "User is deleted, an approved reset no longer matches the account or the provider it was held against (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again; nothing was changed"),
        (status = 428, description = "Recent identity verification (step-up) required"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("user_id" = i32, Path, description = "User ID"),
        ("provider_id" = i32, Path, description = "The provider whose link is reset")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn reset_user_sso_link(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<ApprovedChange>>,
    Path((user_id, provider_id)): Path<(i32, i32)>,
    held: HeldTarget,
) -> Result<Json<ResetUserSsoLinkResponse>, Problem> {
    // `users:manage` gate (+ no self-target) lives in authorize_admin_target.
    if let Err(denied) = authorize_admin_target(&auth, user_id) {
        error!(
            "Denied single sign-on link reset by user {} for target {}: {:?}",
            auth.user_id(),
            user_id,
            denied
        );
        return Err(temps_core::error_builder::forbidden().build());
    }

    let (target, provider) = app_state
        .oidc_service
        .link_to_reset(user_id, provider_id)
        .await?;
    let clearance = account_approval::require_for_link_reset(
        account_approval::Call {
            gate: &app_state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held: held.without_body(),
        },
        &target,
        &provider,
    )
    .await?;

    let admin_id = auth.user_id();
    let context = AuditContext {
        user_id: admin_id,
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    };
    // The reset and its audit entry run to the end even if the client leaves.
    let reset = crate::handler_task::run_to_completion(
        "reset a single sign-on link",
        async move {
            let reset = app_state
                .oidc_service
                .reset_user_sso_link(user_id, provider_id, &clearance)
                .await?;
            info!(
                "Admin {admin_id} reset the single sign-on link of user {user_id} at provider {provider_id} ({} identity(ies) removed, {} session(s) revoked)",
                reset.identities_removed,
                reset.sessions_revoked
            );
            let audit = SsoLinkResetAudit {
                context,
                target_user_id: user_id,
                username: reset.user.name.clone(),
                provider_id,
                provider_name: reset.provider_name.clone(),
                identities_removed: reset.identities_removed,
                role_request_withdrawn: reset.role_request_withdrawn,
                sessions_revoked: reset.sessions_revoked,
                link_allowed_until: reset.link_allowed_until,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!(user_id, "Failed to create audit log: {e}");
            }
            Ok(reset)
        },
    )
    .await?;

    Ok(Json(ResetUserSsoLinkResponse {
        identities_removed: reset.identities_removed,
        role_request_withdrawn: reset.role_request_withdrawn,
        sessions_revoked: reset.sessions_revoked,
        link_allowed_until: reset.link_allowed_until,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_test_support::{
        insert_user, recording_auth_state, router, send, session_cookie, RecordingAudit,
    };
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
    use temps_entities::types::RoleType;
    use temps_entities::{oidc_providers, user_oidc_identities, user_sso_link_permits, users};
    use temps_test_utils::TestDatabase;

    struct Fixture {
        _test_db: TestDatabase,
        db: Arc<sea_orm::DatabaseConnection>,
        state: Arc<AuthState>,
        audit: Arc<RecordingAudit>,
        app: axum::Router,
        provider: oidc_providers::Model,
    }

    async fn fixture() -> Option<Fixture> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return None;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.db.clone();
        let audit = Arc::new(RecordingAudit::default());
        let state = recording_auth_state(db.clone(), audit.clone());
        state.user_service.initialize_roles().await.unwrap();
        let app = router(state.clone(), db.clone());
        let provider = oidc_providers::ActiveModel {
            name: Set("Company directory".to_string()),
            issuer_url: Set("https://idp.example.test".to_string()),
            client_id: Set("console".to_string()),
            client_secret_encrypted: Set("sealed".to_string()),
            scopes: Set("openid email profile".to_string()),
            jit_provisioning: Set(true),
            enabled: Set(true),
            template: Set("generic".to_string()),
            group_claim: Set("groups".to_string()),
            role_claim: Set("roles".to_string()),
            default_role: Set("user".to_string()),
            trust_idp_email: Set(false),
            managed_by_cloud: Set(false),
            admin_only_role_required: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        Some(Fixture {
            _test_db: test_db,
            db,
            state,
            audit,
            app,
            provider,
        })
    }

    impl Fixture {
        /// The providers the signed-in user has to allow a link for.
        async fn withheld(&self, cookie: &str) -> Vec<String> {
            let (status, body) = send(
                &self.app,
                "GET",
                "/users/me/sso-link",
                Some(("cookie", cookie)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["withheld"]
                .as_array()
                .expect("a list")
                .iter()
                .map(|link| {
                    link["provider_name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string()
                })
                .collect()
        }

        /// Another provider, one that confirms admin access.
        async fn confirming_provider(&self, name: &str) -> oidc_providers::Model {
            oidc_providers::ActiveModel {
                name: Set(name.to_string()),
                issuer_url: Set(format!(
                    "https://idp.example.test/{}",
                    name.to_lowercase().replace(' ', "-")
                )),
                client_id: Set("console".to_string()),
                client_secret_encrypted: Set("sealed".to_string()),
                scopes: Set("openid email profile".to_string()),
                jit_provisioning: Set(true),
                enabled: Set(true),
                template: Set("generic".to_string()),
                group_claim: Set("groups".to_string()),
                role_claim: Set("roles".to_string()),
                default_role: Set("user".to_string()),
                trust_idp_email: Set(false),
                managed_by_cloud: Set(false),
                admin_only_role_required: Set(false),
                confirm_privileged_roles: Set(true),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap()
        }

        async fn user(&self, label: &str, admin: bool) -> users::Model {
            let user = insert_user(
                &self.db,
                &format!("{label}-{}@example.test", uuid::Uuid::new_v4()),
            )
            .await;
            let role = if admin {
                RoleType::Admin
            } else {
                RoleType::User
            };
            self.state
                .user_service
                .assign_role_by_type(user.id, role)
                .await
                .unwrap();
            user
        }

        async fn link(&self, user: &users::Model, subject: &str) {
            user_oidc_identities::ActiveModel {
                user_id: Set(user.id),
                provider_id: Set(self.provider.id),
                subject: Set(subject.to_string()),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap();
            let mut active: users::ActiveModel = user.clone().into();
            active.oidc_provider_id = Set(Some(self.provider.id));
            active.oidc_subject = Set(Some(subject.to_string()));
            active.update(self.db.as_ref()).await.unwrap();
        }

        async fn identity_subjects(&self, user_id: i32) -> Vec<String> {
            user_oidc_identities::Entity::find()
                .filter(user_oidc_identities::Column::UserId.eq(user_id))
                .all(self.db.as_ref())
                .await
                .unwrap()
                .into_iter()
                .map(|identity| identity.subject)
                .collect()
        }

        async fn permit(&self, user_id: i32) -> Option<user_sso_link_permits::Model> {
            user_sso_link_permits::Entity::find()
                .filter(user_sso_link_permits::Column::UserId.eq(user_id))
                .one(self.db.as_ref())
                .await
                .unwrap()
        }
    }

    /// The HTTP status is asserted by the caller; Problem bodies here carry no
    /// `status` member, only `type`, `title` and `detail`.
    fn assert_problem(body: &serde_json::Value) {
        assert!(body["title"].is_string(), "a Problem has a title: {body}");
        assert!(body["detail"].is_string(), "a Problem has a detail: {body}");
    }

    #[tokio::test]
    async fn every_route_answers_401_without_a_session() {
        let Some(fx) = fixture().await else {
            return;
        };
        let target = fx.user("target", false).await;
        for (method, uri) in [
            ("GET", "/users/me/sso-link".to_string()),
            ("POST", "/users/me/sso-link/allow".to_string()),
            (
                "DELETE",
                format!("/users/{}/sso-link/{}", target.id, fx.provider.id),
            ),
        ] {
            let (status, body) = send(&fx.app, method, &uri, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {body}");
        }
        assert!(fx.audit.events().is_empty());
    }

    #[tokio::test]
    async fn an_admin_resets_another_users_link_and_signs_them_out() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", true).await;
        let admin_cookie = session_cookie(&fx.state, admin.id).await;
        let target = fx.user("target", false).await;
        fx.link(&target, "subject-target").await;
        let target_cookie = session_cookie(&fx.state, target.id).await;
        let neighbour = fx.user("neighbour", false).await;
        fx.link(&neighbour, "subject-neighbour").await;
        let neighbour_cookie = session_cookie(&fx.state, neighbour.id).await;

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/{}/sso-link/{}", target.id, fx.provider.id),
            Some(("cookie", &admin_cookie)),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["identities_removed"], 1, "{body}");
        assert_eq!(body["sessions_revoked"], 1, "{body}");
        let allowed_until = body["link_allowed_until"].as_str().expect("a timestamp");
        assert!(
            allowed_until.ends_with('Z'),
            "ISO 8601 with Z: {allowed_until}"
        );

        assert!(fx.identity_subjects(target.id).await.is_empty());
        let stored = users::Entity::find_by_id(target.id)
            .one(fx.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.oidc_subject, None);
        assert_eq!(stored.oidc_provider_id, None);
        assert!(fx.permit(target.id).await.is_some());
        let (status, _) = send(
            &fx.app,
            "GET",
            "/user/me",
            Some(("cookie", &target_cookie)),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a session from before the reset must be signed out"
        );

        // Neither the administrator nor an unrelated user is affected.
        assert_eq!(
            fx.identity_subjects(neighbour.id).await,
            vec!["subject-neighbour".to_string()]
        );
        assert!(fx.permit(neighbour.id).await.is_none());
        for cookie in [&admin_cookie, &neighbour_cookie] {
            let (status, body) =
                send(&fx.app, "GET", "/user/me", Some(("cookie", cookie)), None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }

        let events = fx.audit.events();
        assert_eq!(events.len(), 1, "the reset is audited once: {events:?}");
        assert_eq!(events[0].operation_type, "SSO_LINK_RESET");
        assert_eq!(events[0].user_id, Some(admin.id));
        assert_eq!(events[0].data["target_user_id"], target.id);
        assert_eq!(events[0].data["provider_id"], fx.provider.id);
        assert_eq!(events[0].data["provider_name"], "Company directory");
        assert_eq!(events[0].data["identities_removed"], 1);
        assert_eq!(events[0].data["sessions_revoked"], 1);
    }

    #[tokio::test]
    async fn the_reset_refuses_the_wrong_caller_or_target() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", true).await;
        let admin_cookie = session_cookie(&fx.state, admin.id).await;
        let plain = fx.user("plain", false).await;
        let plain_cookie = session_cookie(&fx.state, plain.id).await;
        let target = fx.user("target", false).await;
        fx.link(&target, "subject-target").await;

        let provider_id = fx.provider.id;
        let reset = |cookie: String, id: i32| {
            let app = fx.app.clone();
            async move {
                send(
                    &app,
                    "DELETE",
                    &format!("/users/{id}/sso-link/{provider_id}"),
                    Some(("cookie", &cookie)),
                    None,
                )
                .await
            }
        };

        let (status, body) = reset(plain_cookie.clone(), target.id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "a non-admin cannot: {body}");
        assert_problem(&body);

        let (status, body) = reset(admin_cookie.clone(), admin.id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "not on yourself: {body}");
        assert_problem(&body);

        let (status, body) = reset(admin_cookie.clone(), i32::MAX).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_problem(&body);
        assert_eq!(body["title"], "User Not Found", "{body}");
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains(&i32::MAX.to_string()),
            "the detail names the user searched for: {body}"
        );

        assert_eq!(
            fx.identity_subjects(target.id).await,
            vec!["subject-target".to_string()],
            "a refused reset changes nothing"
        );

        let mut deleted: users::ActiveModel = target.clone().into();
        deleted.deleted_at = Set(Some(chrono::Utc::now()));
        deleted.update(fx.db.as_ref()).await.unwrap();
        let (status, body) = reset(admin_cookie.clone(), target.id).await;
        assert_eq!(status, StatusCode::CONFLICT, "deleted user: {body}");
        assert_problem(&body);

        assert!(
            fx.audit.events().is_empty(),
            "no refused reset is audited as done"
        );
    }

    #[tokio::test]
    async fn an_mfa_enrolled_admin_must_step_up_before_resetting_a_link() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", true).await;
        let admin_cookie = session_cookie(&fx.state, admin.id).await;
        let mut enrolled: users::ActiveModel = admin.clone().into();
        enrolled.mfa_enabled = Set(true);
        enrolled.update(fx.db.as_ref()).await.unwrap();
        let target = fx.user("target", false).await;
        fx.link(&target, "subject-target").await;

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/{}/sso-link/{}", target.id, fx.provider.id),
            Some(("cookie", &admin_cookie)),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
        assert_eq!(body["action"], "reset_user_sso_link", "{body}");
        assert_eq!(
            fx.identity_subjects(target.id).await,
            vec!["subject-target".to_string()],
            "nothing changes without step-up"
        );
    }

    #[tokio::test]
    async fn a_signed_in_user_reads_and_allows_their_own_link() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", true).await;
        fx.link(&admin, "subject-admin").await;
        // Linked where it is, the account still needs permission for a
        // provider that confirms admin access and has no identity of its.
        let contractors = fx.confirming_provider("Contractor directory").await;
        let cookie = session_cookie(&fx.state, admin.id).await;
        let neighbour = fx.user("neighbour", true).await;

        let (status, body) = send(
            &fx.app,
            "GET",
            "/users/me/sso-link",
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["withheld"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["withheld"][0]["provider_id"], contractors.id);
        assert!(
            body["withheld"][0]["link_allowed_until"].is_null(),
            "{body}"
        );
        assert_eq!(body["identities"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["identities"][0]["provider_id"], fx.provider.id);
        assert_eq!(body["identities"][0]["provider_name"], "Company directory");
        assert!(
            !body.to_string().contains("subject-admin"),
            "the subject is not returned: {body}"
        );

        let (status, body) = send(
            &fx.app,
            "POST",
            "/users/me/sso-link/allow",
            Some(("cookie", &cookie)),
            Some(serde_json::json!({ "provider_id": contractors.id })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["provider_name"], "Contractor directory", "{body}");
        let allowed_until = body["link_allowed_until"].as_str().expect("a timestamp");
        assert!(
            allowed_until.ends_with('Z'),
            "ISO 8601 with Z: {allowed_until}"
        );

        let permit = fx.permit(admin.id).await.expect("the decision is open");
        assert_eq!(permit.provider_id, contractors.id);
        assert!(
            fx.permit(neighbour.id).await.is_none(),
            "only the caller's own account is opened"
        );
        assert_eq!(
            fx.identity_subjects(admin.id).await,
            vec!["subject-admin".to_string()],
            "allowing a link removes nothing"
        );
        let (status, body) = send(
            &fx.app,
            "GET",
            "/users/me/sso-link",
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the session is kept: {body}");
        assert_eq!(
            body["withheld"][0]["link_allowed_until"], allowed_until,
            "{body}"
        );

        let events = fx.audit.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].operation_type, "SSO_LINK_ALLOWED");
        assert_eq!(events[0].data["provider_id"], contractors.id);
        assert_eq!(events[0].user_id, Some(admin.id));
    }

    #[tokio::test]
    async fn a_user_without_a_privileged_role_needs_no_permission_to_link() {
        let Some(fx) = fixture().await else {
            return;
        };
        let plain = fx.user("plain", false).await;
        let cookie = session_cookie(&fx.state, plain.id).await;

        let (status, body) = send(
            &fx.app,
            "GET",
            "/users/me/sso-link",
            Some(("cookie", &cookie)),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["withheld"].as_array().unwrap().len(), 0, "{body}");
        assert_eq!(body["identities"].as_array().unwrap().len(), 0, "{body}");
    }

    /// An administrator needs no permission while no provider would ask for
    /// it: the fixture's provider does not confirm admin access, and one that
    /// does is already linked or disabled.
    #[tokio::test]
    async fn an_admin_needs_no_permission_where_no_provider_would_ask_for_it() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", true).await;
        let cookie = session_cookie(&fx.state, admin.id).await;
        assert!(
            fx.withheld(&cookie).await.is_empty(),
            "the only provider does not confirm"
        );

        let confirming = fx.confirming_provider("Contractor directory").await;
        assert_eq!(
            fx.withheld(&cookie).await,
            vec!["Contractor directory".to_string()],
            "an unlinked confirming provider asks"
        );

        user_oidc_identities::ActiveModel {
            user_id: Set(admin.id),
            provider_id: Set(confirming.id),
            subject: Set("subject-contractor".to_string()),
            ..Default::default()
        }
        .insert(fx.db.as_ref())
        .await
        .unwrap();
        assert!(
            fx.withheld(&cookie).await.is_empty(),
            "already linked there"
        );

        let disabled = fx.confirming_provider("Retired directory").await;
        let mut active: oidc_providers::ActiveModel = disabled.into();
        active.enabled = Set(false);
        active.update(fx.db.as_ref()).await.unwrap();
        assert!(
            fx.withheld(&cookie).await.is_empty(),
            "a disabled provider signs nobody in"
        );
    }

    /// Opening an account to a new identity is the account holder's own,
    /// interactive decision: an API key cannot take it.
    #[tokio::test]
    async fn an_api_key_cannot_read_or_allow_the_link() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", true).await;
        let key = fx
            .state
            .api_key_service
            .create_api_key(
                admin.id,
                crate::apikey_service::CreateApiKeyRequest {
                    name: "automation".to_string(),
                    role_type: "admin".to_string(),
                    permissions: None,
                    expires_at: None,
                    project_id: None,
                    environment_id: None,
                    allowed_cidrs: None,
                },
            )
            .await
            .unwrap();
        let bearer = format!("Bearer {}", key.api_key);

        for (method, uri) in [
            ("GET", "/users/me/sso-link"),
            ("POST", "/users/me/sso-link/allow"),
        ] {
            let body =
                (method == "POST").then(|| serde_json::json!({ "provider_id": fx.provider.id }));
            let (status, body) =
                send(&fx.app, method, uri, Some(("authorization", &bearer)), body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
            assert_problem(&body);
            assert_eq!(body["title"], "Interactive Session Required", "{body}");
        }
        assert!(fx.permit(admin.id).await.is_none());
        assert!(fx.audit.events().is_empty());
    }
}
