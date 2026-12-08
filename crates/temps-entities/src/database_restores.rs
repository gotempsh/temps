// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One per-database dump loaded into a database on the same server: a new
//! database unless the caller explicitly asked to overwrite one of their own
//! project's databases.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "database_restores")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub project_id: i32,
    pub service_id: i32,
    /// The dump restored; `None` once that dump was deleted.
    pub backup_id: Option<i32>,
    /// The database the dump was taken from.
    pub source_database: String,
    /// The database it is restored into.
    pub target_database: String,
    /// The target existed and was replaced, at the caller's explicit request.
    pub overwrite: bool,
    /// `pending`, `running`, `completed` or `failed`.
    pub status: String,
    pub error_message: Option<String>,
    pub created_by: Option<i32>,
    pub created_at: DBDateTime,
    pub started_at: Option<DBDateTime>,
    pub finished_at: Option<DBDateTime>,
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
        belongs_to = "super::database_backups::Entity",
        from = "Column::BackupId",
        to = "super::database_backups::Column::Id",
        on_update = "NoAction",
        on_delete = "SetNull"
    )]
    Backup,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl Related<super::database_backups::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Backup.def()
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
