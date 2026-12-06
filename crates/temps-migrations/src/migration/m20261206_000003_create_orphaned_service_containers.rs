// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `orphaned_service_containers`: a managed-service container Temps could
//! not remove because its node was lost, kept to be removed once that node
//! heartbeats again.
//!
//! Removing a cluster member whose node is lost cannot reach its container.
//! The member itself is finished (its row goes, so the dead node can be
//! deleted), and the container is recorded here, keyed by node and
//! container name. The node health check removes it when the node comes
//! back, so Docker's restart policy does not leave a member Temps no longer
//! tracks running there. Deleting the node drops the record with it
//! (`ON DELETE CASCADE`): the container went with the machine, or the
//! operator removes it by hand. `service_id` only says what it belonged to,
//! and is cleared if that service is deleted first; the container still
//! has to go.
//!
//! A new table, not a column: nothing else outlives the member row. It
//! starts empty; containers orphaned before this migration were reported in
//! the removal's audit log only, so there is nothing to backfill. Additive:
//! the previous binary ignores it. Down drops it, losing pending cleanups.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS orphaned_service_containers ( \
               id SERIAL PRIMARY KEY, \
               node_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE, \
               container_name TEXT NOT NULL, \
               service_id INTEGER REFERENCES external_services(id) ON DELETE SET NULL, \
               attempts INTEGER NOT NULL DEFAULT 0, \
               last_error TEXT, \
               created_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
               updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
               CONSTRAINT orphaned_service_containers_node_container_key \
                 UNIQUE (node_id, container_name) \
             )",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS idx_orphaned_service_containers_service_id \
             ON orphaned_service_containers (service_id)",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS orphaned_service_containers")
            .await?;
        Ok(())
    }
}
