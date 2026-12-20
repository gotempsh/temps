// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Time ranges where queued Cloud-bound spans of a project were written back
//! to the local span store.
//!
//! The write-mode ledger says which store serves a window. A spill puts real
//! spans in the local store inside a window the ledger may give to Cloud, so
//! the read path treats each of these ranges as served locally, and the local
//! span store stays required while the range is within retention. One row per
//! project and spill episode, extended in place while spills keep arriving, so
//! the row count stays bounded.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "telemetry_spill_windows")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub project_id: i32,
    /// Start of the earliest spilled span.
    pub window_from: DBDateTime,
    /// End of the latest spilled span.
    pub window_to: DBDateTime,
    /// Spans written back to the local store in this range.
    pub spans: i64,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
