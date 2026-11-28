// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Background metrics scraper.
//!
//! [`MetricsScraper`] runs in a background task and periodically collects
//! metrics from all `external_services` rows where `metrics_enabled = true`
//! and `status = 'running'`.
//!
//! # Architecture
//!
//! Each scrape cycle:
//! 1. Reads `scrape_interval_secs` from [`ConfigService`] (re-read every cycle
//!    so live settings changes take effect without a restart).
//! 2. Queries `external_services` for enabled services.
//! 3. Spawns one `tokio::task` per service (parallel, non-blocking).
//!    Each task has a 5-second timeout (configurable via
//!    [`CollectorConfig::timeout`]).
//! 4. Collects the raw cumulative metric values from the appropriate
//!    engine-specific [`Collector`] implementation.
//! 5. Applies delta computation for [`MetricKind::Counter`] metrics using the
//!    in-memory `last_scalar_values` map.  Counter resets are detected when
//!    the current raw value is less than the previous one — in that case the
//!    raw value is used as the delta directly.
//! 6. Replaces the Postgres block counters with the windowed cache hit ratio
//!    ([`crate::cache_hit_window`]).
//! 7. Calls [`MetricsStore::write_batch`].  A write failure is logged as a
//!    warning but never propagates — the scraper loop continues regardless.
//!
//! # Counter baseline
//!
//! `last_scalar_values` is in-memory only.  On restart (or first scrape of a
//! newly-enabled service) the baseline is unknown: we skip writing the delta
//! for that cycle rather than emitting a spurious spike.  This is the
//! documented behaviour from the `MetricPoint::value` safety contract.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use std::sync::Mutex as StdMutex;
use tokio::sync::{RwLock, Semaphore};
use tracing::{debug, error, info, warn};

use temps_config::ConfigService;
use temps_core::managed_service_address::{
    retarget_parameters, ContainerEndpointResolver, DialTargetSource, HostForm,
};
use temps_core::{EncryptionService, ExecutionEnvironment};
use temps_entities::{external_services, nodes};

use crate::cache_hit_window::CacheHitWindows;
use crate::collector::mariadb::MariaDbCollector;
use crate::collector::mongodb::MongoCollector;
use crate::collector::postgres::PostgresCollector;
use crate::collector::redis::RedisCollector;
use crate::collector::s3::S3Collector;
use crate::collector::{Collector, CollectorConfig};
use crate::error::MetricsError;
use crate::store::{MetricKind, MetricPoint, MetricsStore, SourceKind};

/// Opens a connection to the current primary of an HA (cluster-topology)
/// PostgreSQL service.
///
/// A cluster has no single host/port in its stored config: the primary is
/// whichever data member pg_auto_failover elected, possibly on another node,
/// and it changes on failover. Resolving it needs the cluster's monitor and
/// member records, which live in the providers layer, so the scraper takes
/// this as an injected capability rather than depending on that crate.
#[async_trait::async_trait]
pub trait ClusterPrimaryConnector: Send + Sync {
    /// Connect to `service_id`'s current primary. The returned client's
    /// connection driver must already be running and stop when the client is
    /// dropped.
    async fn connect_cluster_primary(
        &self,
        service_id: i32,
    ) -> Result<ClusterPrimaryConnection, MetricsError>;
}

/// A connection to an HA cluster's current primary.
pub struct ClusterPrimaryConnection {
    pub client: tokio_postgres::Client,
    /// Stable identity of the member that is primary (its container name).
    /// Cumulative counters are per server: when this changes, the previous
    /// primary's readings are no baseline for the new one's.
    pub member: String,
}

/// Last primary seen per cluster service, keyed by service ID.
type ClusterPrimaries = Arc<StdMutex<HashMap<i32, String>>>;

/// Minimum scrape interval enforced at runtime regardless of configuration.
const MIN_INTERVAL_SECS: u64 = 10;

/// The scrape interval the loop actually uses for a configured value, and
/// whether it differs from it. Settings saved through the API are already
/// within bounds; a value stored before the maximum existed is capped at
/// [`temps_config::MAX_SCRAPE_INTERVAL_SECS`] so windowed metrics (the
/// Postgres cache hit ratio) keep whole scrape intervals inside their window.
fn effective_interval_secs(configured: u64) -> (u64, bool) {
    let effective = configured.clamp(MIN_INTERVAL_SECS, temps_config::MAX_SCRAPE_INTERVAL_SECS);
    (effective, effective != configured)
}

/// Timeout given to each per-service collector task.
const COLLECTOR_TIMEOUT_SECS: u64 = 5;

/// Maximum number of collector tasks that may run concurrently.
/// Caps the thundering-herd on DB pool connections when many services are
/// enabled simultaneously.  Choose a value ≤ half the Sea-ORM pool size.
const MAX_CONCURRENT_COLLECTORS: usize = 20;

/// Last raw counter value per `(source_id, metric_name, labels_key)`, used to
/// compute scrape-to-scrape deltas. The `labels_key` component (see
/// [`labels_key`]) keeps distinct label-series for the same metric name
/// independent — Postgres emits e.g. `pg.commits_total` once per `datname`
/// plus one unlabelled instance-wide aggregate; without it they would share a
/// baseline and produce garbage deltas.
type CounterBaselines = Arc<RwLock<HashMap<(i32, String, String), f64>>>;

/// Trailing cache-hit windows of every Postgres series; see
/// [`crate::cache_hit_window`]. Each critical section is one map update.
type CacheHitState = Arc<StdMutex<CacheHitWindows>>;

/// Background metrics scraper.
///
/// Spawn via [`MetricsScraper::start`].  The struct is cheaply cloneable
/// through its inner `Arc`-wrapped state.
pub struct MetricsScraper {
    db: Arc<DatabaseConnection>,
    store: Arc<dyn MetricsStore>,
    config_service: Arc<ConfigService>,
    encryption_service: Arc<EncryptionService>,
    /// Last raw counter values keyed by `(source_id, metric_name, labels_key)`.
    /// See [`CounterBaselines`].
    last_scalar_values: CounterBaselines,
    /// Tracks which service IDs currently have an in-flight scrape task.
    /// Prevents concurrent scrapes for the same service (double-delta corruption).
    /// Services currently being scraped. Uses std::sync::Mutex (not tokio) so
    /// a Drop guard can release the slot even if the scrape task panics.
    in_flight: Arc<StdMutex<HashSet<i32>>>,
    /// Reaches the primary of HA PostgreSQL clusters. Without it, cluster
    /// services are skipped (with a warning) rather than scraped at an
    /// address no member listens on.
    cluster_primary: Option<Arc<dyn ClusterPrimaryConnector>>,
    /// Which member supplied each cluster's counter baselines.
    cluster_primaries: ClusterPrimaries,
    /// Windowed Postgres cache hit ratio state.
    cache_hit: CacheHitState,
    /// Names the container behind a standalone service. A containerized
    /// control plane connects to a service on its own Docker daemon by that
    /// name; without it the stored loopback address is dialled as-is.
    container_endpoints: Option<Arc<dyn ContainerEndpointResolver>>,
    /// Where this process runs, read once at construction.
    execution_environment: ExecutionEnvironment,
}

impl MetricsScraper {
    /// Create a new scraper.
    ///
    /// - `db`                — shared database connection used to query
    ///   `external_services`.
    /// - `store`             — metrics storage backend that receives the
    ///   collected points.
    /// - `config_service`    — used to read `monitoring.scrape_interval_secs`
    ///   before each cycle.
    /// - `encryption_service`— used to decrypt the service config blobs stored
    ///   in `external_services.config`.
    pub fn new(
        db: Arc<DatabaseConnection>,
        store: Arc<dyn MetricsStore>,
        config_service: Arc<ConfigService>,
        encryption_service: Arc<EncryptionService>,
    ) -> Self {
        Self {
            db,
            store,
            config_service,
            encryption_service,
            last_scalar_values: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(StdMutex::new(HashSet::new())),
            cluster_primary: None,
            cluster_primaries: Arc::new(StdMutex::new(HashMap::new())),
            cache_hit: Arc::new(StdMutex::new(CacheHitWindows::default())),
            container_endpoints: None,
            execution_environment: temps_core::runtime::execution_environment_compatibility(),
        }
    }

    /// Resolve the container behind each standalone service through
    /// `endpoints`, so a containerized control plane scrapes a service on its
    /// own Docker daemon over the network they share.
    pub fn with_container_endpoints(
        mut self,
        endpoints: Arc<dyn ContainerEndpointResolver>,
    ) -> Self {
        self.container_endpoints = Some(endpoints);
        self
    }

    /// Scrape HA PostgreSQL clusters through `connector`, which resolves and
    /// dials each cluster's current primary.
    pub fn with_cluster_primary_connector(
        mut self,
        connector: Arc<dyn ClusterPrimaryConnector>,
    ) -> Self {
        self.cluster_primary = Some(connector);
        self
    }

    /// Run the scrape loop forever.  Spawn this on a background task.
    pub async fn start(self: Arc<Self>) {
        info!("MetricsScraper started");

        loop {
            // Re-read interval each cycle — live settings changes take effect
            // without a binary restart.
            let interval_secs = match self.config_service.get_settings().await {
                Ok(settings) => {
                    let configured = settings.monitoring.scrape_interval_secs;
                    let (effective, adjusted) = effective_interval_secs(configured);
                    if adjusted && configured > effective {
                        warn!(
                            configured_secs = configured,
                            effective_secs = effective,
                            "MetricsScraper: monitoring.scrape_interval_secs is above the \
                             maximum; scraping every {effective}s so the Postgres cache hit \
                             ratio (last 15 minutes) keeps whole scrapes in its window. Save \
                             the monitoring settings with an interval of at most {effective}s \
                             to clear this warning"
                        );
                    }
                    effective
                }
                Err(e) => {
                    warn!("MetricsScraper: failed to read settings, using default 30s: {e}");
                    30
                }
            };
            lock_unpoisoned(&self.cache_hit)
                .set_scrape_interval(chrono::Duration::seconds(interval_secs as i64));

            let cycle_started = std::time::Instant::now();
            if let Err(e) = self.run_cycle().await {
                error!("MetricsScraper: cycle failed: {e}");
            }
            // The sleep starts after the cycle, so sources are scraped every
            // interval plus this: the cache hit window must expect it.
            let cycle = chrono::Duration::from_std(cycle_started.elapsed())
                .unwrap_or_else(|_| chrono::Duration::zero());
            lock_unpoisoned(&self.cache_hit).record_cycle(chrono::Utc::now(), cycle);

            tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        }
    }

    /// Run one complete scrape cycle over all enabled services.
    async fn run_cycle(&self) -> Result<(), String> {
        // Query external_services with metrics_enabled = true and status = 'running'
        let services = external_services::Entity::find()
            .filter(external_services::Column::MetricsEnabled.eq(true))
            .filter(external_services::Column::Status.eq("running"))
            .all(self.db.as_ref())
            .await
            .map_err(|e| format!("Failed to query external_services: {e}"))?;

        if services.is_empty() {
            debug!("MetricsScraper: no enabled services to scrape");
            // TODO(metrics): Issue C (Correctness Review) — clearing last_scalar_values
            // unconditionally when all services are temporarily disabled (e.g. during
            // a rolling deploy) resets all counter baselines simultaneously.  The first
            // scrape cycle after services come back up will skip all counter deltas,
            // producing a brief gap on counter graphs for every service at once.
            // Consider only clearing entries for services that have been absent for
            // longer than one retention window, or persisting baselines to a DB table.
            self.last_scalar_values.write().await.clear();
            lock_unpoisoned(&self.cache_hit).retain_sources(&HashSet::new());
            return Ok(());
        }

        debug!("MetricsScraper: scraping {} service(s)", services.len());

        // Collect the active service ID set for stale-entry pruning after the cycle.
        let active_ids: HashSet<i32> = services.iter().map(|s| s.id).collect();

        // Where each worker node publishes its services, loaded once for the
        // whole cycle rather than once per service.
        let (worker_addresses, node_lookup_error) =
            self.load_worker_data_addresses(&services).await;
        let worker_addresses = Arc::new(worker_addresses);
        let node_lookup_error = Arc::new(node_lookup_error);

        // Semaphore caps concurrent collector tasks to avoid thundering-herd on
        // the DB pool and TimescaleDB chunk locks.
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_COLLECTORS));

        // Each task returns its collected+delta-applied points.
        let mut join_set: tokio::task::JoinSet<Vec<MetricPoint>> = tokio::task::JoinSet::new();

        for service in services {
            // Per-service deduplication: skip if a task for this service is
            // still running from a previous cycle (prevents double-delta corruption).
            {
                let mut in_flight = lock_unpoisoned(&self.in_flight);
                if !in_flight.insert(service.id) {
                    warn!(
                        service_id = service.id,
                        service_type = service.service_type,
                        "MetricsScraper: skipping scrape — previous cycle still in flight"
                    );
                    continue;
                }
            }

            let encryption = Arc::clone(&self.encryption_service);
            let worker_addresses = Arc::clone(&worker_addresses);
            let node_lookup_error = Arc::clone(&node_lookup_error);
            let cluster_primary = self.cluster_primary.clone();
            let cluster_primaries = Arc::clone(&self.cluster_primaries);
            let container_endpoints = self.container_endpoints.clone();
            let execution_environment = self.execution_environment;
            let last_values = Arc::clone(&self.last_scalar_values);
            let cache_hit = Arc::clone(&self.cache_hit);
            let in_flight = Arc::clone(&self.in_flight);
            // `sem` is local to this cycle and never closed; if that ever
            // changes, end the cycle instead of panicking the scraper.
            let permit = match Arc::clone(&sem).acquire_owned().await {
                Ok(permit) => permit,
                Err(e) => {
                    lock_unpoisoned(&self.in_flight).remove(&service.id);
                    warn!(
                        service_id = service.id,
                        error = %e,
                        "MetricsScraper: concurrency semaphore closed; ending this scrape cycle"
                    );
                    break;
                }
            };

            join_set.spawn(async move {
                // Permit is held for the lifetime of this task.
                let _permit = permit;
                let service_id = service.id;
                let service_type = service.service_type.clone();

                // Drop guard: removes service_id from in_flight when this
                // scope exits — including on panic. Prevents slot leaks that
                // would silently starve future scrapes for this service.
                struct InFlightGuard {
                    id: i32,
                    set: Arc<StdMutex<HashSet<i32>>>,
                }
                impl Drop for InFlightGuard {
                    fn drop(&mut self) {
                        lock_unpoisoned(&self.set).remove(&self.id);
                    }
                }
                let _guard = InFlightGuard {
                    id: service_id,
                    set: Arc::clone(&in_flight),
                };

                let result = async {
                    if service.topology == "cluster" {
                        let Some((member, raw_points)) = scrape_cluster(
                            &service,
                            cluster_primary.as_deref(),
                            Duration::from_secs(COLLECTOR_TIMEOUT_SECS),
                        )
                        .await
                        else {
                            return Err(());
                        };
                        // After a failover the new primary's counters are a
                        // different server's: start a fresh baseline rather
                        // than diffing them against the old primary's.
                        if primary_changed(&cluster_primaries, service_id, &member) {
                            reset_baselines(&last_values, service_id).await;
                            lock_unpoisoned(&cache_hit).reset_source(service_id);
                        }
                        if raw_points.is_empty() {
                            return Err(());
                        }
                        return Ok(
                            finish_points(&last_values, &cache_hit, service_id, raw_points).await,
                        );
                    }

                    // Build a connection string from the encrypted service config.
                    let mut params =
                        decrypt_service_params(&service, &encryption).map_err(|e| {
                            warn!(
                                service_id,
                                service_type, "MetricsScraper: cannot read service config: {e}"
                            );
                        })?;
                    match worker_data_address(service.node_id, &worker_addresses) {
                        Ok(Some(data_address)) => use_worker_host(&mut params, data_address),
                        Ok(None) => use_container_endpoint(
                            &mut params,
                            &service,
                            container_endpoints.as_deref(),
                            execution_environment,
                        )
                        .await
                        .map_err(|reason| {
                            warn!(
                                service_id,
                                service_type,
                                "MetricsScraper: the container address could not be confirmed \
                                 ({reason}); skipping scrape rather than sending credentials to \
                                 a name the shared network resolves"
                            );
                        })?,
                        Err(node_id) => {
                            // Dialling the stored loopback host would reach
                            // the control plane, and possibly an unrelated
                            // service there on the same port.
                            match node_lookup_error.as_deref() {
                                Some(lookup_error) => warn!(
                                    service_id,
                                    service_type,
                                    node_id,
                                    "MetricsScraper: service is placed on node {node_id} but \
                                     the node lookup failed ({lookup_error}); skipping scrape"
                                ),
                                None => warn!(
                                    service_id,
                                    service_type,
                                    node_id,
                                    "MetricsScraper: service is placed on node {node_id}, \
                                     which has no node record; skipping scrape"
                                ),
                            }
                            return Err(());
                        }
                    }
                    let connection_string =
                        build_connection_string(&service, &params).map_err(|e| {
                            warn!(
                                service_id,
                                service_type, "MetricsScraper: cannot build connection string: {e}"
                            );
                        })?;

                    let config =
                        CollectorConfig::new(service_id, SourceKind::Database, connection_string)
                            .with_timeout(Duration::from_secs(COLLECTOR_TIMEOUT_SECS))
                            .with_node_id_opt(service.node_id);

                    // Select collector by service_type.
                    let raw_points: Vec<MetricPoint> = match service_type.to_lowercase().as_str() {
                        "postgres" => collect_with_timeout(PostgresCollector::new(), &config).await,
                        "redis" => collect_with_timeout(RedisCollector::new(), &config).await,
                        "mongodb" => collect_with_timeout(MongoCollector::new(), &config).await,
                        "mariadb" => {
                            let mut collector = MariaDbCollector::new();
                            if let Some(app_user) = mariadb_app_user_connection_string(&params) {
                                collector = collector.with_fallback_connection_string(app_user);
                            }
                            collect_with_timeout(collector, &config).await
                        }
                        // RustFS is S3-compatible: reuse the same collector.
                        "s3" | "rustfs" => collect_with_timeout(S3Collector::new(), &config).await,
                        _ => {
                            debug!(
                                service_id,
                                service_type,
                                "MetricsScraper: no collector for service type, skipping"
                            );
                            vec![]
                        }
                    };

                    if raw_points.is_empty() {
                        return Err(());
                    }

                    Ok(finish_points(&last_values, &cache_hit, service_id, raw_points).await)
                }
                .await;

                result.unwrap_or_default()
            });
        }

        // Collect all metric points from all tasks into a single batch.
        let mut all_points: Vec<MetricPoint> = Vec::new();
        while let Some(result) = join_set.join_next().await {
            match result {
                Ok(points) => all_points.extend(points),
                Err(e) => warn!("MetricsScraper: a scrape task panicked: {e}"),
            }
        }

        // Single write_batch call for all services — one large INSERT is orders
        // of magnitude faster than N small ones against TimescaleDB.
        if !all_points.is_empty() {
            if let Err(e) = self.store.write_batch(all_points).await {
                warn!("MetricsScraper: write_batch failed (non-fatal): {e}");
            }
        }

        // Prune stale entries from last_scalar_values for services that no longer
        // exist or have metrics disabled.  Avoids unbounded growth with service churn.
        {
            let mut guard = self.last_scalar_values.write().await;
            guard.retain(|(sid, _, _), _| active_ids.contains(sid));
        }
        lock_unpoisoned(&self.cluster_primaries).retain(|sid, _| active_ids.contains(sid));
        lock_unpoisoned(&self.cache_hit).retain_sources(&active_ids);

        Ok(())
    }
}

impl MetricsScraper {
    /// `data_address` of every worker node hosting one of `services`.
    ///
    /// A failed lookup is logged and returned alongside an empty map, so each
    /// worker-placed service can report "lookup failed" rather than "no such
    /// node"; those services skip this cycle while control-plane services are
    /// still scraped.
    async fn load_worker_data_addresses(
        &self,
        services: &[external_services::Model],
    ) -> (HashMap<i32, String>, Option<String>) {
        let node_ids: HashSet<i32> = services
            .iter()
            .filter_map(|s| s.node_id)
            .filter(|id| *id != CONTROL_PLANE_NODE_ID)
            .collect();
        if node_ids.is_empty() {
            return (HashMap::new(), None);
        }
        match nodes::Entity::find()
            .filter(nodes::Column::Id.is_in(node_ids.iter().copied()))
            .all(self.db.as_ref())
            .await
        {
            Ok(rows) => (
                rows.into_iter()
                    .map(|node| (node.id, node.data_address().to_string()))
                    .collect(),
                None,
            ),
            Err(e) => {
                warn!(
                    node_ids = ?node_ids,
                    "MetricsScraper: failed to load worker node addresses; services on \
                     worker nodes are skipped this cycle: {e}"
                );
                (HashMap::new(), Some(e.to_string()))
            }
        }
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Node id the control plane uses for itself. A service placed there runs
/// beside the scraper, like one with no node at all.
const CONTROL_PLANE_NODE_ID: i32 = 0;

/// The address to dial for a service on a worker node: `Ok(None)` for a
/// service on the control plane, `Err(node_id)` when its worker is unknown.
fn worker_data_address(
    node_id: Option<i32>,
    worker_addresses: &HashMap<i32, String>,
) -> Result<Option<&str>, i32> {
    match node_id {
        None | Some(CONTROL_PLANE_NODE_ID) => Ok(None),
        Some(id) => worker_addresses
            .get(&id)
            .map(|address| Some(address.as_str()))
            .ok_or(id),
    }
}

/// Point a worker-placed service's connection at its node.
///
/// A managed service on a worker is stored with a loopback `host`, which means
/// "this machine" to the worker and the wrong machine to the control plane.
/// The worker's agent publishes the service's host `port` on the node's data
/// address (its private address, or its WireGuard mesh address when it joined
/// with a public one — `nodes::Model::data_address`), so that is where the
/// scraper must dial. A host the operator set explicitly is kept.
fn use_worker_host(params: &mut ServiceParams, data_address: &str) {
    if !temps_core::node_address::is_local_service_host(&param_str(params, "host")) {
        return;
    }
    // Every connection string embeds the host in a URL authority.
    params.insert(
        "host".to_string(),
        serde_json::Value::String(temps_core::node_address::url_host(data_address)),
    );
}

/// Point a service on the control plane's own Docker daemon at the address
/// this process can connect to.
///
/// Its stored loopback `host` and published `port` are an address only for a
/// process sharing the Docker host's network namespace. A containerized
/// control plane connects over the network it shares with the container, on
/// the engine's own port, at the address the daemon confirms for the
/// container ([`ContainerEndpointResolver::confirmed_address`]): never at
/// the name, which that network's DNS resolves for any endpoint, since the
/// scrape carries the service's credentials. A native control plane keeps
/// the stored address, as does a host the operator set explicitly.
///
/// An error, and no scrape, when the address cannot be confirmed.
async fn use_container_endpoint(
    params: &mut ServiceParams,
    service: &external_services::Model,
    endpoints: Option<&dyn ContainerEndpointResolver>,
    execution_environment: ExecutionEnvironment,
) -> Result<(), String> {
    let Some(endpoints) = endpoints else {
        return Ok(());
    };
    let mut parameters = serde_json::Value::Object(
        params
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    let container = endpoints.container_endpoint(&service.service_type, &service.name, &parameters);
    // Every connection string embeds the host in a URL authority.
    let source = retarget_parameters(
        execution_environment,
        &mut parameters,
        None,
        container.as_ref(),
        HostForm::UrlAuthority,
    );
    if source != DialTargetSource::ContainerNetwork {
        return Ok(());
    }
    let Some(container) = container else {
        return Ok(());
    };
    let address = endpoints.confirmed_address(&container).await?;
    params.insert(
        "host".to_string(),
        serde_json::Value::String(temps_core::node_address::url_host(&address.to_string())),
    );
    params.insert(
        "port".to_string(),
        serde_json::Value::String(container.port.to_string()),
    );
    Ok(())
}

/// Scrape an HA (cluster-topology) service at its current primary.
///
/// The stored `host`/`port` of a cluster describe no listening member, so the
/// standalone connection-string path can never reach one. Only PostgreSQL
/// clusters exist today; any other cluster engine is skipped.
///
/// Returns the member that answered along with its points, or `None` when no
/// primary could be scraped.
async fn scrape_cluster(
    service: &external_services::Model,
    connector: Option<&dyn ClusterPrimaryConnector>,
    timeout: Duration,
) -> Option<(String, Vec<MetricPoint>)> {
    let service_id = service.id;
    if !service.service_type.eq_ignore_ascii_case("postgres") {
        debug!(
            service_id,
            service_type = service.service_type,
            "MetricsScraper: no cluster collector for service type, skipping"
        );
        return None;
    }
    let Some(connector) = connector else {
        warn!(
            service_id,
            "MetricsScraper: cannot scrape HA cluster: no cluster primary connector is registered"
        );
        return None;
    };

    let primary = match tokio::time::timeout(timeout, connector.connect_cluster_primary(service_id))
        .await
    {
        Ok(Ok(primary)) => primary,
        Ok(Err(e)) => {
            warn!(service_id, error = %e, "MetricsScraper: cluster primary unavailable; skipping scrape");
            return None;
        }
        Err(_elapsed) => {
            warn!(
                service_id,
                timeout_secs = timeout.as_secs(),
                "MetricsScraper: connecting to the cluster primary timed out; skipping scrape"
            );
            return None;
        }
    };

    let config = CollectorConfig::new(service_id, SourceKind::Database, String::new())
        .with_timeout(timeout)
        .with_node_id_opt(service.node_id);
    let points = PostgresCollector::new()
        .collect_from_client(&primary.client, &config)
        .await;
    Some((primary.member, points))
}

/// Lock a scraper bookkeeping mutex, recovering it if a panic poisoned it.
///
/// Every critical section on these mutexes is a single set/map operation,
/// so a poisoned one still holds consistent data. Recovering matters: the
/// in-flight set's drop guard could otherwise never release a service again
/// (silently stopping its scrapes for the life of the process), and a
/// poisoned primary map would reset every cluster's counters on every cycle.
fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record `member` as `service_id`'s primary; `true` when it differs from the
/// member that supplied the service's current counter baselines (including
/// the first time a primary is seen).
fn primary_changed(primaries: &ClusterPrimaries, service_id: i32, member: &str) -> bool {
    let mut primaries = lock_unpoisoned(primaries);
    match primaries.get(&service_id) {
        Some(previous) if previous == member => false,
        _ => {
            primaries.insert(service_id, member.to_string());
            true
        }
    }
}

/// Drop every counter baseline of `service_id`, so its next scrape records
/// fresh baselines instead of deltas.
async fn reset_baselines(last_values: &CounterBaselines, service_id: i32) {
    last_values
        .write()
        .await
        .retain(|(sid, _, _), _| *sid != service_id);
}

/// Collect metrics from a concrete [`Collector`] implementation with a
/// per-task timeout.  On timeout or error: log warning, return empty vec.
async fn collect_with_timeout<C: Collector>(
    collector: C,
    config: &CollectorConfig,
) -> Vec<MetricPoint> {
    match tokio::time::timeout(
        Duration::from_secs(COLLECTOR_TIMEOUT_SECS),
        collector.collect(config),
    )
    .await
    {
        Ok(Ok(pts)) => pts,
        Ok(Err(e)) => {
            warn!(
                source_id = config.source_id,
                engine = collector.engine(),
                "MetricsScraper: collector error: {e}"
            );
            vec![]
        }
        Err(_elapsed) => {
            warn!(
                source_id = config.source_id,
                engine = collector.engine(),
                "MetricsScraper: collector timed out after {}s",
                COLLECTOR_TIMEOUT_SECS
            );
            vec![]
        }
    }
}

/// Canonical, order-independent key for a point's label set.
///
/// `HashMap` iteration order is non-deterministic, so two points with the same
/// labels could otherwise produce different key strings on different scrapes
/// and lose their delta baseline. Sorting the pairs makes the key stable. An
/// empty label set yields `""`, distinguishing instance-wide aggregates from
/// per-label series of the same metric name.
pub(crate) fn labels_key(labels: &HashMap<String, String>) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(&String, &String)> = labels.iter().collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Turn one service's raw collector points into what is persisted: counter
/// deltas ([`apply_delta`]), then the Postgres block counters folded into the
/// windowed cache hit ratio ([`CacheHitWindows::derive`]).
async fn finish_points(
    last_values: &CounterBaselines,
    cache_hit: &CacheHitState,
    source_id: i32,
    raw_points: Vec<MetricPoint>,
) -> Vec<MetricPoint> {
    let points = apply_delta(last_values, source_id, raw_points).await;
    let mut windows = lock_unpoisoned(cache_hit);
    windows.derive(source_id, points)
}

/// Compute counter deltas and update `last_scalar_values`.
///
/// For [`MetricKind::Counter`] points:
/// - If no baseline exists (first scrape): skip writing (return nothing for
///   that point) and record the raw value as the new baseline.
/// - If a reset is detected (`current < previous`): use `current` as the
///   delta directly and update the baseline.
/// - Otherwise: emit `current - previous` as the delta.
///
/// Gauge points pass through unchanged.
async fn apply_delta(
    last_values: &CounterBaselines,
    source_id: i32,
    raw_points: Vec<MetricPoint>,
) -> Vec<MetricPoint> {
    let mut out = Vec::with_capacity(raw_points.len());
    let mut guard = last_values.write().await;

    for mut pt in raw_points {
        if pt.kind == MetricKind::Counter {
            let key = (source_id, pt.name.clone(), labels_key(&pt.labels));
            let raw = pt.value;

            match guard.get(&key).copied() {
                None => {
                    // First scrape for this metric — record baseline, skip write.
                    guard.insert(key, raw);
                    continue;
                }
                Some(prev) => {
                    let delta = if raw < prev {
                        // Counter reset (service restarted).  Use raw value as
                        // delta to avoid a negative or huge spike.
                        raw
                    } else {
                        raw - prev
                    };
                    guard.insert(key, raw);
                    pt.value = delta;
                }
            }
        }
        out.push(pt);
    }

    out
}

/// Decrypted service parameters, as stored in `external_services.config`.
type ServiceParams = HashMap<String, serde_json::Value>;

/// Decrypt and parse the given external service's config blob.
fn decrypt_service_params(
    service: &external_services::Model,
    encryption: &EncryptionService,
) -> Result<ServiceParams, String> {
    let encrypted_config = service
        .config
        .as_deref()
        .ok_or_else(|| format!("Service {} has no config", service.id))?;

    let config_json = encryption
        .decrypt_string(encrypted_config)
        .map_err(|e| format!("Failed to decrypt config for service {}: {e}", service.id))?;

    serde_json::from_str(&config_json)
        .map_err(|e| format!("Failed to parse config for service {}: {e}", service.id))
}

/// A string parameter, or `""` when it is missing or not a string.
fn param_str(params: &ServiceParams, key: &str) -> String {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Host and port of a MariaDB service, with the provider's defaults.
fn mariadb_host_port(params: &ServiceParams) -> (String, String) {
    let host = param_str(params, "host");
    let port = param_str(params, "port");
    (
        if host.is_empty() {
            "localhost".to_string()
        } else {
            host
        },
        if port.is_empty() {
            "3306".to_string()
        } else {
            port
        },
    )
}

/// Connection string for a MariaDB service's application user — the
/// collector's fallback when the root login is rejected. `None` when the
/// service has no application credentials.
fn mariadb_app_user_connection_string(params: &ServiceParams) -> Option<String> {
    let username = param_str(params, "username");
    let password = param_str(params, "password");
    if username.is_empty() || password.is_empty() {
        return None;
    }
    let (host, port) = mariadb_host_port(params);
    Some(format!(
        "mysql://{}:{}@{}:{}/",
        urlencoded(&username),
        urlencoded(&password),
        host,
        port
    ))
}

/// Build a connection string for the given external service from its
/// decrypted parameters.
///
/// Produces an appropriate URI or DSN for the service type. Returns an error
/// if the parameters required for the service type are missing.
fn build_connection_string(
    service: &external_services::Model,
    params: &ServiceParams,
) -> Result<String, String> {
    let get_str = |key: &str| -> String { param_str(params, key) };

    let host = {
        let h = get_str("host");
        if h.is_empty() {
            "localhost".to_string()
        } else {
            h
        }
    };

    match service.service_type.to_lowercase().as_str() {
        "postgres" => {
            let port = get_str("port");
            let port = if port.is_empty() {
                "5432".to_string()
            } else {
                port
            };
            let username = get_str("username");
            let username = if username.is_empty() {
                "postgres".to_string()
            } else {
                username
            };
            let password = get_str("password");
            let database = get_str("database");
            let database = if database.is_empty() {
                "postgres".to_string()
            } else {
                database
            };

            if password.is_empty() {
                Ok(format!(
                    "postgresql://{}@{}:{}/{}",
                    username, host, port, database
                ))
            } else {
                Ok(format!(
                    "postgresql://{}:{}@{}:{}/{}",
                    urlencoded(&username),
                    urlencoded(&password),
                    host,
                    port,
                    database
                ))
            }
        }
        "redis" => {
            let port = get_str("port");
            let port = if port.is_empty() {
                "6379".to_string()
            } else {
                port
            };
            let password = get_str("password");

            if password.is_empty() {
                Ok(format!("redis://{}:{}", host, port))
            } else {
                Ok(format!(
                    "redis://:{}@{}:{}",
                    urlencoded(&password),
                    host,
                    port
                ))
            }
        }
        "mongodb" => {
            let port = get_str("port");
            let port = if port.is_empty() {
                "27017".to_string()
            } else {
                port
            };
            let username = get_str("username");
            let password = get_str("password");

            if username.is_empty() {
                // No authentication configured — connect without credentials.
                Ok(format!("mongodb://{}:{}/", host, port))
            } else if password.is_empty() {
                // MongoDB authentication requires a password when a username is
                // provided.  A connection string like `mongodb://user:@host/`
                // will silently fail auth on most server versions.
                Err(format!(
                    "Service {}: MongoDB username '{}' requires a non-empty password",
                    service.id, username
                ))
            } else {
                // `authSource=admin` is required because Temps provisions the
                // service user as a root user in the `admin` database. Without
                // it the driver derives authSource from the path database
                // (e.g. `mydatabase`), and SCRAM fails with "Authentication
                // failed." because the user does not exist there.
                //
                // Mirrors the provider's own connection strings in
                // `temps-providers/src/externalsvc/mongodb.rs` (~/?authSource=admin&directConnection=true).
                Ok(format!(
                    "mongodb://{}:{}@{}:{}/?authSource=admin",
                    urlencoded(&username),
                    urlencoded(&password),
                    host,
                    port,
                ))
            }
        }
        // MariaDB: log in as root, the account Temps provisions with, so the
        // scrape sees every schema (project databases have their own users)
        // and the replication status. The collector falls back to the
        // application user — see `mariadb_app_user_connection_string`.
        "mariadb" => {
            let root_password = get_str("root_password");
            if root_password.is_empty() {
                return mariadb_app_user_connection_string(params).ok_or_else(|| {
                    format!(
                        "Service {}: MariaDB config has neither root_password nor \
                         username/password",
                        service.id
                    )
                });
            }
            let (host, port) = mariadb_host_port(params);
            Ok(format!(
                "mysql://root:{}@{}:{}/",
                urlencoded(&root_password),
                host,
                port
            ))
        }
        // S3 (MinIO) and RustFS both use S3-compatible APIs.
        // The S3Collector expects: region|access_key|secret_key[|endpoint_url]
        // For locally-hosted services the endpoint is http://host:port.
        "s3" | "rustfs" => {
            let port = get_str("port");
            let access_key = get_str("access_key");
            let secret_key = get_str("secret_key");
            let region = {
                let r = get_str("region");
                if r.is_empty() {
                    "us-east-1".to_string()
                } else {
                    r
                }
            };

            if access_key.is_empty() || secret_key.is_empty() {
                return Err(format!(
                    "Service {}: s3/rustfs config missing access_key or secret_key",
                    service.id
                ));
            }

            // Build a MinIO-style endpoint URL when host is not the public AWS S3
            // hostname — i.e. whenever the service runs as a local container.
            if !host.is_empty() && !port.is_empty() {
                Ok(format!(
                    "{}|{}|{}|http://{}:{}",
                    region, access_key, secret_key, host, port
                ))
            } else {
                // Pure AWS S3: no endpoint override, let the SDK use the default.
                Ok(format!("{}|{}|{}", region, access_key, secret_key))
            }
        }

        other => Err(format!(
            "MetricsScraper: no connection string builder for service type '{other}'"
        )),
    }
}

/// Percent-encode a string for use in a URI user-info component (username or
/// password).
///
/// Encodes all characters that are either reserved in the URI user-info
/// position or could break URI parsing if left bare.  Crucially, `%` itself
/// is encoded first so that subsequent passes do not double-encode it.
pub(crate) fn urlencoded(s: &str) -> String {
    // Each byte is encoded independently so multi-byte UTF-8 sequences are
    // handled correctly (each byte gets its own %XX escape).
    let mut out = String::with_capacity(s.len() * 3);
    for byte in s.as_bytes() {
        match byte {
            b'%' => out.push_str("%25"),
            b':' => out.push_str("%3A"),
            b'@' => out.push_str("%40"),
            b'/' => out.push_str("%2F"),
            b'#' => out.push_str("%23"),
            b'?' => out.push_str("%3F"),
            b' ' => out.push_str("%20"),
            b'+' => out.push_str("%2B"),
            b'[' => out.push_str("%5B"),
            b']' => out.push_str("%5D"),
            b => out.push(*b as char),
        }
    }
    out
}

/// Extension trait to set `node_id` from an `Option<i32>`.
trait CollectorConfigExt {
    fn with_node_id_opt(self, node_id: Option<i32>) -> Self;
}

impl CollectorConfigExt for CollectorConfig {
    fn with_node_id_opt(self, node_id: Option<i32>) -> Self {
        match node_id {
            Some(id) => self.with_node_id(id),
            None => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── scrape_cluster ─────────────────────────────────────────────────────

    fn cluster_service(id: i32, service_type: &str) -> external_services::Model {
        external_services::Model {
            id,
            name: "ha-pg".to_string(),
            service_type: service_type.to_string(),
            version: Some("18".to_string()),
            status: "running".to_string(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            slug: Some("ha-pg".to_string()),
            config: None,
            node_id: None,
            topology: "cluster".to_string(),
            workload_mode: Default::default(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: true,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: None,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
        }
    }

    /// Records which services it was asked to reach, and fails or hangs.
    struct FakeConnector {
        calls: StdMutex<Vec<i32>>,
        hang: bool,
    }

    #[async_trait::async_trait]
    impl ClusterPrimaryConnector for FakeConnector {
        async fn connect_cluster_primary(
            &self,
            service_id: i32,
        ) -> Result<ClusterPrimaryConnection, MetricsError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(service_id);
            }
            if self.hang {
                std::future::pending::<()>().await;
            }
            Err(MetricsError::CollectorConnectionFailed {
                source_id: service_id,
                engine: "postgres".to_string(),
                reason: "no healthy primary".to_string(),
            })
        }
    }

    fn connector(hang: bool) -> FakeConnector {
        FakeConnector {
            calls: StdMutex::new(Vec::new()),
            hang,
        }
    }

    fn calls(connector: &FakeConnector) -> Vec<i32> {
        connector
            .calls
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    /// Regression: HA cluster metrics were always empty because the scraper
    /// dialled the cluster's stored host/port, where no member listens. A
    /// cluster must be reached through the primary connector instead.
    #[tokio::test]
    async fn postgres_cluster_is_scraped_through_its_primary_connector() {
        let fake = connector(false);
        let points = scrape_cluster(
            &cluster_service(41, "postgres"),
            Some(&fake),
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(
            calls(&fake),
            vec![41],
            "the connector must be asked for service 41"
        );
        assert!(
            points.is_none(),
            "an unavailable primary yields nothing to write, not an error"
        );
    }

    #[tokio::test]
    async fn cluster_primary_connect_is_bounded_by_the_timeout() {
        let fake = connector(true);
        let started = std::time::Instant::now();
        let points = scrape_cluster(
            &cluster_service(42, "postgres"),
            Some(&fake),
            Duration::from_millis(50),
        )
        .await;

        assert!(points.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a hung connector must not stall the scrape cycle"
        );
    }

    #[tokio::test]
    async fn cluster_without_connector_or_postgres_engine_is_skipped() {
        let points = scrape_cluster(
            &cluster_service(43, "postgres"),
            None,
            Duration::from_secs(1),
        )
        .await;
        assert!(points.is_none());

        let fake = connector(false);
        let points = scrape_cluster(
            &cluster_service(44, "redis"),
            Some(&fake),
            Duration::from_secs(1),
        )
        .await;
        assert!(points.is_none());
        assert!(
            calls(&fake).is_empty(),
            "only PostgreSQL clusters are dialled"
        );
    }

    fn commits(value: f64) -> MetricPoint {
        MetricPoint {
            time: chrono::Utc::now(),
            source_kind: SourceKind::Database,
            source_id: 7,
            name: "pg.commits_total".to_string(),
            value,
            kind: MetricKind::Counter,
            engine: Some("postgres".to_string()),
            environment: None,
            node_id: None,
            labels: HashMap::new(),
        }
    }

    #[test]
    fn effective_interval_keeps_the_configured_value_within_bounds() {
        assert_eq!(effective_interval_secs(30), (30, false));
        assert_eq!(effective_interval_secs(1), (MIN_INTERVAL_SECS, true));
        assert_eq!(
            effective_interval_secs(900),
            (temps_config::MAX_SCRAPE_INTERVAL_SECS, true)
        );
        assert_eq!(
            effective_interval_secs(temps_config::MAX_SCRAPE_INTERVAL_SECS),
            (temps_config::MAX_SCRAPE_INTERVAL_SECS, false)
        );
    }

    /// Scraping at the maximum interval, plus a slow cycle on top, must still
    /// leave whole intervals in the cache hit window: a ratio is served.
    #[tokio::test]
    async fn the_maximum_scrape_interval_still_serves_a_cache_hit_ratio() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));
        // The loop sleeps the interval after each cycle, so scrapes are the
        // interval plus the cycle's duration apart.
        let gap_secs = temps_config::MAX_SCRAPE_INTERVAL_SECS as i64 + 30;
        let start = chrono::DateTime::<chrono::Utc>::from_timestamp(1_760_000_000, 0).unwrap();
        let mut counters = (0.0, 0.0);
        let mut last = Vec::new();
        for scrape in 0..6 {
            counters.0 += 9_900.0;
            counters.1 += 100.0;
            let mut points = pg_blocks(0, counters.0, counters.1);
            for p in &mut points {
                p.time = start + chrono::Duration::seconds(scrape * gap_secs);
            }
            last = finish_points(&baselines, &windows, 7, points).await;
        }
        let ratio = served(&last, "pg.cache_hit_ratio").unwrap();
        assert!((ratio - 0.99).abs() < 1e-9, "{ratio}");
        assert!(served(&last, "pg.cache_blocks_accessed_15m").unwrap() >= 20_000.0);
    }

    // ── windowed Postgres cache hit ratio ──────────────────────────────────

    /// One Postgres scrape's raw, lifetime `blks_hit` / `blks_read` counters
    /// for each `(database, hit, read)`, as the collector reports them.
    fn pg_scrape(minute: i64, databases: &[(&str, f64, f64)]) -> Vec<MetricPoint> {
        let time = chrono::DateTime::<chrono::Utc>::from_timestamp(1_760_000_000, 0).unwrap()
            + chrono::Duration::minutes(minute);
        let mut points = Vec::new();
        for (db, hit, read) in databases {
            for (name, value) in [
                (crate::cache_hit_window::PG_BLKS_HIT, *hit),
                (crate::cache_hit_window::PG_BLKS_READ, *read),
            ] {
                points.push(MetricPoint {
                    time,
                    source_kind: SourceKind::Database,
                    source_id: 7,
                    name: name.to_string(),
                    value,
                    kind: MetricKind::Counter,
                    engine: Some("postgres".to_string()),
                    environment: None,
                    node_id: None,
                    labels: HashMap::from([("datname".to_string(), db.to_string())]),
                });
            }
        }
        points
    }

    fn pg_blocks(minute: i64, hit: f64, read: f64) -> Vec<MetricPoint> {
        pg_scrape(minute, &[("app", hit, read)])
    }

    /// [`pg_blocks`] plus the database's `stats_reset` time, as the
    /// collector reports it.
    fn pg_blocks_since(minute: i64, hit: f64, read: f64, stats_reset: f64) -> Vec<MetricPoint> {
        let mut points = pg_blocks(minute, hit, read);
        let mut reset = points[0].clone();
        reset.name = crate::cache_hit_window::PG_STATS_RESET.to_string();
        reset.value = stats_reset;
        reset.kind = MetricKind::Gauge;
        points.push(reset);
        points
    }

    /// The instance-wide value of `name`, the one the tiles and alarm read.
    fn served(points: &[MetricPoint], name: &str) -> Option<f64> {
        points
            .iter()
            .find(|p| p.name == name && p.labels.is_empty())
            .map(|p| p.value)
    }

    /// The scrape-to-store pipeline over minutes `minutes`, each scrape adding
    /// `hit`/`read` blocks to the running counters. Returns the last scrape's
    /// persisted points.
    async fn scrape_minutes(
        baselines: &CounterBaselines,
        windows: &CacheHitState,
        counters: &mut (f64, f64),
        minutes: std::ops::Range<i64>,
        (hit, read): (f64, f64),
    ) -> Vec<MetricPoint> {
        let mut last = Vec::new();
        for minute in minutes {
            counters.0 += hit;
            counters.1 += read;
            last = finish_points(
                baselines,
                windows,
                7,
                pg_blocks(minute, counters.0, counters.1),
            )
            .await;
            if let Some(ratio) = served(&last, "pg.cache_hit_ratio") {
                assert!((0.0..=1.0).contains(&ratio), "minute {minute}: {ratio}");
            }
        }
        last
    }

    /// Regression for a reported case: after a bulk load the lifetime ratio
    /// sat near 30%. The operator raised `shared_buffers` and restarted
    /// Postgres, after which the database served 99% of block reads from
    /// cache, but the console (and the "Low cache hit ratio" alarm) kept
    /// reading the lifetime counters and stayed near 30%.
    #[tokio::test]
    async fn cache_hit_ratio_follows_the_recent_workload_across_a_stats_reset() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));

        // Lifetime history: 30M hits, 70M reads (a 30% ratio).
        let mut counters = (30_000_000.0, 70_000_000.0);
        // The first scrape only records baselines; nothing is served yet.
        let first = finish_points(
            &baselines,
            &windows,
            7,
            pg_blocks(0, counters.0, counters.1),
        )
        .await;
        assert!(first.is_empty(), "{first:?}");

        // The bulk load keeps missing: 30% over the window.
        let during_load =
            scrape_minutes(&baselines, &windows, &mut counters, 1..20, (300.0, 700.0)).await;
        let ratio = served(&during_load, "pg.cache_hit_ratio").unwrap();
        assert!((ratio - 0.3).abs() < 1e-9, "{ratio}");

        // Restart that resets the statistics: the counters start again from
        // zero. The scrape after it must not see a negative delta.
        counters = (0.0, 0.0);
        let after_restart = scrape_minutes(
            &baselines,
            &windows,
            &mut counters,
            20..21,
            (9_900.0, 100.0),
        )
        .await;
        let ratio = served(&after_restart, "pg.cache_hit_ratio").unwrap();
        assert!(
            ratio > 0.3,
            "the reset interval counts as fresh accesses: {ratio}"
        );

        // Fifteen minutes of the tuned workload: the window holds only it.
        let tuned = scrape_minutes(
            &baselines,
            &windows,
            &mut counters,
            21..36,
            (9_900.0, 100.0),
        )
        .await;
        let ratio = served(&tuned, "pg.cache_hit_ratio").unwrap();
        assert!((ratio - 0.99).abs() < 1e-9, "{ratio}");
        assert_eq!(
            served(&tuned, "pg.cache_blocks_accessed_15m"),
            Some(15.0 * 10_000.0)
        );
        // Only the derived gauges are persisted, never the raw block counters.
        let names: HashSet<&str> = tuned.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(tuned.len(), 4, "per-database and instance-wide gauges");
        assert_eq!(
            names,
            HashSet::from(["pg.cache_hit_ratio", "pg.cache_blocks_accessed_15m"])
        );
    }

    /// Dropping a database takes its row out of `pg_stat_database`, so a
    /// counter summed over databases goes backwards. The instance-wide window
    /// must not read that as a reset and fill up with the remaining
    /// databases' lifetime totals.
    #[tokio::test]
    async fn dropping_a_database_does_not_inject_lifetime_history() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));
        // Lifetime: the app database 30M hits / 70M reads, a scratch
        // database with a large history of reads.
        let (mut app, mut scratch) = ((30_000_000.0, 70_000_000.0), (1_000.0, 5_000_000.0));
        for minute in 0..16 {
            app.0 += 9_900.0;
            app.1 += 100.0;
            scratch.1 += 10.0;
            finish_points(
                &baselines,
                &windows,
                7,
                pg_scrape(
                    minute,
                    &[("app", app.0, app.1), ("scratch", scratch.0, scratch.1)],
                ),
            )
            .await;
        }

        // The scratch database is dropped.
        app.0 += 9_900.0;
        app.1 += 100.0;
        let after_drop = finish_points(
            &baselines,
            &windows,
            7,
            pg_scrape(16, &[("app", app.0, app.1)]),
        )
        .await;

        let ratio = served(&after_drop, "pg.cache_hit_ratio").unwrap();
        assert!(ratio > 0.98, "the live workload still dominates: {ratio}");
        let accessed = served(&after_drop, "pg.cache_blocks_accessed_15m").unwrap();
        assert!(
            accessed < 200_000.0,
            "no lifetime totals in the window: {accessed}"
        );
    }

    /// `pg_stat_reset()` between two scrapes: hits fall below their old
    /// value but reads, already past theirs, look as if they kept growing.
    /// The interval mixing both sides of the reset must not count.
    #[tokio::test]
    async fn a_stats_reset_that_only_one_counter_shows_does_not_skew_the_ratio() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));
        let scrape = |minute, hit, read, reset| {
            finish_points(
                &baselines,
                &windows,
                7,
                pg_blocks_since(minute, hit, read, reset),
            )
        };
        scrape(0, 1_000_000.0, 5_000.0, 0.0).await;
        scrape(1, 2_000_000.0, 9_000.0, 0.0).await;
        // Reset, then 9,900 hits and 10,100 reads before the next scrape.
        // Hits fall below their old value, so the delta step sees that reset;
        // reads (10,100) are above theirs (9,000), so it reports a delta of
        // 1,100 and only `stats_reset` reveals the reset.
        scrape(2, 9_900.0, 10_100.0, 600.0).await;
        let mut last = Vec::new();
        for minute in 3..=16 {
            let since = (minute - 2) as f64 * 10_000.0;
            last = scrape(minute, 9_900.0 + since, 10_100.0 + since, 600.0).await;
        }

        // At minute 16 the window holds minutes 2 to 16. Minute 2's skewed
        // 9,900 / 1,100 is left out; minutes 3 to 16 are 10,000 / 10,000 each,
        // 280,000 accesses over 14 minutes, reported for the whole 15.
        assert_eq!(served(&last, "pg.cache_hit_ratio"), Some(0.5));
        assert_eq!(
            served(&last, "pg.cache_blocks_accessed_15m"),
            Some(300_000.0)
        );
        assert!(
            last.iter().all(|p| p.name != "pg.stats_reset"),
            "never persisted"
        );
    }

    /// The same reset right after the scrape that set the baselines (a Temps
    /// restart, a failover, a new database): that scrape only records the
    /// reset time, and the next interval is still recognised as mixed. No
    /// scrape ever serves a ratio that counts it.
    #[tokio::test]
    async fn a_stats_reset_right_after_the_baseline_scrape_does_not_skew_the_ratio() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));
        let first = finish_points(
            &baselines,
            &windows,
            7,
            pg_blocks_since(0, 1_000_000.0, 10_000.0, 0.0),
        )
        .await;
        assert!(first.is_empty(), "baselines only: {first:?}");
        // Reset, then 9,900 hits and 10,100 reads; 10,000 / 10,000 a minute
        // from then on.
        let mut served_ratios = Vec::new();
        for minute in 1..=17 {
            let since = (minute - 1) as f64 * 10_000.0;
            let out = finish_points(
                &baselines,
                &windows,
                7,
                pg_blocks_since(minute, 9_900.0 + since, 10_100.0 + since, 600.0),
            )
            .await;
            served_ratios.extend(served(&out, "pg.cache_hit_ratio"));
        }
        assert!(!served_ratios.is_empty());
        assert!(
            served_ratios.iter().all(|ratio| *ratio == 0.5),
            "{served_ratios:?}"
        );
    }

    /// After a Temps restart the windows refill from empty. Their first
    /// minutes are not 15 minutes of traffic: nothing is served until the
    /// window is whole, so the store's latest values stay those of the last
    /// whole window.
    #[tokio::test]
    async fn a_restart_serves_nothing_until_the_window_is_whole() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));
        // 200 block accesses per second at a 70% hit ratio.
        let mut counters = (30_000_000.0, 70_000_000.0);
        let mut last = Vec::new();
        for minute in 0..=15 {
            counters.0 += 8_400.0;
            counters.1 += 3_600.0;
            last = finish_points(
                &baselines,
                &windows,
                7,
                pg_blocks_since(minute, counters.0, counters.1, 0.0),
            )
            .await;
            if minute < 15 {
                assert_eq!(served(&last, "pg.cache_hit_ratio"), None, "{minute}");
                assert_eq!(
                    served(&last, "pg.cache_blocks_accessed_15m"),
                    None,
                    "{minute}"
                );
            }
        }
        let ratio = served(&last, "pg.cache_hit_ratio").unwrap();
        assert!((ratio - 0.7).abs() < 1e-9, "{ratio}");
        assert_eq!(
            served(&last, "pg.cache_blocks_accessed_15m"),
            Some(15.0 * 12_000.0)
        );
    }

    /// Failed scrapes keep the counter baselines, so the first good scrape
    /// after an outage carries the whole outage's block accesses. They must
    /// not be served as the last 15 minutes.
    #[tokio::test]
    async fn a_scrape_outage_is_not_served_as_the_last_15_minutes() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));
        let mut counters = (30_000_000.0, 70_000_000.0);
        finish_points(
            &baselines,
            &windows,
            7,
            pg_blocks(0, counters.0, counters.1),
        )
        .await;
        scrape_minutes(&baselines, &windows, &mut counters, 1..5, (9_900.0, 100.0)).await;

        // Minutes 5..45: every scrape fails (nothing reaches finish_points)
        // while a cold bulk load runs.
        counters.0 += 40.0 * 300.0;
        counters.1 += 40.0 * 700.0;
        let after_outage = finish_points(
            &baselines,
            &windows,
            7,
            pg_blocks(45, counters.0, counters.1),
        )
        .await;
        assert_eq!(served(&after_outage, "pg.cache_hit_ratio"), None);
        assert_eq!(served(&after_outage, "pg.cache_blocks_accessed_15m"), None);

        // The window refills from minute 45 and serves again once whole.
        let refilling = scrape_minutes(
            &baselines,
            &windows,
            &mut counters,
            46..47,
            (9_900.0, 100.0),
        )
        .await;
        assert_eq!(served(&refilling, "pg.cache_hit_ratio"), None);
        let next = scrape_minutes(
            &baselines,
            &windows,
            &mut counters,
            47..61,
            (9_900.0, 100.0),
        )
        .await;
        let ratio = served(&next, "pg.cache_hit_ratio").unwrap();
        assert!((ratio - 0.99).abs() < 1e-9, "{ratio}");
    }

    /// PostgreSQL 15+ keeps its statistics across a clean restart, so the
    /// lifetime counters never reset and their ratio barely moves. The window
    /// must follow the workload anyway.
    #[tokio::test]
    async fn cache_hit_ratio_follows_the_recent_workload_without_a_stats_reset() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let windows: CacheHitState = Arc::new(StdMutex::new(CacheHitWindows::default()));
        let mut counters = (30_000_000.0, 70_000_000.0);
        finish_points(
            &baselines,
            &windows,
            7,
            pg_blocks(0, counters.0, counters.1),
        )
        .await;

        let tuned =
            scrape_minutes(&baselines, &windows, &mut counters, 1..30, (9_900.0, 100.0)).await;

        let lifetime = counters.0 / (counters.0 + counters.1);
        assert!(lifetime < 0.31, "lifetime ratio stays near 30%: {lifetime}");
        let ratio = served(&tuned, "pg.cache_hit_ratio").unwrap();
        assert!((ratio - 0.99).abs() < 1e-9, "{ratio}");
    }

    /// A poisoned primary map must not report "changed" forever (which
    /// would reset the cluster's counter baselines on every cycle).
    #[test]
    fn poisoned_primary_map_still_tracks_the_primary() {
        let primaries: ClusterPrimaries = Arc::new(StdMutex::new(HashMap::new()));
        let poisoner = Arc::clone(&primaries);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the primary map");
        })
        .join();
        assert!(primaries.is_poisoned());

        assert!(primary_changed(&primaries, 7, "ha-pg-1"));
        assert!(!primary_changed(&primaries, 7, "ha-pg-1"));
    }

    /// Regression: after a failover the new primary's independent counters
    /// were diffed against the old primary's baseline. 100,000 commits on the
    /// old primary then 20,000 on the new one recorded 20,000 commits in one
    /// interval (counter-reset handling) that never happened.
    #[tokio::test]
    async fn failover_starts_a_fresh_counter_baseline() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        let primaries: ClusterPrimaries = Arc::new(StdMutex::new(HashMap::new()));

        // Two scrapes on the first primary: baseline, then a real delta.
        assert!(primary_changed(&primaries, 7, "ha-pg-1"));
        reset_baselines(&baselines, 7).await;
        assert!(apply_delta(&baselines, 7, vec![commits(100_000.0)])
            .await
            .is_empty());
        assert!(!primary_changed(&primaries, 7, "ha-pg-1"));
        let delta = apply_delta(&baselines, 7, vec![commits(100_050.0)]).await;
        assert_eq!(delta.first().map(|p| p.value), Some(50.0));

        // Failover: the new primary's counters start a fresh baseline.
        assert!(primary_changed(&primaries, 7, "ha-pg-2"));
        reset_baselines(&baselines, 7).await;
        let after_failover = apply_delta(&baselines, 7, vec![commits(20_000.0)]).await;
        assert!(
            after_failover.is_empty(),
            "no delta may be recorded across a change of primary, got {:?}",
            after_failover.iter().map(|p| p.value).collect::<Vec<_>>()
        );
        let next = apply_delta(&baselines, 7, vec![commits(20_010.0)]).await;
        assert_eq!(next.first().map(|p| p.value), Some(10.0));
    }

    #[tokio::test]
    async fn resetting_one_cluster_keeps_other_services_baselines() {
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));
        apply_delta(&baselines, 7, vec![commits(1.0)]).await;
        let mut other = commits(5.0);
        other.source_id = 8;
        apply_delta(&baselines, 8, vec![other]).await;

        reset_baselines(&baselines, 7).await;

        let keys: Vec<i32> = baselines
            .read()
            .await
            .keys()
            .map(|(sid, _, _)| *sid)
            .collect();
        assert_eq!(keys, vec![8]);
    }
    // ── urlencoded ─────────────────────────────────────────────────────────

    #[test]
    fn urlencoded_passthrough_plain() {
        assert_eq!(urlencoded("mypassword"), "mypassword");
    }

    #[test]
    fn urlencoded_encodes_special_chars() {
        assert_eq!(urlencoded("p@ss:word"), "p%40ss%3Aword");
    }

    #[test]
    fn urlencoded_encodes_percent_sign() {
        // A literal % must be encoded as %25 to prevent double-encoding.
        assert_eq!(urlencoded("p%40ss"), "p%2540ss");
    }

    #[test]
    fn urlencoded_encodes_plus_and_brackets() {
        assert_eq!(urlencoded("a+b[c]"), "a%2Bb%5Bc%5D");
    }

    // ── build_connection_string ────────────────────────────────────────────

    #[test]
    fn urlencoded_slash() {
        assert_eq!(urlencoded("a/b"), "a%2Fb");
    }

    fn params(pairs: &[(&str, &str)]) -> ServiceParams {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
            .collect()
    }

    /// Regression: a MariaDB service had no connection string builder, so
    /// metrics for it could never be collected.
    #[test]
    fn mariadb_connects_as_root_with_the_app_user_as_fallback() {
        let service = cluster_service(5, "mariadb");
        let p = params(&[
            ("host", "localhost"),
            ("port", "33061"),
            ("database", "appdb"),
            ("username", "app"),
            ("password", "app:p@ss"),
            ("root_password", "r00t/pw#"),
        ]);

        assert_eq!(
            build_connection_string(&service, &p),
            Ok("mysql://root:r00t%2Fpw%23@localhost:33061/".to_string())
        );
        assert_eq!(
            mariadb_app_user_connection_string(&p),
            Some("mysql://app:app%3Ap%40ss@localhost:33061/".to_string())
        );
    }

    #[test]
    fn mariadb_without_root_password_connects_as_the_app_user() {
        let service = cluster_service(6, "MariaDB");
        let p = params(&[("username", "app"), ("password", "secret12")]);
        assert_eq!(
            build_connection_string(&service, &p),
            Ok("mysql://app:secret12@localhost:3306/".to_string())
        );

        let err = build_connection_string(&service, &params(&[]))
            .expect_err("no credentials at all cannot be scraped");
        assert!(err.contains("Service 6"), "error names the service: {err}");
    }

    /// Regression: a service placed on a worker node is stored with host
    /// `localhost`, so the scraper dialled the control plane and never
    /// reached it. It must dial the worker's data address, where the agent
    /// publishes the service's host port.
    #[test]
    fn worker_placed_mariadb_is_dialled_at_its_node_data_address() {
        let mut service = cluster_service(12, "mariadb");
        service.node_id = Some(4);
        let workers = HashMap::from([(4, "10.100.0.7".to_string())]);
        let mut p = params(&[
            ("host", "localhost"),
            ("port", "33061"),
            ("username", "app"),
            ("password", "app-secret"),
            ("root_password", "rootpw12"),
        ]);

        let address = worker_data_address(service.node_id, &workers).expect("node 4 is known");
        use_worker_host(&mut p, address.expect("node 4 is a worker"));

        assert_eq!(
            build_connection_string(&service, &p),
            Ok("mysql://root:rootpw12@10.100.0.7:33061/".to_string())
        );
        assert_eq!(
            mariadb_app_user_connection_string(&p),
            Some("mysql://app:app-secret@10.100.0.7:33061/".to_string())
        );
    }

    #[test]
    fn worker_host_applies_to_every_engine() {
        let mut service = cluster_service(13, "postgres");
        service.node_id = Some(4);
        let mut p = params(&[
            ("host", "127.0.0.1"),
            ("port", "25432"),
            ("username", "postgres"),
            ("password", "pw"),
            ("database", "app"),
        ]);
        use_worker_host(&mut p, "10.100.0.7");
        assert_eq!(
            build_connection_string(&service, &p),
            Ok("postgresql://postgres:pw@10.100.0.7:25432/app".to_string())
        );
    }

    #[test]
    fn control_plane_services_keep_their_stored_host() {
        let workers = HashMap::from([(4, "10.100.0.7".to_string())]);
        assert_eq!(worker_data_address(None, &workers), Ok(None));
        assert_eq!(
            worker_data_address(Some(CONTROL_PLANE_NODE_ID), &workers),
            Ok(None)
        );
    }

    #[test]
    fn unknown_worker_node_is_reported_not_dialled_locally() {
        assert_eq!(worker_data_address(Some(9), &HashMap::new()), Err(9));
    }

    #[test]
    fn worker_host_keeps_an_explicit_host_and_brackets_ipv6() {
        let mut explicit = params(&[("host", "db.internal")]);
        use_worker_host(&mut explicit, "10.100.0.7");
        assert_eq!(param_str(&explicit, "host"), "db.internal");

        for loopback in ["", "localhost", "127.0.0.1", "::1", "0.0.0.0"] {
            let mut p = params(&[("host", loopback)]);
            use_worker_host(&mut p, "fd00::7");
            assert_eq!(
                param_str(&p, "host"),
                "[fd00::7]",
                "stored host {loopback:?}"
            );
        }
    }

    /// Names containers the way the engines do, without the providers layer,
    /// and confirms `postgres-orders` at 10.213.0.21; any other container is
    /// unknown to its daemon.
    struct PrefixedContainers;

    #[async_trait::async_trait]
    impl ContainerEndpointResolver for PrefixedContainers {
        async fn confirmed_address(
            &self,
            container: &temps_core::managed_service_address::ContainerEndpoint,
        ) -> Result<std::net::IpAddr, String> {
            match container.name.as_str() {
                "postgres-orders" => Ok("10.213.0.21".parse().unwrap()),
                other => Err(format!("no container named {other}")),
            }
        }

        fn container_endpoint(
            &self,
            service_type: &str,
            service_name: &str,
            _parameters: &serde_json::Value,
        ) -> Option<temps_core::managed_service_address::ContainerEndpoint> {
            let port = match service_type {
                "postgres" => 5432,
                "redis" => 6379,
                _ => return None,
            };
            Some(temps_core::managed_service_address::ContainerEndpoint {
                name: format!("{service_type}-{service_name}"),
                port,
            })
        }
    }

    fn standalone_service(id: i32, service_type: &str, name: &str) -> external_services::Model {
        let mut service = cluster_service(id, service_type);
        service.name = name.to_string();
        service.topology = "standalone".to_string();
        service
    }

    /// Regression: a control plane running in a container dialled the stored
    /// `localhost:<published port>`, which is its own loopback, and never
    /// reached a service on its own Docker daemon. It connects over the
    /// network they share, on the engine's port, at the address the daemon
    /// confirms for the container, never at its name.
    #[tokio::test]
    async fn containerized_control_plane_scrapes_a_local_service_at_its_confirmed_address() {
        let service = standalone_service(21, "postgres", "orders");
        let mut p = params(&[
            ("host", "localhost"),
            ("port", "6097"),
            ("username", "postgres"),
            ("password", "pw"),
            ("database", "app"),
        ]);

        use_container_endpoint(
            &mut p,
            &service,
            Some(&PrefixedContainers),
            ExecutionEnvironment::Docker,
        )
        .await
        .unwrap();

        assert_eq!(
            build_connection_string(&service, &p),
            Ok("postgresql://postgres:pw@10.213.0.21:5432/app".to_string())
        );
    }

    /// No scrape, and so no credentials sent, when the daemon cannot confirm
    /// the container.
    #[tokio::test]
    async fn an_unconfirmed_container_address_skips_the_scrape() {
        let service = standalone_service(25, "redis", "gone");
        let mut p = params(&[("host", "localhost"), ("port", "7043")]);

        let error = use_container_endpoint(
            &mut p,
            &service,
            Some(&PrefixedContainers),
            ExecutionEnvironment::Docker,
        )
        .await
        .unwrap_err();

        assert!(error.contains("redis-gone"), "{error}");
        assert_eq!(param_str(&p, "host"), "localhost");
    }

    #[tokio::test]
    async fn native_control_plane_keeps_scraping_the_stored_loopback_address() {
        let service = standalone_service(22, "redis", "cache");
        let mut p = params(&[("host", "localhost"), ("port", "7043")]);

        use_container_endpoint(
            &mut p,
            &service,
            Some(&PrefixedContainers),
            ExecutionEnvironment::Host,
        )
        .await
        .unwrap();

        assert_eq!(
            build_connection_string(&service, &p),
            Ok("redis://localhost:7043".to_string())
        );
    }

    #[tokio::test]
    async fn container_endpoint_keeps_an_explicit_host_and_unknown_engines() {
        let explicit_service = standalone_service(23, "redis", "cache");
        let mut explicit = params(&[("host", "db.internal"), ("port", "7043")]);
        use_container_endpoint(
            &mut explicit,
            &explicit_service,
            Some(&PrefixedContainers),
            ExecutionEnvironment::Docker,
        )
        .await
        .unwrap();
        assert_eq!(param_str(&explicit, "host"), "db.internal");
        assert_eq!(param_str(&explicit, "port"), "7043");

        // No resolver, or an engine it does not know: the stored address stays.
        let unknown_service = standalone_service(24, "mariadb", "shop");
        for resolver in [
            None,
            Some(&PrefixedContainers as &dyn ContainerEndpointResolver),
        ] {
            let mut p = params(&[("host", "localhost"), ("port", "33061")]);
            use_container_endpoint(
                &mut p,
                &unknown_service,
                resolver,
                ExecutionEnvironment::Docker,
            )
            .await
            .unwrap();
            assert_eq!(param_str(&p, "host"), "localhost");
            assert_eq!(param_str(&p, "port"), "33061");
        }
    }

    /// The MariaDB collector reports raw cumulative status counters; the
    /// scraper must turn them into per-interval deltas (queries per interval,
    /// not queries since the server started).
    #[tokio::test]
    async fn mariadb_status_counters_become_per_interval_deltas() {
        use crate::collector::mariadb::{build_points, parse_name_value_rows, MariaDbSnapshot};

        let config = CollectorConfig::new(11, SourceKind::Database, "unused");
        let snapshot = |questions: &str, connected: &str| MariaDbSnapshot {
            status: parse_name_value_rows([
                ("Questions".to_string(), questions.to_string()),
                ("Threads_connected".to_string(), connected.to_string()),
            ]),
            ..Default::default()
        };
        let baselines: CounterBaselines = Arc::new(RwLock::new(HashMap::new()));

        let first = apply_delta(
            &baselines,
            11,
            build_points(&snapshot("1000", "4"), &config),
        )
        .await;
        assert!(
            first.iter().all(|p| p.name != "mariadb.queries_total"),
            "the first scrape only records the counter baseline"
        );
        assert!(first.iter().any(|p| p.name == "mariadb.connections"));

        let second = apply_delta(
            &baselines,
            11,
            build_points(&snapshot("1250", "5"), &config),
        )
        .await;
        let value = |name: &str| second.iter().find(|p| p.name == name).map(|p| p.value);
        assert_eq!(value("mariadb.queries_total"), Some(250.0));
        assert_eq!(
            value("mariadb.connections"),
            Some(5.0),
            "gauges pass through"
        );

        // Server restart: counters start over.
        let third = apply_delta(&baselines, 11, build_points(&snapshot("30", "1"), &config)).await;
        assert_eq!(
            third
                .iter()
                .find(|p| p.name == "mariadb.queries_total")
                .map(|p| p.value),
            Some(30.0)
        );
    }

    #[tokio::test]
    async fn apply_delta_skips_first_scrape() {
        let last = Arc::new(RwLock::new(HashMap::new()));
        let pt = MetricPoint {
            time: chrono::Utc::now(),
            source_kind: SourceKind::Database,
            source_id: 1,
            name: "pg.blks_read_total".into(),
            value: 1000.0,
            kind: MetricKind::Counter,
            engine: Some("postgres".into()),
            environment: None,
            node_id: None,
            labels: HashMap::new(),
        };

        let out = apply_delta(&last, 1, vec![pt]).await;
        // First scrape: should be skipped
        assert!(
            out.is_empty(),
            "Expected no output on first counter scrape (no baseline)"
        );

        let guard = last.read().await;
        assert_eq!(
            *guard
                .get(&(1, "pg.blks_read_total".to_string(), String::new()))
                .unwrap(),
            1000.0
        );
    }

    #[tokio::test]
    async fn apply_delta_computes_delta_on_second_scrape() {
        let last = Arc::new(RwLock::new(HashMap::new()));

        let make_pt = |val: f64| MetricPoint {
            time: chrono::Utc::now(),
            source_kind: SourceKind::Database,
            source_id: 1,
            name: "pg.blks_read_total".into(),
            value: val,
            kind: MetricKind::Counter,
            engine: Some("postgres".into()),
            environment: None,
            node_id: None,
            labels: HashMap::new(),
        };

        // First scrape: sets baseline
        let _ = apply_delta(&last, 1, vec![make_pt(1000.0)]).await;

        // Second scrape: compute delta
        let out = apply_delta(&last, 1, vec![make_pt(1250.0)]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].value, 250.0);
    }

    #[tokio::test]
    async fn apply_delta_detects_counter_reset() {
        let last = Arc::new(RwLock::new(HashMap::new()));

        let make_pt = |val: f64| MetricPoint {
            time: chrono::Utc::now(),
            source_kind: SourceKind::Database,
            source_id: 1,
            name: "redis.evicted_keys_total".into(),
            value: val,
            kind: MetricKind::Counter,
            engine: Some("redis".into()),
            environment: None,
            node_id: None,
            labels: HashMap::new(),
        };

        // Baseline
        let _ = apply_delta(&last, 1, vec![make_pt(5000.0)]).await;

        // Counter reset: service restarted, value now 50
        let out = apply_delta(&last, 1, vec![make_pt(50.0)]).await;
        assert_eq!(out.len(), 1);
        // Reset detected: use raw value 50 as delta, not 50 - 5000 = -4950
        assert_eq!(out[0].value, 50.0);
    }

    #[tokio::test]
    async fn apply_delta_passes_gauges_through() {
        let last = Arc::new(RwLock::new(HashMap::new()));

        let pt = MetricPoint {
            time: chrono::Utc::now(),
            source_kind: SourceKind::Database,
            source_id: 1,
            name: "pg.connections_active".into(),
            value: 42.0,
            kind: MetricKind::Gauge,
            engine: Some("postgres".into()),
            environment: None,
            node_id: None,
            labels: HashMap::new(),
        };

        // Gauges always pass through on first and subsequent scrapes
        let out = apply_delta(&last, 1, vec![pt]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].value, 42.0);
    }

    #[tokio::test]
    async fn apply_delta_no_baseline_pollution_across_sources() {
        // Counter for source_id=1 and source_id=2 should be tracked separately
        let last = Arc::new(RwLock::new(HashMap::new()));

        let make_pt = |source_id: i32, val: f64| MetricPoint {
            time: chrono::Utc::now(),
            source_kind: SourceKind::Database,
            source_id,
            name: "pg.blks_read_total".into(),
            value: val,
            kind: MetricKind::Counter,
            engine: Some("postgres".into()),
            environment: None,
            node_id: None,
            labels: HashMap::new(),
        };

        // Set baseline for source 1
        let _ = apply_delta(&last, 1, vec![make_pt(1, 100.0)]).await;
        // Set baseline for source 2
        let _ = apply_delta(&last, 2, vec![make_pt(2, 200.0)]).await;

        // Second scrape for source 1
        let out1 = apply_delta(&last, 1, vec![make_pt(1, 150.0)]).await;
        assert_eq!(out1[0].value, 50.0, "source 1 delta should be 50");

        // Second scrape for source 2
        let out2 = apply_delta(&last, 2, vec![make_pt(2, 250.0)]).await;
        assert_eq!(out2[0].value, 50.0, "source 2 delta should be 50");
    }

    #[tokio::test]
    async fn apply_delta_keeps_label_series_independent() {
        // Same metric name, different label sets (two databases + one
        // unlabelled instance aggregate) must each track their own baseline.
        // Before the labels-aware key they shared (source_id, name) and
        // clobbered each other's previous value every scrape.
        let last = Arc::new(RwLock::new(HashMap::new()));

        let make_pt = |datname: Option<&str>, val: f64| {
            let mut labels = HashMap::new();
            if let Some(d) = datname {
                labels.insert("datname".to_string(), d.to_string());
            }
            MetricPoint {
                time: chrono::Utc::now(),
                source_kind: SourceKind::Database,
                source_id: 1,
                name: "pg.commits_total".into(),
                value: val,
                kind: MetricKind::Counter,
                engine: Some("postgres".into()),
                environment: None,
                node_id: None,
                labels,
            }
        };

        // First scrape: baselines for db "app" (100), db "other" (10), and the
        // unlabelled instance aggregate (110 = 100 + 10).
        let out = apply_delta(
            &last,
            1,
            vec![
                make_pt(Some("app"), 100.0),
                make_pt(Some("other"), 10.0),
                make_pt(None, 110.0),
            ],
        )
        .await;
        assert!(out.is_empty(), "first scrape sets baselines, emits nothing");

        // Second scrape: each series advances independently.
        let out = apply_delta(
            &last,
            1,
            vec![
                make_pt(Some("app"), 130.0),  // +30
                make_pt(Some("other"), 12.0), // +2
                make_pt(None, 142.0),         // +32
            ],
        )
        .await;

        let by_db = |d: &str| {
            out.iter()
                .find(|p| p.labels.get("datname").map(String::as_str) == Some(d))
                .map(|p| p.value)
        };
        let instance = out.iter().find(|p| p.labels.is_empty()).map(|p| p.value);

        assert_eq!(by_db("app"), Some(30.0), "app db delta");
        assert_eq!(by_db("other"), Some(2.0), "other db delta");
        assert_eq!(instance, Some(32.0), "instance aggregate delta");
    }

    #[test]
    fn labels_key_is_order_independent() {
        let mut a = HashMap::new();
        a.insert("x".to_string(), "1".to_string());
        a.insert("y".to_string(), "2".to_string());
        let mut b = HashMap::new();
        b.insert("y".to_string(), "2".to_string());
        b.insert("x".to_string(), "1".to_string());
        assert_eq!(labels_key(&a), labels_key(&b));
        assert_eq!(labels_key(&HashMap::new()), "");
    }
}
