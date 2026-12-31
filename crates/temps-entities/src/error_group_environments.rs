// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// An environment an error group was seen in. `error_groups.environment_id`
/// is only the first one.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "error_group_environments")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub error_group_id: i32,
    #[sea_orm(primary_key, auto_increment = false)]
    pub environment_id: i32,
    pub first_seen: DBDateTime,
    /// The pair was seen before Temps recorded them, so its first event was
    /// never announced and a `new_issue` rule must not announce it now.
    pub backfilled: bool,
    /// The group was split from one a `new_issue` rule limited to this
    /// environment had announced, so none announces it again.
    pub announced: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::error_groups::Entity",
        from = "Column::ErrorGroupId",
        to = "super::error_groups::Column::Id",
        on_delete = "Cascade"
    )]
    ErrorGroups,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id",
        on_delete = "Cascade"
    )]
    Environments,
}

impl Related<super::error_groups::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ErrorGroups.def()
    }
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environments.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
