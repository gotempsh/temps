// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a node ID names a node, shared by every route and service that is
//! handed one: the control plane (node `0`) always exists and has no row; any
//! other ID exists while its `nodes` row does.

use sea_orm::{ConnectionTrait, DbErr, EntityTrait, PaginatorTrait};
use temps_entities::nodes;

/// `true` for the control plane and for every node that has a `nodes` row.
pub async fn node_exists<C: ConnectionTrait>(db: &C, node_id: i32) -> Result<bool, DbErr> {
    if node_id == temps_core::CONTROL_PLANE_NODE_ID {
        return Ok(true);
    }
    Ok(nodes::Entity::find_by_id(node_id).count(db).await? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;

    fn count(n: i64) -> Vec<BTreeMap<&'static str, sea_orm::Value>> {
        vec![BTreeMap::from([(
            "num_items",
            sea_orm::Value::BigInt(Some(n)),
        )])]
    }

    #[tokio::test]
    async fn the_control_plane_exists_without_a_query() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        assert!(node_exists(&db, 0).await.unwrap());
        assert!(db.into_transaction_log().is_empty());
    }

    #[tokio::test]
    async fn a_worker_exists_only_while_its_row_does() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([count(1), count(0)])
            .into_connection();
        assert!(node_exists(&db, 3).await.unwrap());
        assert!(!node_exists(&db, 999_999).await.unwrap());
    }
}
