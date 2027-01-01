// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The ports an administrator opened on one server for workloads to claim
//! (ADR-142).

use sea_orm::entity::prelude::*;
use sea_orm::FromJsonQueryResult;
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// An inclusive range of ports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PoolRange {
    pub start: u16,
    pub end: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct PoolRanges(pub Vec<PoolRange>);

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "public_port_pools")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// `None` is the control plane. At most one row per server.
    pub node_id: Option<i32>,
    /// Empty closes the pool: claims that exist stay, and no more are made.
    #[sea_orm(column_type = "JsonBinary")]
    pub ranges: PoolRanges,
    /// The local address ports are published on. `None` is the address of the
    /// interface that holds the server's default route.
    pub publish_address: Option<String>,
    /// The address or hostname clients are given. `None` shows the address
    /// the ports are published on.
    pub public_address: Option<String>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::nodes::Entity",
        from = "Column::NodeId",
        to = "super::nodes::Column::Id",
        on_delete = "Cascade"
    )]
    Node,
}

impl Related<super::nodes::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Node.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
