// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::operations::*;
use super::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
};
use temps_core::host_actor::HOST_COMMAND_USER_AGENT;
use temps_entities::settings;

/// A migrated throwaway database, or `None` where no container runtime (nor
/// an external test database) is available.
pub(crate) async fn test_db() -> Option<temps_test_utils::TestDatabase> {
    match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker not available, skipping test: {error}");
            None
        }
        Err(error) => panic!("test database setup failed: {error}"),
    }
}

/// Every audit row, oldest first, as `(operation type, payload)`. Asserts on
/// the way that each one is a host command's: no user, and an actor saying so.
pub(crate) async fn host_rows(
    db: &DatabaseConnection,
    command: &str,
) -> Vec<(String, serde_json::Value)> {
    audit_logs::Entity::find()
        .filter(audit_logs::Column::UserAgent.eq(HOST_COMMAND_USER_AGENT))
        .order_by_asc(audit_logs::Column::Id)
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            assert_eq!(row.user_id, None, "{row:?}");
            assert_eq!(row.ip_address_id, None, "{row:?}");
            let data: serde_json::Value = serde_json::from_str(&row.data).unwrap();
            assert_eq!(
                data["actor"],
                serde_json::json!({ "kind": "host_command", "command": command })
            );
            (row.operation_type, data)
        })
        .collect()
}

/// Make every audit insert fail the way a database restored from before the
/// table existed, or not yet migrated, does.
pub(crate) async fn drop_audit_table(db: &DatabaseConnection) {
    db.execute_unprepared("DROP TABLE audit_logs CASCADE")
        .await
        .unwrap();
}

/// Wait until another connection to this database waits for a row lock.
pub(crate) async fn wait_for_lock_wait(db: &DatabaseConnection) {
    for _ in 0..200 {
        let waiting = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' LIMIT 1",
            ))
            .await
            .unwrap();
        if waiting.is_some() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("nothing waited for the lock");
}

fn settings_audit() -> SettingsUpdatedAudit {
    SettingsUpdatedAudit {
        actor: SERVE,
        changed_settings: vec!["external_url".to_string()],
    }
}

async fn insert_settings(txn: &sea_orm::DatabaseTransaction) {
    let now = chrono::Utc::now();
    settings::ActiveModel {
        id: Set(1),
        data: Set(serde_json::json!({})),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(txn)
    .await
    .unwrap();
}

async fn settings_exist(db: &DatabaseConnection) -> bool {
    settings::Entity::find_by_id(1)
        .one(db)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn the_row_commits_and_rolls_back_with_the_change() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.db.as_ref();
    settings::Entity::delete_by_id(1).exec(db).await.unwrap();

    let txn = db.begin().await.unwrap();
    insert_settings(&txn).await;
    let audited = insert(&txn, &settings_audit()).await;
    assert!(audited.warning().is_none(), "{audited:?}");
    txn.rollback().await.unwrap();
    assert!(!settings_exist(db).await);
    assert!(
        host_rows(db, "temps serve").await.is_empty(),
        "a change that never happened must not be recorded"
    );

    let txn = db.begin().await.unwrap();
    insert_settings(&txn).await;
    insert(&txn, &settings_audit()).await.report();
    txn.commit().await.unwrap();
    assert!(settings_exist(db).await);
    let rows = host_rows(db, "temps serve").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "SETTINGS_UPDATED");
}

#[tokio::test]
async fn a_missing_audit_table_does_not_stop_the_change() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.db.as_ref();
    settings::Entity::delete_by_id(1).exec(db).await.unwrap();
    drop_audit_table(db).await;

    let txn = db.begin().await.unwrap();
    insert_settings(&txn).await;
    let audited = insert(&txn, &settings_audit()).await;
    let warning = audited.warning().expect("the operator is told");
    assert!(warning.contains("SETTINGS_UPDATED"), "{warning}");
    assert!(
        warning.contains("missing from the audit log"),
        "the warning says what is missing: {warning}"
    );
    txn.commit()
        .await
        .expect("the failed insert must not abort the caller's transaction");
    assert!(settings_exist(db).await);

    // The path for a change a service has already committed.
    record(db, &settings_audit()).await;
}

#[test]
fn changed_settings_names_only_what_differs() {
    let before = serde_json::json!({ "a": 1, "b": { "x": 1 }, "gone": true });
    let after = serde_json::json!({ "b": { "x": 2 }, "a": 1, "new": "secret-value" });
    assert_eq!(changed_settings(&before, &after), ["b", "gone", "new"]);
    assert!(changed_settings(&after, &after).is_empty());
}

#[test]
fn a_status_or_change_selects_the_recorded_operation() {
    let domain = |change| {
        DomainAudit {
            actor: SETUP,
            change,
            domain: "*.example.com".to_string(),
        }
        .operation_type()
    };
    assert_eq!(domain(DomainChange::Created), "DOMAIN_CREATED");
    assert_eq!(domain(DomainChange::OrderCreated), "DOMAIN_ORDER_CREATED");
    assert_eq!(
        domain(DomainChange::OrderCancelled),
        "DOMAIN_ORDER_CANCELLED"
    );
    assert_eq!(
        domain(DomainChange::OrderFinalized),
        "DOMAIN_ORDER_FINALIZED"
    );
    assert_eq!(domain(DomainChange::Provisioned), "DOMAIN_PROVISIONED");

    let restore = ServiceRestoreAudit {
        actor: BACKUP_RESTORE_SERVICE,
        status: RestoreStatus::Failed,
        source_service_id: 7,
        source_service_name: "orders-db".to_string(),
        service_type: "postgres".to_string(),
        source_backup_id: 12,
    };
    assert_eq!(restore.operation_type(), "EXTERNAL_SERVICE_RESTORE_RUN");
    let data: serde_json::Value =
        serde_json::from_str(&AuditOperation::serialize(&restore).unwrap()).unwrap();
    assert_eq!(data["status"], "failed");
    assert_eq!(data["actor"]["command"], "temps backup restore-service");
}

/// Whatever holds the audit table must not hold up a recovery command, and
/// the shorter wait must not leak into the rest of the caller's transaction.
#[tokio::test]
async fn a_locked_audit_table_delays_the_change_only_briefly() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.db.as_ref();
    settings::Entity::delete_by_id(1).exec(db).await.unwrap();
    let callers_timeout = |txn: sea_orm::DatabaseTransaction| async move {
        let row = txn
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT current_setting('lock_timeout') AS value",
            ))
            .await
            .unwrap()
            .unwrap();
        (txn, row.try_get::<String>("", "value").unwrap())
    };

    let txn = db.begin().await.unwrap();
    txn.execute_unprepared("SET LOCAL lock_timeout = '42s'")
        .await
        .unwrap();
    insert(&txn, &settings_audit()).await.report();
    let (txn, timeout) = callers_timeout(txn).await;
    assert_eq!(timeout, "42s");
    txn.rollback().await.unwrap();

    let holder = db.begin().await.unwrap();
    holder
        .execute_unprepared("LOCK TABLE audit_logs IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let txn = db.begin().await.unwrap();
    insert_settings(&txn).await;
    let audited = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        insert(&txn, &settings_audit()),
    )
    .await
    .expect("the insert gives up on its own");
    let warning = audited.warning().expect("the operator is told");
    assert!(warning.contains("lock timeout"), "{warning}");
    txn.commit().await.unwrap();
    holder.rollback().await.unwrap();
    assert!(settings_exist(db).await);
}
