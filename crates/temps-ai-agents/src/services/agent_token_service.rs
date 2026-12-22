// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Claude CLI token kept in the instance settings, encrypted.

use crate::error::AgentError;
use sea_orm::{
    ActiveModelTrait, DatabaseConnection, EntityTrait, QuerySelect, Set, TransactionTrait,
};
use std::sync::Arc;
use temps_core::EncryptionService;
use temps_entities::settings;

pub struct AgentTokenService {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<EncryptionService>,
}

impl AgentTokenService {
    pub fn new(db: Arc<DatabaseConnection>, encryption_service: Arc<EncryptionService>) -> Self {
        Self {
            db,
            encryption_service,
        }
    }

    /// Replace the token, leaving every other setting as it is. The settings
    /// are one document that others write too, so the row is locked from the
    /// read to the write: a change made in between would be undone.
    pub async fn save(&self, token: &str) -> Result<(), AgentError> {
        let encrypted = self
            .encryption_service
            .encrypt_string(token)
            .map_err(|error| AgentError::EncryptionError {
                message: format!("Failed to encrypt token: {error}"),
            })?;

        let txn = self.db.begin().await?;
        let mut data = settings::Entity::find_by_id(1)
            .lock_exclusive()
            .one(&txn)
            .await?
            .map(|record| record.data)
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(sandbox) = data.get_mut("agent_sandbox") {
            sandbox["api_key_encrypted"] = serde_json::Value::String(encrypted);
        } else {
            data["agent_sandbox"] = serde_json::json!({ "api_key_encrypted": encrypted });
        }

        settings::ActiveModel {
            id: Set(1),
            data: Set(data),
            ..Default::default()
        }
        .update(&txn)
        .await?;
        txn.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    /// A setting another request withdraws while the token is being saved
    /// stays withdrawn, and the token is saved.
    #[tokio::test]
    async fn saving_the_token_keeps_a_setting_changed_meanwhile() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        db.execute_unprepared(
            r#"INSERT INTO settings (id, data, created_at, updated_at)
                VALUES (1, '{"example_consent": true, "agent_sandbox": {"enabled": true}}', now(), now())
                ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data"#,
        )
        .await
        .expect("the settings are stored");

        let withdrawal = db.begin().await.expect("the other request's transaction");
        let withdrawal_pid: i32 = withdrawal
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT pg_backend_pid() AS pid",
            ))
            .await
            .expect("the backend's ID")
            .expect("a row")
            .try_get("", "pid")
            .expect("the pid column");
        withdrawal
            .execute_unprepared(
                "UPDATE settings SET data = (data::jsonb - 'example_consent')::json WHERE id = 1",
            )
            .await
            .expect("the setting is withdrawn");

        let encryption = Arc::new(EncryptionService::new_from_password("agent-token-test"));
        let service = AgentTokenService::new(db.clone(), encryption.clone());
        let save = tokio::spawn(async move { service.save("fixture-agent-token").await });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let waiting: bool = db
                .query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                        WHERE $1 = ANY(pg_blocking_pids(pid))) AS waiting",
                    [withdrawal_pid.into()],
                ))
                .await
                .expect("the waiting backends")
                .expect("a row")
                .try_get("", "waiting")
                .expect("the waiting column");
            if waiting {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the save never waited for the other request"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        withdrawal.commit().await.expect("the withdrawal commits");
        save.await.expect("the save runs").expect("it succeeds");

        let data = settings::Entity::find_by_id(1)
            .one(db.as_ref())
            .await
            .expect("the settings are read")
            .expect("the settings row")
            .data;
        assert_eq!(data.get("example_consent"), None, "{data}");
        assert_eq!(data["agent_sandbox"]["enabled"], true);
        let stored = data["agent_sandbox"]["api_key_encrypted"]
            .as_str()
            .expect("the token is stored");
        assert_eq!(
            encryption.decrypt_string(stored).expect("it decrypts"),
            "fixture-agent-token"
        );
    }
}
