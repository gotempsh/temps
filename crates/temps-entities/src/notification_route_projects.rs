// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// One project (and optionally one of its environments) a notification route
/// is narrowed to. A route with rows here forwards only those projects.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "notification_route_projects")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub route_id: i32,
    pub project_id: i32,
    /// `None` matches every environment of the project.
    pub environment_id: Option<i32>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::notification_routes::Entity",
        from = "Column::RouteId",
        to = "super::notification_routes::Column::Id",
        on_delete = "Cascade"
    )]
    NotificationRoute,
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id",
        on_delete = "Cascade"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::environments::Entity",
        from = "Column::EnvironmentId",
        to = "super::environments::Column::Id",
        on_delete = "Cascade"
    )]
    Environment,
}

impl Related<super::notification_routes::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::NotificationRoute.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
