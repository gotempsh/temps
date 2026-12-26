// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether every stored value opens today, without changing anything.
//!
//! An administrator runs it before the values are sealed again and afterwards.
//! It reads every row of every registered column ([`columns`]) in one read-only
//! transaction, so PostgreSQL itself refuses a write, and all rows are looked at
//! as they were at the same moment. A page of rows is in memory at a time, and
//! only one check runs in a process.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use sea_orm::{
    AccessMode, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    IsolationLevel, QueryResult, Statement, TransactionTrait,
};
use temps_core::data_keys::{KeyRing, DATA_KEY_PREFIX};
use temps_core::project_key_binding;
use temps_core::stored_encryption::{columns, Binding, EncryptedColumn};
use temps_core::EncryptionService;

use crate::reencryption::{
    page_of, parameters, primary_key, quoted, sealed_parts, Filter, KeyColumn, SealedPart,
    UnreadableValues, ROWS_NAMED,
};
use crate::unreadable_values::{accepted, digest};
use crate::unregistered_values::{holds_unregistered, text_columns};

/// Rows read at a time, at most: large ones are read in smaller pages.
const PAGE: u64 = 100;

/// The marker of a workflow payload its project's key seals:
/// `pk1:<key id>:<value>`.
pub(crate) const PROJECT_KEY_PREFIX: &str = "pk1:";

#[derive(Debug, thiserror::Error)]
pub enum StoredValuesCheckError {
    #[error("database error while {operation} for the check of the stored secrets: {source}")]
    Transaction {
        operation: &'static str,
        source: DbErr,
    },
    #[error("database error while checking {table}.{column}: {source}")]
    Column {
        table: &'static str,
        column: &'static str,
        source: DbErr,
    },
    #[error("database error while looking for unregistered values in {column}: {source}")]
    Unregistered { column: String, source: DbErr },
    #[error(
        "these columns are registered as encrypted and cannot be worked on: {}", columns.join("; ")
    )]
    Misfit { columns: Vec<String> },
    #[error("a check of the stored secrets is running already; wait until it ends")]
    Running,
}

/// What the stored values said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredValuesCheck {
    pub columns: usize,
    /// Rows with a sealed value.
    pub rows: i64,
    /// Rows with a value that opens with no key of this server, that was sealed
    /// for another column than it is in, or that was sealed twice.
    pub unreadable: Vec<UnreadableValues>,
    /// Rows like these that somebody accepted ([`crate::unreadable_values`]).
    pub accepted: i64,
    /// Rows whose value does not open, in columns where an early release stored
    /// it unsealed: it may be such a one. Nothing is changed about them.
    pub undecided: Vec<UnreadableValues>,
    /// Columns, as `table.column`, with sealed values that are on no list.
    /// Nothing seals them again.
    pub unregistered: Vec<String>,
    /// Rows whose value opens and is still sealed with the installation key,
    /// although this installation seals with data keys.
    pub old_format: Vec<UnreadableValues>,
    /// Rows whose value opens and names a data key, but not the active one or not
    /// its column.
    pub other_key: i64,
}

impl StoredValuesCheck {
    /// Nothing is left to seal again, to enter again or to register.
    pub(crate) fn is_done(&self) -> bool {
        self.unreadable.is_empty()
            && self.unregistered.is_empty()
            && self.old_format.is_empty()
            && self.other_key == 0
    }

    pub fn every_value_opens(&self) -> bool {
        self.unreadable.is_empty()
    }
}

static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Open every stored value.
pub async fn check_stored_values(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<StoredValuesCheck, StoredValuesCheckError> {
    let Ok(running) = RUNNING.try_lock() else {
        return Err(StoredValuesCheckError::Running);
    };
    check_alone(db, encryption, running).await
}

/// The same, after a check that is running: for work nobody waits for, which
/// should not fail because somebody else looked.
pub(crate) async fn check_stored_values_next(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<StoredValuesCheck, StoredValuesCheckError> {
    check_alone(db, encryption, RUNNING.lock().await).await
}

async fn check_alone(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    _running: tokio::sync::MutexGuard<'static, ()>,
) -> Result<StoredValuesCheck, StoredValuesCheckError> {
    let failed =
        |operation| move |source| StoredValuesCheckError::Transaction { operation, source };
    let transaction = db
        .begin_with_config(
            Some(IsolationLevel::RepeatableRead),
            Some(AccessMode::ReadOnly),
        )
        .await
        .map_err(failed("starting a transaction"))?;
    transaction
        .execute_unprepared("SET LOCAL lock_timeout = '10s'; SET LOCAL statement_timeout = '60s'")
        .await
        .map_err(failed("starting a transaction"))?;
    let check = check_all(&transaction, encryption, &BTreeSet::new(), 0).await?;
    transaction
        .rollback()
        .await
        .map_err(failed("ending the transaction"))?;
    Ok(check)
}

/// The same check for the job that seals the values again, before it says it is
/// finished. It rests `rest` times as long as it works, and does not look at the
/// columns in `elsewhere`, which another process knows.
pub(crate) async fn verify_stored_values(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    elsewhere: &BTreeSet<String>,
    rest: u32,
) -> Result<StoredValuesCheck, StoredValuesCheckError> {
    let failed =
        |operation| move |source| StoredValuesCheckError::Transaction { operation, source };
    // Each statement sees the rows of its own moment, so nothing holds back the
    // clean-up of old rows while this takes its time.
    let transaction = db
        .begin_with_config(
            Some(IsolationLevel::ReadCommitted),
            Some(AccessMode::ReadOnly),
        )
        .await
        .map_err(failed("starting a transaction"))?;
    transaction
        .execute_unprepared("SET LOCAL lock_timeout = '10s'; SET LOCAL statement_timeout = '60s'")
        .await
        .map_err(failed("starting a transaction"))?;
    let check = check_all(&transaction, encryption, elsewhere, rest).await?;
    transaction
        .rollback()
        .await
        .map_err(failed("ending the transaction"))?;
    Ok(check)
}

async fn check_all(
    transaction: &DatabaseTransaction,
    encryption: &EncryptionService,
    elsewhere: &BTreeSet<String>,
    rest: u32,
) -> Result<StoredValuesCheck, StoredValuesCheckError> {
    let failed =
        |operation| move |source| StoredValuesCheckError::Transaction { operation, source };
    let misfits = misfits(transaction)
        .await
        .map_err(failed("comparing the columns with the schema"))?;
    let wrong: Vec<String> = misfits
        .into_iter()
        // A program outside core makes its tables when it first runs.
        .filter(|misfit| misfit.exists)
        .map(|misfit| misfit.problem)
        .collect();
    if !wrong.is_empty() {
        return Err(StoredValuesCheckError::Misfit { columns: wrong });
    }
    let mut check = StoredValuesCheck::default();
    for column in columns() {
        check_column(transaction, encryption, column, rest, &mut check)
            .await
            .map_err(|source| StoredValuesCheckError::Column {
                table: column.table,
                column: column.column,
                source,
            })?;
        check.columns += 1;
    }
    for column in text_columns(transaction, elsewhere)
        .await
        .map_err(failed("listing the columns"))?
    {
        let started = tokio::time::Instant::now();
        if holds_unregistered(transaction, encryption, &column)
            .await
            .map_err(|source| StoredValuesCheckError::Unregistered {
                column: column.name(),
                source,
            })?
        {
            check.unregistered.push(column.name());
        }
        pause(started, rest).await;
    }
    Ok(check)
}

/// A registered column whose values cannot be sealed again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misfit {
    /// The table is there.
    pub exists: bool,
    pub problem: String,
}

/// Compare the registered columns with the schema `db` has. A program that adds
/// columns ([`temps_core::stored_encryption::register`]) tests with this that its
/// migrations make them: there is nothing to report then.
pub async fn misfits(db: &impl ConnectionTrait) -> Result<Vec<Misfit>, DbErr> {
    let mut found = Vec::new();
    for column in columns() {
        let types = column_types(db, column.table).await?;
        let exists = !types.is_empty();
        let mut report = |problem| found.push(Misfit { exists, problem });
        if let Some(problem) = column.misfit(|name| types.get(name).map(String::as_str)) {
            report(problem);
        } else if primary_key(db, column.table).await?.is_empty() {
            report(format!(
                "{}.{} is in a table without a primary key",
                column.table, column.column
            ));
        }
    }
    Ok(found)
}

/// The types of a table's columns, without a length.
async fn column_types(
    db: &impl ConnectionTrait,
    table: &str,
) -> Result<BTreeMap<String, String>, DbErr> {
    db.query_all(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT attname::text AS name, format_type(atttypid, NULL) AS data_type \
         FROM pg_attribute WHERE attrelid = to_regclass($1) AND attnum > 0 AND NOT attisdropped",
        [quoted(table).into()],
    ))
    .await?
    .iter()
    .map(|row| Ok((row.try_get("", "name")?, row.try_get("", "data_type")?)))
    .collect()
}

async fn pause(started: tokio::time::Instant, rest: u32) {
    if rest > 0 {
        tokio::time::sleep(started.elapsed() * rest).await;
    }
}

async fn check_column(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
    column: &'static EncryptedColumn,
    rest: u32,
    check: &mut StoredValuesCheck,
) -> Result<(), DbErr> {
    let key = primary_key(db, column.table).await?;
    if key.is_empty() {
        // The table is gone, or belongs to another release.
        return Ok(());
    }
    let mut unreadable = Named::default();
    let mut undecided = Named::default();
    let mut old_format = Named::default();
    let mut after = None;
    loop {
        let started = tokio::time::Instant::now();
        let Some(page) = page(column, &key, after.take()) else {
            return Ok(());
        };
        let rows = db.query_all(page).await?;
        let mut closed = BTreeMap::new();
        for row in &rows {
            let row_key = row_key_of(row, key.len())?;
            check.rows += 1;
            match opens(encryption, column, row)? {
                Opens::WithActiveKey => {}
                Opens::WithInstallationKey => old_format.add(row_key.join(",")),
                Opens::WithOtherKey => check.other_key += 1,
                Opens::No => {
                    let stored: String = row.try_get("", "stored")?;
                    closed.insert(row_key.join(","), digest(&stored));
                }
                Opens::MayBePlain => undecided.add(row_key.join(",")),
            }
            after = Some(row_key);
        }
        if rows.is_empty() {
            break;
        }
        let accepted = accepted(db, column, &closed).await?;
        for id in closed.into_keys() {
            if accepted.contains(&id) {
                check.accepted += 1;
            } else {
                unreadable.add(id);
            }
        }
        pause(started, rest).await;
    }
    check.unreadable.extend(unreadable.of(column));
    check.undecided.extend(undecided.of(column));
    check.old_format.extend(old_format.of(column));
    Ok(())
}

fn row_key_of(row: &QueryResult, parts: usize) -> Result<Vec<String>, DbErr> {
    (0..parts)
        .map(|index| row.try_get::<String>("", &format!("k{index}")))
        .collect()
}

/// A row with a value that opens with no key.
pub(crate) struct UnreadableRow {
    pub(crate) key: Vec<String>,
    pub(crate) digest: String,
    /// Somebody accepted it as it is.
    pub(crate) accepted: bool,
}

/// Every such row of one column.
pub(crate) async fn unreadable_rows(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
    column: &'static EncryptedColumn,
) -> Result<Vec<UnreadableRow>, DbErr> {
    let key = primary_key(db, column.table).await?;
    let mut found = Vec::new();
    if key.is_empty() {
        return Ok(found);
    }
    let mut after = None;
    while let Some(page) = page(column, &key, after.take()) {
        let rows = db.query_all(page).await?;
        if rows.is_empty() {
            break;
        }
        let mut closed = BTreeMap::new();
        for row in &rows {
            let row_key = row_key_of(row, key.len())?;
            if opens(encryption, column, row)? == Opens::No {
                let stored: String = row.try_get("", "stored")?;
                closed.insert(row_key.join(","), digest(&stored));
                found.push(UnreadableRow {
                    key: row_key.clone(),
                    digest: digest(&stored),
                    accepted: false,
                });
            }
            after = Some(row_key);
        }
        let accepted = accepted(db, column, &closed).await?;
        let page_starts = found.len() - closed.len();
        for row in &mut found[page_starts..] {
            row.accepted = accepted.contains(&row.key.join(","));
        }
    }
    Ok(found)
}

/// Rows of a column, counted, and the first ones named.
#[derive(Default)]
struct Named {
    rows: i64,
    ids: Vec<String>,
}

impl Named {
    fn add(&mut self, id: String) {
        self.rows += 1;
        if self.ids.len() < ROWS_NAMED {
            self.ids.push(id);
        }
    }

    fn of(self, column: &EncryptedColumn) -> Option<UnreadableValues> {
        (self.rows > 0).then(|| UnreadableValues {
            table: column.table.to_string(),
            column: column.column.to_string(),
            rows: self.rows,
            row_ids: self.ids,
        })
    }
}

/// The next rows after the one with the key `after`, with what is needed to open
/// their value.
fn page(
    column: &EncryptedColumn,
    key: &[KeyColumn],
    after: Option<Vec<String>>,
) -> Option<Statement> {
    let Filter {
        sql: filter,
        mut values,
    } = Filter::new(column, None)?;
    let table = quoted(column.table);
    let value = quoted(column.column);
    let names: Vec<String> = key
        .iter()
        .map(|column| format!("{table}.{}", quoted(&column.name)))
        .collect();
    let mut selected: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(index, name)| format!("{name}::text AS k{index}"))
        .collect();
    match column.binding {
        Binding::KeyOnly => {}
        Binding::ProjectKey => {
            selected.extend([
                "project_id AS project_id".to_string(),
                "id::text AS project_key".to_string(),
            ]);
        }
        Binding::Row(bound_to) => selected.extend([
            format!("({bound_to})::text AS bound_to"),
            "pk.id::text AS project_key".to_string(),
            "pk.project_id AS project_id".to_string(),
            "pk.wrapped_key AS wrapped_key".to_string(),
        ]),
    }
    let project_key = match column.binding {
        Binding::KeyOnly | Binding::ProjectKey => String::new(),
        Binding::Row(_) => format!(
            " LEFT JOIN workflow_project_keys pk \
             ON {table}.{value} LIKE '{PROJECT_KEY_PREFIX}%' \
             AND pk.id::text = split_part({table}.{value}, ':', 2)"
        ),
    };
    let after = after.map_or_else(String::new, |after| {
        let place = parameters(key, after, &mut values);
        format!(" AND ({}) > ({place})", names.join(", "))
    });
    Some(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        page_of(
            &selected,
            &format!("{table}.{value}"),
            &format!("{table}{project_key} WHERE {filter}{after}"),
            &names,
            PAGE,
        ),
        values,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opens {
    /// Every value in it is sealed as a new one would be.
    WithActiveKey,
    WithInstallationKey,
    WithOtherKey,
    No,
    /// It does not, and may never have been sealed.
    MayBePlain,
}

fn opens(
    encryption: &EncryptionService,
    column: &EncryptedColumn,
    row: &QueryResult,
) -> Result<Opens, DbErr> {
    let stored: String = row.try_get("", "stored")?;
    let bound_to = match column.binding {
        Binding::KeyOnly => Vec::new(),
        Binding::ProjectKey => project_key_binding(
            row.try_get("", "project_id")?,
            &row.try_get::<String>("", "project_key")?,
        ),
        Binding::Row(_) => match row.try_get::<Option<String>>("", "bound_to")? {
            Some(bound_to) => bound_to.into_bytes(),
            // What it belongs to is gone.
            None => return Ok(Opens::No),
        },
    };
    if let Some(sealed) = stored.strip_prefix(PROJECT_KEY_PREFIX) {
        return opens_with_project_key(encryption, sealed, &bound_to, row);
    }
    let Some(parts) = sealed_parts(column, &stored) else {
        return Ok(Opens::No);
    };
    let ring = encryption.data_keys();
    let mut opens = Opens::WithActiveKey;
    for part in parts {
        if part.is_misplaced() {
            return Ok(Opens::No);
        }
        let opened = encryption.decrypt_with_aad(&part.part, &bound_to);
        let Ok(plain) = opened.map(zeroize::Zeroizing::new) else {
            if !part.may_be_plain() || part.part.starts_with(DATA_KEY_PREFIX) {
                return Ok(Opens::No);
            }
            // Nothing to say about one that cannot be anything else.
            if !is_plain(&part.part) {
                opens = Opens::MayBePlain;
            }
            continue;
        };
        if part.is_sealed_twice(&plain) {
            return Ok(Opens::No);
        }
        // The installation key is the one that counts, when they differ.
        let is_worse = match opens {
            Opens::WithActiveKey | Opens::WithOtherKey => true,
            Opens::WithInstallationKey | Opens::MayBePlain | Opens::No => false,
        };
        if is_worse {
            opens = match part.sealed_with(&ring) {
                Opens::WithActiveKey => opens,
                other => other,
            };
        }
    }
    Ok(opens)
}

/// Whether a value was never sealed for sure: too short, or not the text a sealed
/// one is, or only hexadecimal digits, as `temps setup` wrote its webhook secret
/// for a while. A sealed one is random, and has other letters too.
fn is_plain(value: &str) -> bool {
    let sealed = base64::engine::general_purpose::STANDARD
        .decode(value)
        .is_ok_and(|bytes| bytes.len() >= 12 + 16);
    !sealed
        || value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl SealedPart {
    /// Which key sealed it, for one that opened.
    fn sealed_with(&self, ring: &KeyRing) -> Opens {
        let Some(active) = ring.active(self.purpose) else {
            // This installation does not seal with data keys yet.
            return Opens::WithActiveKey;
        };
        match EncryptionService::data_key_of(&self.part) {
            Ok(None) | Err(_) => Opens::WithInstallationKey,
            Ok(Some(id))
                if &id == active
                    && EncryptionService::place_of(&self.part)
                        .is_ok_and(|place| place == self.place.as_deref()) =>
            {
                Opens::WithActiveKey
            }
            Ok(Some(_)) => Opens::WithOtherKey,
        }
    }
}

fn opens_with_project_key(
    encryption: &EncryptionService,
    sealed: &str,
    bound_to: &[u8],
    row: &QueryResult,
) -> Result<Opens, DbErr> {
    let (Some((_, sealed)), Some(key), Some(project)) = (
        sealed.split_once(':'),
        row.try_get::<Option<String>>("", "project_key")?,
        row.try_get::<Option<i32>>("", "project_id")?,
    ) else {
        return Ok(Opens::No);
    };
    let Some(wrapped) = row.try_get::<Option<String>>("", "wrapped_key")? else {
        // The key was erased to make its payloads unreadable.
        return Ok(Opens::WithActiveKey);
    };
    let opened = encryption.decrypt_with_project_key(project, &key, &wrapped, sealed, bound_to);
    Ok(match opened.map(zeroize::Zeroizing::new) {
        // The key of its project, which is a row of its own.
        Ok(_) => Opens::WithActiveKey,
        Err(_) => Opens::No,
    })
}

#[cfg(test)]
mod tests;
