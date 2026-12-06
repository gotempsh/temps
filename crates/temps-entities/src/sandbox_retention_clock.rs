// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When stopped-sandbox retention started counting on this instance (one row,
//! `id = 1`). A sandbox is never destroyed by the retention before a full
//! retention period has passed since `started_at`, so sandboxes that existed
//! when the retention was introduced get the whole period from the upgrade.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// The only row's id.
pub const CLOCK_ID: i32 = 1;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "sandbox_retention_clock")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i32,
    /// When the retention started counting: the time of the upgrade that
    /// introduced it, or of the install.
    pub started_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
