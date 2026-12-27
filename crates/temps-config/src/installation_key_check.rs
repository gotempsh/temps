// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether this server's encryption key is the one the stored secrets were
//! encrypted with.
//!
//! A server also starts with the wrong `encryption_key` file: its secrets just
//! do not open. Such a key must not be recorded as the installation's own
//! ([`crate::data_keys::DataKeys::ensure_derivation_key`]), or the server would
//! refuse the right file once somebody puts it back.

use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement, Value};
use temps_core::stored_encryption::{
    Binding, EncryptedColumn, Form, Placement, ANY_KEY, ENCRYPTED_COLUMNS,
};
use temps_core::EncryptionService;

/// How many rows of a column are tried. One secret that opens is enough, so
/// only a server with the wrong key looks at more than a few.
const ROWS_TRIED: u64 = 100;

/// Temps replaces these every day on its own, so a server that ran with the
/// wrong key has one that opens. They count only when nothing contradicts them.
const REPLACED_DAILY: &str = "analytics_identity_salts";

/// Enough columns to recognise what does not open.
const NAMED_COLUMNS: usize = 5;

/// What the stored secrets say about an encryption key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEvidence {
    /// There are none yet.
    NothingStored,
    /// It opens at least one that shows it.
    Opens,
    /// It opens none. `columns` has some of those it was tried on.
    OpensNone { columns: Vec<String> },
    /// All there are open only together with something their owner knows, so
    /// they say nothing about the key.
    CannotTell,
}

/// Try `encryption`'s key on the stored secrets until one opens.
pub async fn try_installation_key(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<KeyEvidence, DbErr> {
    let mut columns = Vec::new();
    let mut has_bound = false;
    let mut opens_daily = false;
    for column in ENCRYPTED_COLUMNS {
        let limit = match column.binding {
            Binding::KeyOnly => ROWS_TRIED,
            Binding::Row(_) => 1,
        };
        let mut does_not_open = false;
        for row in db.query_all(rows_with_secrets(column, limit)).await? {
            if matches!(column.binding, Binding::Row(_)) {
                has_bound = true;
                continue;
            }
            for (secret, form) in secrets_in(column, &row.try_get::<String>("", "stored")?) {
                if encryption.decrypt(&secret).is_ok() {
                    if column.table == REPLACED_DAILY {
                        opens_daily = true;
                        continue;
                    }
                    return Ok(KeyEvidence::Opens);
                }
                // One that may be plain says nothing when it does not open.
                does_not_open |= form != Form::SealedOrPlain;
            }
        }
        if does_not_open && columns.len() < NAMED_COLUMNS {
            columns.push(format!("{}.{}", column.table, column.column));
        }
    }
    Ok(if !columns.is_empty() {
        KeyEvidence::OpensNone { columns }
    } else if opens_daily {
        KeyEvidence::Opens
    } else if has_bound {
        KeyEvidence::CannotTell
    } else {
        KeyEvidence::NothingStored
    })
}

/// Rows whose `column` can hold a secret. Which value in a document is one is
/// decided by [`secrets_in`].
fn rows_with_secrets(column: &EncryptedColumn, limit: u64) -> Statement {
    let name = quoted(column.column);
    let mut values: Vec<Value> = Vec::new();
    let whole = |form: Form, values: &mut Vec<Value>| match form {
        Form::Marked(marker) => {
            values.push(marker.into());
            format!("starts_with({name}, ${})", values.len())
        }
        Form::Sealed | Form::SealedOrPlain => format!("{name} <> ''"),
    };
    let condition = match column.placement {
        Placement::Whole(form) => whole(form, &mut values),
        Placement::WhenTrue(flag) => {
            format!("{} AND {}", quoted(flag), whole(Form::Sealed, &mut values))
        }
        Placement::Json(fields) => fields
            .iter()
            .filter_map(|field| match field.form {
                Form::Marked(marker) => Some(marker.to_string()),
                Form::Sealed | Form::SealedOrPlain => field
                    .path
                    .iter()
                    .rev()
                    .find(|key| **key != ANY_KEY)
                    .map(|key| format!("\"{key}\"")),
            })
            .map(|text| {
                values.push(text.into());
                format!("position(${} in {name}::text) > 0", values.len())
            })
            .collect::<Vec<_>>()
            .join(" OR "),
    };
    Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!(
            "SELECT {name}::text AS stored FROM {} WHERE {condition} LIMIT {limit}",
            quoted(column.table)
        ),
        values,
    )
}

/// The secrets in one stored value, without their markers.
fn secrets_in(column: &EncryptedColumn, stored: &str) -> Vec<(String, Form)> {
    match column.placement {
        Placement::Whole(form) => form
            .sealed_part(stored)
            .map(|secret| (secret.to_string(), form))
            .into_iter()
            .collect(),
        Placement::WhenTrue(_) => vec![(stored.to_string(), Form::Sealed)],
        Placement::Json(fields) => {
            let Ok(document) = serde_json::from_str(stored) else {
                return Vec::new();
            };
            fields
                .iter()
                .flat_map(|field| {
                    field
                        .sealed(&document)
                        .into_iter()
                        .map(|secret| (secret.to_string(), field.form))
                })
                .collect()
        }
    }
}

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_test_utils::TestDatabase;

    async fn migrated() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) =>
            {
                println!("Skipping: no database and no container runtime: {error:#}");
                None
            }
            Err(error) => panic!("could not migrate a test database: {error:#}"),
        }
    }

    #[tokio::test]
    async fn a_key_is_judged_by_the_secrets_it_opens() {
        let Some(database) = migrated().await else {
            return;
        };
        let db = database.connection_arc();
        let right = EncryptionService::new(&"a".repeat(64)).unwrap();
        let wrong = EncryptionService::new(&"b".repeat(64)).unwrap();
        let of = |evidence: Result<KeyEvidence, DbErr>| evidence.expect("the secrets are read");
        let opens_none = |columns: &[&str]| KeyEvidence::OpensNone {
            columns: columns.iter().map(ToString::to_string).collect(),
        };
        let nothing = of(try_installation_key(db.as_ref(), &right).await);
        assert_eq!(nothing, KeyEvidence::NothingStored);

        // A token that may be plain is not a secret that does not open.
        let stored = &database;
        let run = |sql: String| async move {
            stored.execute_sql(&sql).await.expect("it is stored");
        };
        run(
            "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, \
             webhook_secret, is_active, is_default, created_at, updated_at) \
             VALUES ('g', 'gitea', 'pat', '{\"token\":\"plain\"}', 'plain', true, false, \
             now(), now())"
                .to_string(),
        )
        .await;
        let plain = of(try_installation_key(db.as_ref(), &right).await);
        assert_eq!(plain, KeyEvidence::NothingStored);

        // All there is on an installation nobody has set up any further.
        run(format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{}')",
            right.encrypt_string("salt").unwrap()
        ))
        .await;
        let salt = "analytics_identity_salts.salt";
        assert_eq!(
            of(try_installation_key(db.as_ref(), &right).await),
            KeyEvidence::Opens
        );
        assert_eq!(
            of(try_installation_key(db.as_ref(), &wrong).await),
            opens_none(&[salt])
        );

        // The wrong key wrote today's, and it still opens nothing else.
        run(format!(
            "UPDATE analytics_identity_salts SET salt = '{}'",
            wrong.encrypt_string("salt").unwrap()
        ))
        .await;
        run(format!(
            "INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, \
             '{{\"multi_node\":{{\"cluster_ca_key_encrypted\":\"{}\"}}}}', now(), now()) \
             ON CONFLICT (id) DO UPDATE SET data = excluded.data",
            right.encrypt_string("ca").unwrap()
        ))
        .await;
        assert_eq!(
            of(try_installation_key(db.as_ref(), &wrong).await),
            opens_none(&["settings.data"])
        );
        assert_eq!(
            of(try_installation_key(db.as_ref(), &right).await),
            KeyEvidence::Opens
        );
    }

    /// Every query names a table and a column there are, and a type it can
    /// compare.
    #[tokio::test]
    async fn every_listed_column_can_be_looked_at() {
        let Some(database) = migrated().await else {
            return;
        };
        for column in ENCRYPTED_COLUMNS {
            database
                .connection_arc()
                .query_all(rows_with_secrets(column, 1))
                .await
                .unwrap_or_else(|error| panic!("{}.{}: {error}", column.table, column.column));
        }
    }
}
