// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The worker's network policy enforcer (network access plan, §4.15).
//!
//! The same [`NodeEnforcer`] node 0 runs, fed from the control plane
//! instead of the database: every pass posts a [`NodePolicyReport`] to
//! `/api/internal/nodes/{id}/network-policy` with the node token and gets
//! the node's mode and snapshot back. The report tells the control plane
//! which datapath this node enforces with, which is what allows an
//! operator to move the node out of `off`, and which workloads it
//! observed on its previous pass (in every mode), which is how every other
//! node learns their addresses. In `off` the pass only observes the
//! local workloads and publishes the egress-proxy table: no rule applied,
//! no program loaded. The digest of the snapshot it holds rides along, so
//! a pass in which nothing changed brings back no snapshot.
//!
//! A failed fetch never opens or closes anything: the kernel keeps what the
//! last pass applied. With nftables the pass goes on over that same policy,
//! so a workload that restarts meanwhile keeps its network and its rules; a
//! container the policy says nothing about waits for the control plane.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use bollard::Docker;
use temps_workload_netpol::{
    available_datapath, choose_executor, choose_port_resolver, spawn_container_wake,
    DatapathConfig, DockerInstanceSource, EgressRecordingCapability, EgressTable, EnforcerError,
    IdentityMap, NodeEnforcer, NodeMode, NodePolicy, NodePolicyReport, PassOutcome, PolicySnapshot,
    PolicySource, TableName, POLICY_PROTOCOL,
};
use tracing::{info, warn};

use crate::netpol_guard::BootGuard;

/// Whether this host has a boot guard: on Linux a systemd unit loads it
/// before Docker. A Mac worker (ADR 090) has no such unit and no `nft` on the
/// Mac itself, so its agent neither writes nor lifts one.
fn boot_guard_supported() -> bool {
    cfg!(target_os = "linux")
}

/// File name, in the agent data directory, of the last policy the control
/// plane sent.
pub const POLICY_CACHE_FILE: &str = "netpol-last-policy.json";

/// How often the worker re-reads its mode and policy.
pub const PASS_INTERVAL: Duration = Duration::from_secs(15);

/// Reads this node's mode and snapshot from the control plane. `mode`
/// fetches both, `snapshot` returns what that fetch brought, so a pass is
/// one request. The request carries what `observed` recorded on the
/// previous pass, so the control plane's view of this node trails it by
/// one pass.
pub struct AgentPolicySource {
    http: reqwest::Client,
    url: String,
    node: String,
    token: String,
    backend: &'static str,
    last: Mutex<Option<PolicySnapshot>>,
    /// The control plane's digest of `last`, sent back so an unchanged
    /// pass costs no snapshot.
    last_digest: Mutex<Option<String>>,
    /// The mode of the last answer, so an answer that changes neither the
    /// snapshot nor the mode is taken without copying or re-encoding the
    /// held snapshot.
    last_mode: Mutex<Option<NodeMode>>,
    /// The revision of the policy the current pass applies, and the one the
    /// previous pass put in force. The second is reported once and only when
    /// that pass succeeded in `enforce`, so a pass that fails (or a node
    /// that stops enforcing) takes the confirmation back.
    fetched_revision: Mutex<Option<i64>>,
    applied_revision: Mutex<Option<i64>>,
    /// Whether a policy in `last` records, worked out once when `last`
    /// changes, so an idle `off` pass checks a flag, not every policy.
    last_records: std::sync::atomic::AtomicBool,
    /// Whether the cache holds the policy last taken: false after a write
    /// failed, so the next answer is cached again (whether or not it
    /// changed) until a write works.
    cache_current: std::sync::atomic::AtomicBool,
    observed: Mutex<IdentityMap>,
    /// The workloads the last pass found on the host's network, which no
    /// rule here filters.
    unenforceable: Mutex<std::collections::BTreeSet<temps_workload::WorkloadRef>>,
    /// Where the last policy received is kept, so an agent that boots while
    /// the control plane is unreachable enforces it instead of nothing.
    cache: Option<PathBuf>,
    /// The last policy written to `cache`, to skip identical writes.
    cached: Mutex<Option<String>>,
    guard: Option<BootGuard>,
    /// What this node says about recording outbound connections, on every
    /// report. See [`egress_recording_capability`].
    egress_recording: EgressRecordingCapability,
    /// This node's PostgreSQL HA primary endpoints, told each mode read
    /// whether the node enforces: the forwarder's host-side connections
    /// bypass the policy, so it closes while the node enforces, even if
    /// the control plane cannot be reached to say so.
    node_endpoint: Option<temps_network::primary_endpoint::NodeEndpointSlot>,
}

/// Whether this agent can record the outbound connections of sandboxes that
/// opt in. Records are taken by the per-node egress proxy, which this agent
/// does not serve yet: sandboxes still egress through their own sidecar
/// (ADR-055 phase 7 moves them onto the per-node proxy). So a Linux agent
/// reports [`RecordingUnavailable::ProxyNotServing`] and any other platform
/// [`RecordingUnavailable::UnsupportedPlatform`], and the control plane
/// refuses to turn recording on for its sandboxes, saying why. When the
/// agent serves the proxy with a recorder, this becomes `detect(true)`.
///
/// [`RecordingUnavailable::ProxyNotServing`]: temps_workload_netpol::RecordingUnavailable::ProxyNotServing
/// [`RecordingUnavailable::UnsupportedPlatform`]: temps_workload_netpol::RecordingUnavailable::UnsupportedPlatform
pub fn egress_recording_capability() -> EgressRecordingCapability {
    EgressRecordingCapability::detect(false)
}

impl AgentPolicySource {
    pub fn new(
        http: reqwest::Client,
        control_plane_url: &str,
        node_id: i32,
        token: String,
        backend: &'static str,
    ) -> Self {
        Self {
            http,
            url: policy_url(control_plane_url, node_id),
            node: format!("node-{node_id}"),
            token,
            backend,
            last: Mutex::new(None),
            last_digest: Mutex::new(None),
            last_mode: Mutex::new(None),
            fetched_revision: Mutex::new(None),
            applied_revision: Mutex::new(None),
            last_records: std::sync::atomic::AtomicBool::new(false),
            cache_current: std::sync::atomic::AtomicBool::new(true),
            observed: Mutex::new(IdentityMap::new()),
            unenforceable: Mutex::default(),
            cache: None,
            cached: Mutex::new(None),
            guard: None,
            egress_recording: egress_recording_capability(),
            node_endpoint: None,
        }
    }

    /// Tell `slot` whether this node enforces network policy after each
    /// mode read.
    pub fn with_node_endpoint(
        mut self,
        slot: temps_network::primary_endpoint::NodeEndpointSlot,
    ) -> Self {
        self.node_endpoint = Some(slot);
        self
    }

    /// Keep the last policy in `path`, and use it when the control plane
    /// cannot be reached before this process got its first answer.
    pub fn with_cache(mut self, path: PathBuf) -> Self {
        self.cache = Some(path);
        self
    }

    pub fn with_boot_guard(mut self, guard: BootGuard) -> Self {
        self.guard = Some(guard);
        self
    }

    fn store_cache(&self, policy: &NodePolicy) {
        let current = self.write_cache(policy);
        self.cache_current
            .store(current, std::sync::atomic::Ordering::Relaxed);
    }

    /// Writes `policy` to the cache; whether the cache holds it now.
    fn write_cache(&self, policy: &NodePolicy) -> bool {
        let Some(path) = &self.cache else { return true };
        let encoded = match serde_json::to_string(policy) {
            Ok(encoded) => encoded,
            Err(error) => {
                warn!(node = %self.node, %error, "could not encode the network policy for its cache");
                return false;
            }
        };
        let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        if cached.as_deref() == Some(encoded.as_str()) {
            return true;
        }
        match write_private(path, &encoded) {
            Ok(()) => {
                *cached = Some(encoded);
                true
            }
            Err(error) => {
                warn!(
                    node = %self.node,
                    path = %path.display(),
                    %error,
                    "could not cache the network policy; a reboot during a control plane outage \
                     would leave this node without it. Retried on the next answer"
                );
                false
            }
        }
    }

    /// The cached policy, only before this process received one: after
    /// that, a failed fetch keeps what the kernel holds, as before.
    fn cached_policy(&self) -> Option<NodePolicy> {
        if self
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return None;
        }
        let path = self.cache.as_ref()?;
        let data = std::fs::read_to_string(path).ok()?;
        match serde_json::from_str(&data) {
            Ok(policy) => Some(policy),
            Err(error) => {
                warn!(node = %self.node, path = %path.display(), %error, "ignoring an unreadable network policy cache");
                None
            }
        }
    }

    fn source_error(&self, reason: String) -> EnforcerError {
        EnforcerError::Source {
            node: self.node.clone(),
            reason,
        }
    }
}

/// How long a pass about to enforce waits for the node's PostgreSQL HA
/// primary endpoints to close.
const ENDPOINT_CLOSE_WAIT: Duration = Duration::from_secs(5);

/// The policy endpoint of `node_id` on the control plane.
pub fn policy_url(control_plane_url: &str, node_id: i32) -> String {
    format!(
        "{}/api/internal/nodes/{node_id}/network-policy",
        control_plane_url.trim_end_matches('/')
    )
}

impl AgentPolicySource {
    /// The node's mode from the control plane, or the cached policy's
    /// while it cannot be reached before the first answer.
    async fn read_mode(&self) -> Result<NodeMode, EnforcerError> {
        let held_snapshot = {
            let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            let digest = self.last_digest.lock().unwrap_or_else(|e| e.into_inner());
            last.as_ref().and(digest.clone())
        };
        let report = NodePolicyReport {
            backend: self.backend.to_string(),
            identities: self
                .observed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            egress_recording: Some(self.egress_recording.clone()),
            protocol: POLICY_PROTOCOL,
            held_snapshot,
            // Taken, not copied: if this pass fails, the next report has no
            // confirmation until a pass succeeds again.
            applied_revision: self
                .applied_revision
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
            unenforceable: self
                .unenforceable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        };
        let mut answer = self.fetch(&report).await;
        // Kept out of the held policy and its cache: it moves with changes
        // that leave this node's policy as it was, and a policy enforced
        // from the cache has no control plane to confirm it to.
        *self
            .fetched_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = answer
            .as_mut()
            .ok()
            .and_then(|policy| policy.revision.take());
        let policy = match answer {
            Ok(policy) if self.nothing_changed(&policy) => {
                // The held snapshot, its digest, the mode and the cache are
                // all current (a failed cache write is not: see
                // `nothing_changed`): an idle node's pass copies nothing.
                return Ok(policy.mode);
            }
            Ok(policy) => {
                let policy = self.resolve_unchanged(policy);
                self.store_cache(&policy);
                policy
            }
            Err(error) => match self.cached_policy() {
                Some(cached) => {
                    warn!(
                        node = %self.node,
                        %error,
                        mode = ?cached.mode,
                        "control plane unreachable before this agent's first policy; enforcing \
                         the last policy it sent until it answers"
                    );
                    cached
                }
                None => return Err(error),
            },
        };
        // Observations are reported in every mode: knowing its workloads
        // does not depend on whether the node filters.
        *self.last_digest.lock().unwrap_or_else(|e| e.into_inner()) = policy.snapshot_digest;
        *self.last_mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(policy.mode);
        let records = policy
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.egress.iter().any(|policy| policy.record));
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        *last = policy.snapshot;
        self.last_records
            .store(records, std::sync::atomic::Ordering::Relaxed);
        Ok(policy.mode)
    }
}

#[async_trait]
impl PolicySource for AgentPolicySource {
    async fn mode(&self) -> Result<NodeMode, EnforcerError> {
        let mode = self.read_mode().await;
        // Close the primary endpoints before the pass applies `enforce`, so
        // no forwarded connection outlives the rules' arrival. They reopen
        // only once a pass that leaves `enforce` succeeds (`applied`).
        if let (Some(slot), Ok(NodeMode::Enforce)) = (&self.node_endpoint, &mode) {
            slot.set_policy_enforced(true);
            if !slot.wait_closed(ENDPOINT_CLOSE_WAIT).await {
                warn!(
                    node = %self.node,
                    wait_secs = ENDPOINT_CLOSE_WAIT.as_secs(),
                    "PostgreSQL HA primary endpoints did not finish closing before enforcing \
                     network policy; enforcing anyway, since failing the pass would leave every \
                     workload on this node unfiltered, and the endpoints stay closed"
                );
            }
        }
        mode
    }

    async fn off_recording_snapshot(&self) -> Result<Option<PolicySnapshot>, EnforcerError> {
        // A flag worked out when the snapshot changed: an idle `off` pass
        // neither scans nor copies the snapshot.
        if !self.last_records.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(self.last.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    async fn off_snapshot(&self) -> Result<Option<PolicySnapshot>, EnforcerError> {
        Ok(self.last.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        last.clone().ok_or_else(|| {
            self.source_error(
                "the control plane sent a mode outside off without a snapshot".to_string(),
            )
        })
    }

    fn observed(&self, local: &IdentityMap) {
        *self.observed.lock().unwrap_or_else(|e| e.into_inner()) = local.clone();
    }

    fn unenforceable(&self, workloads: &std::collections::BTreeSet<temps_workload::WorkloadRef>) {
        *self.unenforceable.lock().unwrap_or_else(|e| e.into_inner()) = workloads.clone();
    }

    async fn applied(&self, outcome: &PassOutcome) {
        if let Some(guard) = &self.guard {
            guard.after_pass(outcome).await;
        }
        if let Some(slot) = &self.node_endpoint {
            slot.set_policy_enforced(outcome.enforces());
        }
        let fetched = *self
            .fetched_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *self
            .applied_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = fetched.filter(|_| outcome.enforces());
    }
}

impl AgentPolicySource {
    /// Whether `policy` says the held snapshot is current and the mode is
    /// the one last taken: then nothing held needs to change.
    fn nothing_changed(&self, policy: &NodePolicy) -> bool {
        policy.unchanged
            && self
                .cache_current
                .load(std::sync::atomic::Ordering::Relaxed)
            && self
                .last
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
            && *self.last_mode.lock().unwrap_or_else(|e| e.into_inner()) == Some(policy.mode)
    }

    /// An `unchanged` answer means "keep the snapshot you hold": it becomes
    /// that snapshot, so the cache and the pass see a complete policy.
    fn resolve_unchanged(&self, mut policy: NodePolicy) -> NodePolicy {
        if policy.unchanged {
            policy.snapshot = self.last.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if policy.snapshot.is_none() {
                // Cannot happen (the digest is only sent while a snapshot
                // is held); the next pass asks again with no digest.
                policy.snapshot_digest = None;
            }
            policy.unchanged = false;
        }
        policy
    }

    async fn fetch(&self, report: &NodePolicyReport) -> Result<NodePolicy, EnforcerError> {
        let response = self
            .http
            .post(&self.url)
            .json(report)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| self.source_error(format!("POST {}: {e}", self.url)))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(self.source_error(format!(
                "POST {} returned {status}: {}",
                self.url,
                body.chars().take(300).collect::<String>()
            )));
        }
        response
            .json()
            .await
            .map_err(|e| self.source_error(format!("decoding the policy from {}: {e}", self.url)))
    }
}

fn write_private(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let temporary = path.with_extension("json.tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(contents.as_bytes())?;
    }
    std::fs::rename(&temporary, path)
}

/// Starts this worker's enforcer on the local Docker daemon.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a separate handle the agent owns and the enforcer shares"
)]
pub fn spawn_worker_enforcer(
    http: reqwest::Client,
    control_plane_url: &str,
    node_id: i32,
    token: String,
    docker: Docker,
    dns: temps_node_dns::DnsPolicySlot,
    data_dir: &std::path::Path,
    node_endpoint: temps_network::primary_endpoint::NodeEndpointSlot,
) -> Result<tokio::task::JoinHandle<()>, EnforcerError> {
    let node = format!("node-{node_id}");
    let table = TableName::new(format!("temps_netpol_node{node_id}")).map_err(|source| {
        EnforcerError::Compile {
            node: node.clone(),
            source,
        }
    })?;
    // The agent always runs next to its daemon.
    let daemon_is_local = true;
    let config = DatapathConfig::default();
    let datapath = available_datapath(config.clone());
    let backend = if datapath.is_ok() { "ebpf" } else { "nftables" };
    let enforcer = NodeEnforcer::new(
        node.clone(),
        table,
        Arc::from(choose_executor(docker.clone(), daemon_is_local)),
        Arc::from(choose_port_resolver(docker.clone(), daemon_is_local)),
        Arc::new(DockerInstanceSource::new(node.clone(), docker.clone())),
        Arc::new({
            let source = AgentPolicySource::new(http, control_plane_url, node_id, token, backend)
                .with_cache(data_dir.join(POLICY_CACHE_FILE))
                .with_node_endpoint(node_endpoint);
            if boot_guard_supported() {
                source.with_boot_guard(BootGuard::new(data_dir, docker.clone()))
            } else {
                source
            }
        }),
        dns,
        Arc::new(ArcSwap::from_pointee(EgressTable::default())),
    )
    // Whatever the backend, a container start is a pass: with nftables a new
    // container is held until one identifies it.
    .with_workload_network(temps_core::NETWORK_NAME.as_str())
    .with_wake(spawn_container_wake(node.clone(), docker));
    let enforcer = match datapath {
        Ok(opener) => enforcer.with_datapath(opener, &config),
        Err(reason) => {
            info!(node = %node, %reason, "network policy backend: nftables");
            enforcer
        }
    };
    info!(
        node = %node,
        backend,
        interval_secs = PASS_INTERVAL.as_secs(),
        "worker network policy enforcer started (mode is read from the control plane every pass)"
    );
    Ok(tokio::spawn(enforcer.run(PASS_INTERVAL)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_linux_keeps_a_boot_guard() {
        assert_eq!(boot_guard_supported(), cfg!(target_os = "linux"));
        #[cfg(target_os = "macos")]
        assert!(
            !boot_guard_supported(),
            "a Mac worker has no boot-time loader"
        );
    }

    #[test]
    fn the_policy_url_never_doubles_slashes() {
        assert_eq!(
            policy_url("https://cp.example:8081/", 4),
            "https://cp.example:8081/api/internal/nodes/4/network-policy"
        );
        assert_eq!(
            policy_url("https://cp.example:8081", 4),
            "https://cp.example:8081/api/internal/nodes/4/network-policy"
        );
    }

    #[test]
    fn this_agent_reports_that_it_cannot_record_yet_and_why() {
        let capability = egress_recording_capability();
        assert!(!capability.is_available());
        #[cfg(target_os = "linux")]
        assert_eq!(
            capability,
            EgressRecordingCapability::Unavailable {
                reason: temps_workload_netpol::RecordingUnavailable::ProxyNotServing
            }
        );
        #[cfg(not(target_os = "linux"))]
        assert!(matches!(
            capability,
            EgressRecordingCapability::Unavailable {
                reason: temps_workload_netpol::RecordingUnavailable::UnsupportedPlatform { .. }
            }
        ));
    }

    /// A scripted control plane: answers each POST with the next of
    /// `answers` and returns the request bodies it received.
    async fn scripted_control_plane(
        answers: Vec<String>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                let body = loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if body.len() >= length {
                            break body.to_string();
                        }
                    }
                };
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                            answer.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                bodies.push(body);
            }
            bodies
        });
        (addr, server)
    }

    fn source(addr: std::net::SocketAddr) -> AgentPolicySource {
        AgentPolicySource::new(
            temps_core::http_client::client(),
            &format!("http://{addr}"),
            4,
            "token".into(),
            "nftables",
        )
    }

    /// An `off` pass gets the held snapshot only when a policy in it
    /// records; otherwise it is not copied. An answer that changes neither
    /// the snapshot nor the mode is recognised as such.
    #[tokio::test]
    async fn an_idle_off_pass_copies_nothing() {
        let source = source("127.0.0.1:9".parse().unwrap());
        let subject = temps_workload::WorkloadRef::new(temps_workload::WorkloadKind::Sandbox, 1);
        let mut snapshot = PolicySnapshot::default();
        snapshot.egress.push(temps_workload_netpol::EgressPolicy {
            subject,
            rules: Vec::new(),
            record: false,
            public_only: false,
        });
        *source.last.lock().unwrap() = Some(snapshot.clone());
        assert!(source.off_recording_snapshot().await.unwrap().is_none());
        snapshot.egress[0].record = true;
        *source.last.lock().unwrap() = Some(snapshot);
        source
            .last_records
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(source.off_recording_snapshot().await.unwrap().is_some());

        *source.last_mode.lock().unwrap() = Some(NodeMode::Off);
        let unchanged = |mode| NodePolicy {
            mode,
            snapshot: None,
            snapshot_digest: Some("d1".into()),
            unchanged: true,
            protocol: temps_workload_netpol::POLICY_PROTOCOL,
            revision: None,
        };
        assert!(source.nothing_changed(&unchanged(NodeMode::Off)));
        assert!(
            !source.nothing_changed(&unchanged(NodeMode::Enforce)),
            "a new mode is taken the full way"
        );

        // A cache write that failed: the next answer is taken the full way,
        // so the cache is written again even though nothing changed.
        source
            .cache_current
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(!source.nothing_changed(&unchanged(NodeMode::Off)));
    }

    /// A cache write that fails leaves the cache stale until a write works:
    /// an unchanged answer after it is written again, not skipped.
    #[test]
    fn a_failed_cache_write_is_retried_on_the_next_answer() {
        let dir = std::env::temp_dir().join(format!(
            "temps-netpol-cache-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // A directory that does not exist: the write fails.
        let source = source("127.0.0.1:9".parse().unwrap()).with_cache(dir.join("policy.json"));
        let policy = NodePolicy {
            mode: NodeMode::Off,
            snapshot: Some(PolicySnapshot::default()),
            snapshot_digest: Some("d1".into()),
            unchanged: false,
            protocol: temps_workload_netpol::POLICY_PROTOCOL,
            revision: None,
        };
        source.store_cache(&policy);
        assert!(!source
            .cache_current
            .load(std::sync::atomic::Ordering::Relaxed));
        std::fs::create_dir_all(&dir).unwrap();
        source.store_cache(&policy);
        assert!(source
            .cache_current
            .load(std::sync::atomic::Ordering::Relaxed));
        assert!(dir.join("policy.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new agent asks with its protocol, holds the snapshot it gets in
    /// `off`, sends its digest back, and keeps it on `unchanged`.
    #[tokio::test]
    async fn a_off_snapshot_is_held_and_an_unchanged_answer_keeps_it() {
        let mut snapshot = PolicySnapshot::default();
        snapshot
            .system_ingress
            .push("10.201.0.0/16".parse().unwrap());
        let full = serde_json::to_string(&NodePolicy {
            mode: NodeMode::Off,
            snapshot: Some(snapshot.clone()),
            snapshot_digest: Some("d1".into()),
            unchanged: false,
            protocol: temps_workload_netpol::POLICY_PROTOCOL,
            revision: None,
        })
        .unwrap();
        let unchanged = r#"{"mode":"legacy","snapshot_digest":"d1","unchanged":true}"#.to_string();
        let (addr, server) = scripted_control_plane(vec![full, unchanged]).await;
        let source = source(addr);
        assert_eq!(source.mode().await.unwrap(), NodeMode::Off);
        assert_eq!(
            source.off_snapshot().await.unwrap().unwrap().system_ingress,
            snapshot.system_ingress
        );
        source.observed(&IdentityMap::new().with(
            temps_workload::WorkloadRef::new(temps_workload::WorkloadKind::Sandbox, 1),
            "10.237.1.2".parse().unwrap(),
        ));
        assert_eq!(source.mode().await.unwrap(), NodeMode::Off);
        assert_eq!(
            source.off_snapshot().await.unwrap().unwrap().system_ingress,
            snapshot.system_ingress,
            "unchanged keeps the held snapshot"
        );
        let bodies = server.await.unwrap();
        let first: NodePolicyReport = serde_json::from_str(&bodies[0]).unwrap();
        let second: NodePolicyReport = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(first.protocol, POLICY_PROTOCOL);
        assert_eq!(first.held_snapshot, None, "nothing held yet");
        assert_eq!(second.held_snapshot.as_deref(), Some("d1"));
        assert_eq!(
            second.identities.workloads().count(),
            1,
            "observations are reported in off"
        );
    }

    /// Only a pass whose outcome leaves rules in force keeps the primary
    /// endpoints closed.
    #[test]
    fn only_passes_that_leave_rules_in_force_keep_the_endpoints_closed() {
        let summary = temps_workload_netpol::PassSummary {
            digest: 1,
            local_workloads: 0,
            enforced_policies: 0,
            bindings: 0,
            warnings: Vec::new(),
        };
        assert!(PassOutcome::Applied(summary.clone()).enforces());
        assert!(PassOutcome::Unchanged {
            mode: NodeMode::Enforce,
            digest: 1
        }
        .enforces());
        for outcome in [
            PassOutcome::Off,
            PassOutcome::Removed {
                mode: NodeMode::Shadow,
            },
            PassOutcome::Shadowed(summary),
            PassOutcome::Unchanged {
                mode: NodeMode::Off,
                digest: 1,
            },
        ] {
            assert!(!outcome.enforces(), "{outcome:?}");
        }
    }

    /// The control plane learns that a revision is in force only from a
    /// pass that succeeded in `enforce`, and only the pass right before the
    /// report: a failed pass takes the confirmation back.
    #[tokio::test]
    async fn a_revision_is_confirmed_only_after_a_pass_put_it_in_force() {
        let enforce = |revision: i64| format!(r#"{{"mode":"enforce","revision":{revision}}}"#);
        let (addr, server) = scripted_control_plane(vec![
            enforce(7),
            enforce(8),
            enforce(9),
            r#"{"mode":"off"}"#.into(),
            enforce(10),
        ])
        .await;
        let source = source(addr);
        let applied = PassOutcome::Unchanged {
            mode: NodeMode::Enforce,
            digest: 1,
        };
        // 7 is fetched and applied; 8 is fetched, but its pass fails and
        // reports no outcome.
        source.mode().await.unwrap();
        source.applied(&applied).await;
        source.mode().await.unwrap();
        // 9 is applied; then the node goes `off`, which enforces nothing.
        source.mode().await.unwrap();
        source.applied(&applied).await;
        source.mode().await.unwrap();
        source.applied(&PassOutcome::Off).await;
        source.mode().await.unwrap();

        let confirmed: Vec<Option<i64>> = server
            .await
            .unwrap()
            .iter()
            .map(|body| {
                serde_json::from_str::<NodePolicyReport>(body)
                    .unwrap()
                    .applied_revision
            })
            .collect();
        assert_eq!(confirmed, vec![None, Some(7), None, Some(9), None]);
    }

    /// What a pass could not enforce for travels with its confirmation.
    #[tokio::test]
    async fn a_workload_on_the_hosts_network_is_reported_with_the_confirmation() {
        let enforce = |revision: i64| format!(r#"{{"mode":"enforce","revision":{revision}}}"#);
        let (addr, server) = scripted_control_plane(vec![enforce(7), enforce(7), enforce(7)]).await;
        let source = source(addr);
        let applied = PassOutcome::Unchanged {
            mode: NodeMode::Enforce,
            digest: 1,
        };
        let on_host = std::collections::BTreeSet::from([temps_workload::WorkloadRef::new(
            temps_workload::WorkloadKind::Deployment,
            7,
        )]);
        source.mode().await.unwrap();
        source.unenforceable(&on_host);
        source.applied(&applied).await;
        source.mode().await.unwrap();
        source.unenforceable(&Default::default());
        source.applied(&applied).await;
        source.mode().await.unwrap();

        let reports: Vec<NodePolicyReport> = server
            .await
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(reports[1].applied_revision, Some(7));
        assert_eq!(reports[1].unenforceable, on_host);
        assert!(reports[2].unenforceable.is_empty(), "gone once it is");
    }

    /// A mode read of `enforce` closes the node's primary endpoints before
    /// the pass applies it, without waiting for the control plane's endpoint
    /// answer; only a pass that left `enforce` reopens them.
    #[tokio::test]
    async fn enforcing_closes_the_primary_endpoints_first_and_only_a_finished_pass_reopens_them() {
        let (addr, server) = scripted_control_plane(vec![
            r#"{"mode":"enforce"}"#.into(),
            r#"{"mode":"enforce"}"#.into(),
            r#"{"mode":"off"}"#.into(),
        ])
        .await;
        let slot = temps_network::primary_endpoint::NodeEndpointSlot::new();
        let source = source(addr).with_node_endpoint(slot.clone());
        assert!(!slot.policy_enforced());
        assert_eq!(source.mode().await.unwrap(), NodeMode::Enforce);
        assert!(slot.policy_enforced(), "closed before the pass applies it");
        assert_eq!(source.mode().await.unwrap(), NodeMode::Enforce);
        assert!(slot.policy_enforced(), "an unchanged answer keeps it");

        assert_eq!(source.mode().await.unwrap(), NodeMode::Off);
        assert!(
            slot.policy_enforced(),
            "reading off opens nothing: the rules are still in force"
        );
        // A pass whose removal failed never reports an outcome; one that
        // succeeded does, and only then do the endpoints reopen.
        source
            .applied(&PassOutcome::Removed {
                mode: NodeMode::Off,
            })
            .await;
        assert!(!slot.policy_enforced());
        server.await.unwrap();
    }

    /// An older control plane answers `off` with the mode alone: the
    /// agent then has no snapshot, so its pass observes nothing, as today.
    #[tokio::test]
    async fn an_old_control_planes_legacy_answer_leaves_nothing_to_observe() {
        let (addr, server) = scripted_control_plane(vec![r#"{"mode":"legacy"}"#.into()]).await;
        let source = source(addr);
        assert_eq!(source.mode().await.unwrap(), NodeMode::Off);
        assert!(source.off_snapshot().await.unwrap().is_none());
        server.await.unwrap();
    }

    /// Every pass's report carries the capability, so the control plane can
    /// answer for this node.
    #[tokio::test]
    async fn the_policy_report_carries_the_recording_capability() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
            }
            let answer = r#"{"mode":"legacy"}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        let source = AgentPolicySource::new(
            temps_core::http_client::client(),
            &format!("http://{addr}"),
            4,
            "token".into(),
            "nftables",
        );
        assert_eq!(source.mode().await.unwrap(), NodeMode::Off);
        let request = server.await.unwrap();
        let body = request.split_once("\r\n\r\n").unwrap().1;
        let report: NodePolicyReport = serde_json::from_str(body).unwrap();
        assert_eq!(report.egress_recording, Some(egress_recording_capability()));
    }
}
