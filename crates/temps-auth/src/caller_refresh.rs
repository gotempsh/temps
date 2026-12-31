// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who a caller is now, for work that outlives the request that started it.
//!
//! A request is authenticated once. A connection it opened can stay open for
//! hours, while the caller signs out, loses a role or has their key revoked.
//! [`refresh_caller`] holds the caller to the rules a new request would meet,
//! by the ids the request left behind: no secret is kept for it.

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_authz::context::AuthSource;
use temps_authz::AuthContext;
use temps_entities::api_keys;

use crate::apikey_service::{ApiKeyService, ApiKeyServiceError};
use crate::auth_service::{verify_session_on, AuthError};
use crate::session_idle::SessionUse;
use crate::user_service::current_session_role;

#[derive(Debug, thiserror::Error)]
pub enum CallerRefreshError {
    /// A new request with the same credential would be refused.
    #[error("{credential} is no longer valid: {reason}")]
    Ended { credential: String, reason: String },
    /// Whether it still is could not be found out.
    #[error("Could not check whether {credential} is still valid: {reason}")]
    Unverified { credential: String, reason: String },
}

/// Authenticate `caller` again, whose request was authenticated at `since`.
///
/// Counts as no use of a session or key. A caller that left no id to look up
/// has ended: a CLI or deployment token, and a call a plugin made for someone,
/// whose limits are not stored anywhere.
pub async fn refresh_caller(
    db: &DatabaseConnection,
    caller: &AuthContext,
    since: DateTime<Utc>,
) -> Result<AuthContext, CallerRefreshError> {
    let unidentified = |credential: &str| CallerRefreshError::Ended {
        credential: credential.to_string(),
        reason: "it cannot be checked again after the request it was used for".to_string(),
    };
    if caller.is_plugin_delegated() {
        return Err(unidentified("A plugin's call"));
    }
    match &caller.source {
        AuthSource::Session {
            session_id: Some(session_id),
            ..
        } => current_session(db, *session_id).await,
        AuthSource::Session {
            session_id: None, ..
        } => Err(unidentified("The session")),
        AuthSource::ApiKey {
            key_id, source_ip, ..
        } => current_api_key(db, *key_id, *source_ip, since).await,
        AuthSource::CliToken { .. } => Err(unidentified("The CLI token")),
        AuthSource::DeploymentToken { .. } => Err(unidentified("The deployment token")),
    }
}

async fn current_session(
    db: &DatabaseConnection,
    session_id: i32,
) -> Result<AuthContext, CallerRefreshError> {
    let credential = format!("Session {session_id}");
    let verified = verify_session_on(
        db,
        temps_entities::sessions::Column::Id.eq(session_id),
        SessionUse::Background,
    )
    .await
    .map_err(|error| match error {
        AuthError::DatabaseError { .. } | AuthError::DatabaseConnectionError(_) => {
            CallerRefreshError::Unverified {
                credential: credential.clone(),
                reason: error.to_string(),
            }
        }
        error => CallerRefreshError::Ended {
            credential: credential.clone(),
            reason: error.to_string(),
        },
    })?;
    let role = current_session_role(db, verified.user.id)
        .await
        .map_err(|error| CallerRefreshError::Unverified {
            credential,
            reason: error.to_string(),
        })?;
    Ok(AuthContext::new_persisted_session(
        verified.user,
        role,
        verified.session_id,
    ))
}

async fn current_api_key(
    db: &DatabaseConnection,
    key_id: i32,
    source: Option<std::net::IpAddr>,
    since: DateTime<Utc>,
) -> Result<AuthContext, CallerRefreshError> {
    let credential = format!("API key {key_id}");
    let unverified = |reason: String| CallerRefreshError::Unverified {
        credential: credential.clone(),
        reason,
    };
    let ended = |reason: String| CallerRefreshError::Ended {
        credential: credential.clone(),
        reason,
    };
    let key = api_keys::Entity::find_by_id(key_id)
        .filter(api_keys::Column::IsActive.eq(true))
        .one(db)
        .await
        .map_err(|error| unverified(error.to_string()))?
        .ok_or_else(|| ended("it was deleted or deactivated".to_string()))?;
    // The row outlives its secret, and it was the old one the caller sent.
    if key.rotated_at.is_some_and(|rotated_at| rotated_at >= since) {
        return Err(ended("its secret was rotated".to_string()));
    }
    ApiKeyService::current_grant(db, &key, source)
        .await
        .map(|validated| validated.into_auth_context())
        .map_err(|error| match error {
            ApiKeyServiceError::DatabaseError(error) => unverified(error.to_string()),
            error => ended(error.to_string()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apikey_service::CreateApiKeyRequest;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, ModelTrait, Set};
    use temps_authz::{Permission, Role};
    use temps_entities::{sessions, types::RoleType, users};
    use temps_test_utils::TestDatabase;

    /// A database with one admin, or `None` without a container runtime.
    async fn database_with_admin() -> Option<(TestDatabase, users::Model)> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping");
                return None;
            }
            Err(_) => panic!("the test database could not be set up"),
        };
        let user = users::ActiveModel {
            email: Set("operator@example.com".to_string()),
            name: Set("Operator".to_string()),
            email_verified: Set(true),
            ..Default::default()
        }
        .insert(database.db.as_ref())
        .await
        .expect("user");
        let roles = crate::user_service::UserService::new(
            database.db.clone(),
            crate::mfa_guard::test_support::encryption(),
        );
        roles.initialize_roles().await.expect("roles");
        roles
            .assign_role_by_type(user.id, RoleType::Admin)
            .await
            .expect("admin");
        Some((database, user))
    }

    async fn demote(database: &TestDatabase, user_id: i32) {
        temps_entities::user_roles::Entity::delete_many()
            .filter(temps_entities::user_roles::Column::UserId.eq(user_id))
            .exec(database.db.as_ref())
            .await
            .expect("demote");
    }

    fn assert_ended(refreshed: Result<AuthContext, CallerRefreshError>, expected: &str) {
        match refreshed {
            Err(error @ CallerRefreshError::Ended { .. }) => {
                assert!(error.to_string().contains(expected), "{error}");
            }
            other => panic!("expected an ended caller ({expected}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_api_key_is_held_to_what_it_is_now() {
        let Some((database, user)) = database_with_admin().await else {
            return;
        };
        let db = database.db.as_ref();
        let service = ApiKeyService::new(database.db.clone());
        let created = service
            .create_api_key(
                user.id,
                CreateApiKeyRequest {
                    name: "terminal".to_string(),
                    role_type: "admin".to_string(),
                    permissions: None,
                    expires_at: None,
                    allowed_cidrs: None,
                    project_id: None,
                    environment_id: None,
                },
            )
            .await
            .expect("key");
        let source = Some("203.0.113.9".parse().expect("address"));
        let caller = service
            .validate_api_key_with_scope(&created.api_key, source)
            .await
            .expect("valid key")
            .into_auth_context();
        let since = Utc::now();
        let stored = || async {
            api_keys::Entity::find_by_id(created.id)
                .one(db)
                .await
                .expect("read")
                .expect("key")
        };
        let original = stored().await;
        let update = |change: fn(&mut api_keys::ActiveModel)| {
            let mut row: api_keys::ActiveModel = original.clone().into();
            // Everything a case changes is written back by the next one.
            row.is_active = Set(original.is_active);
            row.expires_at = Set(original.expires_at);
            row.allowed_cidrs = Set(original.allowed_cidrs.clone());
            row.last_used_at = Set(None);
            change(&mut row);
            async move { row.update(db).await.expect("update") }
        };

        update(|_| {}).await;
        let refreshed = refresh_caller(db, &caller, since).await.expect("valid");
        assert!(refreshed.has_permission(&Permission::ContainersExec));
        assert_eq!(refreshed.api_key_source(), source);
        assert_eq!(
            stored().await.last_used_at,
            None,
            "a check is not a use of the key"
        );

        update(|key| key.is_active = Set(false)).await;
        assert_ended(refresh_caller(db, &caller, since).await, "deactivated");
        update(|key| key.expires_at = Set(Some(Utc::now()))).await;
        assert_ended(refresh_caller(db, &caller, since).await, "expired");
        update(|key| key.allowed_cidrs = Set(Some(vec!["198.51.100.0/24".to_string()]))).await;
        assert_ended(refresh_caller(db, &caller, since).await, "source address");

        // The key never exceeds its owner, whose role is read again.
        update(|_| {}).await;
        demote(&database, user.id).await;
        let refreshed = refresh_caller(db, &caller, since).await.expect("valid");
        assert_ne!(refreshed.effective_role, Role::Admin);

        service
            .rotate_api_key(user.id, created.id)
            .await
            .expect("rotate");
        assert_ended(refresh_caller(db, &caller, since).await, "rotated");
        // Whoever came with the new secret is not affected.
        refresh_caller(db, &caller, Utc::now())
            .await
            .expect("the new secret is valid");

        stored().await.delete(db).await.expect("delete");
        assert_ended(refresh_caller(db, &caller, Utc::now()).await, "deleted");
    }

    #[tokio::test]
    async fn a_session_is_held_to_what_it_is_now() {
        let Some((database, user)) = database_with_admin().await else {
            return;
        };
        let db = database.db.as_ref();
        let session = sessions::ActiveModel {
            user_id: Set(user.id),
            session_token: Set("stored".to_string()),
            expires_at: Set(Utc::now() + chrono::Duration::hours(1)),
            mfa_pending: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("session");
        let caller = AuthContext::new_persisted_session(user.clone(), Role::Admin, session.id);
        let since = Utc::now();

        let refreshed = refresh_caller(db, &caller, since).await.expect("valid");
        assert_eq!(refreshed.effective_role, Role::Admin);
        demote(&database, user.id).await;
        let refreshed = refresh_caller(db, &caller, since).await.expect("valid");
        assert_eq!(refreshed.effective_role, Role::User);

        // Not knowing is told apart from knowing that it ended.
        db.execute_unprepared("ALTER TABLE sessions RENAME TO sessions_away")
            .await
            .expect("rename");
        assert!(matches!(
            refresh_caller(db, &caller, since).await,
            Err(CallerRefreshError::Unverified { .. })
        ));
        db.execute_unprepared("ALTER TABLE sessions_away RENAME TO sessions")
            .await
            .expect("rename back");

        session.delete(db).await.expect("sign out");
        assert_ended(refresh_caller(db, &caller, since).await, "Session");
    }

    /// Without an id there is nothing to check, so it does not pass.
    #[tokio::test]
    async fn a_caller_that_cannot_be_looked_up_has_ended() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let now = Utc::now();
        let user = users::Model {
            id: 1,
            name: "Operator".to_string(),
            email: "operator@example.com".to_string(),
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
        };
        let key =
            AuthContext::new_api_key(user.clone(), Some(Role::Admin), None, "key".to_string(), 7);
        let (delegated, _) = key.delegated_to_plugin([], []);
        for caller in [
            AuthContext::new_session(user.clone(), Role::Admin),
            AuthContext::new_cli_token(user, Role::Admin),
            delegated,
        ] {
            assert_ended(refresh_caller(&db, &caller, now).await, "cannot be checked");
        }
    }
}
