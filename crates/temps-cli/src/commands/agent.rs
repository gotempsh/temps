// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps agent` subcommand — runs the worker agent HTTP server.
//!
//! Loads configuration from `~/.temps/agent.json` (saved by `temps join`).
//! CLI flags and environment variables override the saved config.

use clap::Args;
use std::path::PathBuf;
use std::sync::Arc;

const MAX_AGENT_WORKER_THREADS: usize = 8;

fn agent_worker_threads(available_parallelism: usize) -> usize {
    available_parallelism.clamp(1, MAX_AGENT_WORKER_THREADS)
}

/// See [`AgentCommand::labels_settings`]. `agent.json` is reloaded, and
/// written next to, only when it is this agent's own config: it parsed, and
/// any `--node-id` names the same node. An agent configured by flags never
/// takes another node's labels from a stale file.
fn labels_settings_for(
    pinned: bool,
    flag_node_id: Option<i32>,
    saved_node_id: Option<i32>,
    data_dir: PathBuf,
) -> temps_node_agent::labels::LabelsSettings {
    use temps_node_agent::labels::{LabelsOrigin, LabelsSettings};
    let own_file = saved_node_id.is_some_and(|saved| flag_node_id.is_none_or(|flag| flag == saved));
    LabelsSettings {
        origin: if pinned {
            LabelsOrigin::Override
        } else {
            LabelsOrigin::AgentJson
        },
        data_dir: own_file.then_some(data_dir),
    }
}

/// Resolve the agent data directory (`TEMPS_DATA_DIR` env var, or
/// `~/.temps`, or `./` as a last resort). Used for the saved agent
/// config and the per-node DNS resolver snapshot (`<dir>/dns/zone.json`).
pub fn agent_data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("TEMPS_DATA_DIR") {
        return PathBuf::from(p);
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".temps");
    }
    PathBuf::from(".temps")
}

/// Run the worker node agent server
/// The plugin compiler a worker's agent runs for a control plane without
/// Docker.
struct ContainerPluginBuilder;

fn plugin_build_error(
    error: temps_external_plugins::repository::LocalBuildError,
) -> temps_node_agent::plugin_build_handler::PluginBuildError {
    use temps_external_plugins::repository::LocalBuildError;
    use temps_node_agent::plugin_build_handler::PluginBuildError;
    match error {
        LocalBuildError::RuntimeMissing => PluginBuildError::RuntimeMissing,
        LocalBuildError::Failed(reason) => PluginBuildError::Failed { reason },
    }
}

#[async_trait::async_trait]
impl temps_node_agent::plugin_build_handler::PluginContainerBuilder for ContainerPluginBuilder {
    async fn build_from_archive(
        &self,
        archive: &std::path::Path,
        target: &str,
        output: &std::path::Path,
    ) -> Result<(), temps_node_agent::plugin_build_handler::PluginBuildError> {
        temps_external_plugins::repository::build_in_container(
            temps_external_plugins::repository::ContainerBuildSource::Archive(archive),
            target,
            output,
        )
        .await
        .map_err(plugin_build_error)
    }
}

#[derive(Args)]
pub struct AgentCommand {
    /// Listen address for the agent API
    #[arg(long, env = "TEMPS_AGENT_ADDRESS")]
    pub listen_address: Option<String>,

    /// Bearer token for authenticating control plane requests (env var only to avoid process list exposure)
    #[arg(long, env = "TEMPS_AGENT_TOKEN", hide = true)]
    pub token: Option<String>,

    /// Node name (must match what was registered with the control plane)
    #[arg(long, env = "TEMPS_NODE_NAME")]
    pub node_name: Option<String>,

    /// Control plane URL for registration and heartbeats
    #[arg(long, env = "TEMPS_CONTROL_PLANE_URL")]
    pub control_plane_url: Option<String>,

    /// Node ID assigned by the control plane
    #[arg(long, env = "TEMPS_NODE_ID")]
    pub node_id: Option<i32>,

    /// Path of this machine's host policy file: the capabilities and Compose
    /// security exceptions this worker refuses whatever the control plane
    /// asks (ADR-135).
    ///
    /// Without the flag, /etc/temps/host-policy.toml is read if it exists and
    /// its absence means no restrictions. With the flag, the file must exist.
    /// A file this binary cannot understand in full stops the agent from
    /// starting. The file is read once: a change takes effect at the next
    /// restart. Test one first with `temps host-policy check`.
    ///
    /// A flag only, with no environment variable: the file itself is the one
    /// place host-level denials live.
    #[arg(long, value_name = "PATH")]
    pub host_policy: Option<std::path::PathBuf>,

    /// Node labels for scheduling (comma-separated key=value pairs, e.g., "region=us-east,gpu=true").
    /// Overrides labels from saved config for the life of the process: `temps
    /// agent labels set` changes are then ignored. Sent in every heartbeat.
    #[arg(long, env = "TEMPS_NODE_LABELS", value_delimiter = ',')]
    pub labels: Vec<String>,

    /// Network device the VXLAN overlay should bind to as its underlay
    /// parent (e.g. "enp6s0"). Overrides the saved config. Defaults to
    /// auto-detecting the device carrying this host's IPv4 default route.
    #[arg(long, env = "TEMPS_AGENT_UNDERLAY_DEV")]
    pub underlay_dev: Option<String>,

    /// Optional MTU ceiling for the overlay underlay. Defaults to reading the
    /// selected interface's MTU from the kernel. Set this only when the path
    /// MTU is lower than the interface advertises.
    #[arg(long, env = "TEMPS_AGENT_UNDERLAY_MTU")]
    pub underlay_mtu: Option<u32>,

    /// `ip:port` other nodes dial to reach this node's WireGuard mesh socket.
    /// Only used when the cluster runs the managed WireGuard mesh. Defaults
    /// to the registered private address on the mesh port; set it when other
    /// nodes reach this one through a different IP or a forwarded port.
    #[arg(long, env = "TEMPS_WG_ENDPOINT")]
    pub wg_endpoint: Option<String>,

    /// This node's private/underlay address, as registered with the control
    /// plane during `temps join` (`nodes.private_address`) — the WireGuard
    /// tunnel IP in relay mode, or the user-managed address in direct mode.
    /// Published Docker container ports are bound to this address only,
    /// never to "0.0.0.0", so deployed containers are reachable from the
    /// control-plane proxy over the private network but never on this
    /// node's public interface. Overrides the saved config; must match what
    /// was registered with the control plane, since that's the address the
    /// proxy dials for this node.
    #[arg(long, env = "TEMPS_AGENT_PRIVATE_ADDRESS")]
    pub private_address: Option<String>,

    /// Local interface IP on which this worker accepts public application
    /// traffic. Behind NAT, use the local interface address; DNS still points
    /// to the router's public IP. Unspecified addresses are rejected to avoid
    /// colliding with the overlay-only internal listener on port 80.
    #[arg(long)]
    pub public_ingress_address: Option<std::net::IpAddr>,

    #[arg(long, default_value_t = 80)]
    pub public_ingress_http_port: u16,

    #[arg(long, default_value_t = 443)]
    pub public_ingress_https_port: u16,

    /// Do not run the node runtime or advertise the `state_stream`
    /// capability (ADR-055 §7): the control plane drives this node through
    /// the `/agent/*` API only, as older agents are. A rollback switch.
    #[arg(long)]
    pub disable_state_stream: bool,

    /// Mac worker only (ADR-123): the Linux `temps` build the edge container
    /// in the Docker app's VM runs, instead of the release of this agent's
    /// version. Saved, so later starts use it too. For builds that are not a
    /// release.
    #[arg(long, value_name = "PATH")]
    pub edge_binary: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub service: Option<AgentSubcommand>,
}

#[derive(clap::Subcommand)]
pub enum AgentSubcommand {
    /// Run the agent as a systemd service (install, uninstall, status)
    #[command(subcommand)]
    Service(super::agent_service::AgentServiceCommand),
    /// Choose whether this worker takes public traffic (ADR 058 D7)
    #[command(subcommand)]
    Ingress(super::agent_ingress::AgentIngressCommand),
    /// Show or change this worker's scheduling labels, such as
    /// `temps.sh/role=dedicated` (ADR-091)
    #[command(subcommand)]
    Labels(super::agent_labels::AgentLabelsCommand),
    /// Remove everything joining set up on this machine: the agent service,
    /// mesh interface, overlay bridge and VXLAN device, nftables tables,
    /// overlay Docker network and the agent's keys and config
    Leave(super::agent_leave::LeaveArgs),
    /// Run only the edge (routes, Shield, tunnels), from `agent.json` in
    /// `TEMPS_DATA_DIR`: what a Mac worker's edge container runs (ADR-123)
    #[command(hide = true)]
    Edge(super::agent_edge::AgentEdgeCommand),
    /// Run the node's standby DNS resolver, which answers containers while
    /// the agent is down. The agent starts it.
    #[command(hide = true)]
    DnsStandby(super::agent_dns_standby::AgentDnsStandbyCommand),
}

/// Take the agent lock for this data directory, held for as long as the
/// agent runs. Another holder (a second agent, or `temps agent leave`
/// cleaning this data directory up) stops this one before it touches
/// anything. A lock that cannot be taken at all only warns: `leave` then
/// sees this agent in the process list.
fn take_agent_lock(path: &std::path::Path) -> anyhow::Result<Option<std::fs::File>> {
    match super::process_lock::hold(path) {
        Ok(Some(lock)) => Ok(Some(lock)),
        Ok(None) => {
            let holder = match super::process_lock::probe(path) {
                super::process_lock::LockState::Held { pid: Some(pid) } => format!("process {pid}"),
                _ => "another process".to_string(),
            };
            anyhow::bail!(
                "{holder} holds {} (another temps agent, or `temps agent leave` removing this \
                 data directory); this agent did not start. Stop the other agent, or wait for \
                 `leave` to finish",
                path.display()
            )
        }
        Err(error) => {
            tracing::warn!(
                lock = %path.display(),
                error = %error,
                "could not take the agent lock; `temps agent leave` falls back to the process \
                 list to see this agent"
            );
            Ok(None)
        }
    }
}

impl AgentCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        match &self.service {
            Some(AgentSubcommand::Service(command)) => return command.execute(),
            Some(AgentSubcommand::Ingress(command)) => return command.execute(),
            Some(AgentSubcommand::Labels(command)) => return command.execute(),
            Some(AgentSubcommand::Leave(command)) => return command.execute(),
            Some(AgentSubcommand::Edge(command)) => return command.execute(),
            Some(AgentSubcommand::DnsStandby(command)) => return command.execute(),
            None => {}
        }
        // A Mac worker (ADR 090): pin the Docker app `temps join` recorded
        // before anything connects to Docker, while this process is still
        // single-threaded.
        #[cfg(target_os = "macos")]
        let mac_worker = prepare_mac_worker(self.edge_binary.as_deref())?;
        #[cfg(not(target_os = "macos"))]
        if let Some(path) = &self.edge_binary {
            anyhow::bail!(
                "--edge-binary {} is for a Mac worker; this agent runs its edge in-process",
                path.display()
            );
        }
        // ADR-135: read once, before anything the policy governs exists. A
        // file that cannot be understood in full stops the agent here.
        let loaded_host_policy =
            super::host_policy::load_for_process(self.host_policy.as_deref(), "temps agent")?;
        // A root agent writes its keys, lock and state in its data
        // directory: as for `temps join`, only one root controls.
        super::agent_labels::check_join_target(&agent_data_dir().join("agent.json")).map_err(
            |error| anyhow::anyhow!("The agent will not start with this data directory: {error}"),
        )?;
        // F-node-7: held for as long as this agent runs, so `temps agent
        // leave` sees a running agent whatever the binary is called.
        let _agent_lock =
            take_agent_lock(&agent_data_dir().join(super::process_lock::AGENT_LOCK_FILE))?;
        let available_parallelism = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let worker_threads = agent_worker_threads(available_parallelism);
        let rt = tokio::runtime::Builder::new_multi_thread()
            // The agent is predominantly network and Docker-socket I/O. Tokio's
            // default of one worker per logical CPU needlessly multiplies
            // thread stacks and allocator arenas on large worker hosts.
            .worker_threads(worker_threads)
            .enable_all()
            .build()?;

        rt.block_on(async move {
            let disable_state_stream = self.disable_state_stream;
            let config = self.resolve_config()?;
            // F-node-7: the control plane removed this node; stop at once
            // with the same explanation, instead of retrying against it.
            if let Some(removed) = temps_node_agent::node_removed::recorded(
                &agent_data_dir(),
                config.node_id,
                &config.control_plane_url,
            ) {
                eprintln!("{}", removed.explanation());
                return Ok(());
            }
            let labels = self.labels_settings();
            // This worker's policy, under the name the control plane knows it by.
            let host_policy = temps_host_policy::LocalHostPolicy::new(
                loaded_host_policy,
                config.node_name.clone(),
            );

            #[cfg(target_os = "macos")]
            if let Some(worker) = mac_worker.clone() {
                wait_for_mac_sidecar(worker).await;
            }

            let docker = bollard::Docker::connect_with_defaults()
                .map_err(|e| anyhow::anyhow!("Failed to connect to Docker: {}", e))?;

            let network_name = temps_core::NETWORK_NAME.clone();
            // Overlay network is always opted into on agents — the runtime
            // silently skips the dual-attach when the overlay isn't yet
            // bootstrapped (single-host clusters, or before the network
            // sync loop has run for the first time). Operators who really
            // need to disable can override via TEMPS_OVERLAY_NETWORK="".
            //
            // Unset, the runtime follows the overlay network name the
            // network sync loop reconciles (`temps0` unless the control
            // plane names another, ADR 059), so containers join the
            // network `temps-network` actually created on this host.
            let overlay_network = std::env::var("TEMPS_OVERLAY_NETWORK").ok();
            // Shared peer-list slot. The agent's network_sync loop
            // refreshes it on every poll; both the deployer (for app
            // containers) and the agent's service handlers (for
            // user-managed services) read it to install per-peer
            // overlay routes inside each new container's netns.
            let overlay_peers: temps_node_agent::network_sync::SharedPeers =
                Arc::new(std::sync::RwLock::new(Vec::new()));
            // Shared bridge-IP slot, populated by network_sync once
            // the overlay bridge is up. The deployer reads it to set
            // each container's /etc/resolv.conf to the per-node
            // Hickory resolver, so `*.temps.local` FQDNs resolve.
            let overlay_bridge_address: Arc<std::sync::RwLock<Option<std::net::IpAddr>>> =
                Arc::new(std::sync::RwLock::new(None));

            // Bind published container ports to this node's private/overlay
            // address (the WireGuard tunnel IP, or the direct-mode address)
            // rather than 0.0.0.0, so deployed app containers are reachable
            // only from the control-plane proxy over the private network —
            // never on the worker's public interface. `nodes.private_address`
            // is what the proxy already dials for cross-node routing (see
            // `resolve_node_private_address` in temps-routes), so this is
            // just narrowing the bind to match, not changing the routing path.
            // `resolve_config` guarantees this is set (and is a valid IP) —
            // legacy `agent.json` files predating this field fail fast at
            // startup instead of silently reproducing the 0.0.0.0 exposure.
            let host_bind_address = config.private_address.clone().ok_or_else(|| {
                anyhow::anyhow!("private_address missing from resolved agent config")
            })?;

            // State the effective bind unconditionally. An operator who has
            // just granted a project host Docker access (ADR 045) needs to be
            // able to confirm, without reading Docker's inspect output, that
            // that project's published ports land only on the address the
            // control plane reaches.
            tracing::info!(
                node = %config.node_name,
                address = %host_bind_address,
                "Published container ports on this node bind to this address only \
                 (never 0.0.0.0). Change it with --private-address / \
                 TEMPS_AGENT_PRIVATE_ADDRESS, matching the node's registered \
                 nodes.private_address."
            );

            // Registration deliberately allows a direct-mode node's private
            // address to be a public IP (WireGuard-less direct networking) —
            // see `validate_node_private_address` in temps-deployments. That
            // means this bind can still land on a publicly reachable
            // interface; warn so the operator knows to firewall it rather
            // than discovering it via a port scan.
            if let Ok(std::net::IpAddr::V4(v4)) = host_bind_address.parse::<std::net::IpAddr>() {
                if !v4.is_private() {
                    tracing::warn!(
                        address = %host_bind_address,
                        "this node's private_address is not an RFC 1918 private IP; \
                         deployed container ports will be reachable on this address from \
                         any network that can route to it until the node is on the cluster's \
                         WireGuard mesh (they then move to its mesh address). Enable the mesh \
                         on the control plane with `temps network setup-multi-node --wireguard`, \
                         or restrict access with a host firewall."
                    );
                }
            }

            // ADR 045: this worker's own grant, read once from its own
            // environment. The control plane never tells a worker to mount the
            // socket — it names the project, and this process answers.
            let docker_socket_grant = temps_deployer::docker_socket_grant::process_grant().clone();
            docker_socket_grant.log_startup("temps agent");
            // ADR-142: likewise whether this worker publishes claimed public
            // ports. Reported in its heartbeat and checked again where its
            // containers are created.
            temps_core::public_ports::init_process(
                host_policy.denies(temps_host_policy::HostCapability::PublicPorts),
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .log_startup("temps agent");

            // One bind slot for the whole agent: app deploys (this runtime),
            // agent-API services and the network-sync loop share it, so when
            // a node that joined with a public address moves onto its
            // WireGuard mesh address, containers created afterwards publish
            // there instead of on the address captured here at startup.
            let host_bind_slot: temps_node_agent::network_sync::SharedBindAddress =
                Arc::new(std::sync::RwLock::new(
                    temps_node_agent::network_sync::initial_bind_address(Some(&host_bind_address)),
                ));

            // Where this node's PostgreSQL HA primary endpoints listen once
            // the agent serves them; app containers get the name from it.
            let node_endpoint = temps_network::primary_endpoint::NodeEndpointSlot::new();
            let mut runtime_builder = temps_deployer::docker::DockerRuntime::new(
                Arc::new(docker.clone()),
                true,
                network_name,
            )
            .with_host_bind_slot(host_bind_slot.clone())
            .with_docker_socket_grant(docker_socket_grant.clone())
            .with_overlay_dns_slot(overlay_bridge_address.clone())
            .with_node_hosts(temps_deployer::docker::node_endpoint_hosts(
                node_endpoint.clone(),
            ));
            match overlay_network {
                Some(name) if name.is_empty() => {}
                Some(name) => {
                    runtime_builder = runtime_builder
                        .with_overlay_network(name)
                        .with_overlay_peers(overlay_peers.clone());
                }
                None => {
                    runtime_builder = runtime_builder
                        .with_current_overlay_network()
                        .with_overlay_peers(overlay_peers.clone());
                }
            }
            let docker_runtime = Arc::new(runtime_builder);

            let deployer: Arc<dyn temps_deployer::ContainerDeployer> = docker_runtime.clone();
            let builder: Arc<dyn temps_deployer::ImageBuilder> = docker_runtime;

            tracing::info!(
                node_id = config.node_id,
                worker_threads,
                available_parallelism,
                "Starting temps agent"
            );

            // Nightly Docker image + build-cache prune. Worker nodes build
            // and pull images locally but never run the console's plugin
            // system (where `DockerCleanupService` normally lives), so
            // without this they accumulate build cache/images forever.
            // See `DockerOnlyCleanupScheduler` for why this is split out
            // from the console's DB-backed cleanup service.
            tokio::spawn({
                let cleanup_scheduler =
                    temps_deployments::services::DockerOnlyCleanupScheduler::new(Arc::new(
                        temps_deployments::services::DefaultDockerClient,
                    ));
                async move {
                    cleanup_scheduler.start_cleanup_scheduler().await;
                }
            });

            // Stopped when the agent server exits.
            let route_sync_shutdown = Arc::new(tokio::sync::Notify::new());

            // Cloud-metadata egress guard: installed at start rather than on
            // the first deploy, so a rebooted node never runs containers
            // without it, and re-asserted periodically after firewall flushes.
            tokio::spawn(
                temps_deployer::metadata_egress::maintain_metadata_egress_block(
                    std::time::Duration::from_secs(60),
                    route_sync_shutdown.clone(),
                ),
            );

            // Network policy: the same enforcer as node 0, fed by the
            // control plane. In `legacy` (the default) a pass is one
            // request and nothing else. Its DNS view is shared with the
            // node resolver (started by the network sync loop), which
            // answers restricted workloads from it.
            let dns_policy = temps_dns::open_dns_policy_slot();
            match temps_node_agent::with_control_plane_trust(
                temps_core::http_client::client_builder()
                    .timeout(std::time::Duration::from_secs(30)),
                temps_node_agent::control_plane_ca(&config),
            )
            .build()
            {
                Ok(http) => {
                    if let Err(e) = temps_node_agent::network_policy::spawn_worker_enforcer(
                        http,
                        &config.control_plane_url,
                        config.node_id,
                        config.token.clone(),
                        docker.clone(),
                        dns_policy.clone(),
                        &agent_data_dir(),
                        node_endpoint.clone(),
                    ) {
                        tracing::warn!(error = %e, "network policy enforcer could not start");
                    }
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "network policy enforcer could not start: building its HTTP client failed"
                ),
            }

            // The edge (ADR-123): routes, Shield, the signed-in gate, public
            // ingress and ingress connectors. It dials workloads on this
            // node's mesh address, so it runs where that address is local:
            // in this process on Linux, in a container in the Docker app's
            // VM on a Mac worker.
            #[cfg(target_os = "macos")]
            let edge_in_vm = mac_worker.clone();
            #[cfg(not(target_os = "macos"))]
            let edge_in_vm: Option<temps_node_agent::mac_worker::MacWorker> = None;
            let route_store = match edge_in_vm {
                Some(worker) => {
                    tokio::spawn(super::agent_edge::supervise_mac_edge(
                        worker,
                        config.clone(),
                        // `--public-ingress-address` pins the mode for this
                        // run: agent.json changes must not override it.
                        self.public_ingress_address.is_some(),
                        agent_data_dir(),
                        route_sync_shutdown.clone(),
                    ));
                    None
                }
                None => Some(
                    temps_node_agent::edge::start(
                        &config,
                        temps_node_agent::edge::EdgeOptions {
                            data_dir: agent_data_dir(),
                            origin: temps_node_agent::connectors::OriginListen::default(),
                            public_ingress: temps_node_agent::edge::PublicIngress::Listen {
                                pinned: self.public_ingress_address.is_some(),
                                docker: Some(docker.clone()),
                            },
                        },
                        route_sync_shutdown.clone(),
                    )
                    .routes,
                ),
            };

            // Internal routing on the overlay bridge gateway (ADR-098).
            // Watches two sources for the bridge IP, taking whichever
            // appears first:
            //   1. `overlay_bridge_address` — populated by network_sync
            //      after the CP returns this node's compute_cidr.
            //   2. The kernel directly (the overlay bridge's interface) —
            //      works across CP-outage cold starts, because the bridge
            //      is preserved by the kernel even when the agent restarts
            //      with CP unreachable. The bridge is the one named in
            //      agent.json when `temps join` chose another overlay name
            //      (ADR-059): the default `br-temps0` may then belong to
            //      another Temps install on this host, and redirecting its
            //      port 80 (ADR-098) would break that install's routing.
            // Without (2) the proxy would refuse to bind whenever the
            // agent reboots while the CP is down, which is exactly when
            // serving stale-but-correct routes from disk matters most.
            if let Some(store) = route_store {
                let bridge_slot = overlay_bridge_address.clone();
                let proxy_docker = docker.clone();
                let proxy_shutdown = route_sync_shutdown.clone();
                let saved_bridge = saved_overlay_bridge(config.overlay_network_name.as_deref());
                tokio::spawn(async move {
                    let bridge_ip = loop {
                        if let Some(ip) = *bridge_slot
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                        {
                            break ip;
                        }
                        // Fallback path: the bridge IP is also visible
                        // in the kernel as the overlay bridge's interface
                        // address. Read it directly so the proxy can
                        // bind without waiting for CP to confirm the
                        // allocation.
                        let bridge = saved_bridge
                            .clone()
                            .unwrap_or_else(|| temps_network::overlay_name::current().bridge);
                        if let Some(ip) = read_bridge_ip_from_kernel(&bridge).await {
                            tracing::info!(
                                bridge = %ip,
                                "using kernel-derived bridge IP (CP slot not yet populated)"
                            );
                            break ip;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    };
                    // The proxy listens on its own port of the bridge address
                    // and nftables redirects containers' port-80 calls to it
                    // (ADR-098), so another program on port 80 of this host
                    // keeps its port. Without the redirect the agent falls
                    // back to binding port 80 directly. Supervised for the
                    // agent's lifetime; each pass rides on the heartbeat.
                    // The agent's public ingress names one interface, never
                    // 0.0.0.0 or ::, so it never needs the bridge's port 80.
                    temps_node_agent::internal_routing::supervise(
                        bridge_ip,
                        store,
                        proxy_docker,
                        proxy_shutdown,
                        temps_node_agent::internal_routing::DirectFallback::Allowed,
                        temps_node_agent::internal_redirect::TABLE,
                    )
                    .await;
                });
            }

            let served = temps_node_agent::server::start_agent_server_with(
                deployer,
                builder,
                Some(docker),
                config,
                temps_node_agent::server::SharedNetwork {
                    overlay_bridge_address,
                    overlay_peers,
                    host_bind_address: host_bind_slot,
                    dns_policy,
                    node_endpoint,
                },
                docker_socket_grant,
                temps_node_agent::server::AgentServerOptions {
                    state_stream: !disable_state_stream,
                    labels,
                    host_policy: host_policy.clone(),
                    engines: temps_node_agent::server::AgentEngines {
                        service_runtime: Arc::new(
                            temps_providers::node_runtime::ProvidersNodeRuntime,
                        ),
                        plugin_builder: Arc::new(ContainerPluginBuilder),
                    },
                },
            )
            .await;
            // Best-effort shutdown of the sync client on agent exit.
            route_sync_shutdown.notify_waiters();
            match served {
                Ok(()) => Ok(()),
                // F-node-7: a clean stop, so a service manager that restarts
                // the agent only on failure leaves it stopped.
                Err(removed @ temps_node_agent::AgentError::NodeRemoved { .. }) => {
                    eprintln!("{removed}");
                    Ok(())
                }
                Err(e) => Err(anyhow::anyhow!("Agent server error: {}", e)),
            }
        })
    }

    /// Load config from `~/.temps/agent.json`, then overlay any CLI flags on top.
    fn resolve_config(&self) -> anyhow::Result<temps_node_agent::AgentConfig> {
        let saved = self.load_saved_config();

        let listen_address = self
            .listen_address
            .clone()
            .or_else(|| saved.as_ref().map(|c| c.listen_address.clone()))
            .unwrap_or_else(|| "127.0.0.1:3100".to_string());

        let token = self
            .token
            .clone()
            .or_else(|| saved.as_ref().map(|c| c.token.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing --token. Run 'temps join' first, or provide --token, --node-name, --control-plane-url, --node-id"
                )
            })?;

        let node_name = self
            .node_name
            .clone()
            .or_else(|| saved.as_ref().map(|c| c.node_name.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing --node-name. Run 'temps join' first, or provide --token, --node-name, --control-plane-url, --node-id"
                )
            })?;

        let control_plane_url = self
            .control_plane_url
            .clone()
            .or_else(|| saved.as_ref().map(|c| c.control_plane_url.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing --control-plane-url. Run 'temps join' first, or provide --token, --node-name, --control-plane-url, --node-id"
                )
            })?;

        let node_id = self
            .node_id
            .or_else(|| saved.as_ref().map(|c| c.node_id))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing --node-id. Run 'temps join' first, or provide --token, --node-name, --control-plane-url, --node-id"
                )
            })?;

        // Parse labels from CLI (key=value pairs) or fall back to saved config
        let labels = if !self.labels.is_empty() {
            let mut map = serde_json::Map::new();
            for label in &self.labels {
                if let Some((key, value)) = label.split_once('=') {
                    map.insert(
                        key.trim().to_string(),
                        serde_json::Value::String(value.trim().to_string()),
                    );
                }
            }
            serde_json::Value::Object(map)
        } else {
            saved
                .as_ref()
                .map(|c| c.labels.clone())
                .unwrap_or(serde_json::json!({}))
        };

        // mTLS cert paths written by `temps join` (ADR-020 WS-2.1). Carried
        // through from the saved config; absent for legacy/HTTP-only nodes.
        let tls_cert_path = saved.as_ref().and_then(|c| c.tls_cert_path.clone());
        let tls_key_path = saved.as_ref().and_then(|c| c.tls_key_path.clone());
        let cluster_ca_path = saved.as_ref().and_then(|c| c.cluster_ca_path.clone());
        let require_mtls = saved.as_ref().is_some_and(|c| c.require_mtls);

        let underlay_dev = self
            .underlay_dev
            .clone()
            .or_else(|| saved.as_ref().and_then(|c| c.underlay_dev.clone()));
        let underlay_mtu = self
            .underlay_mtu
            .or_else(|| saved.as_ref().and_then(|c| c.underlay_mtu));

        // Written by `temps join` (both direct and relay mode always set
        // it) or overridden explicitly via --private-address/env for
        // deployments that don't persist agent.json. Required: this is the
        // address published container ports are bound to, so an agent
        // without it would otherwise fall back to something insecure.
        // Legacy `agent.json` files saved before this field existed must be
        // regenerated with `temps join` before the agent will start.
        let private_address = self
            .private_address
            .clone()
            .or_else(|| saved.as_ref().and_then(|c| c.private_address.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing private_address. This agent.json predates the fix that binds \
                     published container ports to this node's private address instead of \
                     0.0.0.0 (all interfaces). Re-run 'temps join' to update it, or pass \
                     --private-address <ip> matching this node's registered \
                     nodes.private_address."
                )
            })?;
        // Reuse the same reserved-range rejection `temps join` registration
        // already enforces server-side (loopback, link-local, unspecified,
        // multicast, broadcast, documentation ranges) — a manually supplied
        // --private-address/TEMPS_AGENT_PRIVATE_ADDRESS override must not be
        // able to bypass it. In particular this rejects "0.0.0.0", which
        // parses as a syntactically valid IP but would silently reproduce
        // the exact all-interface exposure this whole mechanism exists to
        // close.
        //
        // Also normalizes to a bare IP: registration tolerates a "host:port"
        // shape for `nodes.private_address` (e.g. a scheme+port agent URL),
        // but Docker's `PortBinding.host_ip` needs a bare address — passing
        // a port-suffixed string straight through would fail every
        // subsequent container creation on this node.
        let private_address =
            temps_deployments::handlers::nodes::validate_node_private_address(&private_address)
                .map_err(|error| {
                    anyhow::anyhow!("private_address '{private_address}' is invalid: {error}")
                })?
                .to_string();

        let public_ingress_address = self.public_ingress_address.or_else(|| {
            saved
                .as_ref()
                .and_then(|config| config.public_ingress_address)
        });
        if public_ingress_address.is_some_and(|address| address.is_unspecified()) {
            anyhow::bail!(
                "public_ingress_address must name one local interface; 0.0.0.0 and :: are not allowed"
            );
        }

        let mut config = temps_node_agent::AgentConfig {
            listen_address,
            token,
            node_name,
            control_plane_url,
            node_id,
            labels,
            // Use the same data dir hierarchy the rest of the CLI uses
            // (`~/.temps` by default, overridable by TEMPS_DATA_DIR), so
            // the resolver snapshot lives next to other agent state.
            dns_data_dir: agent_data_dir().join("dns"),
            tls_cert_path,
            tls_key_path,
            cluster_ca_path,
            require_mtls,
            underlay_dev,
            underlay_mtu,
            private_address: Some(private_address),
            public_ingress_address,
            public_ingress_http_port: if self.public_ingress_http_port != 80 {
                self.public_ingress_http_port
            } else {
                saved
                    .as_ref()
                    .map(|config| config.public_ingress_http_port)
                    .unwrap_or(80)
            },
            public_ingress_https_port: if self.public_ingress_https_port != 443 {
                self.public_ingress_https_port
            } else {
                saved
                    .as_ref()
                    .map(|config| config.public_ingress_https_port)
                    .unwrap_or(443)
            },
            public_ingress_private_key: saved
                .as_ref()
                .and_then(|config| config.public_ingress_private_key.clone()),
            // `--public-ingress-address` on the command line pins this run to
            // `fixed` on that address, over whatever agent.json says.
            ingress: if self.public_ingress_address.is_some() {
                None
            } else {
                saved.as_ref().and_then(|config| config.ingress.clone())
            },
            mesh_key_dir: agent_data_dir().join("wireguard"),
            wg_endpoint: self
                .wg_endpoint
                .clone()
                .or_else(|| saved.as_ref().and_then(|config| config.wg_endpoint.clone())),
            // Decided by `temps join` and never widened here: read from the
            // saved agent.json alone (a legacy one is resolved from what its
            // join wrote, before any CLI override), and a node without a
            // saved config verifies the control plane against public roots.
            control_plane_legacy_cert_path: saved
                .as_ref()
                .and_then(|config| config.control_plane_legacy_cert_path.clone()),
            join_url: saved.as_ref().and_then(|config| config.join_url.clone()),
            overlay_network_name: saved
                .as_ref()
                .and_then(|config| config.overlay_network_name.clone()),
            control_plane_trust: saved
                .as_ref()
                .map(|config| config.effective_control_plane_trust()),
        };
        // Make the data paths absolute once, here, before anything uses them.
        // Sandbox work dirs (ADR-048) are Docker bind-mount sources and must
        // be absolute; a relative TEMPS_DATA_DIR would otherwise make every
        // sandbox create on this node fail while it still reports ready.
        config.resolve_paths().map_err(|error| {
            anyhow::anyhow!(
                "{error}. Set TEMPS_DATA_DIR to an absolute directory (currently \
                 resolving to '{}').",
                agent_data_dir().display()
            )
        })?;
        Ok(config)
    }

    /// ADR-091: labels from `--labels`/`TEMPS_NODE_LABELS` are pinned;
    /// labels from a saved `agent.json` are reloaded from it while the agent
    /// runs, and the labels the control plane accepts are recorded next to
    /// it for `temps agent labels`.
    fn labels_settings(&self) -> temps_node_agent::labels::LabelsSettings {
        let saved_node_id = self.load_saved_config().map(|config| config.node_id);
        labels_settings_for(
            !self.labels.is_empty(),
            self.node_id,
            saved_node_id,
            agent_data_dir(),
        )
    }

    /// Try to load `agent.json` from the configured agent data directory.
    /// Returns None if not found or unparsable.
    fn load_saved_config(&self) -> Option<temps_node_agent::AgentConfig> {
        let config_path = agent_data_dir().join("agent.json");
        let data = std::fs::read_to_string(&config_path).ok()?;
        match serde_json::from_str::<temps_node_agent::AgentConfig>(&data) {
            Ok(config) => {
                tracing::info!("Loaded agent config from {}", config_path.display());
                Some(config)
            }
            Err(e) => {
                tracing::warn!("Failed to parse {}: {}", config_path.display(), e);
                None
            }
        }
    }
}

/// Read the IPv4 address of an interface directly from the kernel.
/// Used as a fallback for cold-start: when the agent restarts while
/// the CP is unreachable, network_sync can't fetch the alloc, but the
/// kernel still has the bridge from the previous run. Returns None if
/// the interface doesn't exist, has no v4 address, or `ip` isn't on
/// PATH (single-host dev mode).
/// Load this Mac's worker record, pin its Docker app for every component
/// of the agent, and refuse a Mac that never joined as a Mac worker.
#[cfg(target_os = "macos")]
fn prepare_mac_worker(
    edge_binary: Option<&std::path::Path>,
) -> anyhow::Result<Option<temps_node_agent::mac_worker::MacWorker>> {
    use temps_node_agent::mac_worker::MacWorker;

    let data_dir = agent_data_dir();
    let Some(mut worker) = MacWorker::load(&data_dir)? else {
        if let Some(path) = edge_binary {
            anyhow::bail!(
                "--edge-binary {} is for a Mac worker, and this Mac has not joined as one",
                path.display()
            );
        }
        return Ok(None);
    };
    if let Some(path) = edge_binary {
        let path = std::fs::canonicalize(path)
            .map_err(|error| anyhow::anyhow!("--edge-binary {}: {error}", path.display()))?;
        worker.edge_binary = Some(path);
        worker.save(&data_dir)?;
    }
    temps_wireguard::vm::set_docker_endpoint(worker.endpoint())?;
    temps_node_agent::mac_worker::set_running(&worker);
    // bollard and the deployer read DOCKER_HOST. This is the endpoint `temps
    // join` recorded in the agent's own data directory, not configuration
    // taken from the environment: a later `docker context use` must not move
    // a running worker to another VM.
    std::env::set_var("DOCKER_HOST", &worker.docker_host);
    tracing::info!(
        docker_app = worker.docker_app.display_name(),
        docker_host = %worker.docker_host,
        mesh_address = %worker.mesh_address,
        "macOS worker: containers and the mesh run in the Docker app's VM"
    );
    Ok(Some(worker))
}

/// Keep trying until the mesh sidecar runs in the Docker app's VM. At login
/// the agent can start before the Docker app does, and the app can be
/// restarted under it: neither is an error worth exiting on.
#[cfg(target_os = "macos")]
async fn wait_for_mac_sidecar(worker: temps_node_agent::mac_worker::MacWorker) {
    let mut delay = std::time::Duration::from_secs(2);
    loop {
        let attempt = worker.clone();
        match tokio::task::spawn_blocking(move || {
            temps_node_agent::mac_worker::ensure_sidecar(&attempt)
        })
        .await
        {
            Ok(Ok(action)) => {
                tracing::info!(?action, "mesh sidecar is running in the Docker app's VM");
                return;
            }
            Ok(Err(error)) => tracing::warn!(
                %error,
                retry_in_secs = delay.as_secs(),
                hint = %worker.docker_app.start_hint(worker.colima_profile.as_deref()),
                "the mesh sidecar is not running yet; is the Docker app running?"
            ),
            Err(error) => tracing::warn!(%error, "mesh sidecar check panicked; retrying"),
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(std::time::Duration::from_secs(60));
    }
}

/// The overlay bridge `temps join` recorded in agent.json, used to find the
/// bridge address before the first network sync. `None` (use the names the
/// sync loop reconciled, else the defaults) when nothing usable was saved.
fn saved_overlay_bridge(saved: Option<&str>) -> Option<String> {
    let names = temps_network::OverlayNames::new(saved?)
        .map_err(|error| {
            tracing::warn!(%error, "agent.json names an unusable overlay network; ignoring it")
        })
        .ok()?;
    Some(names.bridge)
}

async fn read_bridge_ip_from_kernel(iface: &str) -> Option<std::net::IpAddr> {
    use tokio::process::Command;
    let out = Command::new("ip")
        .args(["-4", "-o", "addr", "show", "dev", iface])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // `ip -4 -o addr show dev br-temps0` produces:
    //   12: br-temps0    inet 172.20.0.1/24 brd ... scope global br-temps0\
    // We want the first `inet X.Y.Z.W/...` token's address part.
    for token in text.split_whitespace() {
        if let Some(addr) = token.strip_suffix(|c: char| c == '/' || c == ' ') {
            if let Ok(ip) = addr.parse::<std::net::Ipv4Addr>() {
                return Some(std::net::IpAddr::V4(ip));
            }
        }
        // Fall back: handle the "172.20.0.1/24" form directly.
        if let Some((addr_part, _)) = token.split_once('/') {
            if let Ok(ip) = addr_part.parse::<std::net::Ipv4Addr>() {
                return Some(std::net::IpAddr::V4(ip));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second agent, or `temps agent leave` holding the lock while it
    /// removes this data directory, stops the agent before it starts.
    #[test]
    fn an_agent_whose_lock_is_held_does_not_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(super::super::process_lock::AGENT_LOCK_FILE);
        let held = super::super::process_lock::hold(&path)
            .expect("hold")
            .expect("free");
        let refused = take_agent_lock(&path).expect_err("held elsewhere");
        assert!(refused.to_string().contains("did not start"), "{refused}");
        drop(held);
        // A process another test spawns meanwhile shares the lock's open
        // file until it execs: wait for that brief hold to end.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while super::super::process_lock::probe(&path)
            != super::super::process_lock::LockState::Free
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(take_agent_lock(&path).expect("take").is_some());
    }

    /// Another overlay name chosen at join must be what a cold start looks
    /// for: the default bridge may be another Temps install's (ADR-098).
    #[test]
    fn a_cold_start_looks_for_the_overlay_bridge_join_chose() {
        let other = temps_network::OverlayNames::new("temps1").unwrap();
        assert_eq!(
            saved_overlay_bridge(Some("temps1")),
            Some(other.bridge.clone())
        );
        assert_ne!(other.bridge, temps_network::OverlayNames::default().bridge);
        assert_eq!(saved_overlay_bridge(None), None);
        assert_eq!(saved_overlay_bridge(Some("br0; rm -rf")), None);
    }

    #[test]
    fn labels_reload_only_from_this_agents_own_agent_json() {
        use temps_node_agent::labels::LabelsOrigin;
        let dir = PathBuf::from("/root/.temps");
        let own = labels_settings_for(false, None, Some(4), dir.clone());
        assert_eq!(own.origin, LabelsOrigin::AgentJson);
        assert_eq!(own.data_dir.as_deref(), Some(dir.as_path()));
        assert!(labels_settings_for(false, Some(4), Some(4), dir.clone())
            .data_dir
            .is_some());
        // Configured by flags for another node, or the file did not parse.
        assert!(labels_settings_for(false, Some(9), Some(4), dir.clone())
            .data_dir
            .is_none());
        assert!(labels_settings_for(false, None, None, dir.clone())
            .data_dir
            .is_none());
        let pinned = labels_settings_for(true, None, Some(4), dir);
        assert_eq!(pinned.origin, LabelsOrigin::Override);
        assert!(
            pinned.data_dir.is_some(),
            "a pinned agent still records its labels"
        );
    }

    #[test]
    fn agent_runtime_uses_available_threads_on_small_hosts() {
        assert_eq!(agent_worker_threads(1), 1);
        assert_eq!(agent_worker_threads(4), 4);
    }

    #[test]
    fn agent_runtime_caps_threads_on_large_hosts() {
        assert_eq!(agent_worker_threads(16), MAX_AGENT_WORKER_THREADS);
        assert_eq!(agent_worker_threads(128), MAX_AGENT_WORKER_THREADS);
    }

    #[test]
    fn agent_runtime_never_builds_with_zero_workers() {
        assert_eq!(agent_worker_threads(0), 1);
    }

    /// The address published container ports bind to is operator-controlled
    /// through `--private-address` / `TEMPS_AGENT_PRIVATE_ADDRESS`, and
    /// `resolve_config` runs every supplied value through the same validation
    /// `temps join` registration enforces. This is the companion control to
    /// the ADR-045 Docker socket grant: a granted project's API is
    /// root-equivalent on its host, so its published port must land only on
    /// the private/overlay address the control plane reaches.
    mod host_bind_address {
        use temps_deployments::handlers::nodes::validate_node_private_address;

        #[test]
        fn accepts_a_private_overlay_address() {
            let resolved = validate_node_private_address("10.88.0.4").expect("valid private IP");
            assert_eq!(resolved.to_string(), "10.88.0.4");
        }

        #[test]
        fn normalises_a_port_suffixed_address_to_a_bare_ip() {
            // Docker's PortBinding.host_ip needs a bare address; registration
            // tolerates a "host:port" shape, so the agent must strip it rather
            // than fail every container creation on this node.
            let resolved =
                validate_node_private_address("10.88.0.4:8443").expect("port suffix is stripped");
            assert_eq!(resolved.to_string(), "10.88.0.4");
        }

        #[test]
        fn rejects_all_interfaces() {
            // The whole point of the knob: 0.0.0.0 parses as a valid IP but
            // would publish a socket-granted project's port on every
            // interface, including a public one.
            let error = validate_node_private_address("0.0.0.0")
                .expect_err("0.0.0.0 must never be accepted");
            assert!(
                error.to_string().contains("unspecified"),
                "error should name the reserved range, got: {error}"
            );
        }

        #[test]
        fn rejects_loopback_and_link_local() {
            assert!(validate_node_private_address("127.0.0.1").is_err());
            // Link-local covers the cloud metadata endpoint.
            assert!(validate_node_private_address("169.254.169.254").is_err());
        }

        #[test]
        fn rejects_a_non_ip_value_with_a_readable_message() {
            let error = validate_node_private_address("not-an-ip")
                .expect_err("a non-IP literal must fail fast");
            assert!(
                error.to_string().contains("not-an-ip"),
                "error should echo the offending value, got: {error}"
            );
        }
    }
}

#[cfg(test)]
mod plugin_builder_tests {
    use super::*;
    use temps_external_plugins::repository::LocalBuildError;
    use temps_node_agent::plugin_build_handler::PluginBuildError;

    /// The agent answers 501 for a missing container engine and 500 with the
    /// reason for a failed build, so each must keep its meaning.
    #[test]
    fn local_build_errors_keep_their_meaning_for_the_agent() {
        assert!(matches!(
            plugin_build_error(LocalBuildError::RuntimeMissing),
            PluginBuildError::RuntimeMissing
        ));
        match plugin_build_error(LocalBuildError::Failed("bun exited 1".to_string())) {
            PluginBuildError::Failed { reason } => assert_eq!(reason, "bun exited 1"),
            other => panic!("expected a failed build, got {other}"),
        }
    }
}
