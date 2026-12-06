// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Control-plane DNS resolver bootstrap (ADR-024).
//!
//! Workers feed their `*.temps.local` resolver from the proxy-owned HTTP sync
//! service. The control plane runs the same resolver on its app-bridge gateway,
//! fed directly from `service_endpoints` with a persisted last-good snapshot.
//!
//! Both `temps proxy` and combined `temps serve` own this listener independently
//! of console initialization. Cluster DNS remains opt-in. Bootstrap failures
//! are retried in the background without blocking HTTP serving; the deployer
//! injects the resolver address only after the fixed TXT readiness probe passes.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::DatabaseConnection;
use temps_entities::service_endpoints;
use temps_node_dns::observe::DnsObserver;
use temps_node_dns::{DnsPolicySlot, ResolverConfig, ResolverHandle, ResolverView, ZoneRecord};
use tracing::{info, warn};

use crate::services::deployment_publisher::{scope_internal_names, ResolverScope};
use crate::services::DnsRegistry;

/// Defined in `temps-node-dns` so the deployer can share the slot without
/// depending on this crate; re-exported here for the existing callers.
pub use temps_node_dns::OverlayDnsSlot;

/// How often the control-plane feeder re-reads the zone from the DB. Matches
/// the worker long-poll cadence; reads are cheap (local Postgres).
const FEED_INTERVAL: Duration = Duration::from_secs(1);

/// Owns both the listener and its database feeder so a gateway change can
/// stop the old listener before binding the replacement.
pub struct ControlPlaneResolver {
    handle: Option<ResolverHandle>,
    feeder: tokio::task::JoinHandle<()>,
    gateway: IpAddr,
}

impl Drop for ControlPlaneResolver {
    fn drop(&mut self) {
        self.feeder.abort();
        // ResolverHandle::drop aborts the DNS server and releases its sockets.
    }
}

impl ControlPlaneResolver {
    pub fn gateway(&self) -> IpAddr {
        self.gateway
    }

    /// The running resolver, for its DNS report (ADR-095).
    pub fn view(&self) -> Option<ResolverView> {
        self.handle.as_ref().map(ResolverHandle::view)
    }

    /// Whether the resolver's tasks and the zone feeder are alive.
    pub fn tasks_alive(&self) -> bool {
        !self.feeder.is_finished()
            && self
                .handle
                .as_ref()
                .is_some_and(|handle| handle.status().tasks_alive)
    }

    pub async fn shutdown(mut self) {
        self.feeder.abort();
        let _ = (&mut self.feeder).await;
        if let Some(handle) = self.handle.take() {
            handle.shutdown().await;
        }
    }
}

/// Why the control plane cannot serve cluster DNS on `gateway`, the app
/// network's gateway its containers query, or `None` when it can try.
///
/// The resolver must listen on that address, so it has to be one of this
/// machine's own. It is not when Docker runs in a VM (as it does on a Mac)
/// or on another host: the bridge, and its gateway,
/// live there. Binding fails the same way on every attempt, so this is told
/// apart from an outage up front. Only "address not available" counts; any
/// other error is left to the resolver start, which reports it.
pub fn control_plane_resolver_unsupported(gateway: IpAddr) -> Option<String> {
    let probe = std::net::UdpSocket::bind(SocketAddr::new(gateway, 0)).map(drop);
    unsupported_reason(gateway, &probe, cfg!(target_os = "macos"))
}

fn unsupported_reason(gateway: IpAddr, probe: &std::io::Result<()>, macos: bool) -> Option<String> {
    let error = probe.as_ref().err()?;
    if error.kind() != std::io::ErrorKind::AddrNotAvailable {
        return None;
    }
    let where_docker_runs = if macos {
        "Docker runs in a Linux VM on this Mac"
    } else {
        "Docker runs in a VM or on another host"
    };
    Some(format!(
        "{where_docker_runs}, so the app network's gateway {gateway} is not an address of \
         this machine and the control plane cannot answer DNS there. Apps on the control \
         plane use Docker's own DNS and cannot reach other services by their *.temps.local \
         names; apps on workers are not affected"
    ))
}

/// Whether a resolver answers its readiness marker at `address`. See
/// [`temps_node_dns::probe::probe_resolver`].
pub async fn probe_control_plane_resolver(address: SocketAddr) -> bool {
    temps_node_dns::probe::probe_resolver(address).await
}

/// `service_endpoints::Model` is field-identical to the resolver's wire
/// `ZoneRecord` (the same row the HTTP sync serialises for workers).
fn to_zone_record(m: service_endpoints::Model) -> ZoneRecord {
    ZoneRecord {
        id: m.id,
        fqdn: m.fqdn,
        record_type: m.record_type,
        target_ip: m.target_ip,
        target_port: m.target_port,
        ttl: m.ttl,
        owner_kind: m.owner_kind,
        owner_id: m.owner_id,
        node_id: m.node_id,
        generation: m.generation,
    }
}

/// Start the control-plane DNS resolver bound on `bridge_gateway:53`, fed
/// directly from `service_endpoints`. The caller owns the returned listener
/// and must shut it down before binding a replacement gateway.
///
/// `policy` is node 0's network policy view, kept current by its enforcer;
/// with it, restricted workloads only resolve the names their rules allow.
/// `observer` counts and logs what the resolver answers (ADR-095); pass the
/// same one to every restart.
///
/// `serving_gateway` holds the gateway while the control plane's internal
/// proxy serves there (the publisher's slot, ADR-104 D3). The feeder reads it
/// on every pass, so environment names stop pointing at this gateway as soon
/// as its proxy stops, not when the resolver is next restarted.
pub async fn start_control_plane_resolver(
    db: Arc<DatabaseConnection>,
    bridge_gateway: IpAddr,
    snapshot_dir: PathBuf,
    policy: Option<DnsPolicySlot>,
    observer: Option<Arc<DnsObserver>>,
    serving_gateway: Option<OverlayDnsSlot>,
) -> Option<ControlPlaneResolver> {
    // node_id 0 is conventional for the control plane; the DB-direct feeder
    // ignores it (it serves the full zone, with environment names narrowed to
    // the control plane's own records, `node_id` NULL). `new_local_feed`
    // binds ONLY the bridge gateway (not 127.0.0.53, which systemd-resolved owns)
    // and disables the HTTP sync loop.
    let config = ResolverConfig::new_local_feed(0, bridge_gateway, snapshot_dir);
    start_resolver(db, config, policy, observer, serving_gateway).await
}

/// Configurable entrypoint used by integration tests and alternate proxy
/// compositions. Production uses [`start_control_plane_resolver`], which pins
/// the Docker bridge address and DNS port 53.
pub async fn start_control_plane_resolver_with_config(
    db: Arc<DatabaseConnection>,
    config: ResolverConfig,
) -> Option<ControlPlaneResolver> {
    start_resolver(db, config, None, None, None).await
}

/// The gateway the control plane's internal proxy serves now, or `None`
/// (nothing serving, or a poisoned slot). A resolver started without a slot
/// (no internal proxy to follow, or the entry point for tests and alternate
/// proxies) keeps the gateway it listens on, as before slots existed.
fn serving_now(slot: Option<&OverlayDnsSlot>, listen_gateway: IpAddr) -> Option<IpAddr> {
    let Some(slot) = slot else {
        return Some(listen_gateway);
    };
    match slot.read() {
        Ok(gateway) => *gateway,
        Err(_) => {
            warn!("the control plane's internal names slot is poisoned; answering as if its proxy were not serving");
            None
        }
    }
}

/// The zone the control-plane resolver serves: environment names narrowed
/// to its own proxy while `serving` is its gateway, and the workers'
/// addresses otherwise, leaving out the `silent` ones while another worker
/// has the name (ADR-104 D9).
fn control_plane_view(
    records: Vec<service_endpoints::Model>,
    serving: Option<IpAddr>,
    silent: &[i32],
) -> Vec<ZoneRecord> {
    scope_internal_names(
        records,
        ResolverScope::ControlPlane { gateway: serving },
        silent,
    )
    .into_iter()
    .map(to_zone_record)
    .collect()
}

async fn start_resolver(
    db: Arc<DatabaseConnection>,
    config: ResolverConfig,
    policy: Option<DnsPolicySlot>,
    observer: Option<Arc<DnsObserver>>,
    serving_gateway: Option<OverlayDnsSlot>,
) -> Option<ControlPlaneResolver> {
    let listen_address = *config.listen_addrs.first()?;
    let bridge_gateway = listen_address.ip();
    let handle = match ResolverHandle::start_observed(config, policy, observer).await {
        Ok(h) => h,
        Err(e) => {
            warn!(
                error = %e,
                bridge = %bridge_gateway,
                "control-plane DNS resolver unavailable; containers will use Docker embedded DNS"
            );
            return None;
        }
    };
    if !probe_control_plane_resolver(listen_address).await {
        warn!(address = %listen_address, "Control-plane DNS readiness probe failed; stopping resolver before retry");
        handle.shutdown().await;
        return None;
    }
    info!(
        bridge = %bridge_gateway,
        "control-plane DNS resolver listening (*.temps.local served locally)"
    );

    let registry = DnsRegistry::new(db);
    let zone = handle.zone.clone();

    // Keep ownership with the caller so gateway reconciliation can shut down
    // both the feeder and the bound DNS listener.
    let feeder = tokio::spawn(async move {
        // What the zone was last built from: the registry generation, the
        // gateway the proxy served and the workers that stopped sending
        // heartbeats. Any changing rebuilds it.
        let mut applied: Option<(i64, Option<IpAddr>, Vec<i32>)> = None;
        // The last silent set read, kept while the database is unreachable.
        let mut silent: Vec<i32> = Vec::new();
        let watching_since = temps_core::node_liveness::process_watching_since();
        // The last zone read, so a change of serving gateway is applied
        // while the database is unreachable too.
        let mut last_read: Option<(i64, Vec<service_endpoints::Model>)> = None;
        loop {
            let serving = serving_now(serving_gateway.as_ref(), bridge_gateway);
            match registry.get_full_zone().await {
                Ok(snapshot) => last_read = Some((snapshot.generation, snapshot.records)),
                Err(e) => {
                    warn!(
                        error = %e,
                        "control-plane DNS zone refresh failed; serving the last zone read"
                    );
                }
            }
            match registry.silent_worker_ids(watching_since).await {
                Ok(read) => silent = read,
                Err(e) => warn!(
                    error = %e,
                    "could not read which workers stopped sending heartbeats; keeping the last set read"
                ),
            }
            if let Some((generation, records)) = &last_read {
                let built_from = (*generation, serving, silent.clone());
                if applied.as_ref() != Some(&built_from) {
                    // The control plane's containers get its own internal
                    // proxy for environment names while it serves (ADR-104
                    // D9, D10).
                    zone.replace(
                        *generation,
                        control_plane_view(records.clone(), serving, &silent),
                    );
                    applied = Some(built_from);
                }
            }
            tokio::time::sleep(FEED_INTERVAL).await;
        }
    });

    Some(ControlPlaneResolver {
        handle: Some(handle),
        feeder,
        gateway: bridge_gateway,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: i64, fqdn: &str, ip: &str, node_id: Option<i32>) -> service_endpoints::Model {
        service_endpoints::Model {
            id,
            fqdn: fqdn.into(),
            record_type: "A".into(),
            target_ip: Some(ip.into()),
            target_port: Some(80),
            ttl: 10,
            owner_kind: "environment".into(),
            owner_id: 7,
            node_id,
            generation: 1,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn addresses(view: &[ZoneRecord]) -> Vec<String> {
        view.iter()
            .filter_map(|record| record.target_ip.clone())
            .collect()
    }

    /// A worker bridge at the control plane's gateway address: its record is
    /// the control plane's own only while the control plane's proxy serves
    /// there. Once it stops, its containers get the workers again instead of
    /// an address nothing serves.
    #[test]
    fn the_view_follows_whether_the_control_plane_proxy_serves() {
        let gateway: IpAddr = "172.20.0.1".parse().unwrap();
        let zone = || {
            vec![
                record(1, "production.shop.temps.local", "172.20.0.1", Some(3)),
                record(2, "production.shop.temps.local", "10.206.0.1", Some(4)),
            ]
        };
        assert_eq!(
            addresses(&control_plane_view(zone(), Some(gateway), &[])),
            ["172.20.0.1"]
        );
        assert_eq!(
            addresses(&control_plane_view(zone(), None, &[])),
            ["172.20.0.1", "10.206.0.1"]
        );
    }

    /// A control-plane resolver on an ephemeral loopback port, scoped by
    /// `serving`.
    async fn start_test_resolver(
        db: Arc<DatabaseConnection>,
        serving: OverlayDnsSlot,
    ) -> (ControlPlaneResolver, SocketAddr) {
        let reservation = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve test port");
        let address = reservation.local_addr().expect("test address");
        drop(reservation);
        let mut config = ResolverConfig::new_local_feed(
            0,
            address.ip(),
            std::env::temp_dir().join(format!("temps-cp-dns-serving-{}", uuid::Uuid::new_v4())),
        );
        config.listen_addrs = vec![address];
        config.upstream_resolvers.clear();
        let resolver = start_resolver(db, config, None, None, Some(serving))
            .await
            .expect("resolver starts");
        (resolver, address)
    }

    /// Ask the resolver at `address` for `fqdn` until it answers exactly
    /// `expected` (sorted), across several feeder passes.
    async fn answer_becomes(address: SocketAddr, fqdn: &str, expected: Vec<&'static str>) {
        use hickory_resolver::config::{
            NameServerConfig, ResolveHosts, ResolverConfig as ClientConfig, ResolverOpts,
        };
        use hickory_resolver::net::runtime::TokioRuntimeProvider;

        let mut client_config = ClientConfig::default();
        let mut name_server = NameServerConfig::udp(address.ip());
        if let Some(connection) = name_server.connections.first_mut() {
            connection.port = address.port();
        }
        client_config.add_name_server(name_server);
        let mut options = ResolverOpts::default();
        options.use_hosts_file = ResolveHosts::Never;
        options.attempts = 1;
        options.timeout = Duration::from_secs(2);
        options.cache_size = 0;
        let client = hickory_resolver::TokioResolver::builder_with_config(
            client_config,
            TokioRuntimeProvider::default(),
        )
        .with_options(options)
        .build()
        .expect("test DNS client");
        let mut last = Vec::new();
        // The feeder passes every FEED_INTERVAL (1 s): allow several.
        for _ in 0..50 {
            if let Ok(answer) = client.lookup_ip(format!("{fqdn}.")).await {
                let mut ips: Vec<String> = answer.iter().map(|ip| ip.to_string()).collect();
                ips.sort();
                if ips == expected {
                    return;
                }
                last = ips;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("the resolver kept answering {last:?}, expected {expected:?}");
    }

    /// The control plane's own record at a gateway no worker shares: while
    /// its proxy serves, only it is answered; once it stops, the workers
    /// are, not the stopped gateway.
    #[test]
    fn a_stopped_control_plane_gateway_of_its_own_is_not_answered() {
        let gateway: IpAddr = "172.30.0.1".parse().unwrap();
        let zone = || {
            vec![
                record(1, "production.shop.temps.local", "172.30.0.1", None),
                record(2, "production.shop.temps.local", "10.206.0.1", Some(3)),
                record(3, "production.shop.temps.local", "10.206.1.1", Some(4)),
            ]
        };
        assert_eq!(
            addresses(&control_plane_view(zone(), Some(gateway), &[])),
            ["172.30.0.1"]
        );
        assert_eq!(
            addresses(&control_plane_view(zone(), None, &[])),
            ["10.206.0.1", "10.206.1.1"]
        );
    }

    /// The database goes away after the first read and the proxy then
    /// stops: the resolver re-scopes the zone it last read, instead of
    /// answering the stopped gateway for the whole outage.
    #[tokio::test]
    async fn the_serving_gateway_is_followed_while_the_database_is_down() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase, Value};
        use std::collections::BTreeMap;

        let fqdn = "production.shop.temps.local";
        let gateway: IpAddr = "172.30.0.1".parse().unwrap();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "current".to_string(),
                Value::BigInt(Some(4)),
            )])]])
            .append_query_results([vec![
                record(1, fqdn, "172.30.0.1", None),
                record(2, fqdn, "10.206.0.1", Some(3)),
            ]])
            .append_query_errors((0..200).map(|_| DbErr::Custom("connection refused".into())))
            .into_connection();
        let serving: OverlayDnsSlot = Arc::new(std::sync::RwLock::new(Some(gateway)));
        let (resolver, address) = start_test_resolver(Arc::new(db), serving.clone()).await;
        answer_becomes(address, fqdn, vec!["172.30.0.1"]).await;
        *serving.write().unwrap() = None;
        answer_becomes(address, fqdn, vec!["10.206.0.1"]).await;
        resolver.shutdown().await;
    }

    #[test]
    fn the_serving_gateway_is_read_from_the_slot_on_every_call() {
        let gateway: IpAddr = "172.20.0.1".parse().unwrap();
        let slot: OverlayDnsSlot = Arc::new(std::sync::RwLock::new(Some(gateway)));
        let listen: IpAddr = "172.18.0.1".parse().unwrap();
        assert_eq!(serving_now(Some(&slot), listen), Some(gateway));
        *slot.write().unwrap() = None;
        assert_eq!(serving_now(Some(&slot), listen), None);
        // Without a slot, the gateway it listens on, as before slots existed.
        assert_eq!(serving_now(None, listen), Some(listen));
    }

    /// The running feeder, not just the view function: with the registry
    /// generation unchanged, clearing the serving slot (the control plane's
    /// proxy stopped) must make the live resolver answer the workers'
    /// addresses again, and setting it back must narrow the answer again.
    #[tokio::test]
    async fn the_running_feeder_rescopes_when_the_proxy_stops_serving() {
        use crate::services::{EndpointDraft, OwnerKind, RecordType};
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::nodes;

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = chrono::Utc::now();
        let mut workers = Vec::new();
        for name in ["worker-a", "worker-b"] {
            let node = nodes::ActiveModel {
                name: Set(name.to_string()),
                token_hash: Set("unused".to_string()),
                token_encrypted: Set(None),
                address: Set("https://127.0.0.1:1".to_string()),
                private_address: Set("127.0.0.1".to_string()),
                role: Set("worker".to_string()),
                status: Set("online".to_string()),
                labels: Set(serde_json::json!({})),
                capacity: Set(serde_json::json!({})),
                dns_resolver_consecutive_failures: Set(0),
                build_limits: Set(None),
                public_ingress_enabled: Set(false),
                public_ingress_unsupported_reasons: Set(serde_json::json!([])),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            workers.push(node.id);
        }
        // Worker A's bridge shares the control plane's gateway address.
        let gateway: IpAddr = "172.20.0.1".parse().unwrap();
        let fqdn = "production.shop.temps.local";
        let drafts: Vec<EndpointDraft> = [(workers[0], "172.20.0.1"), (workers[1], "10.206.0.1")]
            .into_iter()
            .map(|(node, ip)| EndpointDraft {
                fqdn: fqdn.into(),
                record_type: RecordType::A,
                target_ip: Some(ip.into()),
                target_port: Some(80),
                ttl: 10,
                owner_kind: OwnerKind::Deployment,
                owner_id: 7,
                node_id: Some(node),
            })
            .collect();
        DnsRegistry::new(db.clone())
            .replace_endpoints_for_owner(OwnerKind::Deployment, 7, &drafts)
            .await
            .unwrap();

        let serving: OverlayDnsSlot = Arc::new(std::sync::RwLock::new(Some(gateway)));
        let (resolver, address) = start_test_resolver(db, serving.clone()).await;
        let answer_becomes = |expected: Vec<&'static str>| answer_becomes(address, fqdn, expected);

        answer_becomes(vec!["172.20.0.1"]).await;
        *serving.write().unwrap() = None;
        answer_becomes(vec!["10.206.0.1", "172.20.0.1"]).await;
        *serving.write().unwrap() = Some(gateway);
        answer_becomes(vec!["172.20.0.1"]).await;
        resolver.shutdown().await;
    }

    #[test]
    fn a_gateway_that_is_not_on_this_machine_is_unsupported() {
        // TEST-NET-1 (RFC 5737) is never assigned to a local interface.
        let elsewhere: IpAddr = "192.0.2.1".parse().unwrap();
        let reason = control_plane_resolver_unsupported(elsewhere).expect("unsupported");
        assert!(reason.contains("192.0.2.1"), "{reason}");
        assert!(
            reason.contains("not an address of this machine"),
            "{reason}"
        );
        assert!(
            reason.contains("apps on workers are not affected"),
            "{reason}"
        );

        let here: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(control_plane_resolver_unsupported(here), None);
    }

    #[test]
    fn only_an_unavailable_address_counts_and_a_mac_is_named() {
        let gateway: IpAddr = "172.20.0.1".parse().unwrap();
        let unavailable = Err(std::io::Error::from(std::io::ErrorKind::AddrNotAvailable));
        let mac = unsupported_reason(gateway, &unavailable, true).expect("unsupported");
        assert!(
            mac.starts_with("Docker runs in a Linux VM on this Mac"),
            "{mac}"
        );
        let other = unsupported_reason(gateway, &unavailable, false).expect("unsupported");
        assert!(
            other.starts_with("Docker runs in a VM or on another host"),
            "{other}"
        );

        let denied = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(unsupported_reason(gateway, &denied, true), None);
        assert_eq!(unsupported_reason(gateway, &Ok(()), true), None);
    }
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::service_endpoints;

    #[tokio::test]
    async fn managed_resolver_shutdown_releases_udp_and_tcp_listeners() {
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve test port");
        let address = reservation.local_addr().expect("test address");
        drop(reservation);
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let mut config = ResolverConfig::new_local_feed(
            0,
            address.ip(),
            std::env::temp_dir().join(format!("temps-cp-dns-shutdown-{}", uuid::Uuid::new_v4())),
        );
        config.listen_addrs = vec![address];
        config.upstream_resolvers.clear();

        let first = start_control_plane_resolver_with_config(db.clone(), config.clone())
            .await
            .expect("first resolver starts");
        assert!(
            start_control_plane_resolver_with_config(db.clone(), config.clone())
                .await
                .is_none(),
            "second resolver cannot bind occupied port"
        );
        first.shutdown().await;
        let restarted = start_control_plane_resolver_with_config(db, config)
            .await
            .expect("resolver restarts after shutdown");
        restarted.shutdown().await;
    }

    /// The resolver must answer from the very slot it was started with,
    /// which is the one the node's enforcer writes: a restriction stored
    /// there after start changes the next answer.
    #[tokio::test]
    async fn the_resolver_answers_from_the_policy_slot_it_was_given() {
        use hickory_resolver::config::{
            NameServerConfig, ResolveHosts, ResolverConfig as ClientConfig, ResolverOpts,
        };
        use hickory_resolver::net::runtime::TokioRuntimeProvider;
        use temps_workload::{WorkloadKind, WorkloadRef};
        use temps_workload_netpol::{DnsPolicy, IdentityMap, Profile, WorkloadPolicy};

        let reservation = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve test port");
        let address = reservation.local_addr().expect("test address");
        drop(reservation);
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let mut config = ResolverConfig::new_local_feed(
            0,
            address.ip(),
            std::env::temp_dir().join(format!("temps-cp-dns-policy-{}", uuid::Uuid::new_v4())),
        );
        config.listen_addrs = vec![address];
        config.upstream_resolvers.clear();

        let slot = temps_node_dns::open_dns_policy_slot();
        let observer = DnsObserver::spawn();
        let resolver = start_resolver(db, config, Some(slot.clone()), Some(observer.clone()), None)
            .await
            .expect("resolver starts");
        // The mock database has no rows, so the feeder never replaces this.
        let handle = resolver.handle.as_ref().expect("running resolver");
        handle.zone.replace(
            1,
            vec![to_zone_record(model("A", Some("10.202.0.9"), None))],
        );

        let mut client_config = ClientConfig::default();
        let mut name_server = NameServerConfig::udp(address.ip());
        if let Some(connection) = name_server.connections.first_mut() {
            connection.port = address.port();
        }
        client_config.add_name_server(name_server);
        let mut options = ResolverOpts::default();
        options.use_hosts_file = ResolveHosts::Never;
        options.attempts = 1;
        options.timeout = std::time::Duration::from_secs(2);
        options.cache_size = 0;
        let client = hickory_resolver::TokioResolver::builder_with_config(
            client_config,
            TokioRuntimeProvider::default(),
        )
        .with_options(options)
        .build()
        .expect("test DNS client");

        let open = client.lookup_ip("api.production.temps.local.").await;
        assert!(open.is_ok(), "an open source resolves the name: {open:?}");
        // The observer it was given counts the answer as an internal name
        // (ADR-095), just after the response is sent.
        let mut counted = observer.snapshot(None, None).counters;
        for _ in 0..50 {
            if counted.internal.noerror >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            counted = observer.snapshot(None, None).counters;
        }
        assert!(
            counted.internal.noerror >= 1,
            "the A answer is counted: {counted:?}"
        );
        assert_eq!(counted.external.total(), 0, "nothing was forwarded");

        // The client asks from 127.0.0.1: make that a restricted workload
        // with no rules, so it may resolve nothing.
        let sandbox = WorkloadRef::new(WorkloadKind::Sandbox, 1);
        slot.store(Arc::new(DnsPolicy::build(
            &[WorkloadPolicy {
                subject: sandbox,
                egress: Profile::Restricted,
                ingress: Profile::Open,
                rules: vec![],
            }],
            &IdentityMap::new().with(sandbox, std::net::Ipv4Addr::LOCALHOST.into()),
            &[],
            &[],
        )));
        let restricted = client.lookup_ip("api.production.temps.local.").await;
        assert!(
            restricted.is_err(),
            "a restricted source with no rules gets no answer: {restricted:?}"
        );
        resolver.shutdown().await;
    }

    fn model(
        record_type: &str,
        target_ip: Option<&str>,
        target_port: Option<i32>,
    ) -> service_endpoints::Model {
        let now = chrono::Utc::now();
        service_endpoints::Model {
            id: 7,
            fqdn: "api.production.temps.local".into(),
            record_type: record_type.into(),
            target_ip: target_ip.map(str::to_string),
            target_port,
            ttl: 45,
            owner_kind: "service_member".into(),
            owner_id: 31,
            node_id: Some(2),
            generation: 99,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn to_zone_record_copies_every_dns_field() {
        let m = model("A", Some("172.20.3.9"), Some(8080));
        let z = to_zone_record(m.clone());
        // Every field the resolver serves must survive the mapping verbatim.
        assert_eq!(z.id, m.id);
        assert_eq!(z.fqdn, m.fqdn);
        assert_eq!(z.record_type, m.record_type);
        assert_eq!(z.target_ip, m.target_ip);
        assert_eq!(z.target_port, m.target_port);
        assert_eq!(z.ttl, m.ttl);
        assert_eq!(z.owner_kind, m.owner_kind);
        assert_eq!(z.owner_id, m.owner_id);
        assert_eq!(z.node_id, m.node_id);
        assert_eq!(z.generation, m.generation);
        // And the result is consumable by the resolver's own accessors.
        assert_eq!(z.ip().unwrap().unwrap().to_string(), "172.20.3.9");
    }

    #[test]
    fn to_zone_record_preserves_none_and_cname_shape() {
        let z = to_zone_record(model("CNAME", Some("target.temps.local"), None));
        assert_eq!(z.record_type, "CNAME");
        assert_eq!(z.target_port, None);
        assert_eq!(z.cname_target(), Some("target.temps.local"));
        assert!(z.ip().unwrap().is_none(), "CNAME has no IP");
    }
}
