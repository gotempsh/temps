// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A principal that can hold vault access (ADR-131): a sandbox
//! (`consumer_sandbox_<sandbox id>`) or an API key scoped to an access bundle
//! (`consumer_api_key_<api key id>`, ADR-132). Exactly one target column is
//! set, matching the kind.
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "access_consumers")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    /// `sandbox` or `api_key`.
    pub kind: String,
    pub sandbox_id: Option<i32>,
    pub api_key_id: Option<i32>,
    pub created_at: temps_core::DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
