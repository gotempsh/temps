// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which workload mounts which drive, and where. The workload is a
//! `temps_workload::WorkloadRef` (`sandbox/12`), not a foreign key: it is a
//! row of whichever product owns that kind.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "drive_attachments")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub drive_id: i64,
    /// `WorkloadKind::as_str()`: `sandbox`, `deployment`, ...
    pub workload_kind: String,
    /// The id of the product row that owns the workload.
    pub workload_id: i64,
    /// Absolute path inside the workload.
    pub mount_path: String,
    /// The workload may read the drive but not change it. Default `false`.
    pub read_only: bool,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::drives::Entity",
        from = "Column::DriveId",
        to = "super::drives::Column::Id",
        on_delete = "Restrict"
    )]
    Drive,
}

impl Related<super::drives::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Drive.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
