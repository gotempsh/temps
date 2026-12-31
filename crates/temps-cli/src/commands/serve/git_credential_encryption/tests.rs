// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

use super::*;

fn encryption() -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(&"ab".repeat(32)).unwrap())
}

/// The whole task against a real database: nothing before the server that is
/// replaced has let go, then the row and its audit record.
#[tokio::test]
async fn a_released_server_encrypts_git_credentials_and_audits_it() {
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping Git credential encryption test: Docker unavailable: {error}");
            return;
        }
        Err(error) => panic!("Git credential encryption test database failed: {error}"),
    };
    let db = database.connection();
    db.execute_unprepared(
        "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, is_active, \
             is_default, created_at, updated_at) \
         VALUES ('GitHub', 'github', 'pat', '{\"token\":\"plain-token\"}', true, false, now(), \
             now())",
    )
    .await
    .unwrap();
    temps_config::data_keys::DataKeys::new(
        database.connection_arc(),
        encryption(),
        Arc::new(encryption().local_key_provider()),
    )
    .ensure_derivation_key()
    .await
    .unwrap();
    let stored = || async {
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT auth_config->>'token' AS token, (SELECT count(*) FROM audit_logs \
                     WHERE operation_type = 'LEGACY_GIT_PROVIDER_CREDENTIALS_ENCRYPTED' \
                     AND user_id IS NULL) AS audited FROM git_providers",
            ))
            .await
            .unwrap()
            .unwrap();
        let token: String = row.try_get("", "token").unwrap();
        (token, row.try_get::<i64>("", "audited").unwrap())
    };

    let gates = HandoffGates::successor();
    let task = tokio::spawn(encrypt_plain_text_git_credentials(
        &gates,
        database.connection_arc(),
        encryption(),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        stored().await,
        ("plain-token".to_string(), 0),
        "the older release still reads it"
    );

    gates.start.fire();
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("it ends")
        .unwrap();
    let (token, audited) = stored().await;
    assert!(token.starts_with("temps-encrypted-v1:"), "{token}");
    assert_eq!(audited, 1);
}
