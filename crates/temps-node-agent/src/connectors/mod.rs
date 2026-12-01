// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ingress connectors on the node (ADR 058).
//!
//! The control plane says *what* to run ([`wire::NodeConnectorSpec`]); this
//! module decides *how*. A [`ConnectorDriver`] knows one way of running a
//! connector: a pinned binary as a child process, an image as a container, or
//! a connector compiled into the agent. The [`ConnectorSupervisor`] is the
//! same for all of them: it picks the first driver in the spec's preference
//! list this node supports, restarts with backoff, and reports status. No
//! driver reimplements any of that.
//!
//! Traffic reaches the node's edge through an [`EdgeHandoff`]: process and
//! container drivers forward to the loopback tunnel origin listener, which
//! trusts the provider's client-address header from loopback only.
//!
//! On a worker the supervisor binds that listener itself. The control plane
//! runs the same supervisor in-process for connectors placed on node 0
//! ([`ConnectorSupervisor::for_external_origin`], ADR-107 D2): its proxy
//! already listens on the tunnel origin, so the supervisor binds nothing.

pub mod child;
pub mod peer_process;
pub mod process;
pub mod sync;
pub mod wire;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::route_store::SharedRouteStore;
use wire::{ConnectorStatus, DriverChoice, NodeConnectorSpec};

/// How a driver runs a connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverKind {
    Process,
    Container,
    Library(String),
}

impl DriverKind {
    pub fn label(&self) -> String {
        match self {
            DriverKind::Process => "process".into(),
            DriverKind::Container => "container".into(),
            DriverKind::Library(name) => format!("library:{name}"),
        }
    }
}

/// How visitor traffic reaches the node's edge from a running connector.
pub enum EdgeHandoff {
    /// The connector forwards plain HTTP to the loopback tunnel origin
    /// listener; `client_address_header` is trusted from loopback only.
    Loopback {
        addr: SocketAddr,
        client_address_header: Option<String>,
    },
    /// A compiled-in connector hands accepted streams over directly, with the
    /// visitor's real address. Reserved for the first library driver.
    Direct(tokio::sync::mpsc::Sender<DirectConnection>),
}

pub struct DirectConnection {
    pub stream: tokio::net::TcpStream,
    pub client_address: Option<IpAddr>,
}

/// Everything a driver needs to start one connector.
pub struct ResolvedSpec {
    pub connector_id: i32,
    pub provider: String,
    pub choice: DriverChoice,
    pub secrets: std::collections::BTreeMap<String, String>,
    /// Per-connector directory for secret files and state.
    pub work_dir: PathBuf,
    /// Where downloaded artifacts are cached, by sha256.
    pub bin_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub enum ConnectorHealth {
    Starting,
    Ready {
        connections: Option<i32>,
        connector_ref: Option<String>,
    },
    Degraded(String),
    Exited(String),
}

#[async_trait]
pub trait ConnectorDriver: Send + Sync {
    fn kind(&self) -> DriverKind;

    /// Whether this driver handles `choice` at all.
    fn accepts(&self, choice: &DriverChoice) -> bool;

    /// Whether this node can run `choice` with this driver; the reason when
    /// it cannot, for the operator.
    fn available(&self, choice: &DriverChoice) -> Result<(), String>;

    async fn start(
        &self,
        spec: &ResolvedSpec,
        edge: &EdgeHandoff,
    ) -> Result<Box<dyn RunningConnector>, String>;
}

#[async_trait]
pub trait RunningConnector: Send {
    async fn health(&mut self) -> ConnectorHealth;
    async fn stop(self: Box<Self>, grace: Duration);
}

struct Running {
    revision: String,
    stop: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
    status: Arc<Mutex<ConnectorStatus>>,
}

/// Who serves the loopback tunnel origin the connectors forward to.
enum Origin {
    /// This supervisor binds it and serves the agent's routes there.
    Own(SharedRouteStore),
    /// Something else in this process already serves it: the control
    /// plane's proxy, which checks the port before handing specs over.
    External,
}

/// Where a supervisor's tunnel origins listen, and whom they admit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OriginListen {
    /// The loopback address the origins listen on and connectors forward
    /// to. The control plane's tunnel configuration names `127.0.0.1`.
    pub ip: Ipv4Addr,
    pub peers: crate::internal_proxy::OriginPeers,
}

impl Default for OriginListen {
    fn default() -> Self {
        Self {
            ip: Ipv4Addr::LOCALHOST,
            peers: crate::internal_proxy::OriginPeers::Loopback,
        }
    }
}

pub struct ConnectorSupervisor {
    drivers: Vec<Arc<dyn ConnectorDriver>>,
    data_dir: PathBuf,
    origin: Origin,
    listen: OriginListen,
    shutdown: Arc<Notify>,
    running: tokio::sync::Mutex<HashMap<i32, Running>>,
    /// Connectors held back because their tunnel origin could not bind,
    /// with the status that says why. Retried on every [`Self::apply`].
    blocked: Mutex<HashMap<i32, ConnectorStatus>>,
    /// Each bound tunnel origin, by port, with the headers it trusts.
    listeners: tokio::sync::Mutex<
        HashMap<u16, Arc<arc_swap::ArcSwap<crate::internal_proxy::TunnelOriginHeaders>>>,
    >,
}

impl ConnectorSupervisor {
    pub fn new(data_dir: PathBuf, store: SharedRouteStore, shutdown: Arc<Notify>) -> Arc<Self> {
        Self::with_origin(data_dir, store, shutdown, OriginListen::default())
    }

    /// [`Self::new`] with the tunnel origins listening as `listen` says. Its
    /// address must be loopback: the origin trusts its callers' forwarded
    /// visitor address only from there.
    pub fn with_origin(
        data_dir: PathBuf,
        store: SharedRouteStore,
        shutdown: Arc<Notify>,
        listen: OriginListen,
    ) -> Arc<Self> {
        let drivers: Vec<Arc<dyn ConnectorDriver>> = vec![Arc::new(process::ProcessDriver::new())];
        Self::build(drivers, data_dir, Origin::Own(store), shutdown, listen)
    }

    /// A supervisor whose connectors forward to a tunnel origin something
    /// else in this process already serves (the control plane's proxy,
    /// ADR-107 D2). Same drivers, trusted artifacts, secret handling,
    /// readiness and restart backoff as on a worker; it binds no listener.
    pub fn for_external_origin(data_dir: PathBuf) -> Arc<Self> {
        let drivers: Vec<Arc<dyn ConnectorDriver>> = vec![Arc::new(process::ProcessDriver::new())];
        Self::build(
            drivers,
            data_dir,
            Origin::External,
            Arc::new(Notify::new()),
            OriginListen::default(),
        )
    }

    #[cfg(test)]
    fn with_drivers(
        drivers: Vec<Arc<dyn ConnectorDriver>>,
        data_dir: PathBuf,
        store: SharedRouteStore,
        shutdown: Arc<Notify>,
    ) -> Arc<Self> {
        Self::build(
            drivers,
            data_dir,
            Origin::Own(store),
            shutdown,
            OriginListen::default(),
        )
    }

    fn build(
        drivers: Vec<Arc<dyn ConnectorDriver>>,
        data_dir: PathBuf,
        origin: Origin,
        shutdown: Arc<Notify>,
        listen: OriginListen,
    ) -> Arc<Self> {
        Arc::new(Self {
            drivers,
            data_dir,
            origin,
            listen,
            shutdown,
            running: tokio::sync::Mutex::new(HashMap::new()),
            blocked: Mutex::new(HashMap::new()),
            listeners: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Converge on `specs`: start new connectors, restart changed ones and
    /// stop the ones no longer assigned.
    ///
    /// A connector starts only once its tunnel origin listener is bound: a
    /// provider connector with nowhere to forward would report ready while
    /// every request fails. A bind failure is reported as the connector's
    /// status and retried on the next call, so freeing the port recovers
    /// without restarting the agent.
    pub async fn apply(self: &Arc<Self>, specs: Vec<NodeConnectorSpec>) {
        let wanted: HashMap<i32, NodeConnectorSpec> =
            specs.into_iter().map(|spec| (spec.id, spec)).collect();
        let mut running = self.running.lock().await;

        let stale: Vec<i32> = running
            .iter()
            .filter(|(id, run)| {
                wanted
                    .get(id)
                    .is_none_or(|spec| spec.revision != run.revision)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(run) = running.remove(&id) {
                info!(connector_id = id, "stopping ingress connector");
                run.stop.notify_one();
                let _ = run.task.await;
            }
        }

        self.blocked.lock().retain(|id, _| wanted.contains_key(id));

        for (id, spec) in wanted {
            if let Err(error) = self.ensure_listener(&spec).await {
                let addr = self.origin_addr(spec.edge_port);
                warn!(connector_id = id, %addr, %error, "tunnel origin listener failed to bind");
                if let Some(run) = running.remove(&id) {
                    run.stop.notify_one();
                    let _ = run.task.await;
                }
                let mut blocked = self.blocked.lock();
                let restarts = blocked.get(&id).map_or(0, |s| s.restarts + 1);
                blocked.insert(
                    id,
                    ConnectorStatus {
                        connector_id: id,
                        driver: None,
                        state: "down".into(),
                        ready_connections: None,
                        connector_ref: None,
                        last_error: Some(format!(
                            "The tunnel origin could not listen on {addr} ({error}), so the \
                             connector was not started. Another process on this worker is \
                             probably using port {port}; stop it (`ss -ltnp 'sport = :{port}'` \
                             shows which). The agent retries on its next sync.",
                            port = spec.edge_port,
                        )),
                        restarts,
                    },
                );
                continue;
            }
            if self.blocked.lock().remove(&id).is_some() {
                info!(
                    connector_id = id,
                    "tunnel origin listener bound; starting the connector"
                );
            }
            if running.contains_key(&id) {
                continue;
            }
            let status = Arc::new(Mutex::new(ConnectorStatus {
                connector_id: id,
                driver: None,
                state: "starting".into(),
                ready_connections: None,
                connector_ref: None,
                last_error: None,
                restarts: 0,
            }));
            let stop = Arc::new(Notify::new());
            let revision = spec.revision.clone();
            let task = tokio::spawn(Arc::clone(self).run_connector(
                spec,
                Arc::clone(&stop),
                Arc::clone(&status),
            ));
            running.insert(
                id,
                Running {
                    revision,
                    stop,
                    task,
                    status,
                },
            );
        }
    }

    /// Stop every running connector, each with its stop grace, and wait for
    /// them: the process is about to exit, and a tunnel stopped this way
    /// finishes the requests it is carrying instead of cutting them off.
    pub async fn stop_all(&self) {
        let stopping: Vec<(i32, Running)> = self.running.lock().await.drain().collect();
        let tasks = stopping.into_iter().map(|(id, run)| {
            info!(connector_id = id, "stopping ingress connector");
            run.stop.notify_one();
            run.task
        });
        for result in futures::future::join_all(tasks).await {
            if let Err(error) = result {
                warn!(%error, "an ingress connector task ended abnormally while stopping");
            }
        }
    }

    pub async fn statuses(&self) -> Vec<ConnectorStatus> {
        let mut statuses: Vec<ConnectorStatus> = self
            .running
            .lock()
            .await
            .values()
            .map(|run| run.status.lock().clone())
            .collect();
        statuses.extend(self.blocked.lock().values().cloned());
        statuses
    }

    /// Where the tunnel origin for `port` listens.
    fn origin_addr(&self, port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(self.listen.ip), port)
    }

    /// Bind the spec's tunnel origin, or bring a bound one's trusted headers
    /// up to date: they can change without the connector's revision, which
    /// only restarts the connector process.
    async fn ensure_listener(&self, spec: &NodeConnectorSpec) -> std::io::Result<()> {
        let store = match &self.origin {
            Origin::Own(store) => store,
            Origin::External => return Ok(()),
        };
        let headers = crate::internal_proxy::TunnelOriginHeaders::new(
            spec.client_address_header.as_deref(),
            spec.client_ja4.as_ref().map(|forwarded| {
                (
                    forwarded.header.as_str(),
                    // A source this agent does not know is still a proxy
                    // on loopback.
                    temps_shield::ja4::Ja4Source::parse(&forwarded.source)
                        .unwrap_or(temps_shield::ja4::Ja4Source::Local),
                )
            }),
        )?;
        let mut listeners = self.listeners.lock().await;
        if let Some(current) = listeners.get(&spec.edge_port) {
            current.store(Arc::new(headers));
            return Ok(());
        }
        let addr = self.origin_addr(spec.edge_port);
        let headers = Arc::new(arc_swap::ArcSwap::from_pointee(headers));
        crate::internal_proxy::spawn_tunnel_origin_with(
            addr,
            store.clone(),
            self.shutdown.clone(),
            Arc::clone(&headers),
            self.listen.peers,
        )
        .await?;
        info!(%addr, "tunnel origin listener started");
        listeners.insert(spec.edge_port, headers);
        Ok(())
    }

    fn choose(
        &self,
        spec: &NodeConnectorSpec,
    ) -> Result<(Arc<dyn ConnectorDriver>, DriverChoice), String> {
        let mut reasons = Vec::new();
        for choice in &spec.drivers {
            for driver in &self.drivers {
                if !driver.accepts(choice) {
                    continue;
                }
                match driver.available(choice) {
                    Ok(()) => return Ok((Arc::clone(driver), choice.clone())),
                    Err(reason) => reasons.push(format!("{}: {reason}", driver.kind().label())),
                }
            }
        }
        if reasons.is_empty() {
            reasons.push("this agent has no driver for any of the offered kinds".into());
        }
        Err(format!(
            "No driver on this node can run the {} connector ({}). Upgrade the agent.",
            spec.provider,
            reasons.join("; ")
        ))
    }

    async fn run_connector(
        self: Arc<Self>,
        spec: NodeConnectorSpec,
        stop: Arc<Notify>,
        status: Arc<Mutex<ConnectorStatus>>,
    ) {
        let id = spec.id;
        let set = |state: &str, error: Option<String>| {
            let mut s = status.lock();
            s.state = state.into();
            if error.is_some() {
                s.last_error = error;
            }
        };
        let edge = EdgeHandoff::Loopback {
            addr: self.origin_addr(spec.edge_port),
            client_address_header: spec.client_address_header.clone(),
        };
        let mut backoff = Duration::from_secs(1);
        loop {
            let started = match self.choose(&spec) {
                Err(reason) => Err(reason),
                Ok((driver, choice)) => {
                    status.lock().driver = Some(driver.kind().label());
                    let resolved = ResolvedSpec {
                        connector_id: id,
                        provider: spec.provider.clone(),
                        choice,
                        secrets: spec.secrets.clone(),
                        work_dir: self.data_dir.join("connectors").join(id.to_string()),
                        bin_dir: self.data_dir.join("connectors").join("bin"),
                    };
                    set("starting", None);
                    driver.start(&resolved, &edge).await
                }
            };
            match started {
                Err(reason) => {
                    warn!(connector_id = id, %reason, "ingress connector could not start");
                    set("down", Some(reason));
                }
                Ok(mut running) => {
                    info!(connector_id = id, "ingress connector started");
                    loop {
                        tokio::select! {
                            _ = stop.notified() => {
                                running.stop(Duration::from_secs(35)).await;
                                return;
                            }
                            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                        }
                        match running.health().await {
                            ConnectorHealth::Starting => set("starting", None),
                            ConnectorHealth::Ready {
                                connections,
                                connector_ref,
                            } => {
                                let mut s = status.lock();
                                if s.state != "ready" {
                                    info!(
                                        connector_id = id,
                                        ?connections,
                                        "ingress connector ready"
                                    );
                                }
                                s.state = "ready".into();
                                s.ready_connections = connections;
                                s.connector_ref = connector_ref;
                                s.last_error = None;
                                backoff = Duration::from_secs(1);
                            }
                            ConnectorHealth::Degraded(reason) => set("degraded", Some(reason)),
                            ConnectorHealth::Exited(reason) => {
                                warn!(connector_id = id, %reason, "ingress connector exited");
                                set("down", Some(reason));
                                break;
                            }
                        }
                    }
                }
            }
            status.lock().restarts += 1;
            tokio::select! {
                _ = stop.notified() => return,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_store::RouteStore;

    fn spec(id: i32, edge_port: u16) -> NodeConnectorSpec {
        NodeConnectorSpec {
            id,
            provider: "cloudflare".into(),
            revision: "r1".into(),
            edge_port,
            client_address_header: None,
            client_ja4: None,
            drivers: Vec::new(),
            secrets: Default::default(),
        }
    }

    /// A listener bound before the control plane sent a JA4 header takes
    /// it on the next sync, without a restart (ADR 066, D4).
    #[tokio::test]
    async fn a_bound_tunnel_origin_takes_new_headers_on_the_next_sync() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        let supervisor = ConnectorSupervisor::with_drivers(
            Vec::new(),
            dir.path().into(),
            store,
            Arc::new(Notify::new()),
        );
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        supervisor.ensure_listener(&spec(7, port)).await.unwrap();
        let headers = Arc::clone(&supervisor.listeners.lock().await[&port]);
        assert!(headers.load().client_ja4.is_none());

        let mut updated = spec(7, port);
        updated.client_address_header = Some("CF-Connecting-IP".into());
        updated.client_ja4 = Some(wire::ForwardedJa4 {
            header: "cf-ja4".into(),
            source: "cloudflare".into(),
        });
        supervisor.ensure_listener(&updated).await.unwrap();
        let current = headers.load();
        assert_eq!(
            current
                .client_ja4
                .as_ref()
                .map(|(name, source)| (name.as_str(), *source)),
            Some(("cf-ja4", temps_shield::ja4::Ja4Source::Cloudflare))
        );
        assert_eq!(
            current
                .client_address
                .as_ref()
                .map(axum::http::HeaderName::as_str),
            Some("cf-connecting-ip")
        );
    }

    #[tokio::test]
    async fn failed_origin_bind_holds_the_connector_and_recovers_once_the_port_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        let shutdown = Arc::new(Notify::new());
        // No drivers: once started, the connector reports "no driver" rather
        // than launching anything, which is all this test needs.
        let supervisor = ConnectorSupervisor::with_drivers(
            Vec::new(),
            dir.path().to_path_buf(),
            store,
            Arc::clone(&shutdown),
        );

        let squatter = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = squatter.local_addr().unwrap().port();

        supervisor.apply(vec![spec(7, port)]).await;
        assert!(supervisor.running.lock().await.is_empty());
        let statuses = supervisor.statuses().await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].connector_id, 7);
        assert_eq!(statuses[0].state, "down");
        let error = statuses[0].last_error.as_deref().unwrap();
        assert!(error.contains(&format!("127.0.0.1:{port}")), "{error}");

        // Still taken: still held, and counted as another failed attempt.
        supervisor.apply(vec![spec(7, port)]).await;
        assert!(supervisor.running.lock().await.is_empty());
        assert_eq!(supervisor.statuses().await[0].restarts, 1);

        drop(squatter);
        supervisor.apply(vec![spec(7, port)]).await;
        assert!(supervisor.blocked.lock().is_empty());
        assert!(supervisor.running.lock().await.contains_key(&7));
        assert!(supervisor.listeners.lock().await.contains_key(&port));
        let statuses = supervisor.statuses().await;
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0]
            .last_error
            .as_deref()
            .is_none_or(|e| !e.contains("could not listen")));

        supervisor.apply(Vec::new()).await;
        assert!(supervisor.statuses().await.is_empty());
        shutdown.notify_waiters();
    }

    /// A connector that records how it was stopped.
    struct Recording {
        stopped: Arc<parking_lot::Mutex<Option<Duration>>>,
    }

    #[async_trait]
    impl RunningConnector for Recording {
        async fn health(&mut self) -> ConnectorHealth {
            ConnectorHealth::Starting
        }
        async fn stop(self: Box<Self>, grace: Duration) {
            *self.stopped.lock() = Some(grace);
        }
    }

    struct RecordingDriver {
        stopped: Arc<parking_lot::Mutex<Option<Duration>>>,
        started: Arc<Notify>,
    }

    #[async_trait]
    impl ConnectorDriver for RecordingDriver {
        fn kind(&self) -> DriverKind {
            DriverKind::Library("recording".into())
        }
        fn accepts(&self, _choice: &DriverChoice) -> bool {
            true
        }
        fn available(&self, _choice: &DriverChoice) -> Result<(), String> {
            Ok(())
        }
        async fn start(
            &self,
            _spec: &ResolvedSpec,
            _edge: &EdgeHandoff,
        ) -> Result<Box<dyn RunningConnector>, String> {
            self.started.notify_one();
            Ok(Box::new(Recording {
                stopped: Arc::clone(&self.stopped),
            }))
        }
    }

    /// Stopping the edge stops its connectors with their stop grace, and
    /// waits for them, rather than letting the process exit under them.
    #[tokio::test]
    async fn stop_all_stops_every_running_connector_with_its_grace() {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(parking_lot::Mutex::new(None));
        let started = Arc::new(Notify::new());
        let supervisor = ConnectorSupervisor::build(
            vec![Arc::new(RecordingDriver {
                stopped: Arc::clone(&stopped),
                started: Arc::clone(&started),
            })],
            dir.path().to_path_buf(),
            Origin::External,
            Arc::new(Notify::new()),
            OriginListen::default(),
        );
        let mut with_driver = spec(7, 1);
        with_driver.drivers = vec![DriverChoice::Library {
            name: "recording".into(),
            config: serde_json::Value::Null,
        }];
        supervisor.apply(vec![with_driver]).await;
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the connector never started");

        supervisor.stop_all().await;
        assert_eq!(*stopped.lock(), Some(Duration::from_secs(35)));
        assert!(supervisor.running.lock().await.is_empty());
    }

    /// ADR-107 D2: on the control plane the proxy owns the tunnel origin.
    /// A port something else listens on is not a reason to hold the
    /// connector, and the supervisor binds nothing of its own.
    #[tokio::test]
    async fn an_external_origin_supervisor_binds_nothing_and_runs_the_spec() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = ConnectorSupervisor::build(
            Vec::new(),
            dir.path().to_path_buf(),
            Origin::External,
            Arc::new(Notify::new()),
            OriginListen::default(),
        );
        // The proxy's listener, standing in for pingora's tunnel origin.
        let proxy = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = proxy.local_addr().unwrap().port();

        supervisor.apply(vec![spec(7, port)]).await;
        assert!(supervisor.blocked.lock().is_empty());
        assert!(supervisor.listeners.lock().await.is_empty());
        assert!(supervisor.running.lock().await.contains_key(&7));
        let statuses = supervisor.statuses().await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].connector_id, 7);

        supervisor.apply(Vec::new()).await;
        assert!(supervisor.statuses().await.is_empty());
        drop(proxy);
    }

    /// The control plane's supervisor offers the same process driver, with
    /// the same compiled-in artifact pins, as a worker's.
    #[test]
    fn the_external_origin_supervisor_uses_the_process_driver() {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = ConnectorSupervisor::for_external_origin(dir.path().to_path_buf());
        let kinds: Vec<String> = supervisor
            .drivers
            .iter()
            .map(|d| d.kind().label())
            .collect();
        assert_eq!(kinds, vec!["process".to_string()]);
        assert!(matches!(supervisor.origin, Origin::External));
    }

    /// A supervisor given another loopback address puts its tunnel origins
    /// there and points connectors there; `127.0.0.1` stays free.
    #[tokio::test]
    async fn the_tunnel_origin_listens_on_the_configured_loopback_address() {
        let origin_ip = Ipv4Addr::new(127, 0, 0, 2);
        // macOS configures only 127.0.0.1 on its loopback interface; Linux
        // answers the whole 127.0.0.0/8.
        let Ok(probe) = std::net::TcpListener::bind((origin_ip, 0)) else {
            eprintln!("skipping: {origin_ip} is not a local address on this host");
            return;
        };
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        let shutdown = Arc::new(Notify::new());
        let supervisor = ConnectorSupervisor::with_origin(
            dir.path().to_path_buf(),
            store,
            Arc::clone(&shutdown),
            OriginListen {
                ip: origin_ip,
                peers: crate::internal_proxy::OriginPeers::Loopback,
            },
        );

        supervisor.ensure_listener(&spec(7, port)).await.unwrap();
        assert_eq!(
            supervisor.origin_addr(port),
            SocketAddr::new(IpAddr::V4(origin_ip), port)
        );
        assert!(tokio::net::TcpStream::connect((origin_ip, port))
            .await
            .is_ok());
        assert!(
            tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .is_err(),
            "nothing may listen on 127.0.0.1:{port}"
        );
        shutdown.notify_waiters();
    }

    /// A Mac worker's edge (ADR-123 §5) admits only its own processes: a
    /// connection this process opens is served.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_origin_for_edge_processes_serves_its_own_connections() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        let shutdown = Arc::new(Notify::new());
        let supervisor = ConnectorSupervisor::with_origin(
            dir.path().to_path_buf(),
            store,
            Arc::clone(&shutdown),
            OriginListen {
                ip: Ipv4Addr::LOCALHOST,
                peers: crate::internal_proxy::OriginPeers::EdgeProcesses,
            },
        );
        supervisor.ensure_listener(&spec(7, port)).await.unwrap();

        let mut stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: unknown.example\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer))
            .await
            .unwrap()
            .unwrap();
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 "), "{answer}");
        shutdown.notify_waiters();
    }

    #[tokio::test]
    async fn unassigned_blocked_connector_stops_being_reported() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        let supervisor = ConnectorSupervisor::with_drivers(
            Vec::new(),
            dir.path().to_path_buf(),
            store,
            Arc::new(Notify::new()),
        );
        let squatter = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = squatter.local_addr().unwrap().port();

        supervisor.apply(vec![spec(9, port)]).await;
        assert_eq!(supervisor.statuses().await.len(), 1);
        supervisor.apply(Vec::new()).await;
        assert!(supervisor.statuses().await.is_empty());
    }
}
