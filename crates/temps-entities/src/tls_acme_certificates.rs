// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "tls_acme_certificates")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// The `domains` row this copy belongs to; deleting the row deletes it.
    /// `None` for an old copy no row's name matched when copies were linked:
    /// never read for serving.
    pub domain_id: Option<i32>,
    pub domain: String,
    pub certificate: String,
    #[serde(skip_serializing)]
    pub private_key: String,
    pub expires_at: DBDateTime,
    pub issued_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
