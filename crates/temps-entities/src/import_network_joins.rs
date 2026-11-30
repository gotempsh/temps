// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A network attachment an import made before its service was registered
//! (see the `m20261129_000002_create_import_network_joins` migration).

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "import_network_joins")]
pub struct Model {
    /// The imported container's full Docker ID.
    #[sea_orm(primary_key, auto_increment = false)]
    pub container_id: String,
    /// The network the import attached it to.
    pub network: String,
    /// The endpoint Docker created for that attachment; `None` until the
    /// connect returned.
    pub endpoint_id: Option<String>,
    pub created_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
