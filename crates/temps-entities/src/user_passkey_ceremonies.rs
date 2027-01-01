// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Server side of an in-flight WebAuthn ceremony.
//!
//! A ceremony is two requests: "begin" issues a challenge, "finish" checks
//! the authenticator's answer against it. The state in between lives here
//! rather than in process memory, so it survives a restart and works when
//! more than one console process serves the same user.
//!
//! A row belongs to the session that started it (a signed-in session, or the
//! pending sign-in challenge) and there is at most one per purpose, so a new
//! "begin" replaces the previous challenge. "finish" deletes the row before
//! evaluating the answer, which makes every challenge single use.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "user_passkey_ceremonies")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub user_id: i32,
    pub session_id: i32,
    /// `register` or `authenticate`.
    pub purpose: String,
    /// JSON ceremony state. Never sent to the client.
    #[sea_orm(column_type = "Text")]
    #[serde(skip_serializing)]
    pub state: String,
    pub expires_at: DBDateTime,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::users::Entity",
        from = "Column::UserId",
        to = "super::users::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    User,
    #[sea_orm(
        belongs_to = "super::sessions::Entity",
        from = "Column::SessionId",
        to = "super::sessions::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Session,
}

impl Related<super::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl Related<super::sessions::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Session.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
