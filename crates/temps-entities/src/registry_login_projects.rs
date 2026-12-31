// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The projects a registry login is limited to.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "registry_login_projects")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub registry_login_id: i32,
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: i32,
    /// Copy of the login's registry, for the index that keeps a project from
    /// having two logins to one registry.
    pub registry: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::registry_logins::Entity",
        from = "Column::RegistryLoginId",
        to = "super::registry_logins::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Login,
}

impl Related<super::registry_logins::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Login.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
