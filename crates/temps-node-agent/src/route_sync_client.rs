// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Long-poll client that mirrors the CP's internal-zone route table
//! into [`RouteStore`].
//!
//! Same shape as `temps-node-dns::sync_client`: one tokio task,
//! `since=current_generation`, the CP holds the request open until a
//! reload happens or its long-poll deadline fires, the client
//! `apply_snapshot`s the result and then ACKs. Restart-resilient via
//! the disk snapshot in [`RouteStore::load_from_disk`].
//!
//! ## Backoff
//!
//! On any error (network, 5xx, parse failure) we sleep with exponential
//! backoff capped at 30s before retrying. We don't ACK on error, so the
//! CP's view of `applied_generation` can lag during outages — that's
//! correct: it lets ops detect drift. ACK on success.
//!
//! A refusal (401/403, or a 404 from the CP's API: it was reached and does not
//! accept this node right now, e.g. while it is draining) is not an outage. It is retried
//! every [`REFUSED_RETRY`] instead, so a node that becomes active again
//! (undrained, back from offline) resyncs within seconds, well inside the
//! deployment completion gate, instead of sleeping out a 30s backoff.
//!
//! ## CP restart
//!
//! When the CP restarts its in-memory generation resets (today). Our
//! `since` may be > server `current`, in which case the handler still
//! returns a snapshot at the new `current`. We accept whatever
//! generation the server reports and apply unconditionally — the
//! snapshot itself is the source of truth, the number is just a
//! wakeup hint.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::route_store::{
    PublicIngressCertBundle, PublicIngressCertificates, PublicIngressSnapshot, RouteBackend,
    RouteEntry, SharedRouteStore,
};

#[derive(Debug, Clone, Deserialize)]
struct SnapshotResponse {
    generation: u64,
    routes: Vec<SnapshotRoute>,
    #[serde(default)]
    public_ingress: SnapshotPublicIngress,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SnapshotPublicIngress {
    enabled: bool,
    routes: Vec<SnapshotRoute>,
    #[serde(default)]
    unsupported_route_count: usize,
    #[serde(default)]
    unsupported_reasons: Vec<String>,
    #[serde(default)]
    certificates: Option<SnapshotCertificates>,
    #[serde(default)]
    listen: Option<crate::route_store::PublicListen>,
    #[serde(default)]
    private_routes: Vec<SnapshotPrivateRoute>,
    /// ADR 065 D7: signed-in addresses, sent only because this agent
    /// declared it enforces the gate.
    #[serde(default)]
    gated_routes: Vec<SnapshotRoute>,
    #[serde(default)]
    serve_entries: Vec<SnapshotServeEntry>,
    /// ADR 065 D6: `tailnet_users` private addresses, sent only because
    /// this agent declared it checks identity.
    #[serde(default)]
    identity_private_routes: Vec<SnapshotPrivateRoute>,
    /// ADR 065 D6: the routes of `tailnet_users` Serve entries.
    #[serde(default)]
    identity_serve_routes: Vec<SnapshotIdentityServeRoute>,
    /// ADR 066 D10: routes whose environment acts on verdicts, sent only
    /// because this agent declared it runs Shield.
    #[serde(default)]
    shield_routes: Vec<SnapshotRoute>,
    /// The current Shield snapshot revision; absent from a control plane
    /// that predates Shield on workers.
    #[serde(default)]
    shield: Option<temps_core::worker_shield::ShieldRef>,
    /// ADR-119 D4: how long these routes outlive contact with the control
    /// plane; absent from one that predates it.
    #[serde(default)]
    lease_secs: Option<u64>,
    /// ADR-119 D3: this node caches its public routes' responses.
    #[serde(default)]
    edge_cache: bool,
}

/// Where a `tailnet_users` Serve socket sends requests (ADR 065 D6).
#[derive(Debug, Clone, Deserialize)]
struct SnapshotIdentityServeRoute {
    address_id: String,
    route: SnapshotRoute,
    principals: Vec<temps_core::tailnet::TailnetPrincipal>,
}

/// A Serve entry for this worker (ADR 065 D4).
#[derive(Debug, Clone, Deserialize)]
struct SnapshotServeEntry {
    entry_id: i32,
    address_id: String,
    hostname: String,
    via: String,
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    removing: bool,
    #[serde(default)]
    applied_etag: Option<String>,
    #[serde(default)]
    route: Option<SnapshotRoute>,
    #[serde(default)]
    addrs: Vec<String>,
}

/// A private address for the private listener (ADR 064 D5).
#[derive(Debug, Clone, Deserialize)]
struct SnapshotPrivateRoute {
    #[serde(flatten)]
    route: SnapshotRoute,
    address_id: String,
    range: String,
    listener: String,
    /// ADR 065 D6: who the listener admits, for `tailnet_users`.
    #[serde(default)]
    principals: Option<Vec<temps_core::tailnet::TailnetPrincipal>>,
}

#[derive(Debug, Clone, Deserialize)]
struct SnapshotCertificates {
    ephemeral_public_key: String,
    bundles: Vec<SnapshotCertBundle>,
}

#[derive(Debug, Clone, Deserialize)]
struct SnapshotCertBundle {
    domain: String,
    ciphertext: String,
    nonce: String,
    fingerprint: String,
}

#[derive(Debug, Clone, Deserialize)]
struct SnapshotRoute {
    host: String,
    backends: Vec<SnapshotBackend>,
    #[serde(default)]
    deployment_id: Option<i32>,
    #[serde(default)]
    project_id: Option<i32>,
    #[serde(default)]
    environment_id: Option<i32>,
    #[serde(default)]
    gate: Option<temps_core::gate::GatePolicy>,
    #[serde(default)]
    shield: Option<temps_core::worker_shield::ShieldRoutePolicy>,
    /// ADR 101 D5: absent from a control plane that predates grants, which
    /// leaves the route admitting its own project only.
    #[serde(default)]
    allowed_callers: Vec<temps_core::internal_access::InternalAccessCaller>,
    #[serde(default)]
    allowed_sandboxes: Vec<temps_core::internal_access::InternalAccessSandboxCaller>,
}

#[derive(Debug, Clone, Deserialize)]
struct SnapshotBackend {
    address: String,
    #[serde(default)]
    container_id: Option<String>,
    #[serde(default)]
    container_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AckRequest {
    applied_generation: u64,
}

/// What this agent enforces (ADR 065 D6, D7; ADR 066 D10), declared on
/// every request it makes to the control plane. The control plane sends
/// `tailnet_users`, signed-in and Shield routes only to a request that names
/// the capability, so a binary rolled back to one without it stops getting
/// them at once.
pub const DECLARED_CAPABILITIES: [&str; 3] = [
    temps_core::gate::GATE_CAPABILITY,
    temps_core::tailnet::CAPABILITY_TAILNET_IDENTITY,
    temps_core::worker_shield::SHIELD_CAPABILITY,
];

/// [`DECLARED_CAPABILITIES`] as the header value: one comma-separated list.
pub fn declared_capabilities() -> String {
    DECLARED_CAPABILITIES.join(",")
}

/// Retry interval while the control plane refuses this node (401/403/404).
pub const REFUSED_RETRY: Duration = Duration::from_secs(3);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(temps_core::worker_sync::SYNC_MAX_BACKOFF_SECS);

/// Why a sync round failed.
#[derive(Debug)]
struct TickError {
    message: String,
    /// The control plane answered and refused this node (401/403/404).
    refused: bool,
}

impl From<String> for TickError {
    fn from(message: String) -> Self {
        Self {
            message,
            refused: false,
        }
    }
}

impl std::fmt::Display for TickError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// How long to wait after a failed round, and the backoff for the next
/// failure. Refusals retry on a short fixed interval and reset the backoff;
/// everything else backs off exponentially up to [`MAX_BACKOFF`].
fn retry_delay(backoff: Duration, refused: bool) -> (Duration, Duration) {
    if refused {
        (REFUSED_RETRY, INITIAL_BACKOFF)
    } else {
        (backoff, (backoff * 2).min(MAX_BACKOFF))
    }
}

pub struct RouteSyncClient {
    /// Base URL of the control plane, no trailing slash.
    pub control_plane_url: String,
    /// This node's id (matches the bearer token's owner).
    pub node_id: i32,
    /// Bearer token for `/internal/...` endpoints.
    pub node_token: String,
    pub store: SharedRouteStore,
    pub shutdown: Arc<Notify>,
    /// HTTP client. Long-poll requests can take up to ~25s on the CP
    /// side, so the client timeout must be a comfortable margin
    /// above that.
    pub http: reqwest::Client,
    /// Generation the control plane last accepted an ACK for from this
    /// process, or [`NOTHING_ACKED`]. A fresh process has ACKed nothing: the
    /// generation it loaded from disk may have been applied by a previous
    /// run that died before its ACK got through, so it is sent again.
    last_acked: std::sync::atomic::AtomicU64,
    /// Timeout of one ACK. `http`'s longer timeout is there for the long-poll.
    ack_timeout: Duration,
}

impl RouteSyncClient {
    /// Create a sync client. The reqwest client is built with a
    /// 60s request timeout — long-poll on the CP is 25s, plus
    /// transport, plus a margin.
    pub fn new(
        control_plane_url: String,
        node_id: i32,
        node_token: String,
        store: SharedRouteStore,
        shutdown: Arc<Notify>,
    ) -> Result<Self, reqwest::Error> {
        Self::new_with_ca(
            control_plane_url,
            node_id,
            node_token,
            store,
            shutdown,
            None,
        )
    }

    /// [`Self::new`], verifying the control plane against `control_plane_ca`
    /// (the cluster CA, for a node whose join pinned it) instead of the public
    /// roots when given. See [`crate::control_plane_ca`].
    pub fn new_with_ca(
        control_plane_url: String,
        node_id: i32,
        node_token: String,
        store: SharedRouteStore,
        shutdown: Arc<Notify>,
        control_plane_ca: Option<crate::ControlPlaneCa>,
    ) -> Result<Self, reqwest::Error> {
        let http = crate::with_control_plane_trust(
            temps_core::http_client::client_builder().timeout(Duration::from_secs(
                temps_core::worker_sync::ROUTE_SNAPSHOT_TIMEOUT_SECS,
            )),
            control_plane_ca,
        )
        .build()?;
        let last_acked = std::sync::atomic::AtomicU64::new(NOTHING_ACKED);
        Ok(Self {
            control_plane_url,
            node_id,
            node_token,
            store,
            shutdown,
            http,
            last_acked,
            ack_timeout: Duration::from_secs(temps_core::worker_sync::ROUTE_ACK_TIMEOUT_SECS),
        })
    }

    /// Run forever. Returns when `shutdown` is notified.
    pub async fn run(self) {
        // Backoff state for error recovery.
        let mut backoff = INITIAL_BACKOFF;

        loop {
            // Cooperative shutdown check before each round.
            tokio::select! {
                biased;
                _ = self.shutdown.notified() => {
                    info!("route sync client shutting down");
                    return;
                }
                res = self.tick_once() => {
                    match res {
                        Ok(()) => {
                            // Reset backoff after any successful round.
                            backoff = INITIAL_BACKOFF;
                        }
                        Err(e) => {
                            let (delay, next) = retry_delay(backoff, e.refused);
                            warn!(error = %e, refused = e.refused, ?delay, "route sync tick failed");
                            tokio::select! {
                                _ = self.shutdown.notified() => return,
                                _ = tokio::time::sleep(delay) => {}
                            }
                            backoff = next;
                        }
                    }
                }
            }
        }
    }

    async fn tick_once(&self) -> Result<(), TickError> {
        // Resend an ACK that failed (or that a previous run never got
        // through) before polling. While the generation is unchanged nothing
        // else would resend it, and the deployment completion gate waits on
        // exactly this ACK. If it fails again, routes must still arrive: skip
        // the long-poll and fetch the current snapshot at once (`since=0`
        // always answers immediately), then fail the round so the loop backs
        // off and resends the ACK. A refused ACK has already stopped this
        // node's public traffic, whatever that request answers.
        let pending_ack = self.ack_if_pending().await.err();
        if let Some(error) = &pending_ack {
            warn!(error = %error, "route ACK not accepted; fetching routes without waiting");
        }
        let since = self.store.current_generation();
        let poll_since = if pending_ack.is_some() { 0 } else { since };
        let url = format!(
            "{}/api/internal/nodes/{}/routes/snapshot?since={}",
            self.control_plane_url, self.node_id, poll_since
        );

        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.node_token)
            // ADR 065 D6, D7: what this binary enforces, on every request, so
            // a rollback stops `tailnet_users` and signed-in routes at the
            // next snapshot.
            .header(
                temps_core::tailnet::AGENT_CAPABILITIES_HEADER,
                declared_capabilities(),
            )
            .send()
            .await
            .map_err(|e| format!("GET {url}: {e}"))?;

        if !resp.status().is_success() {
            let refused = pending_ack.as_ref().is_some_and(|error| error.refused)
                || crate::control_plane_answer::is_rejection(resp.status(), resp.headers());
            if refused {
                self.stop_public_traffic();
            }
            return Err(TickError {
                message: format!("CP returned {} for {url}", resp.status()),
                refused,
            });
        }

        let body: SnapshotResponse = resp
            .json()
            .await
            .map_err(|e| format!("parse snapshot: {e}"))?;
        // The signed-in gate sends visitors to sign in only while the
        // control plane answers (ADR 065 D8).
        crate::gate::mark_control_plane_contact();

        let public_ingress = PublicIngressSnapshot {
            enabled: body.public_ingress.enabled,
            routes: body
                .public_ingress
                .routes
                .into_iter()
                .map(snapshot_route_into_entry)
                .collect(),
            unsupported_route_count: body.public_ingress.unsupported_route_count,
            unsupported_reasons: body.public_ingress.unsupported_reasons,
            certificates: body.public_ingress.certificates.map(|certificates| {
                PublicIngressCertificates {
                    ephemeral_public_key: certificates.ephemeral_public_key,
                    bundles: certificates
                        .bundles
                        .into_iter()
                        .map(|bundle| PublicIngressCertBundle {
                            domain: bundle.domain,
                            ciphertext: bundle.ciphertext,
                            nonce: bundle.nonce,
                            fingerprint: bundle.fingerprint,
                        })
                        .collect(),
                }
            }),
            listen: body.public_ingress.listen,
            gated_routes: body
                .public_ingress
                .gated_routes
                .into_iter()
                .map(snapshot_route_into_entry)
                .collect(),
            private_routes: body
                .public_ingress
                .private_routes
                .into_iter()
                .map(snapshot_private_into_entry)
                .collect(),
            identity_private_routes: body
                .public_ingress
                .identity_private_routes
                .into_iter()
                .map(snapshot_private_into_entry)
                .collect(),
            identity_serve_routes: body
                .public_ingress
                .identity_serve_routes
                .into_iter()
                .map(|identity| crate::route_store::IdentityServeRoute {
                    address_id: identity.address_id,
                    route: snapshot_route_into_entry(identity.route),
                    principals: identity.principals,
                })
                .collect(),
            shield_routes: body
                .public_ingress
                .shield_routes
                .into_iter()
                .map(snapshot_route_into_entry)
                .collect(),
            shield: body.public_ingress.shield,
            lease_secs: body.public_ingress.lease_secs,
            edge_cache: body.public_ingress.edge_cache,
            serve_entries: body
                .public_ingress
                .serve_entries
                .into_iter()
                .map(|entry| crate::route_store::ServeEntry {
                    entry_id: entry.entry_id,
                    address_id: entry.address_id,
                    hostname: entry.hostname,
                    via: entry.via,
                    service: entry.service,
                    removing: entry.removing,
                    applied_etag: entry.applied_etag,
                    route: entry.route.map(snapshot_route_into_entry),
                    addrs: entry.addrs,
                    principals: None,
                })
                .collect(),
        };
        let listen = public_ingress.listen.clone();
        self.store.apply_public_snapshot(public_ingress);
        crate::public_ingress_manager::apply_listen(listen);
        crate::public_ingress::update_snapshot_health(&self.store);

        // Apply unconditionally — even when generation is unchanged
        // (long-poll timeout), this no-ops past the equality check on
        // CP, and we don't have to special-case anything here. The
        // store's apply is idempotent for an unchanged set.
        if body.generation != since || self.store.is_empty() {
            let routes: Vec<RouteEntry> = body
                .routes
                .into_iter()
                .map(snapshot_route_into_entry)
                .collect();
            let applied = self.store.apply_snapshot(body.generation, routes);
            // A failed ACK fails the round: the loop backs off briefly and
            // the next round resends it before polling again.
            self.ack(applied).await?;
        } else {
            debug!(generation = body.generation, "route snapshot unchanged");
        }
        // The outstanding ACK still fails the round unless an ACK for what
        // is applied now got through above.
        if let Some(error) = pending_ack {
            if self.last_acked.load(std::sync::atomic::Ordering::Acquire)
                != self.store.current_generation()
            {
                return Err(error);
            }
        }

        Ok(())
    }

    /// Drop every public route and certificate and close the listeners: the
    /// control plane does not accept this node. A later accepted snapshot
    /// brings them back.
    fn stop_public_traffic(&self) {
        self.store
            .apply_public_snapshot(PublicIngressSnapshot::default());
        crate::public_ingress_manager::apply_listen(None);
    }

    async fn ack_if_pending(&self) -> Result<(), TickError> {
        let applied = self.store.current_generation();
        // Generation 0 is an empty store: nothing has been applied yet.
        if applied == 0 || applied == self.last_acked.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        self.ack(applied).await
    }

    async fn ack(&self, applied_generation: u64) -> Result<(), TickError> {
        let url = format!(
            "{}/api/internal/nodes/{}/routes/ack",
            self.control_plane_url, self.node_id
        );
        let resp = self
            .http
            .post(&url)
            .timeout(self.ack_timeout)
            .bearer_auth(&self.node_token)
            .json(&AckRequest { applied_generation })
            .send()
            .await
            .map_err(|e| format!("POST {url}: {e}"))?;
        if !resp.status().is_success() {
            let refused = crate::control_plane_answer::is_rejection(resp.status(), resp.headers());
            if refused {
                self.stop_public_traffic();
            }
            return Err(TickError {
                message: format!("CP returned {} for {url}", resp.status()),
                refused,
            });
        }
        self.last_acked
            .store(applied_generation, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

/// `last_acked` before this process has had any ACK accepted.
const NOTHING_ACKED: u64 = u64::MAX;

fn snapshot_private_into_entry(
    private: SnapshotPrivateRoute,
) -> crate::route_store::PrivateRouteEntry {
    crate::route_store::PrivateRouteEntry {
        route: snapshot_route_into_entry(private.route),
        address_id: private.address_id,
        range: private.range,
        listener: private.listener,
        principals: private.principals,
    }
}

fn snapshot_route_into_entry(route: SnapshotRoute) -> RouteEntry {
    RouteEntry {
        host: route.host,
        backends: route
            .backends
            .into_iter()
            .map(|backend| RouteBackend {
                address: backend.address,
                container_id: backend.container_id,
                container_name: backend.container_name,
            })
            .collect(),
        deployment_id: route.deployment_id,
        project_id: route.project_id,
        environment_id: route.environment_id,
        gate: route.gate,
        shield: route.shield,
        allowed_callers: route.allowed_callers,
        allowed_sandboxes: route.allowed_sandboxes,
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    use super::*;
    use crate::route_store::RouteStore;

    const PRIVATE_KEY_B64: &str = "dwdtCnMYpX08FsFyUbJmRd9ML4frwJkqsXf7pR25LCo=";
    const PUBLIC_KEY_B64: &str = "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=";

    fn health_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    async fn spawn_snapshot_server(
        status: StatusCode,
        body: serde_json::Value,
    ) -> (String, Arc<Notify>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind route-sync control-plane fixture");
        let address = listener
            .local_addr()
            .expect("read route-sync fixture address");
        let app = axum::Router::new()
            .route(
                "/api/internal/nodes/{node_id}/routes/snapshot",
                axum::routing::get(move || {
                    let body = body.clone();
                    async move { (status, axum::Json(body)) }
                }),
            )
            // The ACK answers like the snapshot: a revoked node is refused
            // on both.
            .route(
                "/api/internal/nodes/{node_id}/routes/ack",
                axum::routing::post(move || async move {
                    if status.is_success() {
                        StatusCode::OK
                    } else {
                        status
                    }
                }),
            );
        let shutdown = Arc::new(Notify::new());
        let task_shutdown = Arc::clone(&shutdown);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { task_shutdown.notified().await })
                .await
                .expect("serve route-sync control-plane fixture");
        });
        (format!("http://{address}"), shutdown)
    }

    fn route(host: &str) -> RouteEntry {
        RouteEntry {
            host: host.to_string(),
            backends: vec![RouteBackend {
                address: "192.0.2.10:32000".to_string(),
                container_id: Some("test-container".to_string()),
                container_name: Some("test-container-name".to_string()),
            }],
            deployment_id: Some(1),
            project_id: Some(2),
            environment_id: Some(3),
            gate: None,
            shield: None,
            allowed_callers: Vec::new(),
            allowed_sandboxes: Vec::new(),
        }
    }

    fn valid_tls_snapshot(host: &str) -> PublicIngressSnapshot {
        let ca = temps_core::node_pki::generate_cluster_ca().expect("generate test CA");
        let leaf = temps_core::node_pki::generate_node_keypair_csr(host, &[host.to_string()])
            .expect("generate test certificate request");
        let signed = temps_core::node_pki::sign_node_csr(
            &ca.cert_pem,
            &ca.key_pem,
            &leaf.csr_pem,
            &[host.to_string()],
        )
        .expect("sign test certificate");
        let certificate = signed.cert_pem.trim().to_string();
        let plaintext = format!("{certificate}\n{}", leaf.key_pem);
        let encryption = temps_core::ecies::EncryptionSession::new(PUBLIC_KEY_B64)
            .expect("create certificate encryption session");
        let encrypted = encryption
            .encrypt(plaintext.as_bytes())
            .expect("encrypt test certificate");
        PublicIngressSnapshot {
            enabled: true,
            routes: vec![route(host)],
            certificates: Some(PublicIngressCertificates {
                ephemeral_public_key: encryption.ephemeral_public_key().to_string(),
                bundles: vec![PublicIngressCertBundle {
                    domain: host.to_string(),
                    ciphertext: encrypted.ciphertext,
                    nonce: encrypted.nonce,
                    fingerprint: temps_core::ecies::cert_fingerprint(&certificate),
                }],
            }),
            unsupported_route_count: 0,
            unsupported_reasons: Vec::new(),
            listen: None,
            private_routes: Vec::new(),
            gated_routes: Vec::new(),
            serve_entries: Vec::new(),
            identity_private_routes: Vec::new(),
            identity_serve_routes: Vec::new(),
            shield_routes: Vec::new(),
            shield: None,
            lease_secs: None,
            edge_cache: false,
        }
    }

    fn persisted_expiry(path: &std::path::Path) -> i64 {
        let snapshot: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).expect("read persisted route snapshot"))
                .expect("parse persisted route snapshot");
        snapshot["public_ingress_expires_at"]
            .as_i64()
            .expect("snapshot contains public ingress expiry")
    }

    #[tokio::test]
    async fn test_tick_once_unchanged_generation_applies_public_snapshot_and_renews_lease() {
        let _health_guard = health_test_lock().lock().await;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let replacement_snapshot = valid_tls_snapshot("app.example.test");
        let body = serde_json::json!({
            "generation": 7,
            "routes": [],
            "public_ingress": replacement_snapshot
        });
        let (control_plane_url, server_shutdown) =
            spawn_snapshot_server(StatusCode::OK, body).await;
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let snapshot_path = snapshot_dir.path().join("routes.json");
        let store = Arc::new(RouteStore::new(snapshot_path.clone()));
        store.apply_snapshot(7, vec![route("internal.temps.local")]);
        store.configure_public_tls(PRIVATE_KEY_B64.to_string());
        store.apply_public_snapshot(valid_tls_snapshot("app.example.test"));
        let original_key = store
            .lookup_public_tls_key("app.example.test")
            .expect("prepare original TLS certificate");
        let first_expiry = persisted_expiry(&snapshot_path);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let client = RouteSyncClient::new(
            control_plane_url,
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        client
            .tick_once()
            .await
            .expect("apply unchanged generation");

        let replacement_key = store
            .lookup_public_tls_key("app.example.test")
            .expect("prepare replacement TLS certificate");
        assert!(!Arc::ptr_eq(&original_key, &replacement_key));
        assert!(store.lookup_public("app.example.test").is_some());
        assert_eq!(store.current_generation(), 7);
        assert!(persisted_expiry(&snapshot_path) > first_expiry);
        server_shutdown.notify_waiters();
    }

    #[tokio::test]
    async fn test_tick_once_revocation_status_clears_routes_and_prepared_certificates() {
        let _health_guard = health_test_lock().lock().await;
        let _ = rustls::crypto::ring::default_provider().install_default();
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
        ] {
            let (control_plane_url, server_shutdown) =
                spawn_snapshot_server(status, serde_json::json!({})).await;
            let snapshot_dir = TempDir::new().expect("create route snapshot directory");
            let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
            store.configure_public_tls(PRIVATE_KEY_B64.to_string());
            store.apply_public_snapshot(valid_tls_snapshot("app.example.test"));
            assert!(store.lookup_public("app.example.test").is_some());
            assert!(store.lookup_public_tls_key("app.example.test").is_some());
            assert_eq!(store.public_ingress_runtime_status().2, 1);
            let client = RouteSyncClient::new(
                control_plane_url,
                7,
                "test-token".to_string(),
                Arc::clone(&store),
                Arc::new(Notify::new()),
            )
            .expect("create route sync client");

            let error = client.tick_once().await.unwrap_err();

            assert!(error.message.contains(&status.as_u16().to_string()));
            assert!(store.lookup_public("app.example.test").is_none());
            assert!(store.lookup_public_tls_key("app.example.test").is_none());
            assert_eq!(store.public_ingress_runtime_status().2, 0);
            server_shutdown.notify_waiters();
        }
    }

    #[tokio::test]
    async fn test_invalid_certificate_snapshot_health_reports_zero_prepared_certificates() {
        let _health_guard = health_test_lock().lock().await;
        let store = Arc::new(RouteStore::new(
            TempDir::new()
                .expect("create route snapshot directory")
                .path()
                .join("routes.json"),
        ));
        store.configure_public_tls("invalid private key".to_string());
        store.apply_public_snapshot(PublicIngressSnapshot {
            enabled: true,
            routes: vec![route("invalid.example.test")],
            certificates: Some(PublicIngressCertificates {
                ephemeral_public_key: "invalid ephemeral key".to_string(),
                bundles: vec![PublicIngressCertBundle {
                    domain: "invalid.example.test".to_string(),
                    ciphertext: "invalid ciphertext".to_string(),
                    nonce: "invalid nonce".to_string(),
                    fingerprint: "invalid fingerprint".to_string(),
                }],
            }),
            unsupported_route_count: 0,
            unsupported_reasons: Vec::new(),
            listen: None,
            private_routes: Vec::new(),
            gated_routes: Vec::new(),
            serve_entries: Vec::new(),
            identity_private_routes: Vec::new(),
            identity_serve_routes: Vec::new(),
            shield_routes: Vec::new(),
            shield: None,
            lease_secs: None,
            edge_cache: false,
        });

        crate::public_ingress::update_snapshot_health(&store);

        let health = crate::public_ingress::health().expect("public ingress health initialized");
        assert_eq!(health.route_count, 1);
        assert_eq!(health.certificate_count, 0);
    }

    /// A failed ACK is resent before the next long-poll instead of waiting
    /// for another route change, and an accepted ACK is not repeated.
    #[tokio::test]
    async fn test_failed_ack_is_resent_before_the_next_poll() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let acks = Arc::new(AtomicUsize::new(0));
        let acked_generations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind route-sync control-plane fixture");
        let address = listener.local_addr().expect("read fixture address");
        let app = {
            let acks = Arc::clone(&acks);
            let acked_generations = Arc::clone(&acked_generations);
            axum::Router::new()
                .route(
                    "/api/internal/nodes/{node_id}/routes/snapshot",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({
                            "generation": 8,
                            "routes": [{
                                "host": "app.temps.local",
                                "backends": [{"address": "10.0.0.2:8080"}]
                            }]
                        }))
                    }),
                )
                .route(
                    "/api/internal/nodes/{node_id}/routes/ack",
                    axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                        let acks = Arc::clone(&acks);
                        let acked_generations = Arc::clone(&acked_generations);
                        async move {
                            acked_generations
                                .lock()
                                .expect("ack fixture lock")
                                .push(body["applied_generation"].as_u64());
                            if acks.fetch_add(1, Ordering::SeqCst) == 0 {
                                StatusCode::SERVICE_UNAVAILABLE
                            } else {
                                StatusCode::OK
                            }
                        }
                    }),
                )
        };
        let server_shutdown = Arc::new(Notify::new());
        let task_shutdown = Arc::clone(&server_shutdown);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { task_shutdown.notified().await })
                .await
                .expect("serve route-sync fixture");
        });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
        let client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        // Generation 8 is applied, but its ACK is refused: the round fails.
        assert!(client.tick_once().await.is_err());
        assert_eq!(store.current_generation(), 8);
        // The next round resends it first, then polls an unchanged generation.
        client.tick_once().await.expect("resend ACK and poll");
        // Nothing is pending any more.
        client.tick_once().await.expect("poll unchanged generation");
        assert_eq!(acks.load(Ordering::SeqCst), 2);
        assert_eq!(
            *acked_generations.lock().expect("ack fixture lock"),
            vec![Some(8), Some(8)]
        );
        server_shutdown.notify_waiters();
    }

    /// An ACK the control plane never answers fails the round in its own short
    /// timeout, not the long-poll's: the deployment completion gate is waiting
    /// on the retry.
    #[tokio::test]
    async fn a_hung_ack_gives_up_within_its_own_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind route-sync control-plane fixture");
        let address = listener.local_addr().expect("read fixture address");
        let app = axum::Router::new()
            .route(
                "/api/internal/nodes/{node_id}/routes/snapshot",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "generation": 8,
                        "routes": [{
                            "host": "app.temps.local",
                            "backends": [{"address": "10.0.0.2:8080"}]
                        }]
                    }))
                }),
            )
            .route(
                "/api/internal/nodes/{node_id}/routes/ack",
                axum::routing::post(std::future::pending::<StatusCode>),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
        let mut client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");
        client.ack_timeout = Duration::from_millis(100);

        let round = tokio::time::timeout(Duration::from_secs(10), client.tick_once())
            .await
            .expect("the ACK must time out long before the long-poll timeout");

        assert!(round.is_err(), "an unanswered ACK must fail the round");
        assert_eq!(store.current_generation(), 8);
        server.abort();
    }

    /// The longest round the deployment completion gate allows for: a worker
    /// retrying with an ACK outstanding makes three requests in a row before the
    /// control plane hears about the new generation.
    #[tokio::test]
    async fn a_recovery_round_resends_the_ack_then_fetches_then_acks() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        let slow_response = Duration::from_millis(300);
        let generation = Arc::new(AtomicU64::new(8));
        let ack_calls = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind route-sync control-plane fixture");
        let address = listener.local_addr().expect("read fixture address");
        let app = {
            let snapshot_generation = Arc::clone(&generation);
            let snapshot_requests = Arc::clone(&requests);
            let ack_calls = Arc::clone(&ack_calls);
            let ack_requests = Arc::clone(&requests);
            axum::Router::new()
                .route(
                    "/api/internal/nodes/{node_id}/routes/snapshot",
                    axum::routing::get(move || {
                        let generation = snapshot_generation.load(Ordering::SeqCst);
                        let requests = Arc::clone(&snapshot_requests);
                        async move {
                            tokio::time::sleep(slow_response).await;
                            requests
                                .lock()
                                .expect("request fixture lock")
                                .push(format!("snapshot {generation}"));
                            axum::Json(serde_json::json!({
                                "generation": generation,
                                "routes": [{
                                    "host": "app.temps.local",
                                    "backends": [{"address": "10.0.0.2:8080"}]
                                }]
                            }))
                        }
                    }),
                )
                .route(
                    "/api/internal/nodes/{node_id}/routes/ack",
                    axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                        let call = ack_calls.fetch_add(1, Ordering::SeqCst);
                        let requests = Arc::clone(&ack_requests);
                        async move {
                            if call == 0 {
                                return StatusCode::SERVICE_UNAVAILABLE;
                            }
                            tokio::time::sleep(slow_response).await;
                            requests
                                .lock()
                                .expect("request fixture lock")
                                .push(format!("ack {}", body["applied_generation"]));
                            StatusCode::OK
                        }
                    }),
                )
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
        let client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        // Generation 8 is applied but its ACK is refused, and a deployment then
        // moves the control plane to generation 9.
        assert!(client.tick_once().await.is_err());
        generation.store(9, Ordering::SeqCst);
        requests.lock().expect("request fixture lock").clear();

        let started = tokio::time::Instant::now();
        client.tick_once().await.expect("recover");
        let elapsed = started.elapsed();

        assert_eq!(
            *requests.lock().expect("request fixture lock"),
            vec!["ack 8", "snapshot 9", "ack 9"]
        );
        assert!(
            elapsed >= slow_response * 3,
            "the three requests run one after another: {elapsed:?}"
        );
        assert_eq!(store.current_generation(), 9);
        server.abort();
    }

    /// ADR 065 D6: every snapshot request names what this binary enforces,
    /// and the `tailnet_users` routes sent back in their own fields are
    /// served with their lists.
    #[tokio::test]
    async fn the_snapshot_request_declares_identity_checks_and_keeps_lists() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind route-sync control-plane fixture");
        let address = listener.local_addr().expect("read fixture address");
        let route = |host: &str| serde_json::json!({"host": host, "backends": [{"address": "10.0.0.2:8080"}]});
        let body = serde_json::json!({
            "generation": 3,
            "routes": [],
            "public_ingress": {
                "enabled": true,
                "routes": [],
                "unsupported_route_count": 0,
                "unsupported_reasons": [],
                "identity_private_routes": [{
                    "host": "users.example.test",
                    "backends": [{"address": "10.0.0.2:8080"}],
                    "address_id": "custom:1",
                    "range": "100.64.0.0/10",
                    "listener": "100.64.0.3",
                    "principals": [{"kind": "login", "value": "alice@example.com"}]
                }],
                "serve_entries": [{
                    "entry_id": 1,
                    "address_id": "custom:2",
                    "hostname": "users.example.ts.net",
                    "via": "tailscale_serve"
                }],
                "identity_serve_routes": [{
                    "address_id": "custom:2",
                    "route": route("users.example.ts.net"),
                    "principals": [{"kind": "tag", "value": "tag:ci"}]
                }]
            }
        });
        let app = {
            let seen = Arc::clone(&seen);
            axum::Router::new()
                .route(
                    "/api/internal/nodes/{node_id}/routes/snapshot",
                    axum::routing::get(move |headers: axum::http::HeaderMap| {
                        let seen = Arc::clone(&seen);
                        let body = body.clone();
                        async move {
                            seen.lock().expect("fixture lock").push(
                                headers
                                    .get(temps_core::tailnet::AGENT_CAPABILITIES_HEADER)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_string),
                            );
                            axum::Json(body)
                        }
                    }),
                )
                .route(
                    "/api/internal/nodes/{node_id}/routes/ack",
                    axum::routing::post(|| async { StatusCode::SERVICE_UNAVAILABLE }),
                )
        };
        let server_shutdown = Arc::new(Notify::new());
        let task_shutdown = Arc::clone(&server_shutdown);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { task_shutdown.notified().await })
                .await
                .expect("serve route-sync fixture");
        });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
        let client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        let _ = client.tick_once().await;
        // One header naming every capability.
        assert_eq!(
            *seen.lock().expect("fixture lock"),
            vec![Some(format!(
                "{},{},{}",
                temps_core::gate::GATE_CAPABILITY,
                temps_core::tailnet::CAPABILITY_TAILNET_IDENTITY,
                temps_core::worker_shield::SHIELD_CAPABILITY
            ))]
        );
        let private = store.lookup_private("users.example.test").expect("served");
        assert_eq!(
            private.principals.as_deref().map(|p| p.len()),
            Some(1),
            "{private:?}"
        );
        let socket = store.lookup_serve("custom:2").expect("served");
        assert!(socket.route.is_some());
        assert_eq!(
            socket.principals.as_deref().map(|p| p[0].value.as_str()),
            Some("tag:ci")
        );
        server_shutdown.notify_waiters();
    }

    /// An ACK that keeps failing never stops route updates: the agent
    /// fetches the snapshot without long-polling, applies new routes, and
    /// keeps failing the round so the ACK is retried after backoff.
    #[tokio::test]
    async fn test_failing_acks_do_not_block_route_updates() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let generation = Arc::new(AtomicU64::new(8));
        let polled_since = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind route-sync control-plane fixture");
        let address = listener.local_addr().expect("read fixture address");
        let app = {
            let generation = Arc::clone(&generation);
            let polled_since = Arc::clone(&polled_since);
            axum::Router::new()
                .route(
                    "/api/internal/nodes/{node_id}/routes/snapshot",
                    axum::routing::get(
                        move |axum::extract::Query(query): axum::extract::Query<
                            std::collections::HashMap<String, String>,
                        >| {
                            let generation = Arc::clone(&generation);
                            let polled_since = Arc::clone(&polled_since);
                            async move {
                                polled_since
                                    .lock()
                                    .expect("snapshot fixture lock")
                                    .push(query.get("since").cloned());
                                let current = generation.fetch_add(1, Ordering::SeqCst);
                                axum::Json(serde_json::json!({
                                    "generation": current,
                                    "routes": [{
                                        "host": format!("gen-{current}.temps.local"),
                                        "backends": [{"address": "10.0.0.2:8080"}]
                                    }]
                                }))
                            }
                        },
                    ),
                )
                .route(
                    "/api/internal/nodes/{node_id}/routes/ack",
                    axum::routing::post(|| async { StatusCode::SERVICE_UNAVAILABLE }),
                )
        };
        let server_shutdown = Arc::new(Notify::new());
        let task_shutdown = Arc::clone(&server_shutdown);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { task_shutdown.notified().await })
                .await
                .expect("serve route-sync fixture");
        });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
        let client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        assert!(client.tick_once().await.is_err());
        assert_eq!(store.current_generation(), 8);
        // The ACK for 8 fails again, yet generation 9 is fetched and applied.
        assert!(client.tick_once().await.is_err());
        assert_eq!(store.current_generation(), 9);
        assert_eq!(
            *polled_since.lock().expect("snapshot fixture lock"),
            vec![Some("0".to_string()), Some("0".to_string())],
            "with an ACK outstanding the agent does not long-poll"
        );
        server_shutdown.notify_waiters();
    }

    /// A restarted agent ACKs the generation it loaded from disk before it
    /// parks on the long-poll: the run that applied it may have died before
    /// its ACK got through, and the generation not changing again would
    /// otherwise leave the node behind for good.
    #[tokio::test]
    async fn test_restart_acks_the_generation_loaded_from_disk() {
        let acked_generations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind route-sync control-plane fixture");
        let address = listener.local_addr().expect("read fixture address");
        let app = {
            let acked_generations = Arc::clone(&acked_generations);
            axum::Router::new()
                .route(
                    "/api/internal/nodes/{node_id}/routes/snapshot",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({
                            "generation": 8,
                            "routes": [{
                                "host": "app.temps.local",
                                "backends": [{"address": "10.0.0.2:8080"}]
                            }]
                        }))
                    }),
                )
                .route(
                    "/api/internal/nodes/{node_id}/routes/ack",
                    axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                        let acked_generations = Arc::clone(&acked_generations);
                        async move {
                            acked_generations
                                .lock()
                                .expect("ack fixture lock")
                                .push(body["applied_generation"].as_u64());
                            StatusCode::OK
                        }
                    }),
                )
        };
        let server_shutdown = Arc::new(Notify::new());
        let task_shutdown = Arc::clone(&server_shutdown);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { task_shutdown.notified().await })
                .await
                .expect("serve route-sync fixture");
        });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let snapshot_path = snapshot_dir.path().join("routes.json");
        // The previous run applied and persisted generation 8.
        RouteStore::new(snapshot_path.clone()).apply_snapshot(8, vec![route("app.temps.local")]);
        let store = Arc::new(RouteStore::new(snapshot_path));
        store.load_from_disk();
        assert_eq!(store.current_generation(), 8);
        let client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        client.tick_once().await.expect("ACK and poll");
        client.tick_once().await.expect("poll unchanged generation");

        assert_eq!(
            *acked_generations.lock().expect("ack fixture lock"),
            vec![Some(8)],
            "the loaded generation is ACKed once, before the first poll"
        );
        server_shutdown.notify_waiters();
    }

    /// A node the control plane refuses (e.g. while draining) retries on a
    /// short fixed interval, so it resyncs within seconds of becoming active
    /// again; outages keep backing off exponentially up to 30s.
    #[test]
    fn refusals_retry_quickly_and_outages_back_off() {
        assert_eq!(
            retry_delay(Duration::from_secs(16), true),
            (REFUSED_RETRY, INITIAL_BACKOFF)
        );
        assert!(
            REFUSED_RETRY < Duration::from_secs(10),
            "inside the completion gate"
        );
        assert_eq!(
            retry_delay(Duration::from_secs(1), false),
            (Duration::from_secs(1), Duration::from_secs(2))
        );
        assert_eq!(
            retry_delay(Duration::from_secs(16), false),
            (Duration::from_secs(16), MAX_BACKOFF)
        );
        assert_eq!(retry_delay(MAX_BACKOFF, false), (MAX_BACKOFF, MAX_BACKOFF));
    }

    /// ADR-080 D7, ADR-119 D4: whatever lease the operator set for the node,
    /// the longest one included, a refusal (the node removed or its token
    /// revoked) drops its routes and certificates at once, and an outage
    /// keeps them.
    #[tokio::test]
    async fn a_refusal_clears_routes_and_certificates_whatever_lease_the_node_was_given() {
        let thirty_days = temps_core::worker_ingress::MAX_INGRESS_LEASE_SECS;
        let leased = || PublicIngressSnapshot {
            enabled: true,
            routes: vec![route("app.example.test")],
            certificates: Some(PublicIngressCertificates {
                ephemeral_public_key: "ephemeral key".to_string(),
                bundles: vec![PublicIngressCertBundle {
                    domain: "app.example.test".to_string(),
                    ciphertext: "ciphertext".to_string(),
                    nonce: "nonce".to_string(),
                    fingerprint: "fingerprint".to_string(),
                }],
            }),
            lease_secs: Some(thirty_days),
            ..PublicIngressSnapshot::default()
        };
        for (status, refused) in [
            (StatusCode::UNAUTHORIZED, true),
            (StatusCode::FORBIDDEN, true),
            (StatusCode::NOT_FOUND, true),
            (StatusCode::SERVICE_UNAVAILABLE, false),
        ] {
            let (control_plane_url, server_shutdown) =
                spawn_snapshot_server(status, serde_json::json!({"error": "refused"})).await;
            let snapshot_dir = TempDir::new().expect("create route snapshot directory");
            let path = snapshot_dir.path().join("routes.json");
            let store = Arc::new(RouteStore::new(path.clone()));
            store.apply_public_snapshot(leased());
            assert!(store.lookup_public("app.example.test").is_some());
            assert!(store
                .lookup_public_certificate("app.example.test")
                .is_some());
            let client = RouteSyncClient::new(
                control_plane_url,
                7,
                "test-token".to_string(),
                Arc::clone(&store),
                Arc::new(Notify::new()),
            )
            .expect("create route sync client");

            let error = client
                .tick_once()
                .await
                .expect_err("non-2xx fails the round");
            assert_eq!(error.refused, refused, "{status}: {error}");
            let serving = store.lookup_public("app.example.test").is_some();
            let certificate = store
                .lookup_public_certificate("app.example.test")
                .is_some();
            assert_eq!(serving, !refused, "{status}: routes");
            assert_eq!(certificate, !refused, "{status}: certificates");
            // A refusal also reaches the snapshot on disk, so a restart does
            // not bring the routes back.
            let restarted = RouteStore::new(path);
            restarted.load_from_disk();
            assert_eq!(
                restarted.lookup_public("app.example.test").is_some(),
                !refused,
                "{status}: after a restart"
            );
            server_shutdown.notify_waiters();
        }
    }

    /// A removed node's 404 is plain text, as the control plane's route sync
    /// answers it, and stops what the node serves.
    #[tokio::test]
    async fn a_plain_text_404_from_route_sync_clears_routes_and_certificates() {
        let _health_guard = health_test_lock().lock().await;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind control plane fixture");
        let address = listener.local_addr().expect("read fixture address");
        let app = axum::Router::new()
            .fallback(|| async { (StatusCode::NOT_FOUND, "Node 7 does not exist") });
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
        store.configure_public_tls(PRIVATE_KEY_B64.to_string());
        store.apply_public_snapshot(valid_tls_snapshot("app.example.test"));
        let client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        let error = client.tick_once().await.expect_err("a 404 fails the round");

        assert!(error.refused, "{error}");
        assert!(store.lookup_public("app.example.test").is_none());
        assert!(store.lookup_public_tls_key("app.example.test").is_none());
        server.abort();
    }

    /// The API refusing the ACK is the control plane refusing the node,
    /// whatever the snapshot request that follows answers: a proxy's page, an
    /// unreadable body, or nothing.
    #[tokio::test]
    async fn a_refused_ack_clears_routes_whatever_the_snapshot_answers() {
        let _health_guard = health_test_lock().lock().await;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let page = || Some((StatusCode::NOT_FOUND, "text/html", "<!doctype html>"));
        let unreadable = || Some((StatusCode::OK, "application/json", "not json"));
        for (ack, snapshot, refused) in [
            (StatusCode::UNAUTHORIZED, page(), true),
            (StatusCode::FORBIDDEN, page(), true),
            (StatusCode::UNAUTHORIZED, unreadable(), true),
            (StatusCode::UNAUTHORIZED, None, true),
            (StatusCode::SERVICE_UNAVAILABLE, page(), false),
            (StatusCode::SERVICE_UNAVAILABLE, unreadable(), false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind control plane fixture");
            let address = listener.local_addr().expect("read fixture address");
            let app = axum::Router::new()
                .route(
                    "/api/internal/nodes/{node_id}/routes/ack",
                    axum::routing::post(move || async move { ack }),
                )
                .fallback(move || async move {
                    let Some((status, content_type, body)) = snapshot else {
                        // No answer: the client's request fails in transport.
                        std::future::pending::<()>().await;
                        unreachable!("the snapshot request is never answered");
                    };
                    (
                        status,
                        [(axum::http::header::CONTENT_TYPE, content_type)],
                        body,
                    )
                });
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let snapshot_dir = TempDir::new().expect("create route snapshot directory");
            let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
            store.configure_public_tls(PRIVATE_KEY_B64.to_string());
            store.apply_snapshot(7, vec![route("internal.temps.local")]);
            store.apply_public_snapshot(valid_tls_snapshot("app.example.test"));
            let client = RouteSyncClient::new(
                format!("http://{address}"),
                7,
                "test-token".to_string(),
                Arc::clone(&store),
                Arc::new(Notify::new()),
            )
            .expect("create route sync client");

            match tokio::time::timeout(Duration::from_secs(2), client.tick_once()).await {
                Ok(result) => {
                    result.expect_err("the round fails");
                }
                Err(_) => assert!(snapshot.is_none(), "only an unanswered request hangs"),
            }

            assert_eq!(
                store.lookup_public("app.example.test").is_some(),
                !refused,
                "{ack} {snapshot:?}: routes"
            );
            assert_eq!(
                store.lookup_public_tls_key("app.example.test").is_some(),
                !refused,
                "{ack} {snapshot:?}: certificates"
            );
            server.abort();
        }
    }

    /// A 404 page from whatever stands in front of the control plane is an
    /// outage: the node keeps serving its routes and certificates.
    #[tokio::test]
    async fn a_404_page_that_is_not_the_control_planes_keeps_routes_and_certificates() {
        let _health_guard = health_test_lock().lock().await;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind front proxy fixture");
        let address = listener.local_addr().expect("read fixture address");
        let app = axum::Router::new().fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                axum::response::Html("<!doctype html><title>404</title>"),
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let snapshot_dir = TempDir::new().expect("create route snapshot directory");
        let path = snapshot_dir.path().join("routes.json");
        let store = Arc::new(RouteStore::new(path.clone()));
        store.configure_public_tls(PRIVATE_KEY_B64.to_string());
        store.apply_public_snapshot(valid_tls_snapshot("app.example.test"));
        let client = RouteSyncClient::new(
            format!("http://{address}"),
            7,
            "test-token".to_string(),
            Arc::clone(&store),
            Arc::new(Notify::new()),
        )
        .expect("create route sync client");

        let error = client.tick_once().await.expect_err("a 404 fails the round");

        assert!(!error.refused, "{error}");
        assert!(store.lookup_public("app.example.test").is_some());
        assert!(store.lookup_public_tls_key("app.example.test").is_some());
        server.abort();
    }

    /// A 401/403/404 from the control plane is reported as a refusal; a 5xx
    /// is an outage.
    #[tokio::test]
    async fn snapshot_refusal_is_distinguished_from_an_outage() {
        for (status, refused) in [
            (StatusCode::UNAUTHORIZED, true),
            (StatusCode::FORBIDDEN, true),
            (StatusCode::NOT_FOUND, true),
            (StatusCode::INTERNAL_SERVER_ERROR, false),
            (StatusCode::SERVICE_UNAVAILABLE, false),
        ] {
            let (control_plane_url, server_shutdown) =
                spawn_snapshot_server(status, serde_json::json!({"error": "refused"})).await;
            let snapshot_dir = TempDir::new().expect("create route snapshot directory");
            let store = Arc::new(RouteStore::new(snapshot_dir.path().join("routes.json")));
            let client = RouteSyncClient::new(
                control_plane_url,
                7,
                "test-token".to_string(),
                Arc::clone(&store),
                Arc::new(Notify::new()),
            )
            .expect("create route sync client");
            let error = client
                .tick_once()
                .await
                .expect_err("non-2xx fails the round");
            assert_eq!(error.refused, refused, "{status}: {error}");
            server_shutdown.notify_waiters();
        }
    }
}
