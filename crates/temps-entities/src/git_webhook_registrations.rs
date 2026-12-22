// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A repository webhook Temps registered, or is registering, at a Git
//! provider for one project.
//!
//! The row is written before the provider is called and follows the webhook
//! until it is deleted there. No secret is stored here: the signing token of
//! the webhook in use stays encrypted on the project.

use sea_orm::entity::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "Text")]
pub enum WebhookState {
    /// About to be created, or created and waiting for its project's save.
    #[sea_orm(string_value = "staged")]
    Staged,
    /// The webhook its project uses.
    #[sea_orm(string_value = "active")]
    Active,
    /// To be deleted at the provider; retried until that works.
    #[sea_orm(string_value = "removing")]
    Removing,
    /// Temps gave up deleting it; `last_error` says why.
    #[sea_orm(string_value = "abandoned")]
    Abandoned,
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "git_webhook_registrations")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// No foreign key: a webhook still to be removed outlives its project.
    pub project_id: i32,
    /// The Git connection the webhook was registered through; `None` once
    /// that connection is deleted.
    pub connection_id: Option<i32>,
    /// `github`, `gitlab`, `gitea` or `bitbucket`.
    pub provider_type: String,
    /// The repository the webhook is on, which may no longer be the project's.
    pub repo_owner: String,
    pub repo_name: String,
    /// Random value carried in the webhook's URL, so a webhook whose ID was
    /// never received can still be found. `None` for a webhook registered
    /// before this table existed.
    pub url_marker: Option<String>,
    /// The provider's ID, once known.
    pub hook_id: Option<String>,
    pub state: WebhookState,
    /// Failed attempts at deleting it.
    pub attempts: i32,
    pub next_attempt_at: DateTimeUtc,
    /// Why the last attempt failed, with credentials removed.
    pub last_error: Option<String>,
    /// When administrators last received a notice about it.
    pub reported_at: Option<DateTimeUtc>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::git_provider_connections::Entity",
        from = "Column::ConnectionId",
        to = "super::git_provider_connections::Column::Id"
    )]
    Connection,
}

impl Related<super::git_provider_connections::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Connection.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
