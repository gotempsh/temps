// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit rows written and not linked into the chain yet (ADR-139). A trigger
//! on `audit_logs` fills it in the writer's transaction.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "audit_chain_pending")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub audit_log_id: i32,
    #[sea_orm(column_type = "Text")]
    pub operation_type: String,
    pub audit_date: DBDateTime,
    pub recorded_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
