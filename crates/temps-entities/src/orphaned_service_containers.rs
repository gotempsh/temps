// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A managed-service container left on a lost node, to be removed once the
//! node heartbeats again (see the `create_orphaned_service_containers`
//! migration). Deleting the node deletes the record.

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "orphaned_service_containers")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// The node the container is on.
    pub node_id: i32,
    /// The container's name on that node.
    pub container_name: String,
    /// Docker's ID of the container, which no other container ever has. `None`
    /// when Temps never learned it: the container is then known by name only.
    pub container_id: Option<String>,
    /// The service it belonged to; `None` once that service is deleted, or an
    /// in-place restore replaced the cluster the container was a member of.
    pub service_id: Option<i32>,
    /// Removals tried since the node came back.
    pub attempts: i32,
    /// Why the last attempt failed.
    pub last_error: Option<String>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::nodes::Entity",
        from = "Column::NodeId",
        to = "super::nodes::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    Node,
}

impl Related<super::nodes::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Node.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();
        if insert {
            self.created_at = Set(now);
        }
        self.updated_at = Set(now);
        Ok(self)
    }
}
