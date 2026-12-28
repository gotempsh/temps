// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! While stored values are sealed again, the record of the installation key goes
//! away, or another key takes its place. The work stops before the next batch,
//! nothing changes, everything still opens, and it goes on after its last batch
//! once the key is on record again.

use super::tests::{
    before, every_login_opens, insert_login, keys, logins, migrated, rested, sealing, service, sql,
    work, Before,
};
use super::*;
use std::sync::Arc;

const OTHER_KEY: &str = "abcdefghabcdefghabcdefghabcdefgh";
const TABLES: [&str; 2] = ["encryption_data_keys", "encryption_data_key_wraps"];

/// How far the work is, to the row.
async fn places(db: &DatabaseConnection) -> Vec<(String, Option<String>, bool)> {
    encryption_progress::Entity::find()
        .order_by_asc(encryption_progress::Column::TableName)
        .order_by_asc(encryption_progress::Column::ColumnName)
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                format!("{}.{}", row.table_name, row.column_name),
                row.cursor,
                row.finished_at.is_some(),
            )
        })
        .collect()
}

async fn sealed_again(db: &DatabaseConnection) -> usize {
    logins(db)
        .await
        .iter()
        .filter(|(_, value)| value.starts_with(DATA_KEY_PREFIX))
        .count()
}

/// Work until some of the logins are sealed again and others are not.
async fn half_done(db: &DatabaseConnection, encryption: &EncryptionService, all: usize) {
    for _ in 0..500 {
        assert_eq!(step(db, encryption, 0).await.unwrap(), Step::Worked);
        let sealed = sealed_again(db).await;
        if sealed > 0 {
            assert!(sealed < all, "all at once");
            return;
        }
    }
    panic!("it never came to the logins");
}

/// Nothing moves, whoever tries and how often.
async fn rests(db: &DatabaseConnection, servers: &[&EncryptionService]) {
    let (values, place) = (logins(db).await, places(db).await);
    for _ in 0..3 {
        for encryption in servers {
            assert_eq!(step(db, encryption, 0).await.unwrap(), Step::NotStarted);
        }
    }
    assert_eq!(logins(db).await, values);
    assert_eq!(places(db).await, place);
}

/// The derivation key says which installation key is the right one.
async fn take_the_record_away(db: &DatabaseConnection) {
    for table in TABLES {
        sql(
            db,
            &format!("CREATE TABLE kept_{table} AS SELECT * FROM {table}"),
        )
        .await;
    }
    sql(
        db,
        "DELETE FROM encryption_data_keys WHERE purpose = 'derivation'",
    )
    .await;
}

async fn put_the_record_back(db: &DatabaseConnection) {
    sql(
        db,
        "DELETE FROM encryption_data_keys WHERE purpose = 'derivation'",
    )
    .await;
    for table in TABLES {
        sql(
            db,
            &format!("INSERT INTO {table} SELECT * FROM kept_{table} ON CONFLICT DO NOTHING"),
        )
        .await;
    }
}

async fn finishes(db: &DatabaseConnection, encryption: &EncryptionService, all: usize) {
    assert_eq!(work(db, encryption, 500).await, Step::PassEnded);
    rested(db).await;
    assert_eq!(work(db, encryption, 500).await, Step::Finished);
    assert_eq!(sealed_again(db).await, all);
    every_login_opens(db, encryption).await;
    let state = progress(db).await.unwrap().unwrap();
    assert!(state.unreadable.is_empty(), "{state:?}");
}

#[tokio::test]
async fn the_work_rests_while_the_key_is_unclear_and_goes_on_where_it_was() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 45).await;
    sealing(&db, &encryption).await;
    half_done(&db, &encryption, 45).await;
    let done = sealed_again(&db).await;

    take_the_record_away(&db).await;
    rests(&db, &[&encryption]).await;
    every_login_opens(db.as_ref(), &encryption).await;
    assert!(
        is_interrupted(db.as_ref()).await.unwrap(),
        "its log says so"
    );

    // A server with another key file starts meanwhile. It only notes the doubt.
    let foreign = Arc::new(EncryptionService::new(OTHER_KEY).unwrap());
    keys(&db, &foreign).ensure_derivation_key().await.unwrap();
    assert!(
        crate::installation_key_doubt::current(db.as_ref())
            .await
            .unwrap()
            .is_some(),
        "the key is in doubt"
    );
    rests(&db, &[&encryption, &foreign]).await;
    every_login_opens(db.as_ref(), &encryption).await;

    put_the_record_back(&db).await;
    assert_eq!(step(&db, &encryption, 0).await.unwrap(), Step::Worked);
    assert!(
        sealed_again(&db).await > done,
        "it goes on after the last batch"
    );
    finishes(&db, &encryption, 45).await;
}

/// The restart in between is one of the right server: it finds out by itself that
/// its key is the right one, because it opens what is not sealed again yet.
#[tokio::test]
async fn a_restart_with_the_right_key_goes_on_with_the_work() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 45).await;
    sealing(&db, &encryption).await;
    half_done(&db, &encryption, 45).await;
    take_the_record_away(&db).await;
    rests(&db, &[&encryption]).await;

    let restarted = service();
    let start = keys(&db, &restarted);
    start.ensure_derivation_key().await.unwrap();
    start
        .open(crate::data_keys::Unopened::Refuse)
        .await
        .expect("it starts");
    finishes(&db, &restarted, 45).await;
}

/// Another key is put on record while this server is in the middle of the work.
#[tokio::test]
async fn the_work_rests_while_another_key_is_on_record() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let Before { encryption, .. } = before(&db, 45).await;
    sealing(&db, &encryption).await;
    half_done(&db, &encryption, 45).await;
    take_the_record_away(&db).await;
    // What an earlier release does with any key.
    let foreign = Arc::new(EncryptionService::new(OTHER_KEY).unwrap());
    let own = crate::installation_key_doubt::own_key(&foreign);
    sql(
        db.as_ref(),
        &format!(
            "INSERT INTO encryption_data_keys (id, purpose, check_value) \
             VALUES ('another', 'derivation', 'x'); \
             INSERT INTO encryption_data_key_wraps (data_key_id, key_ref, wrapped_key, created_at) \
             VALUES ('another', '{own}', 'x', now())"
        ),
    )
    .await;
    rests(&db, &[&encryption, &foreign]).await;
    every_login_opens(db.as_ref(), &encryption).await;
    // A login somebody enters again meanwhile is not lost either.
    let entered = service().encrypt_string("secret of login 45").unwrap();
    insert_login(db.as_ref(), 45, &entered).await;

    put_the_record_back(&db).await;
    finishes(&db, &encryption, 46).await;
}
