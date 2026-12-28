// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeps a secret from being stored without the key that opens it.
//!
//! Somebody can restore the database to a time before data keys while Temps runs.
//! Its keys are then in the memory of the running servers only, and what they
//! save is lost with the last of them. Three things keep that from happening, and
//! none of them needs anybody to know about it:
//!
//! - the database refuses such a value in the transaction that stores it, for
//!   every writer and every server: a trigger on each table with sealed values
//!   ([`guard_tables`], `sealed_value_has_its_key` in
//!   `m20261228_000005_sealed_value_guard`). The work that seals values again asks
//!   the same itself, once for each batch ([`keys_are_stored`]);
//! - each server looks every few seconds whether its keys are still there, each
//!   with the wrapped form a start needs ([`DataKeys::look_for_keys`]), and seals
//!   nothing while they are not. Whoever saves a secret is told, instead of finding
//!   out later. When the keys come back, it goes on by itself. What helps depends on
//!   the database ([`what_is_missing`]): one from another time is finished with a
//!   restart, and one that lacks its own keys needs them from a backup first;
//! - a restore brings the triggers back last, so a value can slip in while it is
//!   running. The server that sealed it still has the key, and seals it again with
//!   the installation key, as every other value of that database is
//!   ([`put_back`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, Statement,
};
use sea_orm::{QueryResult, TransactionTrait};
use temps_core::data_keys::{KeyId, KeyPurpose, StoredDataKeys};
use temps_core::key_provider::{InstallationId, KeyBinding, WrappedKey};
use temps_core::project_key_binding;
use temps_core::saves::Saves;
use temps_core::stored_encryption::{columns, Binding, EncryptedColumn, Form, Placement};
use temps_core::EncryptionService;
use tracing::{debug, error, info, warn};

use super::{database, installation_id, is_temporary, unwrap, DataKeyError, DataKeys, SEALING};
use crate::reencryption::{
    data_type, primary_key, quoted, replace, sealed_parts, ReencryptionError, BATCH_SETTINGS,
};

const FUNCTION: &str = "sealed_value_has_its_key";
/// How often a server looks whether its keys are still stored: one read by
/// primary key.
const BETWEEN_LOOKS: Duration = Duration::from_secs(5);
/// How many looks in a row, after the one that missed the keys, values that
/// slipped in are searched for: a request that had sealed one before can store it
/// a little later.
const SEARCHES: u32 = 12;
/// How long to wait for a table somebody works on, and how often.
const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '2s'";
/// What a connection that works can do, and how long it has for it.
const READ_KEYS: &str = "SELECT id FROM encryption_data_keys LIMIT 1";
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Values put back at once.
const AT_ONCE: u64 = 1000;

/// What a value sealed with a data key looks like in `column`: the whole of it is
/// the first group, and the id of its key the second. Without a backslash, which
/// PostgreSQL shows differently than it was given.
///
/// Where a text somebody entered can stand next to it or in its place, only one that
/// names the column counts.
fn sealed_in(column: &EncryptedColumn) -> String {
    let holds_texts = match column.placement {
        Placement::Json(_) | Placement::Whole(Form::SealedOrPlain | Form::Marked(_)) => true,
        Placement::Whole(Form::Sealed) | Placement::WhenTrue(_) => false,
    };
    format!(
        "(tk1:([0-9a-z]{{1,32}}):(?:{}[.]{}(?:/[^:]{{1,200}})?:){}[A-Za-z0-9+/]{{38,}}={{0,2}})",
        column.table,
        column.column,
        if holds_texts { "" } else { "?" }
    )
}

/// The column as the trigger is told of it, with the one that says whether its
/// value is sealed in this row.
fn guarded_name(column: &EncryptedColumn) -> String {
    match column.placement {
        Placement::WhenTrue(flag) => format!("{}|{flag}", column.column),
        Placement::Whole(_) | Placement::Json(_) => column.column.to_string(),
    }
}

/// A key this process uses, as it is stored now.
#[derive(FromQueryResult)]
struct InDatabase {
    id: String,
    purpose: String,
    check_value: String,
    /// What this process's key provider made of it.
    wrapped_key: Option<String>,
}

/// The trigger's arguments by column, for each table.
type Arguments = BTreeMap<String, BTreeMap<String, String>>;

async fn existing(db: &impl ConnectionTrait) -> Result<Arguments, DbErr> {
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            // Each argument ends in a zero byte.
            "SELECT c.relname::text AS table_name, encode(t.tgargs, 'escape') AS arguments \
             FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
             WHERE t.tgname = $1 AND t.tgenabled <> 'D' AND NOT c.relispartition \
               AND c.relnamespace = current_schema()::regnamespace",
            [FUNCTION.into()],
        ))
        .await?;
    let mut found = Arguments::new();
    for row in rows {
        let arguments: String = row.try_get("", "arguments")?;
        let arguments: Vec<&str> = arguments.split("\\000").collect();
        let of_table = found.entry(row.try_get("", "table_name")?).or_default();
        for [column, pattern] in arguments.as_chunks::<2>().0 {
            of_table.insert(column.to_string(), pattern.to_string());
        }
    }
    Ok(found)
}

/// Put the trigger on every table with sealed values that does not have it, or
/// has it for fewer columns; how many that were. A table of a program that has not
/// made it yet gets it the next time.
///
/// It is not part of a migration, because the tables of programs outside core
/// need it too.
pub async fn guard_tables(db: &DatabaseConnection) -> Result<usize, DbErr> {
    let existing = existing(db).await?;
    let mut wanted = Arguments::new();
    for column in columns() {
        let of_table = existing.get(column.table);
        let pattern = sealed_in(column);
        let is_guarded =
            of_table.is_some_and(|guarded| guarded.get(&guarded_name(column)) == Some(&pattern));
        if is_guarded || data_type(db, column).await?.is_none() {
            continue;
        }
        wanted
            .entry(column.table.to_string())
            // Another program may know columns of this table that this one does not.
            .or_insert_with(|| of_table.cloned().unwrap_or_default())
            .insert(guarded_name(column), pattern);
    }
    let mut failed = None;
    let tables = wanted.len();
    for (table, arguments) in wanted {
        if let Err(source) = guard(db, &table, &arguments).await {
            warn!(table, error = %source, "This table is not guarded yet");
            failed = Some(source);
        }
    }
    match failed {
        Some(source) => Err(source),
        None => Ok(tables),
    }
}

/// [`guard_tables`], for a start that must not go on without it: somebody working
/// on one of the tables is waited for, a few times.
pub(super) async fn guard_every_table(db: &DatabaseConnection) -> Result<(), DataKeyError> {
    for _ in 0..4 {
        if guard_tables(db).await.is_ok() {
            return Ok(());
        }
    }
    guard_tables(db)
        .await
        .map(|_| ())
        .map_err(database("guarding the tables with secrets before starting"))
}

async fn guard(
    db: &DatabaseConnection,
    table: &str,
    arguments: &BTreeMap<String, String>,
) -> Result<(), DbErr> {
    // Names and patterns have neither a quote nor a backslash.
    let arguments: Vec<String> = arguments
        .iter()
        .flat_map(|(column, pattern)| [format!("'{column}'"), format!("'{pattern}'")])
        .collect();
    let transaction = db.begin().await?;
    transaction.execute_unprepared(LOCK_TIMEOUT).await?;
    let table = quoted(table);
    transaction
        .execute_unprepared(&format!(
            "DROP TRIGGER IF EXISTS {FUNCTION} ON {table}; \
             CREATE TRIGGER {FUNCTION} BEFORE INSERT OR UPDATE ON {table} \
             FOR EACH ROW EXECUTE FUNCTION {FUNCTION}({})",
            arguments.join(", ")
        ))
        .await?;
    transaction.commit().await
}

/// Whether the keys this process seals with are all stored, each with a wrapped
/// form. Inside a transaction, they then stay until it ends.
pub(crate) async fn keys_are_stored(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<bool, DbErr> {
    let ring = encryption.data_keys();
    let active: Vec<&str> = ring.active_ids().map(KeyId::as_str).collect();
    if !have_tables(db).await? {
        return Ok(active.is_empty());
    }
    let stored = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT k.id FROM encryption_data_keys k \
             JOIN encryption_data_key_wraps w ON w.data_key_id = k.id \
             WHERE k.id = ANY(string_to_array($1, ',')) FOR KEY SHARE",
            [active.join(",").into()],
        ))
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "id"))
        // One that several providers protect is there several times.
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(stored.len() == active.len())
}

async fn have_tables(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    db.query_one(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT to_regclass('encryption_data_keys') IS NOT NULL \
                AND to_regclass('encryption_data_key_wraps') IS NOT NULL \
                AND to_regclass('encryption_installation') IS NOT NULL AS answer",
    ))
    .await?
    .map_or(Ok(false), |row| row.try_get("", "answer"))
}

/// Keys of this process are not in the database: whether it does without them, or
/// lacks them. It lacks them when it says that data keys seal, and has no key with
/// a wrapped form for one of their purposes, or when the row that says it is gone,
/// which every database has from its migrations on: then no start would succeed.
pub(crate) async fn what_is_missing(db: &impl ConnectionTrait) -> Result<StoredDataKeys, DbErr> {
    if !have_tables(db).await? {
        return Ok(StoredDataKeys::Gone);
    }
    let lacks = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT {SEALING} AND (SELECT count(DISTINCT k.purpose) \
                         FROM encryption_data_keys k \
                         JOIN encryption_data_key_wraps w ON w.data_key_id = k.id) < $1 AS answer \
                 FROM encryption_installation i"
            ),
            [(KeyPurpose::ALL.len() as i64).into()],
        ))
        .await?
        .map_or(Ok(true), |row| row.try_get::<bool>("", "answer"))?;
    Ok(if lacks {
        StoredDataKeys::Damaged
    } else {
        StoredDataKeys::Gone
    })
}

/// Stop or go on sealing, and say so once.
pub(crate) fn note(encryption: &EncryptionService, stored: StoredDataKeys) {
    if !encryption.set_stored_data_keys(stored) {
        return;
    }
    match stored {
        StoredDataKeys::Complete => {
            info!("The keys this server encrypts secrets with are in its database again");
        }
        StoredDataKeys::Gone => error!(
            "The keys this server encrypts secrets with are no longer in its database: it was \
             restored to an earlier time, or replaced, while Temps was running. No secret is \
             saved from now on, because nobody could read it after the next start. Finish the \
             restore, then restart Temps"
        ),
        StoredDataKeys::Damaged => error!(
            "A key this server encrypts secrets with, or its wrapped form, was deleted or changed \
             in the database. No secret is saved from now on, because nobody could read it after \
             the next start. Restore the rows of encryption_installation, encryption_data_keys \
             and encryption_data_key_wraps from a backup. Do not restart Temps before that: it still \
             has the keys, and goes on by itself when the rows are back"
        ),
    }
}

/// The wrapped keys this process opened, as they were stored. While they are
/// unchanged, looking at them again needs no call of the key provider.
#[derive(Default)]
pub(super) struct OpenedWraps(Mutex<HashMap<KeyId, OpenedWrap>>);

/// Everything that has to be as it was for the key to open again.
#[derive(PartialEq)]
struct OpenedWrap {
    installation: String,
    wrapped: String,
    check_value: String,
}

impl OpenedWrap {
    fn new(installation: &InstallationId, wrapped: &WrappedKey, check_value: &str) -> Self {
        Self {
            installation: installation.to_string(),
            wrapped: wrapped.as_str().to_string(),
            check_value: check_value.to_string(),
        }
    }
}

impl OpenedWraps {
    fn lock(&self) -> MutexGuard<'_, HashMap<KeyId, OpenedWrap>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The key `id` was opened from this.
    pub(super) fn note(
        &self,
        id: &KeyId,
        installation: &InstallationId,
        wrapped: &WrappedKey,
        check_value: &str,
    ) {
        let opened = OpenedWrap::new(installation, wrapped, check_value);
        self.lock().insert(id.clone(), opened);
    }

    fn has(
        &self,
        id: &KeyId,
        installation: &InstallationId,
        wrapped: &WrappedKey,
        check_value: &str,
    ) -> bool {
        self.lock().get(id) == Some(&OpenedWrap::new(installation, wrapped, check_value))
    }
}

impl DataKeys {
    /// Look whether the next start could open the keys that seal new values, and
    /// stop or go on sealing accordingly; whether it could.
    pub async fn look_for_keys(&self) -> Result<bool, DataKeyError> {
        let stored = self.in_database().await?;
        note(&self.encryption, stored);
        Ok(stored == StoredDataKeys::Complete)
    }

    async fn in_database(&self) -> Result<StoredDataKeys, DataKeyError> {
        let looking = || database("looking for");
        let db = self.db.as_ref();
        let ring = self.encryption.data_keys();
        let in_use = ring.in_use();
        if in_use.is_empty() {
            return Ok(StoredDataKeys::Complete);
        }
        if !have_tables(db).await.map_err(looking())? {
            return Ok(StoredDataKeys::Gone);
        }
        let ids: Vec<&str> = in_use.iter().map(KeyId::as_str).collect();
        let rows = InDatabase::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT k.id, k.purpose, k.check_value, w.wrapped_key \
             FROM encryption_data_keys k \
             LEFT JOIN encryption_data_key_wraps w ON w.data_key_id = k.id AND w.key_ref = $2 \
             WHERE k.id = ANY(string_to_array($1, ','))",
            [ids.join(",").into(), self.key_ref().as_str().into()],
        ))
        .all(db)
        .await
        .map_err(looking())?;
        if rows.len() < in_use.len() {
            return what_is_missing(db).await.map_err(looking());
        }
        let installation = match installation_id(db).await {
            Ok(installation) => installation,
            Err(DataKeyError::NoInstallationId) => return Ok(StoredDataKeys::Damaged),
            Err(error) => return Err(error),
        };
        for row in rows {
            let (Some(id), Some(purpose), Some(wrapped)) = (
                KeyId::parse(&row.id),
                KeyPurpose::parse(&row.purpose),
                row.wrapped_key.map(WrappedKey::new),
            ) else {
                return Ok(StoredDataKeys::Damaged);
            };
            if self
                .opened
                .has(&id, &installation, &wrapped, &row.check_value)
            {
                continue;
            }
            if !ring.matches_check_value(&id, &row.check_value) {
                return Ok(StoredDataKeys::Damaged);
            }
            let binding = KeyBinding::new(installation.clone(), id.clone(), purpose);
            match unwrap(self.provider.as_ref(), &wrapped, &row.check_value, &binding).await {
                Ok(_) => self
                    .opened
                    .note(&id, &installation, &wrapped, &row.check_value),
                Err(error) if is_temporary(&error) => return Err(error),
                Err(error) => {
                    debug!(%error, "A stored data key does not open any more");
                    return Ok(StoredDataKeys::Damaged);
                }
            }
        }
        Ok(StoredDataKeys::Complete)
    }

    /// Why this process stores no secret, while its keys cannot be opened from the
    /// database.
    pub fn missing(&self) -> Option<DataKeyError> {
        match self.encryption.stored_data_keys() {
            StoredDataKeys::Complete => None,
            StoredDataKeys::Gone => Some(DataKeyError::KeysGone),
            StoredDataKeys::Damaged => Some(DataKeyError::KeysDamaged),
        }
    }

    /// Do that until the runtime ends.
    pub(super) async fn keep_looking_for_keys(&self) {
        let mut missed = 0;
        loop {
            tokio::time::sleep(BETWEEN_LOOKS).await;
            match self.look_for_keys().await {
                Ok(true) => missed = 0,
                Ok(false) => {
                    if (1..=SEARCHES).contains(&missed) {
                        self.put_back_and_say().await;
                    }
                    missed += 1;
                }
                // The next look finds what is there by then.
                Err(error) => {
                    warn!(%error, "Could not look whether the data keys are stored");
                    replace_broken_connections(self.db.as_ref()).await;
                }
            }
        }
    }

    /// Not with another key file than the installation's: after the next start with
    /// the right one, nobody could read these secrets.
    pub(super) async fn put_back_and_say(&self) {
        if self.encryption.saves() != Saves::OnRecord {
            warn!(
                "This server's encryption_key file is not the one of this installation, so \
                 secrets saved here while the database was being restored stay unreadable. Put \
                 the original file back and enter them again"
            );
            return;
        }
        match put_back(self.db.as_ref(), &self.encryption).await {
            Ok(0) => {}
            Ok(values) => warn!(
                values,
                "These secrets were saved while the database was being restored, with keys it does \
                 not have. They are encrypted with this server's encryption key now, as the others \
                 are"
            ),
            Err(error) => {
                warn!(%error, "Could not look for secrets saved during the restore; it is tried \
                               again");
                replace_broken_connections(self.db.as_ref()).await;
            }
        }
    }
}

/// Close the idle connections that cannot read the keys, so that new ones are
/// opened. A restore that makes the TimescaleDB extension again leaves every open
/// connection unable to read any table, and the pool keeps them. The server could
/// then neither see that its keys are gone nor put back what it had saved.
async fn replace_broken_connections(db: &DatabaseConnection) {
    if !matches!(db, DatabaseConnection::SqlxPostgresPoolConnection(_)) {
        return;
    }
    let pool = db.get_postgres_connection_pool();
    // Kept until all were tried, or the same one would come again.
    let mut working = Vec::new();
    let mut closed = 0;
    while let Some(mut connection) = pool.try_acquire() {
        let read = sqlx::Executor::execute(&mut *connection, READ_KEYS);
        if matches!(tokio::time::timeout(READ_TIMEOUT, read).await, Ok(Ok(_))) {
            working.push(connection);
        } else {
            closed += 1;
            if let Err(error) = connection.close().await {
                debug!(%error, "A broken database connection was already closed");
            }
        }
    }
    if closed > 0 {
        info!(
            closed,
            "Replaced database connections that could not read any more"
        );
    }
}

/// Whether the database is from before data keys started: every value in it is
/// sealed with the installation key. A restore that is not finished yet does not
/// look like that: the tables are made before any row, and the row that says it is
/// written after the keys.
async fn is_from_before(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    let answer = |query: &'static str| async move {
        db.query_one(Statement::from_string(DatabaseBackend::Postgres, query))
            .await?
            .map_or(Ok(false), |row| row.try_get::<bool>("", "answer"))
    };
    if !answer(
        "SELECT to_regclass('encryption_installation') IS NOT NULL \
                AND to_regclass('encryption_data_keys') IS NOT NULL AS answer",
    )
    .await?
    {
        return answer("SELECT to_regclass('settings') IS NOT NULL AS answer").await;
    }
    // Columns can be missing in the database of an older release.
    answer(
        "SELECT to_jsonb(i) ->> 'sealing_from' IS NULL \
                AND to_jsonb(i) ->> 'sealing_began_at' IS NULL \
                AND NOT EXISTS (SELECT 1 FROM encryption_data_keys k \
                                WHERE k.purpose <> 'derivation') AS answer \
         FROM encryption_installation i",
    )
    .await
}

/// Seal the values that name a key which is stored nowhere, and which this process
/// still has, with the installation key; how many rows that were. Only in a
/// database that is from before data keys, where that is what a value looks like.
pub(crate) async fn put_back(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<u64, ReencryptionError> {
    let failed = |source| ReencryptionError::Progress {
        operation: "looking whether data keys had started for",
        source,
    };
    if encryption.stored_data_keys() != StoredDataKeys::Gone
        || !is_from_before(db).await.map_err(failed)?
    {
        return Ok(0);
    }
    let mut rows = 0;
    for column in columns() {
        rows += put_back_in(db, encryption, column).await?;
    }
    Ok(rows)
}

async fn put_back_in(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    column: &'static EncryptedColumn,
) -> Result<u64, ReencryptionError> {
    let failed = |operation| {
        move |source| ReencryptionError::Column {
            operation,
            table: column.table,
            column: column.column,
            source,
        }
    };
    let transaction = db.begin().await.map_err(failed("starting on"))?;
    transaction
        .execute_unprepared(BATCH_SETTINGS)
        .await
        .map_err(failed("starting on"))?;
    let key = primary_key(&transaction, column.table)
        .await
        .map_err(failed("reading the primary key of"))?;
    let data_type = data_type(&transaction, column)
        .await
        .map_err(failed("reading the type of"))?;
    let (Some(data_type), false) = (data_type, key.is_empty()) else {
        return Ok(0);
    };
    let value = quoted(column.column);
    let mut selected: Vec<String> = key
        .iter()
        .enumerate()
        .map(|(index, part)| format!("{}::text AS k{index}", quoted(&part.name)))
        .collect();
    selected.push(match column.binding {
        Binding::KeyOnly => "''::text AS bound_to".to_string(),
        Binding::ProjectKey => "project_id || '/' || id AS bound_to".to_string(),
        Binding::Row(bound_to) => format!("({bound_to})::text AS bound_to"),
    });
    let sealed_rows = match column.placement {
        Placement::WhenTrue(flag) => format!(" AND {}", quoted(flag)),
        Placement::Whole(_) | Placement::Json(_) => String::new(),
    };
    let names = encryption
        .data_keys()
        .active_ids()
        .map(|id| format!("tk1:{id}:"))
        .collect::<Vec<_>>();
    let found = transaction
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT {}, {value}::text AS stored FROM {} WHERE EXISTS ( \
                     SELECT 1 FROM unnest(string_to_array($1, ',')) AS named \
                     WHERE strpos({value}::text, named) > 0){sealed_rows} LIMIT {AT_ONCE}",
                selected.join(", "),
                quoted(column.table)
            ),
            [names.join(",").into()],
        ))
        .await
        .map_err(failed("reading"))?;
    let mut rows = 0;
    for row in &found {
        let read = |name: &str| row.try_get::<String>("", name);
        let row_key = (0..key.len())
            .map(|index| read(&format!("k{index}")))
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed("reading"))?;
        let stored = read("stored").map_err(failed("reading"))?;
        let Some(bound_to) = bound_to(column, row).map_err(failed("reading"))? else {
            continue;
        };
        let replacement = with_installation_key(encryption, column, &stored, &bound_to)?;
        if replacement != stored
            && replace(
                &transaction,
                column,
                &key,
                &row_key,
                &data_type,
                &stored,
                &replacement,
            )
            .await?
        {
            rows += 1;
        }
    }
    transaction.commit().await.map_err(failed("writing"))?;
    Ok(rows)
}

fn bound_to(column: &EncryptedColumn, row: &QueryResult) -> Result<Option<Vec<u8>>, DbErr> {
    let bound_to: Option<String> = row.try_get("", "bound_to")?;
    Ok(match column.binding {
        Binding::KeyOnly => Some(Vec::new()),
        Binding::ProjectKey => bound_to.and_then(|both| {
            let (project, key) = both.split_once('/')?;
            Some(project_key_binding(project.parse().ok()?, key))
        }),
        Binding::Row(_) => bound_to.map(String::into_bytes),
    })
}

/// `stored`, with the values this process sealed with a data key sealed with the
/// installation key instead.
fn with_installation_key(
    encryption: &EncryptionService,
    column: &'static EncryptedColumn,
    stored: &str,
    bound_to: &[u8],
) -> Result<String, ReencryptionError> {
    let mut replacement = stored.to_string();
    for sealed in sealed_parts(column, stored).unwrap_or_default() {
        if !EncryptionService::is_sealed_with_data_key(&sealed.part)
            || sealed.is_misplaced(encryption)
        {
            continue;
        }
        let Ok(plain) = encryption.decrypt_with_aad(&sealed.part, bound_to) else {
            continue;
        };
        let plain = zeroize::Zeroizing::new(plain);
        let new = encryption
            .encrypt_with_installation_key(&plain, bound_to)
            .map_err(|source| ReencryptionError::Seal {
                table: column.table,
                column: column.column,
                source,
            })?;
        replacement = replacement.replace(&sealed.part, &new);
    }
    Ok(replacement)
}

#[cfg(test)]
mod tests;
