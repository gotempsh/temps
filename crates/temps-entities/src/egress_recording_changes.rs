// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When recording of a workload's outbound connections was last turned on
//! or off. One row per workload; none when it never changed since the table
//! exists.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "egress_recording_changes")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub workload_kind: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub workload_id: i64,
    /// What it was changed to.
    pub enabled: bool,
    pub changed_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
