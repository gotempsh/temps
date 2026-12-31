// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Resolver runtime configuration.
//!
//! Built by `temps-node-agent` at startup from: the node's [`NodeAlloc`]
//! (provides bridge gateway IP for the listen socket), an env var for the
//! disk snapshot directory, and the control-plane URL + node bearer token
//! (for the sync long-poll).

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ResolverConfig {
    /// Database id of this node. Used in the sync URL path and ACK body.
    pub node_id: i32,

    /// Bearer token to authenticate against the control plane's
    /// `/internal/nodes/{id}/dns/...` endpoints. Same token the node uses
    /// for `/network/peers`.
    pub node_token: String,

    /// Base URL of the control plane (e.g. `https://temps.local:3000`),
    /// **without** trailing slash.
    pub control_plane_url: String,

    /// Listen sockets. Agents bind the bridge gateway IP
    /// (`172.20.X.1:53`) that containers use as their nameserver. They must
    /// not bind a host loopback stub such as `127.0.0.53`: Ubuntu's
    /// `systemd-resolved` owns that address and a collision would prevent the
    /// resolver and its generation-ACK loop from starting.
    pub listen_addrs: Vec<SocketAddr>,

    /// Where to persist the zone snapshot. The resolver writes
    /// `<dir>/zone.json` on every applied generation and reads it on
    /// startup. Default in agent: `/var/lib/temps/dns`.
    pub snapshot_dir: PathBuf,

    /// How often to long-poll for changes. The control plane returns
    /// immediately on changes today (no server-side hold), so this is the
    /// effective propagation cadence for failover. 1 s default.
    pub poll_interval: Duration,

    /// Initial backoff after a sync error. Doubles up to `max_backoff`.
    pub initial_backoff: Duration,

    /// Cap on backoff between failed syncs. The deployment completion gate
    /// allows for the default, which is pinned to `temps_core::worker_sync`
    /// along with `http_timeout`'s.
    pub max_backoff: Duration,

    /// HTTP request timeout per sync call. Should be longer than
    /// `poll_interval` once we add server-side long-poll, but for now
    /// keep it short — the control plane returns immediately.
    pub http_timeout: Duration,

    /// Upstream public resolvers used to recursively answer queries that
    /// fall outside our internal `temps.local` zone. Containers point at
    /// us as their *first* nameserver, so without this they would get
    /// NXDOMAIN for everything (e.g. `nslookup google.com` from a worker
    /// container). Defaults to Cloudflare + Google. Empty disables the
    /// forwarder (we fall back to NXDOMAIN like a strict authoritative
    /// server).
    pub upstream_resolvers: Vec<SocketAddr>,
    /// Those of `upstream_resolvers` that Temps added itself, skipped while
    /// the private server setting is on.
    pub added_public_resolvers: Vec<SocketAddr>,

    /// Control-plane / single-node mode. When `true`, the resolver does NOT
    /// spawn the HTTP long-poll [`crate::sync_client::SyncClient`]; the caller
    /// owns the `ZoneStore` and feeds it directly (the control plane reads its
    /// own `service_endpoints` database). `node_token` / `control_plane_url`
    /// are unused in this mode. Defaults to `false` (worker behaviour).
    pub disable_sync: bool,
    /// Trust root (PEM) for the control plane: the cluster CA, for a node
    /// whose join pinned it. When set it replaces the public roots.
    pub control_plane_ca_pem: Option<Vec<u8>>,
    /// Optional independently provisioned exact legacy control-plane leaf pin.
    pub control_plane_legacy_cert_pem: Option<Vec<u8>>,
    /// A node's standby resolver, answering on the agent's address: its
    /// readiness marker says so ([`crate::STANDBY_MARKER_VALUE`]), so the
    /// agent's probe of that address never takes it for its own resolver.
    pub standby: bool,
    /// Bind the listen addresses so another resolver of this user can bind
    /// them too (`SO_REUSEPORT`). Only a node agent's resolver and its
    /// standby need it, to hand the address over without a gap. Off for the
    /// control plane's resolver, so a second one (another Temps process, a
    /// restart racing the old one) fails to bind instead of splitting the
    /// address's queries with it.
    pub share_address: bool,
}

impl ResolverConfig {
    /// Convenience: construct with the agent's typical defaults.
    pub fn new(
        node_id: i32,
        node_token: String,
        control_plane_url: String,
        bridge_gateway: IpAddr,
        snapshot_dir: PathBuf,
    ) -> Self {
        let (upstream_resolvers, added_public_resolvers) =
            crate::host_dns::host_upstream_resolvers(&[bridge_gateway]);
        Self {
            node_id,
            node_token,
            control_plane_url,
            listen_addrs: vec![SocketAddr::new(bridge_gateway, 53)],
            snapshot_dir,
            poll_interval: Duration::from_secs(1),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            http_timeout: Duration::from_secs(10),
            // The host's own servers, then public fallbacks (see
            // `crate::host_dns`). `with_upstream_resolvers` overrides.
            upstream_resolvers,
            added_public_resolvers,
            disable_sync: false,
            control_plane_ca_pem: None,
            control_plane_legacy_cert_pem: None,
            standby: false,
            share_address: true,
        }
    }

    /// Control-plane / single-node constructor (ADR-024). Binds **only** on the
    /// app-bridge gateway — NOT `127.0.0.53`, which `systemd-resolved` owns on a
    /// real control-plane host — and disables the HTTP sync loop. The control
    /// plane is the authoritative `service_endpoints` source, so it feeds the
    /// `ZoneStore` directly instead of long-polling itself.
    pub fn new_local_feed(node_id: i32, bridge_gateway: IpAddr, snapshot_dir: PathBuf) -> Self {
        let (upstream_resolvers, added_public_resolvers) =
            crate::host_dns::host_upstream_resolvers(&[bridge_gateway]);
        Self {
            node_id,
            node_token: String::new(),
            control_plane_url: String::new(),
            listen_addrs: vec![SocketAddr::new(bridge_gateway, 53)],
            snapshot_dir,
            poll_interval: Duration::from_secs(1),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            http_timeout: Duration::from_secs(10),
            upstream_resolvers,
            added_public_resolvers,
            disable_sync: true,
            control_plane_ca_pem: None,
            control_plane_legacy_cert_pem: None,
            standby: false,
            share_address: false,
        }
    }

    /// Override the upstream resolver list. Pass an empty `Vec` to
    /// disable forwarding (strict authoritative-only mode).
    pub fn with_upstream_resolvers(mut self, upstreams: Vec<SocketAddr>) -> Self {
        self.upstream_resolvers = upstreams;
        self.added_public_resolvers.clear();
        self
    }

    pub fn snapshot_path(&self) -> PathBuf {
        self.snapshot_dir.join("zone.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_local_feed_binds_only_gateway_and_disables_sync() {
        let gw: IpAddr = "172.19.0.1".parse().unwrap();
        let cfg = ResolverConfig::new_local_feed(0, gw, PathBuf::from("/tmp/dns"));
        assert!(
            cfg.disable_sync,
            "control-plane feed must disable HTTP sync"
        );
        // Binds ONLY the bridge gateway — never 127.0.0.53, which
        // systemd-resolved owns on a real control-plane host (ADR-024).
        assert_eq!(cfg.listen_addrs, vec![SocketAddr::new(gw, 53)]);
        assert_eq!(cfg.node_id, 0);
        assert!(cfg.node_token.is_empty());
        assert!(cfg.control_plane_url.is_empty());
    }

    #[test]
    fn new_worker_binds_only_gateway_and_keeps_sync_enabled() {
        let gw: IpAddr = "172.20.0.1".parse().unwrap();
        let cfg = ResolverConfig::new(
            1,
            "tok".into(),
            "http://cp".into(),
            gw,
            PathBuf::from("/tmp"),
        );
        assert!(
            !cfg.disable_sync,
            "worker config must keep the HTTP sync loop"
        );
        assert_eq!(cfg.listen_addrs, vec![SocketAddr::new(gw, 53)]);
        assert!(
            cfg.listen_addrs
                .iter()
                .all(|addr| addr.ip() != "127.0.0.53".parse::<IpAddr>().unwrap()),
            "worker resolver must not collide with systemd-resolved"
        );
    }
}
