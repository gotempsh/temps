// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per project: whether a safety breach stops an experiment automatically,
//! and the thresholds (ADR-126 D7).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "experiment_safety_settings")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: i32,
    pub auto_stop: bool,
    /// Largest acceptable rise of a variant's error rate over control, in
    /// absolute terms (`0.02` is two percentage points).
    pub max_error_rate_increase: f64,
    /// Largest acceptable rise of a variant's p95 latency over control,
    /// relative (`0.25` is 25% slower).
    pub max_p95_latency_increase: f64,
    /// Exposed visitors each side needs before a breach can be called.
    pub min_exposed_per_variant: i32,
    pub updated_by: Option<i32>,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Project,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
