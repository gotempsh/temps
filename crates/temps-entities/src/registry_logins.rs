// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One account at one container registry.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use temps_core::DBDateTime;

// No `Serialize`: a row holds a credential, and what an API returns is a DTO.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "registry_logins")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    /// `host[:port]` as Docker compares it; Docker Hub is `docker.io`.
    pub registry: String,
    /// The registry is reached over HTTP rather than HTTPS.
    pub plain_http: bool,
    pub username: String,
    /// Ciphertext of `EncryptionService`.
    pub password_encrypted: String,
    pub enabled: bool,
    /// `false`: only the projects in `registry_login_projects`.
    pub all_projects: bool,
    /// The row that mirrors the login kept in the settings document.
    pub from_settings: bool,
    pub expires_at: Option<DBDateTime>,
    /// `unchecked`, `working`, `rejected`, `unreachable` or `blocked`.
    pub check_status: String,
    pub check_detail: Option<String>,
    pub checked_at: Option<DBDateTime>,
    /// Grows with every change a person makes; checks leave it alone.
    pub revision: i32,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::registry_login_projects::Entity")]
    Projects,
}

impl Related<super::registry_login_projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Projects.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();
        if insert && self.created_at.is_not_set() {
            self.created_at = Set(now);
        }
        self.updated_at = Set(now);
        Ok(self)
    }
}
