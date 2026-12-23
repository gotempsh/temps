// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The worker's edge outside the agent process (ADR-123).
//!
//! `temps agent edge` runs only the edge ([`temps_node_agent::edge`]): what
//! a Mac worker's edge container runs in the Docker app's VM. On the Mac,
//! [`supervise_mac_edge`] keeps that container running from the Linux build
//! of the agent's own version, with the node's credentials.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use temps_node_agent::mac_worker::edge::{
    EdgeAction, EdgeBinary, EdgeFile, EdgeSpec, EDGE_DATA_DIR,
};
use temps_node_agent::mac_worker::MacWorker;
use temps_node_agent::AgentConfig;
use tokio::sync::Notify;

/// Run only the edge, reading `agent.json` from the data directory
/// (`TEMPS_DATA_DIR`). Public ingress is not bound: this is what a Mac
/// worker's edge container runs, where the VM has no address the LAN or the
/// internet reaches.
///
/// The tunnel origins listen on `127.0.0.1`, the address the control plane's
/// tunnel configuration sends connectors to.
#[derive(clap::Args)]
pub struct AgentEdgeCommand {
    /// Who the tunnel origins accept connections from: any loopback peer,
    /// or only processes this process's `/proc` lists (its PID namespace).
    /// A Mac worker's edge container uses `edge-processes`: the Docker app
    /// forwards the VM's loopback to the Mac, and so to workloads.
    #[arg(long, value_enum, default_value_t = OriginPeersArg::Loopback)]
    pub origin_peers: OriginPeersArg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OriginPeersArg {
    Loopback,
    EdgeProcesses,
}

impl From<OriginPeersArg> for temps_node_agent::internal_proxy::OriginPeers {
    fn from(value: OriginPeersArg) -> Self {
        match value {
            OriginPeersArg::Loopback => Self::Loopback,
            OriginPeersArg::EdgeProcesses => Self::EdgeProcesses,
        }
    }
}

impl AgentEdgeCommand {
    pub fn execute(&self) -> anyhow::Result<()> {
        if self.origin_peers == OriginPeersArg::EdgeProcesses && !cfg!(target_os = "linux") {
            anyhow::bail!(
                "--origin-peers edge-processes identifies peers through Linux's /proc; this \
                 is not Linux"
            );
        }
        let data_dir = super::agent::agent_data_dir();
        let config_path = data_dir.join("agent.json");
        let text = std::fs::read_to_string(&config_path).map_err(|error| {
            anyhow::anyhow!(
                "cannot read the edge's configuration {}: {error}",
                config_path.display()
            )
        })?;
        let config: AgentConfig = serde_json::from_str(&text).map_err(|error| {
            anyhow::anyhow!(
                "the edge's configuration {} is not an agent configuration: {error}",
                config_path.display()
            )
        })?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let origin = temps_node_agent::connectors::OriginListen {
            ip: Ipv4Addr::LOCALHOST,
            peers: self.origin_peers.into(),
        };
        runtime.block_on(async move {
            tracing::info!(
                node_id = config.node_id,
                origin_ip = %origin.ip,
                origin_peers = ?origin.peers,
                data_dir = %data_dir.display(),
                "starting the edge"
            );
            let shutdown = Arc::new(Notify::new());
            let edge = temps_node_agent::edge::start(
                &config,
                temps_node_agent::edge::EdgeOptions {
                    data_dir,
                    origin,
                    public_ingress: temps_node_agent::edge::PublicIngress::ModeOnly,
                },
                shutdown.clone(),
            );
            wait_for_stop_signal().await;
            tracing::info!("stopping the edge");
            shutdown.notify_waiters();
            // Each connector finishes the requests it carries, within its
            // stop grace, before the process exits.
            if tokio::time::timeout(STOP_DEADLINE, edge.connectors.stop_all())
                .await
                .is_err()
            {
                tracing::warn!(
                    deadline_secs = STOP_DEADLINE.as_secs(),
                    "the ingress connectors did not stop in time; exiting anyway"
                );
            }
            Ok(())
        })
    }
}

async fn wait_for_stop_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = interrupt => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot listen for SIGTERM; stopping on Ctrl-C only");
                let _ = interrupt.await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
}

/// How long the edge waits for its connectors to stop: their 35-second stop
/// grace and a margin. The container's stop timeout is longer
/// (`mac_worker::edge::EDGE_STOP_TIMEOUT`).
const STOP_DEADLINE: Duration = Duration::from_secs(38);

/// How often the edge container is checked once it runs.
const CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// How long to wait before trying again to get the Linux binary.
const BINARY_RETRY: Duration = Duration::from_secs(600);

/// Keep the edge container running in the Docker app's VM, matching this
/// agent's version and credentials, until `shutdown`. Never returns an
/// error: what stops the edge is logged with what to do, and retried.
pub async fn supervise_mac_edge(
    worker: MacWorker,
    config: AgentConfig,
    ingress_pinned: bool,
    data_dir: PathBuf,
    shutdown: Arc<Notify>,
) {
    let mut binary: Option<KnownBinary> = None;
    let mut last: Option<Result<EdgeAction, String>> = None;
    let mut cleaned_macos_connectors = false;
    loop {
        let delay = match pass(&worker, &config, ingress_pinned, &data_dir, &mut binary).await {
            Ok(action) => {
                if action != EdgeAction::AlreadyRunning || !matches!(last, Some(Ok(_))) {
                    tracing::info!(
                        ?action,
                        "the edge runs in the Docker app's VM; tunnels on this worker are served there"
                    );
                }
                if !cleaned_macos_connectors {
                    cleaned_macos_connectors = remove_macos_connector_state(&data_dir);
                }
                last = Some(Ok(action));
                CHECK_INTERVAL
            }
            Err(PassError::Binary(reason)) => {
                tracing::warn!(
                    %reason,
                    retry_in_secs = BINARY_RETRY.as_secs(),
                    "the edge cannot start: no Linux build of this agent; tunnels placed on this \
                     worker are down until it can. A build that is not a release needs \
                     `temps agent --edge-binary <path to a Linux temps build>`"
                );
                last = Some(Err(reason));
                BINARY_RETRY
            }
            Err(PassError::Container(reason)) => {
                if last.as_ref().and_then(|r| r.as_ref().err()) != Some(&reason) {
                    tracing::warn!(
                        %reason,
                        hint = %worker.docker_app.start_hint(worker.colima_profile.as_deref()),
                        "the edge container is not running; is the Docker app running?"
                    );
                }
                last = Some(Err(reason));
                CHECK_INTERVAL
            }
        };
        tokio::select! {
            _ = shutdown.notified() => return,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

enum PassError {
    Binary(String),
    Container(String),
}

/// The edge binary last hashed, and what its file looked like then.
struct KnownBinary {
    binary: EdgeBinary,
    stamp: Option<FileStamp>,
}

/// A file's size and modification time: when either changes, the file is
/// hashed again (a `--edge-binary` rebuilt in place).
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// Whether `known` still describes the file at `path`.
fn still_current(known: &KnownBinary, path: &Path) -> bool {
    known.binary.path == path && known.stamp.is_some() && known.stamp == FileStamp::of(path)
}

async fn pass(
    worker: &MacWorker,
    config: &AgentConfig,
    ingress_pinned: bool,
    data_dir: &Path,
    binary: &mut Option<KnownBinary>,
) -> Result<EdgeAction, PassError> {
    let path = edge_binary_path(worker, data_dir)
        .await
        .map_err(|error| PassError::Binary(error.to_string()))?;
    let hashed = match binary.take() {
        Some(known) if still_current(&known, &path) => known,
        _ => {
            let hashing = path.clone();
            let stamp = FileStamp::of(&path);
            let binary = tokio::task::spawn_blocking(move || EdgeBinary::hash(&hashing))
                .await
                .map_err(|error| PassError::Binary(error.to_string()))?
                .map_err(|error| PassError::Binary(error.to_string()))?;
            KnownBinary { binary, stamp }
        }
    };
    let spec_binary = hashed.binary.clone();
    *binary = Some(hashed);

    let current = edge_config(config, ingress_pinned, &data_dir.join("agent.json"));
    let files = edge_files(&current, data_dir).map_err(PassError::Container)?;
    let spec = EdgeSpec {
        binary: spec_binary,
        files,
    };
    let endpoint = worker.endpoint();
    let build_dir = data_dir.join("mac-edge").join("build");
    tokio::task::spawn_blocking(move || {
        temps_node_agent::mac_worker::edge::ensure_edge(&endpoint, &spec, &build_dir)
    })
    .await
    .map_err(|error| PassError::Container(error.to_string()))?
    .map_err(|error| PassError::Container(error.to_string()))
}

/// The configuration the edge gets: the agent's, with the ingress mode saved
/// in agent.json, which `temps agent ingress` changes under a running agent.
/// A mode pinned with `--public-ingress-address` stays as the agent resolved
/// it.
fn edge_config(config: &AgentConfig, ingress_pinned: bool, saved_path: &Path) -> AgentConfig {
    let mut current = config.clone();
    if !ingress_pinned {
        if let Some(saved) = read_saved_config(saved_path) {
            current.ingress = saved.ingress;
        }
    }
    current
}

fn read_saved_config(path: &Path) -> Option<AgentConfig> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// The connectors this agent ran on macOS before the edge moved into the VM
/// kept their specs (with their secrets) here. The edge has its own copy in
/// its volume, so remove this one once the edge runs.
///
/// Whether it is gone: a failure is retried on the next pass, so secrets do
/// not stay on the Mac once what kept them is fixed.
fn remove_macos_connector_state(data_dir: &Path) -> bool {
    let dir = data_dir.join("connectors");
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {
            tracing::info!(
                path = %dir.display(),
                "removed the ingress connector state this agent kept on macOS; the edge in the \
                 Docker app's VM runs the connectors now"
            );
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(
                path = %dir.display(),
                %error,
                "could not remove the ingress connector state this agent kept on macOS; \
                 retrying on the next check"
            );
            false
        }
    }
}

/// File names in the edge's data directory.
const EDGE_CONFIG: &str = "agent.json";
const EDGE_CLUSTER_CA: &str = "cluster-ca.pem";
const EDGE_LEGACY_PIN: &str = "control-plane-legacy.pem";

/// The files the edge reads: its own `agent.json`, pointing at copies of the
/// trust material in its data directory, and those copies. It does not get
/// the agent's TLS server identity: the edge serves no agent API.
pub fn edge_files(config: &AgentConfig, data_dir: &Path) -> Result<Vec<EdgeFile>, String> {
    let in_edge = |name: &str| PathBuf::from(EDGE_DATA_DIR).join(name);
    let read = |path: &Path, what: &str| {
        std::fs::read(path).map_err(|error| {
            format!(
                "cannot read the {what} {} for the edge: {error}",
                path.display()
            )
        })
    };
    let mut files = Vec::new();
    let mut edge = config.clone();
    edge.tls_cert_path = None;
    edge.tls_key_path = None;
    edge.require_mtls = false;
    edge.dns_data_dir = in_edge("dns");
    edge.mesh_key_dir = in_edge("mesh");
    if let Some(path) = &config.cluster_ca_path {
        files.push(EdgeFile {
            name: EDGE_CLUSTER_CA,
            contents: read(path, "cluster CA")?,
        });
        edge.cluster_ca_path = Some(in_edge(EDGE_CLUSTER_CA));
    }
    // An unreadable pin is left out, as `control_plane_ca` does for the
    // agent: the edge still verifies the control plane against the cluster
    // CA.
    edge.control_plane_legacy_cert_path = None;
    if let Some(path) = &config.control_plane_legacy_cert_path {
        match read(path, "control-plane certificate pin") {
            Ok(contents) => {
                files.push(EdgeFile {
                    name: EDGE_LEGACY_PIN,
                    contents,
                });
                edge.control_plane_legacy_cert_path = Some(in_edge(EDGE_LEGACY_PIN));
            }
            Err(reason) => tracing::warn!(
                %reason,
                "the edge gets no control-plane certificate pin; it verifies the control plane \
                 against the cluster CA"
            ),
        }
    }
    // A worker enrolled without a key has the one the ingress manager
    // provisioned in a file; the edge reads it from its configuration.
    if edge.public_ingress_private_key.is_none() {
        if let Ok(key) = std::fs::read_to_string(data_dir.join("public-ingress.key")) {
            let key = key.trim();
            if !key.is_empty() {
                edge.public_ingress_private_key = Some(key.to_string());
            }
        }
    }
    let contents = serde_json::to_vec_pretty(&edge)
        .map_err(|error| format!("cannot write the edge's configuration: {error}"))?;
    files.insert(
        0,
        EdgeFile {
            name: EDGE_CONFIG,
            contents,
        },
    );
    Ok(files)
}

/// The release asset with the Linux build for the VM's architecture.
pub fn linux_target(vm_architecture: &str) -> Option<&'static str> {
    match vm_architecture {
        "aarch64" | "arm64" => Some("linux-arm64"),
        "x86_64" | "amd64" => Some("linux-amd64"),
        _ => None,
    }
}

/// The Linux `temps` the edge runs: the saved `--edge-binary`, else the
/// release of this agent's version, downloaded once and verified like
/// `temps upgrade` (checksum and Sigstore signature).
async fn edge_binary_path(worker: &MacWorker, data_dir: &Path) -> anyhow::Result<PathBuf> {
    if let Some(path) = &worker.edge_binary {
        if !path.is_file() {
            anyhow::bail!(
                "the edge binary {} saved with --edge-binary does not exist",
                path.display()
            );
        }
        return Ok(path.clone());
    }
    let target = linux_target(&worker.vm_architecture).ok_or_else(|| {
        anyhow::anyhow!(
            "the Docker app's VM runs {}, for which Temps publishes no Linux build",
            worker.vm_architecture
        )
    })?;
    let tag = super::upgrade::current_version_tag();
    let cached = data_dir
        .join("mac-edge")
        .join("bin")
        .join(format!("{tag}-{target}"))
        .join("temps");
    if cached.is_file() {
        return Ok(cached);
    }
    download_release_binary(&tag, target, &cached).await?;
    Ok(cached)
}

async fn download_release_binary(tag: &str, target: &str, dest: &Path) -> anyhow::Result<()> {
    use super::upgrade::{
        create_upgrade_temp_file, download_asset_to_file, ensure_signature_published,
        extract_binary_from_tarball_file, fetch_expected_checksum, fetch_specific_release,
        seal_staged_binary, verify_computed_checksum, verify_release_asset, ReleaseTrustSource,
    };
    let release = fetch_specific_release(tag).await.map_err(|error| {
        anyhow::anyhow!("this agent's version {tag} has no release to fetch the edge from: {error}")
    })?;
    let tarball = format!("temps-{target}.tar.gz");
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == tarball)
        .ok_or_else(|| anyhow::anyhow!("release {tag} has no {tarball}"))?;
    ensure_signature_published(&release, &tarball, false)?;
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", dest.display()))?;
    std::fs::create_dir_all(parent)?;
    tracing::info!(release = %tag, asset = %tarball, "downloading the Linux build the edge runs");
    let mut download = create_upgrade_temp_file(parent, ".edge-dl.")?;
    let download_path = download.path().to_path_buf();
    let computed = download_asset_to_file(
        &asset.browser_download_url,
        download.as_file_mut(),
        &download_path,
    )
    .await?;
    let checksum = fetch_expected_checksum(&release, &tarball).await?;
    verify_computed_checksum(&computed, &checksum)?;
    let signature = verify_release_asset(
        &ReleaseTrustSource::PublicGood,
        &release,
        &tarball,
        &computed,
        false,
    )
    .await?;
    tracing::info!(release = %tag, signature = %signature.summary(), "verified the edge's Linux build");
    let mut staged = create_upgrade_temp_file(parent, ".edge-bin.")?;
    let staged_path = staged.path().to_path_buf();
    extract_binary_from_tarball_file(
        download.as_file_mut(),
        &download_path,
        staged.as_file_mut(),
        &staged_path,
    )?;
    let sealed = seal_staged_binary(staged)?;
    sealed
        .persist(dest)
        .map_err(|error| anyhow::anyhow!("cannot keep {}: {error}", dest.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path) -> AgentConfig {
        let ca = dir.join("ca.pem");
        std::fs::write(&ca, b"CA").unwrap();
        let mut config: AgentConfig = serde_json::from_value(serde_json::json!({
            "listen_address": "127.0.0.1:3100",
            "token": "node-token",
            "node_name": "worker",
            "control_plane_url": "https://127.0.0.1:3190",
            "node_id": 4,
        }))
        .unwrap();
        config.cluster_ca_path = Some(ca);
        config.tls_cert_path = Some(dir.join("node.crt"));
        config.tls_key_path = Some(dir.join("node.key"));
        config.require_mtls = true;
        config
    }

    fn edge_config(files: &[EdgeFile]) -> AgentConfig {
        let file = files.iter().find(|f| f.name == EDGE_CONFIG).unwrap();
        serde_json::from_slice(&file.contents).unwrap()
    }

    #[test]
    fn the_edge_gets_the_trust_material_but_not_the_agents_server_identity() {
        let dir = tempfile::tempdir().unwrap();
        let files = edge_files(&config(dir.path()), dir.path()).unwrap();
        let edge = edge_config(&files);
        assert_eq!(edge.node_id, 4);
        assert_eq!(edge.token, "node-token");
        assert_eq!(edge.control_plane_url, "https://127.0.0.1:3190");
        assert_eq!(
            edge.cluster_ca_path,
            Some(PathBuf::from("/var/lib/temps/cluster-ca.pem"))
        );
        assert!(edge.tls_cert_path.is_none());
        assert!(edge.tls_key_path.is_none());
        assert!(!edge.require_mtls);
        let ca = files.iter().find(|f| f.name == EDGE_CLUSTER_CA).unwrap();
        assert_eq!(ca.contents, b"CA");
        assert!(files.iter().all(|f| !f.name.contains("key")));
    }

    #[test]
    fn a_provisioned_ingress_key_reaches_the_edges_configuration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("public-ingress.key"), "c2VhbGVk\n").unwrap();
        let files = edge_files(&config(dir.path()), dir.path()).unwrap();
        assert_eq!(
            edge_config(&files).public_ingress_private_key.as_deref(),
            Some("c2VhbGVk")
        );
    }

    #[test]
    fn a_missing_cluster_ca_is_reported_with_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path());
        config.cluster_ca_path = Some(dir.path().join("gone.pem"));
        let error = edge_files(&config, dir.path()).unwrap_err();
        assert!(error.contains("gone.pem"), "{error}");
    }

    #[test]
    fn the_vm_architecture_picks_the_release_asset() {
        assert_eq!(linux_target("aarch64"), Some("linux-arm64"));
        assert_eq!(linux_target("x86_64"), Some("linux-amd64"));
        assert_eq!(linux_target("riscv64"), None);
    }

    #[test]
    fn an_unreadable_legacy_pin_is_left_out_and_the_cluster_ca_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path());
        config.control_plane_legacy_cert_path = Some(dir.path().join("gone-pin.pem"));
        let files = edge_files(&config, dir.path()).unwrap();
        let edge = edge_config(&files);
        assert!(edge.control_plane_legacy_cert_path.is_none());
        assert!(files.iter().all(|f| f.name != EDGE_LEGACY_PIN));
        assert_eq!(
            edge.cluster_ca_path,
            Some(PathBuf::from("/var/lib/temps/cluster-ca.pem"))
        );
    }

    #[test]
    fn a_readable_legacy_pin_is_copied_into_the_edge() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path());
        let pin = dir.path().join("pin.pem");
        std::fs::write(&pin, b"PIN").unwrap();
        config.control_plane_legacy_cert_path = Some(pin);
        let files = edge_files(&config, dir.path()).unwrap();
        assert_eq!(
            edge_config(&files).control_plane_legacy_cert_path,
            Some(PathBuf::from("/var/lib/temps/control-plane-legacy.pem"))
        );
        let copied = files.iter().find(|f| f.name == EDGE_LEGACY_PIN).unwrap();
        assert_eq!(copied.contents, b"PIN");
    }

    fn with_ingress(dir: &Path, mode: &str) -> AgentConfig {
        let mut config = config(dir);
        config.ingress = serde_json::from_value(serde_json::json!({ "mode": mode })).unwrap();
        config
    }

    #[test]
    fn a_saved_ingress_mode_reaches_the_edge_unless_the_run_pinned_one() {
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("agent.json");
        std::fs::write(
            &saved,
            serde_json::to_vec(&with_ingress(dir.path(), "delegated")).unwrap(),
        )
        .unwrap();
        let running = with_ingress(dir.path(), "fixed");

        let followed = super::edge_config(&running, false, &saved);
        assert_eq!(
            followed.ingress,
            with_ingress(dir.path(), "delegated").ingress
        );
        let pinned = super::edge_config(&running, true, &saved);
        assert_eq!(pinned.ingress, running.ingress);
    }

    #[test]
    fn a_binary_rebuilt_in_place_is_hashed_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temps");
        std::fs::write(&path, b"first build").unwrap();
        let known = KnownBinary {
            binary: EdgeBinary::hash(&path).unwrap(),
            stamp: FileStamp::of(&path),
        };
        assert!(still_current(&known, &path));
        std::fs::write(&path, b"a longer second build").unwrap();
        assert!(!still_current(&known, &path));
        assert!(!still_current(&known, &dir.path().join("other")));
    }

    #[test]
    fn connector_state_left_on_macos_is_removed_and_a_missing_one_is_done() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("connectors").join("7")).unwrap();
        assert!(remove_macos_connector_state(dir.path()));
        assert!(!dir.path().join("connectors").exists());
        assert!(remove_macos_connector_state(dir.path()));
    }
}
