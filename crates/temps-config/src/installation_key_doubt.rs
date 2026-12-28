// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What Temps may do with an encryption key that is not known to be the right
//! one.
//!
//! A start that cannot tell leaves a row in `encryption_key_doubts`: which key,
//! what was stored then, so that nothing sealed later passes for proof, and what
//! an administrator is told. The row goes when a key is recorded as the
//! installation's own.
//!
//! Two questions follow from it:
//!
//! - [`installation_key_is_recorded`]: before Temps, on its own, replaces a
//!   stored plain value with an encrypted one. The value can be read now, and
//!   could not once the right key is back.
//! - [`installation_key_is_doubted`]: before Temps makes key material that has
//!   to last, such as the cluster CA.
//!
//! Both compare the key of this process with the record every time, so a file
//! that is swapped after the right key was recorded is noticed as well, also by
//! a server an administrator started in spite of it.

use std::collections::HashSet;

use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};
use temps_core::data_keys::KeyPurpose;
use temps_core::key_provider::KeyProvider;
use temps_core::saves::Saves;
use temps_core::EncryptionService;
use temps_entities::{encryption_data_key_wraps, encryption_data_keys, encryption_key_doubts};

use crate::installation_key_check::{RememberedValues, Unclear, ValueId, NONCE_LENGTH};

/// Whether the key of this process is on record as the one this installation
/// uses. Only then may Temps encrypt stored values nobody just entered.
///
/// It is recorded at the start, once it was seen to open what is stored or
/// there was nothing stored yet.
pub async fn installation_key_is_recorded(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<bool, DbErr> {
    Ok(recorded_keys(db).await?.contains(&own_key(encryption)))
}

/// Whether the key of this process is not the installation's: another one is on
/// record, or none is and the last start could not tell whether it is the right
/// one.
pub async fn installation_key_is_doubted(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<bool, DbErr> {
    let status = status(db, encryption).await?;
    Ok(matches!(status, InstallationKeyStatus::DoesNotFit(_)))
}

/// Which values that do not open Temps may replace with new ones on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceableValues {
    /// Every one: the key is the installation's, so nothing opens them any more.
    All,
    /// None: another key may still open them.
    None,
    /// The key is in doubt, but opens some of the secrets people entered. These
    /// values are from before the doubt, so another key may open them. The others
    /// were made while the server ran with another key for a while.
    AllBut(HashSet<String>),
}

impl ReplaceableValues {
    /// Whether `stored`, as it is in the database, is one of them.
    pub fn allows(&self, encryption: &EncryptionService, stored: &str) -> bool {
        // It names the key that opens it. Only when that one is open here and does
        // not, nothing does.
        let is_open = match EncryptionService::data_key_of(stored) {
            Ok(None) => true,
            Ok(Some(id)) => *self == Self::All && encryption.data_keys().contains(&id),
            Err(_) => *self == Self::All,
        };
        if !is_open {
            return false;
        }
        match self {
            Self::All => true,
            Self::None => false,
            Self::AllBut(starts) => {
                let start: String = stored.chars().take(NONCE_LENGTH).collect();
                !starts.contains(&start)
            }
        }
    }
}

/// What of `column`, which holds values Temps can make again, it may replace when
/// the key of this process does not open it.
pub async fn replaceable_values(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
    table: &str,
    column: &str,
) -> Result<ReplaceableValues, DbErr> {
    let recorded = recorded_keys(db).await?;
    let own = own_key(encryption);
    if recorded.contains(&own) {
        return Ok(ReplaceableValues::All);
    }
    if !recorded.is_empty() || encryption.saves() != Saves::Open {
        return Ok(ReplaceableValues::None);
    }
    let Some(doubt) = before(db)
        .await?
        .filter(|doubt| doubt.key_refs.contains(&own))
    else {
        return Ok(ReplaceableValues::None);
    };
    Ok(doubt.values.map_or(ReplaceableValues::None, |values| {
        let of_column = values
            .into_iter()
            .filter(|(of, name, _)| of == table && name == column)
            .map(|(_, _, start)| start);
        ReplaceableValues::AllBut(of_column.collect())
    }))
}

pub(crate) fn own_key(encryption: &EncryptionService) -> String {
    encryption.local_key_provider().key_ref().to_string()
}

/// The key files the derivation key was wrapped with, by their fingerprint. A
/// wrap opens with the file of its fingerprint only.
pub(crate) async fn recorded_keys(db: &impl ConnectionTrait) -> Result<Vec<String>, DbErr> {
    encryption_data_key_wraps::Entity::find()
        .select_only()
        .column(encryption_data_key_wraps::Column::KeyRef)
        .distinct()
        .inner_join(encryption_data_keys::Entity)
        .filter(encryption_data_keys::Column::Purpose.eq(KeyPurpose::Derivation.as_str()))
        .filter(encryption_data_key_wraps::Column::KeyRef.starts_with("local:"))
        .into_tuple()
        .all(db)
        .await
}

/// What is known about the key of this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallationKeyStatus {
    /// It is on record as the installation's own.
    Confirmed,
    /// No start has judged it yet.
    NotConfirmed,
    /// Another one is on record, or the last start could not tell whether it is.
    /// Then that is known in detail.
    DoesNotFit(Option<Box<encryption_key_doubts::Model>>),
}

pub(crate) async fn status(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<InstallationKeyStatus, DbErr> {
    let recorded = recorded_keys(db).await?;
    if recorded.contains(&own_key(encryption)) {
        return Ok(InstallationKeyStatus::Confirmed);
    }
    if !recorded.is_empty() {
        return Ok(InstallationKeyStatus::DoesNotFit(None));
    }
    Ok(match current(db).await? {
        Some(doubt) => InstallationKeyStatus::DoesNotFit(Some(Box::new(doubt))),
        None => InstallationKeyStatus::NotConfirmed,
    })
}

/// The doubt an administrator should know about, if there is one.
pub(crate) async fn current(
    db: &impl ConnectionTrait,
) -> Result<Option<encryption_key_doubts::Model>, DbErr> {
    encryption_key_doubts::Entity::find_by_id(encryption_key_doubts::ROW_ID)
        .one(db)
        .await
}

/// What there was when the first key did not fit.
pub(crate) struct Before {
    /// Every value, or `None` when they were too many, or an earlier version noted
    /// only some.
    pub values: Option<HashSet<ValueId>>,
    /// The keys that did not fit since then.
    pub key_refs: Vec<String>,
}

/// A row as it is in the database, also one from before a column was added.
#[derive(serde::Deserialize)]
struct Noted {
    judged_by: Vec<RememberedValues>,
    key_refs: Vec<String>,
    #[serde(default)]
    remembers_all: bool,
}

pub(crate) async fn before(db: &impl ConnectionTrait) -> Result<Option<Before>, DbErr> {
    // `temps doctor` also looks at a database this release has not migrated.
    let table = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT to_regclass('encryption_key_doubts') IS NOT NULL AS found",
        ))
        .await?;
    if !table.map_or(Ok(false), |row| row.try_get("", "found"))? {
        return Ok(None);
    }
    let Some(row) = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT to_jsonb(encryption_key_doubts) AS noted FROM encryption_key_doubts \
             WHERE id = $1",
            [encryption_key_doubts::ROW_ID.into()],
        ))
        .await?
    else {
        return Ok(None);
    };
    let noted: Noted = serde_json::from_value(row.try_get("", "noted")?).map_err(json)?;
    Ok(Some(Before {
        values: noted.remembers_all.then(|| {
            let of_column = |seen: RememberedValues| {
                let (table, column) = (seen.table, seen.column);
                seen.starts
                    .into_iter()
                    .map(move |start| (table.clone(), column.clone(), start))
            };
            noted.judged_by.into_iter().flat_map(of_column).collect()
        }),
        key_refs: noted.key_refs,
    }))
}

fn json(error: serde_json::Error) -> DbErr {
    DbErr::Json(format!("encryption_key_doubts: {error}"))
}

/// Until the end of the transaction nobody else notes a doubt or decides one. The
/// table, because there may be no row yet. Taken before a key is stored.
pub(crate) async fn lock(transaction: &DatabaseTransaction) -> Result<(), DbErr> {
    transaction
        .execute_unprepared("LOCK TABLE encryption_key_doubts IN SHARE ROW EXCLUSIVE MODE")
        .await?;
    Ok(())
}

/// Remember that it is unclear whether the key is the right one. What there was
/// at the first doubt stays, and so does every key that did not fit since; what
/// an administrator is told is brought up to date.
///
/// Another control plane can start with another file at the same time, so what
/// it noted since the judgement stays too.
pub(crate) async fn note(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    unclear: &Unclear,
    values: Option<&[RememberedValues]>,
) -> Result<(), DbErr> {
    let txn = db.begin().await?;
    lock(&txn).await?;
    let earlier = current(&txn).await?;
    let mut key_refs: Vec<String> = earlier
        .map(|doubt| serde_json::from_value(doubt.key_refs))
        .transpose()
        .map_err(json)?
        .unwrap_or_default();
    let own = own_key(encryption);
    if !key_refs.contains(&own) {
        key_refs.push(own);
    }
    let count = |number: usize| i32::try_from(number).unwrap_or(i32::MAX);
    let now = chrono::Utc::now();
    let list = |names: &[String]| serde_json::to_value(names).map_err(json);
    encryption_key_doubts::Entity::insert(encryption_key_doubts::ActiveModel {
        id: Set(encryption_key_doubts::ROW_ID),
        key_refs: Set(list(&key_refs)?),
        judged_by: Set(serde_json::to_value(values.unwrap_or_default()).map_err(json)?),
        remembers_all: Set(values.is_some()),
        unopened_columns: Set(list(&unclear.columns)?),
        not_judged: Set(list(&unclear.not_judged)?),
        values_opened: Set(count(unclear.opened)),
        values_tried: Set(count(unclear.tried)),
        noted_at: Set(now),
        last_start_at: Set(now),
    })
    .on_conflict(
        OnConflict::column(encryption_key_doubts::Column::Id)
            .update_columns([
                encryption_key_doubts::Column::KeyRefs,
                encryption_key_doubts::Column::UnopenedColumns,
                encryption_key_doubts::Column::NotJudged,
                encryption_key_doubts::Column::ValuesOpened,
                encryption_key_doubts::Column::ValuesTried,
                encryption_key_doubts::Column::LastStartAt,
            ])
            .to_owned(),
    )
    .exec_without_returning(&txn)
    .await?;
    txn.commit().await
}

/// The key is recorded, so nothing is in doubt any more.
pub(crate) async fn clear(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    encryption_key_doubts::Entity::delete_many()
        .exec(db)
        .await?;
    Ok(())
}
