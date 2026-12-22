// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Single row (`id = 0`): instance-wide network policy settings.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "network_policy_settings")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i16,
    /// The egress profile a newly created environment starts with: `open`
    /// (default, reaches anything) or `restricted` (reaches only what its
    /// rules and service links allow). Applied by a trigger on
    /// `environments`; existing environments keep the profile they have.
    pub default_environment_egress: String,
    /// What the nodes do about traffic between workloads of different
    /// projects: `off` (default), `observe` or `enforce`.
    pub project_isolation: String,
    /// The user who last changed the row; `None` until someone does.
    pub updated_by: Option<i32>,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::users::Entity",
        from = "Column::UpdatedBy",
        to = "super::users::Column::Id"
    )]
    UpdatedBy,
}

impl Related<super::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::UpdatedBy.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
