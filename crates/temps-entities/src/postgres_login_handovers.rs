// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use temps_core::DBDateTime;

/// A database that changed from one Temps login to another while containers
/// using the previous one may still run. The previous login keeps its access
/// until they are gone, then the row is removed.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "postgres_login_handovers")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub service_id: i32,
    #[sea_orm(primary_key, auto_increment = false)]
    pub environment_id: i32,
    pub database_name: String,
    pub previous_login: Uuid,
    pub current_login: Uuid,
    /// Deployments created before this may hold the previous credential.
    pub switched_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
