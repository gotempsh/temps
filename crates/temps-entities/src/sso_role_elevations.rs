// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A privileged role a single sign-on asked for and did not grant by itself.
//!
//! Written when a provider with `confirm_privileged_roles` signs in a user
//! whose claims resolve to a privileged role they do not hold: the user gets
//! `granted_role` instead and this row waits for an administrator to confirm
//! `requested_role`. At most one row per user; the user's next sign-in
//! replaces it, and confirming, dismissing or a sign-in that no longer asks
//! for the role removes it.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "sso_role_elevations")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: i32,
    /// Names this request to an administrator deciding it. A sign-in that
    /// asks for something else (another role, another provider) replaces the
    /// row with a new id, so a decision taken on the old request does not
    /// apply to the new one; one that asks for the same again keeps it.
    pub request_id: Uuid,
    /// The provider whose sign-in asked for the role, most recently.
    pub provider_id: i32,
    /// The role the sign-in's claims resolved to.
    pub requested_role: String,
    /// The role the sign-in granted instead.
    pub granted_role: String,
    pub requested_at: DBDateTime,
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
        belongs_to = "super::oidc_providers::Entity",
        from = "Column::ProviderId",
        to = "super::oidc_providers::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    OidcProvider,
}

impl Related<super::users::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::User.def()
    }
}

impl Related<super::oidc_providers::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::OidcProvider.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
