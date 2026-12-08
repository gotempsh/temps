// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How often one project's own database on a shared server is dumped, and how
//! long each dump is kept. One row per project, service and database.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "database_backup_schedules")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// The project whose link gives it this database.
    pub project_id: i32,
    /// The PostgreSQL or MariaDB service the database lives on.
    pub service_id: i32,
    pub database_name: String,
    /// Six-field cron expression (seconds first), in UTC.
    pub cron_expression: String,
    /// Each dump this schedule takes is deleted this many days after it was
    /// taken.
    pub retention_days: i32,
    /// A disabled schedule takes no dumps. Defaults to `true`.
    pub enabled: bool,
    /// The other projects sharing the database whose permission was checked
    /// when the schedule was made. A run is refused (recorded as a failed
    /// backup) while the database is shared with any project outside them.
    pub authorized_project_ids: Vec<i32>,
    pub next_run_at: Option<DBDateTime>,
    pub last_run_at: Option<DBDateTime>,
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
        belongs_to = "super::external_services::Entity",
        from = "Column::ServiceId",
        to = "super::external_services::Column::Id",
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

impl Related<super::external_services::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Service.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();
        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }
        Ok(self)
    }
}
