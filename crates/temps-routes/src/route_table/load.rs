// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Building the route table from the database: `load_routes` and the eight
//! phases it runs in order, each reading one source of routes into the
//! shared [`RouteLoadState`].

use super::route_rows::RouteRows;
use super::*;
use sea_orm::{ColumnTrait, JoinType, QueryFilter, QuerySelect, RelationTrait};
use temps_config::deployment_config::EnvironmentDeploymentConfigExt;
use temps_entities::{
    custom_routes, environment_domains, project_custom_domains, sandbox_preview_hosts, sandboxes,
    settings,
};

/// Port overrides take precedence over the matching Compose service's
/// detected path. Never borrow the first public service's path for another.
fn compose_probe_path<'a>(
    config: Option<&'a temps_entities::preset::PresetConfig>,
    target: Option<&(String, i32)>,
) -> Option<&'a str> {
    let (service, port) = target?;
    let Some(temps_entities::preset::PresetConfig::DockerCompose(config)) = config else {
        return Some("/");
    };
    config
        .public_ports
        .iter()
        .find(|public| public.service == *service && i32::from(public.port) == *port)
        .and_then(|public| public.health_check_path.as_deref())
        .or_else(|| {
            config
                .compose_services
                .iter()
                .find(|candidate| candidate.name == *service)
                .and_then(|candidate| candidate.health_check_path.as_deref())
        })
        .or(Some("/"))
}

/// Everything one rebuild accumulates while its phases run, in the order
/// `load_routes` threads it through them.
#[cfg_attr(test, derive(Default))]
struct RouteLoadState {
    /// Settings read once per rebuild.
    app_settings: AppSettings,
    preview_domain: String,
    /// Base domain -> public hostname strategy, from managed domains.
    hostname_strategies: HashMap<String, PublicHostnameStrategy>,
    /// Legacy exact routes (environment, custom-domain and discovered hosts).
    routes: HashMap<String, RouteInfo>,
    /// Hostnames whose backend is the environment's primary service.
    primary_route_hosts: HashSet<String>,
    sleeping_environments: Vec<SleepingEnvironmentEntry>,
    /// App hostnames with no live upstream, answered 503 by the proxy.
    unavailable: UnavailableHosts,
    /// Addresses whose audience is `private` (ADR 064 D5).
    private_meta: HashMap<String, PrivateAddress>,
    /// Addresses whose audience is `signed_in` (ADR 065 D7).
    gated_meta: HashMap<String, GatedMeta>,
    projects_cache: HashMap<i32, Arc<projects::Model>>,
    environments_cache: HashMap<i32, Arc<environments::Model>>,
    deployments_cache: HashMap<i32, Arc<deployments::Model>>,
    /// The rows the phases look up by id, read a set at a time.
    rows: RouteRows,
    /// node_id -> private address, for multi-node routing.
    nodes_cache: HashMap<i32, String>,
    /// ADR 065 D6: who each `tailnet_users` address admits, read once.
    principals: Option<HashMap<String, Vec<temps_core::tailnet::TailnetPrincipal>>>,
    /// ADR 068 D3: the hosts a tunnel generated for each environment (phase
    /// 1), beside which phase 4 serves its public Compose services.
    tunnel_environment_hosts: HashMap<i32, Vec<String>>,
    /// Every hostname an `environment_domains` row holds (phase 1), live or
    /// not, lowercased. A project custom domain never takes one (phase 3).
    generated_hosts: HashSet<String>,
    /// Every project custom domain (phase 3) that names an existing
    /// environment, lowercased, whether or not a deployment serves it right
    /// now. A custom route never takes one.
    project_custom_domain_hosts: HashSet<String>,
    /// Operator custom routes (phase 2), by route type.
    http_routes_map: HashMap<String, RouteInfo>,
    tls_routes_map: HashMap<String, RouteInfo>,
    http_wildcards_matcher: WildcardMatcher,
    tls_wildcards_matcher: WildcardMatcher,
    /// Custom routes (phase 2) that passed validation, with their normalised
    /// domain. They are placed only after every project and environment
    /// hostname is known (`apply_custom_routes`), so a custom route can never
    /// take a name the platform serves.
    /// Each carries the addresses its upstream passed the check with.
    custom_route_candidates: Vec<(String, custom_routes::Model, UpstreamAddresses)>,
    /// Status-page hostnames (phase 7).
    status_page_hosts: HashMap<String, StatusPageHostRoute>,
    /// Sandbox previews that may get a certificate (phase 8).
    preview_cert_hosts: HashSet<String>,
    /// One-label `*.temps.local` names another owner holds in the DNS
    /// registry (a managed service, a node, a static record): an
    /// environment's subdomain alias yields to them and is not routed
    /// (ADR-105 D7).
    taken_aliases: HashSet<String>,
    /// Worker nodes that stopped sending heartbeats, sorted: their replicas
    /// are passed over while another can serve (`mark_silent_nodes`).
    silent_nodes: Vec<i32>,
}

/// What `assemble_snapshot` hands back for publication.
struct AssembledRoutes {
    snapshot: Arc<RouteTableSnapshot>,
    sleeping_environments: Vec<SleepingEnvironmentEntry>,
    environments_cache: HashMap<i32, Arc<environments::Model>>,
    /// Whether the path routes were read now. When their read fails the
    /// previous snapshot's are kept, with the backends they pointed at then,
    /// so the reload must not count as having applied a route change.
    path_routes_reloaded: bool,
}

/// The pin for a custom route upstream, or `None` for an IP literal, which is
/// dialled as written and has nothing to re-resolve.
fn custom_route_pin(
    host: &str,
    port: i32,
    addresses: UpstreamAddresses,
) -> Option<Arc<PinnedUpstream>> {
    let is_literal = host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok();
    if is_literal {
        return None;
    }
    // The port passed the check that produced `addresses`; a value that
    // does not fit is refused rather than dialled.
    let (port, addresses) = match u16::try_from(port) {
        Ok(port) => (port, addresses),
        Err(_) => (
            0,
            UpstreamAddresses::Refused(format!("port {port} is out of range")),
        ),
    };
    Some(Arc::new(PinnedUpstream::new(host, port, addresses)))
}

/// How many upstream names are resolved at once while vetting custom routes.
const UPSTREAM_VETTING_CONCURRENCY: usize = 8;

/// Check every candidate's upstream, a few at a time, and return one verdict per
/// candidate in the same order.
///
/// A name that does not resolve is kept, as [`UpstreamAddresses::Pending`]:
/// route reloads are driven by database notifications only, so a route
/// dropped on a transient resolver error would stay down until the next
/// unrelated change. It is not dialled until the pin's refresh resolves it. A
/// name that resolves to a forbidden address, or any forbidden literal, is
/// refused.
async fn vet_custom_route_upstreams(
    candidates: &[(String, custom_routes::Model)],
) -> Vec<Result<UpstreamAddresses, temps_core::route_policy::RouteUpstreamError>> {
    let mut verdicts = Vec::with_capacity(candidates.len());
    for chunk in candidates.chunks(UPSTREAM_VETTING_CONCURRENCY) {
        let mut set = tokio::task::JoinSet::new();
        for (index, (_, route)) in chunk.iter().enumerate() {
            let host = route.host.clone();
            let port = route.port;
            set.spawn(async move {
                (
                    index,
                    temps_core::route_policy::resolve_upstream(&host, port).await,
                )
            });
        }
        let mut chunk_verdicts: Vec<Option<Result<UpstreamAddresses, _>>> =
            (0..chunk.len()).map(|_| None).collect();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((index, verdict)) => {
                    let verdict = match verdict {
                        Err(error) if error.is_unresolvable() => {
                            warn!(
                                "Keeping a custom route whose upstream could not be checked: {}. \
                                 It is not served until its upstream resolves.",
                                error
                            );
                            Ok(UpstreamAddresses::Pending)
                        }
                        other => other.map(UpstreamAddresses::Allowed),
                    };
                    chunk_verdicts[index] = Some(verdict);
                }
                Err(join_error) => {
                    error!("Custom route upstream check did not finish: {}", join_error);
                }
            }
        }
        for (index, verdict) in chunk_verdicts.into_iter().enumerate() {
            verdicts.push(verdict.unwrap_or_else(|| {
                Err(temps_core::route_policy::RouteUpstreamError::Unresolvable {
                    host: chunk[index].1.host.clone(),
                    detail: "the check did not finish".to_string(),
                })
            }));
        }
    }
    verdicts
}

impl CachedPeerTable {
    /// Load all routes from the database into the cache with full models.
    /// This queries environment_domains, custom_routes, and project_custom_domains.
    /// Returns a list of sleeping on-demand environments that were skipped during route loading.
    pub async fn load_routes(&self) -> Result<Vec<SleepingEnvironmentEntry>, RouteLoadError> {
        let _reload_guard = self.route_reload_lock.lock().await;

        // Before reading any route: a change numbered at or below this
        // committed before the read, so this reload includes it.
        let route_change = self.route_change_before_reload().await;

        // Read under the reload lock: the liveness watch compares what it
        // reads against what the last reload used.
        let silent_nodes = self.silent_node_ids().await?;

        let routes = HashMap::new();
        // Hostnames whose backend is the environment's PRIMARY service: the
        // route built from the first public Compose port (or the only
        // service of a non-Compose project). Per-service hostnames
        // (`<service>--<env>`) and custom domains pinned to a service are
        // never recorded. Path routes (ADR 050) resolve their target from
        // this set, so a secondary Compose service can never be selected by
        // hostname ordering.
        let primary_route_hosts: HashSet<String> = HashSet::new();
        let sleeping_environments: Vec<SleepingEnvironmentEntry> = Vec::new();
        // App hostnames skipped below because their deployment has no live
        // upstream. Served as a 503 by the proxy instead of the console.
        let unavailable = UnavailableHosts::default();
        // Addresses whose audience is `private` (ADR 064 D5): routed like any
        // other below, then moved out of everything this proxy serves.
        let private_meta: HashMap<String, PrivateAddress> = HashMap::new();
        // Addresses whose audience is `signed_in` (ADR 065 D7): served like
        // public ones, with the gate every listener puts in front of them.
        let gated_meta: HashMap<String, GatedMeta> = HashMap::new();

        // Build entity caches as we go - only cache what we actually need for routing
        let projects_cache: HashMap<i32, Arc<projects::Model>> = HashMap::new();
        let environments_cache: HashMap<i32, Arc<environments::Model>> = HashMap::new();
        let deployments_cache: HashMap<i32, Arc<deployments::Model>> = HashMap::new();
        // Node cache: maps node_id -> private_address for multi-node routing
        let nodes_cache: HashMap<i32, String> = HashMap::new();

        // Fetch preview-domain and hostname settings once per rebuild.
        let app_settings = settings::Entity::find()
            .one(self.db.as_ref())
            .await?
            .map(|s| AppSettings::from_json(s.data))
            .unwrap_or_default();
        let preview_domain = app_settings.preview_domain.clone();

        // Build a base-domain -> strategy map from managed domains once per
        // rebuild. Only the per-service hostname layout varies by strategy; env
        // and deployment hosts are strategy-independent.
        let hostname_strategies: std::collections::HashMap<String, PublicHostnameStrategy> =
            temps_entities::dns_managed_domains::Entity::find()
                .all(self.db.as_ref())
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|d| {
                    (
                        d.domain.to_ascii_lowercase(),
                        PublicHostnameStrategy::from_db_str(&d.generated_hostname_mode),
                    )
                })
                .collect();

        debug!(
            "Loaded public hostname settings: preview_domain={}, managed_domain_modes={}",
            preview_domain,
            hostname_strategies.len()
        );

        debug!("Loading route table from database...");

        // ADR 065 D6: who each `tailnet_users` address admits, read in one
        // query the first time such an address is found.
        let principals: Option<HashMap<String, Vec<temps_core::tailnet::TailnetPrincipal>>> = None;

        let mut state = RouteLoadState {
            app_settings,
            preview_domain,
            hostname_strategies,
            routes,
            primary_route_hosts,
            sleeping_environments,
            unavailable,
            private_meta,
            gated_meta,
            projects_cache,
            environments_cache,
            deployments_cache,
            rows: self.route_rows(),
            nodes_cache,
            principals,
            tunnel_environment_hosts: HashMap::new(),
            generated_hosts: HashSet::new(),
            project_custom_domain_hosts: HashSet::new(),
            http_routes_map: HashMap::new(),
            tls_routes_map: HashMap::new(),
            http_wildcards_matcher: WildcardMatcher::new(),
            tls_wildcards_matcher: WildcardMatcher::new(),
            custom_route_candidates: Vec::new(),
            status_page_hosts: HashMap::new(),
            preview_cert_hosts: HashSet::new(),
            taken_aliases: self.taken_alias_names().await?,
            silent_nodes: silent_nodes.clone(),
        };

        self.load_environment_domain_routes(&mut state).await?;
        self.load_custom_routes(&mut state).await?;
        self.load_environment_routes(&mut state).await?;
        self.load_active_deployment_routes(&mut state).await?;
        // Freeze generated ownership before processing any custom row, including
        // its redirect, private audience and authentication metadata.
        state
            .generated_hosts
            .extend(state.routes.keys().map(|host| gate_host_key(host)));
        state
            .generated_hosts
            .extend(state.unavailable.exact.keys().cloned());
        state.generated_hosts.extend(
            state
                .sleeping_environments
                .iter()
                .map(|entry| gate_host_key(&entry.domain)),
        );
        self.load_project_custom_domain_routes(&mut state).await?;
        self.apply_custom_routes(&mut state);
        self.load_discovered_routes(&mut state).await?;
        self.load_status_page_host_routes(&mut state).await?;
        self.load_preview_cert_hosts(&mut state).await;

        let per_row_reads = state.rows.per_row_reads();
        if per_row_reads > 0 {
            debug!(
                per_row_reads,
                "Route rows no set read covered were read one at a time"
            );
        }
        #[cfg(test)]
        self.route_rows_probe
            .per_row_reads
            .store(per_row_reads, std::sync::atomic::Ordering::Release);

        let AssembledRoutes {
            snapshot: new_snapshot,
            sleeping_environments,
            environments_cache,
            path_routes_reloaded,
        } = self.assemble_snapshot(state).await?;
        self.record_silent_nodes(silent_nodes);

        // Atomically replace all route tables
        let route_count = new_snapshot.legacy.exact.len();
        let http_routes_count = new_snapshot.http_routes.len();
        let tls_routes_count = new_snapshot.tls_routes.len();
        let http_wildcards_count = new_snapshot.http_wildcards.len();
        let tls_wildcards_count = new_snapshot.tls_wildcards.len();
        let legacy_wildcards_count = new_snapshot.legacy.wildcards.len();
        let unavailable_count = new_snapshot.unavailable.len();

        // Collect on-demand configs for awake environments so the idle sweep can track them.
        let on_demand_configs: Vec<OnDemandConfigEntry> = environments_cache
            .values()
            .filter(|env| !env.sleeping)
            .filter_map(|env| {
                let dc = env.deployment_config.as_ref()?;
                if dc.on_demand {
                    Some(OnDemandConfigEntry {
                        environment_id: env.id,
                        idle_timeout_seconds: dc.idle_timeout_seconds,
                        wake_timeout_seconds: dc.wake_timeout_seconds,
                    })
                } else {
                    None
                }
            })
            .collect();

        // Three-phase publication keeps route ownership conservative while
        // the separate sleeping-domain snapshot changes:
        // old routes/old sleeping -> old routes/(old ∪ new) ownership/new sleeping
        // -> new routes/new ownership/new sleeping. Thus a transition can only
        // suppress a wake briefly; it can never wake the wrong environment.
        let old_snapshot = self.route_snapshot.load_full();
        let mut transition = (*old_snapshot).clone();
        transition.ownership.include(&new_snapshot.ownership);
        self.route_snapshot.store(Arc::new(transition));

        let on_sleeping = self.on_sleeping_callback.lock().as_ref().cloned();
        if let Some(callback) = on_sleeping {
            callback(sleeping_environments.clone(), on_demand_configs);
        }

        self.route_snapshot.store(new_snapshot);
        self.publish_private_view();
        // Kept path routes may still select a retired replica: report the
        // change applied only once every backend-bearing view was read now,
        // so a separate proxy keeps reporting the previous change (and its
        // next tick retries the reload) instead of approving the teardown.
        if path_routes_reloaded {
            self.record_applied_route_change(route_change);
        } else if route_change.is_some() {
            warn!(
                route_change = ?route_change,
                "Route table reloaded with the previous path routes; not reporting the route \
                 change as applied until they load"
            );
        }

        if !sleeping_environments.is_empty() {
            info!(
                "Route table: {} sleeping on-demand environments skipped",
                sleeping_environments.len()
            );
        }

        info!(
            "Route table loaded with {} legacy routes; typed caches contain {} HTTP exact, {} TLS exact, {} HTTP wildcards, {} TLS wildcards, {} legacy wildcards; {} application hosts have no live backend",
            route_count, http_routes_count, tls_routes_count, http_wildcards_count, tls_wildcards_count, legacy_wildcards_count, unavailable_count
        );
        debug!(
            "Found {} on-demand configs for idle tracking",
            environments_cache
                .values()
                .filter(|environment| !environment.sleeping)
                .filter(|environment| environment
                    .deployment_config
                    .as_ref()
                    .is_some_and(|config| config.on_demand))
                .count()
        );

        // Bump the in-memory generation and wake any long-poll waiters
        // on the routes-sync endpoint, plus anything waiting for the first
        // load via `wait_until_loaded`. Order matters: bump first, then
        // notify, so a wake-up that races with a subsequent fetch always
        // sees the new value. Do this BEFORE the DNS reconcile so readiness
        // waiters are released as soon as the in-memory maps are live —
        // they must never be gated on DNS work.
        //
        // The authoritative process claims the number from the durable
        // counter, so it continues across restarts. Restarting at 1 would
        // leave every agent long-polling with a `since` above it -- not woken
        // by new generations until its 25s poll expires -- and leave their
        // old, higher ACKs satisfying the completion gate for routes they
        // never received. The claim is also the only write of that row, so
        // `mark_deployment_complete`'s target is always a generation the
        // snapshot endpoint has issued.
        self.loaded
            .store(true, std::sync::atomic::Ordering::Release);
        let published = self.advance_generation().await;
        debug!(
            generation = ?published.as_ref().ok(),
            role = ?self.route_generation_role(),
            "Route table reloaded"
        );
        // Always wake: first-load waiters key off `loaded`, and route-sync
        // long-polls re-check the generation and keep waiting if it has not
        // moved yet.
        self.generation_changed.notify_waiters();

        // Fire the async on-reload hook used by the deployment-DNS publisher
        // as a detached task. It's whole-set idempotent and must not block the
        // route load (or, by extension, the proxy's first-load readiness wait).
        // We snapshot the Arc out of the mutex first so the mutex isn't held
        // across the spawn.
        let on_reload = self.on_reload_callback.lock().as_ref().cloned();
        if let Some(callback) = on_reload {
            tokio::spawn(async move {
                callback().await;
            });
        }

        // Eager TLS pre-provisioning (ADR-018): fire the cert-eligible callback
        // with the stable per-environment hostnames from the just-loaded table.
        // The proxy wires the on-demand cert manager here so every new deployment
        // gets a cert issued immediately rather than on the first failing handshake.
        let on_cert_eligible = self.on_cert_eligible_callback.lock().as_ref().cloned();
        if let Some(callback) = on_cert_eligible {
            let cert_hosts = self.cert_eligible_hosts();
            if !cert_hosts.is_empty() {
                tokio::spawn(async move {
                    callback(cert_hosts).await;
                });
            }
        }

        // A reload whose generation was not claimed must not count as a
        // completed reload: callers publish `RouteTableUpdated` on success,
        // and the deployment completion gate would then compare workers'
        // old ACKs against the unchanged durable target and pass while they
        // still serve the previous routes. Failing here keeps the gate
        // waiting; it re-requests a reload, whose claim (or the background
        // retry) publishes the generation.
        match published {
            Ok(_) => Ok(sleeping_environments),
            Err(source) => Err(RouteLoadError::GenerationUnpublished {
                route_count: self.len(),
                source,
            }),
        }
    }

    /// The row store of one rebuild.
    fn route_rows(&self) -> RouteRows {
        #[cfg(test)]
        if self
            .route_rows_probe
            .per_row_only
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return RouteRows::per_row_only();
        }
        RouteRows::default()
    }

    /// Phase 1: `environment_domains` rows (e.g. `preview-123.temps.dev`).
    async fn load_environment_domain_routes(
        &self,
        state: &mut RouteLoadState,
    ) -> Result<(), RouteLoadError> {
        let RouteLoadState {
            routes,
            primary_route_hosts,
            sleeping_environments,
            unavailable,
            private_meta,
            gated_meta,
            projects_cache,
            environments_cache,
            deployments_cache,
            rows,
            nodes_cache,
            principals,
            tunnel_environment_hosts,
            generated_hosts,
            ..
        } = state;

        // 1. Load environment_domains (e.g., preview-123.temps.dev)
        let mut env_domains = environment_domains::Entity::find()
            .all(self.db.as_ref())
            .await?;

        debug!(
            "Section 1: Loading {} environment domains",
            env_domains.len()
        );

        // Keep the raw-label route for legacy callers and serve its DNS form.
        // An explicit full row carries its own audience and backend.
        let base = temps_core::public_hostname::base_domain(&state.preview_domain);
        for row in &mut env_domains {
            row.domain = gate_host_key(&row.domain);
        }
        let explicit: HashSet<&str> = env_domains.iter().map(|row| row.domain.as_str()).collect();
        let composed: Vec<_> = env_domains
            .iter()
            .filter(|row| !row.domain.contains('.'))
            .filter_map(|row| {
                let full = format!("{}.{base}", row.domain);
                if explicit.contains(full.as_str()) {
                    return None;
                }
                let mut alias = row.clone();
                alias.domain = full;
                Some(alias)
            })
            .collect();
        env_domains.extend(composed);
        for env_domain in &env_domains {
            generated_hosts.insert(env_domain.domain.clone());
            if env_domain.generated_by_connector_id.is_some()
                && env_domain.audience == temps_entities::audience::PUBLIC
            {
                tunnel_environment_hosts
                    .entry(env_domain.environment_id)
                    .or_default()
                    .push(env_domain.domain.to_ascii_lowercase());
            }
        }

        // What the loop below looks up by id, a table at a time.
        rows.read_environments(
            self.db.as_ref(),
            env_domains.iter().map(|row| row.environment_id),
        )
        .await?;
        let serving: Vec<(i32, i32)> = env_domains
            .iter()
            .filter_map(|row| {
                let environment = environments_cache
                    .get(&row.environment_id)
                    .or_else(|| rows.known_environment(row.environment_id))?;
                let deployment_id = environment
                    .current_deployment_id
                    .filter(|_| !environment.sleeping)?;
                Some((deployment_id, environment.project_id))
            })
            .collect();
        rows.read_serving(self.db.as_ref(), serving).await?;

        for env_domain in env_domains {
            if env_domain.audience == temps_entities::audience::SIGNED_IN {
                gated_meta.insert(
                    gate_host_key(&env_domain.domain),
                    GatedMeta::from_row(
                        temps_core::worker_ingress::private_address_id(false, env_domain.id),
                        env_domain.gate.as_deref(),
                        env_domain.gate_not_before,
                        env_domain.gate_access_provider_id,
                        env_domain.gate_access_aud.as_deref(),
                    ),
                );
            } else if env_domain.audience != temps_entities::audience::PUBLIC {
                let mut address = private_address(
                    &env_domain.audience,
                    temps_core::worker_ingress::private_address_id(false, env_domain.id),
                    env_domain.private_range.clone(),
                    env_domain.private_node_id,
                    env_domain.private_listener.clone(),
                    env_domain.private_via.as_deref(),
                );
                if let Some(list) = address.principals.as_mut() {
                    if principals.is_none() {
                        *principals = Some(load_tailnet_principals(self.db.as_ref()).await?);
                    }
                    *list = principals
                        .as_mut()
                        .and_then(|all| all.get(&address.address_id).cloned())
                        .unwrap_or_default();
                }
                private_meta.insert(env_domain.domain.clone(), address);
            }
            // Fetch environment if not cached (skip soft-deleted)
            if !environments_cache.contains_key(&env_domain.environment_id) {
                if let Some(env) = rows
                    .environment(self.db.as_ref(), env_domain.environment_id)
                    .await
                {
                    environments_cache.insert(env.id, env);
                }
            }

            if let Some(environment) = environments_cache.get(&env_domain.environment_id) {
                if let Some(deployment_id) = environment.current_deployment_id {
                    // Skip sleeping on-demand environments — record them separately
                    if environment.sleeping {
                        let wake_timeout = environment
                            .deployment_config
                            .as_ref()
                            .map(|c| c.wake_timeout_seconds)
                            .unwrap_or(30);
                        sleeping_environments.push(SleepingEnvironmentEntry {
                            domain: env_domain.domain.clone(),
                            environment_id: environment.id,
                            project_id: environment.project_id,
                            deployment_id,
                            wake_timeout_seconds: wake_timeout,
                        });
                        debug!(
                            "Skipping sleeping environment domain: {} (env={}, deploy={})",
                            env_domain.domain, environment.id, deployment_id
                        );
                        continue;
                    }

                    // Fetch deployment if not cached
                    if !deployments_cache.contains_key(&deployment_id) {
                        if let Some(dep) = rows.deployment(self.db.as_ref(), deployment_id).await {
                            deployments_cache.insert(dep.id, dep);
                        }
                    }

                    if let Some(deployment) = deployments_cache.get(&deployment_id) {
                        // Load all active containers for this deployment
                        let containers = rows.containers(self.db.as_ref(), deployment).await?;

                        // Fetch project if not cached
                        if !projects_cache.contains_key(&environment.project_id) {
                            if let Some(proj) =
                                rows.project(self.db.as_ref(), environment.project_id).await
                            {
                                projects_cache.insert(proj.id, proj);
                            }
                        }

                        let project = projects_cache.get(&environment.project_id);

                        // Determine backend type: static directory or upstream containers
                        let portless = !containers.is_empty()
                            && containers
                                .iter()
                                .all(|container| container.container_port.is_none());
                        if portless && deployment.static_dir_location.is_none() {
                            continue;
                        }
                        let backend = if let Some(static_dir) = &deployment.static_dir_location {
                            // Static deployment - serve from directory
                            Some(BackendType::StaticDir {
                                path: static_dir.clone(),
                            })
                        } else if deployment.state != "paused" && !containers.is_empty() {
                            let public_port = project
                                .and_then(|project| project.preset_config.as_ref())
                                .and_then(|config| match config {
                                    temps_entities::preset::PresetConfig::DockerCompose(config) => {
                                        config.public_ports.first()
                                    }
                                    _ => None,
                                });
                            match select_public_route_containers(&containers, public_port) {
                                // A Compose stack without a public port is private.
                                None if public_port.is_none() => continue,
                                // The public service has no running container.
                                None => None,
                                Some(route_containers) => {
                                    let mut backend_entries =
                                        Vec::with_capacity(route_containers.len());
                                    for c in route_containers {
                                        let node_addr = resolve_node_private_address(
                                            c.node_id,
                                            nodes_cache,
                                            self.db.as_ref(),
                                        )
                                        .await;
                                        let entry = match public_port {
                                            Some(port) => build_public_compose_backend_entry(
                                                c,
                                                node_addr.as_deref(),
                                                port,
                                                self.runtime_context.as_ref(),
                                                self.direct_dial.get().map(Arc::as_ref),
                                            ),
                                            None => build_backend_entry(
                                                c,
                                                node_addr.as_deref(),
                                                self.runtime_context.as_ref(),
                                                self.direct_dial.get().map(Arc::as_ref),
                                            ),
                                        };
                                        if let Some(entry) = entry {
                                            backend_entries.push(entry);
                                        }
                                    }
                                    (!backend_entries.is_empty()).then(|| BackendType::Upstream {
                                        backends: backend_entries,
                                        round_robin_counter: Arc::new(AtomicUsize::new(0)),
                                    })
                                }
                            }
                        } else {
                            None
                        };

                        // No live backend (containers stopped, crashed or
                        // unreachable, or the deployment is paused): keep the
                        // host out of the routable maps, but remember it so
                        // the proxy answers 503 instead of the console.
                        let Some(backend) = backend else {
                            if !compose_without_public_ports(project.map(Arc::as_ref)) {
                                if let Some(route) =
                                    unavailable_route_for(project, environment, deployment)
                                {
                                    debug!(
                                        "Environment domain has no live backend: {} (project={}, env={}, deploy={}, reason={})",
                                        env_domain.domain, environment.project_id, environment.id, deployment_id, route.reason.as_str()
                                    );
                                    unavailable.record(&env_domain.domain, &route);
                                }
                            }
                            continue;
                        };

                        routes.insert(
                            env_domain.domain.clone(),
                            RouteInfo {
                                backend: backend.clone(),
                                redirect_to: None,
                                status_code: None,
                                project: project.cloned(),
                                environment: Some(Arc::clone(environment)),
                                deployment: Some(Arc::clone(deployment)),
                                // STABLE per-environment alias — certable (ADR-018 §2).
                                cert_eligible: true,
                            },
                        );
                        primary_route_hosts.insert(env_domain.domain.clone());

                        match &backend {
                            BackendType::Upstream { backends, .. } => {
                                let addresses: Vec<&str> =
                                    backends.iter().map(|b| b.address.as_str()).collect();
                                debug!(
                                    "Loaded environment domain route: {} -> {:?} ({} containers, project={}, env={}, deploy={})",
                                    env_domain.domain, addresses, addresses.len(), environment.project_id, environment.id, deployment_id
                                );
                            }
                            BackendType::StaticDir { path } => {
                                debug!(
                                    "Loaded environment domain route (static): {} -> {} (project={}, env={}, deploy={})",
                                    env_domain.domain, path, environment.project_id, environment.id, deployment_id
                                );
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Phase 2: read and vet the operator's `custom_routes`.
    ///
    /// A row is kept only if its domain is a well-formed hostname that is not
    /// reserved or generated by the platform, and its upstream is an allowed
    /// destination. Rows written before those rules existed, or by hand, are
    /// skipped here and logged, never deleted. The surviving rows are placed
    /// by [`Self::apply_custom_routes`] once every platform hostname is known.
    async fn load_custom_routes(&self, state: &mut RouteLoadState) -> Result<(), RouteLoadError> {
        let custom_routes_data = custom_routes::Entity::find()
            .filter(custom_routes::Column::Enabled.eq(true))
            .all(self.db.as_ref())
            .await?;

        debug!(
            "Section 2: Loading {} custom routes",
            custom_routes_data.len()
        );

        let mut candidates = Vec::with_capacity(custom_routes_data.len());
        for custom_route in custom_routes_data {
            let domain =
                match temps_core::route_policy::normalize_route_hostname(&custom_route.domain) {
                    Ok(domain) => domain,
                    Err(error) => {
                        warn!(
                            route_id = custom_route.id,
                            "Skipping custom route '{}': {}. The row is kept; fix or delete it in \
                         the load balancer settings.",
                            custom_route.domain,
                            error
                        );
                        continue;
                    }
                };
            if state.app_settings.is_platform_hostname(&domain) {
                warn!(
                    route_id = custom_route.id,
                    "Skipping custom route '{}': the name is reserved or generated by the \
                     platform (console, ingress or preview domain). The row is kept; delete it \
                     or use another name.",
                    domain
                );
                continue;
            }
            candidates.push((domain, custom_route));
        }

        let verdicts = vet_custom_route_upstreams(&candidates).await;
        for ((domain, custom_route), verdict) in candidates.into_iter().zip(verdicts) {
            match verdict {
                Ok(addresses) => {
                    state
                        .custom_route_candidates
                        .push((domain, custom_route, addresses))
                }
                Err(error) => warn!(
                    route_id = custom_route.id,
                    "Skipping custom route '{}' -> {}:{}: {}. The row is kept. Delete it, or, \
                     for a private destination you do trust, add its network to the trusted \
                     private networks in the instance settings.",
                    domain,
                    custom_route.host,
                    custom_route.port,
                    error
                ),
            }
        }

        Ok(())
    }

    /// Which platform route, if any, already serves `domain`. Project and
    /// environment hostnames, project custom domains, deployment hostnames,
    /// and app hostnames that have no live upstream right now are all the
    /// platform's: a custom route never replaces them.
    fn platform_owner_of(state: &RouteLoadState, domain: &str) -> Option<&'static str> {
        if state.routes.contains_key(domain) {
            return Some("a project or environment hostname");
        }
        // An environment's stored address is its own whether or not a
        // deployment is serving it right now.
        if state.generated_hosts.contains(domain) {
            return Some("an environment's generated hostname");
        }
        if state.project_custom_domain_hosts.contains(domain) {
            return Some("a project's custom domain");
        }
        let unavailable = match domain.strip_prefix("*.") {
            Some(base) => state.unavailable.wildcard_bases.contains_key(base),
            None => state.unavailable.exact.contains_key(domain),
        };
        if unavailable {
            return Some("an app hostname with no live deployment");
        }
        if state
            .sleeping_environments
            .iter()
            .any(|sleeping| sleeping.domain.eq_ignore_ascii_case(domain))
        {
            return Some("a sleeping environment's hostname");
        }
        None
    }

    /// Place the custom routes that survived phase 2, after every project and
    /// environment hostname has been loaded. A route whose domain the platform
    /// already serves is skipped and logged; the platform's route stays.
    fn apply_custom_routes(&self, state: &mut RouteLoadState) {
        let candidates = std::mem::take(&mut state.custom_route_candidates);
        // Every owner is decided before any custom route is placed: placing
        // one adds it to `routes`, and an HTTP and a TLS route for the same
        // name would otherwise see each other as the platform's.
        let owners: Vec<Option<&'static str>> = candidates
            .iter()
            .map(|(domain, _, _)| Self::platform_owner_of(state, domain))
            .collect();
        let mut pins = Vec::new();
        let previous_pins = std::mem::take(&mut *self.custom_route_pins.lock());
        let mut published_pins = HashMap::new();
        for ((domain, custom_route, addresses), owner) in candidates.into_iter().zip(owners) {
            if let Some(owner) = owner {
                warn!(
                    route_id = custom_route.id,
                    "Skipping custom route '{}' -> {}:{}: the name is already {}. The row is \
                     kept; delete it or use another name.",
                    domain,
                    custom_route.host,
                    custom_route.port,
                    owner
                );
                continue;
            }

            let RouteLoadState {
                routes,
                primary_route_hosts,
                http_routes_map,
                tls_routes_map,
                http_wildcards_matcher,
                tls_wildcards_matcher,
                ..
            } = state;

            let backend_addr = format!("{}:{}", custom_route.host, custom_route.port);
            // A name is dialled only at the addresses it passed the check
            // with (see `PinnedUpstream`); a literal is its own address.
            // A name this reload could not resolve keeps what its previous
            // pin was checked with (allowed or refused) rather than going
            // back to `Pending`.
            let addresses = match addresses {
                UpstreamAddresses::Pending => u16::try_from(custom_route.port)
                    .ok()
                    .and_then(|port| previous_pins.get(&(custom_route.host.clone(), port)))
                    .and_then(std::sync::Weak::upgrade)
                    .map_or(UpstreamAddresses::Pending, |pin| pin.carried_over()),
                other => other,
            };
            let pinned = custom_route_pin(&custom_route.host, custom_route.port, addresses);
            if let Some(pin) = &pinned {
                pins.push(Arc::downgrade(pin));
                published_pins.insert((pin.host().to_string(), pin.port()), Arc::downgrade(pin));
            }
            let route_info = RouteInfo {
                backend: BackendType::Upstream {
                    backends: vec![BackendEntry {
                        compose_service: None,
                        node_id: None,
                        state: Default::default(),
                        tier: 0,
                        capacity: None,
                        check_health: false,
                        direct: None,
                        pinned,
                        address: backend_addr.clone(),
                        container_id: None,
                        container_name: None,
                    }],
                    round_robin_counter: Arc::new(AtomicUsize::new(0)),
                },
                redirect_to: None,
                status_code: None,
                project: None, // Custom routes don't have project context
                environment: None,
                deployment: None,
                // Operator-configured custom route mapping, not an on-demand zone
                // host — never trigger on-demand issuance (ADR-018 §2).
                cert_eligible: false,
            };

            let is_wildcard = domain.starts_with("*.");
            let route_type_str = match custom_route.route_type {
                RouteType::Http => "http",
                RouteType::Tls => "tls",
            };

            match (&custom_route.route_type, is_wildcard) {
                (RouteType::Http, true) => {
                    http_wildcards_matcher.insert(&domain, route_info.clone());
                }
                (RouteType::Http, false) => {
                    http_routes_map.insert(domain.clone(), route_info.clone());
                }
                (RouteType::Tls, true) => {
                    tls_wildcards_matcher.insert(&domain, route_info.clone());
                }
                (RouteType::Tls, false) => {
                    tls_routes_map.insert(domain.clone(), route_info.clone());
                }
            }
            debug!(
                "Loaded custom route: {} -> {} (type={}, wildcard={})",
                domain, backend_addr, route_type_str, is_wildcard
            );

            // Also add to legacy routes map for backward compatibility
            primary_route_hosts.remove(&domain);
            routes.insert(domain, route_info);
        }
        *self.custom_route_pins.lock() = published_pins;
        super::pinned_upstream::spawn_refresher(pins);
    }

    /// Phase 3: `project_custom_domains` (custom domains with redirects or environment mapping).
    async fn load_project_custom_domain_routes(
        &self,
        state: &mut RouteLoadState,
    ) -> Result<(), RouteLoadError> {
        let RouteLoadState {
            routes,
            primary_route_hosts,
            sleeping_environments,
            unavailable,
            private_meta,
            gated_meta,
            projects_cache,
            environments_cache,
            deployments_cache,
            rows,
            nodes_cache,
            principals,
            generated_hosts,
            project_custom_domain_hosts,
            app_settings,
            ..
        } = state;

        // 3. Load project_custom_domains (custom domains with redirects or environment mapping)
        // Note: We load ALL custom domains regardless of status to allow immediate routing
        let custom_domains = project_custom_domains::Entity::find()
            .all(self.db.as_ref())
            .await?;

        debug!(
            "Section 3: Loading {} project custom domains",
            custom_domains.len()
        );

        let hosts = custom_domains
            .iter()
            .map(|row| gate_host_key(&row.domain))
            .collect();
        generated_hosts.extend(
            temps_config::domain_ownership::generated_address_conflicts(
                self.db.as_ref(),
                &hosts,
                &app_settings.preview_domain,
            )
            .await?
            .into_keys(),
        );

        // What the loop below looks up by id, a table at a time. A custom
        // domain names its project itself.
        rows.read_environments(
            self.db.as_ref(),
            custom_domains.iter().map(|row| row.environment_id),
        )
        .await?;
        let serving: Vec<(i32, i32)> = custom_domains
            .iter()
            .filter_map(|row| {
                let environment = environments_cache
                    .get(&row.environment_id)
                    .or_else(|| rows.known_environment(row.environment_id))?;
                let deployment_id = environment
                    .current_deployment_id
                    .filter(|_| !environment.sleeping)?;
                Some((deployment_id, row.project_id))
            })
            .collect();
        rows.read_serving(self.db.as_ref(), serving).await?;

        for custom_domain in custom_domains {
            let host = custom_domain
                .domain
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if app_settings.is_reserved_project_domain(&host) || generated_hosts.contains(&host) {
                warn!(
                    custom_domain_id = custom_domain.id,
                    project_id = custom_domain.project_id,
                    "Skipping project custom domain '{}': the name belongs to the platform \
                     (reserved or a generated \
                     address). The row is kept; rename or delete it.",
                    custom_domain.domain
                );
                continue;
            }
            if custom_domain.audience == temps_entities::audience::SIGNED_IN {
                gated_meta.insert(
                    gate_host_key(&custom_domain.domain),
                    GatedMeta::from_row(
                        temps_core::worker_ingress::private_address_id(true, custom_domain.id),
                        custom_domain.gate.as_deref(),
                        custom_domain.gate_not_before,
                        custom_domain.gate_access_provider_id,
                        custom_domain.gate_access_aud.as_deref(),
                    ),
                );
            } else if custom_domain.audience != temps_entities::audience::PUBLIC {
                let mut address = private_address(
                    &custom_domain.audience,
                    temps_core::worker_ingress::private_address_id(true, custom_domain.id),
                    custom_domain.private_range.clone(),
                    custom_domain.private_node_id,
                    custom_domain.private_listener.clone(),
                    custom_domain.private_via.as_deref(),
                );
                if let Some(list) = address.principals.as_mut() {
                    if principals.is_none() {
                        *principals = Some(load_tailnet_principals(self.db.as_ref()).await?);
                    }
                    *list = principals
                        .as_mut()
                        .and_then(|all| all.remove(&address.address_id))
                        .unwrap_or_default();
                }
                private_meta.insert(host.clone(), address);
            }
            // Fetch environment if not cached (skip soft-deleted)
            if !environments_cache.contains_key(&custom_domain.environment_id) {
                if let Some(env) = rows
                    .environment(self.db.as_ref(), custom_domain.environment_id)
                    .await
                {
                    environments_cache.insert(env.id, env);
                }
            }

            if let Some(environment) = environments_cache.get(&custom_domain.environment_id) {
                // The project holds the name whether or not anything is
                // deployed to it yet.
                project_custom_domain_hosts.insert(host.clone());
                if let Some(deployment_id) = environment.current_deployment_id {
                    // Skip sleeping on-demand environments — record them separately
                    if environment.sleeping {
                        let wake_timeout = environment
                            .deployment_config
                            .as_ref()
                            .map(|c| c.wake_timeout_seconds)
                            .unwrap_or(30);
                        sleeping_environments.push(SleepingEnvironmentEntry {
                            domain: host.clone(),
                            environment_id: environment.id,
                            project_id: environment.project_id,
                            deployment_id,
                            wake_timeout_seconds: wake_timeout,
                        });
                        debug!(
                            "Skipping sleeping environment custom domain: {} (env={}, deploy={})",
                            custom_domain.domain, environment.id, deployment_id
                        );
                        continue;
                    }

                    // Fetch deployment if not cached
                    if !deployments_cache.contains_key(&deployment_id) {
                        if let Some(dep) = rows.deployment(self.db.as_ref(), deployment_id).await {
                            deployments_cache.insert(dep.id, dep);
                        }
                    }

                    if let Some(deployment) = deployments_cache.get(&deployment_id) {
                        // Load all active containers for this deployment
                        let containers = rows.containers(self.db.as_ref(), deployment).await?;

                        // Fetch project if not cached
                        if !projects_cache.contains_key(&custom_domain.project_id) {
                            if let Some(proj) = rows
                                .project(self.db.as_ref(), custom_domain.project_id)
                                .await
                            {
                                projects_cache.insert(proj.id, proj);
                            }
                        }

                        let project = projects_cache.get(&custom_domain.project_id);

                        // Filter containers by service_name if specified (docker-compose service targeting)
                        let target_containers: Vec<_> =
                            if let Some(ref sn) = custom_domain.service_name {
                                containers
                                    .iter()
                                    .filter(|c| c.service_name.as_deref() == Some(sn.as_str()))
                                    .collect()
                            } else {
                                containers.iter().collect()
                            };

                        // Determine backend type: static directory or upstream containers
                        let portless = !containers.is_empty()
                            && containers
                                .iter()
                                .all(|container| container.container_port.is_none());
                        if portless && deployment.static_dir_location.is_none() {
                            continue;
                        }
                        let backend = if let Some(static_dir) = &deployment.static_dir_location {
                            // Static deployment - serve from directory
                            Some(BackendType::StaticDir {
                                path: static_dir.clone(),
                            })
                        } else if deployment.state != "paused" && !target_containers.is_empty() {
                            // Container deployment - proxy to containers
                            let mut backend_entries = Vec::with_capacity(target_containers.len());
                            for c in &target_containers {
                                let node_addr = resolve_node_private_address(
                                    c.node_id,
                                    nodes_cache,
                                    self.db.as_ref(),
                                )
                                .await;
                                if let Some(entry) = build_backend_entry(
                                    c,
                                    node_addr.as_deref(),
                                    self.runtime_context.as_ref(),
                                    self.direct_dial.get().map(Arc::as_ref),
                                ) {
                                    backend_entries.push(entry);
                                }
                            }
                            (!backend_entries.is_empty()).then(|| BackendType::Upstream {
                                backends: backend_entries,
                                round_robin_counter: Arc::new(AtomicUsize::new(0)),
                            })
                        } else {
                            None
                        };

                        // An operator-attached domain with no live backend is
                        // an outage, never a console URL (see section 1).
                        let Some(backend) = backend else {
                            if let Some(route) =
                                unavailable_route_for(project, environment, deployment)
                            {
                                debug!(
                                    "Custom domain has no live backend: {} (project={}, env={}, deploy={}, reason={})",
                                    custom_domain.domain, custom_domain.project_id, environment.id, deployment_id, route.reason.as_str()
                                );
                                unavailable.record(&host, &route);
                            }
                            continue;
                        };

                        // A custom domain may be pinned to any service, so
                        // it is never the environment's primary route.
                        primary_route_hosts.remove(&host);
                        routes.insert(
                            host.clone(),
                            RouteInfo {
                                backend: backend.clone(),
                                redirect_to: custom_domain.redirect_to.clone(),
                                status_code: custom_domain.status_code,
                                project: project.cloned(),
                                environment: Some(Arc::clone(environment)),
                                deployment: Some(Arc::clone(deployment)),
                                // Operator-configured custom domain — out of the
                                // on-demand sslip.io zone; not on-demand certable
                                // (ADR-018 §2). Custom-domain TLS is provisioned
                                // through the normal manual/DNS-01 path.
                                cert_eligible: false,
                            },
                        );

                        if let Some(ref redirect) = custom_domain.redirect_to {
                            debug!(
                                "Loaded custom domain with redirect: {} -> {} (status: {})",
                                custom_domain.domain,
                                redirect,
                                project_custom_domains::effective_redirect_status_code(
                                    custom_domain.status_code
                                )
                            );
                        } else {
                            match &backend {
                                BackendType::Upstream { backends, .. } => {
                                    let addresses: Vec<&str> =
                                        backends.iter().map(|b| b.address.as_str()).collect();
                                    debug!(
                                        "Loaded custom domain route: {} -> {:?} ({} containers, project={}, env={}, deploy={})",
                                        custom_domain.domain, addresses, addresses.len(), custom_domain.project_id, environment.id, deployment_id
                                    );
                                }
                                BackendType::StaticDir { path } => {
                                    debug!(
                                        "Loaded custom domain route (static): {} -> {} (project={}, env={}, deploy={})",
                                        custom_domain.domain, path, custom_domain.project_id, environment.id, deployment_id
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Phase 4: every environment with a subdomain and a current deployment (preview domain routing).
    /// The one-label internal names owners other than an environment's
    /// subdomain alias hold (ADR-105 D7), read once per rebuild. Bounded by
    /// the number of managed services, nodes and static records.
    async fn taken_alias_names(&self) -> Result<HashSet<String>, RouteLoadError> {
        #[derive(sea_orm::FromQueryResult)]
        struct Claimed {
            fqdn: String,
        }
        use sea_orm::FromQueryResult;
        let rows = Claimed::find_by_statement(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT fqdn FROM dns_name_claims \
             WHERE owner_kind <> $1 AND fqdn ~ '^[^.]+\\.temps\\.local$'",
            [temps_core::internal_access::ENVIRONMENT_ALIAS_OWNER_KIND.into()],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows.into_iter().map(|row| row.fqdn).collect())
    }

    async fn load_environment_routes(
        &self,
        state: &mut RouteLoadState,
    ) -> Result<(), RouteLoadError> {
        let RouteLoadState {
            preview_domain,
            hostname_strategies,
            routes,
            primary_route_hosts,
            sleeping_environments,
            unavailable,
            projects_cache,
            environments_cache,
            deployments_cache,
            rows,
            nodes_cache,
            tunnel_environment_hosts,
            taken_aliases,
            ..
        } = state;
        // ADR-105 D7: `<environment subdomain>.temps.local`, unless another
        // owner holds that name.
        let alias_for = |subdomain: &str| {
            temps_core::internal_access::environment_alias_name(subdomain)
                .filter(|alias| !taken_aliases.contains(alias))
        };

        // 4. Load all environments with main_url (for preview domain routing)
        // This handles environments that don't have explicit environment_domains entries
        // Only fetch environments that have main_url and current_deployment_id
        let all_envs = environments::Entity::find()
            .filter(environments::Column::Subdomain.is_not_null())
            .filter(environments::Column::CurrentDeploymentId.is_not_null())
            .filter(environments::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?;

        debug!(
            "Section 4: Loading {} environments with main_url",
            all_envs.len()
        );

        // What the loop below looks up by id, a table at a time. A sleeping
        // environment needs only its project, for its Compose service hosts.
        rows.read_projects(
            self.db.as_ref(),
            all_envs
                .iter()
                .filter(|env| env.sleeping && env.current_deployment_id.is_some())
                .map(|env| env.project_id),
        )
        .await?;
        rows.read_serving(
            self.db.as_ref(),
            all_envs
                .iter()
                .filter(|env| !env.sleeping)
                .filter_map(|env| Some((env.current_deployment_id?, env.project_id))),
        )
        .await?;

        for env in all_envs {
            if let Some(deployment_id) = env.current_deployment_id {
                let main_url = &env.subdomain;

                // Skip sleeping on-demand environments — record them separately
                if env.sleeping {
                    let wake_timeout = env
                        .deployment_config
                        .as_ref()
                        .map(|c| c.wake_timeout_seconds)
                        .unwrap_or(30);
                    // Record both the raw main_url and the full preview domain
                    sleeping_environments.push(SleepingEnvironmentEntry {
                        domain: main_url.clone(),
                        environment_id: env.id,
                        project_id: env.project_id,
                        deployment_id,
                        wake_timeout_seconds: wake_timeout,
                    });
                    let full_domain = PublicHostnameStrategy::Standard
                        .environment_hostname(preview_domain, main_url);
                    sleeping_environments.push(SleepingEnvironmentEntry {
                        domain: full_domain,
                        environment_id: env.id,
                        project_id: env.project_id,
                        deployment_id,
                        wake_timeout_seconds: wake_timeout,
                    });
                    // Public Compose service URLs (`<service>--<env>`, and
                    // `<service>-<port>--<env>` for extra ports) must wake the
                    // environment too, not only its main hostname.
                    if !projects_cache.contains_key(&env.project_id) {
                        if let Some(proj) = rows.project(self.db.as_ref(), env.project_id).await {
                            projects_cache.insert(proj.id, proj);
                        }
                    }
                    if let Some(project) = projects_cache.get(&env.project_id) {
                        let strategy = match_strategy(hostname_strategies, preview_domain);
                        // ADR 068 D3 / ADR-107 D4: and the same services
                        // beside each tunnel host, as the awake path routes.
                        let tunnel_services = compose_tunnel_service_hostnames(
                            project.preset_config.as_ref(),
                            tunnel_environment_hosts.get(&env.id),
                        );
                        for domain in compose_public_service_hostnames(
                            project.preset_config.as_ref(),
                            preview_domain,
                            strategy,
                            main_url,
                        )
                        .into_iter()
                        .chain(tunnel_services)
                        {
                            sleeping_environments.push(SleepingEnvironmentEntry {
                                domain,
                                environment_id: env.id,
                                project_id: env.project_id,
                                deployment_id,
                                wake_timeout_seconds: wake_timeout,
                            });
                        }
                    }
                    debug!(
                        "Skipping sleeping environment: {} (env={}, deploy={})",
                        main_url, env.id, deployment_id
                    );
                    continue;
                }

                // Cache environment if not already cached
                environments_cache
                    .entry(env.id)
                    .or_insert_with(|| Arc::new(env.clone()));

                // Fetch deployment if not cached.
                // Accept any state — if current_deployment_id points here, it should be routable.
                // The previous "completed" filter caused a race: mark_deployment_complete sets
                // current_deployment_id (fires PG NOTIFY) BEFORE setting state="completed",
                // so the route table reload would skip the deployment and never confirm.
                if !deployments_cache.contains_key(&deployment_id) {
                    if let Some(dep) = rows.deployment(self.db.as_ref(), deployment_id).await {
                        deployments_cache.insert(dep.id, dep);
                    }
                }

                if let Some(deployment) = deployments_cache.get(&deployment_id) {
                    // Load all active containers for this deployment
                    use temps_entities::deployment_containers;
                    let containers = rows.containers(self.db.as_ref(), deployment).await?;

                    // Fetch project if not cached
                    if !projects_cache.contains_key(&env.project_id) {
                        if let Some(proj) = rows.project(self.db.as_ref(), env.project_id).await {
                            projects_cache.insert(proj.id, proj);
                        }
                    }

                    let project = projects_cache.get(&env.project_id);
                    let environment = environments_cache.get(&env.id);

                    // Determine backend type: static directory or upstream containers
                    let portless = !containers.is_empty()
                        && containers
                            .iter()
                            .all(|container| container.container_port.is_none());
                    if portless && deployment.static_dir_location.is_none() {
                        continue;
                    }
                    let backend = if let Some(static_dir) = &deployment.static_dir_location {
                        // Static deployment - serve from directory
                        Some(BackendType::StaticDir {
                            path: static_dir.clone(),
                        })
                    } else if deployment.state != "paused" && !containers.is_empty() {
                        // For Compose deployments, the main route uses only
                        // the first explicitly configured public port. A stack
                        // with no public ports remains private instead of
                        // exposing whichever container happened to be
                        // discovered first. When the public service has no
                        // running container (or a stale service reference),
                        // nothing is routed and the hosts are reported
                        // unavailable below.
                        let is_compose = containers.iter().any(|c| c.service_name.is_some());
                        let (route_containers, public_port): (
                            Vec<&deployment_containers::Model>,
                            Option<ComposePublicPort>,
                        ) = if is_compose {
                            // Check for public_ports config
                            let first_public = project
                                .and_then(|p| p.preset_config.as_ref())
                                .and_then(|pc| {
                                    if let temps_entities::preset::PresetConfig::DockerCompose(
                                        cfg,
                                    ) = pc
                                    {
                                        cfg.public_ports.first().cloned()
                                    } else {
                                        None
                                    }
                                });

                            match first_public {
                                Some(pp) => {
                                    let cs: Vec<_> = containers
                                        .iter()
                                        .filter(|c| c.service_name.as_deref() == Some(&pp.service))
                                        .collect();
                                    (cs, Some(pp))
                                }
                                None => continue,
                            }
                        } else {
                            (containers.iter().collect(), None)
                        };

                        let mut backend_entries = Vec::with_capacity(route_containers.len());
                        for c in &route_containers {
                            let node_addr = resolve_node_private_address(
                                c.node_id,
                                nodes_cache,
                                self.db.as_ref(),
                            )
                            .await;
                            let entry = match public_port.as_ref() {
                                Some(port) => build_public_compose_backend_entry(
                                    c,
                                    node_addr.as_deref(),
                                    port,
                                    self.runtime_context.as_ref(),
                                    self.direct_dial.get().map(Arc::as_ref),
                                ),
                                None => build_backend_entry(
                                    c,
                                    node_addr.as_deref(),
                                    self.runtime_context.as_ref(),
                                    self.direct_dial.get().map(Arc::as_ref),
                                ),
                            };
                            if let Some(entry) = entry {
                                backend_entries.push(entry);
                            }
                        }
                        (!backend_entries.is_empty()).then(|| BackendType::Upstream {
                            backends: backend_entries,
                            round_robin_counter: Arc::new(AtomicUsize::new(0)),
                        })
                    } else {
                        None
                    };

                    // No live backend: report every hostname this section
                    // would have routed for the environment as unavailable
                    // (see section 1), including the public Compose service
                    // URLs and the internal `*.temps.local` name.
                    let Some(backend) = backend else {
                        let route = environment
                            .filter(|_| !compose_without_public_ports(project.map(Arc::as_ref)))
                            .and_then(|environment| {
                                unavailable_route_for(project, environment, deployment)
                            });
                        if let Some(route) = route {
                            let mut hosts = vec![
                                main_url.clone(),
                                PublicHostnameStrategy::Standard
                                    .environment_hostname(preview_domain, main_url),
                            ];
                            let env_slug = env.slug.trim();
                            let proj_slug = route.project.slug.trim();
                            if !env_slug.is_empty() && !proj_slug.is_empty() {
                                hosts.push(format!("{}.{}.temps.local", env_slug, proj_slug));
                            }
                            hosts.extend(alias_for(&env.subdomain));
                            hosts.extend(compose_public_service_hostnames(
                                route.project.preset_config.as_ref(),
                                preview_domain,
                                match_strategy(hostname_strategies, preview_domain),
                                main_url,
                            ));
                            debug!(
                                "Environment has no live backend: {:?} (project={}, env={}, deploy={}, reason={})",
                                hosts, env.project_id, env.id, deployment_id, route.reason.as_str()
                            );
                            for host in &hosts {
                                unavailable.record(host, &route);
                            }
                        }
                        continue;
                    };

                    // Add route with main_url as-is
                    if !routes.contains_key(main_url) {
                        routes.insert(
                            main_url.clone(),
                            RouteInfo {
                                backend: backend.clone(),
                                redirect_to: None,
                                status_code: None,
                                project: project.cloned(),
                                environment: environment.cloned(),
                                deployment: Some(Arc::clone(deployment)),
                                // STABLE per-environment hostname — certable (ADR-018 §2).
                                cert_eligible: true,
                            },
                        );
                        primary_route_hosts.insert(main_url.clone());
                        match &backend {
                            BackendType::Upstream { backends, .. } => {
                                let addresses: Vec<&str> =
                                    backends.iter().map(|b| b.address.as_str()).collect();
                                debug!(
                                    "Loaded environment route: {} -> {:?} ({} containers, project={}, env={}, deploy={})",
                                    main_url, addresses, addresses.len(), env.project_id, env.id, deployment_id
                                );
                            }
                            BackendType::StaticDir { path } => {
                                debug!(
                                    "Loaded environment route (static): {} -> {} (project={}, env={}, deploy={})",
                                    main_url, path, env.project_id, env.id, deployment_id
                                );
                            }
                        }
                    }

                    // Also add route with preview_domain suffix if configured
                    let full_domain = PublicHostnameStrategy::Standard
                        .environment_hostname(preview_domain, main_url);
                    if !routes.contains_key(&full_domain) {
                        routes.insert(
                            full_domain.clone(),
                            RouteInfo {
                                backend: backend.clone(),
                                redirect_to: None,
                                status_code: None,
                                project: project.cloned(),
                                environment: environment.cloned(),
                                deployment: Some(Arc::clone(deployment)),
                                // STABLE per-environment preview hostname —
                                // certable (ADR-018 §2). This is the env alias,
                                // one per environment, not a per-deployment name.
                                cert_eligible: true,
                            },
                        );
                        primary_route_hosts.insert(full_domain.clone());
                        match &backend {
                            BackendType::Upstream { backends, .. } => {
                                let addresses: Vec<&str> =
                                    backends.iter().map(|b| b.address.as_str()).collect();
                                debug!(
                                    "Loaded environment route with preview domain: {} -> {:?} ({} containers, project={}, env={}, deploy={})",
                                    full_domain, addresses, addresses.len(), env.project_id, env.id, deployment_id
                                );
                            }
                            BackendType::StaticDir { path } => {
                                debug!(
                                    "Loaded environment route with preview domain (static): {} -> {} (project={}, env={}, deploy={})",
                                    full_domain, path, env.project_id, env.id, deployment_id
                                );
                            }
                        }
                    }

                    // ADR-012-lite: stable per-deployment FQDN under the
                    // internal `*.temps.local` zone. Format
                    // `<env-slug>.<project-slug>.temps.local` resolves to
                    // the edge proxy and fans out to whatever containers
                    // are currently `running`+`ready_at IS NOT NULL` for
                    // this deployment, so client redeploys are invisible
                    // even when the client caches DNS aggressively.
                    //
                    // Skip when either slug is missing or empty; without
                    // both we can't construct a non-ambiguous label, and
                    // emitting `..temps.local` would clobber the parent
                    // zone. Slug uniqueness is enforced at create time
                    // for environments and projects so collisions inside
                    // a project are impossible.
                    if let Some(proj) = project {
                        let env_slug = env.slug.trim();
                        let proj_slug = proj.slug.trim();
                        if !env_slug.is_empty() && !proj_slug.is_empty() {
                            let internal_fqdn = format!("{}.{}.temps.local", env_slug, proj_slug);
                            if !routes.contains_key(&internal_fqdn) {
                                routes.insert(
                                    internal_fqdn.clone(),
                                    RouteInfo {
                                        backend: backend.clone(),
                                        redirect_to: None,
                                        status_code: None,
                                        project: project.cloned(),
                                        environment: environment.cloned(),
                                        deployment: Some(Arc::clone(deployment)),
                                        // Internal-only `*.temps.local` name — not
                                        // publicly reachable by Let's Encrypt, so
                                        // never on-demand certable (ADR-018 §2).
                                        cert_eligible: false,
                                    },
                                );
                                primary_route_hosts.insert(internal_fqdn.clone());
                                debug!(
                                    "Loaded internal temps.local route: {} (project={}, env={}, deploy={})",
                                    internal_fqdn, env.project_id, env.id, deployment_id
                                );
                            }
                        }
                    }
                    // The environment's subdomain alias (ADR-105 D7): the same
                    // route under a second name, so it carries the same
                    // project and environment and the same grant decision.
                    if let Some(alias) = alias_for(&env.subdomain) {
                        if !routes.contains_key(&alias) {
                            routes.insert(
                                alias.clone(),
                                RouteInfo {
                                    backend: backend.clone(),
                                    redirect_to: None,
                                    status_code: None,
                                    project: project.cloned(),
                                    environment: environment.cloned(),
                                    deployment: Some(Arc::clone(deployment)),
                                    cert_eligible: false,
                                },
                            );
                            primary_route_hosts.insert(alias.clone());
                            debug!(
                                "Loaded internal temps.local alias: {} (project={}, env={}, deploy={})",
                                alias, env.project_id, env.id, deployment_id
                            );
                        }
                    }

                    // Docker Compose: create per-service routes ONLY for explicitly public ports.
                    // All ports are private by default — users must mark ports as public
                    // in the project's preset_config.public_ports.
                    let has_compose_services = containers.iter().any(|c| c.service_name.is_some());
                    if has_compose_services {
                        // Read public_ports from project's preset_config
                        let public_ports: Vec<ComposePublicPort> = project
                            .and_then(|p| p.preset_config.as_ref())
                            .and_then(|pc| {
                                if let temps_entities::preset::PresetConfig::DockerCompose(cfg) = pc
                                {
                                    Some(cfg.public_ports.clone())
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_default();

                        if !public_ports.is_empty() {
                            // Group containers by service_name
                            let mut services: HashMap<String, Vec<&deployment_containers::Model>> =
                                HashMap::new();
                            for c in containers.iter() {
                                if let Some(ref svc) = c.service_name {
                                    services.entry(svc.clone()).or_default().push(c);
                                }
                            }

                            let route_labels =
                                temps_entities::preset::compose_public_route_labels(&public_ports);
                            // A public service with no running container (or
                            // no reachable port) is down while the rest of
                            // the stack runs: its URL answers 503.
                            let svc_unavailable = environment.and_then(|environment| {
                                unavailable_route_for(project, environment, deployment)
                            });
                            let svc_strategy = match_strategy(hostname_strategies, preview_domain);
                            for (public_port, route_label) in public_ports.iter().zip(&route_labels)
                            {
                                let svc_domain = svc_strategy.service_hostname(
                                    preview_domain,
                                    main_url,
                                    route_label,
                                );
                                let svc_containers = match services.get(&public_port.service) {
                                    Some(c) => c,
                                    None => {
                                        if let Some(route) = &svc_unavailable {
                                            unavailable.record(&svc_domain, route);
                                        }
                                        continue;
                                    }
                                };

                                let mut svc_backends = Vec::with_capacity(svc_containers.len());
                                for c in svc_containers {
                                    let node_addr = resolve_node_private_address(
                                        c.node_id,
                                        nodes_cache,
                                        self.db.as_ref(),
                                    )
                                    .await;
                                    let Some(entry) = build_public_compose_backend_entry(
                                        c,
                                        node_addr.as_deref(),
                                        public_port,
                                        self.runtime_context.as_ref(),
                                        self.direct_dial.get().map(Arc::as_ref),
                                    ) else {
                                        warn!(
                                            service = %public_port.service,
                                            configured_target = public_port.port,
                                            recorded_target = ?c.container_port,
                                            recorded_host_port = ?c.host_port,
                                            "Skipping public Compose route without a matching live Docker port mapping"
                                        );
                                        continue;
                                    };
                                    svc_backends.push(entry);
                                }

                                if svc_backends.is_empty() {
                                    if let Some(route) = &svc_unavailable {
                                        unavailable.record(&svc_domain, route);
                                    }
                                    continue;
                                }

                                let svc_backend = BackendType::Upstream {
                                    backends: svc_backends.clone(),
                                    round_robin_counter: Arc::new(AtomicUsize::new(0)),
                                };

                                let svc_route_info = RouteInfo {
                                    backend: svc_backend,
                                    redirect_to: None,
                                    status_code: None,
                                    project: project.cloned(),
                                    environment: environment.cloned(),
                                    deployment: Some(Arc::clone(deployment)),
                                    // STABLE per-service env hostname
                                    // (`<service>--<env>.<preview>`, or
                                    // `<service>-<port>--<env>` for a service's
                                    // additional public ports) — one per
                                    // environment+route, certable (ADR-018 §2).
                                    cert_eligible: true,
                                };

                                // ADR 068 D3: the same service beside each
                                // tunnel host, in the Flat form the tunnel's
                                // zone takes. Never displaces a route.
                                for tunnel_svc_domain in tunnel_service_hostnames(
                                    tunnel_environment_hosts.get(&env.id),
                                    route_label,
                                ) {
                                    routes
                                        .entry(tunnel_svc_domain)
                                        .or_insert_with(|| svc_route_info.clone());
                                }

                                if let std::collections::hash_map::Entry::Vacant(e) =
                                    routes.entry(svc_domain.clone())
                                {
                                    let addresses: Vec<&str> =
                                        svc_backends.iter().map(|b| b.address.as_str()).collect();
                                    debug!(
                                        "Loaded compose public port route: {} -> {:?} (service={}, target_port={}, published_port={:?}, project={}, env={})",
                                        svc_domain,
                                        addresses,
                                        public_port.service,
                                        public_port.port,
                                        public_port.published,
                                        env.project_id,
                                        env.id
                                    );
                                    e.insert(svc_route_info);
                                }
                            }
                        }
                    }
                }
            }
        }

        debug!(
            "Loaded {} projects, {} environments, {} deployments into cache (on-demand)",
            projects_cache.len(),
            environments_cache.len(),
            deployments_cache.len()
        );

        Ok(())
    }

    /// Phase 5: the per-deployment fallback hostname of every active deployment.
    async fn load_active_deployment_routes(
        &self,
        state: &mut RouteLoadState,
    ) -> Result<(), RouteLoadError> {
        let RouteLoadState {
            preview_domain,
            routes,
            primary_route_hosts,
            unavailable,
            projects_cache,
            environments_cache,
            deployments_cache,
            rows,
            nodes_cache,
            ..
        } = state;

        // 5. Load all active deployments for all environments
        // This ensures we have complete coverage of all running deployments
        debug!("Loading all active deployments for environments...");

        // Get all environments with current_deployment_id (exclude soft-deleted)
        let all_active_envs = environments::Entity::find()
            .filter(environments::Column::CurrentDeploymentId.is_not_null())
            .filter(environments::Column::DeletedAt.is_null())
            .all(self.db.as_ref())
            .await?;

        // What the loop below looks up by id, a table at a time.
        rows.read_serving(
            self.db.as_ref(),
            all_active_envs
                .iter()
                .filter(|env| !env.sleeping)
                .filter_map(|env| Some((env.current_deployment_id?, env.project_id))),
        )
        .await?;

        for env in all_active_envs {
            // Skip sleeping on-demand environments — they are already recorded
            if env.sleeping {
                continue;
            }

            // Cache environment if not already cached
            environments_cache
                .entry(env.id)
                .or_insert_with(|| Arc::new(env.clone()));

            if let Some(deployment_id) = env.current_deployment_id {
                // Fetch deployment if not cached (accept any state — same rationale as section 4)
                if !deployments_cache.contains_key(&deployment_id) {
                    if let Some(dep) = rows.deployment(self.db.as_ref(), deployment_id).await {
                        deployments_cache.insert(dep.id, dep);
                    }
                }

                // Fetch project if not cached
                if !projects_cache.contains_key(&env.project_id) {
                    if let Some(proj) = rows.project(self.db.as_ref(), env.project_id).await {
                        projects_cache.insert(proj.id, proj);
                    }
                }

                // Check if we have all required data cached
                if let (Some(deployment), Some(project), Some(environment)) = (
                    deployments_cache.get(&deployment_id),
                    projects_cache.get(&env.project_id),
                    environments_cache.get(&env.id),
                ) {
                    // Load all active containers for this deployment
                    let containers = rows.containers(self.db.as_ref(), deployment).await?;

                    // Determine backend type: static directory or upstream containers
                    let portless = !containers.is_empty()
                        && containers
                            .iter()
                            .all(|container| container.container_port.is_none());
                    if portless && deployment.static_dir_location.is_none() {
                        continue;
                    }
                    let backend = if let Some(static_dir) = &deployment.static_dir_location {
                        // Static deployment - serve from directory
                        Some(BackendType::StaticDir {
                            path: static_dir.clone(),
                        })
                    } else if deployment.state != "paused" && !containers.is_empty() {
                        let public_port =
                            project
                                .preset_config
                                .as_ref()
                                .and_then(|config| match config {
                                    temps_entities::preset::PresetConfig::DockerCompose(config) => {
                                        config.public_ports.first()
                                    }
                                    _ => None,
                                });
                        match select_public_route_containers(&containers, public_port) {
                            // A Compose stack without a public port is private.
                            None if public_port.is_none() => continue,
                            // The public service has no running container.
                            None => None,
                            Some(route_containers) => {
                                let mut backend_entries =
                                    Vec::with_capacity(route_containers.len());
                                for c in route_containers {
                                    let node_addr = resolve_node_private_address(
                                        c.node_id,
                                        nodes_cache,
                                        self.db.as_ref(),
                                    )
                                    .await;
                                    let entry = match public_port {
                                        Some(port) => build_public_compose_backend_entry(
                                            c,
                                            node_addr.as_deref(),
                                            port,
                                            self.runtime_context.as_ref(),
                                            self.direct_dial.get().map(Arc::as_ref),
                                        ),
                                        None => build_backend_entry(
                                            c,
                                            node_addr.as_deref(),
                                            self.runtime_context.as_ref(),
                                            self.direct_dial.get().map(Arc::as_ref),
                                        ),
                                    };
                                    if let Some(entry) = entry {
                                        backend_entries.push(entry);
                                    }
                                }
                                (!backend_entries.is_empty()).then(|| BackendType::Upstream {
                                    backends: backend_entries,
                                    round_robin_counter: Arc::new(AtomicUsize::new(0)),
                                })
                            }
                        }
                    } else {
                        None
                    };

                    // Generate a fallback route using deployment slug if no other routes exist
                    // This ensures every active deployment is accessible
                    let fallback_domain = PublicHostnameStrategy::Standard
                        .deployment_hostname(preview_domain, &deployment.slug);

                    // No live backend: the deployment URL answers 503 (see
                    // section 1) rather than falling through to the console.
                    let Some(backend) = backend else {
                        if !compose_without_public_ports(Some(project.as_ref())) {
                            if let Some(route) =
                                unavailable_route_for(Some(project), environment, deployment)
                            {
                                debug!(
                                    "Deployment fallback host has no live backend: {} (project={}, env={}, deploy={}, reason={})",
                                    fallback_domain, env.project_id, env.id, deployment_id, route.reason.as_str()
                                );
                                unavailable.record(&fallback_domain, &route);
                            }
                        }
                        continue;
                    };

                    if !routes.contains_key(&fallback_domain) {
                        routes.insert(
                            fallback_domain.clone(),
                            RouteInfo {
                                backend: backend.clone(),
                                redirect_to: None,
                                status_code: None,
                                project: Some(Arc::clone(project)),
                                environment: Some(Arc::clone(environment)),
                                deployment: Some(Arc::clone(deployment)),
                                // EPHEMERAL per-deployment fallback hostname
                                // (`<deployment-slug>.<preview>`) — a new name on
                                // every deploy. NEVER on-demand certable: it would
                                // churn certs against the shared sslip.io bucket
                                // and trip LE per-hostname limits (ADR-018 §2).
                                cert_eligible: false,
                            },
                        );
                        primary_route_hosts.insert(fallback_domain.clone());
                        match &backend {
                            BackendType::Upstream { backends, .. } => {
                                let addresses: Vec<&str> =
                                    backends.iter().map(|b| b.address.as_str()).collect();
                                debug!(
                                    "Loaded fallback route for active deployment: {} -> {:?} ({} containers, project={}, env={}, deploy={})",
                                    fallback_domain, addresses, addresses.len(), env.project_id, env.id, deployment_id
                                );
                            }
                            BackendType::StaticDir { path } => {
                                debug!(
                                    "Loaded fallback route for active deployment (static): {} -> {} (project={}, env={}, deploy={})",
                                    fallback_domain, path, env.project_id, env.id, deployment_id
                                );
                            }
                        }
                    }
                }
            }
        }

        debug!("Loaded all active deployments. Final cache: {} projects, {} environments, {} deployments",
            projects_cache.len(), environments_cache.len(), deployments_cache.len());

        Ok(())
    }

    /// Phase 6: Traefik-label discovered routes, on hosts no earlier phase claimed.
    async fn load_discovered_routes(
        &self,
        state: &mut RouteLoadState,
    ) -> Result<(), RouteLoadError> {
        let RouteLoadState {
            routes,
            http_routes_map,
            tls_routes_map,
            http_wildcards_matcher,
            tls_wildcards_matcher,
            ..
        } = state;

        // 6. Load Traefik-label discovered routes (containers Temps did NOT
        // deploy — an operator's existing docker-compose/Coolify/Dokploy
        // stack). Written by `temps_deployer::traefik_discovery`; opt-in via
        // TEMPS_TRAEFIK_DISCOVERY_ENABLED, so this section is empty on a
        // default install.
        //
        // Loaded LAST on purpose. The discovery reconciler already refuses to
        // write a host owned by a deployment, custom route, custom domain, or
        // environment subdomain, but that check races a concurrent write and
        // cannot see rows another control plane node added a millisecond ago.
        // This merge is the authoritative precedence rule: a discovered route
        // is only ever placed on a hostname that no DB-driven route claimed in
        // this same rebuild. An adversarial (or merely careless) workload can
        // therefore never take a real deployment's domain by relabelling
        // itself — the worst it can do is fail to be routed and get logged.
        //
        // Scoped to the network this node is *currently* configured to adopt
        // from, and skipped entirely when discovery is off here. Without that
        // scope, turning discovery off (or repointing it at another network)
        // would leave every previously-adopted row still routing forever: the
        // rows outlive the configuration that created them, and only the
        // reconciler — which no longer runs — would ever delete them.
        let discovery_network = self.traefik_discovery_network.read().clone();
        let discovered_routes = match discovery_network.as_deref() {
            Some(network) => {
                temps_entities::traefik_discovered_routes::Entity::find()
                    .filter(temps_entities::traefik_discovered_routes::Column::Enabled.eq(true))
                    .filter(
                        temps_entities::traefik_discovered_routes::Column::Network
                            .eq(network.to_string()),
                    )
                    .all(self.db.as_ref())
                    .await?
            }
            None => Vec::new(),
        };

        if !discovered_routes.is_empty() {
            debug!(
                "Section 6: Loading {} Traefik-discovered routes (network={})",
                discovered_routes.len(),
                discovery_network.as_deref().unwrap_or("<disabled>")
            );
        }

        for discovered in discovered_routes {
            let host = discovered.host.trim().to_ascii_lowercase();
            if host.is_empty() {
                continue;
            }

            // Precedence: any DB-driven route for this host wins, whether it
            // is an exact HTTP/TLS route, a wildcard pattern that covers the
            // host, or a legacy environment/custom-domain entry.
            let claimed_by = if routes.contains_key(&host) {
                Some("environment or custom domain route")
            } else if http_routes_map.contains_key(&host) {
                Some("HTTP custom route")
            } else if tls_routes_map.contains_key(&host) {
                Some("TLS custom route")
            } else if http_wildcards_matcher.match_domain(&host).is_some() {
                Some("HTTP wildcard custom route")
            } else if tls_wildcards_matcher.match_domain(&host).is_some() {
                Some("TLS wildcard custom route")
            } else {
                None
            };
            if let Some(owner) = claimed_by {
                warn!(
                    "Ignoring Traefik-discovered route for '{}' (container '{}'): the host \
                     already resolves to a {}. The existing route is kept.",
                    host, discovered.target_container_name, owner
                );
                continue;
            }

            // Same address construction as Temps-deployed containers, so
            // baremetal installs (where the proxy cannot resolve Docker's
            // internal DNS) use the published host port. The discovered
            // container is always local to this node — remote workers run their
            // own discovery against their own daemon.
            //
            // `None` means this deployment mode genuinely cannot reach the
            // container. Say so loudly instead of routing the host somewhere
            // else: a baremetal install has no way to reach an unpublished
            // container port, and guessing `127.0.0.1:<container port>` lands
            // on whatever unrelated service owns that port on the host.
            let Some(address) = build_discovered_backend_addr(
                &discovered.target_container_name,
                discovered.target_port,
                discovered.target_host_port,
                self.runtime_context.as_ref(),
            ) else {
                warn!(
                    "Skipping Traefik-discovered route for '{}' (container '{}', port {}): this \
                     install runs outside Docker (baremetal mode) and the container publishes no \
                     host port, so there is no address that reaches it. Publish the port on the \
                     container (e.g. `ports: - \"8080:{}\"`) or run Temps in Docker mode.",
                    host,
                    discovered.target_container_name,
                    discovered.target_port,
                    discovered.target_port
                );
                continue;
            };

            routes.insert(
                host.clone(),
                RouteInfo {
                    backend: BackendType::Upstream {
                        backends: vec![BackendEntry {
                            compose_service: None,
                            node_id: None,
                            state: Default::default(),
                            tier: 0,
                            capacity: None,
                            check_health: false,
                            direct: None,
                            pinned: None,
                            address: address.clone(),
                            container_id: Some(discovered.target_container_id.clone()),
                            container_name: Some(discovered.target_container_name.clone()),
                        }],
                        round_robin_counter: Arc::new(AtomicUsize::new(0)),
                    },
                    redirect_to: None,
                    status_code: None,
                    // Not a Temps deployment: no project/environment/deployment
                    // context exists for these containers by definition.
                    project: None,
                    environment: None,
                    deployment: None,
                    // TODO(security): pre-merge review finding — a discovered
                    // container's own `traefik...tls` label used to be mirrored
                    // here, which let any container on the watched network
                    // drive ACME issuance for a hostname *it* chose, burning
                    // Let's Encrypt rate limits and minting certs the operator
                    // never asked for. Hard-coded off until issuance for
                    // discovered hosts is gated on an explicit operator
                    // allowlist. `discovered.tls` is still persisted and shown
                    // in the admin API, so nothing is lost but auto-issuance.
                    cert_eligible: false,
                },
            );
            debug!(
                "Loaded Traefik-discovered route: {} -> {} (container={}, network={}, tls={})",
                host, address, discovered.target_container_name, discovered.network, discovered.tls
            );
        }

        Ok(())
    }

    /// Phase 7: custom hostnames of public status pages.
    async fn load_status_page_host_routes(
        &self,
        state: &mut RouteLoadState,
    ) -> Result<(), RouteLoadError> {
        let RouteLoadState {
            app_settings,
            routes,
            unavailable,
            http_routes_map,
            tls_routes_map,
            http_wildcards_matcher,
            tls_wildcards_matcher,
            status_page_hosts,
            ..
        } = state;

        // 7. Custom hostnames of public status pages (#1412). A hostname
        // attached to a page is reserved for it: any project route on it is
        // dropped, and it serves only while the page is published, its project
        // is not being deleted, and its own `domains` row holds a valid
        // certificate (ownership proven through ACME). A tombstone (removed
        // hostname, or deleted page/project) answers 404 too, but only while
        // nothing else claims the name: any application route wins over it.
        // The console and public ingress hostnames win over both.
        let status_bindings = load_status_page_hosts(self.db.as_ref()).await?;
        let console_host_for_status = app_settings.console_hostname();
        let ingress_host_for_status = app_settings.dedicated_public_ingress_hostname();
        let is_platform_host = |host: &str| {
            console_host_for_status.as_deref() == Some(host)
                || ingress_host_for_status.as_deref() == Some(host)
        };
        for (host, route) in status_bindings.attached {
            if is_platform_host(&host) {
                continue;
            }
            let removed = routes.remove(&host).is_some()
                | http_routes_map.remove(&host).is_some()
                | tls_routes_map.remove(&host).is_some();
            if removed {
                warn!(
                    "Ignoring project route for status-page hostname '{}' — it is attached to a status page",
                    host
                );
            }
            unavailable.exact.remove(&host);
            status_page_hosts.insert(host, route);
        }
        for host in status_bindings.tombstones {
            let claimed = is_platform_host(&host)
                || status_page_hosts.contains_key(&host)
                || routes.contains_key(&host)
                || http_routes_map.contains_key(&host)
                || tls_routes_map.contains_key(&host)
                || unavailable.exact.contains_key(&host)
                || http_wildcards_matcher.match_domain(&host).is_some()
                || tls_wildcards_matcher.match_domain(&host).is_some()
                || host
                    .split_once('.')
                    .is_some_and(|(_, parent)| routes.contains_key(&format!("*.{parent}")));
            if !claimed {
                status_page_hosts.insert(host, StatusPageHostRoute { slug: None });
            }
        }
        if !status_page_hosts.is_empty() {
            debug!(
                "Section 7: Loaded {} status-page hostnames ({} serving)",
                status_page_hosts.len(),
                status_page_hosts
                    .values()
                    .filter(|r| r.slug.is_some())
                    .count()
            );
        }

        Ok(())
    }

    /// 8. Previews of sandboxes that still exist, for the ports someone with
    ///    access asked for. Nothing to read unless on-demand TLS is enabled.
    ///
    /// A failed read keeps the previous set: a certificate that waits is no
    /// reason to stop every route from loading.
    async fn load_preview_cert_hosts(&self, state: &mut RouteLoadState) {
        if !state.app_settings.on_demand_tls.enabled {
            return;
        }
        let asked: Result<Vec<(String, i32)>, _> = sandbox_preview_hosts::Entity::find()
            .select_only()
            .column(sandboxes::Column::PublicId)
            .column(sandbox_preview_hosts::Column::Port)
            .join(
                JoinType::InnerJoin,
                sandbox_preview_hosts::Relation::Sandbox.def(),
            )
            .filter(sandboxes::Column::Status.ne("destroyed"))
            .into_tuple()
            .all(self.db.as_ref())
            .await;
        let asked = match asked {
            Ok(asked) => asked,
            Err(error) => {
                warn!(
                    %error,
                    "Could not read the sandbox previews that may get a certificate; keeping the \
                     previous ones"
                );
                state.preview_cert_hosts = self.route_snapshot.load().preview_cert_hosts.clone();
                return;
            }
        };
        let base = temps_core::public_hostname::base_domain(&state.preview_domain);
        state.preview_cert_hosts = asked
            .into_iter()
            .filter_map(|(public_id, port)| {
                let port = u16::try_from(port).ok()?;
                Some(
                    temps_core::public_hostname::sandbox_preview_hostname(&public_id, port, &base)
                        .to_ascii_lowercase(),
                )
            })
            .collect();
    }

    /// Attach shared replica state and resolve each backend's probe policy.
    async fn prepare_replica_policies(
        &self,
        routes: &mut HashMap<String, RouteInfo>,
        http_routes_map: &mut HashMap<String, RouteInfo>,
        tls_routes_map: &mut HashMap<String, RouteInfo>,
    ) -> Arc<Vec<crate::replica_policy::Probe>> {
        // Prepare policy off the request path. Identity includes environment,
        // container and address so removed/replaced replicas cannot inherit health.
        let old = self.route_snapshot.load_full();
        let mut states = HashMap::new();
        for route in old
            .legacy
            .exact
            .values()
            .chain(old.http_routes.values())
            .chain(old.tls_routes.values())
            .chain(old.private.values().map(|private| &private.route))
        {
            if let BackendType::Upstream { backends, .. } = &route.backend {
                for b in backends {
                    states.insert(
                        (
                            route.environment.as_ref().map(|e| e.id),
                            b.container_id.clone(),
                            b.address.clone(),
                        ),
                        b.state.clone(),
                    );
                }
            }
        }
        let probe_deployments: HashSet<i32> = routes
            .values()
            .filter_map(|route| {
                let project = route
                    .project
                    .as_ref()?
                    .deployment_config
                    .clone()
                    .unwrap_or_default();
                let config = route
                    .environment
                    .as_ref()?
                    .get_effective_deployment_config(&project);
                let policy = config.load_balancing?;
                (policy.health_check.enabled && policy.health_check.path.is_none())
                    .then(|| route.deployment.as_ref().map(|d| d.id))
                    .flatten()
            })
            .collect();
        let mut deployment_health_paths = HashMap::new();
        if !probe_deployments.is_empty() {
            use sea_orm::{ColumnTrait, QueryFilter, QueryOrder};
            use temps_entities::deployment_jobs;
            // Batch read only jobs of deployments that opted into probes. Later
            // deploy-job output takes precedence over an earlier build output.
            let jobs = deployment_jobs::Entity::find()
                .filter(deployment_jobs::Column::DeploymentId.is_in(probe_deployments))
                .order_by_desc(deployment_jobs::Column::ExecutionOrder)
                .all(self.db.as_ref())
                .await.unwrap_or_else(|error| {
                    warn!(%error, "Unable to load deployment health paths; using explicit probe path or default");
                    Vec::new()
                });
            for job in jobs {
                if let Some(path) = job
                    .outputs
                    .as_ref()
                    .and_then(|o| o.get("health_check_path"))
                    .and_then(|v| v.as_str())
                {
                    deployment_health_paths
                        .entry(job.deployment_id)
                        .or_insert_with(|| path.to_owned());
                }
            }
        }
        let mut probes = HashMap::new();
        for route in routes
            .values_mut()
            .chain(http_routes_map.values_mut())
            .chain(tls_routes_map.values_mut())
        {
            let project_config = route
                .project
                .as_ref()
                .and_then(|p| p.deployment_config.clone())
                .unwrap_or_default();
            let config = route
                .environment
                .as_ref()
                .map(|e| e.get_effective_deployment_config(&project_config))
                .unwrap_or(project_config);
            let policy = config.load_balancing.unwrap_or_default();
            if policy.validate().is_err() {
                continue;
            }
            if let BackendType::Upstream { backends, .. } = &mut route.backend {
                for b in backends {
                    let key = (
                        route.environment.as_ref().map(|e| e.id),
                        b.container_id.clone(),
                        b.address.clone(),
                    );
                    b.state = states
                        .entry(key.clone())
                        .or_insert_with(|| b.state.clone())
                        .clone();
                    b.tier = if policy.strategy
                        == temps_entities::deployment_config::LoadBalancingStrategy::PreferredNodes
                    {
                        policy
                            .preferred_node_ids
                            .iter()
                            .position(|id| *id == b.node_id.unwrap_or(0))
                            .unwrap_or(policy.preferred_node_ids.len())
                    } else {
                        0
                    };
                    b.capacity = if policy.strategy
                        == temps_entities::deployment_config::LoadBalancingStrategy::PreferredNodes
                    {
                        policy.max_in_flight_per_replica
                    } else {
                        None
                    };
                    b.check_health = policy.health_check.enabled;
                    if b.check_health {
                        let path = policy
                            .health_check
                            .path
                            .as_deref()
                            .or_else(|| {
                                compose_probe_path(
                                    route
                                        .project
                                        .as_ref()
                                        .and_then(|project| project.preset_config.as_ref()),
                                    b.compose_service.as_ref(),
                                )
                            })
                            .or_else(|| {
                                route
                                    .deployment
                                    .as_ref()
                                    .and_then(|d| d.metadata.as_ref())
                                    .and_then(|m| m.health_check_path.as_deref())
                            })
                            .or_else(|| {
                                route
                                    .deployment
                                    .as_ref()
                                    .and_then(|d| deployment_health_paths.get(&d.id))
                                    .map(String::as_str)
                            })
                            .unwrap_or("/");
                        let Some(url) = crate::replica_policy::probe_url(&b.address, path) else {
                            // Do not emit untrusted paths, which can contain credentials.
                            warn!(environment_id = ?route.environment.as_ref().map(|e| e.id),
                                deployment_id = ?route.deployment.as_ref().map(|d| d.id),
                                "Skipping active probe with an invalid readiness path or backend URL");
                            b.check_health = false;
                            continue;
                        };
                        probes
                            .entry(key)
                            .or_insert_with(|| crate::replica_policy::Probe {
                                state: b.state.clone(),
                                url,
                                config: policy.clone(),
                            });
                    }
                }
            }
        }
        Arc::new(probes.into_values().collect())
    }

    async fn assemble_snapshot(
        &self,
        state: RouteLoadState,
    ) -> Result<AssembledRoutes, RouteLoadError> {
        let RouteLoadState {
            app_settings,
            mut routes,
            primary_route_hosts,
            mut sleeping_environments,
            mut unavailable,
            private_meta,
            gated_meta,
            mut http_routes_map,
            mut tls_routes_map,
            http_wildcards_matcher,
            tls_wildcards_matcher,
            status_page_hosts,
            preview_cert_hosts,
            environments_cache,
            generated_hosts,
            project_custom_domain_hosts,
            silent_nodes,
            ..
        } = state;

        // The console hostname is owned by the control plane, never by a
        // project. A route pointing it at a deployment locks the operator out
        // of the console entirely (issue #478) — the create/update API now
        // refuses such domains, but installs that already stored one would
        // otherwise stay bricked until the row is deleted over the public IP.
        // Dropping it here makes the next reload self-heal.
        if let Some(console_host) = app_settings.console_hostname() {
            let removed = routes.remove(&console_host).is_some()
                | http_routes_map.remove(&console_host).is_some()
                | tls_routes_map.remove(&console_host).is_some();
            if removed {
                warn!(
                    "Ignoring project route for reserved console hostname '{}' — the Temps console keeps it (issue #478)",
                    console_host
                );
            }
        }

        // The public ingress hostname is owned by the control plane for the
        // same reason (ADR-051): a project route on it would swallow every
        // third-party callback. The settings API refuses a hostname that is
        // already routed, so this only fires for a route created by a path
        // that bypassed that check.
        let ingress_host = app_settings.dedicated_public_ingress_hostname();
        if let Some(ingress_host) = ingress_host.as_ref() {
            let removed = routes.remove(ingress_host).is_some()
                | http_routes_map.remove(ingress_host).is_some()
                | tls_routes_map.remove(ingress_host).is_some();
            if removed {
                warn!(
                    "Ignoring project route for reserved public ingress hostname '{}' — Temps serves third-party callbacks on it (ADR-051)",
                    ingress_host
                );
            }
        }

        // Private routes must carry policy too: workers cannot enforce it.
        let active_probes = self
            .prepare_replica_policies(&mut routes, &mut http_routes_map, &mut tls_routes_map)
            .await;
        // ADR 064 D5: a private address is served only by the private
        // listener of the worker recorded for it. Take it out of every map
        // this proxy serves from, and out of the wake path, so neither this
        // proxy nor a public worker route ever answers it, whatever DNS says.
        // Other non-public audiences are held back the same way; `signed_in`
        // is served with its gate (below).
        let (private_routes, private_hosts) = withdraw_private_addresses(
            private_meta,
            &mut routes,
            &mut http_routes_map,
            &mut tls_routes_map,
            &mut unavailable.exact,
            &mut sleeping_environments,
        );

        // ADR 065 D8: the gate for each signed-in address. Nothing is read
        // when no address is signed in, so an install that never opts in
        // does exactly what it did before (D11).
        let gated = if gated_meta.is_empty() {
            HashMap::new()
        } else {
            let public_key = crate::gate::current_public_key(self.db.as_ref()).await?;
            let revoked = crate::gate::revoked_sessions(self.db.as_ref()).await?;
            // Cloudflare Access teams are read only when an address uses one.
            let access_teams = if gated_meta.values().any(|m| m.access.is_some()) {
                crate::access_keys::access_teams(self.db.as_ref()).await?
            } else {
                HashMap::new()
            };
            build_gate_policies(
                gated_meta,
                public_key.as_deref(),
                app_settings
                    .external_url
                    .as_deref()
                    .and_then(console_origin)
                    .map(|origin| format!("{origin}{}", temps_core::gate::AUTHORIZE_PATH))
                    .as_deref(),
                revoked,
                &access_teams,
            )
        };

        // A live route always wins over an unavailable entry for the same
        // host, whichever section recorded it, and the console hostname is
        // never reported as an application host. Lookups re-check live
        // wildcard routes; this keeps the map down to hosts that matter.
        unavailable.exact.retain(|host, _| {
            !routes.contains_key(host)
                && !http_routes_map.contains_key(host)
                && !tls_routes_map.contains_key(host)
        });
        unavailable
            .wildcard_bases
            .retain(|base, _| !routes.contains_key(&format!("*.{base}")));
        if let Some(console_host) = app_settings.console_hostname() {
            unavailable.exact.remove(&console_host);
        }
        if let Some(ingress_host) = ingress_host.as_ref() {
            unavailable.exact.remove(ingress_host);
        }

        // A custom-domain redirect chain that comes back to where it started
        // never ends; the domains on it serve their environments instead.
        // Hosts another kind of route answers end a chain, in the order
        // requests are routed: reserved names and exact operator routes
        // before a host's own route, operator wildcards before a project
        // wildcard.
        let console_host = app_settings.console_hostname();
        super::redirects::drop_redirect_loops(
            &mut routes,
            super::redirects::ChainEnds {
                before_own_route: |host: &str| {
                    console_host.as_deref() == Some(host)
                        || ingress_host.as_deref() == Some(host)
                        || status_page_hosts.contains_key(host)
                        || private_hosts.contains(host)
                        || http_routes_map.contains_key(host)
                        || tls_routes_map.contains_key(host)
                },
                before_wildcard: |host: &str| {
                    http_wildcards_matcher.match_domain(host).is_some()
                        || tls_wildcards_matcher.match_domain(host).is_some()
                },
            },
        );

        // Build the wildcard index for legacy project/environment routes. A
        // concrete hostname resolved through a wildcard is deliberately not
        // eligible for on-demand HTTP-01 issuance: one stored wildcard may
        // cover an unbounded number of subdomains, while its certificate is
        // provisioned separately through DNS-01 and found by the TLS loader.
        let mut legacy_wildcards_matcher = WildcardMatcher::new();
        for (host, route) in routes.iter().filter(|(host, _)| {
            host.starts_with("*.")
                && !http_wildcards_matcher.contains_pattern(host)
                && !tls_wildcards_matcher.contains_pattern(host)
        }) {
            let mut wildcard_route = route.clone();
            wildcard_route.cert_eligible = false;
            legacy_wildcards_matcher.insert(host, wildcard_route);
        }

        let route_ownership = build_route_ownership_snapshot(
            routes.keys(),
            http_routes_map.keys(),
            tls_routes_map.keys(),
            app_settings
                .console_hostname()
                .into_iter()
                .chain(ingress_host.clone())
                .chain(status_page_hosts.keys().cloned()),
        );

        // Load path routes (ADR 050). If the table does not yet exist — e.g.
        // this proxy process started before the console ran the migration —
        // log the error and carry forward the previous snapshot's path routes
        // (empty if none) rather than failing the whole reload. A subsequent
        // reload after the migration will pick them up.
        let (path_routes, path_routes_reloaded) = match self
            .load_path_routes(&routes, &primary_route_hosts)
            .await
        {
            Ok(pr) => (pr, true),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "failed to load path routes; keeping previous snapshot (will retry on next reload)"
                );
                (self.route_snapshot.load().path_routes.clone(), false)
            }
        };

        // Ingress endpoints (ADR-055 §11). Same carry-forward as path routes:
        // a failed read keeps the previous compiled endpoints, so an
        // enforcing environment keeps the access policy it had. Before any
        // load succeeds the previous snapshot is the default one, which
        // reports itself not loaded; the proxy refuses an enforcing
        // environment's requests against it (and against any environment
        // the kept snapshot has no endpoint for) rather than read the
        // missing policy as "no restrictions".
        let ingress = match crate::ingress::load_ingress_snapshot(
            self.db.as_ref(),
            &app_settings.rate_limiting,
        )
        .await
        {
            Ok(snapshot) => Arc::new(snapshot),
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "failed to load ingress endpoints; keeping the previous ones (will retry on next reload)"
                );
                self.route_snapshot.load().ingress.clone()
            }
        };

        // Hostnames the platform owns even with nothing serving them right
        // now: every stored environment address, every project custom domain,
        // and the hostnames of sleeping environments. A TLS wildcard custom
        // route never takes one.
        let mut owned_hosts = generated_hosts;
        owned_hosts.extend(
            project_custom_domain_hosts
                .into_iter()
                .filter(|host| !host.starts_with("*.")),
        );
        owned_hosts.extend(
            sleeping_environments
                .iter()
                .filter(|entry| !entry.domain.starts_with("*."))
                .map(|entry| entry.domain.trim_end_matches('.').to_ascii_lowercase()),
        );

        // Every fallible read is done: flag the replicas on silent nodes.
        // Their state was carried over from the snapshot being served, and
        // requests read the flag from it, so a reload that fails must not
        // have changed it: the watch would then see nothing to reload for.
        // Path-route targets are flagged too: kept from the previous snapshot
        // when their read fails, they do not share every replica's state with
        // the routes read now.
        super::node_liveness::mark_silent_nodes(
            routes
                .values()
                .chain(http_routes_map.values())
                .chain(tls_routes_map.values())
                .chain(private_routes.values().map(|private| &private.route))
                .chain(
                    path_routes
                        .values()
                        .flat_map(|rules| rules.iter())
                        .filter_map(|rule| rule.target.as_ref()),
                ),
            &silent_nodes,
        );

        let sleeping_public_hosts = sleeping_public_hosts(&sleeping_environments, &private_hosts);
        let new_snapshot = Arc::new(RouteTableSnapshot {
            active_probes,
            owned_hosts,
            http_routes: http_routes_map,
            tls_routes: tls_routes_map,
            http_wildcards: http_wildcards_matcher,
            tls_wildcards: tls_wildcards_matcher,
            legacy: LegacyRouteTable {
                exact: routes,
                wildcards: legacy_wildcards_matcher,
                reserved_console_host: app_settings.console_hostname(),
                reserved_ingress_host: ingress_host,
                status_page_hosts,
                private_hosts,
            },
            ownership: route_ownership,
            path_routes,
            unavailable,
            ingress,
            private: private_routes,
            gated,
            sleeping_public_hosts,
            preview_cert_hosts,
        });

        Ok(AssembledRoutes {
            snapshot: new_snapshot,
            sleeping_environments,
            environments_cache,
            path_routes_reloaded,
        })
    }
}

#[cfg(test)]
mod tests {
    //! One rebuild against a real database, with rows for each loading
    //! phase. Phases 1-3 and 6 also have focused tests in
    //! `route_table_test.rs`; these pin down phases 4, 5 and 7 and the order
    //! in which every phase lands in the same snapshot.

    use super::CachedPeerTable;
    use crate::test_utils::TestDBMockOperations;
    use sea_orm::{ActiveModelBehavior, ActiveModelTrait, ConnectionTrait, EntityTrait, Set};
    use temps_entities::custom_routes::RouteType;
    use temps_entities::{
        custom_routes, deployments, environment_domains, environments, project_custom_domains,
        settings,
    };
    use temps_test_utils::TestDatabase;

    #[test]
    fn compose_probe_paths_match_each_service_and_container_port() {
        use temps_entities::preset::{
            ComposePublicPort, ComposeServiceSnapshot, DockerComposeConfig, PresetConfig,
        };
        let config = PresetConfig::DockerCompose(DockerComposeConfig {
            public_ports: vec![
                ComposePublicPort {
                    service: "frontend".into(),
                    port: 8080,
                    health_check_path: Some("/ready".into()),
                    ..Default::default()
                },
                ComposePublicPort {
                    service: "api".into(),
                    port: 3000,
                    health_check_path: Some("/healthz".into()),
                    ..Default::default()
                },
                ComposePublicPort {
                    service: "api".into(),
                    port: 9000,
                    health_check_path: Some("/admin-ready".into()),
                    ..Default::default()
                },
                ComposePublicPort {
                    service: "worker".into(),
                    port: 4000,
                    ..Default::default()
                },
            ],
            compose_services: vec![
                ComposeServiceSnapshot {
                    name: "api".into(),
                    health_check_path: Some("/detected-api".into()),
                    ..Default::default()
                },
                ComposeServiceSnapshot {
                    name: "worker".into(),
                    health_check_path: Some("/detected-worker".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        for (service, port, expected) in [
            ("frontend", 8080, Some("/ready")),
            ("api", 3000, Some("/healthz")),
            ("api", 9000, Some("/admin-ready")),
            ("api", 3001, Some("/detected-api")),
            ("worker", 4000, Some("/detected-worker")),
            ("unknown", 8080, Some("/")),
        ] {
            assert_eq!(
                super::compose_probe_path(Some(&config), Some(&(service.into(), port))),
                expected
            );
        }
        assert_eq!(super::compose_probe_path(Some(&config), None), None);
    }

    #[tokio::test]
    async fn private_only_replica_retains_state_on_reload() {
        use super::*;
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let table = CachedPeerTable::new(Arc::new(db));
        let make_route = || RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    address: "127.0.0.1:9000".into(),
                    container_id: Some("private-replica".into()),
                    container_name: None,
                    direct: None,
                    pinned: None,
                    compose_service: Some(("internal".into(), 9000)),
                    node_id: Some(3),
                    state: Arc::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };
        let old_route = make_route();
        let BackendType::Upstream { backends, .. } = &old_route.backend else {
            panic!("upstream")
        };
        let original = backends[0].state.clone();
        original.health.store(1, Ordering::Relaxed);
        let request = old_route.select_backend();
        table.route_snapshot.store(Arc::new(RouteTableSnapshot {
            private: HashMap::from([(
                "private.example.com".into(),
                PrivateRoute {
                    route: old_route,
                    address: PrivateAddress {
                        address_id: "custom:7".into(),
                        range: None,
                        node_id: Some(3),
                        listener: None,
                        via: None,
                        principals: None,
                    },
                },
            )]),
            ..Default::default()
        }));
        let mut routes = HashMap::from([("private.example.com".into(), make_route())]);
        table
            .prepare_replica_policies(&mut routes, &mut HashMap::new(), &mut HashMap::new())
            .await;
        let BackendType::Upstream { backends, .. } = &routes["private.example.com"].backend else {
            panic!("upstream")
        };
        let retained = &backends[0].state;
        assert!(Arc::ptr_eq(&original, retained));
        assert_eq!(retained.health.load(Ordering::Relaxed), 1);
        assert_eq!(retained.in_flight.load(Ordering::Relaxed), 1);
        drop(request);
        assert_eq!(retained.in_flight.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn failed_assembly_preserves_published_probe_membership() {
        use crate::replica_policy::{Probe, ReplicaState};
        use std::sync::Arc;
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("gate read failed".into())])
            .into_connection();
        let table = CachedPeerTable::new(Arc::new(db));
        let original = Arc::new(super::RouteTableSnapshot {
            active_probes: Arc::new(vec![Probe {
                state: Arc::new(ReplicaState::default()),
                url: "http://127.0.0.1:8080/ready".into(),
                config: Default::default(),
            }]),
            ..Default::default()
        });
        table.route_snapshot.store(original.clone());
        let state = super::RouteLoadState {
            gated_meta: std::collections::HashMap::from([(
                "signed.example.com".into(),
                super::GatedMeta::from_row("custom:7".into(), None, None, None, None),
            )]),
            ..Default::default()
        };
        assert!(table.assemble_snapshot(state).await.is_err());
        let retained = table.route_snapshot.load_full();
        assert!(Arc::ptr_eq(&original, &retained));
        assert!(Arc::ptr_eq(
            &original.active_probes,
            &retained.active_probes
        ));
        assert_eq!(retained.active_probes.len(), 1);
    }

    /// A reload that fails after the replica state was carried over leaves
    /// the silent-node flags as the served snapshot has them: the watch
    /// compares against the last reload that succeeded, so a flag set by a
    /// failed one would never be cleared by it.
    #[tokio::test]
    async fn a_failed_reload_leaves_the_silent_node_flags_alone() {
        use super::{BackendEntry, BackendType, RouteInfo};
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("gate read failed".into())])
            .into_connection();
        let table = CachedPeerTable::new(Arc::new(db));
        let route = RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    address: "192.0.2.8:32000".into(),
                    container_id: Some("replica-8".into()),
                    container_name: Some("replica-8".into()),
                    direct: None,
                    pinned: None,
                    compose_service: None,
                    node_id: Some(8),
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: None,
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        };
        let BackendType::Upstream { backends, .. } = &route.backend else {
            unreachable!("built as an upstream");
        };
        let served = backends[0].state.clone();
        let mut original = super::RouteTableSnapshot::default();
        original
            .legacy
            .exact
            .insert("shop.example.com".into(), route.clone());
        table.route_snapshot.store(Arc::new(original));
        let state = super::RouteLoadState {
            routes: std::collections::HashMap::from([("shop.example.com".into(), route)]),
            gated_meta: std::collections::HashMap::from([(
                "signed.example.com".into(),
                super::GatedMeta::from_row("custom:7".into(), None, None, None, None),
            )]),
            silent_nodes: vec![8],
            ..Default::default()
        };
        assert!(table.assemble_snapshot(state).await.is_err());
        assert!(
            !served.node_unreachable(),
            "the served replica is not flagged by a reload that was not published"
        );
    }

    const PREVIEW_DOMAIN: &str = "preview.example.com";
    const DISCOVERY_NETWORK: &str = "phase-test-network";

    /// Isolated database, or `None` when Docker is unavailable.
    async fn database_or_skip() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping route-loading phase test: Docker runtime unavailable: {error}");
                None
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        }
    }

    async fn set_preview_domain(
        db: &sea_orm::DatabaseConnection,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let app_settings = temps_config::AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            preview_domain: PREVIEW_DOMAIN.to_string(),
            ..Default::default()
        };
        settings::Entity::insert(settings::ActiveModel {
            id: Set(1),
            data: Set(app_settings.to_json()),
            ..settings::ActiveModel::new()
        })
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(settings::Column::Id)
                .update_column(settings::Column::Data)
                .to_owned(),
        )
        .exec(db)
        .await?;
        Ok(())
    }

    /// A project whose production environment has subdomain `shop-production`
    /// and whose current deployment (slug `shop-abc123`) runs one container
    /// published on host port 9741.
    async fn seed_environment(
        test_db: &TestDBMockOperations,
    ) -> Result<
        (
            temps_entities::projects::Model,
            environments::Model,
            deployments::Model,
        ),
        Box<dyn std::error::Error>,
    > {
        let (project, environment, deployment) = test_db
            .create_test_project_with_domain("shop.example.com")
            .await?;
        let environment = environments::ActiveModel {
            id: Set(environment.id),
            subdomain: Set("shop-production".to_string()),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        let deployment = deployments::ActiveModel {
            id: Set(deployment.id),
            slug: Set("shop-abc123".to_string()),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        test_db
            .create_deployment_container(deployment.id, 3000, Some(9741))
            .await?;
        Ok((project, environment, deployment))
    }

    /// A published status page holding `attached` with a valid certificate,
    /// plus a detached (tombstoned) binding for `tombstone`.
    async fn seed_status_page_hosts(
        db: &sea_orm::DatabaseConnection,
        attached: &str,
        tombstone: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        db.execute_unprepared(&format!(
            "INSERT INTO status_pages (slug, title, is_published, published_at) \
             VALUES ('phase-page', 'Status', TRUE, now());
             INSERT INTO domains (domain, certificate, private_key, status, is_wildcard, \
                                  verification_method, expiration_time, created_at, updated_at) \
             VALUES ('{attached}', 'pem', 'key', 'active', FALSE, 'http-01', \
                     now() + interval '30 days', now(), now());
             INSERT INTO status_page_domains (status_page_id, hostname, domain_id) \
             SELECT sp.id, '{attached}', d.id FROM status_pages sp, domains d \
             WHERE sp.slug = 'phase-page' AND d.domain = '{attached}';
             INSERT INTO status_page_domains (status_page_id, hostname, detached_at) \
             VALUES (NULL, '{tombstone}', now());"
        ))
        .await?;
        Ok(())
    }

    fn deployment_of(table: &CachedPeerTable, host: &str) -> Option<i32> {
        table
            .get_route(host)
            .and_then(|route| route.deployment.as_ref().map(|d| d.id))
    }

    #[tokio::test]
    async fn routing_policy_is_inherited_shared_across_aliases_and_retained_on_reload(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{atomic::Ordering, Arc};
        use temps_entities::deployment_config::{
            ActiveHealthCheck, DeploymentConfig, LoadBalancingConfig, LoadBalancingStrategy,
        };
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        set_preview_domain(test_db.db.as_ref()).await?;
        let (project, _, _) = seed_environment(&test_db).await?;
        temps_entities::projects::ActiveModel {
            id: Set(project.id),
            deployment_config: Set(Some(DeploymentConfig {
                load_balancing: Some(LoadBalancingConfig {
                    strategy: LoadBalancingStrategy::PreferredNodes,
                    preferred_node_ids: vec![7, 0],
                    max_in_flight_per_replica: Some(2),
                    health_check: ActiveHealthCheck {
                        enabled: true,
                        path: Some("/ready".into()),
                        ..Default::default()
                    },
                }),
                ..Default::default()
            })),
            ..Default::default()
        }
        .update(test_db.db.as_ref())
        .await?;
        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;
        let replica = |host: &str| {
            let route = table.get_route(host).expect("environment route");
            let crate::BackendType::Upstream { backends, .. } = route.backend else {
                panic!("upstream");
            };
            backends[0].clone()
        };
        let original = replica("shop-production");
        assert_eq!(original.node_id, None);
        assert_eq!(original.tier, 1);
        assert_eq!(original.capacity, Some(2));
        assert!(original.check_health);
        let alias = replica("shop-production.temps.local");
        assert!(Arc::ptr_eq(&original.state, &alias.state));
        assert_eq!(table.route_snapshot.load().active_probes.len(), 1);
        assert!(table.route_snapshot.load().active_probes[0]
            .url
            .ends_with("/ready"));
        assert!(table
            .snapshot_worker_public_routes(crate::route_table::ShieldPinning::Enforcing)
            .is_empty());
        let selection = table.get_route("shop-production").unwrap().select_backend();
        assert_eq!(original.state.in_flight.load(Ordering::Relaxed), 1);
        table.load_routes().await?;
        assert!(Arc::ptr_eq(
            &original.state,
            &replica("shop-production").state
        ));
        drop(selection);
        assert_eq!(original.state.in_flight.load(Ordering::Relaxed), 0);
        let mut raw_route = table.get_route("shop-production").unwrap();
        if let crate::BackendType::Upstream { backends, .. } = &mut raw_route.backend {
            for backend in backends {
                backend.tier = 0;
                backend.capacity = None;
                backend.check_health = false;
            }
        }
        let private_host = "private.example.com".to_string();
        let state = super::RouteLoadState {
            routes: std::collections::HashMap::from([(private_host.clone(), raw_route)]),
            private_meta: std::collections::HashMap::from([(
                private_host,
                super::PrivateAddress {
                    address_id: "custom:7".into(),
                    range: Some("100.64.0.0/10".into()),
                    node_id: Some(3),
                    listener: Some("100.101.102.103".into()),
                    via: Some("listener".into()),
                    principals: None,
                },
            )]),
            ..Default::default()
        };
        table
            .route_snapshot
            .store(table.assemble_snapshot(state).await?.snapshot);
        let private = table.snapshot_worker_private_routes(3);
        assert_eq!(private.len(), 1);
        assert!(
            !private[0].2,
            "workers must not serve a private route requiring replica policy"
        );
        test_db.cleanup().await?;
        Ok(())
    }

    /// Phase 4 serves an environment's subdomain as-is, under the preview
    /// domain, and under the internal `*.temps.local` name.
    #[tokio::test]
    async fn environment_phase_routes_subdomain_preview_and_internal_hosts(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        set_preview_domain(test_db.db.as_ref()).await?;
        let (project, environment, deployment) = seed_environment(&test_db).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        let preview_host = format!("shop-production.{PREVIEW_DOMAIN}");
        let internal_host = format!("{}.{}.temps.local", environment.slug, project.slug);
        for host in [
            "shop-production",
            preview_host.as_str(),
            internal_host.as_str(),
            // ADR-105 D7: the subdomain alias.
            "shop-production.temps.local",
        ] {
            let route = table
                .get_route(host)
                .unwrap_or_else(|| panic!("phase 4 must route {host}"));
            assert_eq!(route.get_backend_addr(), "127.0.0.1:9741", "{host}");
            assert_eq!(
                route.environment.as_ref().map(|e| e.id),
                Some(environment.id),
                "{host}"
            );
            assert_eq!(deployment_of(&table, host), Some(deployment.id), "{host}");
        }
        assert!(table
            .get_route(&preview_host)
            .is_some_and(|r| r.cert_eligible));
        assert!(
            table
                .get_route(&internal_host)
                .is_some_and(|r| !r.cert_eligible),
            "an internal temps.local name is never on-demand certable"
        );

        // A managed service holding the alias's name takes it: the alias is
        // no longer routed, the environment's two-label name still is.
        test_db
            .db
            .execute(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO dns_name_claims (fqdn, owner_kind, owner_id) \
                 VALUES ('shop-production.temps.local', 'service_role', 3)",
            ))
            .await?;
        table.load_routes().await?;
        assert!(table.get_route("shop-production.temps.local").is_none());
        assert!(table.get_route(&internal_host).is_some());

        test_db.cleanup().await?;
        Ok(())
    }

    /// A replica on a worker whose heartbeat went stale is flagged on the
    /// state requests share, so the proxy passes it over, and is unflagged by
    /// the reload that sees the node back. A node with no heartbeat yet counts
    /// as silent; the control plane's own replica never does.
    #[tokio::test]
    async fn replicas_on_a_silent_node_are_flagged_until_it_is_back(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use sea_orm::ConnectionTrait;
        use sea_orm::QueryFilter;
        use std::sync::Arc;
        use temps_entities::{deployment_containers, nodes};
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        set_preview_domain(test_db.db.as_ref()).await?;
        let (project, environment, deployment) = seed_environment(&test_db).await?;
        let now = chrono::Utc::now();
        for (id, heartbeat) in [
            (7, Some(now)),
            (8, Some(now - chrono::Duration::minutes(10))),
            (9, None),
        ] {
            let mut node = crate::route_sync::tests::test_node(false);
            node.id = id;
            node.name = format!("worker-{id}");
            node.token_hash = format!("token-hash-{id}");
            node.private_address = format!("192.0.2.{id}");
            node.last_heartbeat = heartbeat;
            nodes::ActiveModel::from(node)
                .insert(test_db.db.as_ref())
                .await?;
            deployment_containers::ActiveModel {
                deployment_id: Set(deployment.id),
                node_id: Set(Some(id)),
                container_id: Set(format!("replica-on-node-{id}")),
                container_name: Set(format!("replica-on-node-{id}")),
                container_port: Set(Some(3000)),
                host_port: Set(Some(32000 + id)),
                image_name: Set(Some("test-image:latest".to_string())),
                status: Set(Some("running".to_string())),
                deployed_at: Set(now),
                ..Default::default()
            }
            .insert(test_db.db.as_ref())
            .await?;
        }

        let mut table = CachedPeerTable::new(test_db.db.clone());
        // Watching for longer than the stale threshold.
        table.watching_since = now - chrono::Duration::hours(1);
        table.load_routes().await?;

        let internal_host = format!("{}.{}.temps.local", environment.slug, project.slug);
        let flags = |table: &CachedPeerTable| -> Vec<(Option<i32>, bool)> {
            let route = table
                .get_route(&internal_host)
                .expect("environment is routed");
            let super::BackendType::Upstream { backends, .. } = &route.backend else {
                panic!("an environment routes to its replicas");
            };
            let mut flags: Vec<_> = backends
                .iter()
                .map(|b| (b.node_id, b.state.node_unreachable()))
                .collect();
            flags.sort();
            flags
        };
        assert_eq!(
            flags(&table),
            vec![
                (None, false),
                (Some(7), false),
                (Some(8), true),
                (Some(9), true)
            ]
        );
        assert_eq!(table.silent_node_ids().await?, vec![8, 9]);
        assert_eq!(*table.silent_nodes.lock(), vec![8, 9]);

        // Node 8 sends a heartbeat again.
        nodes::Entity::update_many()
            .col_expr(
                nodes::Column::LastHeartbeat,
                sea_orm::sea_query::Expr::value(Some(chrono::Utc::now())),
            )
            .filter(sea_orm::ColumnTrait::eq(&nodes::Column::Id, 8))
            .exec(test_db.db.as_ref())
            .await?;
        assert_eq!(table.silent_node_ids().await?, vec![9]);
        table.load_routes().await?;
        assert_eq!(
            flags(&table),
            vec![
                (None, false),
                (Some(7), false),
                (Some(8), false),
                (Some(9), true)
            ]
        );

        // A path route kept from the previous snapshot, because its read
        // failed, is flagged like the routes read now. Its target has replica
        // state of its own, so only the marking pass can flag it.
        let mut target = table
            .get_route(&internal_host)
            .expect("environment is routed");
        if let super::BackendType::Upstream { backends, .. } = &mut target.backend {
            for backend in backends.iter_mut() {
                backend.state = Arc::new(crate::replica_policy::ReplicaState::default());
            }
        }
        table.insert_path_routes_for_test(
            environment.id,
            vec![super::PathRoute {
                prefix: "/api".to_string(),
                strip_prefix: false,
                target_service: "api".to_string(),
                target: Some(target),
                sleeping_environment_id: None,
            }],
        );
        let rename = |from: &str, to: &str| {
            sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("ALTER TABLE {from} RENAME TO {to}"),
            )
        };
        test_db
            .db
            .execute(rename(
                "project_group_routes",
                "project_group_routes_unreadable",
            ))
            .await?;
        table.load_routes().await?;
        test_db
            .db
            .execute(rename(
                "project_group_routes_unreadable",
                "project_group_routes",
            ))
            .await?;
        let carried = table
            .route_snapshot
            .load()
            .path_routes
            .get(&environment.id)
            .cloned()
            .expect("the path route is kept when its read fails");
        let Some(super::BackendType::Upstream { backends, .. }) =
            carried[0].target.as_ref().map(|target| &target.backend)
        else {
            panic!("the kept path route targets the environment's replicas");
        };
        let mut carried_flags: Vec<_> = backends
            .iter()
            .map(|b| (b.node_id, b.state.node_unreachable()))
            .collect();
        carried_flags.sort();
        assert_eq!(
            carried_flags,
            vec![
                (None, false),
                (Some(7), false),
                (Some(8), false),
                (Some(9), true)
            ]
        );

        // Right after a restart no node is silent yet: heartbeats were not
        // being recorded while the process was down. The process-wide epoch
        // may have been set long ago by another test: the restart is
        // simulated with an explicit one.
        let mut restarted = CachedPeerTable::new(test_db.db.clone());
        restarted.watching_since = chrono::Utc::now();
        assert!(restarted.silent_node_ids().await?.is_empty());

        test_db.cleanup().await?;
        Ok(())
    }

    /// Phase 5 gives every active deployment its fallback hostname, which is
    /// never on-demand certable.
    #[tokio::test]
    async fn active_deployment_phase_routes_the_deployment_fallback_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        set_preview_domain(test_db.db.as_ref()).await?;
        let (project, _environment, deployment) = seed_environment(&test_db).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        let fallback = format!("shop-abc123.{PREVIEW_DOMAIN}");
        let route = table
            .get_route(&fallback)
            .expect("phase 5 must route the deployment fallback hostname");
        assert_eq!(route.get_backend_addr(), "127.0.0.1:9741");
        assert_eq!(route.project.as_ref().map(|p| p.id), Some(project.id));
        assert_eq!(deployment_of(&table, &fallback), Some(deployment.id));
        assert!(!route.cert_eligible);

        test_db.cleanup().await?;
        Ok(())
    }

    /// Phase 7 reserves a hostname attached to a status page, dropping the
    /// project route an earlier phase put on it, and records a tombstone that
    /// nothing else claims.
    #[tokio::test]
    async fn status_page_phase_reserves_attached_hostnames_over_project_routes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        seed_environment(&test_db).await?;
        custom_routes::ActiveModel {
            domain: Set("status.example.com".to_string()),
            host: Set("8.8.8.8".to_string()),
            port: Set(8080),
            enabled: Set(true),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await?;
        seed_status_page_hosts(
            test_db.db.as_ref(),
            "status.example.com",
            "old-status.example.com",
        )
        .await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        assert!(
            table.get_route("status.example.com").is_none(),
            "a status-page hostname drops the project route on it"
        );
        let attached = table
            .status_page_host("status.example.com")
            .expect("an attached hostname is served by its status page");
        assert_eq!(attached.slug.as_deref(), Some("phase-page"));
        let tombstone = table
            .status_page_host("old-status.example.com")
            .expect("an unclaimed tombstone answers 404");
        assert_eq!(tombstone.slug, None);

        test_db.cleanup().await?;
        Ok(())
    }

    /// Phase 8: with on-demand TLS on, the preview of a port that was asked for
    /// may get a certificate while its sandbox exists. It gains no route.
    #[tokio::test]
    async fn preview_phase_admits_the_asked_for_ports_of_sandboxes_that_exist(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        db.execute_unprepared(
            "INSERT INTO sandboxes (id, public_id, name, status) VALUES \
             (9101, 'sbx_00000000000000aa', 'live', 'running'), \
             (9102, 'sbx_00000000000000bb', 'gone', 'destroyed'); \
             INSERT INTO sandbox_preview_hosts (sandbox_id, port) VALUES \
             (9101, 3000), (9102, 3000);",
        )
        .await?;
        let base = temps_core::public_hostname::base_domain(PREVIEW_DOMAIN);
        let live = format!("ws-00000000000000aa-3000.{base}");

        let table = CachedPeerTable::new(test_db.db.clone());
        for enabled in [false, true] {
            db.execute_unprepared(&format!(
                "UPDATE settings SET data = (data::jsonb || \
                 '{{\"on_demand_tls\": {{\"enabled\": {enabled}}}}}'::jsonb)::json"
            ))
            .await?;
            table.load_routes().await?;
            assert_eq!(table.is_preview_cert_host(&live), enabled);
        }
        assert!(table.cert_eligible_hosts().contains(&live));
        assert!(table.get_route(&live).is_none());
        for refused in [
            format!("ws-00000000000000aa-3001.{base}"),
            format!("ws-00000000000000bb-3000.{base}"),
        ] {
            assert!(!table.is_preview_cert_host(&refused), "{refused}");
        }

        test_db.cleanup().await?;
        Ok(())
    }

    /// One rebuild with rows for the first seven phases: each phase's hosts land in
    /// the same snapshot.
    #[tokio::test]
    async fn every_loading_phase_contributes_to_one_rebuild(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (project, environment, deployment) = seed_environment(&test_db).await?;

        // Phase 1: an environment domain.
        environment_domains::ActiveModel {
            domain: Set("env-domain.example.com".to_string()),
            environment_id: Set(environment.id),
            ..Default::default()
        }
        .insert(db)
        .await?;
        // Phase 2: an operator custom route.
        custom_routes::ActiveModel {
            domain: Set("operator.example.com".to_string()),
            host: Set("8.8.4.4".to_string()),
            port: Set(8081),
            enabled: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await?;
        // Phase 3: a project custom domain.
        project_custom_domains::ActiveModel {
            domain: Set("custom.example.com".to_string()),
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            status: Set("active".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        // Phase 6: a Traefik-discovered route on the watched network.
        temps_entities::traefik_discovered_routes::ActiveModel {
            host: Set("discovered.example.com".to_string()),
            router_name: Set("app".to_string()),
            target_container_id: Set("whoami-id".to_string()),
            target_container_name: Set("whoami".to_string()),
            target_port: Set(8000),
            target_host_port: Set(Some(18000)),
            network: Set(DISCOVERY_NETWORK.to_string()),
            tls: Set(false),
            enabled: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await?;
        // Phase 7: a status-page hostname and a tombstone.
        seed_status_page_hosts(db, "status.example.com", "old.example.com").await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.set_traefik_discovery_network(Some(DISCOVERY_NETWORK.to_string()));
        let sleeping = table.load_routes().await?;
        assert!(sleeping.is_empty());

        // Phases 1, 3, 4 and 5 route to the environment's deployment.
        for host in [
            "env-domain.example.com".to_string(),
            "custom.example.com".to_string(),
            "shop-production".to_string(),
            format!("shop-production.{PREVIEW_DOMAIN}"),
            format!("shop-abc123.{PREVIEW_DOMAIN}"),
        ] {
            assert_eq!(deployment_of(&table, &host), Some(deployment.id), "{host}");
        }
        // Phase 2.
        assert_eq!(
            table
                .get_route("operator.example.com")
                .map(|r| r.get_backend_addr()),
            Some("8.8.4.4:8081".to_string())
        );
        // Phase 6.
        let discovered = table
            .get_route("discovered.example.com")
            .expect("phase 6 must route the discovered host");
        assert!(discovered.deployment.is_none());
        // Phase 7.
        assert_eq!(
            table
                .status_page_host("status.example.com")
                .and_then(|r| r.slug)
                .as_deref(),
            Some("phase-page")
        );
        assert!(table.status_page_host("old.example.com").is_some());
        // ADR-107 D4: a control-plane tunnel publishes the published status
        // page beside the routes, never the tombstone.
        let control_plane = table.control_plane_public_hostnames();
        assert!(
            control_plane.contains(&"status.example.com".to_string()),
            "{control_plane:?}"
        );
        assert!(
            control_plane.contains(&"env-domain.example.com".to_string()),
            "{control_plane:?}"
        );
        assert!(
            !control_plane.contains(&"old.example.com".to_string()),
            "{control_plane:?}"
        );
        assert!(table.has_loaded());

        test_db.cleanup().await?;
        Ok(())
    }

    // ---- operator custom routes never displace platform hostnames --------

    async fn insert_custom_route(
        db: &sea_orm::DatabaseConnection,
        domain: &str,
        host: &str,
        port: i32,
        route_type: RouteType,
    ) -> Result<(), Box<dyn std::error::Error>> {
        custom_routes::ActiveModel {
            domain: Set(domain.to_string()),
            host: Set(host.to_string()),
            port: Set(port),
            enabled: Set(true),
            route_type: Set(route_type),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }

    /// A custom route written for an environment's generated hostname, or for
    /// the bare label it is stored under, must not take it over.
    #[tokio::test]
    async fn a_custom_route_cannot_take_an_environments_generated_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (_, _, deployment) = seed_environment(&test_db).await?;

        let generated = format!("shop-production.{PREVIEW_DOMAIN}");
        for domain in [generated.as_str(), "shop-production"] {
            insert_custom_route(db, domain, "8.8.8.8", 8080, RouteType::Http).await?;
        }
        insert_custom_route(db, &generated, "8.8.4.4", 8443, RouteType::Tls).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        for host in [generated.as_str(), "shop-production"] {
            assert_eq!(deployment_of(&table, host), Some(deployment.id), "{host}");
            assert_eq!(
                table
                    .get_route_by_host(host)
                    .and_then(|route| route.deployment.as_ref().map(|d| d.id)),
                Some(deployment.id),
                "{host} must keep serving the environment through the Host lookup"
            );
        }
        assert!(
            table.get_route_by_sni(&generated).is_none(),
            "a TLS passthrough route must not capture the environment's SNI"
        );

        test_db.cleanup().await?;
        Ok(())
    }

    /// An environment's stored address is its own even while nothing is
    /// deployed to it: a custom route for that name is not served.
    #[tokio::test]
    async fn a_custom_route_cannot_take_an_undeployed_environments_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (_, environment, _) = seed_environment(&test_db).await?;
        environments::ActiveModel {
            id: Set(environment.id),
            current_deployment_id: Set(None),
            ..Default::default()
        }
        .update(db)
        .await?;
        environment_domains::ActiveModel {
            domain: Set("draft.example.net".to_string()),
            environment_id: Set(environment.id),
            ..Default::default()
        }
        .insert(db)
        .await?;
        insert_custom_route(db, "draft.example.net", "8.8.8.8", 8080, RouteType::Http).await?;
        insert_custom_route(db, "draft.example.net", "8.8.4.4", 8443, RouteType::Tls).await?;
        // A TLS wildcard covering it must not take it either.
        insert_custom_route(db, "*.example.net", "8.8.4.4", 8443, RouteType::Tls).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        assert!(
            table.get_route_by_host("draft.example.net").is_none(),
            "an undeployed environment's hostname must not be served by a custom route"
        );
        assert!(table.get_route_by_sni("draft.example.net").is_none());
        assert!(
            table.get_route_by_sni("unclaimed.example.net").is_some(),
            "a name nothing else serves still uses the wildcard"
        );

        test_db.cleanup().await?;
        Ok(())
    }

    /// A reload during which a custom route's upstream name cannot be
    /// resolved keeps the addresses the name was last checked with, so an
    /// unrelated route change does not take a working route down.
    #[tokio::test]
    async fn a_reload_keeps_the_checked_addresses_of_a_name_it_cannot_resolve(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        // `.invalid` never resolves, standing in for a resolver outage.
        insert_custom_route(
            db,
            "kept.example.net",
            "upstream.invalid",
            8080,
            RouteType::Http,
        )
        .await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;
        // As if an earlier reload or refresh had resolved and checked it.
        let pin = match &table
            .get_route_by_host("kept.example.net")
            .expect("route")
            .backend
        {
            crate::BackendType::Upstream { backends, .. } => {
                backends[0].pinned.clone().expect("pinned")
            }
            crate::BackendType::StaticDir { .. } => panic!("not an upstream"),
        };
        pin.apply_for_test(Ok(vec!["8.8.8.8:8080".parse()?]));

        // An unrelated route change triggers a reload.
        insert_custom_route(db, "other.example.net", "8.8.4.4", 8080, RouteType::Http).await?;
        table.load_routes().await?;

        let selection = table
            .get_route_by_host("kept.example.net")
            .expect("route")
            .select_backend();
        assert_eq!(selection.address, "8.8.8.8:8080");
        assert!(selection.refused.is_none(), "{selection:?}");

        test_db.cleanup().await?;
        Ok(())
    }

    /// A project's custom domain belongs to the project before anything is
    /// deployed to it: an operator custom route for the same name, or a TLS
    /// wildcard over it, does not take it in the meantime.
    #[tokio::test]
    async fn a_custom_route_cannot_take_an_undeployed_projects_custom_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (project, environment, _) = seed_environment(&test_db).await?;
        environments::ActiveModel {
            id: Set(environment.id),
            current_deployment_id: Set(None),
            ..Default::default()
        }
        .update(db)
        .await?;
        project_custom_domains::ActiveModel {
            domain: Set("shop.example.org".to_string()),
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            status: Set("active".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        insert_custom_route(db, "shop.example.org", "8.8.8.8", 8080, RouteType::Http).await?;
        insert_custom_route(db, "*.example.org", "8.8.4.4", 8443, RouteType::Tls).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        assert!(
            table.get_route_by_host("shop.example.org").is_none(),
            "an undeployed project's custom domain must not be served by a custom route"
        );
        assert!(table.get_route_by_sni("shop.example.org").is_none());
        assert!(
            table.get_route_by_sni("other.example.org").is_some(),
            "a name nothing else serves still uses the wildcard"
        );

        test_db.cleanup().await?;
        Ok(())
    }

    /// A TLS wildcard custom route passes through names nothing else serves,
    /// but never a project's or environment's exact hostname under it.
    #[tokio::test]
    async fn a_tls_wildcard_custom_route_does_not_take_an_exact_platform_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (project, environment, deployment) = seed_environment(&test_db).await?;
        project_custom_domains::ActiveModel {
            domain: Set("store.example.org".to_string()),
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            status: Set("active".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        insert_custom_route(db, "*.example.org", "8.8.4.4", 8443, RouteType::Tls).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        assert!(
            table.get_route_by_sni("store.example.org").is_none(),
            "the project's own hostname must not be passed through to the wildcard"
        );
        assert_eq!(
            table
                .resolve_route_for_sni("store.example.org")
                .and_then(|route| route.deployment.as_ref().map(|d| d.id)),
            Some(deployment.id)
        );
        assert_eq!(
            table
                .get_route_by_sni("other.example.org")
                .map(|route| route.get_backend_addr()),
            Some("8.8.4.4:8443".to_string()),
            "a name nothing else serves still uses the wildcard"
        );

        test_db.cleanup().await?;
        Ok(())
    }

    /// An HTTP and a TLS custom route for the same name both load: placing
    /// the first must not make the second look like a platform hostname.
    #[tokio::test]
    async fn http_and_tls_custom_routes_for_one_name_both_load(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        insert_custom_route(db, "dual.example.net", "8.8.8.8", 8080, RouteType::Http).await?;
        insert_custom_route(db, "dual.example.net", "8.8.4.4", 8443, RouteType::Tls).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        assert_eq!(
            table
                .get_route_by_sni("dual.example.net")
                .map(|route| route.get_backend_addr()),
            Some("8.8.4.4:8443".to_string())
        );
        assert!(table.get_route_by_host("dual.example.net").is_some());

        test_db.cleanup().await?;
        Ok(())
    }

    /// A custom route upstream named by hostname is never handed to the proxy
    /// as that name: the proxy would resolve it again when it connects, and
    /// that second answer was never checked. A name with no checked address
    /// (here one that cannot resolve, kept so a resolver hiccup does not drop
    /// the route) is refused instead of dialled. A literal is dialled as is.
    #[tokio::test]
    async fn a_custom_route_upstream_name_is_never_dialled_unchecked(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        // `.invalid` never resolves (RFC 2606).
        insert_custom_route(
            db,
            "named.example.net",
            "upstream.invalid",
            8080,
            RouteType::Http,
        )
        .await?;
        insert_custom_route(db, "literal.example.net", "8.8.8.8", 8080, RouteType::Http).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        let named = table
            .get_route_by_host("named.example.net")
            .expect("the route is kept while its upstream cannot be checked")
            .select_backend();
        assert!(
            named.refused.is_some(),
            "an unchecked name must not be dialled: {named:?}"
        );

        let literal = table
            .get_route_by_host("literal.example.net")
            .expect("literal route")
            .select_backend();
        assert_eq!(literal.address, "8.8.8.8:8080");
        assert!(literal.refused.is_none());

        test_db.cleanup().await?;
        Ok(())
    }

    /// A project custom domain stored with capitals is indexed by its
    /// normalised name, so it is found by lookups and still outranks an
    /// operator route for the same name.
    #[tokio::test]
    async fn a_mixed_case_project_custom_domain_keeps_its_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (project, environment, deployment) = seed_environment(&test_db).await?;
        project_custom_domains::ActiveModel {
            domain: Set("Mixed.Example.com".to_string()),
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            status: Set("active".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        insert_custom_route(db, "mixed.example.com", "8.8.8.8", 8080, RouteType::Http).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        assert_eq!(
            table
                .get_route_by_host("mixed.example.com")
                .and_then(|route| route.deployment.as_ref().map(|d| d.id)),
            Some(deployment.id)
        );

        test_db.cleanup().await?;
        Ok(())
    }

    /// A project's custom domain and an environment domain keep their host
    /// when a custom route names the same one.
    #[tokio::test]
    async fn a_custom_route_cannot_take_a_project_custom_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (project, environment, deployment) = seed_environment(&test_db).await?;

        project_custom_domains::ActiveModel {
            domain: Set("custom.example.com".to_string()),
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            status: Set("active".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        environment_domains::ActiveModel {
            domain: Set("env-domain.example.com".to_string()),
            environment_id: Set(environment.id),
            ..Default::default()
        }
        .insert(db)
        .await?;
        for domain in ["custom.example.com", "env-domain.example.com"] {
            insert_custom_route(db, domain, "8.8.8.8", 8080, RouteType::Http).await?;
        }
        // An unrelated operator route still loads.
        insert_custom_route(db, "operator.example.com", "8.8.8.8", 8080, RouteType::Http).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        for host in ["custom.example.com", "env-domain.example.com"] {
            assert_eq!(
                table
                    .get_route_by_host(host)
                    .and_then(|route| route.deployment.as_ref().map(|d| d.id)),
                Some(deployment.id),
                "{host}"
            );
        }
        assert_eq!(
            table
                .get_route_by_host("operator.example.com")
                .map(|route| route.get_backend_addr()),
            Some("8.8.8.8:8080".to_string())
        );

        test_db.cleanup().await?;
        Ok(())
    }

    /// Existing rows resume serving, and a later generated address takes
    /// precedence over both the custom backend and its redirect.
    #[tokio::test]
    async fn a_project_custom_domain_cannot_take_a_generated_hostname(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        let (_, environment, deployment) = seed_environment(&test_db).await?;

        environment_domains::ActiveModel {
            domain: Set("env-domain.example.com".to_string()),
            environment_id: Set(environment.id),
            ..Default::default()
        }
        .insert(db)
        .await?;

        let (project, custom_env, custom_deployment) = test_db
            .create_test_project_with_domain("custom-owner.example.org")
            .await?;
        test_db
            .create_deployment_container(custom_deployment.id, 3000, Some(9742))
            .await?;
        let generated = format!("shop-production.{PREVIEW_DOMAIN}");
        let unclaimed = format!("api.{PREVIEW_DOMAIN}");
        let bare = format!("bare.{PREVIEW_DOMAIN}");
        // Mixed case and a trailing dot are the same name.
        let refused = [
            generated.clone(),
            bare.clone(),
            "tunnel.example.org".into(),
            format!("shop-abc123.{PREVIEW_DOMAIN}"),
            format!("*.{PREVIEW_DOMAIN}"),
            PREVIEW_DOMAIN.to_owned(),
            "console.example.com".to_owned(),
            "Env-Domain.example.com.".to_string(),
        ];
        for domain in &refused {
            project_custom_domains::ActiveModel {
                domain: Set(domain.clone()),
                project_id: Set(project.id),
                environment_id: Set(custom_env.id),
                status: Set("active".to_string()),
                redirect_to: Set(Some("https://elsewhere.example.net".to_string())),
                status_code: Set(Some(301)),
                ..Default::default()
            }
            .insert(db)
            .await?;
        }
        project_custom_domains::ActiveModel {
            domain: Set(unclaimed.clone()),
            project_id: Set(project.id),
            environment_id: Set(custom_env.id),
            status: Set("active".to_string()),
            redirect_to: Set(Some("https://elsewhere.example.net".to_string())),
            status_code: Set(Some(301)),
            ..Default::default()
        }
        .insert(db)
        .await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        // Before either generated address exists the custom rows serve normally.
        for host in [bare.as_str(), "tunnel.example.org"] {
            assert!(table
                .get_route_by_host(host)
                .is_some_and(|route| route.redirect_to.is_some()));
        }
        let connector = temps_entities::ingress_connectors::ActiveModel {
            name: Set("test-tunnel".into()),
            provider: Set("cloudflare_tunnel".into()),
            domain: Set("example.org".into()),
            ..Default::default()
        }
        .insert(db)
        .await?;
        for (domain, tunnel) in [("BaRe", None), ("TUNNEL.example.org.", Some(connector.id))] {
            environment_domains::ActiveModel {
                domain: Set(domain.into()),
                environment_id: Set(environment.id),
                generated_by_connector_id: Set(tunnel),
                ..Default::default()
            }
            .insert(db)
            .await?;
        }
        table.load_routes().await?;
        let fallback = format!("shop-abc123.{PREVIEW_DOMAIN}");
        for host in [
            generated.as_str(),
            fallback.as_str(),
            bare.as_str(),
            "tunnel.example.org",
            "env-domain.example.com",
        ] {
            let route = table
                .get_route_by_host(host)
                .unwrap_or_else(|| panic!("{host} keeps its generated route"));
            assert_eq!(route.deployment.as_ref().map(|d| d.id), Some(deployment.id));
            assert!(
                route.redirect_to.is_none(),
                "{host} must not be redirected by a project custom domain"
            );
        }
        assert!(
            table.get_route_by_host(PREVIEW_DOMAIN).is_none(),
            "the preview apex is reserved"
        );
        assert_eq!(
            table
                .get_route_by_host(&unclaimed)
                .and_then(|route| route.redirect_to.clone())
                .as_deref(),
            Some("https://elsewhere.example.net"),
            "an ordinary custom domain still routes"
        );
        let kept = project_custom_domains::Entity::find().all(db).await?;
        assert_eq!(
            kept.len(),
            refused.len() + 1,
            "refused rows are kept, never deleted"
        );

        test_db.cleanup().await?;
        Ok(())
    }

    /// Rows the current rules refuse are skipped, not served and not deleted.
    #[tokio::test]
    async fn custom_routes_the_rules_refuse_are_skipped_and_kept(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;

        let refused = [
            // Upstreams that must never be a destination.
            ("loopback.example.com", "127.0.0.1", 8080),
            ("private.example.com", "10.0.0.5", 8080),
            ("metadata.example.com", "169.254.169.254", 80),
            ("named-loopback.example.com", "localhost", 8080),
            ("bad-port.example.com", "8.8.8.8", 70000),
            ("not-a-host.example.com", "http://8.8.8.8", 80),
            // Names the platform owns, even though nothing serves them yet.
            ("unclaimed.preview.example.com", "8.8.8.8", 8080),
            ("console.example.com", "8.8.8.8", 8080),
            // Not a hostname at all.
            ("bad host.example.com", "8.8.8.8", 8080),
        ];
        for (domain, host, port) in refused {
            insert_custom_route(db, domain, host, port, RouteType::Http).await?;
        }
        insert_custom_route(db, "fine.example.com", "8.8.8.8", 8080, RouteType::Http).await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        table.load_routes().await?;

        for (domain, _, _) in refused {
            assert!(
                table.get_route_by_host(domain).is_none(),
                "{domain} must not be served"
            );
        }
        assert!(table.get_route_by_host("fine.example.com").is_some());

        let kept = custom_routes::Entity::find().all(db).await?.len();
        assert_eq!(kept, refused.len() + 1, "skipped rows are never deleted");

        test_db.cleanup().await?;
        Ok(())
    }

    /// A private destination the operator explicitly trusts loads again.
    #[tokio::test]
    async fn a_trusted_private_network_lets_a_private_upstream_load(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(database) = database_or_skip().await else {
            return Ok(());
        };
        let test_db = TestDBMockOperations::new(database.db.clone()).await?;
        let db = test_db.db.as_ref();
        set_preview_domain(db).await?;
        // The trusted list is process-wide: trust one address no other test
        // routes to, and restore the previous list afterwards.
        let previous = temps_core::url_validation::trusted_private_networks();
        temps_core::url_validation::set_trusted_private_networks(vec![
            temps_core::url_validation::parse_trusted_private_network("172.30.99.7")?,
        ]);
        insert_custom_route(db, "lan.example.com", "172.30.99.7", 8080, RouteType::Http).await?;
        insert_custom_route(
            db,
            "other-lan.example.com",
            "172.30.99.8",
            8080,
            RouteType::Http,
        )
        .await?;

        let table = CachedPeerTable::new(test_db.db.clone());
        let loaded = table.load_routes().await;
        temps_core::url_validation::set_trusted_private_networks(previous.to_vec());
        loaded?;

        assert_eq!(
            table
                .get_route_by_host("lan.example.com")
                .map(|route| route.get_backend_addr()),
            Some("172.30.99.7:8080".to_string())
        );
        assert!(
            table.get_route_by_host("other-lan.example.com").is_none(),
            "only the trusted address is let through"
        );

        test_db.cleanup().await?;
        Ok(())
    }
}
