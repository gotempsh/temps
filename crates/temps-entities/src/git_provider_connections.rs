// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

use super::git_connection_scope::person_owner;
pub use super::git_connection_scope::GitConnectionScope;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "git_provider_connections")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub provider_id: i32,
    pub user_id: Option<i32>,
    pub account_name: String,
    pub account_type: String, // User, Organization
    #[serde(skip_serializing)]
    pub access_token: Option<String>,
    #[serde(skip_serializing)]
    pub refresh_token: Option<String>,
    pub token_expires_at: Option<DBDateTime>,
    pub refresh_token_expires_at: Option<DBDateTime>,
    pub installation_id: Option<String>, // Provider-specific installation ID
    pub metadata: Option<Json>,          // Provider-specific metadata
    pub is_active: bool,
    /// True once the stored credential is known to be dead: a PAT that failed
    /// validation, or an OAuth refresh token the provider rejected. An OAuth
    /// connection in this state makes no provider calls until it is reauthorized
    /// or a health check succeeds.
    pub is_expired: bool,
    pub syncing: bool,
    pub last_synced_at: Option<DBDateTime>,
    /// Running count of repositories the current (or most recent) sync has
    /// written/updated, flushed per page so the UI can show live progress.
    /// Reset to 0 at the start of each sync.
    pub synced_repository_count: i32,
    pub health_status: String, // "healthy" | "unhealthy" | "unknown"
    pub health_message: Option<String>,
    pub last_health_check_at: Option<DBDateTime>,
    pub consecutive_health_failures: i32,
    /// Why the most recent repository sync failed or timed out; `None` once a
    /// sync succeeds. Syncs run detached, so this is the only place a failure
    /// reaches the API instead of just the server log.
    pub last_sync_error: Option<String>,
    pub last_sync_error_at: Option<DBDateTime>,
    /// Bumped whenever the grant is replaced (reauthorization, a token entered
    /// by the user), never by a refresh. A refresh only writes while the
    /// generation it started from is current.
    #[serde(default, skip_serializing)]
    pub credential_generation: i32,
    /// Holder of the per-connection refresh lease; `None` when nobody holds it.
    #[serde(default, skip_serializing)]
    pub token_refresh_lease_id: Option<Uuid>,
    /// When the refresh lease lapses, so a crashed holder cannot block refreshes.
    #[serde(default, skip_serializing)]
    pub token_refresh_lease_expires_at: Option<DBDateTime>,
    /// Who may use the connection: only its owner (`personal`) or everyone on
    /// this Temps within their permissions (`team`). A new row without one is
    /// given [`GitConnectionScope::default_for`] by `before_save`.
    #[serde(default)]
    pub scope: GitConnectionScope,
    /// Reserved for sharing with a named team later. Always `None` today:
    /// `team` means the whole Temps.
    #[serde(default)]
    pub team_id: Option<i32>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::git_providers::Entity",
        from = "Column::ProviderId",
        to = "super::git_providers::Column::Id"
    )]
    Provider,
    #[sea_orm(
        belongs_to = "super::users::Entity",
        from = "Column::UserId",
        to = "super::users::Column::Id"
    )]
    User,
    #[sea_orm(has_many = "super::repositories::Entity")]
    Repositories,
}

impl Related<super::git_providers::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Provider.def()
    }
}

impl Related<super::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl Related<super::repositories::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Repositories.def()
    }
}

impl Model {
    /// The person who connected it, or `None` for a connection nobody owns: a
    /// GitHub App installation is stored under the internal user.
    pub fn owner_id(&self) -> Option<i32> {
        person_owner(self.user_id)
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
            if self.scope.is_not_set() {
                let installation_id = match &self.installation_id {
                    sea_orm::ActiveValue::Set(value) | sea_orm::ActiveValue::Unchanged(value) => {
                        value.clone()
                    }
                    sea_orm::ActiveValue::NotSet => None,
                };
                let user_id = match &self.user_id {
                    sea_orm::ActiveValue::Set(value) | sea_orm::ActiveValue::Unchanged(value) => {
                        *value
                    }
                    sea_orm::ActiveValue::NotSet => None,
                };
                self.scope = Set(GitConnectionScope::default_for(
                    installation_id.as_deref(),
                    user_id,
                ));
            }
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
