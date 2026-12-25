// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A data key sealed by the key a provider holds. One row per provider key, so
//! while the installation key is being replaced a data key opens with the old
//! one and with the new.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "encryption_data_key_wraps")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub data_key_id: String,
    /// Names the provider's key, not its content.
    #[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
    pub key_ref: String,
    #[sea_orm(column_type = "Text")]
    #[serde(skip_serializing)]
    pub wrapped_key: String,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::encryption_data_keys::Entity",
        from = "Column::DataKeyId",
        to = "super::encryption_data_keys::Column::Id",
        on_delete = "Cascade"
    )]
    DataKey,
}

impl Related<super::encryption_data_keys::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::DataKey.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

/// Hand-written so a logged row never prints the sealed key.
impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model")
            .field("data_key_id", &self.data_key_id)
            .field("key_ref", &self.key_ref)
            .field("wrapped_key", &"<redacted>")
            .field("created_at", &self.created_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_json_output_never_contain_the_sealed_key() {
        let row = Model {
            data_key_id: "k1".into(),
            key_ref: "local:0011".into(),
            wrapped_key: "sealed-key-sentinel".into(),
            created_at: chrono::Utc::now(),
        };
        assert!(!format!("{row:?}").contains("sentinel"));
        let json = serde_json::to_string(&row).expect("the row serializes");
        assert!(!json.contains("sentinel"));
    }
}
