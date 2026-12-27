// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Looks for sealed values in columns nobody registered.
//!
//! The work on stored values visits the columns `temps_core::stored_encryption`
//! lists. A program outside core can have tables of its own, and a value there
//! that is not registered is neither sealed again nor checked. It has to be
//! found, because otherwise the work would say it is finished while such a value
//! still needs the installation key.
//!
//! Every text and JSON column of the schema is looked at: its first
//! [`ROWS`] rows, and as many of the last ones by primary key. A column holds a
//! sealed value when a text in it opens with the installation key, or names a
//! data key of this installation. What this cannot see is a value that is bound
//! to a text of its owner and names no key, one stored as bytes, and one in the
//! middle of a larger table.

use std::collections::BTreeSet;

use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, FromQueryResult, Statement};
use temps_core::data_keys::{sealed_at_start, DATA_KEY_PREFIX};
use temps_core::stored_encryption::{columns, Binding, EncryptedColumn, Placement};
use temps_core::EncryptionService;

use crate::reencryption::{primary_key, quoted, sealed_parts};

/// Rows looked at from each end of a table.
const ROWS: usize = 5000;
/// Of a text, that much is looked at. A registered document is read whole.
const TEXT: usize = 16 * 1024;
/// Texts that look like a sealed value and are tried, per column.
const TRIED: usize = 200;
/// The shortest sealed value: a nonce and a tag, in base64.
const SHORTEST: usize = 40;
const UNPADDED: usize = SHORTEST - 2;

/// A text or JSON column of the schema.
#[derive(Debug, Clone, FromQueryResult)]
pub struct TextColumn {
    pub table: String,
    pub column: String,
    /// Rows, as PostgreSQL last estimated them; negative when it has not.
    rows: f32,
}

impl TextColumn {
    pub fn name(&self) -> String {
        format!("{}.{}", self.table, self.column)
    }

    fn registered(&self) -> Option<&'static EncryptedColumn> {
        columns()
            .into_iter()
            .find(|known| known.table == self.table && known.column == self.column)
    }
}

/// The columns that can hold a sealed value nobody registered: all but the
/// registered ones that are one value, and those in `elsewhere`, which another
/// process knows. A registered document stays, for a field that is not.
pub async fn text_columns(
    db: &impl ConnectionTrait,
    elsewhere: &BTreeSet<String>,
) -> Result<Vec<TextColumn>, DbErr> {
    let all = TextColumn::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT c.relname::text AS \"table\", a.attname::text AS \"column\", \
                c.reltuples AS rows \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type t ON t.oid = a.atttypid \
         WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p') \
           AND NOT c.relispartition AND a.attnum > 0 AND NOT a.attisdropped \
           AND t.typname IN ('text', 'varchar', 'bpchar', 'json', 'jsonb', \
                             '_text', '_varchar', '_json', '_jsonb') \
         ORDER BY 1, 2",
    ))
    .all(db)
    .await?;
    Ok(all
        .into_iter()
        .filter(|column| match column.registered() {
            Some(known) => {
                matches!(known.placement, Placement::Json(_)) && known.binding == Binding::KeyOnly
            }
            None => !elsewhere.contains(&column.name()),
        })
        .collect())
}

/// Whether `column` holds a sealed value that is not registered.
pub async fn holds_unregistered(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
    column: &TextColumn,
) -> Result<bool, DbErr> {
    let registered = column.registered();
    let table = quoted(&column.table);
    let value = quoted(&column.column);
    let text = match registered {
        Some(_) => format!("{value}::text"),
        None => format!("left({value}::text, {TEXT})"),
    };
    let mut rows = format!("(SELECT {text} AS stored FROM {table} LIMIT {ROWS})");
    if column.rows < 0.0 || column.rows as usize > ROWS {
        let key: Vec<String> = primary_key(db, &column.table)
            .await?
            .iter()
            .map(|key| format!("{} DESC", quoted(&key.name)))
            .collect();
        if !key.is_empty() {
            rows = format!(
                "{rows} UNION ALL (SELECT {text} FROM {table} ORDER BY {} LIMIT {ROWS})",
                key.join(", ")
            );
        }
    }
    let found = db
        .query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT stored FROM ({rows}) AS looked_at \
                 WHERE stored ~ '{DATA_KEY_PREFIX}[0-9a-z]+:[^[:space:]]*[A-Za-z0-9+/]{{{UNPADDED}}}|\
                                 [A-Za-z0-9+/]{{{SHORTEST}}}' LIMIT {TRIED}"
            ),
        ))
        .await?;
    for row in found {
        let stored: String = row.try_get("", "stored")?;
        let known: Vec<String> = registered
            .and_then(|column| sealed_parts(column, &stored))
            .unwrap_or_default()
            .into_iter()
            .map(|sealed| sealed.part)
            .collect();
        if sealed_values(encryption, &stored)
            .iter()
            .any(|value| !known.iter().any(|known| known == value))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The values in `text` that this installation sealed.
fn sealed_values<'a>(encryption: &EncryptionService, text: &'a str) -> Vec<&'a str> {
    let ring = encryption.data_keys();
    // The id of a key is no secret, and a text can say `tk1:` and name one.
    let named = text.match_indices(DATA_KEY_PREFIX).filter_map(|(at, _)| {
        let value = sealed_at_start(&text[at..])?;
        EncryptionService::data_key_of(value)
            .is_ok_and(|id| id.is_some_and(|id| ring.contains(&id)))
            .then_some(value)
    });
    let is_base64 =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '+' | '/' | '=');
    let unnamed = text
        .split(|character| !is_base64(character))
        .filter(|run| run.len() >= SHORTEST && run.len().is_multiple_of(4))
        .filter(|run| encryption.decrypt(run).map(zeroize::Zeroizing::new).is_ok());
    named.chain(unnamed).collect()
}

#[cfg(test)]
mod tests;
