// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::sync::Arc;

use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;

const SALTS: (&str, &str) = ("analytics_identity_salts", "salt");

async fn migrated() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            None
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    }
}

struct Installation {
    encryption: Arc<EncryptionService>,
    earlier: EncryptionService,
    keys: DataKeys,
    database: TestDatabase,
}

fn keys(database: &TestDatabase, encryption: &Arc<EncryptionService>) -> DataKeys {
    let provider = Arc::new(encryption.local_key_provider());
    DataKeys::new(database.connection_arc(), encryption.clone(), provider)
}

/// Salts of two past days and of today that an earlier key sealed, and one of a
/// past day that opens.
async fn installation() -> Option<Installation> {
    let database = migrated().await?;
    let encryption = Arc::new(EncryptionService::new(&"a".repeat(64)).unwrap());
    let earlier = EncryptionService::new(&"b".repeat(64)).unwrap();
    let keys = keys(&database, &encryption);
    keys.ensure_derivation_key().await.unwrap();
    let test = Installation {
        encryption,
        earlier,
        keys,
        database,
    };
    let lost = |text: &str| test.earlier.encrypt_string(text).unwrap();
    test.sql(&format!(
        "INSERT INTO analytics_identity_salts (day, salt) VALUES \
         ('2026-01-01', '{}'), ('2026-01-02', '{}'), ('2026-01-03', '{}'), \
         ((now() AT TIME ZONE 'UTC')::date, '{}')",
        lost("one"),
        lost("two"),
        test.encryption.encrypt_string("three").unwrap(),
        lost("today"),
    ))
    .await;
    Some(test)
}

impl Installation {
    async fn sql(&self, text: &str) {
        self.database
            .execute_sql(text)
            .await
            .unwrap_or_else(|error| panic!("{text}: {error}"));
    }

    async fn decide(
        &self,
        (table, column): (&str, &str),
        decision: Decision,
    ) -> Result<Decided, DecideError> {
        self.keys
            .decide_unreadable(table, column, decision, 1, |_, _| {
                Box::pin(async { Ok(()) })
            })
            .await
            .map(|(decided, ())| decided)
    }

    /// Unreadable and accepted rows, as the check reports them.
    async fn check(&self) -> (Vec<String>, i64) {
        loop {
            match self.keys.check_stored_values().await {
                Err(crate::stored_values_check::StoredValuesCheckError::Running) => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                check => {
                    let check = check.unwrap();
                    let rows = check.unreadable.into_iter().flat_map(|values| {
                        values
                            .row_ids
                            .into_iter()
                            .map(move |id| format!("{} {id}", values.table))
                    });
                    return (rows.collect(), check.accepted);
                }
            }
        }
    }

    async fn days(&self) -> Vec<String> {
        self.database
            .connection_arc()
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT CASE WHEN day = (now() AT TIME ZONE 'UTC')::date THEN 'today' \
                        ELSE day::text END AS day FROM analytics_identity_salts ORDER BY 1",
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get("", "day").unwrap())
            .collect()
    }
}

#[tokio::test]
async fn an_accepted_value_stays_and_another_in_its_place_counts_again() {
    let Some(test) = installation().await else {
        return;
    };
    assert_eq!(test.check().await.0.len(), 3);
    let decided = test.decide(SALTS, Decision::Accept).await.unwrap();
    assert_eq!((decided.values.rows, decided.left), (3, 0));
    assert_eq!(test.check().await, (Vec::new(), 3));
    assert_eq!(test.days().await.len(), 4);
    assert!(matches!(
        test.decide(SALTS, Decision::Accept).await,
        Err(DecideError::Nothing { .. })
    ));

    test.sql(&format!(
        "UPDATE analytics_identity_salts SET salt = '{}' WHERE day = '2026-01-02'",
        test.earlier.encrypt_string("another").unwrap()
    ))
    .await;
    assert_eq!(
        test.check().await,
        (vec!["analytics_identity_salts 2026-01-02".to_string()], 2)
    );
    let decided = test.decide(SALTS, Decision::Accept).await.unwrap();
    assert_eq!(decided.values.row_ids, ["2026-01-02"]);
    assert_eq!(test.check().await, (Vec::new(), 3));
}

#[tokio::test]
async fn only_leftovers_that_open_with_no_key_are_deleted() {
    let Some(test) = installation().await else {
        return;
    };
    let decided = test.decide(SALTS, Decision::Delete).await.unwrap();
    assert_eq!(decided.values.row_ids, ["2026-01-01", "2026-01-02"]);
    // Today's is in use, whatever it holds.
    assert_eq!(decided.left, 1);
    assert_eq!(test.days().await, ["2026-01-03", "today"]);
    assert!(matches!(
        test.decide(SALTS, Decision::Delete).await,
        Err(DecideError::Nothing { .. })
    ));

    for (place, expected) in [
        // Something may still need them.
        (("deployment_jobs", "job_config"), "cannot be deleted"),
        (("settings", "id"), "is not a column"),
        (("users; DROP TABLE users", "x"), "is not a column"),
    ] {
        let error = test.decide(place, Decision::Delete).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

/// The project of one is deleted; the other one has the same names and the same
/// kind of lost value, and is in use.
#[tokio::test]
async fn a_project_in_use_keeps_its_lost_values() {
    let Some(test) = installation().await else {
        return;
    };
    for statement in [
        "DROP TABLE secrets CASCADE",
        "CREATE TABLE secrets (id integer PRIMARY KEY, project_id integer NOT NULL, \
                               key text NOT NULL, value text NOT NULL)",
        "DROP TABLE projects CASCADE",
        "CREATE TABLE projects (id integer PRIMARY KEY, is_deleted boolean NOT NULL)",
        "INSERT INTO projects VALUES (1, true), (2, false)",
    ] {
        test.sql(statement).await;
    }
    let lost = test.earlier.encrypt_string("lost").unwrap();
    let good = test.encryption.encrypt_string("good").unwrap();
    test.sql(&format!(
        "INSERT INTO secrets VALUES (10, 1, 'TOKEN', '{lost}'), (11, 1, 'OTHER', '{good}'), \
         (20, 2, 'TOKEN', '{lost}')"
    ))
    .await;
    let decided = test
        .decide(("secrets", "value"), Decision::Delete)
        .await
        .unwrap();
    assert_eq!(
        (decided.values.row_ids, decided.left),
        (vec!["10".into()], 1)
    );
    let left = test
        .database
        .connection_arc()
        .query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT id FROM secrets ORDER BY id",
        ))
        .await
        .unwrap();
    let left: Vec<i32> = left
        .iter()
        .map(|row| row.try_get("", "id").unwrap())
        .collect();
    assert_eq!(left, [11, 20]);
}

/// With another key file everything looks lost.
#[tokio::test]
async fn a_server_with_the_wrong_keys_decides_nothing() {
    let Some(test) = installation().await else {
        return;
    };
    let wrong = Arc::new(EncryptionService::new(&"c".repeat(64)).unwrap());
    let keys = keys(&test.database, &wrong);
    for decision in [Decision::Accept, Decision::Delete] {
        let refused = keys
            .decide_unreadable(SALTS.0, SALTS.1, decision, 1, |_, _| {
                Box::pin(async { Ok(()) })
            })
            .await;
        assert!(
            matches!(
                refused,
                Err(DecideError::DataKey(_) | DecideError::MissingKeys)
            ),
            "{refused:?}"
        );
    }
    assert_eq!(test.days().await.len(), 4);
    assert_eq!(test.check().await.1, 0);
}

#[tokio::test]
async fn without_its_audit_entry_nothing_is_decided() {
    let Some(test) = installation().await else {
        return;
    };
    for decision in [Decision::Accept, Decision::Delete] {
        let refused = test
            .keys
            .decide_unreadable(SALTS.0, SALTS.1, decision, 1, |_, _| {
                Box::pin(async {
                    let source = std::io::Error::other("the disk is full");
                    Err::<(), _>(temps_core::AuditError::write("UNREADABLE", source))
                })
            })
            .await;
        assert!(matches!(refused, Err(DecideError::Audit(_))));
    }
    assert_eq!(test.days().await.len(), 4);
    assert_eq!(test.check().await.1, 0);
}

/// Every condition fits the real schema.
#[tokio::test]
async fn every_leftover_rule_is_valid_sql() {
    let Some(database) = migrated().await else {
        return;
    };
    let mut rules = 0;
    for column in columns() {
        let Some(rule) = leftover(column) else {
            continue;
        };
        rules += 1;
        database
            .execute_sql(&format!(
                "DELETE FROM {} WHERE {}",
                column.table, rule.condition
            ))
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", column.table));
    }
    assert_eq!(rules, 7);
}
