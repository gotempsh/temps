// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The one row that names this installation. Wrapped data keys are bound to it
//! (`temps_core::key_provider::KeyBinding`). Random and not secret.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// The id of the only row.
pub const ROW_ID: i32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "encryption_installation")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i32,
    #[sea_orm(column_type = "Text")]
    pub installation_id: String,
    /// From when on new values are sealed with data keys. Once it is set, a
    /// missing active key is an error; `None` while the installation key seals.
    pub sealing_from: Option<DBDateTime>,
    /// When the first process did so. From then on `sealing_from` decides nothing
    /// any more, whatever the clock says.
    pub sealing_began_at: Option<DBDateTime>,
    /// The pass over the stored values: each one starts at the first column.
    pub reencryption_pass: i32,
    /// The last pass that found nothing to seal again, after which every value was
    /// opened.
    pub reencryption_checked_pass: i32,
    /// When a whole pass found nothing left to do, and every value opened.
    pub reencrypted_at: Option<DBDateTime>,
    /// When every value was last opened and none was left to seal again.
    pub checked_at: Option<DBDateTime>,
    /// Values that were found sealed with the installation key after the work was
    /// finished, as `{table, column, rows, row_ids}`; the last time that
    /// happened.
    #[sea_orm(column_type = "JsonBinary")]
    pub old_format_found: Json,
    pub old_format_found_at: Option<DBDateTime>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
