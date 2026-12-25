// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A rule a plugin has in force on this server. The plugin adds and removes
//! the row together with its own data. Read through
//! `temps_config::plugin_rules`, which knows whether anything enforces it.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "plugin_rules")]
pub struct Model {
    /// The plugin's own stable name for the rule.
    #[sea_orm(primary_key, auto_increment = false)]
    pub key: String,
    /// What an administrator calls it.
    pub label: String,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
