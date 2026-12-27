// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What Temps may do with an encryption key that is not known to be the right
//! one.
//!
//! A start whose key does not open the stored secrets leaves a row in
//! `encryption_key_doubts`: which key, some values it did not open, so that
//! nothing sealed later passes for proof, and what an administrator is told.
//! The row goes when a key is recorded as the installation's own.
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

use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};
use temps_core::data_keys::KeyPurpose;
use temps_core::key_provider::KeyProvider;
use temps_core::EncryptionService;
use temps_entities::{encryption_data_key_wraps, encryption_data_keys, encryption_key_doubts};

use crate::installation_key_check::{Judgement, KeyEvidence, RememberedValues};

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
/// record, or none is and the last start found that it does not fit the stored
/// secrets.
pub async fn installation_key_is_doubted(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<bool, DbErr> {
    let status = status(db, encryption).await?;
    Ok(matches!(status, InstallationKeyStatus::DoesNotFit(_)))
}

pub(crate) fn own_key(encryption: &EncryptionService) -> String {
    encryption.local_key_provider().key_ref().to_string()
}

/// The key files the derivation key was wrapped with, by their fingerprint. A
/// wrap opens with the file of its fingerprint only.
async fn recorded_keys(db: &impl ConnectionTrait) -> Result<Vec<String>, DbErr> {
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
    /// Nothing stored shows whether it is.
    NotConfirmed,
    /// Another one is on record, or the last start found that it does not open
    /// what is stored. Then that is known in detail.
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

/// What there was before the first doubtful start.
pub(crate) struct Before {
    pub values: Vec<RememberedValues>,
    /// The keys that did not fit since then.
    pub key_refs: Vec<String>,
    /// How many values the first of these opened, of those that decided.
    pub opened: usize,
    pub tried: usize,
}

/// A row as it is in the database, also one from before a column was added.
#[derive(serde::Deserialize)]
struct Noted {
    judged_by: Vec<RememberedValues>,
    key_refs: Vec<String>,
    values_opened: i32,
    values_tried: i32,
    first_opened: Option<i32>,
    first_tried: Option<i32>,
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
    let noted: Noted = serde_json::from_value(row.try_get("", "noted")?)
        .map_err(|error| DbErr::Json(format!("encryption_key_doubts: {error}")))?;
    let count = |number: i32| usize::try_from(number).unwrap_or(0);
    Ok(Some(Before {
        values: noted.judged_by,
        key_refs: noted.key_refs,
        opened: count(noted.first_opened.unwrap_or(noted.values_opened)),
        tried: count(noted.first_tried.unwrap_or(noted.values_tried)),
    }))
}

fn read(doubt: encryption_key_doubts::Model) -> Result<Before, DbErr> {
    let failed = |error| DbErr::Json(format!("encryption_key_doubts: {error}"));
    Ok(Before {
        values: serde_json::from_value(doubt.judged_by).map_err(failed)?,
        key_refs: serde_json::from_value(doubt.key_refs).map_err(failed)?,
        opened: usize::try_from(doubt.first_opened).unwrap_or(0),
        tried: usize::try_from(doubt.first_tried).unwrap_or(0),
    })
}

/// Remember that the key does not fit. The values an earlier doubt rests on
/// stay while there is one of them, and so does every key that did not fit and
/// what the first of them opened; what an administrator is told is brought up to
/// date.
///
/// Another control plane can start with another file at the same time, so what
/// it noted since the judgement stays too.
pub(crate) async fn note(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    judgement: &Judgement,
) -> Result<(), DbErr> {
    let (opened, tried, columns) = match &judgement.evidence {
        KeyEvidence::OpensNone { tried, columns } => (0, *tried, columns),
        KeyEvidence::OpensTooFew {
            opened,
            tried,
            columns,
        } => (*opened, *tried, columns),
        KeyEvidence::NothingStored | KeyEvidence::Opens | KeyEvidence::CannotTell => return Ok(()),
    };
    let txn = db.begin().await?;
    // Held until the commit: a row to lock may not exist yet.
    txn.execute_unprepared("LOCK TABLE encryption_key_doubts IN SHARE ROW EXCLUSIVE MODE")
        .await?;
    let earlier = current(&txn).await?;
    let noted_at = earlier.as_ref().map(|doubt| doubt.noted_at);
    let mut before = earlier.map(read).transpose()?.unwrap_or(Before {
        values: Vec::new(),
        key_refs: Vec::new(),
        opened,
        tried,
    });
    if let Some(values) = &judgement.remember {
        if before.values == judgement.remembered {
            before.values.clone_from(values);
        }
    }
    let own = own_key(encryption);
    if !before.key_refs.contains(&own) {
        before.key_refs.push(own);
    }
    let count = |number: usize| i32::try_from(number).unwrap_or(i32::MAX);
    let now = chrono::Utc::now();
    let json = |error: serde_json::Error| DbErr::Json(error.to_string());
    encryption_key_doubts::Entity::insert(encryption_key_doubts::ActiveModel {
        id: Set(encryption_key_doubts::ROW_ID),
        key_refs: Set(serde_json::to_value(&before.key_refs).map_err(json)?),
        judged_by: Set(serde_json::to_value(&before.values).map_err(json)?),
        unopened_columns: Set(serde_json::to_value(columns).map_err(json)?),
        values_opened: Set(count(opened)),
        values_tried: Set(count(tried)),
        first_opened: Set(count(before.opened)),
        first_tried: Set(count(before.tried)),
        noted_at: Set(noted_at.unwrap_or(now)),
        last_start_at: Set(now),
    })
    .on_conflict(
        OnConflict::column(encryption_key_doubts::Column::Id)
            .update_columns([
                encryption_key_doubts::Column::KeyRefs,
                encryption_key_doubts::Column::JudgedBy,
                encryption_key_doubts::Column::UnopenedColumns,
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
