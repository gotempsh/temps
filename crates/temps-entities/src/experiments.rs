// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An experiment: one flag's variants compared on a goal or a funnel, with
//! safety checks (ADR-126 D7, amending ADR-110 D2).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "experiments")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    pub flag_id: i32,
    pub name: String,
    pub hypothesis: Option<String>,
    /// `draft`, `running`, `stopping`, `stopped` or `completed`.
    pub status: String,
    pub control_variant: String,
    /// Variant keys compared, the control among them.
    pub variants: Vec<String>,
    pub primary_goal_id: Option<i32>,
    pub primary_funnel_id: Option<i32>,
    pub secondary_goal_ids: Vec<i32>,
    /// The flag's exposure sample rate while the experiment runs.
    pub exposure_sample_rate: f64,
    /// The flag's rate before the experiment raised it, restored when it ends.
    pub previous_exposure_sample_rate: Option<f64>,
    pub planned_days: i32,
    pub started_at: Option<DBDateTime>,
    pub ends_at: Option<DBDateTime>,
    pub stopped_at: Option<DBDateTime>,
    pub stop_reason: Option<String>,
    /// What an automatic stop replaced, per environment, to restore by hand.
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub replaced_rules: Option<Json>,
    /// When a stop claimed the experiment; `None` once it ended, or when a
    /// stop failed part way and released it for a retry.
    pub stop_claimed_at: Option<DBDateTime>,
    /// The outcome a stop set out to record, `stopped` or `completed`,
    /// kept while it is `stopping` so a resumed stop finishes the same way.
    pub stop_outcome: Option<String>,
    /// Whether the stop serves the control in every environment; once set
    /// it stays set, so a resumed stop never leaves a variant on.
    pub stop_serve_control: bool,
    /// When a safety breach was last notified, so it is notified once.
    pub breach_notified_at: Option<DBDateTime>,
    /// When the safety checker last looked at it; each tick takes the
    /// least recently checked first.
    pub safety_checked_at: Option<DBDateTime>,
    /// Who ended it: `user`, `safety_check` or `planned_end`.
    pub stop_source: Option<String>,
    /// The user who stopped it by hand.
    pub stopped_by: Option<i32>,
    pub created_by: Option<i32>,
    pub created_at: DBDateTime,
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
    #[sea_orm(
        belongs_to = "super::feature_flags::Entity",
        from = "Column::FlagId",
        to = "super::feature_flags::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Flag,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl Related<super::feature_flags::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Flag.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
