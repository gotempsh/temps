// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The container name a worker adopted for a service an earlier release
//! created there under its bare name.
//!
//! A worker provisions such a service in its own container (`cache`, not
//! `redis-cache`), and the variables it returns name that container as the
//! host. The control plane stored no `container_name` for it, so it still
//! addressed the canonical name: link planning looked for `redis-cache` in
//! connection strings naming `cache`, found the link unused, and skipped the
//! DNS rewrite and connectivity checks that make it reachable from another
//! node (#2555 review). Once the worker provisioned it, the name its agent
//! reports is stored, as the agent's create response is for every service a
//! worker creates.

use crate::externalsvc::ServiceType;
use crate::remote_service_client::RemoteServiceClient;
use crate::services::*;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, EntityTrait, QuerySelect, Set};
use std::collections::HashMap;
use temps_entities::external_services;
use tracing::{info, warn};

impl ExternalServiceManager {
    /// After `service`'s worker provisioned it through `client`, store the
    /// legacy container name its agent runs it under when none is stored.
    /// Best effort: a failure is logged, and the next provisioning tries
    /// again.
    pub(super) async fn remember_adopted_container(
        &self,
        client: &RemoteServiceClient,
        service: &external_services::Model,
        service_type: ServiceType,
        parameters: &HashMap<String, serde_json::Value>,
    ) {
        let Some(node_id) = service.node_id else {
            return;
        };
        if stored_container_name(parameters).is_some() {
            return;
        }
        let adopted = async {
            let canonical = EngineSelection::for_parameter_map(
                service.id,
                &service.name,
                service_type,
                parameters,
            )?
            .container_name();
            let running = self
                .resolve_remote_container_name(
                    client,
                    service.id,
                    &service.name,
                    service_type,
                    parameters,
                )
                .await?;
            if running == canonical {
                return Ok(None);
            }
            Ok::<_, ExternalServiceError>(
                self.store_adopted_container_name(service.id, node_id, &running)
                    .await?
                    .then_some(running),
            )
        }
        .await;
        match adopted {
            Ok(Some(container)) => info!(
                service_id = service.id,
                node_id,
                container = %container,
                "Stored the legacy container name service {} runs under on node {}",
                service.id,
                node_id
            ),
            Ok(None) => {}
            Err(error) => warn!(
                service_id = service.id,
                node_id,
                error = %error,
                "Could not store the container name service {} runs under on node {}; links \
                 from other nodes address its canonical name until the next provisioning",
                service.id,
                node_id
            ),
        }
    }

    /// Store `container` as the `container_name` of service `service_id`,
    /// read and written under its row lock: only while it is still on
    /// `node_id` and has none stored. `false` when nothing was written.
    pub(super) async fn store_adopted_container_name(
        &self,
        service_id: i32,
        node_id: i32,
        container: &str,
    ) -> Result<bool, ExternalServiceError> {
        const OPERATION: &str = "storing the adopted container name of";
        let txn = begin_bounded_transaction(&self.db, service_id, OPERATION, SERVICE_LOCK_TIMEOUT)
            .await?;
        let stored = async {
            let current = external_services::Entity::find_by_id(service_id)
                .lock_exclusive()
                .one(&txn)
                .await?
                .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
            if current.node_id != Some(node_id) {
                return Ok(false);
            }
            let mut parameters = self.parameters_of(&current)?;
            if stored_container_name(&parameters).is_some() {
                return Ok(false);
            }
            parameters.insert(
                "container_name".to_string(),
                serde_json::Value::String(container.to_string()),
            );
            let mut active: external_services::ActiveModel = current.into();
            active.config = Set(Some(self.encrypt_parameters(&parameters)?));
            active.updated_at = Set(Utc::now());
            active.update(&txn).await?;
            Ok::<bool, ExternalServiceError>(true)
        }
        .await;
        match stored {
            Ok(true) => {
                txn.commit().await?;
                Ok(true)
            }
            Ok(false) => {
                txn.rollback().await?;
                Ok(false)
            }
            Err(error) => {
                let error = lock_timeout_or_database_error(
                    service_id,
                    OPERATION,
                    SERVICE_LOCK_TIMEOUT,
                    error,
                );
                Err(rollback_before_error(txn, error).await)
            }
        }
    }
}

fn stored_container_name(parameters: &HashMap<String, serde_json::Value>) -> Option<&str> {
    parameters
        .get("container_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use std::sync::Arc;

    /// A fake worker agent whose `status` route reports a container only
    /// for `existing`.
    async fn agent_running(existing: &'static str) -> RemoteServiceClient {
        use axum::{extract::Path, routing::get, Json, Router};

        let app = Router::new().route(
            "/agent/services/{name}/status",
            get(move |Path(name): Path<String>| async move {
                let container_id = (name == existing).then(|| format!("id-{name}"));
                Json(serde_json::json!({
                    "success": true,
                    "data": {
                        "container_name": name,
                        "container_id": container_id,
                        "running": container_id.is_some(),
                        "health": null,
                    },
                    "error": null,
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake agent");
        let address = listener.local_addr().expect("its address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        RemoteServiceClient::new(
            format!("http://{address}"),
            "node-token".to_string(),
            "worker-1".to_string(),
        )
        .expect("an agent client")
    }

    fn legacy_redis(config: serde_json::Value) -> external_services::Model {
        let mut service = encrypted_service_model(5, config);
        service.name = "cache".to_string();
        service.service_type = "redis".to_string();
        service.node_id = Some(2);
        service
    }

    /// Review of #2555: a worker adopted a legacy Redis container `cache`
    /// (its variables name `REDIS_HOST=cache`), but the control plane kept
    /// addressing `redis-cache`, so link planning found the link unused and
    /// skipped what makes it reachable from another node. The adopted name
    /// is stored, and the address the planner and networking read is it.
    #[tokio::test]
    async fn a_container_a_worker_adopted_is_what_links_address() {
        let legacy = legacy_redis(serde_json::json!({ "port": "56379" }));
        let parameters: HashMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({ "port": "56379" })).expect("parameters");
        let mut adopted = legacy.clone();
        adopted.config = encrypted_service_model(
            5,
            serde_json::json!({ "port": "56379", "container_name": "cache" }),
        )
        .config;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // Read under the lock, then written.
                .append_query_results([vec![legacy.clone()], vec![adopted.clone()]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let manager = control_plane_manager_with_db(db.clone());
        let worker = agent_running("cache").await;

        manager
            .remember_adopted_container(&worker, &legacy, ServiceType::Redis, &parameters)
            .await;

        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("the connection is still shared"))
                .into_transaction_log()
        );
        assert!(log.contains("FOR UPDATE"), "read under the row lock: {log}");
        assert!(log.contains("\\\"config\\\" = $"), "stored: {log}");
        assert!(log.contains("COMMIT"), "{log}");

        // What link planning and networking read from the stored row.
        let (container, internal_port, host_port) = ExternalServiceManager::worker_service_address(
            &adopted,
            ServiceType::Redis,
            &serde_json::from_value(serde_json::json!({
                "port": "56379",
                "container_name": "cache",
            }))
            .expect("parameters"),
        )
        .expect("an address");
        assert_eq!(
            (
                container.as_str(),
                internal_port.as_str(),
                host_port.as_str()
            ),
            ("cache", "6379", "56379")
        );
    }

    /// A worker running the canonical container, or a service with a
    /// container name stored, stores nothing.
    #[tokio::test]
    async fn a_canonical_or_stored_container_is_left_as_it_is() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let manager = control_plane_manager_with_db(db.clone());

        let canonical = agent_running("redis-cache").await;
        let unnamed: HashMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({ "port": "56379" })).expect("parameters");
        manager
            .remember_adopted_container(
                &canonical,
                &legacy_redis(serde_json::json!({ "port": "56379" })),
                ServiceType::Redis,
                &unnamed,
            )
            .await;

        let legacy = agent_running("cache").await;
        let named: HashMap<String, serde_json::Value> = serde_json::from_value(
            serde_json::json!({ "port": "56379", "container_name": "redis-cache" }),
        )
        .expect("parameters");
        manager
            .remember_adopted_container(
                &legacy,
                &legacy_redis(serde_json::json!({ "port": "56379" })),
                ServiceType::Redis,
                &named,
            )
            .await;

        drop(manager);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the connection is still shared"))
            .into_transaction_log();
        assert!(log.is_empty(), "nothing read or written: {log:?}");
    }
}
