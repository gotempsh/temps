// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The worker's edge: everything that takes visitor traffic and forwards it
//! to workloads (ADR-123 §1).
//!
//! It is one unit: the route store and its sync client, Shield sync, the
//! signed-in gate channel, the public ingress listeners, and the ingress
//! connectors with the tunnel origin they forward to. It needs no Docker
//! socket of its own and dials workloads at `<mesh address>:<host port>`, so
//! it must run in the network namespace those ports bind in.
//!
//! A Linux worker runs it in the agent process. A Mac worker runs the same
//! code as `temps agent edge` in a container in the Docker app's VM
//! ([`crate::mac_worker::edge`]), because macOS has no route to the mesh.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Notify;

use crate::route_store::{RouteStore, SharedRouteStore};
use crate::AgentConfig;

/// What the edge does about public ingress (ADR 058 D7).
pub enum PublicIngress {
    /// Run the listeners the worker's mode allows.
    Listen {
        /// Started with `--public-ingress-address`: `agent.json` changes are
        /// ignored for this run.
        pinned: bool,
        /// Docker on this worker, so a private listener never admits one of
        /// its networks.
        docker: Option<bollard::Docker>,
    },
    /// Bind nothing, but hold the worker's mode so connectors still run only
    /// where it delegated. A Mac worker's edge: its VM has no address the
    /// LAN or the internet reaches.
    ModeOnly,
}

/// Where and how the edge runs.
pub struct EdgeOptions {
    /// The agent data directory: the route snapshot, connector state and the
    /// public ingress key live under it.
    pub data_dir: PathBuf,
    /// Where tunnel origins listen and whom they admit (see
    /// [`crate::connectors::ConnectorSupervisor::with_origin`]).
    pub origin: crate::connectors::OriginListen,
    pub public_ingress: PublicIngress,
}

/// A started edge.
pub struct Edge {
    /// What the caller's other listeners (internal routing) read too.
    pub routes: SharedRouteStore,
    /// The ingress connectors, to stop them with their grace before the
    /// process exits ([`crate::connectors::ConnectorSupervisor::stop_all`]).
    pub connectors: Arc<crate::connectors::ConnectorSupervisor>,
}

/// Start the edge. Every part runs until `shutdown` is notified; a part that
/// cannot start is logged with what still works and the rest carry on, as
/// the agent always did.
pub fn start(config: &AgentConfig, options: EdgeOptions, shutdown: Arc<Notify>) -> Edge {
    let EdgeOptions {
        data_dir,
        origin,
        public_ingress,
    } = options;

    // Hydrated from disk so the edge serves across restarts while the
    // control plane is briefly unreachable. The sync client long-polls the
    // control plane and applies snapshots into it; every listener reads it.
    let route_store = Arc::new(RouteStore::new(
        data_dir.join("routes").join("snapshot.json"),
    ));
    route_store.load_from_disk();

    match crate::route_sync_client::RouteSyncClient::new_with_ca(
        config.control_plane_url.clone(),
        config.node_id,
        config.token.clone(),
        route_store.clone(),
        shutdown.clone(),
        crate::control_plane_ca(config),
    ) {
        Ok(client) => {
            tokio::spawn(async move {
                client.run().await;
            });
            tracing::info!("route sync client started");
        }
        Err(e) => tracing::warn!(
            error = %e,
            "failed to start route sync client; internal proxy will return 503"
        ),
    }

    // netwatch on this node (ADR 066 D12), when TEMPS_NETWATCH turns it on:
    // its bans join this node's lists.
    route_store
        .shield()
        .start_netwatch(crate::shield::NetwatchConfig::from_env());

    // Shield on the ingress (ADR 066 D10): the snapshot and keys the control
    // plane names in the route snapshot, and the events this edge records.
    match crate::control_plane_client_builder(config)
        .timeout(std::time::Duration::from_secs(60))
        .build()
    {
        Ok(http) => {
            crate::shield::sync::start(
                crate::shield::sync::ShieldSyncConfig {
                    control_plane_url: config.control_plane_url.clone(),
                    node_id: config.node_id,
                    node_token: config.token.clone(),
                    http,
                    private_key_b64: config.public_ingress_private_key.clone(),
                    // Where the ingress manager saves the key it provisions when
                    // `temps join` gave none.
                    key_file: Some(data_dir.join("public-ingress.key")),
                    uploader: Default::default(),
                },
                route_store.shield().clone(),
                shutdown.clone(),
            );
        }
        Err(e) => tracing::warn!(
            error = %e,
            "could not start Shield sync; Shield routes on this node will answer 503"
        ),
    }

    // Signed-in addresses (ADR 065 D8): the ingress redeems sign-in codes and
    // revokes sessions over this node's token channel.
    match crate::gate::GateChannel::new(
        config.control_plane_url.clone(),
        config.node_id,
        config.token.clone(),
        config.node_name.clone(),
        crate::control_plane_ca(config),
    ) {
        Ok(channel) => crate::gate::install(channel),
        Err(e) => tracing::warn!(
            error = %e,
            "could not build the signed-in gate channel; signed-in addresses on this node \
             will say sign-in is unavailable"
        ),
    }

    match public_ingress {
        // Direct worker ingress (ADR 058 D7): the worker's own mode (`temps
        // agent ingress`) decides whether and where it listens.
        PublicIngress::Listen { pinned, docker } => crate::public_ingress_manager::start(
            crate::public_ingress_manager::ManagerConfig {
                private_key_b64: config.public_ingress_private_key.clone(),
                data_dir: data_dir.clone(),
                control_plane_url: config.control_plane_url.clone(),
                control_plane_ca: crate::control_plane_ca(config),
                node_id: config.node_id,
                node_token: config.token.clone(),
                ingress: config.local_ingress(),
                pinned,
                config_path: data_dir.join("agent.json"),
                docker,
            },
            route_store.clone(),
            shutdown.clone(),
            route_store.public_ingress_snapshot().listen,
        ),
        PublicIngress::ModeOnly => {
            crate::public_ingress_manager::hold_mode(config.local_ingress().mode);
            // The listeners are not bound, but the key that opens the
            // certificate bundles and sealed requests the control plane
            // sends this node is still needed: a worker enrolled before
            // keys existed gets one here, as the manager would give it.
            crate::public_ingress_manager::provision_key(
                crate::public_ingress_manager::KeyConfig {
                    private_key_b64: config.public_ingress_private_key.clone(),
                    data_dir: data_dir.clone(),
                    control_plane_url: config.control_plane_url.clone(),
                    control_plane_ca: crate::control_plane_ca(config),
                    node_id: config.node_id,
                    node_token: config.token.clone(),
                },
                shutdown.clone(),
            );
        }
    }

    // Ingress connectors (ADR 058): tunnels such as Cloudflare Tunnel the
    // control plane assigns to this node. Saved specs start even while the
    // control plane is unreachable.
    let supervisor = crate::connectors::ConnectorSupervisor::with_origin(
        data_dir.clone(),
        route_store.clone(),
        shutdown.clone(),
        origin,
    );
    match crate::connectors::sync::ConnectorSync::new(
        config.control_plane_url.clone(),
        config.node_id,
        config.token.clone(),
        crate::control_plane_ca(config),
        Arc::clone(&supervisor),
        data_dir,
        shutdown,
    ) {
        Ok(sync) => {
            tokio::spawn(sync.run());
        }
        Err(error) => tracing::warn!(%error, "ingress connector sync could not start"),
    }

    Edge {
        routes: route_store,
        connectors: supervisor,
    }
}
