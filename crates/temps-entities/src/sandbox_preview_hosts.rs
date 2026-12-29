// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sandbox port whose preview address someone with access asked for. The
//! proxy may get a certificate for that hostname (ADR-018), and for no other
//! port of the sandbox.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "sandbox_preview_hosts")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub sandbox_id: i32,
    /// 1 to 65535 (a CHECK constraint).
    #[sea_orm(primary_key, auto_increment = false)]
    pub port: i32,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::sandboxes::Entity",
        from = "Column::SandboxId",
        to = "super::sandboxes::Column::Id",
        on_delete = "Cascade"
    )]
    Sandbox,
}

impl Related<super::sandboxes::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Sandbox.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
