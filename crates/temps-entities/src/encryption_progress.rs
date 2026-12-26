// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How far the current pass has sealed the values of one column again
//! (`temps_config::reencryption`).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "encryption_progress")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub table_name: String,
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub column_name: String,
    /// The primary key of the last row looked at, as a JSON array of texts.
    #[sea_orm(column_type = "Text", nullable)]
    pub cursor: Option<String>,
    /// Rows this pass has to look at, counted when it started the column.
    pub total: Option<i64>,
    pub looked_at: i64,
    /// Rows sealed again in this pass.
    pub resealed: i64,
    /// Rows left as they are, because a value in them opens with no key.
    pub unreadable: i64,
    /// The primary keys of the first of them, as a JSON array of texts.
    #[sea_orm(column_type = "JsonBinary")]
    pub unreadable_rows: serde_json::Value,
    /// The column holds sealed values and is on no list, so nobody seals them
    /// again. A document can be on the list and hold one in another field.
    pub unregistered: bool,
    pub finished_at: Option<DBDateTime>,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
