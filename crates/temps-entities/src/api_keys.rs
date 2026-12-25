// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "api_keys")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    #[serde(skip_serializing)]
    pub key_hash: String,
    pub key_prefix: String, // First 8 characters for identification
    pub user_id: i32,
    /// Creator of a key issued for another user. Absent for self-issued and legacy keys.
    pub created_by_user_id: Option<i32>,
    pub role_type: String,           // Role enum as string
    pub permissions: Option<String>, // JSON array of permission strings for custom roles
    pub is_active: bool,
    pub expires_at: Option<DBDateTime>,
    pub last_used_at: Option<DBDateTime>,
    /// When the secret was last rotated. `NULL` for a key never rotated: its
    /// secret is as old as the key. Rotation clears `last_used_at`, so this
    /// is what a key not used since counts from.
    pub rotated_at: Option<DBDateTime>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    pub service_id: Option<i32>,
    /// Immutable resource confinement; absent on legacy account-wide keys.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    /// The source networks a request presenting this key must come from
    /// (canonical IPv4/IPv6 CIDRs, ADR-137). `None` (NULL, every key from
    /// before the column) means no restriction; a stored list is never
    /// empty.
    #[serde(default)]
    pub allowed_cidrs: Option<Vec<String>>,
    /// Vault bundle an agent key (`tkv_`, role `vault_launcher`) may start
    /// access sessions from (ADR-132). Exclusive with every other scope.
    pub bundle_id: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "crate::users::Entity",
        from = "Column::UserId",
        to = "crate::users::Column::Id"
    )]
    User,
    #[sea_orm(
        belongs_to = "crate::external_services::Entity",
        from = "Column::ServiceId",
        to = "crate::external_services::Column::Id"
    )]
    ExternalService,
}

impl Related<crate::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl Related<crate::external_services::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ExternalService.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}
