// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which Temps Cloud link belongs to this database.
//!
//! Single row written by the server whenever it applies a linked Cloud link
//! (at startup, and after an enrollment). A tool that loads the link from a
//! data directory compares it with this row before sending anything, so one
//! installation's data never leaves under another installation's credential.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "cloud_link_binding")]
pub struct Model {
    /// Always 1: the table is constrained to a single row.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i32,

    /// The instance identity the server's Cloud link holds.
    pub link_instance_id: Uuid,

    /// The Temps Cloud origin that link's credential was issued by.
    pub backend_url: String,

    /// When the server last recorded the binding.
    pub recorded_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
