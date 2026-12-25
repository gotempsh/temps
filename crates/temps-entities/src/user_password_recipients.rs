// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who was ever shown a password of each account (ADR-136).
//!
//! An approved password reset answers the new password to its approver, who
//! could then sign in as that account and be both people. The reset writes
//! this row in the transaction that replaces the password. A later reset
//! adds its own and removes none: a key made while someone could sign in as
//! the account outlives the password they were shown.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "user_password_recipients")]
pub struct Model {
    /// The account whose password was reset.
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: i32,
    /// Who approved the reset and was shown the password.
    #[sea_orm(primary_key, auto_increment = false)]
    pub recipient_id: i32,
    /// The last reset of the account they approved. Not a foreign key: the
    /// row outlives the request.
    pub approval_request_id: i32,
    pub received_at: DBDateTime,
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
