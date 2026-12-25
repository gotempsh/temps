// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Privileged roles a single sign-on asked for and did not grant by itself.
//!
//! A provider with `confirm_privileged_roles` withholds a privileged role a
//! sign-in's claims resolve to (see `crate::oidc_service`); the request waits
//! here until an administrator confirms or dismisses it.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Serialize;
use temps_core::problemdetails::Problem;
use temps_core::{ApprovedChange, AuditContext, RequestMetadata, UtcDateTime};
use tracing::{error, info};
use utoipa::ToSchema;

use crate::handlers::{account_approval, authorize_admin_target};
use crate::oidc_service::{ResolvedElevation, RoleElevationView};
use crate::sso_audit::{SsoRoleElevationConfirmedAudit, SsoRoleElevationDismissedAudit};
use crate::state::AuthState;
use crate::{permission_guard, HeldTarget, RequireAuth};

/// One privileged role waiting for an administrator.
#[derive(Debug, Serialize, ToSchema)]
pub struct SsoRoleElevationResponse {
    pub user_id: i32,
    /// Names this request when confirming or dismissing it. A later sign-in
    /// that asks for something else replaces the request under a new id, and
    /// a decision sent with the old one is refused with 409.
    #[schema(value_type = String, format = "uuid", example = "3f0c2f6e-5a0b-4c57-9d53-0d6b1f1d7a11")]
    pub request_id: uuid::Uuid,
    pub user_name: String,
    pub user_email: String,
    /// The provider whose sign-in asked for the role, most recently.
    pub provider_id: i32,
    pub provider_name: String,
    /// The role the sign-in's claims resolved to.
    #[schema(example = "admin")]
    pub requested_role: String,
    /// The role the user holds until the request is confirmed.
    #[schema(example = "user")]
    pub granted_role: String,
    #[schema(value_type = String, format = DateTime, example = "2026-01-15T10:30:00Z")]
    pub requested_at: UtcDateTime,
}

impl From<RoleElevationView> for SsoRoleElevationResponse {
    fn from(view: RoleElevationView) -> Self {
        Self {
            user_id: view.user_id,
            request_id: view.request_id,
            user_name: view.user_name,
            user_email: view.user_email,
            provider_id: view.provider_id,
            provider_name: view.provider_name,
            requested_role: view.requested_role,
            granted_role: view.granted_role,
            requested_at: view.requested_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SsoRoleElevationListResponse {
    pub items: Vec<SsoRoleElevationResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// What confirming or dismissing a request did.
#[derive(Debug, Serialize, ToSchema)]
pub struct SsoRoleElevationResolvedResponse {
    pub user_id: i32,
    #[schema(example = "admin")]
    pub requested_role: String,
    /// True when the role was granted, false when the request was dismissed.
    pub granted: bool,
}

/// Privileged roles single sign-on asked for and is waiting to have
/// confirmed, newest first.
#[utoipa::path(
    tag = "Users",
    get,
    path = "/users/sso-role-elevations",
    operation_id = "list_sso_role_elevations",
    params(crate::types::PageParams),
    responses(
        (status = 200, description = "Open requests", body = SsoRoleElevationListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "users:manage required"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn list_sso_role_elevations(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Query(pagination): Query<crate::types::PageParams>,
) -> Result<Json<SsoRoleElevationListResponse>, Problem> {
    permission_guard!(auth, UsersManage);
    let (page, page_size) = pagination.normalize();
    let (items, total) = app_state
        .oidc_service
        .list_role_elevations(page, page_size)
        .await?;
    Ok(Json(SsoRoleElevationListResponse {
        items: items.into_iter().map(Into::into).collect(),
        total,
        page,
        page_size,
    }))
}

fn admin_gate(
    auth: &crate::context::AuthContext,
    user_id: i32,
    action: &str,
) -> Result<(), Problem> {
    authorize_admin_target(auth, user_id).map_err(|denied| {
        error!(
            "Denied {action} of the SSO role elevation of user {user_id} by user {}: {denied:?}",
            auth.user_id()
        );
        temps_core::error_builder::forbidden().build()
    })
}

fn audit_context(auth: &crate::context::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    }
}

/// Grant the privileged role a user's single sign-on asked for (admin only).
///
/// Gated like `POST /users/{user_id}/roles`: `users:manage`, not on yourself,
/// and a recent step-up for an MFA-enrolled administrator, or while approvals
/// are on a second person's approval. The decision is
/// for the request named by `request_id`; if a later sign-in replaced it,
/// nothing is granted and the call answers 409.
#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/{user_id}/sso-role-elevation/{request_id}/confirm",
    operation_id = "confirm_sso_role_elevation",
    params(
        ("user_id" = i32, Path, description = "User ID"),
        ("request_id" = String, Path, format = "uuid", description = "The `request_id` of the request being decided, from the list")
    ),
    responses(
        (status = 200, description = "The role was granted", body = SsoRoleElevationResolvedResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "users:manage required, attempted on yourself, or a second person must approve it first (`APPROVAL_REQUIRED`)"),
        (status = 404, description = "User not found, or no request is waiting for them"),
        (status = 409, description = "The request was replaced by a later sign-in, its provider is disabled, the user is deleted, the account is no longer the one the approval was for (`error_code` `APPROVED_CHANGE_STALE`), or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`): send it again; nothing was changed"),
        (status = 428, description = "Recent identity verification (step-up) required"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn confirm_sso_role_elevation(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    approved: Option<Extension<ApprovedChange>>,
    Path((user_id, request_id)): Path<(i32, uuid::Uuid)>,
    held: HeldTarget,
) -> Result<Json<SsoRoleElevationResolvedResponse>, Problem> {
    admin_gate(&auth, user_id, "confirmation")?;
    let clearance = account_approval::require_for_role_request(
        account_approval::Call {
            gate: &app_state.approval_gate,
            auth: &auth,
            metadata: &metadata,
            approved: approved.as_deref(),
            held: held.without_body(),
        },
        user_id,
        app_state.oidc_service.role_elevation(user_id, request_id),
    )
    .await?;

    let admin_id = auth.user_id();
    let context = audit_context(&auth, &metadata);
    let requested_role = crate::handler_task::run_to_completion(
        "confirm a single sign-on role request",
        async move {
            let ResolvedElevation {
                user,
                provider_id,
                requested_role,
                sessions_revoked,
            } = app_state
                .oidc_service
                .confirm_role_elevation(user_id, request_id, &clearance)
                .await?;
            info!(
                "Admin {admin_id} confirmed the SSO role elevation of user {user_id} to {requested_role} ({sessions_revoked} session(s) ended)"
            );
            let audit = SsoRoleElevationConfirmedAudit {
                context,
                target_user_id: user_id,
                username: user.name,
                request_id,
                provider_id,
                role: requested_role.clone(),
                sessions_revoked,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!(user_id, "Failed to create audit log: {e}");
            }
            Ok(requested_role)
        },
    )
    .await?;
    Ok(Json(SsoRoleElevationResolvedResponse {
        user_id,
        requested_role,
        granted: true,
    }))
}

/// Dismiss the privileged role a user's single sign-on asked for (admin
/// only). The user keeps their current role; a later sign-in whose claims
/// still ask for the role opens a new request.
#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/{user_id}/sso-role-elevation/{request_id}",
    operation_id = "dismiss_sso_role_elevation",
    params(
        ("user_id" = i32, Path, description = "User ID"),
        ("request_id" = String, Path, format = "uuid", description = "The `request_id` of the request being decided, from the list")
    ),
    responses(
        (status = 200, description = "The request was dismissed", body = SsoRoleElevationResolvedResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "users:manage required, or attempted on yourself"),
        (status = 404, description = "User not found, or no request is waiting for them"),
        (status = 409, description = "The request was replaced by a later sign-in"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn dismiss_sso_role_elevation(
    State(app_state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path((user_id, request_id)): Path<(i32, uuid::Uuid)>,
) -> Result<(StatusCode, Json<SsoRoleElevationResolvedResponse>), Problem> {
    permission_guard!(auth, UsersManage);
    admin_gate(&auth, user_id, "dismissal")?;
    let context = audit_context(&auth, &metadata);
    let requested_role = crate::handler_task::run_to_completion(
        "dismiss a single sign-on role request",
        async move {
            let ResolvedElevation {
                user,
                provider_id,
                requested_role,
                ..
            } = app_state
                .oidc_service
                .dismiss_role_elevation(user_id, request_id)
                .await?;
            let audit = SsoRoleElevationDismissedAudit {
                context,
                target_user_id: user_id,
                username: user.name,
                request_id,
                provider_id,
                role: requested_role.clone(),
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!(user_id, "Failed to create audit log: {e}");
            }
            Ok(requested_role)
        },
    )
    .await?;
    Ok((
        StatusCode::OK,
        Json(SsoRoleElevationResolvedResponse {
            user_id,
            requested_role,
            granted: false,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_test_support::{
        insert_user, recording_auth_state, router, send, session_cookie, RecordingAudit,
    };
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use temps_entities::types::RoleType;
    use temps_entities::{oidc_providers, sso_role_elevations, users};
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
            confirm_privileged_roles: Set(true),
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
        async fn user(&self, label: &str, role: RoleType) -> users::Model {
            let user = insert_user(
                &self.db,
                &format!("{label}-{}@example.test", uuid::Uuid::new_v4()),
            )
            .await;
            self.state
                .user_service
                .assign_role_by_type(user.id, role)
                .await
                .unwrap();
            user
        }

        /// Record a request for `user` and return its id.
        async fn pending(&self, user: &users::Model) -> uuid::Uuid {
            sso_role_elevations::ActiveModel {
                user_id: Set(user.id),
                request_id: Set(uuid::Uuid::new_v4()),
                provider_id: Set(self.provider.id),
                requested_role: Set("admin".to_string()),
                granted_role: Set("user".to_string()),
                requested_at: Set(chrono::Utc::now()),
            }
            .insert(self.db.as_ref())
            .await
            .unwrap()
            .request_id
        }

        async fn is_admin(&self, user_id: i32) -> bool {
            self.state.user_service.is_admin(user_id).await.unwrap()
        }

        async fn open(&self, user_id: i32) -> bool {
            sso_role_elevations::Entity::find_by_id(user_id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .is_some()
        }
    }

    /// The HTTP status is asserted by the caller; Problem bodies here carry no
    /// `status` member, only `type`, `title` and `detail`.
    fn assert_problem(body: &serde_json::Value) {
        assert!(body["title"].is_string(), "{body}");
        assert!(body["detail"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn every_route_answers_401_without_a_session() {
        let Some(fx) = fixture().await else {
            return;
        };
        let target = fx.user("target", RoleType::User).await;
        let request_id = fx.pending(&target).await;
        for (method, uri) in [
            ("GET", "/users/sso-role-elevations".to_string()),
            (
                "POST",
                format!(
                    "/users/{}/sso-role-elevation/{request_id}/confirm",
                    target.id
                ),
            ),
            (
                "DELETE",
                format!("/users/{}/sso-role-elevation/{request_id}", target.id),
            ),
        ] {
            let (status, body) = send(&fx.app, method, &uri, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {body}");
        }
        assert!(fx.open(target.id).await);
        assert!(!fx.is_admin(target.id).await);
    }

    #[tokio::test]
    async fn a_non_admin_cannot_list_confirm_or_dismiss() {
        let Some(fx) = fixture().await else {
            return;
        };
        let plain = fx.user("plain", RoleType::User).await;
        let cookie = session_cookie(&fx.state, plain.id).await;
        let target = fx.user("target", RoleType::User).await;
        let request_id = fx.pending(&target).await;
        for (method, uri) in [
            ("GET", "/users/sso-role-elevations".to_string()),
            (
                "POST",
                format!(
                    "/users/{}/sso-role-elevation/{request_id}/confirm",
                    target.id
                ),
            ),
            (
                "DELETE",
                format!("/users/{}/sso-role-elevation/{request_id}", target.id),
            ),
        ] {
            let (status, body) = send(&fx.app, method, &uri, Some(("cookie", &cookie)), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
            assert_problem(&body);
        }
        assert!(fx.open(target.id).await, "a refused call changes nothing");
        assert!(!fx.is_admin(target.id).await);
        assert!(fx.audit.events().is_empty());
    }

    #[tokio::test]
    async fn an_admin_lists_and_confirms_a_request_and_nobody_else_is_touched() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", RoleType::Admin).await;
        let cookie = session_cookie(&fx.state, admin.id).await;
        let target = fx.user("target", RoleType::User).await;
        let request_id = fx.pending(&target).await;
        let neighbour = fx.user("neighbour", RoleType::User).await;
        fx.pending(&neighbour).await;

        let (status, body) = send(
            &fx.app,
            "GET",
            "/users/sso-role-elevations?page=1&page_size=20",
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 2, "{body}");
        assert!(
            body["items"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["user_id"] == target.id
                    && item["request_id"] == request_id.to_string())),
            "the list names each request: {body}"
        );
        let item = &body["items"][0];
        assert_eq!(item["provider_name"], "Company directory", "{body}");
        assert_eq!(item["requested_role"], "admin", "{body}");
        assert!(
            item["requested_at"]
                .as_str()
                .unwrap_or_default()
                .ends_with('Z'),
            "{body}"
        );

        let (status, body) = send(
            &fx.app,
            "POST",
            &format!(
                "/users/{}/sso-role-elevation/{request_id}/confirm",
                target.id
            ),
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["granted"], true, "{body}");
        assert!(fx.is_admin(target.id).await);
        assert!(!fx.open(target.id).await, "a confirmed request is closed");

        // Selected by the target's primary key: the neighbour's request
        // still waits and they gained nothing.
        assert!(fx.open(neighbour.id).await);
        assert!(!fx.is_admin(neighbour.id).await);

        let events = fx.audit.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].operation_type, "SSO_ROLE_ELEVATION_CONFIRMED");
        assert_eq!(events[0].user_id, Some(admin.id));
        assert_eq!(events[0].data["target_user_id"], target.id);
        assert_eq!(events[0].data["request_id"], request_id.to_string());
        assert_eq!(events[0].data["role"], "admin");
        // Someone became an administrator, so administrators are told.
        let matched = temps_core::security_events::classify_security_event(
            &events[0].operation_type,
            events[0].user_id,
            &events[0].data.to_string(),
        )
        .unwrap()
        .expect("a confirmed administrator role is notified");
        assert_eq!(matched.rule.key, "administrator_granted");

        // Spent: a second confirmation finds nothing.
        let (status, body) = send(
            &fx.app,
            "POST",
            &format!(
                "/users/{}/sso-role-elevation/{request_id}/confirm",
                target.id
            ),
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_problem(&body);
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains(&target.id.to_string()),
            "{body}"
        );
    }

    #[tokio::test]
    async fn an_admin_dismisses_a_request_without_granting_it() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", RoleType::Admin).await;
        let cookie = session_cookie(&fx.state, admin.id).await;
        let target = fx.user("target", RoleType::User).await;
        let request_id = fx.pending(&target).await;

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/{}/sso-role-elevation/{request_id}", target.id),
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["granted"], false, "{body}");
        assert!(!fx.open(target.id).await);
        assert!(!fx.is_admin(target.id).await);
        let events = fx.audit.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].operation_type, "SSO_ROLE_ELEVATION_DISMISSED");
    }

    /// A decision is for the request the administrator saw. One sent for a
    /// request a later sign-in replaced answers 409 and leaves the new one
    /// open, and nothing is audited.
    #[tokio::test]
    async fn a_decision_on_a_replaced_request_is_refused() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", RoleType::Admin).await;
        let cookie = session_cookie(&fx.state, admin.id).await;
        let target = fx.user("target", RoleType::User).await;
        let request_id = fx.pending(&target).await;
        let mut replaced: sso_role_elevations::ActiveModel =
            sso_role_elevations::Entity::find_by_id(target.id)
                .one(fx.db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .into();
        replaced.request_id = Set(uuid::Uuid::new_v4());
        replaced.update(fx.db.as_ref()).await.unwrap();

        for (method, uri) in [
            (
                "POST",
                format!(
                    "/users/{}/sso-role-elevation/{request_id}/confirm",
                    target.id
                ),
            ),
            (
                "DELETE",
                format!("/users/{}/sso-role-elevation/{request_id}", target.id),
            ),
        ] {
            let (status, body) = send(&fx.app, method, &uri, Some(("cookie", &cookie)), None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}: {body}");
            assert_eq!(
                body["type"], "https://temps.sh/probs/role-request-replaced",
                "{body}"
            );
            assert_problem(&body);
        }
        assert!(fx.open(target.id).await, "the new request still waits");
        assert!(!fx.is_admin(target.id).await);
        assert!(fx.audit.events().is_empty());
    }

    #[tokio::test]
    async fn an_admin_cannot_confirm_their_own_request() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", RoleType::Admin).await;
        let cookie = session_cookie(&fx.state, admin.id).await;
        let request_id = fx.pending(&admin).await;
        let (status, body) = send(
            &fx.app,
            "POST",
            &format!(
                "/users/{}/sso-role-elevation/{request_id}/confirm",
                admin.id
            ),
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_problem(&body);
        assert!(fx.open(admin.id).await);
    }

    #[tokio::test]
    async fn an_mfa_enrolled_admin_must_step_up_before_confirming() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", RoleType::Admin).await;
        let cookie = session_cookie(&fx.state, admin.id).await;
        let mut enrolled: users::ActiveModel = admin.clone().into();
        enrolled.mfa_enabled = Set(true);
        enrolled.update(fx.db.as_ref()).await.unwrap();
        let target = fx.user("target", RoleType::User).await;
        let request_id = fx.pending(&target).await;

        let (status, body) = send(
            &fx.app,
            "POST",
            &format!(
                "/users/{}/sso-role-elevation/{request_id}/confirm",
                target.id
            ),
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
        assert!(fx.open(target.id).await);
        assert!(!fx.is_admin(target.id).await);
    }
}
