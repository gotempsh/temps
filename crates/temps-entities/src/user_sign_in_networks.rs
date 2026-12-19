// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The networks an administrator has signed in from.
//!
//! Used to tell a sign-in from a network not seen for the account before.
//! The writer keeps a fixed number of most recently seen networks per
//! account, so the table is bounded by the number of administrators.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "user_sign_in_networks")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: i32,
    /// What identifies the network: the autonomous system and country when
    /// they are known, the address prefix otherwise.
    #[sea_orm(primary_key, auto_increment = false)]
    pub network_key: String,
    pub first_seen_at: DBDateTime,
    /// Advanced on every sign-in from the network; the least recently seen
    /// network is the one forgotten when the account is at its limit.
    pub last_seen_at: DBDateTime,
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
