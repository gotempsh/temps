// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::ServiceResourceLimits;
use crate::externalsvc::error::{EngineError, Result};
use bollard::Docker;
use sea_orm::{prelude::*, *};
use std::sync::Arc;
use tokio::sync::RwLock;
use urlencoding;

mod backup;
mod config;
mod dump_restore;
mod lifecycle;
mod node_recreate;
pub mod project_login;
pub mod project_login_handover;
pub mod project_login_preview;
mod restore;
mod restore_swap;
mod restored_login;
pub mod sandbox;
mod service_impl;
mod standalone_restore;
mod walg;

pub use config::*;
pub use lifecycle::*;
pub use node_recreate::{NodeAfterCreate, NodeRecreate};
use restore::*;
pub use walg::*;

/// Splits a discovered WAL-G stop-sentinel key into its repository and exact base backup name.
pub fn walg_snapshot(location: &str) -> Option<(&str, &str)> {
    let (root, file) = location.rsplit_once("/basebackups_005/")?;
    let name = file.strip_suffix("_backup_stop_sentinel.json")?;
    (root.ends_with("/walg")
        && name.starts_with("base_")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some((root, name))
}

pub use temps_providers_core::externalsvc::walg_fetch::{
    WalgFetchSelector, FETCH_TARGET_USER_DATA_ENV,
};

pub struct PostgresService {
    name: String,
    config: Arc<RwLock<Option<PostgresConfig>>>,
    /// Resource limits captured at init time and reused by `start()` when
    /// recreating a container that was removed externally. Defaults to
    /// unlimited; populated from the `resources` block in the
    /// `ServiceConfig::parameters` JSON.
    resource_limits: Arc<RwLock<ServiceResourceLimits>>,
    docker: Arc<Docker>,
    /// Set when this service runs on a worker node and this instance is its
    /// agent's: a recreate rebuilds the running container from its own
    /// inspected specification instead of the provider's control-plane one.
    node: Option<NodeRecreate>,
    /// The networks the containers of the restore in progress join, besides
    /// the host's bridge ([`crate::externalsvc::RestoreContainerNetwork`]).
    /// `None` outside a restore, and for a restore whose store the bridge
    /// reaches.
    restore_network: Arc<RwLock<Option<Arc<dyn crate::externalsvc::RestoreContainerNetwork>>>>,
}

impl PostgresService {
    pub fn new(name: String, docker: Arc<Docker>) -> Self {
        Self {
            name,
            config: Arc::new(RwLock::new(None)),
            resource_limits: Arc::new(RwLock::new(ServiceResourceLimits::default())),
            docker,
            node: None,
            restore_network: Arc::new(RwLock::new(None)),
        }
    }

    /// This service, as the agent of the worker node running it sees it:
    /// see [`NodeRecreate`].
    pub fn on_node(mut self, node: NodeRecreate) -> Self {
        self.node = Some(node);
        self
    }

    /// Run `restore` with every container this service creates meanwhile
    /// joining `network` ([`Self::join_restore_network`]). The instance is
    /// shared with the service's other operations, so the network is
    /// forgotten when the restore ends, whatever its outcome.
    pub(crate) async fn with_restore_network<T>(
        &self,
        network: Option<Arc<dyn crate::externalsvc::RestoreContainerNetwork>>,
        restore: impl std::future::Future<Output = T>,
    ) -> T {
        if network.is_none() {
            return restore.await;
        }
        *self.restore_network.write().await = network;
        let outcome = restore.await;
        *self.restore_network.write().await = None;
        outcome
    }

    /// Run `work` (a rollback putting the original data back) with the
    /// restore's network set aside: what it recreates reads nothing from the
    /// backup's store and must start as it did before the restore.
    pub(crate) async fn without_restore_network<T>(
        &self,
        work: impl std::future::Future<Output = T>,
    ) -> T {
        let network = self.restore_network.write().await.take();
        let outcome = work.await;
        if network.is_some() {
            *self.restore_network.write().await = network;
        }
        outcome
    }

    /// Attach `container` to the restore's network before it starts
    /// ([`crate::externalsvc::RestoreContainerNetwork::attach`]). Nothing to
    /// do outside a restore that needs one.
    pub(crate) async fn attach_restore_network(&self, container: &str) -> Result<()> {
        let Some(network) = self.restore_network.read().await.clone() else {
            return Ok(());
        };
        network
            .attach(container)
            .await
            .map_err(|error| self.restore_network_error(container, &error))
    }

    /// Wait until the running `container` routes over the restore's network
    /// ([`crate::externalsvc::RestoreContainerNetwork::await_routes`]).
    pub(crate) async fn await_restore_routes(&self, container: &str) -> Result<()> {
        let Some(network) = self.restore_network.read().await.clone() else {
            return Ok(());
        };
        network
            .await_routes(container)
            .await
            .map_err(|error| self.restore_network_error(container, &error))
    }

    /// Start the stopped imported `container` again. During a restore whose
    /// store is reached over the overlay it is treated as a managed
    /// container is: on the network before it starts into recovery, then
    /// its routes confirmed (which writes the marker its recovery waits
    /// for; a `/tmp` on tmpfs lost it with the stop) before anyone waits
    /// for its health.
    pub(crate) async fn start_stopped_imported(&self, container: &str) -> Result<()> {
        self.attach_restore_network(container).await?;
        self.docker
            .start_container(
                container,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| {
                EngineError::failed(
                    &self.name,
                    format!("Failed to start imported PostgreSQL container {container}: {e}"),
                )
            })?;
        self.await_restore_routes(container).await
    }

    /// Both steps, for a container that already runs.
    pub(crate) async fn join_restore_network(&self, container: &str) -> Result<()> {
        self.attach_restore_network(container).await?;
        self.await_restore_routes(container).await
    }

    fn restore_network_error(
        &self,
        container: &str,
        error: &crate::externalsvc::RestoreNetworkError,
    ) -> EngineError {
        restore_network_error(&self.name, container, error)
    }
}

/// The engine error for a restore whose `container` failed on the way to
/// the backup's store: a network failure says so; a container that stopped
/// is reported as itself, since no network setting would fix it.
fn restore_network_error(
    service: &str,
    container: &str,
    error: &crate::externalsvc::RestoreNetworkError,
) -> EngineError {
    let message = if error.is_network_failure() {
        format!(
            "the restore's container '{container}' cannot reach the backup's store over the \
             overlay network: {error}"
        )
    } else {
        format!("the restore's container '{container}' did not stay up: {error}")
    };
    EngineError::failed(service, message)
}

/// Importing data from an external PostgreSQL server (see `crate::data_import`).
mod data_import;

#[cfg(test)]
mod restore_network_error_tests {
    use super::restore_network_error;
    use crate::externalsvc::RestoreNetworkError;

    /// A restore whose container crash-loops is reported as that crash,
    /// with its logs: not as a store it could not resolve or reach.
    #[test]
    fn a_container_that_stopped_is_not_reported_as_the_network() {
        let error = restore_network_error(
            "orders-copy",
            "postgres-orders-copy",
            &RestoreNetworkError::ContainerNotRunning {
                container: "postgres-orders-copy".to_string(),
                status: "restarting".to_string(),
                exit_code: Some(1),
                restarts: 3,
                last_logs: "FATAL:  could not load server certificate file".to_string(),
            },
        )
        .to_string();
        assert!(error.contains("did not stay up"), "{error}");
        assert!(error.contains("restarted 3 times"), "{error}");
        assert!(
            error.contains("could not load server certificate file"),
            "{error}"
        );
        for network_word in ["reach the backup's store", "overlay", "resolve"] {
            assert!(!error.contains(network_word), "{network_word} in: {error}");
        }
    }

    #[test]
    fn a_store_that_cannot_be_resolved_is_still_the_networks_failure() {
        let error = restore_network_error(
            "orders-copy",
            "postgres-orders-copy",
            &RestoreNetworkError::StoreUnresolved {
                container: "postgres-orders-copy".to_string(),
                store_host: "store.overlay.internal".to_string(),
                waited_secs: 20,
            },
        )
        .to_string();
        assert!(error.contains("cannot reach the backup's store"), "{error}");
        assert!(error.contains("could not resolve the store"), "{error}");
    }
}
