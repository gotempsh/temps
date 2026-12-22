// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! State changes of a CLI device login (`cli_login_sessions`).

use std::sync::Arc;

use chrono::Utc;
use sea_orm::{ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_entities::cli_login_sessions;
use thiserror::Error;

/// Status strings persisted on the `cli_login_sessions.status` column.
pub(crate) mod status {
    pub const PENDING: &str = "pending";
    pub const APPROVED: &str = "approved";
    pub const DENIED: &str = "denied";
}

#[derive(Debug, Error)]
pub enum CliDeviceFlowError {
    #[error("Device session for user_code {user_code} not found")]
    NotFound { user_code: String },
    #[error("Device session for device_code prefix {device_code_prefix} not found")]
    NotFoundByDeviceCode { device_code_prefix: String },
    #[error("Device session {user_code} has already been resolved ({status}); cannot {action}")]
    AlreadyResolved {
        user_code: String,
        status: String,
        action: String,
    },
    #[error("Device session {user_code} has expired")]
    Expired { user_code: String },
    #[error("User {user_id} has no role assigned; cannot mint a CLI API key")]
    NoRoleAssigned { user_id: i32 },
    #[error("Failed to mint CLI API key for user {user_id}: {reason}")]
    ApiKeyMintFailed { user_id: i32, reason: String },
    #[error("Failed to load user {user_id}: {reason}")]
    UserLoadFailed { user_id: i32, reason: String },
    #[error("Failed to encrypt CLI session API key for user {user_id}: {reason}")]
    EncryptionFailed { user_id: i32, reason: String },
    #[error("Failed to decrypt CLI session API key for session {session_id}: {reason}")]
    DecryptionFailed { session_id: i32, reason: String },
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
}

/// The key minted for an approved login, as it is stored.
pub(crate) struct DeviceApproval {
    pub user_id: i32,
    pub api_key_id: i32,
    /// Ciphertext: never the key itself.
    pub encrypted_api_key: String,
}

pub struct CliDeviceService {
    db: Arc<DatabaseConnection>,
}

impl CliDeviceService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Refuse a pending login and return it. The write itself decides: a login
    /// another request has just approved or denied is left as it is, and is
    /// `AlreadyResolved` here.
    pub async fn deny(
        &self,
        user_code: &str,
    ) -> Result<cli_login_sessions::Model, CliDeviceFlowError> {
        let session = load_by_user_code(&self.db, user_code).await?;
        let now = Utc::now();
        if session.expires_at < now {
            return Err(CliDeviceFlowError::Expired {
                user_code: session.user_code,
            });
        }
        if session.status != status::PENDING {
            return Err(already_resolved(session, "deny"));
        }

        let denied = cli_login_sessions::Entity::update_many()
            .set(cli_login_sessions::ActiveModel {
                status: Set(status::DENIED.to_string()),
                denied_at: Set(Some(now)),
                updated_at: Set(now),
                ..Default::default()
            })
            .filter(cli_login_sessions::Column::Id.eq(session.id))
            .filter(cli_login_sessions::Column::Status.eq(status::PENDING))
            .filter(cli_login_sessions::Column::ExpiresAt.gte(now))
            .exec_with_returning(self.db.as_ref())
            .await?;
        match denied.into_iter().next() {
            Some(denied) => Ok(denied),
            None => Err(self.not_pending(user_code, "deny").await),
        }
    }

    /// Why a login read as pending could not be changed: another request
    /// resolved it, or it expired in between.
    async fn not_pending(&self, user_code: &str, action: &str) -> CliDeviceFlowError {
        match load_by_user_code(&self.db, user_code).await {
            Ok(session) if session.status == status::PENDING => CliDeviceFlowError::Expired {
                user_code: session.user_code,
            },
            Ok(session) => already_resolved(session, action),
            Err(error) => error,
        }
    }

    /// Approve a login that is still pending. One refused, approved or expired
    /// since `session` was read stays as it is: a refusal is final, and the caller
    /// must withdraw the key it minted.
    pub(crate) async fn approve(
        &self,
        session: &cli_login_sessions::Model,
        approval: DeviceApproval,
    ) -> Result<(), CliDeviceFlowError> {
        let now = Utc::now();
        let approved = cli_login_sessions::Entity::update_many()
            .set(cli_login_sessions::ActiveModel {
                status: Set(status::APPROVED.to_string()),
                user_id: Set(Some(approval.user_id)),
                api_key_id: Set(Some(approval.api_key_id)),
                api_key_plaintext: Set(Some(approval.encrypted_api_key)),
                approved_at: Set(Some(now)),
                updated_at: Set(now),
                ..Default::default()
            })
            .filter(cli_login_sessions::Column::Id.eq(session.id))
            .filter(cli_login_sessions::Column::Status.eq(status::PENDING))
            .filter(cli_login_sessions::Column::ExpiresAt.gte(now))
            .exec(self.db.as_ref())
            .await?;
        if approved.rows_affected == 0 {
            return Err(self.not_pending(&session.user_code, "approve").await);
        }
        Ok(())
    }
}

fn already_resolved(session: cli_login_sessions::Model, action: &str) -> CliDeviceFlowError {
    CliDeviceFlowError::AlreadyResolved {
        user_code: session.user_code,
        status: session.status,
        action: action.to_string(),
    }
}

/// Load a session by `user_code`. Returns NotFound if missing.
pub(crate) async fn load_by_user_code(
    db: &Arc<DatabaseConnection>,
    user_code: &str,
) -> Result<cli_login_sessions::Model, CliDeviceFlowError> {
    cli_login_sessions::Entity::find()
        .filter(cli_login_sessions::Column::UserCode.eq(user_code))
        .one(db.as_ref())
        .await?
        .ok_or_else(|| CliDeviceFlowError::NotFound {
            user_code: user_code.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};

    fn login(status: &str, minutes_left: i64) -> cli_login_sessions::Model {
        let now = Utc::now();
        cli_login_sessions::Model {
            id: 7,
            device_code: "device-code".into(),
            user_code: "ABCD-EFGH".into(),
            status: status.into(),
            user_id: None,
            api_key_id: None,
            api_key_plaintext: None,
            client_name: Some("test-host".into()),
            requested_ip: None,
            expires_at: now + chrono::Duration::minutes(minutes_left),
            last_polled_at: None,
            approved_at: None,
            denied_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Runs `deny` against a database that answers each query in turn.
    async fn deny(
        answers: Vec<Vec<cli_login_sessions::Model>>,
    ) -> Result<cli_login_sessions::Model, CliDeviceFlowError> {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(answers)
            .into_connection();
        CliDeviceService::new(Arc::new(db)).deny("ABCD-EFGH").await
    }

    #[tokio::test]
    async fn denying_a_pending_login_returns_the_denied_row() {
        let denied = deny(vec![
            vec![login(status::PENDING, 5)],
            vec![login(status::DENIED, 5)],
        ])
        .await
        .unwrap();
        assert_eq!((denied.id, denied.status.as_str()), (7, status::DENIED));
    }

    /// The login was pending when read, but another request resolved it first.
    #[tokio::test]
    async fn a_login_approved_in_the_meantime_is_not_denied() {
        let result = deny(vec![
            vec![login(status::PENDING, 5)],
            vec![],
            vec![login(status::APPROVED, 5)],
        ])
        .await;
        assert!(
            matches!(&result, Err(CliDeviceFlowError::AlreadyResolved { user_code, status, .. })
                if user_code == "ABCD-EFGH" && status == status::APPROVED),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_resolved_login_is_not_denied() {
        let result = deny(vec![vec![login(status::DENIED, 5)]]).await;
        assert!(
            matches!(&result, Err(CliDeviceFlowError::AlreadyResolved { .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn an_expired_login_is_not_denied() {
        let result = deny(vec![vec![login(status::PENDING, -5)]]).await;
        assert!(
            matches!(&result, Err(CliDeviceFlowError::Expired { user_code }) if user_code == "ABCD-EFGH"),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn an_unknown_code_is_not_found() {
        let result = deny(vec![vec![]]).await;
        assert!(
            matches!(&result, Err(CliDeviceFlowError::NotFound { user_code }) if user_code == "ABCD-EFGH"),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_database_failure_is_reported() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection lost".into())])
            .into_connection();
        let result = CliDeviceService::new(Arc::new(db)).deny("ABCD-EFGH").await;
        assert!(
            matches!(&result, Err(CliDeviceFlowError::Database(_))),
            "{result:?}"
        );
    }
}
