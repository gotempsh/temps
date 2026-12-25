// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A user's console sessions: listing them and signing them out.
//!
//! Only full sessions are listed and revoked here. Pending MFA challenges
//! are not sessions (they authenticate nothing) and expire on their own
//! within minutes.
//!
//! Every revocation also revokes the user's Temps-login ingress grants, as
//! every other session revocation does (`revoke_sessions_except`): a grant
//! does not record which session minted it, so one minted from a revoked
//! session can only be ended by ending all of them. A user who still has a
//! session signs in to the app again through the same redirect.

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
};
use temps_entities::{oidc_providers, sessions};

use super::{revoke_sessions_except, RevokedAccess, UserService, UserServiceError};

/// One of a user's sessions, without its token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSessionView {
    pub id: i32,
    /// When the session was issued; `None` for sessions issued before that
    /// was recorded.
    pub created_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    /// When somebody last used the session, to the minute.
    pub last_seen_at: DateTime<Utc>,
    /// The single sign-on provider the session was opened through, if any.
    pub sso_provider_id: Option<i32>,
    pub sso_provider_name: Option<String>,
    /// True for the session the caller is using.
    pub current: bool,
}

/// The provider id in an `oidc:<id>` session origin.
fn sso_provider_id(origin: Option<&str>) -> Option<i32> {
    origin
        .and_then(|origin| origin.strip_prefix("oidc:"))
        .and_then(|id| id.parse::<i32>().ok())
}

impl UserService {
    /// `user_id`'s live sessions, newest first. `current_session_id` marks
    /// the caller's own.
    pub async fn list_user_sessions(
        &self,
        user_id: i32,
        current_session_id: Option<i32>,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<UserSessionView>, u64), UserServiceError> {
        let db = self.db.as_ref();
        let live = || {
            sessions::Entity::find()
                .filter(sessions::Column::UserId.eq(user_id))
                .filter(sessions::Column::MfaPending.eq(false))
                .filter(sessions::Column::ExpiresAt.gt(Utc::now()))
        };
        let total = live().count(db).await?;
        let rows = live()
            // Sessions issued before `created_at` existed sort last.
            .order_by_with_nulls(
                sessions::Column::CreatedAt,
                sea_orm::Order::Desc,
                sea_orm::sea_query::NullOrdering::Last,
            )
            .order_by_desc(sessions::Column::Id)
            .offset(page.saturating_sub(1).saturating_mul(page_size))
            .limit(page_size)
            .all(db)
            .await?;
        let provider_ids: Vec<i32> = rows
            .iter()
            .filter_map(|row| sso_provider_id(row.mfa_pending_origin.as_deref()))
            .collect();
        let providers: std::collections::HashMap<i32, String> = if provider_ids.is_empty() {
            Default::default()
        } else {
            oidc_providers::Entity::find()
                .filter(oidc_providers::Column::Id.is_in(provider_ids))
                .all(db)
                .await?
                .into_iter()
                .map(|provider| (provider.id, provider.name))
                .collect()
        };
        let views = rows
            .into_iter()
            .map(|row| {
                let provider_id = sso_provider_id(row.mfa_pending_origin.as_deref());
                UserSessionView {
                    id: row.id,
                    created_at: row.created_at,
                    expires_at: row.expires_at,
                    last_seen_at: row.last_seen_at,
                    sso_provider_id: provider_id,
                    sso_provider_name: provider_id.and_then(|id| providers.get(&id).cloned()),
                    current: current_session_id == Some(row.id),
                }
            })
            .collect();
        Ok((views, total))
    }

    /// Sign out one of `user_id`'s sessions. Selected by its primary key and
    /// the owning user together, so a session id belonging to someone else is
    /// "not found", never revoked.
    pub async fn revoke_user_session(
        &self,
        user_id: i32,
        session_id: i32,
    ) -> Result<RevokedAccess, UserServiceError> {
        let txn = self.db.begin().await?;
        let deleted = sessions::Entity::delete_many()
            .filter(sessions::Column::Id.eq(session_id))
            .filter(sessions::Column::UserId.eq(user_id))
            .filter(sessions::Column::MfaPending.eq(false))
            .exec(&txn)
            .await?
            .rows_affected;
        if deleted == 0 {
            return Err(UserServiceError::SessionNotFound {
                user_id,
                session_id,
            });
        }
        let ingress_grants = crate::ingress_grants::revoke_for_user(&txn, user_id).await?;
        txn.commit().await?;
        tracing::info!(user_id, session_id, ingress_grants, "Session revoked");
        Ok(RevokedAccess {
            sessions: deleted,
            ingress_grants,
        })
    }

    /// Sign out every session of `user_id` except `keep` (the caller's own,
    /// for "sign out everywhere else"), or all of them when `keep` is `None`
    /// (an administrator ending another user's access, which also withdraws
    /// a role request waiting for that user).
    pub async fn revoke_user_sessions(
        &self,
        user_id: i32,
        keep: Option<i32>,
    ) -> Result<RevokedAccess, UserServiceError> {
        let txn = self.db.begin().await?;
        // Completing a sign-in challenge replaces it with a session under
        // this user's exclusive lock. Without the lock this delete could wait
        // on the challenge row, then miss the session that replaced it (it
        // was not visible when the statement began) and report the user
        // signed out while that browser stays signed in.
        let exists = temps_entities::users::Entity::find_by_id(user_id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .is_some();
        if !exists {
            return Err(UserServiceError::NotFound(format!(
                "User {user_id} not found"
            )));
        }
        let revoked = revoke_sessions_except(&txn, user_id, keep).await?;
        // An administrator who signs a user out does not leave the role
        // that user's sign-in asked for one click away; signing in again
        // asks again. The user's own "sign out elsewhere" changes nothing.
        let role_request_withdrawn = match keep {
            None => crate::oidc_service::withdraw_role_request(&txn, user_id).await?,
            Some(_) => false,
        };
        txn.commit().await?;
        tracing::info!(
            user_id,
            role_request_withdrawn,
            kept_session = ?keep,
            sessions = revoked.sessions,
            ingress_grants = revoked.ingress_grants,
            "Sessions revoked"
        );
        Ok(revoked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_oidc_origin_names_a_provider() {
        assert_eq!(sso_provider_id(Some("oidc:12")), Some(12));
        assert_eq!(sso_provider_id(Some("password")), None);
        assert_eq!(sso_provider_id(Some("oidc:")), None);
        assert_eq!(sso_provider_id(None), None);
    }
}
