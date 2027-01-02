// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sandbox side of drives: which sandboxes exist and where, and how a
//! node that runs sandboxes receives its drives. Everything else about
//! drives is in `temps-workload-drives`.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::sea_query::Query;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect};
use temps_entities::{drive_attachments, sandboxes};
use temps_sandbox_providers::SandboxProvider;
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_drives::spec::{DriveHostCapability, DriveSpec, DriveSyncReport};
use temps_workload_drives::{
    node_label, DriveError, DriveNodes, DriveWorkloadAdapter, WorkloadPlacement,
};

use crate::services::row_status;

/// The drive service's view of a sandbox row.
pub fn workload_ref(sandbox_row_id: i32) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Sandbox, i64::from(sandbox_row_id))
}

pub struct SandboxDriveAdapter {
    db: Arc<DatabaseConnection>,
}

impl SandboxDriveAdapter {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl DriveWorkloadAdapter for SandboxDriveAdapter {
    fn kind(&self) -> WorkloadKind {
        WorkloadKind::Sandbox
    }

    async fn placements(&self, ids: &[i64]) -> Result<Vec<WorkloadPlacement>, DriveError> {
        let ids: Vec<i32> = ids
            .iter()
            .filter_map(|id| i32::try_from(*id).ok())
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sandboxes::Entity::find()
            .filter(sandboxes::Column::Id.is_in(ids))
            .all(self.db.as_ref())
            .await
            .map_err(|source| DriveError::Database {
                operation: "loading the sandboxes that attach drives",
                source,
            })?;
        Ok(rows.into_iter().map(placement).collect())
    }

    async fn attached_on(&self, node: Option<i32>) -> Result<Vec<i64>, DriveError> {
        let attaching = Query::select()
            .column(drive_attachments::Column::WorkloadId)
            .from(drive_attachments::Entity)
            .and_where(drive_attachments::Column::WorkloadKind.eq(WorkloadKind::Sandbox.as_str()))
            .to_owned();
        let on_node = match node {
            Some(id) => sandboxes::Column::NodeId.eq(id),
            None => sandboxes::Column::NodeId.is_null(),
        };
        let ids: Vec<i32> = sandboxes::Entity::find()
            .select_only()
            .column(sandboxes::Column::Id)
            .filter(on_node)
            .filter(sandboxes::Column::Status.ne(row_status::DESTROYED))
            .filter(sandboxes::Column::Id.in_subquery(attaching))
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(|source| DriveError::Database {
                operation: "loading the sandboxes of a node that attach drives",
                source,
            })?;
        Ok(ids.into_iter().map(i64::from).collect())
    }
}

/// A stopped sandbox keeps its drives: its container still binds them, and
/// starting it again must find them. Only a destroyed one lets go.
fn placement(row: sandboxes::Model) -> WorkloadPlacement {
    WorkloadPlacement {
        workload: workload_ref(row.id),
        live: row.status != row_status::DESTROYED,
        public_id: row.public_id,
        node_id: row.node_id,
    }
}

/// Sends a node's drives through the sandbox provider, which reaches the
/// control plane's own Docker host and every worker's agent.
pub struct SandboxDriveNodes {
    provider: Arc<dyn SandboxProvider>,
}

impl SandboxDriveNodes {
    pub fn new(provider: Arc<dyn SandboxProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl DriveNodes for SandboxDriveNodes {
    async fn sync(
        &self,
        node: Option<i32>,
        drives: &[DriveSpec],
    ) -> Result<DriveSyncReport, DriveError> {
        self.provider
            .sync_drives_on(node, drives)
            .await
            .map_err(|error| DriveError::NodeSync {
                node: node_label(node),
                reason: error.to_string(),
            })
    }

    async fn capability(&self, node: Option<i32>) -> DriveHostCapability {
        match self.provider.drive_capability_on(node).await {
            Ok(capability) => capability,
            Err(error) => DriveHostCapability::unavailable(
                format!("{} could not be asked: {error}", node_label(node)),
                None,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    #[tokio::test]
    async fn no_ids_means_no_query() {
        // A mock with no prepared result fails any query it receives.
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let adapter = SandboxDriveAdapter::new(db);
        assert_eq!(adapter.kind(), WorkloadKind::Sandbox);
        assert!(adapter.placements(&[]).await.unwrap().is_empty());
        // An id no sandbox row can have is not looked up either.
        assert!(adapter.placements(&[i64::MAX]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_database_failure_is_reported_with_what_was_being_loaded() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".into())])
                .into_connection(),
        );
        let error = SandboxDriveAdapter::new(db)
            .placements(&[7])
            .await
            .unwrap_err();
        assert!(matches!(error, DriveError::Database { .. }), "{error}");
        assert!(
            error.to_string().contains("sandboxes that attach drives"),
            "{error}"
        );
    }

    /// Against the migrated schema: the query compares two tables' id types.
    #[tokio::test]
    async fn a_node_is_asked_about_its_own_live_sandboxes_that_attach_a_drive() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) => {
                assert!(
                    temps_test_utils::is_container_runtime_unavailable(&error.to_string()),
                    "the test database could not be set up: {error}"
                );
                println!("Database not available, skipping test: {error}");
                return;
            }
        };
        for sql in [
            "INSERT INTO users (id, name, email, email_verified, created_at, updated_at) \
             VALUES (1, 'User', 'user@example.com', true, now(), now())",
            "INSERT INTO nodes (id, name, token_hash, address, private_address, role, status, \
             labels, capacity) VALUES (3, 'worker', 'hash', '127.0.0.3', '10.0.0.3', 'worker', \
             'active', '{}', '{}')",
            "INSERT INTO s3_sources (id, name, bucket_name, access_key_id, secret_key, region, \
             bucket_path, created_at, updated_at) \
             VALUES (5, 'store', 'bucket', 'key', 'secret', 'us-east-1', '', now(), now())",
            "INSERT INTO drives (id, public_id, name, user_id, s3_source_id, prefix) \
             VALUES (7, 'drv_7', 'shared', 1, 5, 'drives/drv_7')",
            // 11: here. 12: on the worker. 13: destroyed. 14: no drive.
            "INSERT INTO sandboxes (id, public_id, user_id, name, status, work_dir, timeout_secs, \
             node_id, created_at, last_activity_at, expires_at) \
             SELECT id, 'sbx_' || id, 1, 's' || id, status, '/workspace', 3600, node_id, now(), \
             now(), now() + interval '1 hour' \
             FROM (VALUES (11, 'stopped', NULL::int), (12, 'running', 3), \
             (13, 'destroyed', NULL::int), (14, 'running', NULL::int)) AS s (id, status, node_id)",
            "INSERT INTO drive_attachments (drive_id, workload_kind, workload_id, mount_path, read_only) \
             VALUES (7, 'sandbox', 11, '/mnt/drives/shared', false), \
             (7, 'sandbox', 12, '/mnt/drives/shared', false), \
             (7, 'sandbox', 13, '/mnt/drives/shared', false), \
             (7, 'job', 14, '/mnt/drives/shared', false)",
        ] {
            database.execute_sql(sql).await.unwrap();
        }
        let adapter = SandboxDriveAdapter::new(database.connection_arc());
        assert_eq!(adapter.attached_on(None).await.unwrap(), [11]);
        assert_eq!(adapter.attached_on(Some(3)).await.unwrap(), [12]);
        assert!(adapter.attached_on(Some(4)).await.unwrap().is_empty());
    }
}
