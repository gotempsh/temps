// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Start the containers Docker could not start because the mesh address they
//! publish on did not exist yet.
//!
//! At boot Docker starts every container with a restart policy before
//! `temps-agent` (which runs after `docker.service`) has created
//! `temps-wg0`. A container that publishes a port on this node's mesh
//! address then fails to start with
//!
//! ```text
//! failed to bind host port 10.201.0.8:6263/tcp: cannot assign requested address
//! ```
//!
//! and Docker never retries it: restart policies apply to a container whose
//! process exited, not to a start that failed. Only the agent knows when the
//! address exists, so once it has brought the mesh interface up it starts
//! exactly those containers again.
//!
//! A container is started only when all of these hold, so nothing the
//! operator stopped, and nothing that failed for another reason, is touched:
//!
//! - it is not running (`created` or `exited`);
//! - its restart policy asks Docker to keep it running (`always`,
//!   `unless-stopped` or `on-failure`): this restores what Docker would have
//!   done had the address existed;
//! - its last start failed with "cannot assign requested address";
//! - it publishes at least one port on the mesh address.
//!
//! Docker can also drop the container's attachment to the network it was
//! created on (`HostConfig.NetworkMode`) when that start fails, as a Mac
//! worker's Docker app does: starting the container as it is would run it
//! with no network and no published port, unreachable by name. Such a
//! container is reconnected to that network first, then started.
//!
//! Docker can also run such a container anyway, detached and with only a
//! loopback interface, and record no start error: after a Mac worker's VM
//! restart both happen. A running container is repaired too when it keeps
//! running by policy and a port it binds on the mesh address is not
//! published, which no successful start leaves behind: it is reconnected
//! to the user-defined network it was created on if it lost it, then
//! restarted so its ports are published. One that cannot be reconnected is
//! left running. A failed repair of a running container is retried by the
//! scan itself with capped backoff until it succeeds, also while the
//! control plane is unreachable and no further sync tick comes; being
//! selected by its unpublished ports, a container whose reconnect worked
//! but whose restart failed is picked up again. A stopped container that
//! fails to start is reported once and left alone.
//!
//! A failed Docker listing is retried with capped backoff until Docker
//! answers, inside the scan itself, so a Docker daemon that is slow to come
//! up at boot does not leave the containers stopped, also while the agent
//! runs from its offline snapshot and never completes a sync. The address is
//! only recorded as checked once a scan's listing succeeded. Once it has
//! started a container the scan installs the overlay peer routes inside
//! every overlay container, with the inputs the sync loop's last route sweep
//! used: that sweep may have listed the running containers before the start,
//! and an agent running from its offline snapshot sweeps only once.

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::time::Duration;

use async_trait::async_trait;
use bollard::models::{ContainerInspectResponse, ContainerStateStatusEnum, RestartPolicyNameEnum};
use bollard::Docker;
use temps_core::retry::RetryConfig;
use temps_network::Peer;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// How long a scan waits for the sync loop's first route sweep before
/// leaving the routes of the containers it started to a later sweep. The
/// sweep runs in the same sync tick that launches the scan, so this is only
/// reached when that tick failed to apply the overlay.
const ROUTE_SWEEP_WAIT: Duration = Duration::from_secs(300);

/// The kernel's `EADDRNOTAVAIL` text, as Docker reports a published port
/// whose host address is not assigned to any interface.
const ADDRESS_NOT_AVAILABLE: &str = "cannot assign requested address";

/// A container whose last start failed because the mesh address was missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StrandedContainer {
    pub container_id: String,
    pub container_name: String,
    /// `sh.temps.deploy_id`, for app deployments.
    pub deployment_id: Option<String>,
    /// `sh.temps.service.name`, for services created through the agent API.
    pub service_name: Option<String>,
    /// Docker's error from the failed start.
    pub start_error: String,
    /// The user-defined network the container was created on, when the
    /// failed start left it detached from that network.
    pub detached_from: Option<String>,
    /// Docker runs it anyway without its mesh ports published: it is
    /// restarted rather than started.
    pub running: bool,
}

/// The user-defined network `inspect` was created on, when the container is
/// no longer attached to it. `None` for Docker's built-in modes.
fn detached_network(inspect: &ContainerInspectResponse) -> Option<String> {
    let mode = inspect.host_config.as_ref()?.network_mode.as_deref()?;
    let builtin = matches!(mode, "" | "default" | "bridge" | "host" | "none");
    if builtin || mode.starts_with("container:") {
        return None;
    }
    let attached = inspect
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
        .is_some_and(|networks| networks.contains_key(mode));
    (!attached).then(|| mode.to_string())
}

/// Whether a port `inspect` binds on `address` is not published: Docker ran
/// the container without the binding it was created with.
fn mesh_ports_unpublished(inspect: &ContainerInspectResponse, address: &str) -> bool {
    let published = inspect
        .network_settings
        .as_ref()
        .and_then(|settings| settings.ports.as_ref());
    inspect
        .host_config
        .as_ref()
        .and_then(|host_config| host_config.port_bindings.as_ref())
        .into_iter()
        .flatten()
        .filter(|(_, bindings)| {
            bindings
                .iter()
                .flatten()
                .any(|binding| binding.host_ip.as_deref() == Some(address))
        })
        .any(|(port, _)| {
            !published
                .and_then(|ports| ports.get(port))
                .into_iter()
                .flatten()
                .flatten()
                .any(|binding| binding.host_ip.as_deref() == Some(address))
        })
}

/// Decide from `docker inspect` whether a container is stranded by the
/// missing mesh address `address`; `None` when it must be left alone.
pub(crate) fn stranded_on(
    inspect: &ContainerInspectResponse,
    address: Ipv4Addr,
) -> Option<StrandedContainer> {
    let state = inspect.state.as_ref()?;
    let running =
        state.running == Some(true) && state.status == Some(ContainerStateStatusEnum::RUNNING);
    let stopped = state.running != Some(true)
        && matches!(
            state.status,
            Some(ContainerStateStatusEnum::CREATED | ContainerStateStatusEnum::EXITED)
        );
    if !running && !stopped {
        return None;
    }
    let start_error = state.error.as_deref().map(str::trim).unwrap_or_default();
    // Docker records no error for the start it let through detached.
    if stopped
        && !start_error
            .to_ascii_lowercase()
            .contains(ADDRESS_NOT_AVAILABLE)
    {
        return None;
    }

    let host_config = inspect.host_config.as_ref()?;
    let keep_running = host_config
        .restart_policy
        .as_ref()
        .and_then(|policy| policy.name.as_ref())
        .is_some_and(|name| match name {
            RestartPolicyNameEnum::ALWAYS
            | RestartPolicyNameEnum::UNLESS_STOPPED
            | RestartPolicyNameEnum::ON_FAILURE => true,
            RestartPolicyNameEnum::NO | RestartPolicyNameEnum::EMPTY => false,
        });
    if !keep_running {
        return None;
    }

    let address = address.to_string();
    let publishes_on_mesh = host_config
        .port_bindings
        .iter()
        .flat_map(HashMap::values)
        .flatten()
        .flatten()
        .any(|binding| binding.host_ip.as_deref() == Some(address.as_str()));
    if !publishes_on_mesh {
        return None;
    }
    if running && !mesh_ports_unpublished(inspect, &address) {
        return None;
    }
    let detached_from = detached_network(inspect);

    let labels = inspect
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref());
    Some(StrandedContainer {
        container_id: inspect.id.clone().unwrap_or_default(),
        container_name: inspect
            .name
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_string(),
        deployment_id: labels.and_then(|labels| labels.get("sh.temps.deploy_id").cloned()),
        service_name: labels.and_then(|labels| labels.get("sh.temps.service.name").cloned()),
        start_error: start_error.to_string(),
        detached_from,
        running,
    })
}

/// The Docker calls [`start_stranded_containers`] needs, so the selection and
/// start logic is testable without a daemon.
#[async_trait]
pub(crate) trait ContainerEngine: Send + Sync {
    /// IDs of every container that is `created`, `exited` or `running`.
    async fn candidate_container_ids(&self) -> Result<Vec<String>, String>;
    async fn inspect(&self, container_id: &str) -> Result<ContainerInspectResponse, String>;
    async fn start(&self, container_id: &str) -> Result<(), String>;
    async fn restart(&self, container_id: &str) -> Result<(), String>;
    /// Attach a container to `network`, with Docker's defaults.
    async fn connect_network(&self, container_id: &str, network: &str) -> Result<(), String>;
    /// Install the overlay peer routes inside every running overlay
    /// container (`ip route replace`, so repeating it changes nothing).
    async fn sweep_routes(&self, routes: &RouteSweep) -> Result<(), String>;
}

/// The inputs of the sync loop's container route sweep, published by every
/// sweep so a scan can repeat it for the containers it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RouteSweep {
    /// The overlay's Docker network.
    pub overlay_network: String,
    /// This node's overlay bridge address, the containers' gateway.
    pub bridge_gateway: String,
    /// The peers whose subnets are routed through the gateway.
    pub peers: Vec<Peer>,
}

#[async_trait]
impl ContainerEngine for Docker {
    async fn candidate_container_ids(&self) -> Result<Vec<String>, String> {
        use bollard::query_parameters::ListContainersOptions;

        let filters = HashMap::from([(
            "status".to_string(),
            vec![
                "created".to_string(),
                "exited".to_string(),
                "running".to_string(),
            ],
        )]);
        let listed = self
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .map_err(|e| format!("listing containers: {e}"))?;
        Ok(listed
            .into_iter()
            .filter_map(|summary| summary.id)
            .collect())
    }

    async fn inspect(&self, container_id: &str) -> Result<ContainerInspectResponse, String> {
        use bollard::query_parameters::InspectContainerOptions;

        self.inspect_container(container_id, None::<InspectContainerOptions>)
            .await
            .map_err(|e| format!("inspecting container {container_id}: {e}"))
    }

    async fn start(&self, container_id: &str) -> Result<(), String> {
        use bollard::query_parameters::StartContainerOptions;

        self.start_container(container_id, None::<StartContainerOptions>)
            .await
            .map_err(|e| format!("starting container {container_id}: {e}"))
    }

    async fn restart(&self, container_id: &str) -> Result<(), String> {
        use bollard::query_parameters::RestartContainerOptions;

        self.restart_container(container_id, None::<RestartContainerOptions>)
            .await
            .map_err(|e| format!("restarting container {container_id}: {e}"))
    }

    async fn connect_network(&self, container_id: &str, network: &str) -> Result<(), String> {
        use bollard::models::NetworkConnectRequest;

        let request = NetworkConnectRequest {
            container: container_id.to_string(),
            ..Default::default()
        };
        Docker::connect_network(self, network, request)
            .await
            .map_err(|e| format!("connecting container {container_id} to network {network}: {e}"))
    }

    async fn sweep_routes(&self, routes: &RouteSweep) -> Result<(), String> {
        temps_network::overlay_routes::sweep_container_routes(
            self,
            &routes.overlay_network,
            &routes.bridge_gateway,
            &routes.peers,
            // A full pass, like the sync loop's.
            &mut HashSet::new(),
        )
        .await
        .map_err(|e| {
            format!(
                "sweeping container routes on {}: {e}",
                routes.overlay_network
            )
        })
    }
}

/// When the sync loop scans for stranded containers: once per mesh address
/// this process brought up, and again after every interface rebuild (anything
/// Docker tried to start while the interface was gone failed the same way).
/// An address counts as scanned only once a scan's Docker listing succeeded,
/// and a second scan never runs alongside the first: a rebuild while one
/// runs replaces it, since a scan inspects every container afresh and the
/// sync loop may not call again soon (no tick reconciles the mesh while the
/// control plane is unreachable).
#[derive(Debug, Default)]
pub(crate) struct StrandedScan {
    /// The mesh address the last successful scan covered.
    completed_for: Option<Ipv4Addr>,
    /// An interface rebuild that no scan launched since has covered.
    rebuild_pending: bool,
    /// The running scan and the address it covers. Its output is whether
    /// its Docker listing succeeded.
    running: Option<(Ipv4Addr, JoinHandle<bool>)>,
}

impl StrandedScan {
    /// Called on every tick the mesh interface is up on `address`; launches
    /// a scan through `spawn` when one is due.
    pub(crate) async fn on_mesh_ready<F>(&mut self, address: Ipv4Addr, rebuilt: bool, spawn: F)
    where
        F: FnOnce(Ipv4Addr) -> JoinHandle<bool>,
    {
        self.rebuild_pending |= rebuilt;
        if let Some((scanned, handle)) = self.running.take() {
            if !handle.is_finished() {
                if scanned == address && !self.rebuild_pending {
                    self.running = Some((scanned, handle));
                    return;
                }
                // For an address this node no longer has, or begun before
                // the interface was rebuilt, so it may have listed before
                // Docker failed new starts: scan afresh instead. What it
                // left half done is found again by the new scan.
                handle.abort();
            } else if handle.await.unwrap_or(false) {
                // Finished, so this does not wait. A panicked scan counts as
                // failed and runs again.
                self.completed_for = Some(scanned);
            }
        }
        if self.rebuild_pending || self.completed_for != Some(address) {
            self.rebuild_pending = false;
            // Until this scan succeeds the address is not covered: a scan
            // for a rebuild that fails runs again on the next tick.
            self.completed_for = None;
            self.running = Some((address, spawn(address)));
        }
    }
}

/// What one pass of [`start_stranded_containers`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StartReport {
    /// Names of the containers started.
    pub started: Vec<String>,
    /// Containers that still failed to start, with Docker's error.
    pub failed: Vec<(String, String)>,
    /// A running container's repair failed: the pass is repeated.
    pub retry: bool,
}

/// Start every container stranded by the mesh address `address` not existing
/// when Docker tried to start it. Called once the mesh interface is up.
///
/// Best effort: a container that cannot be inspected or started is logged
/// and skipped. Only failing to list containers at all is an error.
pub(crate) async fn start_stranded_containers(
    engine: &dyn ContainerEngine,
    address: Ipv4Addr,
) -> Result<StartReport, String> {
    let mut report = StartReport::default();
    for container_id in engine.candidate_container_ids().await? {
        let inspect = match engine.inspect(&container_id).await {
            Ok(inspect) => inspect,
            Err(error) => {
                // Removed between the list and the inspect, most likely.
                warn!(%container_id, %error, "skipping a container that could not be inspected");
                continue;
            }
        };
        let Some(container) = stranded_on(&inspect, address) else {
            continue;
        };
        let reconnected = match &container.detached_from {
            Some(network) => {
                engine
                    .connect_network(&container.container_id, network)
                    .await
            }
            None => Ok(()),
        };
        if let (Err(error), Some(network)) = (&reconnected, &container.detached_from) {
            warn!(
                container_id = %container.container_id,
                container_name = %container.container_name,
                network = %network,
                %error,
                running = container.running,
                "could not reconnect a container to its network; leaving it as Docker left it \
                 rather than running it with no network"
            );
            report.retry |= container.running;
            report
                .failed
                .push((container.container_name, error.clone()));
            continue;
        }
        let started = if container.running {
            engine.restart(&container.container_id).await
        } else {
            engine.start(&container.container_id).await
        };
        match started {
            Ok(()) => {
                info!(
                    container_id = %container.container_id,
                    container_name = %container.container_name,
                    deployment_id = container.deployment_id.as_deref().unwrap_or("-"),
                    service_name = container.service_name.as_deref().unwrap_or("-"),
                    mesh_address = %address,
                    previous_error = %container.start_error,
                    reconnected_network = container.detached_from.as_deref().unwrap_or("-"),
                    restarted = container.running,
                    "started a container Docker could not start before this node's WireGuard \
                     mesh address existed"
                );
                report.started.push(container.container_name);
            }
            Err(error) => {
                warn!(
                    container_id = %container.container_id,
                    container_name = %container.container_name,
                    deployment_id = container.deployment_id.as_deref().unwrap_or("-"),
                    service_name = container.service_name.as_deref().unwrap_or("-"),
                    mesh_address = %address,
                    %error,
                    "could not start a container that failed to start before this node's \
                     WireGuard mesh address existed; start it with `docker start` once the \
                     cause is fixed"
                );
                report.retry |= container.running;
                report.failed.push((container.container_name, error));
            }
        }
    }
    Ok(report)
}

/// Backoff between Docker listings that failed: 5 s doubling to a 60 s cap,
/// one list call a minute for as long as Docker does not answer.
fn listing_retry() -> RetryConfig {
    RetryConfig::new(LISTING_WARN_EVERY)
        .with_base_delay(Duration::from_secs(5))
        .with_max_delay(Duration::from_secs(60))
}

/// A listing that keeps failing is logged at `warn` on the first failure and
/// then every this many failures, at `debug` otherwise.
const LISTING_WARN_EVERY: u32 = 10;

/// Start the stranded containers, retrying a failed Docker listing with
/// `retry`'s backoff until one succeeds. Never gives up: the agent cannot
/// learn from anywhere else that Docker came back, least of all while it
/// runs from its offline snapshot and completes no sync.
async fn start_once_docker_answers(
    engine: &dyn ContainerEngine,
    address: Ipv4Addr,
    retry: &RetryConfig,
) -> StartReport {
    let mut failures: u32 = 0;
    loop {
        match start_stranded_containers(engine, address).await {
            Ok(report) => {
                if failures > 0 {
                    info!(
                        mesh_address = %address,
                        failed_attempts = failures,
                        "Docker answers again; looked for containers stranded by the missing \
                         WireGuard mesh address"
                    );
                }
                return report;
            }
            Err(error) => {
                let delay = retry.compute_delay(failures);
                failures = failures.saturating_add(1);
                if failures == 1 || failures.is_multiple_of(retry.max_attempts.max(1)) {
                    warn!(
                        mesh_address = %address,
                        %error,
                        failed_attempts = failures,
                        retry_in_secs = delay.as_secs(),
                        "could not look for containers that failed to publish on the WireGuard \
                         mesh address before it existed; retrying until Docker answers. \
                         Meanwhile check `docker ps -a` for containers exited with \"cannot \
                         assign requested address\""
                    );
                } else {
                    debug!(
                        mesh_address = %address,
                        %error,
                        failed_attempts = failures,
                        "Docker listing for stranded containers failed again"
                    );
                }
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// One scan: start the stranded containers once Docker answers, then
/// install the overlay routes of the containers it started. `routes` is
/// `None` on a node that runs no overlay (a Mac worker): no sweep ever
/// comes there, so the scan does not wait for one.
pub(crate) async fn run_scan(
    engine: &dyn ContainerEngine,
    address: Ipv4Addr,
    retry: &RetryConfig,
    routes: Option<watch::Receiver<Option<RouteSweep>>>,
    route_wait: Duration,
) {
    let (report, routes_owed) = repair_until_done(engine, address, retry, routes.as_ref()).await;
    if report.started.is_empty() && report.failed.is_empty() {
        return;
    }
    info!(
        mesh_address = %address,
        started = report.started.len(),
        failed = report.failed.len(),
        "restarted containers whose published ports could not bind the WireGuard mesh \
         address before it existed"
    );
    if let Some(routes) = routes.filter(|_| routes_owed) {
        install_routes(engine, address, routes, route_wait).await;
    }
}

/// Repeat the pass while a running container's repair fails, with
/// `retry`'s backoff: a running container without its mesh ports is
/// unreachable, and nothing else repairs it. Returns every container
/// started across the passes and the last pass's failures, and whether
/// some of them still need their overlay routes.
///
/// Containers a pass started get their routes before the next backoff when
/// the sync loop has already published a sweep, so one repair that keeps
/// failing does not hold back the others' routes. Waiting for a first sweep
/// is left to the caller, after the last pass: it never delays a retry.
async fn repair_until_done(
    engine: &dyn ContainerEngine,
    address: Ipv4Addr,
    retry: &RetryConfig,
    routes: Option<&watch::Receiver<Option<RouteSweep>>>,
) -> (StartReport, bool) {
    let mut started = Vec::new();
    let mut routes_owed = false;
    let mut failures: u32 = 0;
    loop {
        let report = start_once_docker_answers(engine, address, retry).await;
        routes_owed |= !report.started.is_empty();
        started.extend(report.started);
        if !report.retry {
            let report = StartReport {
                started,
                failed: report.failed,
                retry: false,
            };
            return (report, routes_owed);
        }
        if routes_owed {
            let published = routes.and_then(|routes| routes.borrow().clone());
            if let Some(sweep) = published {
                sweep_started_routes(engine, address, &sweep).await;
                routes_owed = false;
            }
        }
        let delay = retry.compute_delay(failures);
        failures = failures.saturating_add(1);
        warn!(
            mesh_address = %address,
            failed = report.failed.len(),
            failed_attempts = failures,
            retry_in_secs = delay.as_secs(),
            "could not repair every running container Docker left without its WireGuard mesh \
             ports; retrying"
        );
        tokio::time::sleep(delay).await;
    }
}

/// Repeat the sync loop's route sweep for containers a scan started,
/// waiting up to `wait` for the loop to publish its first sweep.
async fn install_routes(
    engine: &dyn ContainerEngine,
    address: Ipv4Addr,
    mut routes: watch::Receiver<Option<RouteSweep>>,
    wait: Duration,
) {
    let published = tokio::time::timeout(wait, routes.wait_for(Option::is_some))
        .await
        .ok()
        .and_then(|waited| waited.ok().map(|sweep| Option::clone(&sweep)))
        .flatten();
    let Some(sweep) = published else {
        warn!(
            mesh_address = %address,
            wait_secs = wait.as_secs(),
            "the overlay was not applied while starting containers stranded by the missing \
             WireGuard mesh address; their peer routes are installed by the next network sync \
             that applies it"
        );
        return;
    };
    sweep_started_routes(engine, address, &sweep).await;
}

/// Repeat `sweep` for the containers a scan started; a failure is logged,
/// and the next network sync retries it.
async fn sweep_started_routes(engine: &dyn ContainerEngine, address: Ipv4Addr, sweep: &RouteSweep) {
    if let Err(error) = engine.sweep_routes(sweep).await {
        warn!(
            mesh_address = %address,
            %error,
            "could not install overlay peer routes in containers started after the WireGuard \
             mesh address came up; the next network sync retries"
        );
    }
}

/// Connect to the local Docker daemon and run [`run_scan`]. Spawned by the
/// network sync loop off its reconcile path once the mesh interface is up;
/// its output is whether the address is covered (see [`StrandedScan`]):
/// false only when no Docker client could be built (a malformed
/// `DOCKER_HOST`), which no retry inside the scan can fix.
pub(crate) async fn start_containers_stranded_on_mesh(
    address: Ipv4Addr,
    routes: Option<watch::Receiver<Option<RouteSweep>>>,
) -> bool {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(docker) => docker,
        Err(error) => {
            warn!(
                mesh_address = %address,
                %error,
                "could not create a Docker client to start containers that failed to publish on \
                 the WireGuard mesh address before it existed; check DOCKER_HOST for this agent. \
                 The next completed network sync tries again. Meanwhile check `docker ps -a` for \
                 containers exited with \"cannot assign requested address\""
            );
            return false;
        }
    };
    run_scan(&docker, address, &listing_retry(), routes, ROUTE_SWEEP_WAIT).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    const MESH: Ipv4Addr = Ipv4Addr::new(10, 201, 0, 8);

    /// `docker inspect` of a container whose start failed at boot, shaped
    /// like a reported worker reboot: `Exited (128)` with the bind error.
    fn inspect_json(
        id: &str,
        status: &str,
        restart_policy: &str,
        host_ip: &str,
        error: &str,
    ) -> ContainerInspectResponse {
        let json = serde_json::json!({
            "Id": id,
            "Name": format!("/{id}-name"),
            "State": {
                "Status": status,
                "Running": status == "running",
                "ExitCode": 128,
                "Error": error,
            },
            "HostConfig": {
                "RestartPolicy": { "Name": restart_policy, "MaximumRetryCount": 0 },
                "PortBindings": {
                    "80/tcp": [{ "HostIp": host_ip, "HostPort": "6263" }]
                }
            },
            // A running container publishes what it binds.
            "NetworkSettings": {
                "Ports": if status == "running" {
                    serde_json::json!({ "80/tcp": [{ "HostIp": host_ip, "HostPort": "6263" }] })
                } else {
                    serde_json::json!({})
                }
            },
            "Config": {
                "Labels": {
                    "sh.temps.managed": "true",
                    "sh.temps.deploy_id": "41",
                }
            }
        });
        serde_json::from_value(json).expect("valid inspect fixture")
    }

    const BIND_ERROR: &str = "failed to set up container networking: driver failed programming \
        external connectivity on endpoint app-1: failed to bind host port 10.201.0.8:6263/tcp: \
        cannot assign requested address";

    #[test]
    fn a_container_that_could_not_bind_the_missing_mesh_address_is_stranded() {
        let inspect = inspect_json("app", "exited", "unless-stopped", "10.201.0.8", BIND_ERROR);

        let stranded = stranded_on(&inspect, MESH).expect("stranded");

        assert_eq!(stranded.container_id, "app");
        assert_eq!(stranded.container_name, "app-name");
        assert_eq!(stranded.deployment_id.as_deref(), Some("41"));
        assert_eq!(stranded.start_error, BIND_ERROR);
    }

    #[test]
    fn every_keep_running_policy_counts_and_created_containers_too() {
        for policy in ["always", "unless-stopped", "on-failure"] {
            for status in ["exited", "created"] {
                let inspect = inspect_json("app", status, policy, "10.201.0.8", BIND_ERROR);
                assert!(
                    stranded_on(&inspect, MESH).is_some(),
                    "policy {policy}, status {status}"
                );
            }
        }
    }

    #[test]
    fn a_container_without_a_restart_policy_is_left_alone() {
        for policy in ["no", ""] {
            let inspect = inspect_json("app", "exited", policy, "10.201.0.8", BIND_ERROR);
            assert_eq!(stranded_on(&inspect, MESH), None, "policy {policy:?}");
        }
    }

    #[test]
    fn a_container_the_operator_stopped_is_left_alone() {
        // `docker stop` leaves no start error behind.
        let inspect = inspect_json("app", "exited", "unless-stopped", "10.201.0.8", "");
        assert_eq!(stranded_on(&inspect, MESH), None);
    }

    #[test]
    fn a_container_that_failed_for_another_reason_is_left_alone() {
        let inspect = inspect_json(
            "app",
            "exited",
            "always",
            "10.201.0.8",
            "driver failed programming external connectivity: Bind for 10.201.0.8:6263 \
             failed: port is already allocated",
        );
        assert_eq!(stranded_on(&inspect, MESH), None);
    }

    #[test]
    fn a_container_publishing_on_another_address_is_left_alone() {
        let inspect = inspect_json("app", "exited", "always", "192.0.2.10", BIND_ERROR);
        assert_eq!(stranded_on(&inspect, MESH), None);
    }

    #[test]
    fn a_running_or_restarting_container_is_left_alone() {
        for status in ["running", "restarting", "paused", "dead"] {
            let inspect = inspect_json("app", status, "always", "10.201.0.8", BIND_ERROR);
            assert_eq!(stranded_on(&inspect, MESH), None, "status {status}");
        }
    }

    #[test]
    fn a_container_without_published_ports_is_left_alone() {
        let mut inspect = inspect_json("app", "exited", "always", "10.201.0.8", BIND_ERROR);
        if let Some(host_config) = inspect.host_config.as_mut() {
            host_config.port_bindings = None;
        }
        assert_eq!(stranded_on(&inspect, MESH), None);
    }

    /// A scan that has already finished with `outcome`.
    fn finished(outcome: bool) -> impl FnOnce(Ipv4Addr) -> JoinHandle<bool> {
        move |_| tokio::spawn(async move { outcome })
    }

    /// Wait for the running scan, if any, to finish.
    async fn settle(scan: &StrandedScan) {
        while scan.running.as_ref().is_some_and(|(_, h)| !h.is_finished()) {
            tokio::task::yield_now().await;
        }
    }

    /// Run `on_mesh_ready` and report whether it launched a scan.
    async fn ready(
        scan: &mut StrandedScan,
        address: Ipv4Addr,
        rebuilt: bool,
        outcome: bool,
    ) -> bool {
        let launched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = launched.clone();
        let spawn = finished(outcome);
        scan.on_mesh_ready(address, rebuilt, move |address| {
            seen.store(true, Ordering::SeqCst);
            spawn(address)
        })
        .await;
        settle(scan).await;
        launched.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn the_scan_runs_once_per_mesh_address_and_after_every_rebuild() {
        let other = Ipv4Addr::new(10, 201, 0, 9);
        let mut scan = StrandedScan::default();
        // First time the mesh is up in this process.
        assert!(ready(&mut scan, MESH, false, true).await);
        // Every later tick on the same interface.
        assert!(!ready(&mut scan, MESH, false, true).await);
        assert!(!ready(&mut scan, MESH, false, true).await);
        // The interface was recreated, or moved to another address.
        assert!(ready(&mut scan, MESH, true, true).await);
        assert!(!ready(&mut scan, MESH, false, true).await);
        assert!(ready(&mut scan, other, false, true).await);
        assert!(!ready(&mut scan, other, false, true).await);
    }

    #[tokio::test]
    async fn a_scan_whose_docker_listing_failed_runs_again_on_the_next_tick() {
        let mut scan = StrandedScan::default();
        assert!(ready(&mut scan, MESH, false, false).await);
        // Docker did not answer: the address is not covered yet.
        assert!(ready(&mut scan, MESH, false, false).await);
        assert!(ready(&mut scan, MESH, false, true).await);
        // Covered now; an empty successful scan is not repeated.
        assert!(!ready(&mut scan, MESH, false, true).await);
    }

    #[tokio::test]
    async fn no_second_scan_runs_alongside_one_and_a_rebuild_replaces_it() {
        let mut scan = StrandedScan::default();
        let (_release, released) = tokio::sync::oneshot::channel::<()>();
        scan.on_mesh_ready(MESH, false, move |_| {
            tokio::spawn(async move { released.await.is_ok() })
        })
        .await;
        assert!(scan.running.is_some());

        // Still listing: another tick does not start a second scan.
        let mut launched = false;
        scan.on_mesh_ready(MESH, false, |address| {
            launched = true;
            finished(true)(address)
        })
        .await;
        assert!(!launched);

        // A rebuild replaces it at once, without waiting for another tick
        // (none comes while the control plane is unreachable).
        let mut launched = false;
        scan.on_mesh_ready(MESH, true, |address| {
            launched = true;
            finished(true)(address)
        })
        .await;
        assert!(launched);
        settle(&scan).await;
        assert!(!ready(&mut scan, MESH, false, true).await);
    }

    #[tokio::test]
    async fn a_failed_scan_for_a_rebuild_runs_again_on_the_next_tick() {
        let mut scan = StrandedScan::default();
        assert!(ready(&mut scan, MESH, false, true).await);
        // The address was covered, then the interface was rebuilt and the
        // scan for it could not list the containers.
        assert!(ready(&mut scan, MESH, true, false).await);
        assert!(ready(&mut scan, MESH, false, true).await);
        assert!(!ready(&mut scan, MESH, false, true).await);
    }

    #[tokio::test]
    async fn a_scan_still_waiting_for_docker_gives_way_to_a_new_mesh_address() {
        let other = Ipv4Addr::new(10, 201, 0, 9);
        let mut scan = StrandedScan::default();
        scan.on_mesh_ready(
            MESH,
            false,
            |_| tokio::spawn(std::future::pending::<bool>()),
        )
        .await;

        // Same address: the waiting scan is kept.
        let mut launched = false;
        scan.on_mesh_ready(MESH, false, |address| {
            launched = true;
            finished(true)(address)
        })
        .await;
        assert!(!launched);
        // The address moved: scan for the new one.
        assert!(ready(&mut scan, other, false, true).await);
        assert!(!ready(&mut scan, other, false, true).await);
    }

    #[tokio::test]
    async fn a_panicked_scan_counts_as_failed() {
        let mut scan = StrandedScan::default();
        scan.on_mesh_ready(MESH, false, |_| {
            tokio::spawn(async { panic!("scan task panicked") })
        })
        .await;
        settle(&scan).await;
        assert!(ready(&mut scan, MESH, false, true).await);
    }

    /// Docker as seen after a reboot: what it lists as stopped, what it
    /// inspects, and which starts fail.
    #[derive(Default)]
    struct FakeEngine {
        containers: Vec<ContainerInspectResponse>,
        uninspectable: Vec<String>,
        failing_start: Vec<String>,
        /// How many listings fail before one succeeds.
        failing_listings: AtomicU32,
        started: Mutex<Vec<String>>,
        restarted: Mutex<Vec<String>>,
        /// How many restarts fail before one succeeds.
        failing_restarts: AtomicU32,
        /// Every start attempted, failed ones too.
        start_attempts: AtomicU32,
        /// `(container, network)` per connect, in order.
        connected: Mutex<Vec<(String, String)>>,
        failing_connect: Vec<String>,
        swept: Mutex<Vec<RouteSweep>>,
    }

    #[async_trait]
    impl ContainerEngine for FakeEngine {
        async fn candidate_container_ids(&self) -> Result<Vec<String>, String> {
            let failing = self.failing_listings.load(Ordering::SeqCst);
            if failing > 0 {
                self.failing_listings.store(failing - 1, Ordering::SeqCst);
                return Err("listing containers: connection refused".into());
            }
            Ok(self
                .containers
                .iter()
                .filter_map(|c| c.id.clone())
                .chain(self.uninspectable.iter().cloned())
                .collect())
        }

        async fn inspect(&self, container_id: &str) -> Result<ContainerInspectResponse, String> {
            self.containers
                .iter()
                .find(|c| c.id.as_deref() == Some(container_id))
                .cloned()
                .ok_or_else(|| format!("no such container: {container_id}"))
        }

        async fn start(&self, container_id: &str) -> Result<(), String> {
            self.start_attempts.fetch_add(1, Ordering::SeqCst);
            if self.failing_start.iter().any(|id| id == container_id) {
                return Err(format!("starting container {container_id}: {BIND_ERROR}"));
            }
            self.started
                .lock()
                .expect("started lock")
                .push(container_id.to_string());
            Ok(())
        }

        async fn restart(&self, container_id: &str) -> Result<(), String> {
            let failing = self.failing_restarts.load(Ordering::SeqCst);
            if failing > 0 {
                self.failing_restarts.store(failing - 1, Ordering::SeqCst);
                return Err(format!("restarting container {container_id}: timed out"));
            }
            self.restarted
                .lock()
                .expect("restarted lock")
                .push(container_id.to_string());
            Ok(())
        }

        async fn connect_network(&self, container_id: &str, network: &str) -> Result<(), String> {
            if self.failing_connect.iter().any(|id| id == container_id) {
                return Err(format!(
                    "connecting container {container_id}: no such network"
                ));
            }
            self.connected
                .lock()
                .expect("connected lock")
                .push((container_id.to_string(), network.to_string()));
            Ok(())
        }

        async fn sweep_routes(&self, routes: &RouteSweep) -> Result<(), String> {
            self.swept.lock().expect("swept lock").push(routes.clone());
            Ok(())
        }
    }

    fn sweep() -> RouteSweep {
        RouteSweep {
            overlay_network: "temps-overlay".into(),
            bridge_gateway: "10.100.3.1".into(),
            peers: vec![],
        }
    }

    fn quick_retry(attempts: u32) -> RetryConfig {
        RetryConfig::new(attempts).with_base_delay(Duration::from_secs(5))
    }

    fn stranded_app() -> FakeEngine {
        FakeEngine {
            containers: vec![inspect_json(
                "app",
                "exited",
                "unless-stopped",
                "10.201.0.8",
                BIND_ERROR,
            )],
            ..FakeEngine::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_docker_listing_that_fails_at_first_is_retried() {
        let engine = stranded_app();
        engine.failing_listings.store(2, Ordering::SeqCst);
        let (_tx, routes) = watch::channel(Some(sweep()));

        run_scan(
            &engine,
            MESH,
            &quick_retry(3),
            Some(routes),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(*engine.started.lock().expect("started lock"), vec!["app"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_docker_listing_keeps_being_retried_until_docker_answers() {
        // Docker stays down across many retry rounds, as it may while the
        // agent runs from its offline snapshot and no sync tick comes.
        let engine = stranded_app();
        engine.failing_listings.store(25, Ordering::SeqCst);
        let (_tx, routes) = watch::channel(Some(sweep()));

        run_scan(
            &engine,
            MESH,
            &quick_retry(3),
            Some(routes),
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(engine.failing_listings.load(Ordering::SeqCst), 0);
        assert_eq!(*engine.started.lock().expect("started lock"), vec!["app"]);
    }

    #[tokio::test]
    async fn started_containers_get_their_overlay_routes_from_the_last_sweep() {
        let engine = stranded_app();
        // The sync loop swept before the scan's start finished.
        let (_tx, routes) = watch::channel(Some(sweep()));

        run_scan(
            &engine,
            MESH,
            &quick_retry(1),
            Some(routes),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(*engine.swept.lock().expect("swept lock"), vec![sweep()]);
    }

    #[tokio::test(start_paused = true)]
    async fn started_containers_get_their_overlay_routes_once_the_loop_first_sweeps() {
        let engine = std::sync::Arc::new(stranded_app());
        // The scan finishes before the sync loop's first sweep.
        let (tx, routes) = watch::channel(None);
        let scan = tokio::spawn({
            let engine = engine.clone();
            async move {
                run_scan(
                    engine.as_ref(),
                    MESH,
                    &quick_retry(1),
                    Some(routes),
                    Duration::from_secs(60),
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(engine.swept.lock().expect("swept lock").is_empty());

        tx.send_replace(Some(sweep()));
        scan.await.expect("scan task");
        assert_eq!(*engine.swept.lock().expect("swept lock"), vec![sweep()]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_scan_that_started_nothing_does_not_sweep_or_wait() {
        let engine = FakeEngine {
            containers: vec![inspect_json(
                "stopped-by-hand",
                "exited",
                "unless-stopped",
                "10.201.0.8",
                "",
            )],
            ..FakeEngine::default()
        };
        let (_tx, routes) = watch::channel(None);

        run_scan(
            &engine,
            MESH,
            &quick_retry(1),
            Some(routes),
            Duration::from_secs(60),
        )
        .await;
        assert!(engine.swept.lock().expect("swept lock").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_scan_gives_up_waiting_for_a_sweep_that_never_comes() {
        let engine = stranded_app();
        let (_tx, routes) = watch::channel(None);

        run_scan(
            &engine,
            MESH,
            &quick_retry(1),
            Some(routes),
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(*engine.started.lock().expect("started lock"), vec!["app"]);
        assert!(engine.swept.lock().expect("swept lock").is_empty());
    }

    #[tokio::test]
    async fn after_the_mesh_is_up_only_the_stranded_containers_are_started() {
        let engine = FakeEngine {
            containers: vec![
                inspect_json("app", "exited", "unless-stopped", "10.201.0.8", BIND_ERROR),
                inspect_json("postgres", "exited", "always", "10.201.0.8", BIND_ERROR),
                inspect_json(
                    "stopped-by-hand",
                    "exited",
                    "unless-stopped",
                    "10.201.0.8",
                    "",
                ),
                inspect_json("no-policy", "exited", "no", "10.201.0.8", BIND_ERROR),
                inspect_json("elsewhere", "exited", "always", "192.0.2.10", BIND_ERROR),
            ],
            uninspectable: vec!["removed-meanwhile".into()],
            ..FakeEngine::default()
        };

        let report = start_stranded_containers(&engine, MESH)
            .await
            .expect("report");

        assert_eq!(report.started, vec!["app-name", "postgres-name"]);
        assert!(report.failed.is_empty());
        assert_eq!(
            *engine.started.lock().expect("started lock"),
            vec!["app".to_string(), "postgres".to_string()]
        );
    }

    #[tokio::test]
    async fn a_container_that_still_fails_to_start_is_reported_and_the_rest_continue() {
        let engine = FakeEngine {
            containers: vec![
                inspect_json("first", "exited", "always", "10.201.0.8", BIND_ERROR),
                inspect_json("second", "exited", "always", "10.201.0.8", BIND_ERROR),
            ],
            uninspectable: vec![],
            failing_start: vec!["first".into()],
            ..FakeEngine::default()
        };

        let report = start_stranded_containers(&engine, MESH)
            .await
            .expect("report");

        assert_eq!(report.started, vec!["second-name"]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "first-name");
        assert!(report.failed[0].1.contains("first"));
    }

    /// A stranded container as a Mac worker's Docker app leaves it: created
    /// on `temps-app-network`, but no longer attached to it.
    fn detached(id: &str) -> ContainerInspectResponse {
        let mut inspect = inspect_json(id, "exited", "always", "10.201.0.8", BIND_ERROR);
        inspect
            .host_config
            .as_mut()
            .expect("host config")
            .network_mode = Some("temps-app-network".into());
        inspect.network_settings = Some(bollard::models::NetworkSettings {
            networks: Some(HashMap::new()),
            ..Default::default()
        });
        inspect
    }

    #[test]
    fn a_stranded_container_that_lost_its_network_says_which() {
        let stranded = stranded_on(&detached("app"), MESH).expect("stranded");
        assert_eq!(stranded.detached_from.as_deref(), Some("temps-app-network"));
    }

    #[test]
    fn a_stranded_container_still_on_its_network_needs_no_reconnect() {
        let mut inspect = detached("app");
        inspect.network_settings = Some(bollard::models::NetworkSettings {
            networks: Some(HashMap::from([(
                "temps-app-network".to_string(),
                bollard::models::EndpointSettings::default(),
            )])),
            ..Default::default()
        });
        assert_eq!(
            stranded_on(&inspect, MESH).expect("stranded").detached_from,
            None
        );
    }

    #[test]
    fn builtin_network_modes_are_never_reconnected() {
        for mode in ["bridge", "host", "none", "default", "container:abc"] {
            let mut inspect = detached("app");
            inspect
                .host_config
                .as_mut()
                .expect("host config")
                .network_mode = Some(mode.into());
            assert_eq!(
                stranded_on(&inspect, MESH).expect("stranded").detached_from,
                None,
                "{mode}"
            );
        }
    }

    #[tokio::test]
    async fn a_detached_container_is_reconnected_before_it_is_started() {
        let engine = FakeEngine {
            containers: vec![detached("postgres")],
            ..FakeEngine::default()
        };

        let report = start_stranded_containers(&engine, MESH)
            .await
            .expect("report");

        assert_eq!(report.started, vec!["postgres-name"]);
        assert_eq!(
            *engine.connected.lock().expect("connected lock"),
            vec![("postgres".to_string(), "temps-app-network".to_string())]
        );
        assert_eq!(
            *engine.started.lock().expect("started lock"),
            vec!["postgres".to_string()]
        );
    }

    #[tokio::test]
    async fn a_container_that_cannot_be_reconnected_is_not_started_without_a_network() {
        let engine = FakeEngine {
            containers: vec![detached("first"), detached("second")],
            failing_connect: vec!["first".into()],
            ..FakeEngine::default()
        };

        let report = start_stranded_containers(&engine, MESH)
            .await
            .expect("report");

        assert_eq!(report.started, vec!["second-name"]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "first-name");
        assert_eq!(
            *engine.started.lock().expect("started lock"),
            vec!["second".to_string()]
        );
    }

    /// A container Docker ran anyway after a Mac worker's VM restart:
    /// detached from its network, with no start error recorded.
    fn running_detached(id: &str) -> ContainerInspectResponse {
        let mut inspect = detached(id);
        let state = inspect.state.as_mut().expect("state");
        state.status = Some(ContainerStateStatusEnum::RUNNING);
        state.running = Some(true);
        state.error = Some(String::new());
        inspect
    }

    #[test]
    fn a_running_container_docker_detached_from_its_network_is_stranded() {
        let stranded = stranded_on(&running_detached("app"), MESH).expect("stranded");
        assert!(stranded.running);
        assert_eq!(stranded.detached_from.as_deref(), Some("temps-app-network"));
    }

    /// `running_detached` once reconnected: on its network again, its
    /// ports published only if a restart followed.
    fn running_attached(id: &str, published: bool) -> ContainerInspectResponse {
        let mut inspect = running_detached(id);
        let ports = published.then(|| {
            HashMap::from([(
                "80/tcp".to_string(),
                Some(vec![bollard::models::PortBinding {
                    host_ip: Some("10.201.0.8".into()),
                    host_port: Some("6263".into()),
                }]),
            )])
        });
        inspect.network_settings = Some(bollard::models::NetworkSettings {
            networks: Some(HashMap::from([(
                "temps-app-network".to_string(),
                bollard::models::EndpointSettings::default(),
            )])),
            ports,
            ..Default::default()
        });
        inspect
    }

    #[test]
    fn a_running_container_on_its_network_with_its_ports_published_is_left_alone() {
        assert_eq!(stranded_on(&running_attached("app", true), MESH), None);
    }

    #[test]
    fn a_running_container_on_its_network_without_its_ports_needs_only_a_restart() {
        // Reconnected by an earlier scan whose restart failed.
        let stranded = stranded_on(&running_attached("app", false), MESH).expect("stranded");
        assert!(stranded.running);
        assert_eq!(stranded.detached_from, None);
    }

    #[test]
    fn a_port_published_only_on_another_address_does_not_count_for_the_mesh() {
        let mut inspect = running_attached("app", true);
        if let Some(ports) = inspect
            .network_settings
            .as_mut()
            .and_then(|settings| settings.ports.as_mut())
        {
            for binding in ports.values_mut().flatten().flatten() {
                binding.host_ip = Some("192.0.2.10".into());
            }
        }
        assert!(stranded_on(&inspect, MESH).is_some());
    }

    #[test]
    fn a_running_detached_container_is_left_alone_unless_it_publishes_on_the_mesh_by_policy() {
        let mut elsewhere = running_detached("app");
        if let Some(bindings) = elsewhere
            .host_config
            .as_mut()
            .and_then(|host_config| host_config.port_bindings.as_mut())
        {
            for binding in bindings.values_mut().flatten().flatten() {
                binding.host_ip = Some("192.0.2.10".into());
            }
        }
        assert_eq!(stranded_on(&elsewhere, MESH), None);

        let mut no_policy = running_detached("app");
        no_policy
            .host_config
            .as_mut()
            .expect("host config")
            .restart_policy = Some(bollard::models::RestartPolicy {
            name: Some(RestartPolicyNameEnum::NO),
            maximum_retry_count: None,
        });
        assert_eq!(stranded_on(&no_policy, MESH), None);
    }

    #[tokio::test]
    async fn a_running_detached_container_is_reconnected_then_restarted() {
        let engine = FakeEngine {
            containers: vec![running_detached("postgres")],
            ..FakeEngine::default()
        };

        let report = start_stranded_containers(&engine, MESH)
            .await
            .expect("report");

        assert_eq!(report.started, vec!["postgres-name"]);
        assert_eq!(
            *engine.connected.lock().expect("connected lock"),
            vec![("postgres".to_string(), "temps-app-network".to_string())]
        );
        assert_eq!(
            *engine.restarted.lock().expect("restarted lock"),
            vec!["postgres".to_string()]
        );
        assert!(engine.started.lock().expect("started lock").is_empty());
    }

    #[tokio::test]
    async fn a_running_container_that_cannot_be_reconnected_is_not_restarted() {
        let engine = FakeEngine {
            containers: vec![running_detached("postgres")],
            failing_connect: vec!["postgres".into()],
            ..FakeEngine::default()
        };

        let report = start_stranded_containers(&engine, MESH)
            .await
            .expect("report");

        assert!(report.started.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert!(engine.restarted.lock().expect("restarted lock").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_without_an_overlay_does_not_wait_for_a_route_sweep() {
        let engine = stranded_app();

        // Paused time: a wait for the sweep would only end at its timeout.
        let started_at = tokio::time::Instant::now();
        run_scan(
            &engine,
            MESH,
            &quick_retry(1),
            None,
            Duration::from_secs(300),
        )
        .await;

        assert_eq!(*engine.started.lock().expect("started lock"), vec!["app"]);
        assert!(engine.swept.lock().expect("swept lock").is_empty());
        assert!(started_at.elapsed() < Duration::from_secs(300));
    }

    #[tokio::test]
    async fn a_reconnected_container_whose_restart_failed_is_restarted_by_the_next_scan() {
        let engine = FakeEngine {
            containers: vec![running_attached("postgres", false)],
            ..FakeEngine::default()
        };

        let report = start_stranded_containers(&engine, MESH)
            .await
            .expect("report");

        assert_eq!(report.started, vec!["postgres-name"]);
        assert!(engine.connected.lock().expect("connected lock").is_empty());
        assert_eq!(
            *engine.restarted.lock().expect("restarted lock"),
            vec!["postgres".to_string()]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_repair_of_a_running_container_is_retried_until_it_succeeds() {
        let engine = FakeEngine {
            containers: vec![running_detached("postgres")],
            ..FakeEngine::default()
        };
        engine.failing_restarts.store(2, Ordering::SeqCst);

        run_scan(&engine, MESH, &quick_retry(3), None, Duration::from_secs(1)).await;

        assert_eq!(
            *engine.restarted.lock().expect("restarted lock"),
            vec!["postgres".to_string()]
        );
        assert_eq!(engine.failing_restarts.load(Ordering::SeqCst), 0);
    }

    // One running container whose repair keeps failing must not hold back
    // the routes of a container the scan already started.
    #[tokio::test(start_paused = true)]
    async fn started_containers_get_their_routes_while_another_repair_keeps_failing() {
        let mut engine = stranded_app();
        engine.containers.push(running_detached("postgres"));
        engine.failing_restarts.store(u32::MAX, Ordering::SeqCst);
        let (_tx, routes) = watch::channel(Some(sweep()));

        // Paused time: the scan retries postgres through its backoff until
        // the deadline, never finishing.
        let finished = tokio::time::timeout(
            Duration::from_secs(60),
            run_scan(
                &engine,
                MESH,
                &quick_retry(3),
                Some(routes),
                Duration::from_secs(3600),
            ),
        )
        .await;

        assert!(finished.is_err(), "postgres's repair never succeeds");
        assert!(engine
            .started
            .lock()
            .expect("started lock")
            .contains(&"app".to_string()));
        assert!(
            !engine.swept.lock().expect("swept lock").is_empty(),
            "the started container got its routes during the retries"
        );
    }

    // Without a published sweep the retries never wait for one; the scan's
    // final pass does, as before.
    #[tokio::test(start_paused = true)]
    async fn retries_never_wait_for_a_first_route_sweep() {
        let mut engine = stranded_app();
        engine.containers.push(running_detached("postgres"));
        engine.failing_restarts.store(2, Ordering::SeqCst);
        let (tx, routes) = watch::channel(None);
        let retry = quick_retry(3);

        let scan = run_scan(
            &engine,
            MESH,
            &retry,
            Some(routes),
            Duration::from_secs(3600),
        );
        let publish = async {
            // Long after the retries' backoff would have ended.
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert!(engine.swept.lock().expect("swept lock").is_empty());
            assert_eq!(engine.failing_restarts.load(Ordering::SeqCst), 0);
            tx.send(Some(sweep())).expect("scan listening");
        };
        tokio::join!(scan, publish);

        assert_eq!(engine.swept.lock().expect("swept lock").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_container_that_fails_to_start_is_tried_once() {
        let engine = FakeEngine {
            containers: vec![inspect_json(
                "app",
                "exited",
                "always",
                "10.201.0.8",
                BIND_ERROR,
            )],
            failing_start: vec!["app".into()],
            ..FakeEngine::default()
        };

        // Paused time: a retry loop would spin through its backoff to here.
        tokio::time::timeout(
            Duration::from_secs(3600),
            run_scan(&engine, MESH, &quick_retry(1), None, Duration::from_secs(1)),
        )
        .await
        .expect("the scan ends");

        // Reported and left for `docker start`, as before: no retry storm.
        assert_eq!(engine.start_attempts.load(Ordering::SeqCst), 1);
    }
}
