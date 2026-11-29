// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Services set aside for a plugin before they are first deployed.
//!
//! One optional row per service (project). While it exists, the API refuses
//! the service's deployment tokens, as it does for a service that already is
//! a plugin: a plugin's image never holds a token that opens anything. The
//! row is removed when the plugin is removed, and goes with the service.

use sea_orm::entity::prelude::*;
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "plugin_service_reservations")]
pub struct Model {
    /// The service set aside for a plugin.
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: i32,
    /// The user who set it aside; NULL once that user is deleted.
    pub reserved_by: Option<i32>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id",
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
