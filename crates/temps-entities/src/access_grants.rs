// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A grant of one service revision to one consumer (ADR-131). Stored as
//! `sandbox_service_grants` until phase 2, which kept that name as a view for
//! the previous binary.
use sea_orm::entity::prelude::*;

// Internal storage only: never serialize this model into a response or audit.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "access_grants")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub project_id: Option<i32>,
    pub service_id: String,
    pub assignment_id: Option<String>,
    /// The sandbox consumer; `None` for a grant of an API-key consumer.
    pub sandbox_id: Option<i32>,
    pub service_version: i32,
    pub policy_snapshot: Json,
    pub created_by: Option<i32>,
    pub version: i32,
    pub created_at: temps_core::DBDateTime,
    pub expires_at: temps_core::DBDateTime,
    pub revoked_at: Option<temps_core::DBDateTime>,
    /// The consumer holding the grant (`access_consumers`). Null only on rows
    /// older than the reference that the backfill has not reached yet; their
    /// consumer is the sandbox's.
    pub access_consumer_id: Option<String>,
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
        belongs_to = "super::access_services::Entity",
        from = "Column::ServiceId",
        to = "super::access_services::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Service,
}
impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}
impl ActiveModelBehavior for ActiveModel {}

impl Related<super::access_services::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Service.def()
    }
}
