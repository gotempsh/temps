// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A key that seals stored values, or derives others, by name
//! (`temps_core::data_keys`). The key itself is in
//! [`super::encryption_data_key_wraps`].

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "encryption_data_keys")]
pub struct Model {
    /// The id every value sealed with this key carries.
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub id: String,
    /// A `temps_core::data_keys::KeyPurpose`.
    #[sea_orm(column_type = "Text")]
    pub purpose: String,
    /// `temps_core::data_keys::DataKey::check_value`: recognizes the key and
    /// tells nothing about it.
    #[sea_orm(column_type = "Text")]
    pub check_value: String,
    /// From when on new values are sealed with this key; `None` for one that
    /// seals none.
    pub active_from: Option<DBDateTime>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::encryption_data_key_wraps::Entity")]
    Wraps,
}

impl Related<super::encryption_data_key_wraps::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Wraps.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
