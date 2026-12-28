// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The backup Temps makes before it seals stored values with data keys
//! (`temps_config::data_keys::backup`): one row for each time somebody asked for
//! it.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// It is being made and checked. A row that was not touched for a while is of a
/// process that ended.
pub const RUNNING: &str = "running";
/// It could not be made, or data keys did not start after it. There is no file.
pub const FAILED: &str = "failed";
/// Data keys started after it was made and checked. The file is there.
pub const KEPT: &str = "kept";
/// Every value was sealed again and checked, and the file is deleted.
pub const DELETED: &str = "deleted";

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "encryption_start_backups")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    #[sea_orm(column_type = "Text")]
    pub state: String,
    pub requested_by: Option<i32>,
    /// The host name of the server the file is on.
    #[sea_orm(column_type = "Text")]
    pub host: String,
    #[sea_orm(column_type = "Text")]
    pub path: String,
    pub size_bytes: Option<i64>,
    /// What was read back from the file and compared with the database.
    pub tables: Option<i64>,
    pub rows: Option<i64>,
    pub sealed_values: Option<i64>,
    /// Why it failed, for an administrator.
    #[sea_orm(column_type = "Text", nullable)]
    pub problem: Option<String>,
    /// Temps cannot back up this database, so an administrator may confirm a
    /// backup of their own.
    pub own_backup_allowed: bool,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    pub finished_at: Option<DBDateTime>,
    pub deleted_at: Option<DBDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
