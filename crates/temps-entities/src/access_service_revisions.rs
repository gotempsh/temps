// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The policy and maximum lifetime of one service version (ADR-131).
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "access_service_revisions")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub service_id: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub revision: i32,
    pub policy: Json,
    /// Unknown for a revision recovered from a grant's policy snapshot.
    pub max_ttl_seconds: Option<i32>,
    /// Rebuilt from older grants when the table was introduced.
    pub recovered: bool,
    pub recorded_at: temps_core::DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
