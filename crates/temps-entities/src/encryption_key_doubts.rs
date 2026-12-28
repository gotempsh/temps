// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! At most one row: the last start could not tell whether the server's encryption
//! key is the right one (`temps_config::installation_key_doubt`).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// The id of the only row.
pub const ROW_ID: i32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "encryption_key_doubts")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i32,
    /// The fingerprints of the keys in doubt.
    #[sea_orm(column_type = "JsonBinary")]
    pub key_refs: Json,
    /// The stored values at the first doubtful start, each by its random nonce.
    #[sea_orm(column_type = "JsonBinary")]
    pub judged_by: Json,
    /// Whether that is every value there was.
    pub remembers_all: bool,
    /// Some of the columns with values that did not open, as `table.column`.
    #[sea_orm(column_type = "JsonBinary")]
    pub unopened_columns: Json,
    /// Some of the places with values nobody can judge.
    #[sea_orm(column_type = "JsonBinary")]
    pub not_judged: Json,
    pub values_opened: i32,
    pub values_tried: i32,
    pub noted_at: DBDateTime,
    pub last_start_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
