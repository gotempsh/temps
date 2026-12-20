// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The second factor an administrator enrols while signing in through single
//! sign-on.
//!
//! With `AppSettings::require_mfa_for_admins` on, an administrator who signs
//! in through a provider without a Temps second factor does not get a
//! session: the callback opens the same pending challenge an MFA-enrolled
//! user gets (`mfa_pending`, `oidc:<provider>` origin), which authenticates
//! nothing. From that challenge the user starts an enrolment here, then
//! confirms it with a code through `POST /auth/verify-mfa`, which turns the
//! factor on (first-time enrolment) and only then issues the session.
//!
//! The provider's sign-in stands in for the password re-check self-service
//! enrolment asks for: the challenge exists only because it succeeded, minutes
//! ago, and it is bound to that provider.

use std::sync::Arc;

use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::{AuditContext, RequestMetadata};
use tracing::{error, info, warn};

use crate::audit::MfaSetupStartedAudit;
use crate::state::AuthState;
use crate::types::MfaSetupResponse;
use crate::user_service::{MfaSetupData, UserServiceError};

/// What a pending challenge allows towards an enrolment.
pub(crate) enum EnrolmentChallenge {
    /// No live pending challenge for that token, or its user is gone.
    Missing,
    /// The challenge was opened by a password sign-in.
    NotSso { user_id: i32 },
    /// The user already has a second factor: they verify it instead.
    AlreadyEnrolled { user_id: i32 },
    /// An SSO challenge for a user without a second factor.
    Ready(Box<temps_entities::users::Model>),
}

#[derive(Debug, thiserror::Error)]
pub enum SsoMfaEnrollmentError {
    #[error("No pending single sign-on challenge was presented; sign in again")]
    ChallengeMissing,
    #[error(
        "Refused to start an MFA enrolment from a request that did not come from the console's own origin"
    )]
    CrossOrigin,
    #[error(
        "The pending challenge of user {user_id} was not opened by single sign-on, so it cannot start an enrolment"
    )]
    NotSsoChallenge { user_id: i32 },
    #[error("User {user_id} already has a second factor; enter a code from it instead")]
    AlreadyEnrolled { user_id: i32 },
    #[error(
        "Signing in does not require user {user_id} to enrol a second factor on this instance"
    )]
    NotRequired { user_id: i32 },
    #[error("Could not decide whether user {user_id} must enrol a second factor: {reason}")]
    PolicyLookup { user_id: i32, reason: String },
    #[error("Could not prepare a second factor for user {user_id}: {source}")]
    Setup {
        user_id: i32,
        #[source]
        source: UserServiceError,
    },
    #[error("Database error while reading the pending single sign-on challenge: {0}")]
    Database(#[from] sea_orm::DbErr),
}

impl From<SsoMfaEnrollmentError> for Problem {
    fn from(error: SsoMfaEnrollmentError) -> Self {
        match &error {
            // The same terminal shape `POST /auth/verify-mfa` uses, so the
            // console sends the person back to sign in instead of offering a
            // setup that can no longer work.
            SsoMfaEnrollmentError::ChallengeMissing => {
                crate::handlers::mfa_challenge_ended_problem(
                    "Sign-in Challenge Required",
                    &error.to_string(),
                )
            }
            SsoMfaEnrollmentError::CrossOrigin => problem_new(StatusCode::FORBIDDEN)
                .with_title("Cross-Origin Request Refused")
                .with_detail(error.to_string()),
            SsoMfaEnrollmentError::NotSsoChallenge { .. } => problem_new(StatusCode::FORBIDDEN)
                .with_title("Enrolment Not Available")
                .with_detail(error.to_string()),
            SsoMfaEnrollmentError::AlreadyEnrolled { .. }
            | SsoMfaEnrollmentError::NotRequired { .. } => problem_new(StatusCode::CONFLICT)
                .with_title("Enrolment Not Needed")
                .with_detail(error.to_string()),
            SsoMfaEnrollmentError::PolicyLookup { .. }
            | SsoMfaEnrollmentError::Setup { .. }
            | SsoMfaEnrollmentError::Database(_) => {
                error!(%error, "SSO MFA enrolment failed");
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Enrolment Failed")
                    .with_detail("Could not prepare a second factor. Sign in again to retry.")
            }
        }
    }
}

/// Start (or restart) the enrolment the pending SSO challenge `token` is
/// waiting for. Each call replaces the previous unconfirmed secret and
/// recovery codes, as self-service enrolment does.
pub(crate) async fn start_enrolment(
    state: &AuthState,
    token: &str,
) -> Result<(temps_entities::users::Model, MfaSetupData), SsoMfaEnrollmentError> {
    let user = match state
        .auth_service
        .sso_enrolment_challenge_user(token)
        .await?
    {
        EnrolmentChallenge::Missing => return Err(SsoMfaEnrollmentError::ChallengeMissing),
        EnrolmentChallenge::NotSso { user_id } => {
            warn!(
                user_id,
                "Refused to start an MFA enrolment from a password challenge"
            );
            return Err(SsoMfaEnrollmentError::NotSsoChallenge { user_id });
        }
        EnrolmentChallenge::AlreadyEnrolled { user_id } => {
            return Err(SsoMfaEnrollmentError::AlreadyEnrolled { user_id })
        }
        EnrolmentChallenge::Ready(user) => *user,
    };
    let required = state
        .auth_service
        .requires_mfa_enrollment(user.id)
        .await
        .map_err(|e| SsoMfaEnrollmentError::PolicyLookup {
            user_id: user.id,
            reason: e.to_string(),
        })?;
    if !required {
        return Err(SsoMfaEnrollmentError::NotRequired { user_id: user.id });
    }
    let setup = state
        .user_service
        .setup_mfa_at_sso_sign_in(user.id, token)
        .await
        .map_err(|source| match source {
            // Revoked or expired while the second factor was prepared.
            UserServiceError::SsoChallengeEnded { .. } => SsoMfaEnrollmentError::ChallengeMissing,
            source => SsoMfaEnrollmentError::Setup {
                user_id: user.id,
                source,
            },
        })?;
    info!(
        user_id = user.id,
        "MFA enrolment started from a single sign-on challenge"
    );
    Ok((user, setup))
}

/// Start the second-factor enrolment a single sign-on is waiting for.
///
/// Authenticated by the pending challenge cookie the SSO callback set, not by
/// a session: an administrator who must enrol has none yet. Returns the new
/// secret and recovery codes once; confirm with `POST /auth/verify-mfa`.
#[utoipa::path(
    post,
    path = "/auth/mfa-enrollment",
    operation_id = "start_sso_mfa_enrollment",
    responses(
        (status = 200, description = "Enrolment material, shown once", body = MfaSetupResponse),
        (status = 401, description = "No live pending single sign-on challenge"),
        (status = 403, description = "The challenge was not opened by single sign-on, or the request came from another origin"),
        (status = 409, description = "The user already has a second factor, or does not need one"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Authentication"
)]
pub(crate) async fn start_sso_mfa_enrollment(
    State(state): State<Arc<AuthState>>,
    Extension(metadata): Extension<RequestMetadata>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Problem> {
    // The pending challenge cookie authenticates this route, not a session,
    // so the console's session-only origin check does not cover it. A page on
    // a sibling subdomain could otherwise make the browser send the cookie and
    // replace the secret the person is scanning.
    if !temps_core::same_origin::request_is_same_origin(&headers) {
        warn!("Refused a cross-origin MFA enrolment request");
        return Err(SsoMfaEnrollmentError::CrossOrigin.into());
    }
    let token = crate::auth_cookies::read(
        &headers,
        crate::auth_cookies::MFA_SESSION,
        metadata.is_secure,
    )
    .and_then(|sealed| state.cookie_crypto.decrypt(&sealed).ok())
    .ok_or(SsoMfaEnrollmentError::ChallengeMissing)?;

    let ip_address = Some(metadata.ip_address.to_string());
    let user_agent = metadata.user_agent.as_str().to_string();
    // The write and its audit entry run to the end even if the client leaves.
    let setup = crate::handler_task::run_to_completion("start an MFA enrolment", async move {
        let (user, setup) = start_enrolment(&state, &token).await?;
        let audit = MfaSetupStartedAudit {
            context: AuditContext {
                user_id: user.id,
                ip_address,
                user_agent,
            },
            username: user.name.clone(),
        };
        if let Err(e) = state.audit_service.create_audit_log(&audit).await {
            error!(user_id = user.id, "Failed to create audit log: {e}");
        }
        Ok(setup)
    })
    .await?;

    // Minted by this request and never retrievable again.
    let mut response_headers = HeaderMap::new();
    response_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok((
        response_headers,
        Json(MfaSetupResponse {
            secret_key: setup.secret_key,
            qr_code: setup.qr_code,
            recovery_codes: setup.recovery_codes,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_test_support::{
        insert_user, recording_auth_state, router, send, send_with_headers, RecordingAudit,
    };
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter,
        QuerySelect, TransactionTrait,
    };
    use temps_entities::types::RoleType;
    use temps_entities::users;
    use temps_test_utils::TestDatabase;

    struct Fixture {
        _test_db: TestDatabase,
        db: Arc<sea_orm::DatabaseConnection>,
        state: Arc<AuthState>,
        audit: Arc<RecordingAudit>,
        app: axum::Router,
        /// `oidc:<id>` of an enabled provider, the origin an SSO challenge
        /// carries; the session issued after it checks the provider is live.
        sso_origin: String,
    }

    async fn fixture(require_mfa_for_admins: bool) -> Option<Fixture> {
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
        temps_entities::settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::json!({ "require_mfa_for_admins": require_mfa_for_admins })),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let audit = Arc::new(RecordingAudit::default());
        let state = recording_auth_state(db.clone(), audit.clone());
        state.user_service.initialize_roles().await.unwrap();
        let app = router(state.clone(), db.clone());
        let provider = temps_entities::oidc_providers::ActiveModel {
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
            sso_origin: format!("oidc:{}", provider.id),
        })
    }

    impl Fixture {
        async fn admin(&self) -> users::Model {
            let user = insert_user(
                &self.db,
                &format!("admin-{}@example.test", uuid::Uuid::new_v4()),
            )
            .await;
            self.state
                .user_service
                .assign_role_by_type(user.id, RoleType::Admin)
                .await
                .unwrap();
            user
        }

        async fn challenge(&self, user_id: i32, origin: &str) -> String {
            let token = self
                .state
                .auth_service
                .create_mfa_session(user_id, origin)
                .await
                .unwrap();
            format!(
                "mfa_session={}",
                self.state.cookie_crypto.encrypt(&token).unwrap()
            )
        }

        async fn reload(&self, user_id: i32) -> users::Model {
            users::Entity::find_by_id(user_id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .unwrap()
        }
    }

    fn totp_now(secret_base32: &str) -> String {
        crate::mfa_guard::test_support::code_at(secret_base32, chrono::Utc::now())
    }

    #[tokio::test]
    async fn without_a_challenge_cookie_the_answer_is_401() {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let (status, body) = send(&fx.app, "POST", "/auth/mfa-enrollment", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(
            body["title"].is_string() && body["detail"].is_string(),
            "{body}"
        );
        // The terminal code the console recognizes, as `/auth/verify-mfa`
        // sends for an ended challenge.
        assert_eq!(body["error_code"], "MFA_CHALLENGE_ENDED", "{body}");
        assert!(fx.audit.events().is_empty());
    }

    /// The pending challenge cookie authenticates this route, so a request
    /// from another origin (a sibling subdomain) is refused before anything
    /// is written.
    #[tokio::test]
    async fn a_cross_origin_request_cannot_replace_the_pending_secret() {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let admin = fx.admin().await;
        let cookie = fx.challenge(admin.id, &fx.sso_origin).await;
        let (status, body) = send_with_headers(
            &fx.app,
            "POST",
            "/auth/mfa-enrollment",
            &[("cookie", &cookie), ("sec-fetch-site", "same-site")],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            fx.reload(admin.id).await.mfa_secret.is_none(),
            "nothing written"
        );
        assert!(fx.audit.events().is_empty());

        // The console's own origin is accepted.
        let (status, body) = send_with_headers(
            &fx.app,
            "POST",
            "/auth/mfa-enrollment",
            &[("cookie", &cookie), ("sec-fetch-site", "same-origin")],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Setup re-checks the challenge under the lock it writes under: one that
    /// ended (revoked or expired) while the second factor was prepared writes
    /// nothing, and another user's live challenge does not stand in for it.
    #[tokio::test]
    async fn setup_writes_only_while_its_challenge_is_live() {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let admin = fx.admin().await;
        let neighbour = fx.admin().await;
        let neighbours_token = fx
            .state
            .auth_service
            .create_mfa_session(neighbour.id, &fx.sso_origin)
            .await
            .unwrap();

        for token in ["revoked-challenge", neighbours_token.as_str()] {
            let err = fx
                .state
                .user_service
                .setup_mfa_at_sso_sign_in(admin.id, token)
                .await
                .expect_err("an ended challenge authorizes no setup");
            assert!(
                matches!(err, UserServiceError::SsoChallengeEnded { user_id } if user_id == admin.id),
                "{err:?}"
            );
        }
        let untouched = fx.reload(admin.id).await;
        assert!(untouched.mfa_secret.is_none());
        assert!(untouched.mfa_recovery_codes.is_none());

        // Its own live challenge does.
        let token = fx
            .state
            .auth_service
            .create_mfa_session(admin.id, &fx.sso_origin)
            .await
            .unwrap();
        fx.state
            .user_service
            .setup_mfa_at_sso_sign_in(admin.id, &token)
            .await
            .expect("a live challenge authorizes setup");
        assert!(fx.reload(admin.id).await.mfa_secret.is_some());
    }

    /// The server process behind `conn`, a transaction holding a lock.
    async fn backend_pid<C: ConnectionTrait>(conn: &C) -> i32 {
        conn.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .unwrap()
        .and_then(|row| row.try_get::<i32>("", "pid").ok())
        .expect("the holder's backend pid")
    }

    /// Wait until a `FOR SHARE` read (setup's challenge read) is blocked by
    /// the transaction on server process `holder`, or until `deadline`.
    /// Returns whether one was seen. Only a query `holder` blocks counts, so
    /// another test's wait on the same server cannot satisfy it.
    async fn setup_waits_on_a_row_lock(
        db: &sea_orm::DatabaseConnection,
        holder: i32,
        deadline: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        while chrono::Utc::now() < deadline {
            let waiting = db
                .query_one(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "SELECT count(*) AS waiting FROM pg_stat_activity \
                     WHERE $1 = ANY(pg_blocking_pids(pid)) AND query ILIKE '%FOR SHARE%'",
                    [holder.into()],
                ))
                .await
                .unwrap()
                .and_then(|row| row.try_get::<i64>("", "waiting").ok())
                .unwrap_or(0);
            if waiting > 0 {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    }

    /// A revocation that deletes the challenge while setup is preparing the
    /// second factor, without the user lock (provider teardown deletes
    /// challenges by origin), is waited for: setup reads the challenge
    /// `FOR SHARE`, finds it gone once the revocation commits, and writes
    /// nothing.
    #[tokio::test]
    async fn setup_waits_for_a_revocation_deleting_its_challenge() {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let admin = fx.admin().await;
        let token = fx
            .state
            .auth_service
            .create_mfa_session(admin.id, &fx.sso_origin)
            .await
            .unwrap();
        let revocation = fx.db.begin().await.unwrap();
        let revocation_pid = backend_pid(&revocation).await;
        let deleted = temps_entities::sessions::Entity::delete_many()
            .filter(temps_entities::sessions::Column::MfaPendingOrigin.eq(fx.sso_origin.clone()))
            .exec(&revocation)
            .await
            .unwrap()
            .rows_affected;
        assert_eq!(deleted, 1);
        let (setup, ()) = tokio::join!(
            fx.state
                .user_service
                .setup_mfa_at_sso_sign_in(admin.id, &token),
            async {
                // Commit once setup waits on the challenge row (or after a
                // deadline, when nothing waits: without the row lock setup
                // has already read the uncommitted row and written).
                setup_waits_on_a_row_lock(
                    &fx.db,
                    revocation_pid,
                    chrono::Utc::now() + chrono::Duration::seconds(30),
                )
                .await;
                revocation.commit().await.unwrap();
            }
        );
        assert!(
            matches!(setup, Err(UserServiceError::SsoChallengeEnded { user_id }) if user_id == admin.id),
            "{setup:?}"
        );
        let untouched = fx.reload(admin.id).await;
        assert!(untouched.mfa_secret.is_none());
        assert!(untouched.mfa_recovery_codes.is_none());
    }

    /// A challenge that expires while setup waits for its row lock (held by
    /// a revocation that then rolls back) authorizes nothing: expiry is
    /// judged after the lock is acquired, not before the wait.
    #[tokio::test]
    async fn a_challenge_that_expires_while_setup_waits_authorizes_nothing() {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let admin = fx.admin().await;
        let token = fx
            .state
            .auth_service
            .create_mfa_session(admin.id, &fx.sso_origin)
            .await
            .unwrap();
        // Room for setup to prepare its candidate (about a second) and reach
        // the row lock well before the challenge expires.
        let expires_at = chrono::Utc::now() + chrono::Duration::seconds(10);
        temps_entities::sessions::Entity::update_many()
            .col_expr(
                temps_entities::sessions::Column::ExpiresAt,
                sea_orm::sea_query::Expr::value(expires_at),
            )
            .filter(temps_entities::sessions::Column::MfaPendingOrigin.eq(fx.sso_origin.clone()))
            .exec(fx.db.as_ref())
            .await
            .unwrap();
        let holder = fx.db.begin().await.unwrap();
        temps_entities::sessions::Entity::find()
            .filter(temps_entities::sessions::Column::MfaPendingOrigin.eq(fx.sso_origin.clone()))
            .lock_exclusive()
            .one(&holder)
            .await
            .unwrap()
            .expect("the challenge exists");
        let holder_pid = backend_pid(&holder).await;
        let (setup, ()) = tokio::join!(
            fx.state
                .user_service
                .setup_mfa_at_sso_sign_in(admin.id, &token),
            async {
                // Setup must be waiting on the row before the challenge
                // expires, or this would not exercise the wait.
                assert!(
                    setup_waits_on_a_row_lock(&fx.db, holder_pid, expires_at).await,
                    "setup reached the challenge row lock before it expired"
                );
                // Hold the row past the challenge's expiry, then let go
                // without changing it.
                let until = expires_at + chrono::Duration::milliseconds(500);
                let wait = (until - chrono::Utc::now()).to_std().unwrap_or_default();
                tokio::time::sleep(wait).await;
                holder.rollback().await.unwrap();
            }
        );
        assert!(
            matches!(setup, Err(UserServiceError::SsoChallengeEnded { user_id }) if user_id == admin.id),
            "{setup:?}"
        );
        assert!(fx.reload(admin.id).await.mfa_secret.is_none());
    }

    /// A password sign-in never opens an enrolment: its challenge only
    /// exists for an account that already has a second factor, and a stolen
    /// password must not be able to claim one.
    #[tokio::test]
    async fn a_password_challenge_cannot_start_an_enrolment() {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let admin = fx.admin().await;
        let cookie = fx.challenge(admin.id, "password").await;
        let (status, body) = send(
            &fx.app,
            "POST",
            "/auth/mfa-enrollment",
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            fx.reload(admin.id).await.mfa_secret.is_none(),
            "nothing written"
        );
    }

    #[tokio::test]
    async fn an_admin_not_required_to_enrol_is_told_so() {
        let Some(fx) = fixture(false).await else {
            return;
        };
        let admin = fx.admin().await;
        let cookie = fx.challenge(admin.id, &fx.sso_origin).await;
        let (status, body) = send(
            &fx.app,
            "POST",
            "/auth/mfa-enrollment",
            Some(("cookie", &cookie)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(fx.reload(admin.id).await.mfa_secret.is_none());
    }

    /// The whole flow: the SSO challenge starts an enrolment, the code from
    /// it confirms the factor, and only then is a session issued.
    #[tokio::test]
    async fn an_sso_challenge_enrols_and_the_code_completes_the_sign_in() {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let admin = fx.admin().await;
        let neighbour = fx.admin().await;
        let cookie = fx.challenge(admin.id, &fx.sso_origin).await;

        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/auth/mfa-enrollment")
            .header("cookie", &cookie)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = tower::ServiceExt::oneshot(fx.app.clone(), request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CACHE_CONTROL).map(|v| v.as_bytes()),
            Some(b"no-store".as_slice())
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let secret = body["secret_key"].as_str().expect("a secret").to_string();
        assert!(body["qr_code"].is_string(), "{body}");
        assert!(!body["recovery_codes"].as_array().unwrap().is_empty());

        let pending = fx.reload(admin.id).await;
        assert!(!pending.mfa_enabled, "not on until confirmed");
        assert!(pending.mfa_secret.is_some());
        assert!(fx.reload(neighbour.id).await.mfa_secret.is_none());
        let events = fx.audit.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].user_id, Some(admin.id));

        let (status, body) = send_with_headers(
            &fx.app,
            "POST",
            "/auth/verify-mfa",
            &[("cookie", &cookie)],
            Some(serde_json::json!({ "code": totp_now(&secret) })),
        )
        .await;
        assert!(status.is_success(), "{status}: {body}");
        assert!(fx.reload(admin.id).await.mfa_enabled);
    }

    /// The callback's decision: with the requirement on, an administrator
    /// without a second factor must enrol before the sign-in can be used.
    /// Nobody else's sign-in changes.
    #[tokio::test]
    async fn the_requirement_sends_an_unenrolled_admin_to_enrolment() {
        use crate::auth_service::SsoSecondFactor;
        let Some(fx) = fixture(true).await else {
            return;
        };
        let admin = fx.admin().await;
        assert_eq!(
            fx.state
                .auth_service
                .sso_second_factor_step(&admin)
                .await
                .unwrap(),
            SsoSecondFactor::Enrol
        );

        let mut enrolled: users::ActiveModel = fx.admin().await.into();
        enrolled.mfa_enabled = Set(true);
        let enrolled = enrolled.update(fx.db.as_ref()).await.unwrap();
        assert_eq!(
            fx.state
                .auth_service
                .sso_second_factor_step(&enrolled)
                .await
                .unwrap(),
            SsoSecondFactor::Verify
        );

        let member = insert_user(&fx.db, "member@example.test").await;
        fx.state
            .user_service
            .assign_role_by_type(member.id, RoleType::User)
            .await
            .unwrap();
        assert_eq!(
            fx.state
                .auth_service
                .sso_second_factor_step(&member)
                .await
                .unwrap(),
            SsoSecondFactor::NotRequired
        );
    }

    /// The setting's default (off) leaves an administrator's SSO sign-in as
    /// it was: no second factor unless one is enrolled.
    #[tokio::test]
    async fn with_the_requirement_off_an_unenrolled_admin_signs_in_as_before() {
        use crate::auth_service::SsoSecondFactor;
        let Some(fx) = fixture(false).await else {
            return;
        };
        let admin = fx.admin().await;
        assert_eq!(
            fx.state
                .auth_service
                .sso_second_factor_step(&admin)
                .await
                .unwrap(),
            SsoSecondFactor::NotRequired
        );
    }
}
