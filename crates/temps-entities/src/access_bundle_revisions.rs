// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The name, lifetime and vault of one bundle version (ADR-131). Its
//! services are in `access_bundle_revision_services`.
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "access_bundle_revisions")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub bundle_id: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub revision: i32,
    pub vault_id: String,
    pub name: String,
    /// Unknown for a revision recovered from an older session.
    pub ttl_seconds: Option<i32>,
    /// Rebuilt from older sessions when the table was introduced.
    pub recovered: bool,
    /// False for a recovered revision none of whose sessions still had all
    /// their grants: its services are unknown, not none, and it has no
    /// `access_bundle_revision_services` rows.
    pub services_known: bool,
    pub recorded_at: temps_core::DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
