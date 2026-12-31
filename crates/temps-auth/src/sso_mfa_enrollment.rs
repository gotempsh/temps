// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The second factor a person enrols while signing in.
//!
//! When the instance requires a second factor of someone who has none
//! (`AppSettings::requires_mfa`), their sign-in does not get a session: it
//! opens the same pending challenge an MFA-enrolled user gets
//! (`mfa_pending`), which authenticates nothing. From that challenge the user starts an enrolment here, then
//! confirms it with a code through `POST /auth/verify-mfa`, which turns the
//! factor on (first-time enrolment) and only then issues the session.
//!
//! The provider's sign-in stands in for the password re-check self-service
//! enrolment asks for: the challenge exists only because it succeeded, minutes
//! ago, and it is bound to that provider. A password sign-in's challenge
//! stands on the password just checked, and starts an enrolment only where
//! `AppSettings::enrols_mfa_with_password` says a password is enough: not for
//! an administrator covered by `require_mfa_for_admins`.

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
    /// The challenge was opened by a password sign-in, which may not enrol
    /// this user.
    PasswordNotEnough { user_id: i32 },
    /// The user already has a second factor: they verify it instead.
    AlreadyEnrolled { user_id: i32 },
    /// A challenge that may enrol its user, who has no second factor.
    Ready(Box<temps_entities::users::Model>),
}

#[derive(Debug, thiserror::Error)]
pub enum SsoMfaEnrollmentError {
    #[error("No pending sign-in challenge was presented; sign in again")]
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
    #[error("Database error while reading the pending sign-in challenge: {0}")]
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
                error!(%error, "MFA enrolment at sign-in failed");
                problem_new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Enrolment Failed")
                    .with_detail("Could not prepare a second factor. Sign in again to retry.")
            }
        }
    }
}

/// Start (or restart) the enrolment the pending challenge `token` is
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
        EnrolmentChallenge::PasswordNotEnough { user_id } => {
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
            UserServiceError::PasswordMfaSetupForbidden { user_id } => {
                SsoMfaEnrollmentError::NotSsoChallenge { user_id }
            }
            source => SsoMfaEnrollmentError::Setup {
                user_id: user.id,
                source,
            },
        })?;
    info!(
        user_id = user.id,
        "MFA enrolment started from a sign-in challenge"
    );
    Ok((user, setup))
}

/// Start the second-factor enrolment a sign-in is waiting for.
///
/// Authenticated by the pending challenge cookie the sign-in set, not by a
/// session: whoever must enrol has none yet. Returns the new
/// secret and recovery codes once; confirm with `POST /auth/verify-mfa`.
#[utoipa::path(
    post,
    path = "/auth/mfa-enrollment",
    operation_id = "start_sso_mfa_enrollment",
    responses(
        (status = 200, description = "Enrolment material, shown once", body = MfaSetupResponse),
        (status = 401, description = "No live pending sign-in challenge"),
        (status = 403, description = "A password may not enrol this user, or the request came from another origin"),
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
        ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, QuerySelect,
        TransactionTrait,
    };
    use temps_entities::types::RoleType;
    use temps_entities::users;
    use temps_test_utils::TestDatabase;

    const PASSWORD: &str = "a-long-enough-password-1A!";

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
        fixture_with(serde_json::json!({ "require_mfa_for_admins": require_mfa_for_admins })).await
    }

    async fn fixture_with(settings: serde_json::Value) -> Option<Fixture> {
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
            data: Set(settings),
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

        /// Somebody without a second factor who signs in with [`PASSWORD`].
        async fn person(&self, role: RoleType) -> users::Model {
            let mut user: users::ActiveModel = insert_user(
                &self.db,
                &format!("person-{}@example.test", uuid::Uuid::new_v4()),
            )
            .await
            .into();
            user.password_hash = Set(Some(
                argon2::PasswordHasher::hash_password(
                    &argon2::Argon2::default(),
                    PASSWORD.as_bytes(),
                )
                .unwrap()
                .to_string(),
            ));
            let user = user.update(self.db.as_ref()).await.unwrap();
            self.state
                .user_service
                .assign_role_by_type(user.id, role)
                .await
                .unwrap();
            user
        }

        async fn set_settings(&self, settings: serde_json::Value) {
            temps_entities::settings::ActiveModel {
                id: Set(1),
                data: Set(settings),
                ..Default::default()
            }
            .update(self.db.as_ref())
            .await
            .unwrap();
        }

        /// `POST /auth/login` with the right password: the status, the body
        /// and the `name=value` cookies it set.
        async fn sign_in(&self, email: &str) -> (StatusCode, serde_json::Value, Vec<String>) {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/auth/login")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({ "email": email, "password": PASSWORD }).to_string(),
                ))
                .unwrap();
            let response = tower::ServiceExt::oneshot(self.app.clone(), request)
                .await
                .unwrap();
            let status = response.status();
            let cookies = response
                .headers()
                .get_all(axum::http::header::SET_COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok()?.split(';').next())
                .filter(|cookie| !cookie.ends_with('='))
                .map(str::to_string)
                .collect();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, body, cookies)
        }

        async fn reaches_the_console(&self, cookie: &str) -> bool {
            let (status, _) =
                send(&self.app, "GET", "/user/me", Some(("cookie", cookie)), None).await;
            status == StatusCode::OK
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
        let revocation_pid = crate::test_locks::backend_pid(&revocation).await;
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
                // Without the row lock setup would read the uncommitted row
                // and write; nothing would wait here.
                crate::test_locks::wait_until_blocked_by(
                    &fx.db,
                    revocation_pid,
                    crate::test_locks::REACHES_LOCK_WITHIN,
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
        let holder_pid = crate::test_locks::backend_pid(&holder).await;
        let (setup, ()) = tokio::join!(
            fx.state
                .user_service
                .setup_mfa_at_sso_sign_in(admin.id, &token),
            async {
                // Setup must be waiting on the row before the challenge
                // expires, or this would not exercise the wait.
                let before_expiry = (expires_at - chrono::Utc::now())
                    .to_std()
                    .expect("the challenge is still live");
                crate::test_locks::wait_until_blocked_by(&fx.db, holder_pid, before_expiry).await;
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

    #[tokio::test]
    async fn an_sso_challenge_enrols_and_the_code_completes_the_sign_in() {
        enrols_from_a_challenge_opened_by(None).await;
    }

    /// A plugin that signs people in with SAML opens its challenge as `saml`.
    #[tokio::test]
    async fn a_saml_challenge_enrols_and_the_code_completes_the_sign_in() {
        enrols_from_a_challenge_opened_by(Some("saml")).await;
    }

    /// The whole flow: the challenge starts an enrolment, the code from it
    /// confirms the factor, and only then is a session issued. `None` is the
    /// fixture's own provider.
    async fn enrols_from_a_challenge_opened_by(origin: Option<&str>) {
        let Some(fx) = fixture(true).await else {
            return;
        };
        let origin = origin.unwrap_or(&fx.sso_origin);
        let admin = fx.admin().await;
        let neighbour = fx.admin().await;
        let cookie = fx.challenge(admin.id, origin).await;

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

    /// Required from everybody: a password alone opens the enrolment step,
    /// and the session comes only after the code confirms the new factor.
    #[tokio::test]
    async fn everybody_sets_up_a_second_factor_at_the_password_sign_in() {
        let Some(fx) = fixture_with(serde_json::json!({ "require_mfa_for_all_users": true })).await
        else {
            return;
        };
        for role in [RoleType::User, RoleType::Admin] {
            let person = fx.person(role).await;
            let (status, body, cookies) = fx.sign_in(&person.email).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["success"], false, "{body}");
            assert_eq!(body["mfa_required"], true, "{body}");
            assert_eq!(body["mfa_enrollment_required"], true, "{body}");
            assert!(
                body["mfa_setup"].is_null(),
                "no secret before the enrolment step: {body}"
            );
            assert!(
                !cookies.iter().any(|cookie| cookie.starts_with("session=")),
                "no session yet: {cookies:?}"
            );
            let challenge = cookies
                .iter()
                .find(|cookie| cookie.starts_with("mfa_session="))
                .expect("a pending challenge")
                .clone();
            assert!(!fx.reaches_the_console(&challenge).await);

            let (status, setup) = send(
                &fx.app,
                "POST",
                "/auth/mfa-enrollment",
                Some(("cookie", &challenge)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{setup}");
            let secret = setup["secret_key"].as_str().expect("a secret");
            let (status, body) = send(
                &fx.app,
                "POST",
                "/auth/verify-mfa",
                Some(("cookie", &challenge)),
                Some(serde_json::json!({ "code": totp_now(secret) })),
            )
            .await;
            assert!(status.is_success(), "{status}: {body}");
            assert!(fx.reload(person.id).await.mfa_enabled);

            // The next sign-in asks for a code and offers no new setup, so
            // the password alone never replaces a factor.
            let (_, body, cookies) = fx.sign_in(&person.email).await;
            assert_eq!(body["mfa_required"], true, "{body}");
            assert_eq!(body["mfa_enrollment_required"], false, "{body}");
            let challenge = cookies
                .iter()
                .find(|cookie| cookie.starts_with("mfa_session="))
                .expect("a pending challenge");
            let before = fx.reload(person.id).await.mfa_secret;
            let (status, body) = send(
                &fx.app,
                "POST",
                "/auth/mfa-enrollment",
                Some(("cookie", challenge)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(fx.reload(person.id).await.mfa_secret, before);
        }
    }

    /// Turning the rule on ends the sessions of people without a second
    /// factor, leaves people with one signed in, and leaves API keys alone.
    #[tokio::test]
    async fn turning_the_rule_on_ends_only_sessions_without_a_second_factor() {
        let Some(fx) = fixture_with(serde_json::json!({})).await else {
            return;
        };
        let without = fx.person(RoleType::User).await;
        let with = fx.person(RoleType::User).await;
        let without_cookie = crate::http_test_support::session_cookie(&fx.state, without.id).await;
        let with_cookie = crate::http_test_support::session_cookie(&fx.state, with.id).await;
        let mut enrolled: users::ActiveModel = with.into();
        enrolled.mfa_enabled = Set(true);
        enrolled.update(fx.db.as_ref()).await.unwrap();
        let key = fx
            .state
            .api_key_service
            .create_api_key(
                without.id,
                crate::apikey_service::CreateApiKeyRequest {
                    name: "pipeline".to_string(),
                    role_type: "user".to_string(),
                    permissions: None,
                    expires_at: None,
                    project_id: None,
                    environment_id: None,
                    allowed_cidrs: None,
                },
            )
            .await
            .unwrap()
            .api_key;
        assert!(fx.reaches_the_console(&without_cookie).await);
        assert!(fx.reaches_the_console(&with_cookie).await);

        fx.set_settings(serde_json::json!({ "require_mfa_for_all_users": true }))
            .await;
        assert!(!fx.reaches_the_console(&without_cookie).await);
        assert!(fx.reaches_the_console(&with_cookie).await);
        let bearer = format!("Bearer {key}");
        let (status, body) = send(
            &fx.app,
            "GET",
            "/user/me",
            Some(("authorization", &bearer)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Off again: nothing was deleted, so the session works again.
        fx.set_settings(serde_json::json!({ "require_mfa_for_all_users": false }))
            .await;
        assert!(fx.reaches_the_console(&without_cookie).await);
    }

    /// `require_mfa_for_admins` stays the stricter rule: with both on, an
    /// administrator without a second factor cannot set one up with only a
    /// password, while everybody else can.
    #[tokio::test]
    async fn the_administrator_rule_still_refuses_a_password_sign_in() {
        let Some(fx) = fixture_with(serde_json::json!({
            "require_mfa_for_all_users": true,
            "require_mfa_for_admins": true,
        }))
        .await
        else {
            return;
        };
        let admin = fx.person(RoleType::Admin).await;
        let (status, body, cookies) = fx.sign_in(&admin.email).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(cookies.is_empty(), "{cookies:?}");
        assert!(fx
            .state
            .auth_service
            .password_sign_in_blocked(admin.id)
            .await
            .unwrap());

        // Even holding a pending password challenge from before the rule.
        let challenge = fx.challenge(admin.id, "password").await;
        let (status, body) = send(
            &fx.app,
            "POST",
            "/auth/mfa-enrollment",
            Some(("cookie", &challenge)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(fx.reload(admin.id).await.mfa_secret.is_none());

        let member = fx.person(RoleType::User).await;
        let (_, body, _) = fx.sign_in(&member.email).await;
        assert_eq!(body["mfa_enrollment_required"], true, "{body}");
        assert!(!fx
            .state
            .auth_service
            .password_sign_in_blocked(member.id)
            .await
            .unwrap());
    }

    /// With both rules on, an administrator who turned off their second factor
    /// would be signed out and could not set one up again with a password, so
    /// it is refused and stays. Anybody else can, and so can an administrator
    /// once either rule is off.
    #[tokio::test]
    async fn an_administrator_both_rules_cover_keeps_their_second_factor() {
        let both = serde_json::json!({
            "require_mfa_for_all_users": true,
            "require_mfa_for_admins": true,
        });
        let Some(fx) = fixture_with(both.clone()).await else {
            return;
        };
        for (role, settings, allowed) in [
            (RoleType::Admin, both.clone(), false),
            (RoleType::User, both, true),
            (
                RoleType::Admin,
                serde_json::json!({ "require_mfa_for_all_users": true }),
                true,
            ),
            (
                RoleType::Admin,
                serde_json::json!({ "require_mfa_for_admins": true }),
                true,
            ),
        ] {
            let case = format!("{role:?} {settings}");
            // Signed in before the factor and the rules, as a password alone
            // starts no session afterwards.
            fx.set_settings(serde_json::json!({})).await;
            let user = fx.person(role).await;
            let cookie = crate::http_test_support::session_cookie(&fx.state, user.id).await;
            let secret = crate::mfa_guard::test_support::new_secret();
            let mut enrolled: users::ActiveModel = user.clone().into();
            enrolled.mfa_enabled = Set(true);
            enrolled.mfa_secret = Set(Some(secret.clone()));
            let (recovery_code, canonical) = crate::mfa_guard::generate_recovery_code();
            let recovery_hash = argon2::PasswordHasher::hash_password(
                &argon2::Argon2::default(),
                canonical.as_bytes(),
            )
            .unwrap()
            .to_string();
            let recovery_codes = serde_json::json!([recovery_hash]).to_string();
            enrolled.mfa_recovery_codes = Set(Some(recovery_codes.clone()));
            enrolled.update(fx.db.as_ref()).await.unwrap();
            fx.set_settings(settings).await;
            let code = if allowed {
                totp_now(&secret)
            } else {
                recovery_code
            };
            let (status, body) = send(
                &fx.app,
                "DELETE",
                "/users/me/mfa",
                Some(("cookie", &cookie)),
                Some(serde_json::json!({ "code": code })),
            )
            .await;
            let stored = fx.reload(user.id).await;
            if allowed {
                assert_eq!(status, StatusCode::NO_CONTENT, "{case}: {body}");
                assert!(!stored.mfa_enabled, "{case}");
            } else {
                assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
                assert!(stored.mfa_enabled && stored.mfa_secret.is_some(), "{case}");
                assert_eq!(
                    stored.mfa_recovery_codes,
                    Some(recovery_codes),
                    "{case}: a refusal must not spend the recovery code"
                );
                assert!(fx.reaches_the_console(&cookie).await, "{case}");
            }
        }
    }

    /// A save that starts to require a second factor holds the settings row.
    /// Turning one off waits for it and answers by what it saved.
    #[tokio::test]
    async fn turning_a_second_factor_off_waits_for_a_save_in_progress() {
        use sea_orm::ConnectionTrait;
        let Some(fx) = fixture_with(serde_json::json!({})).await else {
            return;
        };
        let admin = fx.person(RoleType::Admin).await;
        let secret = crate::mfa_guard::test_support::new_secret();
        let mut enrolled: users::ActiveModel = admin.clone().into();
        enrolled.mfa_enabled = Set(true);
        enrolled.mfa_secret = Set(Some(secret));
        let (code, canonical) = crate::mfa_guard::generate_recovery_code();
        let hash =
            argon2::PasswordHasher::hash_password(&argon2::Argon2::default(), canonical.as_bytes())
                .unwrap()
                .to_string();
        let recovery_codes = Some(serde_json::json!([hash]).to_string());
        enrolled.mfa_recovery_codes = Set(recovery_codes.clone());
        enrolled.update(fx.db.as_ref()).await.unwrap();

        let save = fx.db.begin().await.unwrap();
        temps_entities::settings::Entity::find_by_id(1)
            .lock_exclusive()
            .one(&save)
            .await
            .unwrap();
        let service = fx.state.user_service.clone();
        let off =
            tokio::spawn(async move { service.verify_and_disable_mfa(admin.id, &code).await });
        let waiting = async {
            loop {
                let row = fx
                    .db
                    .query_one(sea_orm::Statement::from_string(
                        sea_orm::DatabaseBackend::Postgres,
                        "SELECT COUNT(*) AS waiting FROM pg_stat_activity \
                         WHERE datname = current_database() AND wait_event_type = 'Lock' \
                           AND query ILIKE '%settings%FOR SHARE%'",
                    ))
                    .await
                    .unwrap()
                    .unwrap();
                if row.try_get::<i64>("", "waiting").unwrap() > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), waiting)
            .await
            .expect("turning it off waits for the settings row");
        temps_entities::settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::json!({
                "require_mfa_for_all_users": true,
                "require_mfa_for_admins": true,
            })),
            ..Default::default()
        }
        .update(&save)
        .await
        .unwrap();
        save.commit().await.unwrap();

        let refused = off.await.unwrap();
        assert!(
            matches!(refused, Err(UserServiceError::MfaNeededToSignIn { user_id }) if user_id == admin.id),
            "{refused:?}"
        );
        let stored = fx.reload(admin.id).await;
        assert!(stored.mfa_enabled);
        assert_eq!(
            stored.mfa_recovery_codes, recovery_codes,
            "a refusal must not spend the recovery code"
        );
    }

    /// With both rules on, resetting the second factor of the only
    /// administrator who has one would leave none who can sign in.
    #[tokio::test]
    async fn the_last_administrator_with_a_second_factor_is_not_reset() {
        let both = serde_json::json!({
            "require_mfa_for_all_users": true,
            "require_mfa_for_admins": true,
        });
        let Some(fx) = fixture_with(both.clone()).await else {
            return;
        };
        let mut people = Vec::new();
        for role in [RoleType::Admin, RoleType::Admin, RoleType::User] {
            let person = fx.person(role).await;
            let mut enrolled: users::ActiveModel = person.clone().into();
            enrolled.mfa_enabled = Set(true);
            enrolled.mfa_secret = Set(Some(crate::mfa_guard::test_support::new_secret()));
            enrolled.update(fx.db.as_ref()).await.unwrap();
            people.push(person.id);
        }
        let reset = |user_id: i32| {
            fx.state
                .user_service
                .admin_reset_mfa(user_id, &temps_core::Clearance::Settled)
        };

        reset(people[0]).await.expect("another one can sign in");
        let refused = reset(people[1]).await;
        assert!(
            matches!(refused, Err(UserServiceError::LastAdministratorWithMfa { user_id }) if user_id == people[1]),
            "{refused:?}"
        );
        assert!(fx.reload(people[1]).await.mfa_enabled);
        reset(people[2]).await.expect("not an administrator");

        // They can set one up with their password again.
        fx.set_settings(serde_json::json!({ "require_mfa_for_all_users": true }))
            .await;
        reset(people[1]).await.expect("one rule alone");
    }

    /// The rule for administrators can be turned on while one of them is
    /// setting up a factor with a password. Neither step may finish then: not
    /// writing the new secret, nor confirming it. Single sign-on still may.
    #[tokio::test]
    async fn the_administrator_rule_stops_a_password_enrolment_already_under_way() {
        let everybody = serde_json::json!({ "require_mfa_for_all_users": true });
        let both = serde_json::json!({
            "require_mfa_for_all_users": true,
            "require_mfa_for_admins": true,
        });
        let Some(fx) = fixture_with(everybody.clone()).await else {
            return;
        };
        let password_token = |user_id| {
            fx.state
                .auth_service
                .create_mfa_session(user_id, "password")
        };

        // Turned on after eligibility was checked, before the secret is written.
        let admin = fx.person(RoleType::Admin).await;
        let token = password_token(admin.id).await.unwrap();
        fx.set_settings(both.clone()).await;
        let setup = fx
            .state
            .user_service
            .setup_mfa_at_sso_sign_in(admin.id, &token)
            .await;
        assert!(
            matches!(setup, Err(UserServiceError::PasswordMfaSetupForbidden { user_id }) if user_id == admin.id),
            "{setup:?}"
        );
        assert!(fx.reload(admin.id).await.mfa_secret.is_none());

        // Turned on after the secret was handed out, before it is confirmed.
        fx.set_settings(everybody).await;
        let member = fx.person(RoleType::User).await;
        for (user, origin, confirmed) in [
            (&admin, "password", false),
            (&admin, fx.sso_origin.as_str(), true),
            (&member, "password", true),
        ] {
            let challenge = fx.challenge(user.id, origin).await;
            let (status, setup) = send(
                &fx.app,
                "POST",
                "/auth/mfa-enrollment",
                Some(("cookie", &challenge)),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{setup}");
            fx.set_settings(both.clone()).await;
            let (status, body) = send(
                &fx.app,
                "POST",
                "/auth/verify-mfa",
                Some(("cookie", &challenge)),
                Some(serde_json::json!({
                    "code": totp_now(setup["secret_key"].as_str().expect("a secret"))
                })),
            )
            .await;
            assert_eq!(status.is_success(), confirmed, "{origin} {status}: {body}");
            assert_eq!(fx.reload(user.id).await.mfa_enabled, confirmed, "{origin}");
            let sessions = temps_entities::sessions::Entity::find()
                .filter(temps_entities::sessions::Column::UserId.eq(user.id))
                .filter(temps_entities::sessions::Column::MfaPending.eq(false))
                .all(fx.db.as_ref())
                .await
                .unwrap();
            assert_eq!(!sessions.is_empty(), confirmed, "{origin}");
            fx.set_settings(serde_json::json!({ "require_mfa_for_all_users": true }))
                .await;
        }
    }

    /// Single sign-on follows the same rule for people who are not admins.
    #[tokio::test]
    async fn everybody_enrols_at_a_single_sign_on_too() {
        use crate::auth_service::SsoSecondFactor;
        let Some(fx) = fixture_with(serde_json::json!({ "require_mfa_for_all_users": true })).await
        else {
            return;
        };
        let member = fx.person(RoleType::User).await;
        assert_eq!(
            fx.state
                .auth_service
                .sso_second_factor_step(&member)
                .await
                .unwrap(),
            SsoSecondFactor::Enrol
        );
    }
}
