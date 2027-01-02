// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Passkeys (WebAuthn credentials) a user registered as a second factor.
//!
//! One row per credential; a user may have several. Nothing here is secret:
//! the private key never leaves the authenticator, and `credential` is only
//! the relying-party record (public key, signature counter, backup flags).
//!
//! Every writer must hold the owning `users` row lock
//! (`SELECT ... FOR UPDATE`): whether the account has a second factor at all
//! (`users.mfa_enabled`) is derived from these rows together with the TOTP
//! enrolment, so they must never change under a concurrent verification.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "user_passkeys")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub user_id: i32,
    /// Label the user chose, e.g. "MacBook Touch ID".
    pub name: String,
    /// Base64url credential ID. Unique across the instance.
    pub credential_id: String,
    /// JSON relying-party record of the credential, rewritten after each use
    /// when the authenticator reports a new signature counter or backup state.
    #[sea_orm(column_type = "Text")]
    #[serde(skip_serializing)]
    pub credential: String,
    /// WebAuthn user handle the credential was created for. Shared by all of
    /// a user's passkeys so an authenticator keeps one account entry.
    pub user_handle: Uuid,
    pub created_at: DBDateTime,
    pub last_used_at: Option<DBDateTime>,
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
}

impl Related<super::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
