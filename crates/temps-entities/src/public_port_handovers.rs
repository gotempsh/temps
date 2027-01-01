// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A claimed port changing hands between two deployments of an environment
//! (ADR-143 D5): what was stopped, so it can be started again.

use sea_orm::entity::prelude::*;
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// `deployment_containers.id` of each container that was stopped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct StoppedContainers(pub Vec<i32>);

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "public_port_handovers")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub environment_id: i32,
    /// The deployment taking over. Only it, or a later deployment that took
    /// over from it, may settle this row.
    pub deployment_id: i32,
    /// `None` is the control plane.
    pub node_id: Option<i32>,
    #[sea_orm(column_type = "JsonBinary")]
    pub container_ids: StoppedContainers,
    pub started_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id",
        on_delete = "Cascade"
    )]
    Environment,
}

impl Related<super::environments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Environment.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
