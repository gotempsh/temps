// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use temps_core::DBDateTime;

/// Without a row, or with `enabled` off, the environment follows its project.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "environment_postgres_login_settings")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub environment_id: i32,
    /// The next deployment will use the environment's own login.
    pub enabled: bool,
    /// The linked databases the administrator chose to adopt at opt-in.
    /// Later changes to a project link grant no additional adoption authority.
    pub legacy_databases: Json,
    /// When `enabled` last changed. A container of a deployment created
    /// before this may still use the previous login.
    pub changed_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
