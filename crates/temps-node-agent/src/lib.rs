// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps Agent — lightweight HTTP server wrapping the local Docker runtime.
//!
//! Runs on worker nodes. Exposes a small bearer-token–authenticated API that
//! the control plane (or `RemoteNodeDeployer`) calls to manage containers
//! and external services.

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
pub mod auth;
pub(crate) mod backup_outcomes;
mod build_admission;
pub mod build_handler;
pub mod compose_handlers;
pub mod connectors;
mod control_plane_answer;
pub mod dns_report;
pub mod dns_standby;
pub mod edge;
pub mod edge_cache;
mod exec_timeout;
pub mod gate;
pub mod handlers;
mod host_policy_gate;
pub mod internal_access;
pub mod internal_proxy;
pub mod internal_redirect;
pub mod internal_routing;
pub mod labels;
pub mod lifecycle_fence;
pub mod mac_worker;
pub mod mesh_listener;
pub mod netpol_guard;
pub mod network_policy;
pub mod network_sync;
pub mod node_removed;
pub mod node_runtime;
pub mod observation;
mod output_buffer;
pub mod overlay_addresses;
mod overlay_driver;
pub mod plugin_build_handler;
pub mod primary_endpoint_sync;
pub mod private_check;
pub mod public_ingress;
pub mod public_ingress_manager;
pub(crate) mod restore_outcomes;
mod rewind;
pub mod route_store;
pub mod route_sync_client;
mod runtime_health;
pub mod sandbox_handlers;
pub mod sealed_requests;
pub mod server;
pub mod service_data_handlers;
pub mod service_handlers;
pub mod service_mariadb_handlers;
pub mod service_observe_handlers;
pub mod shield;
mod stranded_start;
pub mod tailnet_identity;
pub mod tailscale_api;
pub mod tailscale_serve;
#[cfg(test)]
mod test_engines;
pub mod uptime_probe;
pub mod worker_metrics;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum AgentError {
    #[error("Container operation failed for '{container_id}': {reason}")]
    ContainerOperation {
        container_id: String,
        reason: String,
    },

    #[error("Image operation failed for '{image_name}': {reason}")]
    ImageOperation { image_name: String, reason: String },

    #[error("Authentication failed: {0}")]
    AuthenticationFailed(String),

    #[error("Agent server error: {0}")]
    ServerError(String),

    /// The control plane removed this agent's node (F-node-7).
    #[error("{}", crate::node_removed::removal_explanation(*node_id, control_plane_url))]
    NodeRemoved {
        node_id: i32,
        control_plane_url: String,
    },

    #[error("Service operation failed for '{service_name}': {reason}")]
    ServiceOperation {
        service_name: String,
        reason: String,
    },

    #[error("Deployer error: {0}")]
    Deployer(#[from] temps_deployer::DeployerError),

    #[error("Builder error: {0}")]
    Builder(#[from] temps_deployer::BuilderError),

    #[error("Docker error: {0}")]
    Docker(String),

    #[error("TLS configuration failed ({context}): {reason}")]
    TlsConfig { context: String, reason: String },

    #[error(
        "Cannot resolve the agent data directory from dns_data_dir '{dns_data_dir}': {reason}"
    )]
    DataDirResolution {
        dns_data_dir: String,
        reason: String,
    },
}

/// Health report sent in heartbeats and returned from GET /agent/health.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct NodeHealthReport {
    /// CPU usage percentage (0–100)
    pub cpu_percent: f64,
    /// Memory used in bytes
    pub memory_used_bytes: u64,
    /// Total memory in bytes
    pub memory_total_bytes: u64,
    /// Disk used in bytes
    pub disk_used_bytes: u64,
    /// Disk total in bytes
    pub disk_total_bytes: u64,
    /// Number of running containers
    pub running_containers: u64,
    /// Container platform of this node's Docker daemon (`linux/amd64`,
    /// `linux/arm64`). The control plane reads this as a fallback when the
    /// `nodes` row has no architecture yet (agent upgraded but not yet
    /// heartbeated), so it can validate an image before transferring it.
    #[serde(default)]
    pub platform: String,
    /// Build slots free right now; `0` means a new build would queue. The
    /// control plane reads it to prefer a builder that is not busy; absent
    /// from an agent that predates it, which is read as "unknown".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_slots_available: Option<u32>,
    /// Cap used for this slot report. The control plane can assess an updated
    /// database cap before sending the next build's settings to the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_concurrency_limit: Option<u32>,
    /// This agent accepts database-backed per-node builder limits.
    #[serde(default)]
    pub build_limits_supported: bool,
}

/// How this node verifies the control plane's TLS certificate.
///
/// The cluster CA also signs every worker's own leaf, for the names the
/// worker registered under, so trusting it for a URL lets any enrolled worker
/// present a certificate for that URL. It is therefore trusted only by nodes
/// whose join pinned it to the control plane, and for those it replaces the
/// public roots rather than adding to them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlPlaneTrust {
    /// Public roots only: every node joined over a public control-plane URL,
    /// and every `agent.json` written before this field existed.
    #[default]
    PublicRoots,
    /// The cluster CA only: a node paired over the mesh (ADR 048 D3), which
    /// reaches the control plane at `https://<mesh address>`, or a relay join
    /// pinned with `--ca-fingerprint`.
    ClusterCa,
}

/// The cluster CA as the only trust root for calls to the control plane, with
/// the control plane verified by its reserved name
/// ([`temps_core::node_pki::CONTROL_PLANE_SERVER_NAME`]) rather than by the
/// address in `control_plane_url`.
///
/// The cluster CA signs every worker's leaf for the name and addresses that
/// worker registered, so checking the URL's address (the control plane's mesh
/// address) would accept any worker that holds a leaf for that address. No
/// worker can hold one for the reserved name.
#[derive(Clone)]
pub struct ControlPlaneCa {
    tls: Option<rustls::ClientConfig>,
}

impl std::fmt::Debug for ControlPlaneCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlPlaneCa")
            .field(
                "server_name",
                &temps_core::node_pki::CONTROL_PLANE_SERVER_NAME,
            )
            .finish_non_exhaustive()
    }
}

impl ControlPlaneCa {
    /// The cluster CA certificate(s) in `pem`.
    pub fn from_pem(pem: &[u8]) -> Result<Self, temps_core::node_pki::PkiError> {
        Ok(Self {
            tls: Some(temps_core::node_pki::control_plane_client_config(pem)?),
        })
    }

    /// The cluster CA certificate in `der`.
    pub fn from_der(der: &[u8]) -> Result<Self, temps_core::node_pki::PkiError> {
        Ok(Self {
            tls: Some(temps_core::node_pki::control_plane_client_config_from_der(
                der,
            )?),
        })
    }
}

/// The cluster CA as the trust root for calls to the control plane, when this
/// node's join pinned it ([`ControlPlaneTrust::ClusterCa`]) and it holds it.
/// `None` for every other node, which verifies the control plane against the
/// public roots only.
///
/// A client given this trust root uses it instead of the public roots, as
/// [`with_control_plane_trust`] does.
pub fn control_plane_ca(config: &AgentConfig) -> Option<ControlPlaneCa> {
    if config.effective_control_plane_trust() != ControlPlaneTrust::ClusterCa {
        return None;
    }
    let Some(path) = config.cluster_ca_path.as_ref() else {
        tracing::warn!(node = %config.node_name, "cluster-CA trust requires cluster_ca_path; control-plane TLS connections are refused");
        return Some(ControlPlaneCa { tls: None });
    };
    let result = std::fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|pem| {
            if let Some(pin_path) = config.control_plane_legacy_cert_path.as_ref() {
                let pinned = std::fs::read(pin_path)
                    .map_err(|error| error.to_string())
                    .and_then(|pin| temps_core::node_pki::control_plane_client_config_with_legacy_pin(&pem, &pin)
                        .map_err(|error| error.to_string()));
                match pinned {
                    Ok(tls) => return Ok(ControlPlaneCa { tls: Some(tls) }),
                    Err(error) => tracing::warn!(path = %pin_path.display(), %error,
                        "legacy pin is unusable; retaining strict cluster-CA reserved-name verification"),
                }
            }
            ControlPlaneCa::from_pem(&pem).map_err(|error| error.to_string())
        });
    Some(match result {
        Ok(ca) => ca,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error,
                "cluster CA is unusable; control-plane TLS connections are refused");
            ControlPlaneCa { tls: None }
        }
    })
}

/// A client builder for calls to the control plane: see [`control_plane_ca`].
pub fn control_plane_client_builder(config: &AgentConfig) -> reqwest::ClientBuilder {
    with_control_plane_trust(reqwest::Client::builder(), control_plane_ca(config))
}

/// Apply the trust from [`control_plane_ca`] to `builder`: the cluster CA,
/// verifying the control plane by its reserved name, *instead of* the public
/// roots when given; the public roots otherwise. A cluster CA that is
/// unusable trusts nothing, so every TLS connection is refused.
///
/// Both cluster-CA cases replace the builder's TLS configuration as a whole,
/// so they hold for a builder that already carries one, such as
/// [`temps_core::http_client::client_builder`]: a TLS option like
/// `tls_built_in_root_certs(false)` would be ignored on such a builder and
/// leave it trusting the public and system roots.
pub fn with_control_plane_trust(
    builder: reqwest::ClientBuilder,
    cluster_ca: Option<ControlPlaneCa>,
) -> reqwest::ClientBuilder {
    match cluster_ca {
        Some(ControlPlaneCa { tls: Some(tls) }) => builder.use_preconfigured_tls(tls),
        Some(ControlPlaneCa { tls: None }) => match trust_nothing_tls() {
            Some(tls) => builder.use_preconfigured_tls(tls),
            // A value reqwest does not know as a TLS configuration makes
            // `build()` fail: no client at all rather than one that trusts
            // more than the cluster CA.
            None => builder.use_preconfigured_tls(()),
        },
        None => builder,
    }
}

/// A TLS configuration with no trust roots: every server certificate is
/// refused as coming from an unknown issuer.
fn trust_nothing_tls() -> Option<rustls::ClientConfig> {
    // Named rather than taken from the process default, as
    // `temps_core::node_pki` does.
    let provider = temps_core::tls_provider::crypto_provider();
    match rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
    {
        Ok(builder) => Some(
            builder
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth(),
        ),
        Err(error) => {
            tracing::error!(%error, "cannot build the TLS configuration that refuses the control plane; its clients will not build");
            None
        }
    }
}

/// Configuration for the agent server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Listen address, e.g. "0.0.0.0:3100"
    pub listen_address: String,
    /// Pre-shared bearer token for authenticating requests from control plane
    pub token: String,
    /// Node name
    pub node_name: String,
    /// Control plane URL for registration and heartbeats
    pub control_plane_url: String,
    /// Node ID assigned by the control plane (used for heartbeat endpoint)
    pub node_id: i32,
    /// Node labels for scheduling (e.g., {"region": "us-east", "gpu": "true"}).
    /// Sent in every heartbeat so the control plane has up-to-date label info.
    #[serde(default)]
    pub labels: serde_json::Value,
    /// Directory for the per-node DNS resolver's zone snapshot
    /// (`<dir>/zone.json`, ADR-011). Defaults to `/var/lib/temps/dns` on
    /// Linux. The resolver tolerates missing/unreadable snapshots — start-up
    /// proceeds with an empty zone in that case.
    #[serde(default = "default_dns_data_dir")]
    pub dns_data_dir: std::path::PathBuf,
    /// Path to the per-node leaf certificate (PEM) the agent serves as its TLS
    /// server cert (ADR-020 WS-2.1). `None` => the agent serves plaintext HTTP
    /// (legacy / not-yet-enrolled-with-mTLS). `#[serde(default)]` so old
    /// `agent.json` files without these fields still parse.
    #[serde(default)]
    pub tls_cert_path: Option<std::path::PathBuf>,
    /// Path to the node private key (PEM) for the leaf above. Never leaves the node.
    #[serde(default)]
    pub tls_key_path: Option<std::path::PathBuf>,
    /// Path to the cluster CA certificate (PEM), used as the single root that
    /// verifies the control plane's client certificate.
    #[serde(default)]
    pub cluster_ca_path: Option<std::path::PathBuf>,
    /// Refuse to start the agent listener without a complete mTLS identity.
    /// Newly enrolled workers set this to `true`. The serde default remains
    /// `false` so legacy `agent.json` files can be upgraded deliberately.
    #[serde(default)]
    pub require_mtls: bool,
    /// Network device the VXLAN overlay should bind to as its underlay
    /// parent (e.g. `enp6s0`). `None` (the default) auto-detects the
    /// device carrying the host's IPv4 default route at startup — set
    /// this only when a host has multiple candidate interfaces and the
    /// default route doesn't point at the one that should carry overlay
    /// traffic. `#[serde(default)]` so older `agent.json` files without
    /// this field still parse.
    #[serde(default)]
    pub underlay_dev: Option<String>,
    /// Optional MTU ceiling for the selected underlay. When absent, the
    /// agent reads the interface MTU from the kernel. A configured value can
    /// lower that detected ceiling for tunnels with a smaller path MTU, but
    /// it can never raise the overlay beyond what the link supports.
    #[serde(default)]
    pub underlay_mtu: Option<u32>,
    /// This node's private/underlay address as registered with the control
    /// plane (`nodes.private_address`) — the WireGuard tunnel IP assigned by
    /// the relay, or the user-supplied address in direct mode. Always an IP
    /// already bound to a local interface by the time `temps agent` starts,
    /// since relay mode configures the WireGuard interface and direct mode
    /// requires the operator's networking to already own it.
    ///
    /// Used to bind published Docker container ports to this address
    /// instead of `0.0.0.0`, so deployed app containers are reachable only
    /// over the private/overlay network (where the control-plane proxy
    /// connects from) and never on the node's public interface.
    /// `#[serde(default)]` so `agent.json` files saved before this field
    /// existed still parse as `None` rather than failing deserialization —
    /// but `temps agent`'s config resolution then hard-errors at startup
    /// when it's missing (see `resolve_config` in `temps-cli`), directing
    /// the operator to re-run `temps join`. There is no insecure fallback:
    /// `build_router`'s own defensive fallback for a `None` config
    /// substitutes loopback (`127.0.0.1`), never `0.0.0.0` — and is
    /// unreachable in the real `temps agent` binary, since `resolve_config`
    /// always rejects a `None` config before `build_router` is called.
    #[serde(default)]
    pub private_address: Option<String>,
    /// Explicit public interface address for HTTP/HTTPS ingress. `None` keeps
    /// public listeners disabled even if the control-plane toggle is on.
    #[serde(default)]
    pub public_ingress_address: Option<std::net::IpAddr>,
    #[serde(default = "default_public_http_port")]
    pub public_ingress_http_port: u16,
    #[serde(default = "default_public_https_port")]
    pub public_ingress_https_port: u16,
    /// Directory holding this node's WireGuard mesh private key (`0600`).
    #[serde(default = "default_mesh_key_dir")]
    pub mesh_key_dir: std::path::PathBuf,
    /// `ip:port` other nodes dial to reach this node's WireGuard socket.
    /// `None` uses the registered `private_address` on the mesh port; set it
    /// when that address is not what other nodes can reach (NAT with a
    /// forwarded port, a different public IP).
    #[serde(default)]
    pub wg_endpoint: Option<String>,
    /// How control-plane calls verify its certificate; see
    /// [`ControlPlaneTrust`]. Written by `temps join`; `None` in an
    /// `agent.json` written before it existed, see
    /// [`AgentConfig::effective_control_plane_trust`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_trust: Option<ControlPlaneTrust>,
    /// Temporary, independently provisioned leaf pin for worker-first upgrades
    /// against an older IP-only control plane. Never downloaded automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_legacy_cert_path: Option<std::path::PathBuf>,
    /// X25519 private key that decrypts what the control plane seals to this
    /// node: certificate bundles, Shield keys and requests carrying values.
    #[serde(default)]
    pub public_ingress_private_key: Option<String>,
    /// What this worker lets its control plane do with public ingress (ADR
    /// 058 D7). `None` in configs saved before modes: see
    /// [`AgentConfig::local_ingress`].
    #[serde(default)]
    pub ingress: Option<temps_core::worker_ingress::LocalIngress>,
    /// The control-plane address `temps join` was given. Differs from
    /// `control_plane_url` when the node registered over the mesh; a later
    /// `temps join` compares against both to tell a rejoin of the same
    /// cluster from a move to another (ADR 059).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_url: Option<String>,
    /// The overlay network name `temps join` asked the control plane for
    /// because the host already had the default one (ADR 059). Informational:
    /// the control plane's answer is what the agent runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_network_name: Option<String>,
}

impl AgentConfig {
    /// The ingress setting in force: the saved one, else `fixed` on the
    /// legacy `public_ingress_address`, else `off`.
    pub fn local_ingress(&self) -> temps_core::worker_ingress::LocalIngress {
        use temps_core::worker_ingress::{IngressMode, LocalIngress};
        if let Some(ingress) = &self.ingress {
            return ingress.clone();
        }
        match self.public_ingress_address {
            Some(address) => LocalIngress {
                mode: IngressMode::Fixed,
                listen: Some(address),
                interface: None,
                http_port: self.public_ingress_http_port,
                https_port: self.public_ingress_https_port,
                tailscale_serve: false,
                admit: Vec::new(),
            },
            None => LocalIngress::default(),
        }
    }
}

fn default_public_http_port() -> u16 {
    80
}
fn default_public_https_port() -> u16 {
    443
}

fn default_dns_data_dir() -> std::path::PathBuf {
    std::path::PathBuf::from("/var/lib/temps/dns")
}

fn default_mesh_key_dir() -> std::path::PathBuf {
    std::path::PathBuf::from("/var/lib/temps/wireguard")
}

/// Sandbox work root (ADR-048) for a given `dns_data_dir`:
/// `<agent data dir>/sandboxes`, where the agent data dir is the parent of
/// `dns_data_dir` (`temps agent` always sets it to `<agent data dir>/dns`).
///
/// The result is always absolute: sandbox work dirs become Docker bind-mount
/// sources, and Docker rejects a relative source, so a relative
/// `TEMPS_DATA_DIR` (e.g. `data`) is resolved against the current directory
/// here rather than surfacing as a failed create on every sandbox request.
/// A `dns_data_dir` with no parent directory (empty, or a filesystem root)
/// is rejected instead of being replaced by a guessed default.
pub fn sandbox_work_root_for(
    dns_data_dir: &std::path::Path,
) -> Result<std::path::PathBuf, AgentError> {
    let absolute = absolute_dns_data_dir(dns_data_dir)?;
    let data_dir = absolute
        .parent()
        .ok_or_else(|| AgentError::DataDirResolution {
            dns_data_dir: dns_data_dir.display().to_string(),
            reason: format!(
                "'{}' is a filesystem root and has no parent agent data directory; \
                 expected '<agent data dir>/dns'",
                absolute.display()
            ),
        })?;
    Ok(data_dir.join("sandboxes"))
}

/// `dns_data_dir` made absolute against the current directory, without
/// touching the filesystem (no symlink resolution, no existence check).
fn absolute_dns_data_dir(dns_data_dir: &std::path::Path) -> Result<std::path::PathBuf, AgentError> {
    if dns_data_dir.as_os_str().is_empty() {
        return Err(AgentError::DataDirResolution {
            dns_data_dir: String::new(),
            reason: "the path is empty; expected '<agent data dir>/dns'".to_string(),
        });
    }
    std::path::absolute(dns_data_dir).map_err(|e| AgentError::DataDirResolution {
        dns_data_dir: dns_data_dir.display().to_string(),
        reason: format!("failed to make the path absolute against the current directory: {e}"),
    })
}

impl AgentConfig {
    /// The trust this node's control-plane calls use. An `agent.json`
    /// written before `control_plane_trust` existed has none recorded, so it
    /// is read from what only a mesh pairing (`temps join --pair`) writes: a
    /// WireGuard endpoint, the cluster CA, and a control-plane URL that is an
    /// IP literal (the control plane's mesh address). Every other legacy
    /// config is a direct or relay join and keeps the public roots, as it
    /// did before.
    pub fn effective_control_plane_trust(&self) -> ControlPlaneTrust {
        if let Some(trust) = self.control_plane_trust {
            return trust;
        }
        let url_is_ip = reqwest::Url::parse(&self.control_plane_url).is_ok_and(|url| {
            url.host_str().is_some_and(|host| {
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok()
            })
        });
        if self.wg_endpoint.is_some() && self.cluster_ca_path.is_some() && url_is_ip {
            ControlPlaneTrust::ClusterCa
        } else {
            ControlPlaneTrust::PublicRoots
        }
    }

    /// Resolve this config's on-disk paths once at startup, before the agent
    /// serves any request: `dns_data_dir` is made absolute in place and the
    /// sandbox work root derived from it is validated. Fails with
    /// [`AgentError::DataDirResolution`] when either cannot be resolved, so a
    /// misconfigured data dir stops `temps agent` with a clear error instead
    /// of failing every sandbox create later. Already-absolute paths are
    /// left unchanged.
    ///
    /// Returns the effective sandbox work root, which is also what
    /// [`AgentConfig::sandbox_work_root`] returns afterwards.
    pub fn resolve_paths(&mut self) -> Result<std::path::PathBuf, AgentError> {
        let work_root = sandbox_work_root_for(&self.dns_data_dir)?;
        self.dns_data_dir = absolute_dns_data_dir(&self.dns_data_dir)?;
        tracing::info!(
            node = %self.node_name,
            dns_data_dir = %self.dns_data_dir.display(),
            sandbox_work_root = %work_root.display(),
            "Resolved agent data paths; sandbox work directories on this node live under sandbox_work_root"
        );
        Ok(work_root)
    }

    /// Where the ingress manager saves the key it provisions when `temps
    /// join` gave none.
    pub fn provisioned_key_file(&self) -> std::path::PathBuf {
        self.compose_data_dir().join("public-ingress.key")
    }

    /// The agent data directory (the parent of `dns_data_dir`), where Compose
    /// stacks, their persistent bind directories and secrets live. Always
    /// absolute; falls back to `/var/lib/temps` with an error log for a config
    /// that skipped [`AgentConfig::resolve_paths`], like
    /// [`AgentConfig::sandbox_work_root`].
    pub fn compose_data_dir(&self) -> std::path::PathBuf {
        match sandbox_work_root_for(&self.dns_data_dir) {
            Ok(work_root) => work_root
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/temps")),
            Err(error) => {
                let fallback = std::path::PathBuf::from("/var/lib/temps");
                tracing::error!(
                    node = %self.node_name,
                    %error,
                    fallback = %fallback.display(),
                    "Compose data directory could not be resolved from dns_data_dir; \
                     using the default"
                );
                fallback
            }
        }
    }

    /// Root for the work directories of sandboxes hosted on this node
    /// (ADR-048): `<agent data dir>/sandboxes`, always absolute.
    ///
    /// `temps agent` calls [`AgentConfig::resolve_paths`] at startup, which
    /// fails fast on a data dir that cannot be resolved, so the error branch
    /// here is unreachable for a running agent. It is still handled without
    /// producing a relative path: a config that skipped `resolve_paths` gets
    /// `/var/lib/temps/sandboxes` and an error log naming the cause, never a
    /// relative bind-mount source.
    pub fn sandbox_work_root(&self) -> std::path::PathBuf {
        match sandbox_work_root_for(&self.dns_data_dir) {
            Ok(work_root) => work_root,
            Err(error) => {
                let fallback = std::path::PathBuf::from("/var/lib/temps/sandboxes");
                tracing::error!(
                    node = %self.node_name,
                    %error,
                    fallback = %fallback.display(),
                    "Sandbox work root could not be resolved from dns_data_dir; \
                     using the default. AgentConfig::resolve_paths should have \
                     rejected this config at startup."
                );
                fallback
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Service operation request/response types
// ---------------------------------------------------------------------------

/// Request to create an external service container on this node.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceCreateRequest {
    /// Service name (used for container naming)
    pub name: String,
    /// Service type (postgres, redis, mongodb, s3)
    pub service_type: String,
    /// Docker image to use
    pub image: String,
    /// Environment variables for the container
    pub environment: std::collections::HashMap<String, String>,
    /// Port mappings (host_port -> container_port)
    pub port_mappings: Vec<ServicePortMapping>,
    /// Volume mounts (volume_name -> container_path)
    pub volumes: std::collections::HashMap<String, String>,
    /// Docker network to attach to
    #[serde(default)]
    pub network: Option<String>,
    /// Optional command override
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Optional cgroup limits applied to the container. `None` = unlimited.
    /// Older control planes that don't send this field still parse correctly
    /// thanks to `#[serde(default)]`.
    #[serde(default)]
    pub resource_limits: Option<ServiceResourceLimits>,
    /// How the container's overlay address is picked: the address the
    /// service's records name now, and the addresses other records on this
    /// node still name. Absent from older control planes.
    #[serde(default)]
    pub overlay: Option<temps_service_protocol::OverlayAddressHint>,
}

/// Subset of bollard `HostConfig` fields exposed for runtime caps. Mirrors
/// `temps_providers::externalsvc::ResourceLimits` over the wire — keeping
/// them as separate structs avoids coupling the agent crate to providers.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceResourceLimits {
    /// Hard memory limit in MiB. None = unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<i64>,
    /// Memory + swap limit in MiB. None = unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_swap_mb: Option<i64>,
    /// CPU quota in nano-cpus (1e9 = 1 full CPU). None = unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nano_cpus: Option<i64>,
    /// Relative CPU weight (default 1024). Only used when `nano_cpus` is None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_shares: Option<i64>,
    /// Shared memory (/dev/shm) size in MiB. None = Docker default (64 MiB).
    /// Create-time only; changing it requires recreating the container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_size_mb: Option<i64>,
}

/// Port mapping for a service container.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServicePortMapping {
    pub host_port: u16,
    pub container_port: u16,
}

/// Response after creating a service container.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceCreateResponse {
    pub container_id: String,
    pub container_name: String,
    pub host_port: u16,
    /// Container's IP on the `temps-overlay` network, when the container
    /// is attached to it (multi-host deployments only). NULL on
    /// single-host clusters and when the inspect call fails — callers
    /// treat NULL as "fall back to legacy single-host routing".
    /// Used by the control plane to populate `service_members.compute_ip`
    /// and the DNS registry's A record (ADR-011).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_ip: Option<String>,
    /// When this agent read `compute_ip`, in its own order of observations;
    /// with it whenever `compute_ip` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<temps_service_protocol::ObservationStamp>,
}

/// Request to execute a command inside a service container (for backups, etc.).
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceExecRequest {
    /// Container name or ID
    pub container_name: String,
    /// Command to execute
    pub command: Vec<String>,
    /// Environment variables for the exec session
    #[serde(default)]
    pub environment: std::collections::HashMap<String, String>,
    /// Run as this user (e.g., "postgres")
    #[serde(default)]
    pub user: Option<String>,
    /// Detach and run in background
    #[serde(default)]
    pub detach: bool,
}

/// Response from a container exec operation.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceExecResponse {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// Request to back up a service directly to S3.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceBackupRequest {
    /// Container name of the service to back up
    pub container_name: String,
    /// Service type (postgres, redis, mongodb)
    pub service_type: String,
    /// S3 credentials for upload (distributed from control plane)
    pub s3: S3CredentialsPayload,
    /// S3 key prefix for this backup
    pub s3_path: String,
    /// Backup method (e.g., "pg_dump", "walg", "rdb_copy")
    #[serde(default)]
    pub method: Option<String>,
}

/// S3 credentials distributed from the control plane.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct S3CredentialsPayload {
    pub access_key_id: String,
    pub secret_key: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub bucket_name: String,
    pub force_path_style: bool,
}

/// Response after a backup completes.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceBackupResponse {
    pub s3_location: String,
    pub size_bytes: u64,
    pub compression_type: String,
    pub checksum: Option<String>,
}

/// Request to restore a service from S3.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceRestoreRequest {
    /// Container name of the service to restore into
    pub container_name: String,
    /// Service type (postgres, redis, mongodb)
    pub service_type: String,
    /// S3 credentials
    pub s3: S3CredentialsPayload,
    /// S3 key of the backup to restore
    pub s3_location: String,
    /// Compression type of the backup
    #[serde(default)]
    pub compression_type: Option<String>,
}

/// Status of a service on this node.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema, Default)]
pub struct ServiceStatus {
    pub container_name: String,
    pub container_id: Option<String>,
    pub running: bool,
    pub health: Option<String>,
    /// Docker's lifecycle state (`running`, `restarting`, `exited`, ...),
    /// `None` when the container does not exist. Docker reports a container
    /// it is restarting as running, so callers that must tell the two apart
    /// read this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The address the container holds on the workload overlay, while it
    /// runs there. The control plane keeps the service's record on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_ip: Option<String>,
    /// When this agent read `compute_ip`, in its own order of observations;
    /// with it whenever `compute_ip` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<temps_service_protocol::ObservationStamp>,
    /// Whether the data volume `{container_name}_data` is there although no
    /// container has the name. `None` when one has, or when Docker did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_volume: Option<bool>,
}

// ---------------------------------------------------------------------------
// Image pull request/response types
// ---------------------------------------------------------------------------

/// Request to pull an image from a registry on this worker node.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PullImageRequest {
    /// Image reference, e.g. `"ghcr.io/org/app:v1.0"` or `"nginx:latest"`.
    pub image: String,
    /// Optional registry credentials for private registries.
    /// When absent the Docker daemon uses whatever credentials it has cached
    /// (e.g. from a prior `docker login`). When present the credentials are
    /// forwarded to the daemon via the `X-Registry-Auth` header; they are
    /// **never** logged or echoed in error messages.
    #[serde(default)]
    pub credentials: Option<RegistryCredentials>,
    /// Pull even when the daemon already holds `image`. The control plane sets
    /// it when the cached copy is for another architecture: without it the
    /// cached copy is returned as-is and the container fails with `exec format
    /// error`. Absent (an older control plane) means the cached copy is used.
    #[serde(default)]
    pub replace_cached: bool,
}

/// Registry credentials for private-registry access.
///
/// Mirrors the fields of [`bollard::auth::DockerCredentials`]. `password` and
/// `identity_token` are intentionally excluded from `Debug` output so they do
/// not appear in log files.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RegistryCredentials {
    /// Registry username.
    #[serde(default)]
    pub username: Option<String>,
    /// Password or access-token for the registry user.
    /// **Never logged.**
    #[serde(default)]
    pub password: Option<String>,
    /// OAuth/OIDC identity token (mutually exclusive with `username`/`password`).
    /// **Never logged.**
    #[serde(default)]
    pub identity_token: Option<String>,
    /// Registry server address, e.g. `"ghcr.io"`. Derived from the image
    /// reference when absent.
    #[serde(default)]
    pub server_address: Option<String>,
}

impl std::fmt::Debug for RegistryCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryCredentials")
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("identity_token", &"[redacted]")
            .field("server_address", &self.server_address)
            .finish()
    }
}

/// Successful result of pulling an image from a registry.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PullImageResponse {
    /// Resolved image ID, e.g. `"sha256:abc123..."`.
    pub image_id: String,
    /// Registry digest, e.g. `"sha256:abc123..."`, when the registry reported
    /// one. `null` for images that were already present locally before the
    /// pull (or when the registry did not include a digest in the manifest).
    pub digest: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_service_create_request_serialization() {
        let req = ServiceCreateRequest {
            name: "postgres-main".to_string(),
            service_type: "postgres".to_string(),
            image: "timescale/timescaledb-ha:pg18".to_string(),
            environment: HashMap::from([
                ("POSTGRES_PASSWORD".to_string(), "secret".to_string()),
                ("POSTGRES_DB".to_string(), "temps".to_string()),
            ]),
            port_mappings: vec![ServicePortMapping {
                host_port: 30001,
                container_port: 5432,
            }],
            volumes: HashMap::from([(
                "postgres-main_data".to_string(),
                "/var/lib/postgresql".to_string(),
            )]),
            network: Some("temps".to_string()),
            command: None,
            resource_limits: None,
            overlay: None,
        };

        let json = serde_json::to_string(&req).unwrap();
        let parsed: ServiceCreateRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "postgres-main");
        assert_eq!(parsed.service_type, "postgres");
        assert_eq!(parsed.port_mappings.len(), 1);
        assert_eq!(parsed.port_mappings[0].host_port, 30001);
        assert!(parsed.resource_limits.is_none());
    }

    #[test]
    fn test_service_exec_request_defaults() {
        let json = r#"{"container_name":"pg","command":["pg_dump","-Fc"]}"#;
        let req: ServiceExecRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.container_name, "pg");
        assert_eq!(req.command, vec!["pg_dump", "-Fc"]);
        assert!(req.environment.is_empty());
        assert!(req.user.is_none());
        assert!(!req.detach);
    }

    #[test]
    fn test_s3_credentials_payload_serialization() {
        let creds = S3CredentialsPayload {
            access_key_id: "AKIA...".to_string(),
            secret_key: "secret".to_string(),
            region: "us-east-1".to_string(),
            endpoint: Some("https://s3.example.com".to_string()),
            bucket_name: "backups".to_string(),
            force_path_style: true,
        };

        let json = serde_json::to_string(&creds).unwrap();
        let parsed: S3CredentialsPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.bucket_name, "backups");
        assert!(parsed.force_path_style);
        assert_eq!(parsed.endpoint.unwrap(), "https://s3.example.com");
    }

    #[test]
    fn test_service_status_not_running() {
        let status = ServiceStatus {
            container_name: "redis-cache".to_string(),
            container_id: None,
            running: false,
            health: None,
            state: None,
            compute_ip: None,
            observed: None,
            data_volume: None,
        };
        assert!(!status.running);
        assert!(status.container_id.is_none());
    }

    #[test]
    fn test_service_backup_request_serialization() {
        let req = ServiceBackupRequest {
            container_name: "postgres-main".to_string(),
            service_type: "postgres".to_string(),
            s3: S3CredentialsPayload {
                access_key_id: "key".to_string(),
                secret_key: "secret".to_string(),
                region: "eu-central-1".to_string(),
                endpoint: None,
                bucket_name: "backups".to_string(),
                force_path_style: false,
            },
            s3_path: "external_services/postgres/main/2026/03/12/".to_string(),
            method: Some("pg_dump".to_string()),
        };

        let json = serde_json::to_string(&req).unwrap();
        let parsed: ServiceBackupRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.container_name, "postgres-main");
        assert_eq!(parsed.s3.region, "eu-central-1");
        assert_eq!(parsed.method.unwrap(), "pg_dump");
    }

    #[test]
    fn test_agent_config_serialization_with_defaults() {
        let config = AgentConfig {
            listen_address: "0.0.0.0:3100".to_string(),
            token: "test-token".to_string(),
            node_name: "worker-1".to_string(),
            control_plane_url: "https://control:3000".to_string(),
            node_id: 1,
            labels: serde_json::json!({}),
            dns_data_dir: default_dns_data_dir(),
            tls_cert_path: None,
            tls_key_path: None,
            cluster_ca_path: None,
            require_mtls: false,
            underlay_dev: None,
            underlay_mtu: None,
            private_address: Some("10.100.0.2".to_string()),
            public_ingress_address: None,
            public_ingress_http_port: 80,
            public_ingress_https_port: 443,
            public_ingress_private_key: None,
            ingress: None,
            mesh_key_dir: default_mesh_key_dir(),
            wg_endpoint: None,
            control_plane_trust: Some(ControlPlaneTrust::PublicRoots),
            control_plane_legacy_cert_path: None,
            join_url: None,
            overlay_network_name: None,
        };

        let json = serde_json::to_string(&config).unwrap();
        let parsed: AgentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.node_name, "worker-1");
        assert_eq!(parsed.node_id, 1);
        assert!(!parsed.require_mtls);
        assert_eq!(parsed.private_address.as_deref(), Some("10.100.0.2"));
    }

    #[test]
    fn test_agent_config_without_private_address_remains_compatible() {
        let json = r#"{
            "listen_address": "0.0.0.0:3100",
            "token": "test-token",
            "node_name": "worker-1",
            "control_plane_url": "https://control:3000",
            "node_id": 1
        }"#;

        let parsed: AgentConfig = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.private_address, None);
        assert_eq!(parsed.public_ingress_address, None);
        assert_eq!(parsed.public_ingress_http_port, 80);
        assert_eq!(parsed.public_ingress_https_port, 443);
    }

    #[test]
    fn test_agent_config_without_underlay_mtu_remains_compatible() {
        let json = r#"{
            "listen_address":"0.0.0.0:3100",
            "token":"test-token",
            "node_name":"worker-1",
            "control_plane_url":"https://control:3000",
            "node_id":1,
            "labels":{},
            "dns_data_dir":"/tmp/temps-dns"
        }"#;

        let parsed: AgentConfig = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.underlay_mtu, None);
        assert!(!parsed.require_mtls);
    }

    fn config_with_dns_data_dir(dns_data_dir: &str) -> AgentConfig {
        let json = serde_json::json!({
            "listen_address": "0.0.0.0:3100",
            "token": "test-token",
            "node_name": "worker-1",
            "control_plane_url": "https://control:3000",
            "node_id": 1,
            "dns_data_dir": dns_data_dir,
        });
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn test_sandbox_work_root_relative_data_dir_becomes_absolute() {
        // TEMPS_DATA_DIR=data => dns_data_dir = data/dns. The work root must
        // not be the relative `data/sandboxes`, which Docker rejects as a
        // bind-mount source.
        let cwd = std::env::current_dir().unwrap();
        let mut config = config_with_dns_data_dir("data/dns");

        let expected = cwd.join("data").join("sandboxes");
        assert_eq!(config.sandbox_work_root(), expected);

        let resolved = config.resolve_paths().unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, expected);
        assert_eq!(config.dns_data_dir, cwd.join("data").join("dns"));
        assert_eq!(config.sandbox_work_root(), expected);
    }

    #[test]
    fn test_sandbox_work_root_single_component_relative_dns_dir() {
        // `dns` has an empty (not missing) parent; it must resolve to the
        // current directory rather than a relative `sandboxes`.
        let cwd = std::env::current_dir().unwrap();
        let mut config = config_with_dns_data_dir("dns");

        assert_eq!(config.resolve_paths().unwrap(), cwd.join("sandboxes"));
        assert_eq!(config.sandbox_work_root(), cwd.join("sandboxes"));
    }

    #[test]
    fn test_sandbox_work_root_absolute_data_dir_unchanged() {
        let mut config = config_with_dns_data_dir("/var/lib/temps/dns");

        let resolved = config.resolve_paths().unwrap();
        assert_eq!(
            resolved,
            std::path::PathBuf::from("/var/lib/temps/sandboxes")
        );
        assert_eq!(
            config.dns_data_dir,
            std::path::PathBuf::from("/var/lib/temps/dns")
        );
        assert_eq!(config.sandbox_work_root(), resolved);

        // The serde default is absolute too.
        let default_config = AgentConfig {
            dns_data_dir: default_dns_data_dir(),
            ..config
        };
        assert_eq!(
            default_config.sandbox_work_root(),
            std::path::PathBuf::from("/var/lib/temps/sandboxes")
        );
    }

    #[test]
    fn test_sandbox_work_root_dns_dir_directly_under_root() {
        let mut config = config_with_dns_data_dir("/dns");
        assert_eq!(
            config.resolve_paths().unwrap(),
            std::path::PathBuf::from("/sandboxes")
        );
    }

    #[test]
    fn test_resolve_paths_rejects_filesystem_root_dns_dir() {
        let mut config = config_with_dns_data_dir("/");

        let error = config.resolve_paths().unwrap_err();
        assert!(
            matches!(
                &error,
                AgentError::DataDirResolution { dns_data_dir, reason }
                    if dns_data_dir == "/" && reason.contains("filesystem root")
            ),
            "unexpected error: {error}"
        );
        // Not rewritten on failure.
        assert_eq!(config.dns_data_dir, std::path::PathBuf::from("/"));
        // The infallible accessor never yields a relative path either.
        let fallback = config.sandbox_work_root();
        assert!(fallback.is_absolute());
        assert_eq!(
            fallback,
            std::path::PathBuf::from("/var/lib/temps/sandboxes")
        );
    }

    #[test]
    fn test_resolve_paths_rejects_empty_dns_dir() {
        let mut config = config_with_dns_data_dir("");

        let error = config.resolve_paths().unwrap_err();
        assert!(
            matches!(
                &error,
                AgentError::DataDirResolution { reason, .. } if reason.contains("empty")
            ),
            "unexpected error: {error}"
        );
        assert!(config.sandbox_work_root().is_absolute());
    }

    /// A config holding a readable cluster CA, with the given trust.
    fn config_with_cluster_ca(trust: ControlPlaneTrust) -> (AgentConfig, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        let path = dir.path().join("cluster-ca.pem");
        std::fs::write(&path, &ca.cert_pem).unwrap();
        let mut config = config_with_dns_data_dir("/var/lib/temps/dns");
        config.cluster_ca_path = Some(path);
        config.control_plane_trust = Some(trust);
        (config, dir)
    }

    #[test]
    fn agent_json_without_control_plane_trust_trusts_public_roots_only() {
        // Every agent.json written before the field existed, including every
        // node that joined directly and holds the cluster CA only for mTLS.
        let config = config_with_dns_data_dir("/var/lib/temps/dns");
        assert_eq!(config.control_plane_trust, None);
        assert_eq!(
            config.effective_control_plane_trust(),
            ControlPlaneTrust::PublicRoots
        );
    }

    #[test]
    fn control_plane_trust_round_trips_through_agent_json() {
        let (mut config, _dir) = config_with_cluster_ca(ControlPlaneTrust::ClusterCa);
        config.control_plane_legacy_cert_path =
            Some("/var/lib/temps/control-plane-legacy.pem".into());
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["control_plane_trust"], "cluster_ca");
        let back: AgentConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back.control_plane_trust, Some(ControlPlaneTrust::ClusterCa));
        assert_eq!(
            back.control_plane_legacy_cert_path,
            config.control_plane_legacy_cert_path
        );
    }

    #[test]
    fn cluster_ca_is_not_trusted_for_the_control_plane_unless_the_join_pinned_it() {
        // A directly joined node holds the cluster CA for its agent's mTLS.
        // Any enrolled worker can get a leaf from that CA, so it must not
        // also vouch for the control plane.
        let (config, _dir) = config_with_cluster_ca(ControlPlaneTrust::PublicRoots);
        assert!(control_plane_ca(&config).is_none());
    }

    #[test]
    fn a_pinned_node_trusts_the_cluster_ca_for_the_control_plane() {
        let (config, _dir) = config_with_cluster_ca(ControlPlaneTrust::ClusterCa);
        assert!(control_plane_ca(&config).is_some());
        assert!(control_plane_client_builder(&config).build().is_ok());
    }

    /// An HTTPS server on 127.0.0.1 presenting a leaf the cluster CA in
    /// `ca` signed for `sans`, answering every request with 200.
    async fn https_server(ca: &temps_core::node_pki::ClusterCa, sans: &[String]) -> String {
        https_server_with_leaf(ca, sans).await.0
    }

    async fn https_server_with_leaf(
        ca: &temps_core::node_pki::ClusterCa,
        sans: &[String],
    ) -> (String, String) {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let csr = temps_core::node_pki::generate_node_keypair_csr("leaf", sans).unwrap();
        let leaf =
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, sans)
                .unwrap();
        let chain: Vec<CertificateDer<'static>> = [leaf.cert_pem.as_str(), &ca.cert_pem]
            .iter()
            .flat_map(|pem| rustls_pemfile::certs(&mut pem.as_bytes()).collect::<Vec<_>>())
            .collect::<Result<_, _>>()
            .unwrap();
        let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut csr.key_pem.as_bytes())
            .unwrap()
            .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(
            temps_core::tls_provider::crypto_provider(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut request = [0u8; 4096];
                    let _ = tls.read(&mut request).await;
                    let body = r#"{"generation":0,"full_snapshot":false,"records":[]}"#;
                    let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                    let _ = tls.write_all(response.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        (format!("https://{address}"), leaf.cert_pem)
    }

    /// The control plane is reached at an address (its mesh address), but a
    /// pinned node verifies it by the reserved name: a worker leaf the same
    /// CA signed for that address -- e.g. one registered with it before the
    /// mesh existed -- cannot stand in for the control plane.
    #[tokio::test]
    async fn a_pinned_node_verifies_the_control_plane_by_its_reserved_name() {
        let (mut config, _dir) = config_with_cluster_ca(ControlPlaneTrust::ClusterCa);
        let ca_pem = std::fs::read(config.cluster_ca_path.as_ref().unwrap()).unwrap();
        // The same CA, with its key, to sign the server leaves.
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        std::fs::write(config.cluster_ca_path.as_ref().unwrap(), &ca.cert_pem).unwrap();
        assert_ne!(ca_pem, ca.cert_pem.as_bytes());
        let address: std::net::IpAddr = "127.0.0.1".parse().unwrap();

        let control_plane = https_server(
            &ca,
            &temps_core::node_pki::control_plane_node_api_sans(address),
        )
        .await;
        config.control_plane_url = control_plane.clone();
        let client = control_plane_client_builder(&config).build().unwrap();
        let response = client
            .get(format!("{control_plane}/api/internal/nodes/1/heartbeat"))
            .send()
            .await
            .expect("the control plane's leaf verifies by the reserved name");
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let impostor = https_server(&ca, &["127.0.0.1".to_string(), "worker-7".to_string()]).await;
        let client = control_plane_client_builder(&config).build().unwrap();
        let error = client
            .get(format!("{impostor}/api/internal/nodes/1/heartbeat"))
            .send()
            .await
            .expect_err("a worker leaf for the control plane's address is refused");
        assert!(error.is_connect(), "{error:?}");
    }

    #[tokio::test]
    async fn a_worker_first_upgrade_uses_only_the_independently_provisioned_legacy_leaf() {
        let (mut config, dir) = config_with_cluster_ca(ControlPlaneTrust::ClusterCa);
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        std::fs::write(config.cluster_ca_path.as_ref().unwrap(), &ca.cert_pem).unwrap();
        let (legacy_url, legacy_leaf) = https_server_with_leaf(&ca, &["127.0.0.1".into()]).await;
        let pin_path = dir.path().join("control-plane-legacy.pem");
        std::fs::write(&pin_path, legacy_leaf).unwrap();
        config.control_plane_legacy_cert_path = Some(pin_path);
        config.control_plane_url = legacy_url.clone();
        let client = control_plane_client_builder(&config).build().unwrap();
        assert!(client
            .get(&legacy_url)
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        let mut dns = temps_node_dns::ResolverConfig::new(
            1,
            "token".into(),
            legacy_url.clone(),
            "127.0.0.1".parse().unwrap(),
            dir.path().join("dns"),
        );
        crate::network_sync::apply_dns_control_plane_trust(&config, &mut dns).await;
        let sync = temps_node_dns::SyncClient::new(
            dns,
            std::sync::Arc::new(temps_node_dns::ZoneStore::new(dir.path().join("zone.json"))),
            std::sync::Arc::new(tokio::sync::Notify::new()),
            std::sync::Arc::new(std::sync::RwLock::new(temps_node_dns::SyncStatus::default())),
        )
        .unwrap();
        sync.tick_once().await.unwrap();
        let worker_url = https_server(&ca, &["127.0.0.1".into()]).await;
        assert!(client.get(worker_url).send().await.is_err());
        let new_url = https_server(
            &ca,
            &temps_core::node_pki::control_plane_node_api_sans("127.0.0.1".parse().unwrap()),
        )
        .await;
        assert!(client
            .get(new_url)
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
    }

    #[tokio::test]
    async fn unusable_legacy_pins_keep_cluster_trust_for_http_and_dns() {
        let (mut config, dir) = config_with_cluster_ca(ControlPlaneTrust::ClusterCa);
        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        std::fs::write(config.cluster_ca_path.as_ref().unwrap(), &ca.cert_pem).unwrap();
        let url = https_server(
            &ca,
            &temps_core::node_pki::control_plane_node_api_sans("127.0.0.1".parse().unwrap()),
        )
        .await;
        config.control_plane_url = url.clone();
        let pin_path = dir.path().join("missing-legacy.pem");
        config.control_plane_legacy_cert_path = Some(pin_path.clone());
        for malformed in [false, true] {
            if malformed {
                std::fs::write(&pin_path, "not a certificate").unwrap();
            }
            let trust = control_plane_ca(&config).unwrap();
            assert!(trust.tls.is_some());
            assert!(control_plane_client_builder(&config)
                .build()
                .unwrap()
                .get(&url)
                .send()
                .await
                .unwrap()
                .status()
                .is_success());
            let mut dns = temps_node_dns::ResolverConfig::new(
                1,
                "token".into(),
                url.clone(),
                "127.0.0.1".parse().unwrap(),
                dir.path().join("dns"),
            );
            crate::network_sync::apply_dns_control_plane_trust(&config, &mut dns).await;
            let sync = temps_node_dns::SyncClient::new(
                dns,
                std::sync::Arc::new(temps_node_dns::ZoneStore::new(dir.path().join("zone.json"))),
                std::sync::Arc::new(tokio::sync::Notify::new()),
                std::sync::Arc::new(std::sync::RwLock::new(temps_node_dns::SyncStatus::default())),
            )
            .unwrap();
            sync.tick_once().await.unwrap();
        }
        // An unreadable CA also stays fail-closed instead of choosing public roots.
        config.cluster_ca_path = Some(dir.path().join("missing-ca.pem"));
        assert!(control_plane_ca(&config).unwrap().tls.is_none());
        assert!(control_plane_client_builder(&config)
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .is_err());
    }

    #[test]
    fn a_pinned_node_without_a_cluster_ca_path_refuses_all_roots() {
        let mut config = config_with_dns_data_dir("/var/lib/temps/dns");
        config.control_plane_trust = Some(ControlPlaneTrust::ClusterCa);
        assert!(control_plane_ca(&config).unwrap().tls.is_none());
    }

    /// A builder that already carries a TLS configuration, as one from
    /// `temps_core::http_client` does, trusts nothing once the cluster CA is
    /// unusable: its own roots are not kept.
    #[tokio::test]
    async fn an_unusable_cluster_ca_refuses_a_builder_that_has_its_own_roots() {
        use std::io::{Read, Write};

        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let certificate = certified.cert.der().clone();
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
        let provider = temps_core::tls_provider::crypto_provider();
        let server_config = std::sync::Arc::new(
            rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certificate.clone()], key)
                .unwrap(),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (socket, _) = listener.accept().unwrap();
                let connection = rustls::ServerConnection::new(server_config.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                // Drives the handshake; fails when the client refuses it.
                if stream.read(&mut [0u8; 1024]).is_ok() {
                    let _ =
                        stream.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n");
                    let _ = stream.flush();
                }
            }
        });
        // A builder whose own roots include the server's certificate.
        let trusting_builder = || {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(certificate.clone()).unwrap();
            let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls.alpn_protocols = vec![b"http/1.1".to_vec()];
            reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(10))
                .use_preconfigured_tls(tls)
        };
        let url = format!("https://localhost:{port}/");

        let trusted = with_control_plane_trust(trusting_builder(), None)
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();
        assert_eq!(trusted.status(), reqwest::StatusCode::NO_CONTENT);

        let error =
            with_control_plane_trust(trusting_builder(), Some(ControlPlaneCa { tls: None }))
                .build()
                .unwrap()
                .get(&url)
                .send()
                .await
                .unwrap_err();
        assert!(format!("{error:?}").contains("UnknownIssuer"), "{error:?}");
        server.join().unwrap();
    }

    #[test]
    fn a_node_paired_before_the_field_existed_keeps_trusting_the_cluster_ca() {
        // `temps join --pair` wrote the control plane's mesh URL, a WireGuard
        // endpoint and the cluster CA, but no `control_plane_trust`.
        let (mut config, _dir) = config_with_cluster_ca(ControlPlaneTrust::ClusterCa);
        config.control_plane_trust = None;
        config.control_plane_url = "https://10.201.0.1:51820".to_string();
        config.wg_endpoint = Some("203.0.113.7:51820".to_string());
        assert_eq!(
            config.effective_control_plane_trust(),
            ControlPlaneTrust::ClusterCa
        );
        assert!(control_plane_ca(&config).is_some());
    }

    #[test]
    fn a_legacy_direct_join_keeps_public_roots() {
        // Holds the cluster CA for its agent's mTLS, but joined a public URL.
        let (mut config, _dir) = config_with_cluster_ca(ControlPlaneTrust::PublicRoots);
        config.control_plane_trust = None;
        config.control_plane_url = "https://temps.example.com".to_string();
        assert_eq!(
            config.effective_control_plane_trust(),
            ControlPlaneTrust::PublicRoots
        );
        // A WireGuard endpoint alone (e.g. set with `--wg-endpoint`) does not
        // make a public URL a mesh one.
        config.wg_endpoint = Some("203.0.113.7:51820".to_string());
        assert_eq!(
            config.effective_control_plane_trust(),
            ControlPlaneTrust::PublicRoots
        );
        assert!(control_plane_ca(&config).is_none());
    }
}
