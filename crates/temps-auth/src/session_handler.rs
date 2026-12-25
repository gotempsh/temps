// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Console sessions: a user listing and signing out their own, and an
//! administrator signing out all of another user's.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Serialize;
use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::{AuditContext, AuditOperation, RequestMetadata, UtcDateTime};
use tracing::{error, info};
use utoipa::ToSchema;

use crate::context::{AuthContext, AuthSource};
use crate::handlers::authorize_admin_target;
use crate::state::AuthState;
use crate::user_service::{RevokedAccess, UserSessionView};
use crate::{permission_guard, RequireAuth};

/// One of the caller's sessions. The token is never returned.
#[derive(Debug, Serialize, ToSchema)]
pub struct UserSessionResponse {
    pub id: i32,
    /// When the session was issued; absent for sessions issued before this
    /// was recorded.
    #[schema(value_type = Option<String>, format = DateTime, example = "2026-01-15T10:30:00Z")]
    pub created_at: Option<UtcDateTime>,
    #[schema(value_type = String, format = DateTime, example = "2026-01-22T10:30:00Z")]
    pub expires_at: UtcDateTime,
    /// When somebody last used the session, to the minute. What an open page
    /// loads by itself does not count. For a session issued before this was
    /// recorded and not used since, the time of the update that added it.
    #[schema(value_type = String, format = DateTime, example = "2026-01-15T12:05:00Z")]
    pub last_seen_at: UtcDateTime,
    /// The single sign-on provider the session was opened through, if any.
    pub sso_provider_id: Option<i32>,
    pub sso_provider_name: Option<String>,
    /// True for the session making this request.
    pub current: bool,
}

impl From<UserSessionView> for UserSessionResponse {
    fn from(view: UserSessionView) -> Self {
        Self {
            id: view.id,
            created_at: view.created_at,
            expires_at: view.expires_at,
            last_seen_at: view.last_seen_at,
            sso_provider_id: view.sso_provider_id,
            sso_provider_name: view.sso_provider_name,
            current: view.current,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UserSessionListResponse {
    pub items: Vec<UserSessionResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// What a revocation ended.
#[derive(Debug, Serialize, ToSchema)]
pub struct SessionsRevokedResponse {
    /// Console sessions signed out.
    #[schema(example = 2)]
    pub sessions_revoked: u64,
    /// App sign-ins (Temps-login ingress grants) ended with them.
    #[schema(example = 1)]
    pub ingress_grants_revoked: u64,
}

impl From<RevokedAccess> for SessionsRevokedResponse {
    fn from(revoked: RevokedAccess) -> Self {
        Self {
            sessions_revoked: revoked.sessions,
            ingress_grants_revoked: revoked.ingress_grants,
        }
    }
}

/// A user signed out sessions of their own (`session_id` set for one, unset
/// for "everywhere else").
#[derive(Debug, Clone, Serialize)]
pub struct OwnSessionsRevokedAudit {
    pub context: AuditContext,
    pub session_id: Option<i32>,
    pub sessions_revoked: u64,
}

impl AuditOperation for OwnSessionsRevokedAudit {
    fn operation_type(&self) -> String {
        "OWN_SESSIONS_REVOKED".to_string()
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

/// An administrator signed out every session of another user.
#[derive(Debug, Clone, Serialize)]
pub struct UserSessionsRevokedAudit {
    pub context: AuditContext,
    pub target_user_id: i32,
    pub sessions_revoked: u64,
    pub ingress_grants_revoked: u64,
}

impl AuditOperation for UserSessionsRevokedAudit {
    fn operation_type(&self) -> String {
        "USER_SESSIONS_REVOKED".to_string()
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

/// The user and session behind an interactive session. Sessions are a
/// browser sign-in's own business: an API key, CLI token or deployment token
/// can neither list nor end them.
fn require_session(auth: &AuthContext) -> Result<(i32, Option<i32>), Problem> {
    match (&auth.source, auth.user.as_ref()) {
        (AuthSource::Session { session_id, .. }, Some(user)) => Ok((user.id, *session_id)),
        (AuthSource::Session { .. }, None)
        | (AuthSource::CliToken { .. }, _)
        | (AuthSource::ApiKey { .. }, _)
        | (AuthSource::DeploymentToken { .. }, _) => Err(problem_new(StatusCode::FORBIDDEN)
            .with_title("Interactive Session Required")
            .with_detail(
                "Listing and signing out your sessions requires a signed-in user session. \
                 API keys, CLI tokens and deployment tokens cannot do it.",
            )),
    }
}

fn audit_context(user_id: i32, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id,
        ip_address: Some(metadata.ip_address.to_string()),
        user_agent: metadata.user_agent.as_str().to_string(),
    }
}

/// The caller's live sessions, newest first.
#[utoipa::path(
    tag = "Users",
    get,
    path = "/users/me/sessions",
    operation_id = "list_own_sessions",
    params(crate::types::PageParams),
    responses(
        (status = 200, description = "The caller's sessions", body = UserSessionListResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn list_own_sessions(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Query(pagination): Query<crate::types::PageParams>,
) -> Result<Json<UserSessionListResponse>, Problem> {
    let (user_id, current) = require_session(&auth)?;
    let (page, page_size) = pagination.normalize();
    let (items, total) = state
        .user_service
        .list_user_sessions(user_id, current, page, page_size)
        .await?;
    Ok(Json(UserSessionListResponse {
        items: items.into_iter().map(Into::into).collect(),
        total,
        page,
        page_size,
    }))
}

/// Sign out one of the caller's sessions.
#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/me/sessions/{session_id}",
    operation_id = "revoke_own_session",
    params(("session_id" = i32, Path, description = "Session ID")),
    responses(
        (status = 200, description = "The session was signed out", body = SessionsRevokedResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 404, description = "No such session of the caller's"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn revoke_own_session(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path(session_id): Path<i32>,
) -> Result<Json<SessionsRevokedResponse>, Problem> {
    let (user_id, _) = require_session(&auth)?;
    let context = audit_context(user_id, &metadata);
    let revoked = crate::handler_task::run_to_completion("sign out a session", async move {
        let revoked = state
            .user_service
            .revoke_user_session(user_id, session_id)
            .await?;
        let audit = OwnSessionsRevokedAudit {
            context,
            session_id: Some(session_id),
            sessions_revoked: revoked.sessions,
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!(user_id, "Failed to create audit log: {e}");
        }
        Ok(revoked)
    })
    .await?;
    Ok(Json(revoked.into()))
}

/// Sign out every session of the caller's except the one making this
/// request.
#[utoipa::path(
    tag = "Users",
    post,
    path = "/users/me/sessions/revoke-others",
    operation_id = "revoke_other_own_sessions",
    responses(
        (status = 200, description = "The other sessions were signed out", body = SessionsRevokedResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Caller is not a signed-in user session"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn revoke_other_own_sessions(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<Json<SessionsRevokedResponse>, Problem> {
    let (user_id, current) = require_session(&auth)?;
    let Some(current) = current else {
        // Without its id the caller's own session would be revoked too.
        return Err(problem_new(StatusCode::FORBIDDEN)
            .with_title("Interactive Session Required")
            .with_detail("The current session could not be identified; sign in again."));
    };
    let context = audit_context(user_id, &metadata);
    let revoked =
        crate::handler_task::run_to_completion("sign out the other sessions", async move {
            let revoked = state
                .user_service
                .revoke_user_sessions(user_id, Some(current))
                .await?;
            let audit = OwnSessionsRevokedAudit {
                context,
                session_id: None,
                sessions_revoked: revoked.sessions,
            };
            if let Err(e) = state.audit_service.create_audit_log(&audit).await {
                error!(user_id, "Failed to create audit log: {e}");
            }
            Ok(revoked)
        })
        .await?;
    Ok(Json(revoked.into()))
}

/// Sign out every session of another user (admin only). Their password,
/// second factor, roles and API keys are left alone.
#[utoipa::path(
    tag = "Users",
    delete,
    path = "/users/{user_id}/sessions",
    operation_id = "revoke_user_sessions",
    params(("user_id" = i32, Path, description = "User ID")),
    responses(
        (status = 200, description = "The user's sessions were signed out", body = SessionsRevokedResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "users:manage required, or attempted on yourself"),
        (status = 404, description = "User not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn revoke_user_sessions(
    State(state): State<Arc<AuthState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Path(user_id): Path<i32>,
) -> Result<Json<SessionsRevokedResponse>, Problem> {
    permission_guard!(auth, UsersManage);
    authorize_admin_target(&auth, user_id).map_err(|denied| {
        error!(
            "Denied revoking the sessions of user {user_id} by user {}: {denied:?}",
            auth.user_id()
        );
        temps_core::error_builder::forbidden().build()
    })?;
    let admin_id = auth.user_id();
    let context = audit_context(admin_id, &metadata);
    let revoked =
        crate::handler_task::run_to_completion("sign out another user's sessions", async move {
            let revoked = state
                .user_service
                .revoke_user_sessions(user_id, None)
                .await?;
            info!(
                "Admin {admin_id} revoked {} session(s) of user {user_id}",
                revoked.sessions
            );
            let audit = UserSessionsRevokedAudit {
                context,
                target_user_id: user_id,
                sessions_revoked: revoked.sessions,
                ingress_grants_revoked: revoked.ingress_grants,
            };
            if let Err(e) = state.audit_service.create_audit_log(&audit).await {
                error!(user_id, "Failed to create audit log: {e}");
            }
            Ok(revoked)
        })
        .await?;
    Ok(Json(revoked.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_test_support::{
        insert_user, recording_auth_state, router, send, RecordingAudit,
    };
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
        QueryOrder, QuerySelect, TransactionTrait,
    };
    use temps_entities::types::RoleType;
    use temps_entities::{sessions, users};
    use temps_test_utils::TestDatabase;

    struct Fixture {
        _test_db: TestDatabase,
        db: Arc<sea_orm::DatabaseConnection>,
        state: Arc<AuthState>,
        audit: Arc<RecordingAudit>,
        app: axum::Router,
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
        Some(Fixture {
            _test_db: test_db,
            db,
            state,
            audit,
            app,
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

        /// A fresh signed-in session: its cookie and its row id.
        async fn sign_in(&self, user_id: i32) -> (String, i32) {
            let token = self
                .state
                .auth_service
                .create_session(user_id)
                .await
                .unwrap();
            let id = sessions::Entity::find()
                .filter(sessions::Column::UserId.eq(user_id))
                .order_by_desc(sessions::Column::Id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .id;
            let cookie = format!(
                "session={}",
                self.state.cookie_crypto.encrypt(&token).unwrap()
            );
            (cookie, id)
        }

        async fn session_count(&self, user_id: i32) -> u64 {
            sessions::Entity::find()
                .filter(sessions::Column::UserId.eq(user_id))
                .count(self.db.as_ref())
                .await
                .unwrap()
        }

        async fn signed_in(&self, cookie: &str) -> bool {
            let (status, _) =
                send(&self.app, "GET", "/user/me", Some(("cookie", cookie)), None).await;
            status == StatusCode::OK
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
        let (_, session_id) = fx.sign_in(target.id).await;
        for (method, uri) in [
            ("GET", "/users/me/sessions".to_string()),
            ("DELETE", format!("/users/me/sessions/{session_id}")),
            ("POST", "/users/me/sessions/revoke-others".to_string()),
            ("DELETE", format!("/users/{}/sessions", target.id)),
        ] {
            let (status, body) = send(&fx.app, method, &uri, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {body}");
        }
        assert_eq!(fx.session_count(target.id).await, 1);
    }

    /// Issued sessions take the configured lifetime and record when they
    /// were issued.
    #[tokio::test]
    async fn a_session_lasts_the_configured_lifetime() {
        let Some(fx) = fixture().await else {
            return;
        };
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        temps_entities::settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::json!({ "session_lifetime_hours": 2 })),
            ..Default::default()
        }
        .insert(fx.db.as_ref())
        .await
        .unwrap();
        let user = fx.user("person", RoleType::User).await;
        // Postgres keeps microseconds and rounds, so a stored instant can sit
        // just under a nanosecond-precise `now()`; back off a millisecond.
        let before = chrono::Utc::now() - chrono::Duration::milliseconds(1);
        let (_, id) = fx.sign_in(user.id).await;
        let row = sessions::Entity::find_by_id(id)
            .one(fx.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        let lifetime = row.expires_at - before;
        assert!(
            lifetime >= chrono::Duration::hours(2)
                && lifetime < chrono::Duration::hours(2) + chrono::Duration::minutes(1),
            "{lifetime:?}"
        );
        assert!(row.created_at.is_some_and(|at| at >= before));
    }

    /// Signing a user out everywhere takes the user's lock, as completing a
    /// sign-in challenge does when it writes the session that replaces the
    /// challenge. A session committed while the sign-out waits is therefore
    /// visible to its delete instead of surviving a sign-out that reported
    /// success.
    #[tokio::test]
    async fn signing_out_everywhere_waits_for_a_sign_in_holding_the_user_lock() {
        let Some(fx) = fixture().await else {
            return;
        };
        let user = fx.user("racing", RoleType::User).await;
        let neighbour = fx.user("neighbour", RoleType::User).await;
        fx.sign_in(user.id).await;
        fx.sign_in(neighbour.id).await;

        // The sign-in completing: the user lock, then a new session row.
        let completion = fx.db.begin().await.unwrap();
        users::Entity::find_by_id(user.id)
            .lock_exclusive()
            .one(&completion)
            .await
            .unwrap();
        let now = chrono::Utc::now();
        sessions::ActiveModel {
            user_id: Set(user.id),
            session_token: Set(crate::auth_service::stored_session_token("racing-session")),
            expires_at: Set(now + chrono::Duration::hours(1)),
            mfa_pending: Set(false),
            created_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&completion)
        .await
        .unwrap();
        let completion_pid = crate::test_locks::backend_pid(&completion).await;
        let (revoked, ()) = tokio::join!(
            fx.state.user_service.revoke_user_sessions(user.id, None),
            async {
                crate::test_locks::wait_until_blocked_by(
                    fx.db.as_ref(),
                    completion_pid,
                    crate::test_locks::REACHES_LOCK_WITHIN,
                )
                .await;
                completion.commit().await.unwrap();
            }
        );
        let revoked = revoked.expect("the sign-out succeeds");
        assert_eq!(
            revoked.sessions, 2,
            "both the earlier and the racing session"
        );
        assert_eq!(fx.session_count(user.id).await, 0);
        assert_eq!(fx.session_count(neighbour.id).await, 1);
    }

    /// Issuing a session reads the lifetime through its own transaction, so
    /// a one-connection pool neither waits for a second connection nor falls
    /// back to the lifetime issued when the setting cannot be read.
    #[tokio::test]
    async fn a_one_connection_pool_issues_sessions_with_the_configured_lifetime() {
        let Some(fx) = fixture().await else {
            return;
        };
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, Statement};
        temps_entities::settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::json!({ "session_lifetime_hours": 3 })),
            ..Default::default()
        }
        .insert(fx.db.as_ref())
        .await
        .unwrap();
        let user = fx.user("person", RoleType::User).await;

        // The same database and schema, through a pool of one connection
        // whose acquire timeout is short enough to show up in the elapsed time.
        let schema: String = fx
            .db
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT current_schema() AS schema",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "schema")
            .unwrap();
        let mut options = sea_orm::ConnectOptions::new(fx._test_db.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(3))
            .set_schema_search_path(schema);
        let single = Arc::new(sea_orm::Database::connect(options).await.unwrap());
        let state = recording_auth_state(single, Arc::new(RecordingAudit::default()));

        let started = std::time::Instant::now();
        let before = chrono::Utc::now() - chrono::Duration::milliseconds(1);
        state.auth_service.create_session(user.id).await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "issuing a session waited {:?} for a second connection",
            started.elapsed()
        );
        let row = sessions::Entity::find()
            .filter(sessions::Column::UserId.eq(user.id))
            .one(fx.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        let lifetime = row.expires_at - before;
        assert!(
            lifetime >= chrono::Duration::hours(3)
                && lifetime < chrono::Duration::hours(3) + chrono::Duration::minutes(1),
            "{lifetime:?}"
        );
    }

    #[tokio::test]
    async fn a_user_lists_and_signs_out_their_own_sessions_only() {
        let Some(fx) = fixture().await else {
            return;
        };
        let user = fx.user("person", RoleType::User).await;
        let (current, current_id) = fx.sign_in(user.id).await;
        let (other, other_id) = fx.sign_in(user.id).await;
        let (third, _) = fx.sign_in(user.id).await;
        let neighbour = fx.user("neighbour", RoleType::User).await;
        let (neighbour_cookie, neighbour_session) = fx.sign_in(neighbour.id).await;

        let (status, body) = send(
            &fx.app,
            "GET",
            "/users/me/sessions",
            Some(("cookie", &current)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 3, "only the caller's sessions: {body}");
        let items = body["items"].as_array().unwrap();
        assert!(items.iter().all(|item| item.get("session_token").is_none()));
        let marked: Vec<i64> = items
            .iter()
            .filter(|item| item["current"] == true)
            .map(|item| item["id"].as_i64().unwrap())
            .collect();
        assert_eq!(marked, vec![i64::from(current_id)], "{body}");
        assert!(items[0]["expires_at"].as_str().unwrap().ends_with('Z'));

        // Someone else's session id is not found, and survives.
        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/me/sessions/{neighbour_session}"),
            Some(("cookie", &current)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_problem(&body);
        assert!(fx.signed_in(&neighbour_cookie).await);

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/me/sessions/{other_id}"),
            Some(("cookie", &current)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions_revoked"], 1, "{body}");
        assert!(!fx.signed_in(&other).await);
        assert!(fx.signed_in(&current).await);

        let (status, body) = send(
            &fx.app,
            "POST",
            "/users/me/sessions/revoke-others",
            Some(("cookie", &current)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions_revoked"], 1, "{body}");
        assert!(!fx.signed_in(&third).await);
        assert!(fx.signed_in(&current).await, "the caller stays signed in");
        assert!(
            fx.signed_in(&neighbour_cookie).await,
            "nobody else is signed out"
        );

        let events = fx.audit.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events
            .iter()
            .all(|event| event.operation_type == "OWN_SESSIONS_REVOKED"
                && event.user_id == Some(user.id)));
    }

    #[tokio::test]
    async fn an_admin_signs_out_another_user_and_nobody_else() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", RoleType::Admin).await;
        let (admin_cookie, _) = fx.sign_in(admin.id).await;
        let target = fx.user("target", RoleType::User).await;
        let (target_one, _) = fx.sign_in(target.id).await;
        let (target_two, _) = fx.sign_in(target.id).await;
        let neighbour = fx.user("neighbour", RoleType::User).await;
        let (neighbour_cookie, _) = fx.sign_in(neighbour.id).await;

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/{}/sessions", target.id),
            Some(("cookie", &admin_cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions_revoked"], 2, "{body}");
        assert!(!fx.signed_in(&target_one).await);
        assert!(!fx.signed_in(&target_two).await);
        assert!(fx.signed_in(&neighbour_cookie).await);
        assert!(fx.signed_in(&admin_cookie).await);

        let events = fx.audit.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].operation_type, "USER_SESSIONS_REVOKED");
        assert_eq!(events[0].user_id, Some(admin.id));
        assert_eq!(events[0].data["target_user_id"], target.id);
    }

    #[tokio::test]
    async fn the_admin_action_refuses_the_wrong_caller_or_target() {
        let Some(fx) = fixture().await else {
            return;
        };
        let admin = fx.user("admin", RoleType::Admin).await;
        let (admin_cookie, _) = fx.sign_in(admin.id).await;
        let plain = fx.user("plain", RoleType::User).await;
        let (plain_cookie, _) = fx.sign_in(plain.id).await;
        let target = fx.user("target", RoleType::User).await;
        let (target_cookie, _) = fx.sign_in(target.id).await;

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/{}/sessions", target.id),
            Some(("cookie", &plain_cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_problem(&body);

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/{}/sessions", admin.id),
            Some(("cookie", &admin_cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "not on yourself: {body}");

        let (status, body) = send(
            &fx.app,
            "DELETE",
            &format!("/users/{}/sessions", i32::MAX),
            Some(("cookie", &admin_cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_problem(&body);

        assert!(
            fx.signed_in(&target_cookie).await,
            "a refused call ends nothing"
        );
        assert!(fx.audit.events().is_empty());
    }
}
