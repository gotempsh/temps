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
//! - a value no key opens stays as it is and is counted.
//!
//! Values of both kinds stay readable throughout, so the work can stop anywhere:
//! at a restart it goes on after the last batch, and a batch done twice finds
//! nothing left to do. Several processes can work on it, each on a column of its
//! own. Passes repeat until one finds nothing, because a process that has not
//! noticed the new keys yet, or that writes back a row it read earlier, can
//! store a value sealed the old way behind the job's back.
//!
//! One batch is a few rows, with a pause after it that grows with the time it
//! took, so the job uses a small part of one connection.

use std::time::Duration;

use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
    DbErr, EntityTrait, FromQueryResult, IntoActiveModel, QueryOrder, QuerySelect, Set, Statement,
    TransactionTrait, Value,
};
use temps_core::data_keys::{KeyId, KeyPurpose, DATA_KEY_PREFIX};
use temps_core::project_key_binding;
use temps_core::stored_encryption::{
    Binding, EncryptedColumn, Form, Placement, ANY_KEY, ENCRYPTED_COLUMNS,
};
use temps_core::{EncryptionError, EncryptionService};
use temps_entities::{encryption_installation, encryption_progress};
use tracing::{debug, info, warn};

/// Rows in one batch.
const BATCH: u64 = 20;
/// Between a pass that found something and the next: longer than a process
/// needs to notice new keys.
const BETWEEN_PASSES: Duration = Duration::from_secs(180);
/// How often to look whether there is something to do.
const IDLE: Duration = Duration::from_secs(60);
/// The job works this small a part of the time.
const REST_FACTOR: u32 = 4;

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
}

/// What one batch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// This installation does not seal with data keys, or not yet.
    NotStarted,
    /// Every value is sealed with the active keys.
    Finished,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableValues {
    pub table: String,
    pub column: String,
    pub rows: i64,
}

/// Do the work until the runtime ends.
pub async fn run(
    db: std::sync::Arc<DatabaseConnection>,
    encryption: std::sync::Arc<EncryptionService>,
) {
    loop {
        let started = tokio::time::Instant::now();
        let pause = match step(db.as_ref(), &encryption).await {
            Ok(Step::NotStarted | Step::Finished | Step::Busy) => IDLE,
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
    for column in ENCRYPTED_COLUMNS {
        let Some(filter) = Filter::new(column, None) else {
            continue;
        };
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

/// Look at one batch of one column.
pub async fn step(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<Step, ReencryptionError> {
    let progress = |operation| move |source| ReencryptionError::Progress { operation, source };
    let ring = encryption.data_keys();
    if ring.active(KeyPurpose::ProviderCredentials).is_none() {
        return Ok(Step::NotStarted);
    }
    let installation = encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .one(db)
        .await
        .map_err(progress("reading"))?;
    match installation {
        Some(row) if row.reencrypted_at.is_some() => return Ok(Step::Finished),
        Some(row) if row.reencryption_pass == 0 => {
            begin_pass(db, 0).await.map_err(progress("starting"))?;
            info!("Sealing stored values again with the data keys");
            return Ok(Step::Worked);
        }
        Some(_) => {}
        None => return Ok(Step::NotStarted),
    }

    let transaction = db.begin().await.map_err(progress("locking"))?;
    // Nothing else may wait long for this job.
    transaction
        .execute_unprepared("SET LOCAL lock_timeout = '2s'; SET LOCAL statement_timeout = '60s'")
        .await
        .map_err(progress("locking"))?;
    let claimed = encryption_progress::Entity::find()
        .filter_unfinished()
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
        return end_pass(db).await.map_err(progress("finishing"));
    };
    let column = ENCRYPTED_COLUMNS
        .iter()
        .find(|column| column.table == row.table_name && column.column == row.column_name);
    let done = match column {
        Some(column) => batch(&transaction, encryption, column, &row).await?,
        // Registered by another release.
        None => Batch::end(),
    };
    let now = chrono::Utc::now();
    let mut update = row.clone().into_active_model();
    update.total = Set(done.total.or(row.total));
    update.looked_at = Set(row.looked_at + done.looked_at);
    update.resealed = Set(row.resealed + done.resealed);
    update.unreadable = Set(row.unreadable + done.unreadable);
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
        columns: rows.len(),
        columns_done: rows.iter().filter(|row| row.finished_at.is_some()).count(),
        total: rows.iter().filter_map(|row| row.total).sum(),
        looked_at: rows.iter().map(|row| row.looked_at).sum(),
        resealed: rows.iter().map(|row| row.resealed).sum(),
        unreadable: rows
            .into_iter()
            .filter(|row| row.unreadable > 0)
            .map(|row| UnreadableValues {
                table: row.table_name,
                column: row.column_name,
                rows: row.unreadable,
            })
            .collect(),
    }))
}

trait Unfinished {
    fn filter_unfinished(self) -> Self;
}

impl Unfinished for sea_orm::Select<encryption_progress::Entity> {
    fn filter_unfinished(self) -> Self {
        use sea_orm::{ColumnTrait, QueryFilter};
        self.filter(encryption_progress::Column::FinishedAt.is_null())
    }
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
        let updated_at = chrono::Utc::now();
        encryption_progress::Entity::insert_many(ENCRYPTED_COLUMNS.iter().map(|column| {
            encryption_progress::ActiveModel {
                table_name: Set(column.table.to_string()),
                column_name: Set(column.column.to_string()),
                cursor: Set(None),
                total: Set(None),
                looked_at: Set(0),
                resealed: Set(0),
                unreadable: Set(0),
                finished_at: Set(None),
                updated_at: Set(updated_at),
            }
        }))
        .exec_without_returning(&transaction)
        .await?;
    }
    transaction.commit().await
}

/// Nothing is left to claim: finished, unless this pass sealed something.
async fn end_pass(db: &DatabaseConnection) -> Result<Step, DbErr> {
    #[derive(FromQueryResult)]
    struct State {
        pass: i32,
        unfinished: i64,
        resealed: i64,
        unreadable: i64,
        latest: Option<temps_core::DBDateTime>,
    }
    let state = State::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT i.reencryption_pass AS pass, \
                count(*) FILTER (WHERE p.finished_at IS NULL) AS unfinished, \
                COALESCE(sum(p.resealed), 0)::bigint AS resealed, \
                COALESCE(sum(p.unreadable), 0)::bigint AS unreadable, \
                max(p.finished_at) AS latest \
         FROM encryption_installation i CROSS JOIN encryption_progress p \
         GROUP BY i.reencryption_pass",
    ))
    .one(db)
    .await?;
    let Some(state) = state else {
        return Ok(Step::Busy);
    };
    if state.unfinished > 0 {
        return Ok(Step::Busy);
    }
    if state.resealed > 0 {
        let rested = state.latest.is_none_or(|latest| {
            (chrono::Utc::now() - latest)
                .to_std()
                .is_ok_and(|since| since >= BETWEEN_PASSES)
        });
        if rested {
            begin_pass(db, state.pass).await?;
            return Ok(Step::Worked);
        }
        return Ok(Step::PassEnded);
    }
    let finished = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE encryption_installation SET reencrypted_at = now() \
             WHERE id = $1 AND reencryption_pass = $2 AND reencrypted_at IS NULL",
            [encryption_installation::ROW_ID.into(), state.pass.into()],
        ))
        .await?
        .rows_affected();
    if finished == 1 {
        if state.unreadable > 0 {
            warn!(
                unreadable = state.unreadable,
                "Stored values are sealed with the data keys, except some that no key opens"
            );
        } else {
            info!("Every stored value is sealed with the data keys");
        }
    }
    Ok(Step::Finished)
}

#[derive(Debug, Default)]
struct Batch {
    total: Option<i64>,
    looked_at: i64,
    resealed: i64,
    unreadable: i64,
    /// Where the next batch starts; `None` at the end of the column.
    next: Option<String>,
}

impl Batch {
    fn end() -> Self {
        Self::default()
    }
}

/// Rows that hold a sealed value, and with `active` only those the active keys
/// did not seal.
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
            Some(format!("{marker}{DATA_KEY_PREFIX}{id}:"))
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
                let names = fields.iter().filter_map(|field| match field.form {
                    Form::Marked(marker) => Some(marker.to_string()),
                    Form::Sealed | Form::SealedOrPlain => field
                        .path
                        .iter()
                        .rev()
                        .find(|key| **key != ANY_KEY)
                        .map(|key| format!("\"{key}\"")),
                });
                let mut parts = Vec::new();
                for name_in_document in names {
                    values.push(name_in_document.into());
                    parts.push(format!("position(${} in {name}::text) > 0", values.len()));
                }
                format!("({})", parts.join(" OR "))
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
struct KeyColumn {
    name: String,
    data_type: String,
}

async fn primary_key(db: &impl ConnectionTrait, table: &str) -> Result<Vec<KeyColumn>, DbErr> {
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

async fn data_type(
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
    let selected: Vec<String> = key_names
        .iter()
        .enumerate()
        .map(|(index, name)| format!("{name}::text AS k{index}"))
        .collect();
    let read = Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!(
            "SELECT {}, {value}::text AS stored{} FROM {table} WHERE {}{after} \
             ORDER BY {} LIMIT {BATCH}",
            selected.join(", "),
            match column.binding {
                Binding::ProjectKey => ", project_id, id::text AS project_key",
                Binding::KeyOnly | Binding::Row(_) => "",
            },
            filter.sql,
            key_names.join(", ")
        ),
        values,
    );
    let rows = transaction
        .query_all(read)
        .await
        .map_err(failed("reading"))?;

    let mut last = None;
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
            Binding::Row(_) => None,
        };
        done.looked_at += 1;
        match resealed(encryption, column, &stored, bound_to.as_deref())? {
            Resealed::Nothing => {}
            Resealed::Unreadable => done.unreadable += 1,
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
    if rows.len() as u64 == BATCH {
        done.next = last.and_then(|key| serde_json::to_string(&key).ok());
    }
    Ok(done)
}

/// `$n::type` for each key column, with its value.
fn parameters(key: &[KeyColumn], values: Vec<String>, all: &mut Vec<Value>) -> String {
    let mut places = Vec::new();
    for (column, value) in key.iter().zip(values) {
        all.push(value.into());
        places.push(format!("${}::text::{}", all.len(), column.data_type));
    }
    places.join(", ")
}

/// Store `replacement` where `stored` still is; whether it was.
async fn replace(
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

/// `stored` with every value in it sealed by the active key of its purpose. The
/// rest of the text stays as it is, to the byte.
fn resealed(
    encryption: &EncryptionService,
    column: &'static EncryptedColumn,
    stored: &str,
    bound_to: Option<&[u8]>,
) -> Result<Resealed, ReencryptionError> {
    let mut sealed: Vec<(String, KeyPurpose, bool)> = Vec::new();
    let mut add = |form: Form, purpose, part: &str| {
        sealed.push((part.to_string(), purpose, form == Form::SealedOrPlain));
    };
    match column.placement {
        Placement::Whole(form) => {
            if let Some(part) = form.sealed_part(stored) {
                add(form, column.purpose, part);
            }
        }
        Placement::WhenTrue(_) => add(Form::Sealed, column.purpose, stored),
        Placement::Json(fields) => {
            let Ok(document) = serde_json::from_str(stored) else {
                return Ok(Resealed::Unreadable);
            };
            for field in fields {
                for part in field.sealed(&document) {
                    add(field.form, field.purpose.unwrap_or(column.purpose), part);
                }
            }
        }
    }

    let ring = encryption.data_keys();
    let mut replacement = stored.to_string();
    let mut unreadable = false;
    for (part, purpose, may_be_plain) in sealed {
        let Some(active) = ring.active(purpose) else {
            continue;
        };
        if EncryptionService::data_key_of(&part).is_ok_and(|id| id.as_ref() == Some(active)) {
            continue;
        }
        let Some(bound_to) = bound_to else {
            // Sealed with a key of its owner's, which the project key column
            // covers; anything else needs the installation key.
            unreadable |= !part.starts_with("pk1:");
            continue;
        };
        let plain = match encryption.decrypt_with_aad(&part, bound_to) {
            Ok(plain) => zeroize::Zeroizing::new(plain),
            Err(_) => {
                unreadable |= !may_be_plain || part.starts_with(DATA_KEY_PREFIX);
                continue;
            }
        };
        let failed = |source| ReencryptionError::Seal {
            table: column.table,
            column: column.column,
            source,
        };
        let new = encryption
            .encrypt_for_with_aad(purpose, &plain, bound_to)
            .map_err(failed)?;
        let opened = encryption
            .decrypt_with_aad(&new, bound_to)
            .map(zeroize::Zeroizing::new)
            .map_err(failed)?;
        if *opened != *plain {
            return Err(failed(EncryptionError::Decrypt));
        }
        // Base64 with a random nonce: it occurs only where this value is, and
        // JSON writes it as it is.
        replacement = replacement.replace(&part, &new);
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
