// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::entity::prelude::*;
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// What was done, once per server, about names of uploaded images that Temps
/// did not give.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "image_name_cleanups")]
pub struct Model {
    /// 0 is the control plane.
    #[sea_orm(primary_key, auto_increment = false)]
    pub node_id: i32,
    /// `None` while the server still has to be looked at, or again.
    pub completed_at: Option<DBDateTime>,
    /// Why the last attempt did not complete.
    pub last_error: Option<String>,
    /// The removed names, of all attempts; the first of them when there are
    /// very many. `removed_count` counts all.
    #[sea_orm(column_type = "JsonBinary")]
    pub removed: RemovedNames,
    pub removed_count: i32,
    /// The names the last attempt kept, limited likewise.
    #[sea_orm(column_type = "JsonBinary")]
    pub kept: KeptNames,
    pub kept_count: i32,
    /// Names the server was asked to remove without an answer that is recorded.
    /// The next attempt looks which of them are gone.
    #[sea_orm(column_type = "JsonBinary")]
    pub pending: RemovedNames,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct RemovedNames(pub Vec<RemovedName>);

/// A name that was removed from an uploaded image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedName {
    pub name: String,
    pub image_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct KeptNames(pub Vec<KeptName>);

/// A name an uploaded image kept, although Temps did not give it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptName {
    pub name: String,
    pub image_id: String,
    pub reason: KeptReason,
    /// The container that uses the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

/// Why a name was kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptReason {
    /// A deployment still refers to the image by this name.
    Deployment,
    /// A plugin handed the same image to Temps, so the name can be its own.
    Plugin,
    /// Temps built an image under this name.
    Build,
    /// A managed service is configured with this name.
    Service,
    /// Temps' own images or settings use this name.
    Temps,
    /// A container was created from this name.
    Container,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
