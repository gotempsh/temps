// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use sea_orm::EntityTrait;
use std::sync::Arc;
use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;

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

async fn from(
    database: &TestDatabase,
    application_name: &str,
) -> (sea_orm::DatabaseConnection, i32) {
    let connection = sea_orm::Database::connect(
        sea_orm::ConnectOptions::new(&database.database_url)
            .max_connections(1)
            .to_owned(),
    )
    .await
    .expect("a connection");
    connection
        .execute_unprepared(&format!("SET application_name = '{application_name}'"))
        .await
        .expect("it is named");
    let pid = connection
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "pid")
        .unwrap();
    (connection, pid)
}

/// An older release leaves its connections unnamed; this one names every kind it
/// opens.
#[tokio::test]
async fn a_connection_another_release_opened_is_found() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let (_old, old) = from(&database, "").await;
    let (_dashboard, dashboard) = from(&database, "grafana").await;
    let (_psql, psql) = from(&database, "psql").await;
    let url = &database.database_url;
    let pooled = temps_database::connect_pooled(url).await.expect("a pool");
    let plain = sea_orm::Database::connect(temps_database::connect_options(url))
        .await
        .expect("a connection");
    let named_by_operator = sea_orm::Database::connect(temps_database::connect_options(format!(
        "{url}{}application_name=blue",
        if url.contains('?') { "&" } else { "?" }
    )))
    .await
    .expect("a connection");
    let mut listener = temps_database::connect_listener(url)
        .await
        .expect("a listener");
    listener.listen("stored_secrets_start_test").await.unwrap();

    let mut ours = Vec::new();
    for connection in [&pooled, &plain, &named_by_operator] {
        let row = connection
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT pg_backend_pid() AS pid, current_setting('application_name') AS name",
            ))
            .await
            .unwrap()
            .unwrap();
        ours.push(row.try_get::<i32>("", "pid").unwrap());
        let name = row.try_get::<String>("", "name").unwrap();
        assert!(name.starts_with(APPLICATION_NAME), "{name}");
    }
    // Other tests may use the same database.
    let others = other_connections(db.as_ref()).await.unwrap();
    let pids: Vec<i32> = others.iter().map(|connection| connection.pid).collect();
    assert!(
        pids.contains(&old) && pids.contains(&dashboard),
        "{others:?}"
    );
    assert!(!pids.contains(&psql), "{others:?}");
    assert!(ours.iter().all(|pid| !pids.contains(pid)), "{others:?}");
    let listening = db
        .query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT application_name AS name FROM pg_stat_activity \
             WHERE query ILIKE 'LISTEN \"stored_secrets_start_test\"'",
        ))
        .await
        .unwrap();
    assert!(!listening.is_empty());
    for row in listening {
        let name = row.try_get::<String>("", "name").unwrap();
        assert!(name.starts_with(APPLICATION_NAME), "{name}");
    }
}

#[tokio::test]
async fn nothing_is_stored_until_everything_holds_or_is_accepted() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let encryption = Arc::new(EncryptionService::new(&"a".repeat(64)).unwrap());
    let provider = Arc::new(encryption.local_key_provider());
    let keys = DataKeys::new(db.clone(), encryption.clone(), provider);
    let salt = encryption.encrypt_string("salt").unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO analytics_identity_salts (day, salt) \
             VALUES ('2026-01-01', '{salt}')"
        ))
        .await
        .unwrap();
    // A salt alone does not show that this is the right key.
    let ca = encryption.encrypt_string("ca").unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, \
             '{{\"multi_node\":{{\"cluster_ca_key_encrypted\":\"{ca}\"}}}}', now(), now()) \
             ON CONFLICT (id) DO UPDATE SET data = excluded.data"
        ))
        .await
        .unwrap();
    let start = |request| {
        keys.start_checked(request, None, Duration::from_secs(600), |started, _| {
            Box::pin(async move { Ok(started) })
        })
    };
    let refused = |result: Result<Option<Started>, StartError>| match result {
        Err(error) => error,
        Ok(started) => panic!("it is refused: {started:?}"),
    };
    let (_old, _) = from(&database, "").await;
    let mut request = StartRequest::default();

    assert!(matches!(
        refused(start(request).await),
        StartError::BackupNotConfirmed
    ));
    request.backup_taken = true;
    assert!(matches!(
        refused(start(request).await),
        StartError::DataKey(DataKeyError::InstallationKeyNotRecorded { .. })
    ));
    keys.ensure_derivation_key().await.unwrap();
    database
        .execute_sql(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-02', 'broken')",
        )
        .await
        .unwrap();
    let error = refused(start(request).await);
    assert!(
        matches!(error, StartError::OtherConnections { .. }),
        "{error}"
    );
    request.accept_other_connections = true;
    // The check of another test may be running.
    let error = loop {
        match refused(start(request).await) {
            StartError::Check(StoredValuesCheckError::Running) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            error => break error,
        }
    };
    assert!(
        error.to_string().starts_with(
            "1 stored values open with no key of this server: \
             analytics_identity_salts.salt (row 2026-01-02)."
        ),
        "{error}"
    );
    assert_eq!(keys.sealing_from().await.unwrap(), None);

    // A table of a program that did not register it.
    let sealed = encryption.encrypt_string("of another program").unwrap();
    for statement in [
        "CREATE TABLE outside_unlisted (id integer PRIMARY KEY, value text)".to_string(),
        format!("INSERT INTO outside_unlisted VALUES (1, '{sealed}')"),
    ] {
        database.execute_sql(&statement).await.unwrap();
    }
    request.accept_unreadable = true;
    let error = loop {
        match refused(start(request).await) {
            StartError::Check(StoredValuesCheckError::Running) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            error => break error,
        }
    };
    assert!(
        error.to_string().contains("again: outside_unlisted.value."),
        "{error}"
    );
    assert_eq!(keys.sealing_from().await.unwrap(), None);
    request.accept_unregistered = true;
    // Without its audit entry there is no start.
    let error = loop {
        let unrecorded = keys
            .start_checked(request, None, Duration::from_secs(600), |_, _| {
                Box::pin(async {
                    let source = std::io::Error::other("the disk is full");
                    Err::<(), _>(temps_core::AuditError::write("DATA_KEYS_STARTED", source))
                })
            })
            .await;
        match unrecorded {
            Err(StartError::Check(StoredValuesCheckError::Running)) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => break error,
            Ok(_) => panic!("it is not started"),
        }
    };
    assert!(matches!(error, StartError::Audit(_)), "{error}");
    assert_eq!(keys.sealing_from().await.unwrap(), None);
    let stored = temps_entities::encryption_data_keys::Entity::find()
        .all(db.as_ref())
        .await
        .unwrap();
    assert_eq!(stored.len(), 1, "only the derivation key");
    let started = loop {
        match start(request).await {
            Err(StartError::Check(StoredValuesCheckError::Running)) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            started => break started.expect("it starts").expect("it is new"),
        }
    };
    assert!(!started.accepted_connections.is_empty());
    assert_eq!(
        Some(started.sealing_from),
        keys.sealing_from().await.unwrap()
    );
    assert_eq!(started.backup, None);
    assert_eq!(started.accepted_unreadable[0].row_ids, ["2026-01-02"]);
    assert_eq!(started.accepted_unregistered, ["outside_unlisted.value"]);
    // Asking again needs nothing and changes nothing.
    assert_eq!(start(StartRequest::default()).await.unwrap(), None);
}
