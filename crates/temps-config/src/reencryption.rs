// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Seals stored values again with the data keys, in the background.
//!
//! Losing a value here would lose it for good, so:
//!
//! - a value is replaced only after the new one was opened and compared with
//!   what the old one opened to, and the statement that replaces it does so only
//!   if the column still holds the exact text that was read. Whoever changes a
//!   value at the same time wins, and the next pass finds what they wrote;
//! - what the database stored is read back and compared before the change is
//!   committed;
//! - a value no key opens, that says it belongs to another column, or that an
//!   older release sealed a second time, stays as it is, its row is named, and the work is not reported as finished while
//!   there is one. Neither is it while a column that is on no list holds a sealed
//!   value ([`crate::unregistered_values`]).
//!
//! Values of both kinds stay readable throughout, so the work can stop anywhere:
//! at a restart it goes on after the last batch, and a batch done twice finds
//! nothing left to do. Several processes can work on it, each on a column of its
//! own. Passes repeat until one finds nothing, because a process that has not
//! noticed the new keys yet, or that writes back a row it read earlier, can
//! store a value sealed the old way behind the job's back. For the same reason
//! finished work is looked over again when a server starts and once a day: a value
//! put back from an old backup is found, reported and sealed again.
//!
//! One batch is a few rows, with a pause after it that grows with the time it
//! took, so the job uses a small part of one connection.

use std::collections::BTreeMap;
use std::time::Duration;

use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, FromQueryResult, IntoActiveModel,
    QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait, Value,
};
use temps_core::data_keys::{KeyId, KeyPurpose, StoredDataKeys, DATA_KEY_PREFIX};
use temps_core::project_key_binding;
use temps_core::stored_encryption::{
    columns, Binding, EncryptedColumn, Form, JsonField, Placement, ANY_KEY,
};
use temps_core::{EncryptionError, EncryptionService};
use temps_entities::{encryption_installation, encryption_progress};
use tracing::{debug, info, warn};

use crate::data_keys::guard::{guard_tables, keys_are_stored, note, what_is_missing};
use crate::installation_key_is_recorded;
use crate::stored_values_check::{
    verify_stored_values, StoredValuesCheck, StoredValuesCheckError, PROJECT_KEY_PREFIX,
};
use crate::unreadable_values::{accepted, count_accepted, digest};

/// Nothing else may wait long for this job. The other two say that the value
/// stays the same: the triggers that react to a new value let it pass
/// (`m20261225_000032`, `m20261228_000003`).
pub(crate) const BATCH_SETTINGS: &str =
    "SET LOCAL lock_timeout = '2s'; SET LOCAL statement_timeout = '60s'; \
     SET LOCAL temps.reencryption = 'on'; SET LOCAL temps.env_var_reencryption = 'on'";
/// A column as `known_columns` names it.
const COLUMN_NAME: &str = "(table_name || '.' || column_name)";
/// Sealed again before every other column. A release from before data keys stops
/// at its start when it cannot open the key of the cluster's certificate
/// authority, which is in here, and before it writes to any other column. Started
/// by mistake on an installation the work has begun on, it then changes nothing.
const FIRST: &str = "settings.data";
/// Rows in one batch, and about how many bytes of values. A payload can be
/// several megabytes, and each is in memory a few times.
const BATCH: u64 = 20;
pub(crate) const PAGE_BYTES: i64 = 4 * 1024 * 1024;
/// Between a pass that found something and the next: longer than a process
/// needs to notice new keys.
const BETWEEN_PASSES: Duration = Duration::from_secs(180);
/// How often to look whether there is something to do.
const IDLE: Duration = Duration::from_secs(60);
/// The job works this small a part of the time.
const REST_FACTOR: u32 = 4;
/// How often to look again whether somebody replaced the values that do not
/// open.
const BETWEEN_LOOKS_AT_UNREADABLE: Duration = Duration::from_secs(3600);
/// How often finished work is looked over again, and how old the last look may be
/// when a server starts.
const BETWEEN_CHECKS: Duration = Duration::from_secs(24 * 3600);
const CHECKED_BEFORE_START: Duration = Duration::from_secs(3600);
/// How many rows of a column are named; all of them are counted, and the log
/// names each.
pub const ROWS_NAMED: usize = 100;

/// The nonce and the tag of a sealed value.
const SEALED_OVERHEAD: usize = 12 + 16;

#[derive(Debug, thiserror::Error)]
pub enum ReencryptionError {
    #[error("database error while {operation} {table}.{column}: {source}")]
    Column {
        operation: &'static str,
        table: &'static str,
        column: &'static str,
        source: DbErr,
    },
    #[error("database error while {operation} the re-encryption progress: {source}")]
    Progress {
        operation: &'static str,
        source: DbErr,
    },
    #[error("could not seal a value of {table}.{column} again: {source}")]
    Seal {
        table: &'static str,
        column: &'static str,
        source: EncryptionError,
    },
    #[error(
        "{table}.{column} did not store what was written to it, so the change was undone; row \
         {row}"
    )]
    NotStored {
        table: &'static str,
        column: &'static str,
        row: String,
    },
    #[error(
        "the data keys are not in the database any more, or not complete, so nothing is sealed \
         with them"
    )]
    KeysGone,
    #[error("the values were sealed again, and could not be checked: {0}")]
    Check(#[from] StoredValuesCheckError),
}

/// What one batch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// This installation does not seal with data keys, or not yet, or this process
    /// does not have them.
    NotStarted,
    /// Every value is sealed with the active keys.
    Finished,
    /// What is left opens with no key, or is in a column nobody registered. It
    /// is looked at again later.
    Incomplete,
    /// Other processes hold what is left.
    Busy,
    /// A batch was looked at; there may be more.
    Worked,
    /// A pass ended that sealed something: look again later.
    PassEnded,
}

/// The state an administrator sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub pass: i32,
    pub finished_at: Option<temps_core::DBDateTime>,
    pub columns: usize,
    pub columns_done: usize,
    /// Rows this pass has to look at, in the columns it has reached.
    pub total: i64,
    pub looked_at: i64,
    pub resealed: i64,
    pub unreadable: Vec<UnreadableValues>,
    /// Values like these that somebody accepted as they are.
    pub accepted: i64,
    /// Columns, as `table.column`, with sealed values that are on no list.
    pub unregistered: Vec<String>,
    /// Values sealed with the installation key that turned up after the work was
    /// finished, the last time that happened.
    pub old_format_found: Option<OldFormatFound>,
}

/// Something wrote values the old way: an older release, or somebody who put them
/// back from a backup. They are sealed again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldFormatFound {
    pub at: temps_core::DBDateTime,
    pub values: Vec<UnreadableValues>,
}

impl Progress {
    /// A pass ended with nothing left this server can do.
    pub fn is_incomplete(&self) -> bool {
        self.columns_done == self.columns
            && self.resealed == 0
            && !(self.unreadable.is_empty() && self.unregistered.is_empty())
    }
}

/// Rows of a column with something to say about their value.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnreadableValues {
    pub table: String,
    pub column: String,
    pub rows: i64,
    /// The primary keys of the first [`ROWS_NAMED`].
    pub row_ids: Vec<String>,
}

impl std::fmt::Display for UnreadableValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}.{} (row {}",
            self.table,
            self.column,
            self.row_ids.join(", ")
        )?;
        match self.rows - self.row_ids.len() as i64 {
            more if more > 0 => write!(f, " and {more} more)"),
            _ => f.write_str(")"),
        }
    }
}

/// Do the work until the runtime ends.
pub async fn run(
    db: std::sync::Arc<DatabaseConnection>,
    encryption: std::sync::Arc<EncryptionService>,
) {
    if let Err(error) = check_at_start(db.as_ref(), &encryption).await {
        warn!(%error, "The stored values could not be looked over again; that is done tomorrow");
    }
    let mut guarded: Option<tokio::time::Instant> = None;
    // Said once, not every minute.
    let mut rests = false;
    loop {
        // The tables of a program outside core may be made after the start.
        if guarded.is_none_or(|last| last.elapsed() >= IDLE) {
            guarded = Some(tokio::time::Instant::now());
            match guard_tables(db.as_ref()).await {
                Ok(0) => {}
                Ok(tables) => info!(
                    tables,
                    "Tables with secrets take only what can be read again"
                ),
                Err(error) => debug!(%error, "Not every table with secrets is guarded yet"),
            }
        }
        let started = tokio::time::Instant::now();
        let done = step(db.as_ref(), &encryption, REST_FACTOR).await;
        match &done {
            Ok(Step::NotStarted) if !rests => {
                rests = is_interrupted(db.as_ref()).await.unwrap_or(false);
                if rests {
                    warn!(
                        "Encrypting stored values again rests: this server does not have the \
                         keys of this installation, or its encryption key is not on record as \
                         the right one. Nothing is lost, every value stays as it is, and the \
                         work goes on by itself once that is clear"
                    );
                }
            }
            Ok(Step::NotStarted) | Err(_) => {}
            Ok(Step::Worked | Step::PassEnded | Step::Finished | Step::Incomplete | Step::Busy) => {
                if std::mem::take(&mut rests) {
                    info!("Encrypting stored values again goes on");
                }
            }
        }
        let pause = match done {
            Ok(Step::NotStarted | Step::Finished | Step::Incomplete | Step::Busy) => IDLE,
            Ok(Step::PassEnded) => BETWEEN_PASSES,
            Ok(Step::Worked) => (started.elapsed() * REST_FACTOR).max(Duration::from_millis(50)),
            Err(error) => {
                warn!(%error, "Sealing stored values again was interrupted; it goes on in a minute");
                IDLE
            }
        };
        tokio::time::sleep(pause).await;
    }
}

/// Whether the database holds a value `EncryptionService` sealed.
pub async fn holds_encrypted_values(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    for column in columns() {
        let Some(filter) = Filter::new(column, None) else {
            continue;
        };
        if data_type(db, column).await?.is_none() {
            continue;
        }
        let exists = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT EXISTS (SELECT 1 FROM {} WHERE {}) AS found",
                quoted(column.table),
                filter.sql
            ),
            filter.values,
        );
        let found = db.query_one(exists).await?;
        if found.map_or(Ok(false), |row| row.try_get("", "found"))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Look at one batch of one column, or after the last one at everything once
/// more, resting `rest` times as long as that takes.
pub async fn step(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    rest: u32,
) -> Result<Step, ReencryptionError> {
    let progress = |operation| move |source| ReencryptionError::Progress { operation, source };
    // A server started without its keys must not report the values of the others.
    if !encryption.data_keys().seals_every_purpose()
        || encryption.stored_data_keys() != StoredDataKeys::Complete
    {
        return Ok(Step::NotStarted);
    }
    // Nor one with another key file, which a provider can give the data keys all
    // the same.
    if !installation_key_is_recorded(db, encryption)
        .await
        .map_err(progress("comparing the encryption key with"))?
    {
        stop_without_keys(db, encryption).await?;
        return Ok(Step::NotStarted);
    }
    let installation = encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .one(db)
        .await
        .map_err(progress("reading"))?;
    match installation {
        Some(row) if row.reencryption_pass == 0 => {
            begin_pass(db, 0).await.map_err(progress("starting"))?;
            info!("Sealing stored values again with the data keys");
            return Ok(Step::Worked);
        }
        Some(row) => {
            let added = add_new_columns(db).await.map_err(progress("extending"))?;
            if added > 0 {
                info!(
                    columns = added,
                    "Sealing the values of columns that were not on the list before"
                );
                return Ok(Step::Worked);
            }
            if row.reencrypted_at.is_some() {
                if checked_within(db, BETWEEN_CHECKS).await? {
                    return Ok(Step::Finished);
                }
                return check_again(db, encryption, &row, rest).await;
            }
        }
        None => return Ok(Step::NotStarted),
    }

    let transaction = db.begin().await.map_err(progress("locking"))?;
    transaction
        .execute_unprepared(BATCH_SETTINGS)
        .await
        .map_err(progress("locking"))?;
    // They stay until this transaction ends, and so does what it writes with them.
    stop_without_keys(&transaction, encryption).await?;
    let claimed = encryption_progress::Entity::find()
        .filter(encryption_progress::Column::FinishedAt.is_null())
        // Nothing else starts before the first one is done.
        .filter(Expr::cust(format!(
            "({COLUMN_NAME} = '{FIRST}' OR NOT EXISTS (SELECT 1 FROM encryption_progress f \
              WHERE f.table_name || '.' || f.column_name = '{FIRST}' AND f.finished_at IS NULL))"
        )))
        // Another process has the tables of a program this one does not know.
        .filter(Expr::cust_with_values(
            format!("{COLUMN_NAME} = ANY(string_to_array($1, ','))"),
            [known_columns()],
        ))
        .order_by_asc(encryption_progress::Column::TableName)
        .order_by_asc(encryption_progress::Column::ColumnName)
        .lock_with_behavior(
            sea_orm::sea_query::LockType::Update,
            sea_orm::sea_query::LockBehavior::SkipLocked,
        )
        .one(&transaction)
        .await
        .map_err(progress("locking"))?;
    let Some(row) = claimed else {
        transaction.rollback().await.map_err(progress("reading"))?;
        return end_pass(db, encryption, rest).await;
    };
    let column = columns()
        .into_iter()
        .find(|column| column.table == row.table_name && column.column == row.column_name);
    let done = match column {
        Some(column) => batch(&transaction, encryption, column, &row).await?,
        None => Batch::end(),
    };
    let now = now(&transaction).await.map_err(progress("storing"))?;
    let mut update = row.clone().into_active_model();
    update.total = Set(done.total.or(row.total));
    update.looked_at = Set(row.looked_at + done.looked_at);
    update.resealed = Set(row.resealed + done.resealed);
    update.unreadable = Set(row.unreadable + done.unreadable.len() as i64);
    if !done.unreadable.is_empty() {
        warn!(
            table = row.table_name,
            column = row.column_name,
            rows = done.unreadable.join(" "),
            "No key of this server opens these values; they stay as they are"
        );
        let mut rows = named_rows(&row);
        rows.extend(done.unreadable);
        rows.truncate(ROWS_NAMED);
        update.unreadable_rows = Set(serde_json::json!(rows));
    }
    update.updated_at = Set(now);
    match done.next {
        Some(cursor) => update.cursor = Set(Some(cursor)),
        None => update.finished_at = Set(Some(now)),
    }
    update
        .update(&transaction)
        .await
        .map_err(progress("storing"))?;
    transaction.commit().await.map_err(progress("storing"))?;
    Ok(Step::Worked)
}

/// An error when the keys that seal new values are not stored any more.
async fn stop_without_keys(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<(), ReencryptionError> {
    let failed = |source| ReencryptionError::Progress {
        operation: "looking for the data keys before",
        source,
    };
    if keys_are_stored(db, encryption).await.map_err(failed)? {
        return Ok(());
    }
    note(encryption, what_is_missing(db).await.map_err(failed)?);
    Err(ReencryptionError::KeysGone)
}

/// Whether the work has begun and is not finished.
async fn is_interrupted(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    let row = encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .one(db)
        .await?;
    Ok(row.is_some_and(|row| row.reencryption_pass > 0 && row.reencrypted_at.is_none()))
}

/// How far it has got; `None` before it starts.
pub async fn progress(db: &impl ConnectionTrait) -> Result<Option<Progress>, ReencryptionError> {
    let failed = |source| ReencryptionError::Progress {
        operation: "reading",
        source,
    };
    let Some(installation) =
        encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
            .one(db)
            .await
            .map_err(failed)?
            .filter(|row| row.reencryption_pass > 0)
    else {
        return Ok(None);
    };
    let rows = encryption_progress::Entity::find()
        .order_by_asc(encryption_progress::Column::TableName)
        .order_by_asc(encryption_progress::Column::ColumnName)
        .all(db)
        .await
        .map_err(failed)?;
    Ok(Some(Progress {
        pass: installation.reencryption_pass,
        finished_at: installation.reencrypted_at,
        columns: rows.iter().filter(|row| !is_only_found(row)).count(),
        columns_done: rows
            .iter()
            .filter(|row| !is_only_found(row) && row.finished_at.is_some())
            .count(),
        total: rows.iter().filter_map(|row| row.total).sum(),
        looked_at: rows.iter().map(|row| row.looked_at).sum(),
        resealed: rows.iter().map(|row| row.resealed).sum(),
        accepted: count_accepted(db).await.map_err(failed)?,
        old_format_found: installation.old_format_found_at.map(|at| OldFormatFound {
            at,
            values: serde_json::from_value(installation.old_format_found).unwrap_or_default(),
        }),
        unregistered: rows
            .iter()
            .filter(|row| row.unregistered)
            .map(|row| format!("{}.{}", row.table_name, row.column_name))
            .collect(),
        unreadable: rows
            .into_iter()
            .filter(|row| row.unreadable > 0)
            .map(|row| UnreadableValues {
                rows: row.unreadable,
                row_ids: named_rows(&row),
                table: row.table_name,
                column: row.column_name,
            })
            .collect(),
    }))
}

fn named_rows(row: &encryption_progress::Model) -> Vec<String> {
    serde_json::from_value(row.unreadable_rows.clone()).unwrap_or_default()
}

/// A column that is in the table because it holds unregistered values, not
/// because somebody works on it.
fn is_only_found(row: &encryption_progress::Model) -> bool {
    row.unregistered && row.total.is_none()
}

/// Whether every value was opened, and was in order, in the last `age`. The
/// database's clock says so, as it did when it was noted; a look in the future
/// means that it was set back, and does not count.
async fn checked_within(
    db: &impl ConnectionTrait,
    age: Duration,
) -> Result<bool, ReencryptionError> {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT COALESCE(checked_at > now() - make_interval(secs => $2) AND checked_at <= now(), \
                         false) AS recent \
         FROM encryption_installation WHERE id = $1",
        [
            encryption_installation::ROW_ID.into(),
            age.as_secs_f64().into(),
        ],
    ))
    .await
    .and_then(|row| row.map_or(Ok(false), |row| row.try_get("", "recent")))
    .map_err(|source| ReencryptionError::Progress {
        operation: "reading",
        source,
    })
}

/// The moment by the database's clock. Every time in the progress is one of
/// these: the clocks of two servers differ, and a pause measured with both of
/// them can last for ever.
async fn now(db: &impl ConnectionTrait) -> Result<temps_core::DBDateTime, DbErr> {
    db.query_one(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT clock_timestamp() AS now",
    ))
    .await?
    .ok_or_else(|| DbErr::RecordNotFound("the time".to_string()))?
    .try_get("", "now")
}

async fn check_at_start(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<(), ReencryptionError> {
    let is_own_key = installation_key_is_recorded(db, encryption)
        .await
        .map_err(|source| ReencryptionError::Progress {
            operation: "comparing the encryption key with",
            source,
        })?;
    if !encryption.data_keys().seals_every_purpose() || !is_own_key {
        return Ok(());
    }
    let row = encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .one(db)
        .await
        .map_err(|source| ReencryptionError::Progress {
            operation: "reading",
            source,
        })?;
    if let Some(row) = row {
        if row.reencrypted_at.is_some() && !checked_within(db, CHECKED_BEFORE_START).await? {
            check_again(db, encryption, &row, REST_FACTOR).await?;
        }
    }
    Ok(())
}

/// Open every value of finished work once more. When one is not in order, another
/// pass begins, which seals it again or reports it; a value in the old format is
/// also kept on record, because nothing should write one any more.
async fn check_again(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    row: &encryption_installation::Model,
    rest: u32,
) -> Result<Step, ReencryptionError> {
    let failed = |source| ReencryptionError::Progress {
        operation: "checking",
        source,
    };
    let elsewhere = columns_of_the_pass(db).await.map_err(failed)?;
    let check = verify_stored_values(db, encryption, &elsewhere, rest).await?;
    if check.is_done() {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_installation SET checked_at = now() \
             WHERE id = $1 AND reencrypted_at IS NOT NULL",
            [encryption_installation::ROW_ID.into()],
        ))
        .await
        .map_err(failed)?;
        return Ok(Step::Finished);
    }
    if !check.old_format.is_empty() {
        for values in &check.old_format {
            warn!(
                %values,
                "These values are encrypted with the installation key although every value was \
                 encrypted with data keys: an older release wrote them, or somebody put them back \
                 from a backup. They are encrypted again"
            );
        }
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_installation \
             SET old_format_found = $2, old_format_found_at = now() WHERE id = $1",
            [
                encryption_installation::ROW_ID.into(),
                serde_json::json!(check.old_format).into(),
            ],
        ))
        .await
        .map_err(failed)?;
    }
    begin_pass(db, row.reencryption_pass)
        .await
        .map_err(failed)?;
    Ok(Step::Worked)
}

/// The columns, as `table.column`, some process works on or knows about.
async fn columns_of_the_pass(
    db: &DatabaseConnection,
) -> Result<std::collections::BTreeSet<String>, DbErr> {
    Ok(encryption_progress::Entity::find()
        .all(db)
        .await?
        .iter()
        .map(|row| format!("{}.{}", row.table_name, row.column_name))
        .collect())
}

/// The columns this process can work on, as one text. Their names have no comma
/// and no dot.
fn known_columns() -> String {
    columns()
        .iter()
        .map(|column| format!("{}.{}", column.table, column.column))
        .collect::<Vec<_>>()
        .join(",")
}

fn untouched(
    column: &EncryptedColumn,
    updated_at: temps_core::DBDateTime,
) -> encryption_progress::ActiveModel {
    encryption_progress::ActiveModel {
        table_name: Set(column.table.to_string()),
        column_name: Set(column.column.to_string()),
        cursor: Set(None),
        total: Set(None),
        looked_at: Set(0),
        resealed: Set(0),
        unreadable: Set(0),
        unreadable_rows: Set(serde_json::json!([])),
        unregistered: Set(false),
        finished_at: Set(None),
        updated_at: Set(updated_at),
    }
}

/// Work on the columns the pass does not have: a newer release has more, and a
/// program outside core adds its own. The work is then not finished any more.
async fn add_new_columns(db: &DatabaseConnection) -> Result<usize, DbErr> {
    let known = columns();
    let missing = |rows: &[encryption_progress::Model]| -> Vec<&'static EncryptedColumn> {
        known
            .iter()
            .copied()
            .filter(|column| {
                !rows.iter().any(|row| {
                    row.table_name == column.table
                        && row.column_name == column.column
                        && !is_only_found(row)
                })
            })
            .collect()
    };
    if missing(&encryption_progress::Entity::find().all(db).await?).is_empty() {
        return Ok(0);
    }
    let transaction = db.begin().await?;
    // Also keeps a new pass from starting in between.
    encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .lock_exclusive()
        .one(&transaction)
        .await?;
    let missing = missing(
        &encryption_progress::Entity::find()
            .all(&transaction)
            .await?,
    );
    if !missing.is_empty() {
        for column in &missing {
            encryption_progress::Entity::delete_by_id((
                column.table.to_string(),
                column.column.to_string(),
            ))
            .exec(&transaction)
            .await?;
        }
        let now = now(&transaction).await?;
        encryption_progress::Entity::insert_many(
            missing.iter().map(|column| untouched(column, now)),
        )
        .exec_without_returning(&transaction)
        .await?;
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE encryption_installation \
                 SET reencrypted_at = NULL, reencryption_checked_pass = 0 WHERE id = $1",
                [encryption_installation::ROW_ID.into()],
            ))
            .await?;
    }
    transaction.commit().await?;
    Ok(missing.len())
}

/// Look at one column of the pass once more, because somebody decided about values
/// in it, and then open every value again.
pub(crate) async fn look_again(
    db: &DatabaseConnection,
    column: &EncryptedColumn,
) -> Result<(), DbErr> {
    let transaction = db.begin().await?;
    transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_installation SET reencryption_checked_pass = 0 \
             WHERE id = $1 AND reencrypted_at IS NULL",
            [encryption_installation::ROW_ID.into()],
        ))
        .await?;
    transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_progress \
             SET cursor = NULL, total = NULL, looked_at = 0, unreadable = 0, \
                 unreadable_rows = '[]', finished_at = NULL, updated_at = now() \
             WHERE table_name = $1 AND column_name = $2 AND unreadable > 0",
            [column.table.into(), column.column.into()],
        ))
        .await?;
    transaction.commit().await
}

/// Start a pass at the first column, unless another process just did.
async fn begin_pass(db: &DatabaseConnection, after: i32) -> Result<(), DbErr> {
    let transaction = db.begin().await?;
    let begun = transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_installation \
             SET reencryption_pass = reencryption_pass + 1, reencrypted_at = NULL \
             WHERE id = $1 AND reencryption_pass = $2",
            [encryption_installation::ROW_ID.into(), after.into()],
        ))
        .await?
        .rows_affected();
    if begun == 1 {
        encryption_progress::Entity::delete_many()
            .exec(&transaction)
            .await?;
        let now = now(&transaction).await?;
        encryption_progress::Entity::insert_many(
            columns().into_iter().map(|column| untouched(column, now)),
        )
        .exec_without_returning(&transaction)
        .await?;
    }
    transaction.commit().await
}

/// Nothing is left to claim. A pass that sealed something is followed by
/// another. After one that found nothing, every value is opened once more, also
/// those the active keys had sealed before, and only if all of them do and no
/// column on no list holds one is the work finished.
async fn end_pass(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    rest: u32,
) -> Result<Step, ReencryptionError> {
    #[derive(FromQueryResult)]
    struct State {
        pass: i32,
        checked_pass: i32,
        unfinished: i64,
        resealed: i64,
        unreadable: i64,
        unregistered: i64,
        rested: Option<f64>,
    }
    let failed = |source| ReencryptionError::Progress {
        operation: "finishing",
        source,
    };
    // Whoever knew these columns has gone. Their values are looked for below.
    let abandoned = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "DELETE FROM encryption_progress \
                 WHERE finished_at IS NULL AND updated_at < now() - make_interval(secs => $1) \
                   AND NOT {COLUMN_NAME} = ANY(string_to_array($2, ','))"
            ),
            [
                BETWEEN_LOOKS_AT_UNREADABLE.as_secs_f64().into(),
                known_columns().into(),
            ],
        ))
        .await
        .map_err(failed)?
        .rows_affected();
    if abandoned > 0 {
        return Ok(Step::Worked);
    }
    let state = State::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT i.reencryption_pass AS pass, i.reencryption_checked_pass AS checked_pass, \
                count(*) FILTER (WHERE p.finished_at IS NULL) AS unfinished, \
                COALESCE(sum(p.resealed), 0)::bigint AS resealed, \
                COALESCE(sum(p.unreadable), 0)::bigint AS unreadable, \
                count(*) FILTER (WHERE p.unregistered) AS unregistered, \
                extract(epoch FROM now() - max(p.finished_at))::float8 AS rested \
         FROM encryption_installation i CROSS JOIN encryption_progress p \
         GROUP BY i.reencryption_pass, i.reencryption_checked_pass",
    ))
    .one(db)
    .await
    .map_err(failed)?;
    let Some(state) = state else {
        return Ok(Step::Busy);
    };
    if state.unfinished > 0 {
        return Ok(Step::Busy);
    }
    // Less than nothing means that the clock was set back: a pass too many finds
    // little to do, and waiting for the clock could take for ever.
    let rested = |pause: Duration| {
        state
            .rested
            .is_none_or(|seconds| seconds < 0.0 || seconds >= pause.as_secs_f64())
    };
    if state.resealed > 0 {
        if rested(BETWEEN_PASSES) {
            begin_pass(db, state.pass).await.map_err(failed)?;
            return Ok(Step::Worked);
        }
        return Ok(Step::PassEnded);
    }
    if state.checked_pass != state.pass {
        let elsewhere = columns_of_the_pass(db).await.map_err(failed)?;
        let check = verify_stored_values(db, encryption, &elsewhere, rest).await?;
        report(db, state.pass, &check).await.map_err(failed)?;
        return Ok(Step::Worked);
    }
    if state.unreadable > 0 || state.unregistered > 0 {
        if rested(BETWEEN_LOOKS_AT_UNREADABLE) {
            begin_pass(db, state.pass).await.map_err(failed)?;
            return Ok(Step::Worked);
        }
        return Ok(Step::Incomplete);
    }
    let finished = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_installation SET reencrypted_at = now(), checked_at = now() \
             WHERE id = $1 AND reencryption_pass = $2 AND reencryption_checked_pass = $2 \
               AND reencrypted_at IS NULL \
               AND NOT EXISTS (SELECT 1 FROM encryption_progress \
                               WHERE finished_at IS NULL OR resealed > 0 OR unreadable > 0 \
                                  OR unregistered)",
            [encryption_installation::ROW_ID.into(), state.pass.into()],
        ))
        .await
        .map_err(failed)?
        .rows_affected();
    if finished == 1 {
        info!(
            "The stored values of every registered column open and are sealed with the data keys"
        );
        return Ok(Step::Finished);
    }
    // Another process finished it, or found more to do.
    Ok(Step::Busy)
}

/// Name what `check` found in the progress of `pass`, and that the pass was
/// checked, unless another one has begun.
async fn report(
    db: &DatabaseConnection,
    pass: i32,
    check: &StoredValuesCheck,
) -> Result<(), DbErr> {
    let transaction = db.begin().await?;
    let current = encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .filter(encryption_installation::Column::ReencryptionPass.eq(pass))
        .lock_exclusive()
        .one(&transaction)
        .await?;
    if current.is_none() {
        return transaction.rollback().await;
    }
    for values in &check.unreadable {
        warn!(%values, "No key of this server opens these values; they stay as they are");
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE encryption_progress \
                 SET unreadable = $3, unreadable_rows = $4, finished_at = now(), updated_at = now() \
                 WHERE table_name = $1 AND column_name = $2",
                [
                    values.table.as_str().into(),
                    values.column.as_str().into(),
                    values.rows.into(),
                    serde_json::json!(values.row_ids).into(),
                ],
            ))
            .await?;
    }
    transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_installation SET reencryption_checked_pass = $2 WHERE id = $1",
            [encryption_installation::ROW_ID.into(), pass.into()],
        ))
        .await?;
    for name in &check.unregistered {
        let Some((table, column)) = name.split_once('.') else {
            continue;
        };
        warn!(
            table,
            column,
            "This column holds sealed values and is on no list, so they were not sealed again and \
             still need the key that sealed them"
        );
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO encryption_progress \
                     (table_name, column_name, unregistered, finished_at, updated_at) \
                 VALUES ($1, $2, true, now(), now()) \
                 ON CONFLICT (table_name, column_name) DO UPDATE \
                     SET unregistered = true, finished_at = now(), updated_at = now()",
                [table.into(), column.into()],
            ))
            .await?;
    }
    transaction.commit().await
}

#[derive(Debug, Default)]
struct Batch {
    total: Option<i64>,
    looked_at: i64,
    resealed: i64,
    /// The primary keys of the rows with a value no key opens.
    unreadable: Vec<String>,
    /// Where the next batch starts; `None` at the end of the column.
    next: Option<String>,
}

impl Batch {
    /// The column is not there.
    fn end() -> Self {
        Self {
            total: Some(0),
            ..Self::default()
        }
    }
}

/// Rows that hold a sealed value, and with `active` only those the active keys
/// did not seal for this column.
pub(crate) struct Filter {
    pub(crate) sql: String,
    pub(crate) values: Vec<Value>,
}

impl Filter {
    pub(crate) fn new(
        column: &EncryptedColumn,
        active: Option<&dyn Fn(KeyPurpose) -> Option<KeyId>>,
    ) -> Option<Self> {
        let name = quoted(column.column);
        let mut values: Vec<Value> = Vec::new();
        let sealed_by_active = |purpose, marker: &str| {
            let id = active.and_then(|active| active(purpose))?;
            let place = column
                .place(None)
                .map_or_else(String::new, |place| format!("{place}:"));
            Some(format!("{marker}{DATA_KEY_PREFIX}{id}:{place}"))
        };
        let whole = |form: Form, values: &mut Vec<Value>| {
            let mut parts = vec![format!("{name} <> ''")];
            let marker = match form {
                Form::Marked(marker) => {
                    values.push(marker.into());
                    parts.push(format!("starts_with({name}, ${})", values.len()));
                    marker
                }
                Form::Sealed | Form::SealedOrPlain => "",
            };
            if let Some(prefix) = sealed_by_active(column.purpose, marker) {
                values.push(prefix.into());
                parts.push(format!("NOT starts_with({name}, ${})", values.len()));
            }
            parts.join(" AND ")
        };
        let sql = match column.placement {
            Placement::Whole(form) => whole(form, &mut values),
            Placement::WhenTrue(flag) => {
                format!("{} AND {}", quoted(flag), whole(Form::Sealed, &mut values))
            }
            // Which value inside is sealed how is decided on the document; this
            // only leaves out rows that cannot hold one.
            Placement::Json(fields) => {
                let names = fields.iter().map(|field| match field.form {
                    Form::Marked(marker) => Some(marker.to_string()),
                    Form::Sealed | Form::SealedOrPlain => field
                        .path
                        .iter()
                        .rev()
                        .find(|key| **key != ANY_KEY)
                        .map(|key| format!("\"{key}\"")),
                });
                let names: Option<std::collections::BTreeSet<String>> = names.collect();
                match names {
                    Some(names) if !names.is_empty() => {
                        let mut parts = Vec::new();
                        for name_in_document in names {
                            values.push(name_in_document.into());
                            parts.push(format!("position(${} in {name}::text) > 0", values.len()));
                        }
                        format!("({})", parts.join(" OR "))
                    }
                    // Every value of a document can be sealed, whatever its name.
                    Some(_) | None => format!("{name} IS NOT NULL"),
                }
            }
        };
        (!sql.is_empty()).then_some(Self { sql, values })
    }
}

pub(crate) fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// A column of a table's primary key.
#[derive(Debug, FromQueryResult)]
pub(crate) struct KeyColumn {
    pub(crate) name: String,
    data_type: String,
}

pub(crate) async fn primary_key(
    db: &impl ConnectionTrait,
    table: &str,
) -> Result<Vec<KeyColumn>, DbErr> {
    KeyColumn::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT a.attname::text AS name, format_type(a.atttypid, a.atttypmod) AS data_type \
         FROM pg_index i \
         CROSS JOIN LATERAL unnest(i.indkey::smallint[]) WITH ORDINALITY AS k(attnum, position) \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
         WHERE i.indrelid = to_regclass($1) AND i.indisprimary \
         ORDER BY k.position",
        [quoted(table).into()],
    ))
    .all(db)
    .await
}

pub(crate) async fn data_type(
    db: &impl ConnectionTrait,
    column: &EncryptedColumn,
) -> Result<Option<String>, DbErr> {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT format_type(atttypid, atttypmod) AS data_type FROM pg_attribute \
         WHERE attrelid = to_regclass($1) AND attname = $2 AND NOT attisdropped",
        [quoted(column.table).into(), column.column.into()],
    ))
    .await?
    .map(|row| row.try_get("", "data_type"))
    .transpose()
}

async fn batch(
    transaction: &DatabaseTransaction,
    encryption: &EncryptionService,
    column: &'static EncryptedColumn,
    progress: &encryption_progress::Model,
) -> Result<Batch, ReencryptionError> {
    let failed = |operation| {
        move |source| ReencryptionError::Column {
            operation,
            table: column.table,
            column: column.column,
            source,
        }
    };
    let key = primary_key(transaction, column.table)
        .await
        .map_err(failed("reading the primary key of"))?;
    if key.is_empty() {
        // The table is gone, or belongs to another release.
        return Ok(Batch::end());
    }
    let Some(data_type) = data_type(transaction, column)
        .await
        .map_err(failed("reading the type of"))?
    else {
        return Ok(Batch::end());
    };
    let ring = encryption.data_keys();
    let active = |purpose| ring.active(purpose).cloned();
    let Some(filter) = Filter::new(column, Some(&active)) else {
        return Ok(Batch::end());
    };
    let table = quoted(column.table);
    let value = quoted(column.column);

    let mut done = Batch::default();
    if progress.total.is_none() {
        let count = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!("SELECT count(*) AS total FROM {table} WHERE {}", filter.sql),
            filter.values.clone(),
        );
        let row = transaction
            .query_one(count)
            .await
            .map_err(failed("counting"))?;
        let total = row
            .map_or(Ok(0), |row| row.try_get("", "total"))
            .map_err(failed("counting"))?;
        done.total = Some(total);
        if total == 0 {
            return Ok(done);
        }
    }

    let key_names: Vec<String> = key.iter().map(|column| quoted(&column.name)).collect();
    let mut values = filter.values;
    let after = progress
        .cursor
        .as_deref()
        .and_then(|cursor| serde_json::from_str::<Vec<String>>(cursor).ok())
        .filter(|cursor| cursor.len() == key.len());
    let after = after.map_or_else(String::new, |cursor| {
        let place = parameters(&key, cursor, &mut values);
        format!(" AND ({}) > ({place})", key_names.join(", "))
    });
    let mut selected: Vec<String> = key_names
        .iter()
        .enumerate()
        .map(|(index, name)| format!("{name}::text AS k{index}"))
        .collect();
    match column.binding {
        Binding::KeyOnly => {}
        Binding::ProjectKey => selected.extend([
            "project_id AS project_id".to_string(),
            "id::text AS project_key".to_string(),
        ]),
        Binding::Row(bound_to) => selected.push(format!("({bound_to})::text AS bound_to")),
    }
    let read = Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        page_of(
            &selected,
            &format!("{table}.{value}"),
            &format!("{table} WHERE {}{after}", filter.sql),
            &key_names,
            BATCH,
        ),
        values,
    );
    let rows = transaction
        .query_all(read)
        .await
        .map_err(failed("reading"))?;

    let mut last = None;
    let mut closed = BTreeMap::new();
    for row in &rows {
        let read = |name: &str| row.try_get::<String>("", name);
        let stored = read("stored").map_err(failed("reading"))?;
        let row_key = (0..key.len())
            .map(|index| read(&format!("k{index}")))
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed("reading"))?;
        let bound_to = match column.binding {
            Binding::KeyOnly => Some(Vec::new()),
            Binding::ProjectKey => Some(project_key_binding(
                row.try_get("", "project_id").map_err(failed("reading"))?,
                &read("project_key").map_err(failed("reading"))?,
            )),
            Binding::Row(_) => row
                .try_get::<Option<String>>("", "bound_to")
                .map_err(failed("reading"))?
                .map(String::into_bytes),
        };
        done.looked_at += 1;
        match resealed(encryption, column, &stored, bound_to.as_deref())? {
            Resealed::Nothing => {}
            Resealed::Unreadable => {
                closed.insert(row_key.join(","), digest(&stored));
            }
            Resealed::Value(replacement) => {
                let replaced = replace(
                    transaction,
                    column,
                    &key,
                    &row_key,
                    &data_type,
                    &stored,
                    &replacement,
                )
                .await?;
                if !replaced {
                    debug!(
                        table = column.table,
                        column = column.column,
                        "A value changed while it was sealed again; the change stands"
                    );
                }
                // Counted either way: another pass then looks at the change.
                done.resealed += 1;
            }
        }
        last = Some(row_key);
    }
    let accepted = accepted(transaction, column, &closed)
        .await
        .map_err(failed("reading what is accepted of"))?;
    done.unreadable
        .extend(closed.into_keys().filter(|id| !accepted.contains(id)));
    // Rows may be left also when these are few, because they were large.
    done.next = last.and_then(|key| serde_json::to_string(&key).ok());
    Ok(done)
}

/// The next rows of `from` in the order of their key: `limit` of them at most, and
/// no more than [`PAGE_BYTES`] of values besides the first one. None is the end.
/// Each of `selected` is `<expression> AS <name>`.
pub(crate) fn page_of(
    selected: &[String],
    value: &str,
    from: &str,
    key: &[String],
    limit: u64,
) -> String {
    let key = key.join(", ");
    let names: Vec<&str> = selected
        .iter()
        .filter_map(|column| column.rsplit_once(" AS "))
        .map(|(_, name)| name)
        .collect();
    // The size is known without reading the value.
    format!(
        "SELECT {}, value_of_page::text AS stored FROM ( \
             SELECT {}, {value} AS value_of_page, \
                    row_number() OVER by_key AS place_in_page, \
                    sum(pg_column_size({value})) OVER by_key AS size_of_page \
             FROM {from} WINDOW by_key AS (ORDER BY {key} ROWS UNBOUNDED PRECEDING) \
             ORDER BY {key} LIMIT {limit}) AS page \
         WHERE place_in_page = 1 OR size_of_page <= {PAGE_BYTES} ORDER BY place_in_page",
        names.join(", "),
        selected.join(", ")
    )
}

/// `$n::type` for each key column, with its value.
pub(crate) fn parameters(key: &[KeyColumn], values: Vec<String>, all: &mut Vec<Value>) -> String {
    let mut places = Vec::new();
    for (column, value) in key.iter().zip(values) {
        all.push(value.into());
        places.push(format!("${}::text::{}", all.len(), column.data_type));
    }
    places.join(", ")
}

/// Store `replacement` where `stored` still is; whether it was.
pub(crate) async fn replace(
    transaction: &DatabaseTransaction,
    column: &'static EncryptedColumn,
    key: &[KeyColumn],
    row_key: &[String],
    data_type: &str,
    stored: &str,
    replacement: &str,
) -> Result<bool, ReencryptionError> {
    let failed = |source| ReencryptionError::Column {
        operation: "writing",
        table: column.table,
        column: column.column,
        source,
    };
    let value = quoted(column.column);
    let mut values: Vec<Value> = vec![replacement.into(), stored.into()];
    let place = parameters(key, row_key.to_vec(), &mut values);
    let key_names: Vec<String> = key.iter().map(|column| quoted(&column.name)).collect();
    let written = transaction
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "UPDATE {} SET {value} = $1::text::{data_type} \
                 WHERE ({}) = ({place}) AND {value}::text = $2 RETURNING {value}::text AS stored",
                quoted(column.table),
                key_names.join(", ")
            ),
            values,
        ))
        .await
        .map_err(failed)?;
    let Some(row) = written else {
        return Ok(false);
    };
    if row.try_get::<String>("", "stored").map_err(failed)? != replacement {
        return Err(ReencryptionError::NotStored {
            table: column.table,
            column: column.column,
            row: row_key.join(","),
        });
    }
    Ok(true)
}

#[derive(Debug, PartialEq, Eq)]
enum Resealed {
    /// The active keys sealed it already, or nothing in it is sealed.
    Nothing,
    /// No key here opens a value in it.
    Unreadable,
    Value(String),
}

/// One sealed value in a stored text, without its marker.
pub(crate) struct SealedPart {
    pub(crate) part: String,
    pub(crate) purpose: KeyPurpose,
    form: Form,
    /// The column it is to be sealed for; `None` where it is bound to its row.
    pub(crate) place: Option<String>,
}

impl SealedPart {
    /// Some rows hold it unsealed: one that does not open may just be that,
    /// whatever it looks like, unless it names a key of this installation.
    pub(crate) fn may_be_plain(&self, encryption: &EncryptionService) -> bool {
        self.form == Form::SealedOrPlain && !encryption.is_sealed_here(&self.part)
    }

    /// Whether what it opened to is a sealed value again. A release from before
    /// data keys does not know `tk1:` and took such a value for a plain one, which
    /// it then encrypted. It opens, and not to the secret.
    ///
    /// Any other text is what somebody entered, also one that looks like a sealed
    /// value, with the marker of its column or without: only opening it shows that
    /// it is one.
    pub(crate) fn is_sealed_twice(&self, encryption: &EncryptionService, plain: &[u8]) -> bool {
        let Ok(plain) = std::str::from_utf8(plain) else {
            return false;
        };
        let marked = match self.form {
            Form::Marked(marker) => plain.strip_prefix(marker),
            Form::Sealed | Form::SealedOrPlain => None,
        };
        let inner = match marked {
            Some(inner) => inner,
            None if EncryptionService::is_sealed_with_data_key(plain) => plain,
            None => return false,
        };
        encryption
            .decrypt(inner)
            .map(zeroize::Zeroizing::new)
            .is_ok()
    }

    /// Whether it says it was sealed for another column than it is in. Somebody
    /// moved it, and what it opens to is not what belongs here.
    pub(crate) fn is_misplaced(&self, encryption: &EncryptionService) -> bool {
        if self.may_be_plain(encryption) {
            return false;
        }
        match EncryptionService::place_of(&self.part) {
            Ok(Some(place)) => self.place.as_deref() != Some(place),
            Ok(None) | Err(_) => false,
        }
    }
}

/// Whether `text` has the form of a sealed value, whichever key it was.
pub(crate) fn looks_sealed(text: &str) -> bool {
    EncryptionService::is_sealed_with_data_key(text)
        || base64::Engine::decode(&base64::engine::general_purpose::STANDARD, text)
            .is_ok_and(|bytes| bytes.len() >= SEALED_OVERHEAD)
}

/// The sealed values in `stored`; `None` when it is not the document it should
/// be.
pub(crate) fn sealed_parts(column: &EncryptedColumn, stored: &str) -> Option<Vec<SealedPart>> {
    let mut sealed = Vec::new();
    let mut add = |form: Form, field: Option<&JsonField>, part: &str| {
        sealed.push(SealedPart {
            part: part.to_string(),
            purpose: field
                .and_then(|field| field.purpose)
                .unwrap_or(column.purpose),
            form,
            place: column.place(field),
        });
    };
    match column.placement {
        Placement::Whole(form) => {
            if let Some(part) = form.sealed_part(stored) {
                add(form, None, part);
            }
        }
        Placement::WhenTrue(_) => add(Form::Sealed, None, stored),
        Placement::Json(fields) => {
            let document = serde_json::from_str(stored).ok()?;
            for field in fields {
                for part in field.sealed(&document) {
                    add(field.form, Some(field), part);
                }
            }
        }
    }
    Some(sealed)
}

/// `stored` with every value in it sealed by the active key of its purpose, for
/// the column it is in. The rest of the text stays as it is, to the byte.
fn resealed(
    encryption: &EncryptionService,
    column: &'static EncryptedColumn,
    stored: &str,
    bound_to: Option<&[u8]>,
) -> Result<Resealed, ReencryptionError> {
    let Some(sealed) = sealed_parts(column, stored) else {
        return Ok(Resealed::Unreadable);
    };
    let ring = encryption.data_keys();
    let mut replacement = stored.to_string();
    let mut unreadable = false;
    for sealed in &sealed {
        let Some(active) = ring.active(sealed.purpose) else {
            continue;
        };
        if sealed.is_misplaced(encryption) {
            unreadable = true;
            continue;
        }
        let part = sealed.part.as_str();
        // Its project's key seals it, which the column with those keys covers.
        if matches!(column.binding, Binding::Row(_)) && part.starts_with(PROJECT_KEY_PREFIX) {
            continue;
        }
        let is_placed =
            EncryptionService::place_of(part).is_ok_and(|place| place == sealed.place.as_deref());
        if is_placed
            && EncryptionService::data_key_of(part).is_ok_and(|id| id.as_ref() == Some(active))
        {
            continue;
        }
        let Some(bound_to) = bound_to else {
            // What it belongs to is gone.
            unreadable = true;
            continue;
        };
        let plain = match encryption.decrypt_with_aad(part, bound_to) {
            Ok(plain) => zeroize::Zeroizing::new(plain),
            Err(_) => {
                unreadable |= !sealed.may_be_plain(encryption);
                continue;
            }
        };
        if sealed.is_sealed_twice(encryption, &plain) {
            unreadable = true;
            continue;
        }
        let failed = |source| ReencryptionError::Seal {
            table: column.table,
            column: column.column,
            source,
        };
        let (new, opened) = match &sealed.place {
            Some(place) => {
                let new = encryption.encrypt_in(place, &plain).map_err(failed)?;
                let opened = encryption.decrypt_in(place, &new);
                (new, opened)
            }
            None => {
                let new = encryption
                    .encrypt_for_with_aad(sealed.purpose, &plain, bound_to)
                    .map_err(failed)?;
                let opened = encryption.decrypt_with_aad(&new, bound_to);
                (new, opened)
            }
        };
        if *opened.map(zeroize::Zeroizing::new).map_err(failed)? != *plain {
            return Err(failed(EncryptionError::Decrypt));
        }
        // Base64 with a random nonce: it occurs only where this value is, or
        // where it was copied to in the same document. JSON writes it as it is.
        replacement = replacement.replace(part, &new);
    }
    Ok(if replacement != stored {
        Resealed::Value(replacement)
    } else if unreadable {
        Resealed::Unreadable
    } else {
        Resealed::Nothing
    })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod typed_texts_tests;
#[cfg(test)]
mod unclear_key_tests;
