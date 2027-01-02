// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// How far back a project's container logs were deleted, by a purge or by
/// retention. Outlives the deleted chunks' `log_chunks` rows, so that a
/// restored log store does not bring their lines back.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "log_purge_cutoffs")]
pub struct Model {
    /// `0` for the logs of external services, as in `log_chunks`, so it is no
    /// foreign key.
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: i32,
    /// Every stored chunk that ended before this was deleted. Only ever moves
    /// forward.
    pub purged_before: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
