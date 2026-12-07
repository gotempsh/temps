// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One logical dump of one project's own database on a shared server, stored
//! in the instance's backup storage. Never a whole-server backup: those live
//! in `backups`.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "database_backups")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// The project the database belonged to when it was dumped; its members
    /// see, restore and download the dump.
    pub project_id: i32,
    pub service_id: i32,
    pub database_name: String,
    /// `postgres` or `mariadb`.
    pub engine: String,
    /// `pg_custom` (`pg_dump -Fc`) or `sql_gzip` (gzipped SQL).
    pub format: String,
    /// `pending`, `running`, `completed`, `failed`, or `deleting` while its
    /// stored dump is being deleted. A `deleting` dump is never restored or
    /// downloaded. A delete that did not finish (interrupted, or storage did
    /// not answer) is retried by retention, or by deleting the dump again,
    /// once an hour has passed since it started; until then deleting it
    /// again returns 409. It stays `deleting` while its storage cannot be
    /// reached.
    pub status: String,
    /// `manual` or `scheduled`.
    pub trigger: String,
    pub schedule_id: Option<i32>,
    pub s3_source_id: Option<i32>,
    /// Object key in the S3 source's bucket, once uploaded.
    pub s3_key: Option<String>,
    pub size_bytes: Option<i64>,
    pub error_message: Option<String>,
    /// When a scheduled dump is deleted by its schedule's retention.
    pub expires_at: Option<DBDateTime>,
    pub created_by: Option<i32>,
    pub created_at: DBDateTime,
    pub started_at: Option<DBDateTime>,
    pub finished_at: Option<DBDateTime>,
    /// While `deleting`: when the deleting caller claimed the dump. It
    /// identifies that caller's claim (only it may release the claim or
    /// delete the row), and a claim older than the lease is abandoned and may
    /// be taken over.
    pub deletion_claimed_at: Option<DBDateTime>,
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
    #[sea_orm(
        belongs_to = "super::database_backup_schedules::Entity",
        from = "Column::ScheduleId",
        to = "super::database_backup_schedules::Column::Id",
        on_update = "NoAction",
        on_delete = "SetNull"
    )]
    Schedule,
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

impl Related<super::database_backup_schedules::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Schedule.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        if insert && self.created_at.is_not_set() {
            self.created_at = Set(chrono::Utc::now());
        }
        Ok(self)
    }
}
