// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A drive: a directory backed by a prefix of an S3 source's bucket, which
//! several workloads on several nodes mount at the same time. Only
//! `temps-workload-drives` reads and writes these rows.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "drives")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// What API callers name the drive by (`drv_...`). Also the last
    /// segment of `prefix`.
    #[sea_orm(unique)]
    pub public_id: String,
    /// Unique per owner; what a workload names when it attaches the drive.
    pub name: String,
    /// The owner. `None` once that user is deleted; the files stay.
    pub user_id: Option<i32>,
    /// The S3 source whose bucket holds the files.
    pub s3_source_id: i32,
    /// Key prefix of the drive inside the bucket, without a leading or
    /// trailing slash. Chosen by the server, never by a caller.
    pub prefix: String,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::drive_attachments::Entity")]
    Attachments,
    #[sea_orm(
        belongs_to = "super::s3_sources::Entity",
        from = "Column::S3SourceId",
        to = "super::s3_sources::Column::Id",
        on_delete = "Restrict"
    )]
    S3Source,
}

impl Related<super::drive_attachments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Attachments.def()
    }
}

impl Related<super::s3_sources::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::S3Source.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
