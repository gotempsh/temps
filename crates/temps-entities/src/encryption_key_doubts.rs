// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! At most one row: the last start found that the server's encryption key does
//! not open the stored secrets (`temps_config::installation_key_doubt`).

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
    /// The fingerprints of the keys that did not fit.
    #[sea_orm(column_type = "JsonBinary")]
    pub key_refs: Json,
    /// Stored values the key did not open at the first doubtful start, each by
    /// the first characters of its encrypted form.
    #[sea_orm(column_type = "JsonBinary")]
    pub judged_by: Json,
    /// Some of the columns with values that did not open, as `table.column`.
    #[sea_orm(column_type = "JsonBinary")]
    pub unopened_columns: Json,
    pub values_opened: i32,
    pub values_tried: i32,
    /// What the first key that did not fit opened, of the values that decided.
    pub first_opened: i32,
    pub first_tried: i32,
    pub noted_at: DBDateTime,
    pub last_start_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
