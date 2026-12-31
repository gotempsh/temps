// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [`ResolverHandle`] — the public face of the per-node DNS resolver.
//!
//! `ResolverHandle::start(config)` does the whole job:
//!
//! 1. Build the [`ZoneStore`], hydrate it from `<snapshot_dir>/zone.json`
//!    so the resolver answers from disk *before* the first sync round.
//! 2. Bind UDP + TCP listeners on each `listen_addr`.
//! 3. Spawn the [`SyncClient`] long-poll loop — only once every listener is
//!    bound, so a bind failure returns `Err` without leaving an orphaned,
//!    never-notified sync task running.
//! 4. Run a Hickory `ServerFuture` driving [`ZoneAuthority`].
//!
//! `ResolverHandle::shutdown()` stops all child tasks and awaits them.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use hickory_proto::rr::{Name, RecordType};
use hickory_server::net::runtime::Time;
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo, Server};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::authority::ZoneAuthority;
use crate::config::ResolverConfig;
use crate::error::ResolverError;
use crate::observe::{DnsObserver, DnsResolverState};
use crate::resolve::ResolveAnswer;
use crate::sync_client::{SyncClient, SyncStatus};
use crate::upstream::UpstreamResolver;
use crate::zone_store::ZoneStore;

/// TCP idle timeout. Hickory closes idle connections after this. 5 s is the
/// hickory examples default; we don't expect high TCP query volume since
/// most DNS traffic is UDP.
const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Pending TCP connections the kernel queues per listener.
const TCP_BACKLOG: i32 = 1024;

/// A UDP socket on `addr`. With `share`, it shares the address with other
/// sockets of the same user (`SO_REUSEPORT`): the agent's resolver and the
/// node's standby resolver ([`crate::standby`]) both bind the bridge
/// address; while the agent is down the standby answers, and when the agent
/// comes back it binds next to the standby before the standby lets go, so no
/// query finds the address unbound. Only another process of this user can
/// join the group; a foreign resolver on the address still fails the bind.
/// Without `share` ([`ResolverConfig::share_address`]), any other socket on
/// the address fails the bind.
fn bind_udp(addr: SocketAddr, share: bool) -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    #[cfg(unix)]
    socket.set_reuse_port(share)?;
    #[cfg(not(unix))]
    let _ = share;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    UdpSocket::from_std(socket.into())
}

/// [`bind_udp`] for the TCP listener.
fn bind_tcp(addr: SocketAddr, share: bool) -> std::io::Result<TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(share)?;
    #[cfg(not(unix))]
    let _ = share;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(TCP_BACKLOG)?;
    TcpListener::from_std(socket.into())
}

/// Snapshot of resolver health, for the agent heartbeat and any local
/// troubleshooting surface (see `ResolverHandle::status`).
#[derive(Debug, Clone)]
pub struct ResolverStatus {
    /// `false` means one of the sync or DNS server tasks has exited —
    /// crashed, panicked, or otherwise stopped — while the handle is still
    /// held. A healthy resolver never observes this; it's the signal the
    /// agent's sync loop uses to decide to respawn.
    pub tasks_alive: bool,
    pub sync: SyncStatus,
    /// Number of records currently served (from the last successful sync,
    /// or from the on-disk snapshot if the resolver hasn't synced yet).
    pub record_count: usize,
    pub zone_generation: i64,
}

/// The server owns its handler; the handle keeps the same authority to
/// answer test resolutions in-process ([`ResolverHandle::resolve_as`]).
struct SharedAuthority(Arc<ZoneAuthority>);

#[async_trait::async_trait]
impl RequestHandler for SharedAuthority {
    async fn handle_request<R: ResponseHandler, T: Time>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        self.0
            .handle_request::<R, T>(request, response_handle)
            .await
    }
}

/// A cheap, cloneable view of a running resolver for whoever reports on
/// it (ADR-095): its state and in-process test resolution, without owning
/// its lifecycle. Reads go to the live zone and sync status.
#[derive(Clone)]
pub struct ResolverView {
    authority: Arc<ZoneAuthority>,
    zone: Arc<ZoneStore>,
    sync_status: Arc<RwLock<SyncStatus>>,
    listen_addrs: Vec<SocketAddr>,
    /// The zone is fed locally (the control plane's resolver), not synced.
    local_feed: bool,
}

impl ResolverView {
    /// The resolver's state, in the shape a DNS report carries.
    /// `tasks_alive` comes from the handle's owner.
    pub fn state(&self, tasks_alive: bool) -> DnsResolverState {
        let snapshot = self.zone.snapshot();
        let sync = self
            .sync_status
            .read()
            .map(|s| s.clone())
            .unwrap_or_default();
        let last_sync_age_secs = if self.local_feed {
            None
        } else {
            sync.last_success_at.map(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .map_or(0, |age| age.as_secs())
            })
        };
        DnsResolverState {
            running: true,
            tasks_alive,
            listen_addrs: self.listen_addrs.iter().map(ToString::to_string).collect(),
            zone_generation: snapshot.generation(),
            record_count: u64::try_from(snapshot.records().len()).unwrap_or(u64::MAX),
            last_sync_age_secs,
            consecutive_sync_failures: sync.consecutive_failures,
            last_error: sync.last_error,
        }
    }

    /// The first address the resolver listens on.
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.listen_addrs.first().copied()
    }

    /// Answer a test resolution as this resolver would answer `source`
    /// (ADR-095 §5). Not counted or logged.
    pub async fn resolve_as(
        &self,
        source: IpAddr,
        name: Name,
        qtype: RecordType,
    ) -> Result<ResolveAnswer, ResolverError> {
        self.authority.resolve_as(source, name, qtype).await
    }
}

pub struct ResolverHandle {
    pub zone: Arc<ZoneStore>,
    view: ResolverView,
    /// What a standby needs to answer in this resolver's place.
    #[cfg(unix)]
    standby: crate::standby::StandbyConfig,
    shutdown: Arc<Notify>,
    sync_task: JoinHandle<()>,
    server_task: JoinHandle<()>,
    sync_status: Arc<RwLock<SyncStatus>>,
    liveness: ResolverLiveness,
}

/// Whether a resolver's tasks are all still running, readable without the
/// handle: one atomic load. Cleared when any task stops for any reason
/// (returned, panicked or aborted, including by
/// [`ResolverHandle::shutdown`]) and never set again; a restarted resolver
/// has a new one. The standby link watches it, so a resolver that dies
/// hands DNS to the standby even when nothing else notices.
#[derive(Debug, Clone)]
pub struct ResolverLiveness(Arc<AtomicBool>);

impl ResolverLiveness {
    pub fn is_alive(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Whether `self` and `other` watch the same resolver.
    pub fn same_resolver(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// A token a task holds: dropping it, however the task ends, clears
    /// liveness.
    fn guard(&self) -> LivenessGuard {
        LivenessGuard(self.0.clone())
    }

    /// A liveness that stays alive until [`ResolverLiveness::mark_dead`],
    /// for resolvers whose tasks this crate does not own (tests).
    pub fn manual() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    /// Clear it by hand (see [`ResolverLiveness::manual`]).
    pub fn mark_dead(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Two livenesses are equal when they watch the same resolver.
impl PartialEq for ResolverLiveness {
    fn eq(&self, other: &Self) -> bool {
        self.same_resolver(other)
    }
}

impl Eq for ResolverLiveness {}

struct LivenessGuard(Arc<AtomicBool>);

impl Drop for LivenessGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Drop for ResolverHandle {
    fn drop(&mut self) {
        // Dropping a JoinHandle detaches its task. A cancelled startup future
        // must instead release bound UDP/TCP sockets before a retry binds them.
        self.sync_task.abort();
        self.server_task.abort();
    }
}

impl ResolverHandle {
    /// Boot the resolver. Returns once UDP + TCP sockets are bound and the
    /// sync loop is running. The first sync round may not have completed
    /// yet — but the disk snapshot (if any) is already serving.
    pub async fn start(config: ResolverConfig) -> Result<Self, ResolverError> {
        Self::start_with_policy(config, None).await
    }

    /// [`ResolverHandle::start`], answering restricted workloads from
    /// `policy` (see [`ZoneAuthority::with_policy`]).
    pub async fn start_with_policy(
        config: ResolverConfig,
        policy: Option<crate::DnsPolicySlot>,
    ) -> Result<Self, ResolverError> {
        Self::start_observed(config, policy, None).await
    }

    /// [`ResolverHandle::start_with_policy`], recording every answered
    /// query into `observer` (ADR-095). Pass the same observer to every
    /// restart, so the counters and the query log survive it.
    pub async fn start_observed(
        config: ResolverConfig,
        policy: Option<crate::DnsPolicySlot>,
        observer: Option<Arc<DnsObserver>>,
    ) -> Result<Self, ResolverError> {
        let zone = Arc::new(ZoneStore::new(config.snapshot_path()));
        zone.load_from_disk();

        let shutdown = Arc::new(Notify::new());
        let sync_status = Arc::new(RwLock::new(SyncStatus::default()));

        // ----- Upstream forwarder -----
        // Built once per resolver. `None` means the operator has
        // configured an empty upstream pool — strict authoritative
        // mode, where outside-zone queries fall through to NXDOMAIN.
        let upstream =
            UpstreamResolver::new(&config.upstream_resolvers, &config.added_public_resolvers)
                .map(Arc::new);
        if let Some(_u) = &upstream {
            info!(
                upstreams = ?config.upstream_resolvers,
                "DNS recursive forwarder enabled"
            );
        } else {
            info!("DNS recursive forwarder disabled (empty upstream list)");
        }

        // ----- DNS server -----
        let mut authority = ZoneAuthority::new(zone.clone());
        if config.standby {
            authority = authority.as_standby();
        }
        if let Some(upstream) = upstream {
            authority = authority.with_upstream(upstream);
        }
        if let Some(policy) = policy {
            authority = authority.with_policy(policy);
        }
        if let Some(observer) = observer {
            authority = authority.with_observer(observer);
        }
        let authority = Arc::new(authority);
        let mut server = Server::new(SharedAuthority(authority.clone()));

        for addr in &config.listen_addrs {
            let udp = bind_udp(*addr, config.share_address).map_err(|source| {
                ResolverError::UdpBindFailed {
                    addr: *addr,
                    source,
                }
            })?;
            server.register_socket(udp);

            let tcp = bind_tcp(*addr, config.share_address).map_err(|source| {
                ResolverError::TcpBindFailed {
                    addr: *addr,
                    source,
                }
            })?;
            // 65535 = the maximum DNS-over-TCP message size (2-byte length
            // prefix), so a single response never has to be split.
            server.register_listener(tcp, TCP_IDLE_TIMEOUT, u16::MAX as usize);
        }

        // Do not announce individual listeners until every requested UDP/TCP
        // bind has succeeded. Otherwise an error on a later address leaves a
        // misleading "listening" line immediately before startup aborts.
        for addr in &config.listen_addrs {
            info!(%addr, "DNS resolver listening (UDP + TCP)");
        }

        // ----- Sync loop -----
        // Spawned only after every listener above is bound. Before this PR
        // callers only invoked `start()` once per agent lifetime, so an
        // orphaned sync task on a failed bind leaked at most once; the
        // per-tick reconciliation added in ADR-024's self-healing follow-up
        // retries `start()` on every sync tick, which would otherwise spawn
        // one more never-notified poller per retry (the caller's `shutdown`
        // clone is dropped on early return, but the task's own clone keeps
        // it looping forever, hammering the control plane's DNS change feed).
        //
        // Worker nodes long-poll the control plane over HTTP. In control-plane
        // mode (`disable_sync`, ADR-024) the caller owns the `ZoneStore` and
        // feeds it directly from the local `service_endpoints` DB, so we skip
        // the HTTP sync entirely and just park a task on `shutdown` to keep the
        // handle's shape (and `shutdown()` semantics) unchanged. Status stays
        // at its `Default` (never-synced) value in this mode — callers should
        // read `disable_sync`/local-mode context separately rather than treat
        // that as a health signal.
        // Cleared the moment either task stops for any reason (returned,
        // panicked, aborted): what the standby link watches.
        let liveness = ResolverLiveness(Arc::new(AtomicBool::new(true)));
        let sync_alive = liveness.guard();
        let sync_task = if config.disable_sync {
            let sd = shutdown.clone();
            tokio::spawn(async move {
                let _alive = sync_alive;
                sd.notified().await;
            })
        } else {
            let sync_client = SyncClient::new(
                config.clone(),
                zone.clone(),
                shutdown.clone(),
                sync_status.clone(),
            )?;
            tokio::spawn(async move {
                let _alive = sync_alive;
                sync_client.run().await
            })
        };

        let shutdown_for_server = shutdown.clone();
        let server_alive = liveness.guard();
        let server_task = tokio::spawn(async move {
            let _alive = server_alive;
            tokio::select! {
                res = server.block_until_done() => {
                    if let Err(e) = res {
                        warn!(error = %e, "DNS server exited with error");
                    }
                }
                _ = shutdown_for_server.notified() => {
                    info!("DNS server shutting down");
                    // Drop `server` to close listeners. ServerFuture has no
                    // explicit shutdown() in 0.25 — drop is the supported path.
                }
            }
        });

        Ok(Self {
            liveness,
            #[cfg(unix)]
            standby: crate::standby::StandbyConfig::from_resolver(&config),
            view: ResolverView {
                authority,
                zone: zone.clone(),
                sync_status: sync_status.clone(),
                listen_addrs: config.listen_addrs.clone(),
                local_feed: config.disable_sync,
            },
            zone,
            shutdown,
            sync_task,
            server_task,
            sync_status,
        })
    }

    /// Point-in-time health snapshot. Non-blocking and cheap enough to call
    /// on every agent heartbeat: `JoinHandle::is_finished` doesn't consume
    /// the handle, and the sync status is a clone out of a short-held lock.
    pub fn status(&self) -> ResolverStatus {
        let snapshot = self.zone.snapshot();
        ResolverStatus {
            tasks_alive: self.tasks_alive(),
            sync: self
                .sync_status
                .read()
                .map(|s| s.clone())
                .unwrap_or_default(),
            record_count: snapshot.records().len(),
            zone_generation: snapshot.generation(),
        }
    }

    /// [`ResolverHandle::status`], in the shape a DNS report carries.
    pub fn state(&self) -> DnsResolverState {
        self.view.state(self.tasks_alive())
    }

    fn tasks_alive(&self) -> bool {
        !self.sync_task.is_finished() && !self.server_task.is_finished()
    }

    /// The configuration the node's standby resolver is armed with, so it
    /// answers on the same addresses, from the same snapshot, through the
    /// same upstreams when this resolver's process is gone.
    #[cfg(unix)]
    pub fn standby_config(&self) -> crate::standby::StandbyConfig {
        self.standby.clone()
    }

    /// Whether this resolver's tasks still run, readable from elsewhere
    /// (the standby link checks it every second).
    pub fn liveness(&self) -> ResolverLiveness {
        self.liveness.clone()
    }

    /// A view for reporting on this resolver (ADR-095).
    pub fn view(&self) -> ResolverView {
        self.view.clone()
    }

    /// Stop both background tasks and wait until their sockets are closed.
    /// Aborting also covers tasks that have not started polling `Notify` yet;
    /// `notify_waiters` alone could lose that notification and wait forever.
    pub async fn shutdown(mut self) {
        self.shutdown.notify_waiters();
        self.sync_task.abort();
        self.server_task.abort();
        // Don't propagate JoinError — cancellation is expected here.
        let _ = (&mut self.sync_task).await;
        let _ = (&mut self.server_task).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropping_handle_releases_bound_listener() {
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve port");
        let address = reservation.local_addr().expect("test address");
        drop(reservation);
        let mut config = ResolverConfig::new_local_feed(
            0,
            address.ip(),
            std::env::temp_dir().join(format!("temps-dns-handle-{}", std::process::id())),
        );
        config.listen_addrs = vec![address];
        config.upstream_resolvers.clear();
        let handle = ResolverHandle::start(config.clone())
            .await
            .expect("first bind");
        // A sharing resolver (SO_REUSEPORT) would bind next to a leaked
        // one; a plain bind only succeeds once nothing holds the address.
        assert!(
            std::net::UdpSocket::bind(address).is_err(),
            "a plain bind must fail while the resolver holds the address"
        );
        drop(handle);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if std::net::UdpSocket::bind(address).is_ok()
                    && std::net::TcpListener::bind(address).is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropped handle must release listener");
    }

    #[tokio::test]
    async fn liveness_clears_when_a_resolver_task_stops() {
        let dir = tempfile::tempdir().expect("snapshot dir");
        let mut config = ResolverConfig::new_local_feed(
            0,
            "127.0.0.1".parse().expect("ip"),
            dir.path().to_path_buf(),
        );
        config.listen_addrs = vec!["127.0.0.1:0".parse().expect("addr")];
        config.upstream_resolvers.clear();
        let handle = ResolverHandle::start(config).await.expect("start");
        let liveness = handle.liveness();
        assert!(liveness.is_alive());
        // A server task that dies on its own (here: aborted) clears it,
        // with the handle still held.
        handle.server_task.abort();
        tokio::time::timeout(Duration::from_secs(2), async {
            while liveness.is_alive() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("liveness clears when the server task stops");
        assert!(!handle.status().tasks_alive);
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn two_resolvers_can_share_one_address() {
        let reservation = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve port");
        let address = reservation.local_addr().expect("test address");
        drop(reservation);
        let dir = tempfile::tempdir().expect("snapshot dir");
        let mut config = ResolverConfig::new_local_feed(0, address.ip(), dir.path().to_path_buf());
        config.listen_addrs = vec![address];
        config.upstream_resolvers.clear();
        config.share_address = true;
        let first = ResolverHandle::start(config.clone())
            .await
            .expect("first bind");
        let second = ResolverHandle::start(config)
            .await
            .expect("a second resolver of this user binds the same address");
        first.shutdown().await;
        assert!(
            crate::probe::probe_resolver(address).await,
            "the remaining resolver answers on the shared address"
        );
        second.shutdown().await;
    }

    /// The control plane's resolver does not share its address: a second
    /// one fails to bind rather than splitting the address's queries, even
    /// when the one holding it does share.
    #[tokio::test]
    async fn a_resolver_that_does_not_share_its_address_keeps_it() {
        let reservation = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve port");
        let address = reservation.local_addr().expect("test address");
        drop(reservation);
        let dir = tempfile::tempdir().expect("snapshot dir");
        let mut config = ResolverConfig::new_local_feed(0, address.ip(), dir.path().to_path_buf());
        config.listen_addrs = vec![address];
        config.upstream_resolvers.clear();
        assert!(!config.share_address, "the control plane's default");
        let first = ResolverHandle::start(config.clone())
            .await
            .expect("first bind");
        let mut sharing = config.clone();
        sharing.share_address = true;
        assert!(
            ResolverHandle::start(config.clone()).await.is_err(),
            "a second resolver cannot bind an address one holds unshared"
        );
        assert!(
            ResolverHandle::start(sharing.clone()).await.is_err(),
            "nor can a sharing one join it"
        );
        first.shutdown().await;

        let shared = ResolverHandle::start(sharing).await.expect("shared bind");
        assert!(
            ResolverHandle::start(config).await.is_err(),
            "an unshared resolver cannot join a sharing one either"
        );
        shared.shutdown().await;
    }
}
