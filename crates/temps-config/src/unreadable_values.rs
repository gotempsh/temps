// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a person decides about values that open with no key.
//!
//! An installation in use for long has a few: it once ran with another key, and
//! what that one sealed stayed behind in rows nobody reads any more. They keep the
//! work of [`crate::reencryption`] from ever being finished, so somebody has to be
//! able to say that they are lost:
//!
//! - **accept**: the value stays as it is and does not count any more. It is
//!   remembered by its row and a digest of its text, so another value in the same
//!   place is looked at anew;
//! - **delete**: the row goes, where it is certain that nothing uses it
//!   ([`leftover`]).
//!
//! With the wrong key file every value is unreadable. So neither is possible unless
//! this process has the installation's own keys, and each value is tried once more
//! in the transaction that decides about it.

use std::collections::{BTreeMap, BTreeSet};

use futures::future::BoxFuture;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement, TransactionTrait,
};
use sha2::{Digest, Sha256};
use temps_core::stored_encryption::{columns, EncryptedColumn};

use crate::data_keys::{DataKeyError, DataKeys};
use crate::reencryption::{parameters, primary_key, quoted, UnreadableValues, ROWS_NAMED};
use crate::stored_values_check::{unreadable_rows, UnreadableRow};

/// Rows decided about in one transaction. Asking again goes on with the rest.
const AT_ONCE: usize = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Accept,
    Delete,
}

/// Which rows with a value in this column nothing uses, as an SQL condition over
/// the row, and in words. `None` where a value may still be missed: old
/// deployments, for one, need theirs to leave it out of what is shown of their
/// logs, and fail safe while it does not open.
pub fn leftover(column: &EncryptedColumn) -> Option<Leftover> {
    /// The project was deleted, and its rows were not.
    macro_rules! of_deleted_project {
        ($table:literal) => {
            Leftover {
                condition: concat!(
                    "EXISTS (SELECT 1 FROM projects p WHERE p.id = ",
                    $table,
                    ".project_id AND p.is_deleted)"
                ),
                what: "of deleted projects",
            }
        };
    }
    Some(match (column.table, column.column) {
        ("cli_login_sessions", "api_key_plaintext") => Leftover {
            condition: "cli_login_sessions.expires_at < now()",
            what: "of sign-ins that have expired",
        },
        // Only today's is used, and the days are those of UTC.
        ("analytics_identity_salts", "salt") => Leftover {
            condition: "analytics_identity_salts.day < (now() AT TIME ZONE 'UTC')::date",
            what: "of past days",
        },
        ("env_vars", "value") => of_deleted_project!("env_vars"),
        ("secrets", "value") => of_deleted_project!("secrets"),
        ("agent_secrets", "encrypted_value") => of_deleted_project!("agent_secrets"),
        ("deployment_tokens", "encrypted_token") => of_deleted_project!("deployment_tokens"),
        ("webhooks", "secret") => of_deleted_project!("webhooks"),
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leftover {
    pub condition: &'static str,
    /// Completes "the ones …".
    pub what: &'static str,
}

/// What was done, for the audit log and the administrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub values: UnreadableValues,
    /// Unreadable values in the column that are left: with [`Decision::Delete`], the
    /// ones something may still use.
    pub left: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum DecideError {
    #[error("{table}.{column} is not a column Temps keeps encrypted values in")]
    UnknownColumn { table: String, column: String },
    #[error(
        "values in {table}.{column} cannot be deleted, because something may still use their \
         rows. Enter them again where they are used, or accept them"
    )]
    NotDeletable { table: String, column: String },
    #[error("no value in {table}.{column} {what}")]
    Nothing {
        table: String,
        column: String,
        what: &'static str,
    },
    #[error(
        "this server does not have every key of this installation, so what it cannot read may be \
         in order"
    )]
    MissingKeys,
    #[error(transparent)]
    DataKey(#[from] DataKeyError),
    #[error("database error while deciding about {table}.{column}: {source}")]
    Database {
        table: String,
        column: String,
        source: DbErr,
    },
    #[error("nothing was changed, because it could not be recorded in the audit log: {0}")]
    Audit(#[from] temps_core::AuditError),
}

/// The digest an accepted value is remembered by.
pub(crate) fn digest(stored: &str) -> String {
    hex::encode(Sha256::digest(stored))
}

/// Which of `rows`, as their key and the digest of what they hold, somebody
/// accepted.
pub(crate) async fn accepted(
    db: &impl ConnectionTrait,
    column: &EncryptedColumn,
    rows: &BTreeMap<String, String>,
) -> Result<BTreeSet<String>, DbErr> {
    if rows.is_empty() {
        return Ok(BTreeSet::new());
    }
    let keys = serde_json::to_string(&rows.keys().collect::<Vec<_>>())
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    let found = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT row_key, value_digest FROM encryption_accepted_values \
             WHERE table_name = $1 AND column_name = $2 \
               AND row_key IN (SELECT jsonb_array_elements_text($3::text::jsonb))",
            [column.table.into(), column.column.into(), keys.into()],
        ))
        .await?;
    let mut accepted = BTreeSet::new();
    for row in found {
        let key: String = row.try_get("", "row_key")?;
        let known: String = row.try_get("", "value_digest")?;
        if rows.get(&key) == Some(&known) {
            accepted.insert(key);
        }
    }
    Ok(accepted)
}

/// How many values somebody accepted, by column.
pub async fn count_accepted(db: &impl ConnectionTrait) -> Result<i64, DbErr> {
    db.query_one(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT count(*) AS accepted FROM encryption_accepted_values",
    ))
    .await?
    .map_or(Ok(0), |row| row.try_get("", "accepted"))
}

impl DataKeys {
    /// Accept or delete the values in one column that open with no key, and record
    /// who did. All of it happens or nothing.
    pub async fn decide_unreadable<T, R>(
        &self,
        table: &str,
        column: &str,
        decision: Decision,
        decided_by: i32,
        record: R,
    ) -> Result<(Decided, T), DecideError>
    where
        R: for<'t> FnOnce(
            &'t Decided,
            &'t DatabaseTransaction,
        ) -> BoxFuture<'t, Result<T, temps_core::AuditError>>,
    {
        let named = || (table.to_string(), column.to_string());
        let Some(place) = columns()
            .into_iter()
            .find(|known| known.table == table && known.column == column)
        else {
            let (table, column) = named();
            return Err(DecideError::UnknownColumn { table, column });
        };
        let rule = leftover(place);
        if decision == Decision::Delete && rule.is_none() {
            let (table, column) = named();
            return Err(DecideError::NotDeletable { table, column });
        }
        self.require_own_keys(self.db.as_ref()).await?;
        if self.is_sealing().await? && !self.encryption.data_keys().seals_every_purpose() {
            return Err(DecideError::MissingKeys);
        }
        let failed = |source| {
            let (table, column) = named();
            DecideError::Database {
                table,
                column,
                source,
            }
        };
        let transaction = self.db.begin().await.map_err(failed)?;
        transaction
            .execute_unprepared(
                "SET LOCAL lock_timeout = '10s'; SET LOCAL statement_timeout = '60s'",
            )
            .await
            .map_err(failed)?;
        let rows = unreadable_rows(&transaction, &self.encryption, place)
            .await
            .map_err(failed)?;
        let mut done = Vec::new();
        let mut left = 0;
        for row in rows {
            let changed = match decision {
                _ if done.len() == AT_ONCE => Ok(false),
                Decision::Accept if row.accepted => continue,
                Decision::Accept => accept(&transaction, place, &row, decided_by).await,
                Decision::Delete => {
                    let condition = rule.map_or("false", |rule| rule.condition);
                    delete(&transaction, place, &row, condition).await
                }
            };
            if changed.map_err(failed)? {
                done.push(row.key.join(","));
            } else if !row.accepted {
                left += 1;
            }
        }
        if done.is_empty() {
            let (table, column) = named();
            return Err(DecideError::Nothing {
                table,
                column,
                what: match decision {
                    Decision::Accept => "is unreadable",
                    Decision::Delete => "is a leftover that can be deleted",
                },
            });
        }
        let count = |rows: usize| i64::try_from(rows).unwrap_or(i64::MAX);
        let decided = Decided {
            left,
            values: UnreadableValues {
                table: table.to_string(),
                column: column.to_string(),
                rows: count(done.len()),
                row_ids: done.into_iter().take(ROWS_NAMED).collect(),
            },
        };
        let recorded = record(&decided, &transaction).await?;
        transaction.commit().await.map_err(failed)?;
        // What it shows is up to date again soon, instead of in an hour.
        crate::reencryption::look_again(self.db.as_ref(), place)
            .await
            .map_err(failed)?;
        Ok((decided, recorded))
    }
}

async fn accept(
    transaction: &DatabaseTransaction,
    column: &EncryptedColumn,
    row: &UnreadableRow,
    accepted_by: i32,
) -> Result<bool, DbErr> {
    let accepted = transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO encryption_accepted_values \
                 (table_name, column_name, row_key, value_digest, accepted_by) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (table_name, column_name, row_key) DO UPDATE \
                 SET value_digest = excluded.value_digest, accepted_by = excluded.accepted_by, \
                     accepted_at = now()",
            [
                column.table.into(),
                column.column.into(),
                row.key.join(",").into(),
                row.digest.as_str().into(),
                accepted_by.into(),
            ],
        ))
        .await?;
    Ok(accepted.rows_affected() == 1)
}

/// Delete the row with this key, if it still holds this value and nothing uses it.
async fn delete(
    transaction: &DatabaseTransaction,
    column: &EncryptedColumn,
    row: &UnreadableRow,
    condition: &str,
) -> Result<bool, DbErr> {
    let key = primary_key(transaction, column.table).await?;
    if key.is_empty() || key.len() != row.key.len() {
        return Ok(false);
    }
    let mut values = vec![row.digest.as_str().into()];
    let place = parameters(&key, row.key.clone(), &mut values);
    let names: Vec<String> = key.iter().map(|column| quoted(&column.name)).collect();
    let deleted = transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "DELETE FROM {} WHERE ({}) = ({place}) \
                 AND encode(sha256(convert_to({}::text, 'UTF8')), 'hex') = $1 AND {condition}",
                quoted(column.table),
                names.join(", "),
                quoted(column.column)
            ),
            values,
        ))
        .await?;
    Ok(deleted.rows_affected() == 1)
}

#[cfg(test)]
mod tests;
