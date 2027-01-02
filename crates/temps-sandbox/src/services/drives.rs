// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The sandbox side of drives: which sandboxes exist and where, and how a
//! node that runs sandboxes receives its drives. Everything else about
//! drives is in `temps-workload-drives`.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_entities::sandboxes;
use temps_sandbox_providers::SandboxProvider;
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_drives::spec::{DriveHostCapability, DriveMountStatus, DriveSpec};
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
    ) -> Result<Vec<DriveMountStatus>, DriveError> {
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
}
