// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The durable record of network attachments imports make before their
//! service is registered (`import_network_joins`), and the startup pass that
//! undoes the ones an interrupted import left.
//!
//! An import of a container on a containerized control plane joins it to the
//! workload network to verify it, and commits the service row only after.
//! A control plane stopping in between used to leave an unregistered
//! database reachable from every workload. The record is written before the
//! connect (`temps_providers_core::externalsvc::import_attach`), completed
//! with the endpoint Docker created, and deleted once the service is
//! registered or the attachment undone. At startup, under the container's
//! reservation, a leftover record's attachment is disconnected only when no
//! service owns the container and its endpoint is still the recorded one.

use std::sync::Arc;

use sea_orm::{
    sea_query::OnConflict, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait,
    QueryFilter, TransactionTrait,
};
use temps_entities::import_network_joins;
use tracing::warn;

use crate::services::{ExternalServiceError, ExternalServiceManager};

/// [`temps_providers_core::externalsvc::import_attach::ImportJoinJournal`] in
/// Temps' database. Each write commits on its own, outside the import's
/// transaction: the record must outlive that transaction rolling back.
pub struct DbImportJoinJournal {
    db: Arc<DatabaseConnection>,
}

impl DbImportJoinJournal {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait]
impl temps_providers_core::externalsvc::import_attach::ImportJoinJournal for DbImportJoinJournal {
    async fn intend(&self, container_id: &str, network: &str) -> Result<(), String> {
        import_network_joins::Entity::insert(import_network_joins::ActiveModel {
            container_id: Set(container_id.to_string()),
            network: Set(network.to_string()),
            endpoint_id: Set(None),
            created_at: Set(chrono::Utc::now()),
        })
        .on_conflict(
            OnConflict::column(import_network_joins::Column::ContainerId)
                .update_columns([
                    import_network_joins::Column::Network,
                    import_network_joins::Column::EndpointId,
                    import_network_joins::Column::CreatedAt,
                ])
                .to_owned(),
        )
        .exec(self.db.as_ref())
        .await
        .map(|_| ())
        .map_err(|error| {
            format!("recording the attachment of container '{container_id}' failed: {error}")
        })
    }

    async fn joined(&self, container_id: &str, endpoint_id: &str) -> Result<(), String> {
        import_network_joins::Entity::update_many()
            .col_expr(
                import_network_joins::Column::EndpointId,
                sea_orm::sea_query::Expr::value(endpoint_id),
            )
            .filter(import_network_joins::Column::ContainerId.eq(container_id))
            .exec(self.db.as_ref())
            .await
            .map(|_| ())
            .map_err(|error| {
                format!(
                    "recording the endpoint of container '{container_id}''s attachment failed: \
                     {error}"
                )
            })
    }

    async fn forget(&self, container_id: &str) -> Result<(), String> {
        import_network_joins::Entity::delete_by_id(container_id.to_string())
            .exec(self.db.as_ref())
            .await
            .map(|_| ())
            .map_err(|error| {
                format!(
                    "clearing the record of container '{container_id}''s attachment failed: \
                     {error}"
                )
            })
    }
}

impl ExternalServiceManager {
    /// The attachment of imported container `container_id` is its registered
    /// service's now: its record goes. Failure is logged; the next start finds
    /// the service owns the container and clears it then.
    pub(super) async fn forget_import_join(&self, container_id: &str) {
        if let Err(error) = import_network_joins::Entity::delete_by_id(container_id.to_string())
            .exec(self.db.as_ref())
            .await
        {
            warn!(
                container_id,
                %error,
                "Could not clear the record of an imported container's attachment"
            );
        }
    }

    /// Undo the network attachments imports interrupted by the last stop
    /// left (see the module documentation). Run at startup. A record whose
    /// container cannot be checked now is kept for the next start.
    pub async fn release_interrupted_import_joins(&self) {
        let records = match import_network_joins::Entity::find()
            .all(self.db.as_ref())
            .await
        {
            Ok(records) => records,
            Err(error) => {
                warn!(%error, "Could not read the attachments interrupted imports left");
                return;
            }
        };
        if records.is_empty() {
            return;
        }
        let Ok(docker) = self.require_docker() else {
            return;
        };
        for record in records {
            match self.release_import_join(&docker, &record).await {
                Ok(true) => self.forget_import_join(&record.container_id).await,
                Ok(false) => {}
                Err(error) => warn!(
                    container_id = %record.container_id,
                    %error,
                    "Could not check an attachment an interrupted import left; checking again at \
                     the next start"
                ),
            }
        }
    }

    /// Settle one record: `Ok(true)` when it can go.
    async fn release_import_join(
        &self,
        docker: &bollard::Docker,
        record: &import_network_joins::Model,
    ) -> Result<bool, ExternalServiceError> {
        let name = match docker
            .inspect_container(
                &record.container_id,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(inspected) => inspected
                .name
                .map(|name| name.trim_start_matches('/').to_string())
                .unwrap_or_default(),
            // The container is gone, and its attachment with it.
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(true),
            Err(error) => {
                return Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "inspecting container '{}' failed: {error}",
                        record.container_id
                    ),
                })
            }
        };
        // Under the container's reservation, so no import of it is under
        // way and no service registers it meanwhile.
        let txn = self.db.begin().await?;
        match self
            .reserve_imported_container(&txn, &record.container_id, &name)
            .await
        {
            Ok(()) => Ok(
                temps_providers_core::externalsvc::import_attach::release_recorded_join(
                    docker,
                    &record.container_id,
                    record.endpoint_id.as_deref(),
                )
                .await,
            ),
            // A service owns the container: the attachment is its.
            Err(ExternalServiceError::ServiceContainerConflict { .. }) => Ok(true),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::ActiveModelTrait;
    use temps_docker_capture::{FakeDocker, Method};
    use temps_entities::external_services;
    use temps_providers_core::externalsvc::import_attach::ImportJoinJournal;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    fn manager(db: Arc<DatabaseConnection>, fake: &FakeDocker) -> ExternalServiceManager {
        let enc = Arc::new(temps_core::EncryptionService::new_from_password(
            "import-joins-test",
        ));
        let dns = Arc::new(temps_dns::DnsRegistry::new(db.clone()));
        ExternalServiceManager::new(db, enc, Arc::new(fake.docker()), dns)
    }

    fn on_network(name: &str, endpoint: &str) -> serde_json::Value {
        serde_json::json!({
            "Id": format!("{name}-id"),
            "Name": format!("/{name}"),
            "NetworkSettings": { "Networks": { (temps_core::NETWORK_NAME.as_str()): {
                "IPAddress": "10.213.0.9", "EndpointID": endpoint,
            } } },
        })
    }

    async fn daemon(container: &str, status: u16, body: serde_json::Value) -> FakeDocker {
        let fake = FakeDocker::start().await.unwrap();
        fake.respond(
            Method::GET,
            &format!("/containers/{container}-id/json"),
            status,
            body,
        );
        fake.respond(Method::POST, "/networks/", 200, serde_json::Value::Null);
        fake
    }

    fn disconnected(fake: &FakeDocker) -> bool {
        fake.calls()
            .iter()
            .any(|call| call.method == "POST" && call.path.ends_with("/disconnect"))
    }

    async fn recorded(db: &DatabaseConnection, container_id: &str) -> bool {
        import_network_joins::Entity::find_by_id(container_id.to_string())
            .one(db)
            .await
            .unwrap()
            .is_some()
    }

    /// At startup an attachment an interrupted import recorded is undone when
    /// no service owns the container and its endpoint is still the recorded
    /// one; a registered service keeps it; a daemon that cannot be asked
    /// keeps the record for the next start.
    #[tokio::test]
    async fn interrupted_import_attachments_are_released_at_startup() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                println!("Skipping import join test: {error}");
                return;
            }
            Err(error) => panic!("import join test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let journal = DbImportJoinJournal::new(db.clone());
        let network = temps_core::NETWORK_NAME.as_str();

        // Unregistered, still on the endpoint the import made: disconnected.
        journal.intend("orphan-db-id", network).await.unwrap();
        journal.joined("orphan-db-id", "endpoint-1").await.unwrap();
        let fake = daemon("orphan-db", 200, on_network("orphan-db", "endpoint-1")).await;
        manager(db.clone(), &fake)
            .release_interrupted_import_joins()
            .await;
        assert!(disconnected(&fake), "{:?}", fake.calls());
        assert!(!recorded(&db, "orphan-db-id").await);

        // Attached again since (an operator's endpoint): left, record cleared.
        journal.intend("reattached-db-id", network).await.unwrap();
        journal
            .joined("reattached-db-id", "endpoint-1")
            .await
            .unwrap();
        let fake = daemon(
            "reattached-db",
            200,
            on_network("reattached-db", "endpoint-2"),
        )
        .await;
        manager(db.clone(), &fake)
            .release_interrupted_import_joins()
            .await;
        assert!(!disconnected(&fake), "{:?}", fake.calls());
        assert!(!recorded(&db, "reattached-db-id").await);

        // Registered after all: the attachment is the service's.
        external_services::ActiveModel {
            name: Set("owned".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            container_name: Set(Some("owned-db".to_string())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        journal.intend("owned-db-id", network).await.unwrap();
        journal.joined("owned-db-id", "endpoint-1").await.unwrap();
        let fake = daemon("owned-db", 200, on_network("owned-db", "endpoint-1")).await;
        manager(db.clone(), &fake)
            .release_interrupted_import_joins()
            .await;
        assert!(!disconnected(&fake), "{:?}", fake.calls());
        assert!(!recorded(&db, "owned-db-id").await);

        // The daemon cannot answer: kept for the next start.
        journal.intend("busy-db-id", network).await.unwrap();
        journal.joined("busy-db-id", "endpoint-1").await.unwrap();
        let fake = daemon("busy-db", 500, serde_json::json!({ "message": "busy" })).await;
        manager(db.clone(), &fake)
            .release_interrupted_import_joins()
            .await;
        assert!(!disconnected(&fake));
        assert!(recorded(&db, "busy-db-id").await);
    }
}
