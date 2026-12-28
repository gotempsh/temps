// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A text somebody entered can look like one of our values. In every registered
//! column, sealed or as it is, it does not keep data keys from starting, is never
//! called unreadable, is not deleted, and stays the same text.

use super::tests::{migrated, rested, service, sql, work};
use super::*;
use std::sync::Arc;

use crate::data_keys::start::StartRequest;
use crate::data_keys::{DataKeys, Unopened};
use crate::stored_values_check::{StoredValuesCheck, StoredValuesCheckError};
use crate::unreadable_values::{leftover, DecideError, Decision};
use temps_core::stored_encryption::ENCRYPTED_COLUMNS;

/// 40 bytes in base64, as long as a short sealed value.
const BODY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJw==";

/// What somebody could enter, from a start that looks like ours to the whole form,
/// with a key there is not.
fn texts() -> Vec<String> {
    vec![
        "tk1:".into(),
        "tk1:x:note".into(),
        "tk1:p1:my own secret".into(),
        "tk1:a:b:c".into(),
        "pk1:abc".into(),
        "pk1:22222222-2222-4222-8222-222222222222:abc".into(),
        format!("tk1:zz9:{BODY}"),
        format!("tk1:zz9:webhooks.secret:{BODY}"),
        BODY.into(),
    ]
}

/// The markers in front of our values, alone and with what looks like one.
fn marked_texts() -> Vec<String> {
    [
        "enc:v1:",
        "temps-encrypted-v1:",
        "temps-encrypted-agent-config-v1:",
    ]
    .into_iter()
    .flat_map(|marker| ["", "mine", BODY, "tk1:x:note"].map(|rest| format!("{marker}{rest}")))
    .chain([format!("temps-encrypted-v1:tk1:zz9:{BODY}")])
    .collect()
}

/// One value in one row.
struct Typed {
    column: &'static EncryptedColumn,
    field: Option<&'static JsonField>,
    row: String,
    text: String,
    /// It is stored as it was entered.
    plain: bool,
}

fn form(column: &EncryptedColumn, field: Option<&JsonField>) -> Form {
    match (column.placement, field) {
        (Placement::Whole(form), _) => form,
        (Placement::Json(_), Some(field)) => field.form,
        (Placement::Json(_) | Placement::WhenTrue(_), _) => Form::Sealed,
    }
}

/// Whether the column holds a text as it is, or did in an earlier release.
fn can_be_plain(column: &EncryptedColumn, field: Option<&JsonField>, text: &str) -> bool {
    match form(column, field) {
        Form::SealedOrPlain => true,
        Form::Marked(marker) => !text.starts_with(marker),
        Form::Sealed => matches!(column.placement, Placement::WhenTrue(_)),
    }
}

/// The tables with these columns, without anything else a row needs.
async fn loosened(db: &impl ConnectionTrait) {
    let mut tables: Vec<&str> = ENCRYPTED_COLUMNS
        .iter()
        .filter(|column| column.binding == Binding::KeyOnly)
        .map(|column| column.table)
        .collect();
    tables.dedup();
    for table in tables {
        let key = primary_key(db, table).await.unwrap();
        let names: Vec<String> = key.iter().map(|column| quoted(&column.name)).collect();
        sql(
            db,
            &format!(
                "CREATE TABLE loosened AS SELECT * FROM {table} WITH NO DATA; \
                 DROP TABLE {table} CASCADE; \
                 ALTER TABLE loosened RENAME TO {table}; \
                 ALTER TABLE {table} ADD PRIMARY KEY ({})",
                names.join(", ")
            ),
        )
        .await;
    }
}

struct Typing {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    typed: Vec<Typed>,
}

impl Typing {
    fn sealed(&self, column: &EncryptedColumn, field: Option<&JsonField>, text: &str) -> String {
        let place = column.place(field).unwrap();
        let sealed = self.encryption.encrypt_string_in(&place, text).unwrap();
        match form(column, field) {
            Form::Marked(marker) => format!("{marker}{sealed}"),
            Form::Sealed | Form::SealedOrPlain => sealed,
        }
    }

    /// Store each of `texts` in every column, sealed, and as it is where that can be.
    async fn store(&mut self, texts: &[String]) {
        for column in ENCRYPTED_COLUMNS
            .iter()
            .filter(|column| column.binding == Binding::KeyOnly)
        {
            let key = primary_key(self.db.as_ref(), column.table).await.unwrap();
            let fields: Vec<Option<&'static JsonField>> = match column.placement {
                Placement::Json(fields) => fields.iter().map(Some).collect(),
                Placement::Whole(_) | Placement::WhenTrue(_) => vec![None],
            };
            for field in fields {
                for text in texts {
                    self.insert(column, field, &key, text, false).await;
                    if can_be_plain(column, field, text) {
                        self.insert(column, field, &key, text, true).await;
                    }
                }
            }
        }
    }

    async fn insert(
        &mut self,
        column: &'static EncryptedColumn,
        field: Option<&'static JsonField>,
        key: &[KeyColumn],
        text: &str,
        plain: bool,
    ) {
        let n = self.typed.len() + 1;
        let value = if plain {
            text.to_string()
        } else {
            self.sealed(column, field, text)
        };
        let value = match field {
            None => value,
            Some(field) => field
                .path
                .iter()
                .rev()
                .fold(serde_json::json!(value), |inner, name| {
                    let name = if *name == ANY_KEY { "NAME" } else { name };
                    serde_json::json!({ name: inner })
                })
                .to_string(),
        };
        let mut names: Vec<String> = key.iter().map(|part| quoted(&part.name)).collect();
        let mut values: Vec<String> = key
            .iter()
            .map(|part| match part.data_type.as_str() {
                "uuid" => format!("md5('{n}')::uuid"),
                "date" => format!("DATE '2020-01-01' - {n}"),
                "integer" | "bigint" => n.to_string(),
                other => format!("'{n}'::{other}"),
            })
            .collect();
        let mut add = |name: &str, value: String| {
            names.push(quoted(name));
            values.push(value);
        };
        add(column.column, format!("'{value}'"));
        if let Placement::WhenTrue(flag) = column.placement {
            add(flag, (!plain).to_string());
        }
        // Everything the clean-up may delete, if it is unreadable.
        match leftover(column).map(|rule| rule.what) {
            Some("of deleted projects") => add("project_id", "-1".into()),
            Some("of sign-ins that have expired") => {
                add("expires_at", "now() - interval '1 day'".into());
            }
            Some("of past days") | None => {}
            Some(other) => panic!("make a leftover {other}"),
        }
        let key: Vec<String> = key
            .iter()
            .map(|part| format!("{}::text", quoted(&part.name)))
            .collect();
        let row = self
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO {} ({}) VALUES ({}) RETURNING concat_ws(',', {}) AS id",
                    column.table,
                    names.join(", "),
                    values.join(", "),
                    key.join(", ")
                ),
            ))
            .await
            .unwrap_or_else(|error| panic!("{}.{} {text}: {error}", column.table, column.column))
            .unwrap();
        self.typed.push(Typed {
            column,
            field,
            row: row.try_get("", "id").unwrap(),
            text: text.to_string(),
            plain,
        });
    }

    /// Every text is there and the same, and sealed or not as it was.
    async fn every_text_is_the_same(&self) {
        let mut stored = BTreeMap::new();
        for column in ENCRYPTED_COLUMNS {
            let key = primary_key(self.db.as_ref(), column.table).await.unwrap();
            let key: Vec<String> = key
                .iter()
                .map(|part| format!("{}::text", quoted(&part.name)))
                .collect();
            let rows = self
                .db
                .query_all(Statement::from_string(
                    DatabaseBackend::Postgres,
                    format!(
                        "SELECT concat_ws(',', {}) AS id, {value}::text AS value FROM {} \
                         WHERE {value} IS NOT NULL",
                        key.join(", "),
                        column.table,
                        value = quoted(column.column),
                    ),
                ))
                .await
                .unwrap();
            for row in rows {
                let id: String = row.try_get("", "id").unwrap();
                let value: String = row.try_get("", "value").unwrap();
                stored.insert((column.table, column.column, id), value);
            }
        }
        for typed in &self.typed {
            let Typed { column, field, .. } = typed;
            let name = format!("{}.{} {:?}", column.table, column.column, typed.text);
            let value = stored
                .get(&(column.table, column.column, typed.row.clone()))
                .unwrap_or_else(|| panic!("{name} is gone"));
            let value = match field {
                None => value.clone(),
                Some(field) => {
                    let mut document: serde_json::Value = serde_json::from_str(value).unwrap();
                    for part in field.path {
                        let part = if *part == ANY_KEY { "NAME" } else { part };
                        document = document[part].take();
                    }
                    document.as_str().unwrap().to_string()
                }
            };
            if typed.plain {
                assert_eq!(value, typed.text, "{name}");
                continue;
            }
            let sealed = match form(column, *field) {
                Form::Marked(marker) => value.strip_prefix(marker).unwrap(),
                Form::Sealed | Form::SealedOrPlain => value.as_str(),
            };
            let place = column.place(*field).unwrap();
            let opened = self
                .encryption
                .decrypt_in(&place, sealed)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(*opened, *typed.text.as_bytes(), "{name}");
        }
    }

    /// No value is unreadable, and there is nothing to accept or to delete.
    async fn nothing_is_unreadable(&self, keys: &DataKeys) -> StoredValuesCheck {
        let check = loop {
            match keys.check_stored_values().await {
                Err(StoredValuesCheckError::Running) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                check => break check.unwrap(),
            }
        };
        assert_eq!(check.unreadable, []);
        assert_eq!(check.unregistered, Vec::<String>::new());
        for column in ENCRYPTED_COLUMNS {
            for decision in [Decision::Delete, Decision::Accept] {
                let decided = keys
                    .decide_unreadable(column.table, column.column, decision, 1, |_, _| {
                        Box::pin(async { Ok(()) })
                    })
                    .await;
                assert!(
                    matches!(
                        decided,
                        Err(DecideError::Nothing { .. } | DecideError::NotDeletable { .. })
                    ),
                    "{}.{}: {decided:?}",
                    column.table,
                    column.column
                );
            }
        }
        self.every_text_is_the_same().await;
        check
    }
}

#[tokio::test]
async fn a_text_that_looks_like_a_sealed_value_stays_what_it_is_in_every_column() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    loosened(db.as_ref()).await;
    let encryption = service();
    let provider = Arc::new(encryption.local_key_provider());
    let keys = DataKeys::new(db.clone(), encryption.clone(), provider);
    let mut typing = Typing {
        db: db.clone(),
        encryption: encryption.clone(),
        typed: Vec::new(),
    };
    // From before data keys. The key is known to be the right one all the same.
    let mut all = vec!["an ordinary secret".to_string()];
    all.extend(texts());
    typing.store(&all).await;
    sql(
        db.as_ref(),
        "INSERT INTO projects (id, is_deleted) VALUES (-1, true)",
    )
    .await;
    keys.ensure_derivation_key().await.unwrap();
    keys.key_in_doubt()
        .await
        .expect_err("the key is on record, and not in doubt");
    typing.store(&marked_texts()).await;
    typing.nothing_is_unreadable(&keys).await;

    // Nothing has to be accepted for data keys to start.
    let request = StartRequest {
        backup_taken: true,
        accept_other_connections: true,
        ..StartRequest::default()
    };
    let started = loop {
        let started = keys
            .start_checked(request, None, Duration::ZERO, |started, _| {
                Box::pin(async move { Ok(started) })
            })
            .await;
        match started {
            Err(crate::data_keys::start::StartError::Check(StoredValuesCheckError::Running)) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            started => break started.unwrap().expect("it starts"),
        }
    };
    assert_eq!(started.accepted_unreadable, []);
    keys.open(Unopened::Refuse).await.unwrap();
    // What is saved from now on, under the eyes of the database.
    let mut all = texts();
    all.extend(marked_texts());
    typing.store(&all).await;

    assert_eq!(work(&db, &encryption, 5_000).await, Step::PassEnded);
    rested(db.as_ref()).await;
    assert_eq!(work(&db, &encryption, 5_000).await, Step::Finished);
    let state = progress(db.as_ref()).await.unwrap().unwrap();
    assert!(state.unreadable.is_empty(), "{:?}", state.unreadable);
    assert!(state.unregistered.is_empty(), "{:?}", state.unregistered);
    let check = typing.nothing_is_unreadable(&keys).await;
    assert_eq!(check.old_format, []);
    assert_eq!(check.accepted, 0);
}
