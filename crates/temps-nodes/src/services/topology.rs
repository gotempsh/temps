// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which roles this installation runs on which machines (ADR-134).
//!
//! One statement for the console and the CLI: where the console, the public
//! proxy, the installation key and the database credentials are, and whether
//! applications and builds are placed on that same machine. It reports the
//! layout as it is; it does not grade it.
//!
//! It keeps what it knows apart from what it does not. The serve profile
//! decides where *new* workloads go, so that is what is reported: containers
//! started on the control plane before a profile change are not looked for.
//! A joined worker is inventory; whether it can take work now is a separate
//! count, by the scheduler's own rules. The kind of address the database is
//! reached at is reported as that, not as the machine PostgreSQL runs on.
//!
//! Bounded: workers are counted by role (the node list shows each one), and
//! at most [`MAX_PROXIES`] separate proxy processes are named. Two reads per
//! call, the columns of each node row placement depends on and the live proxy
//! host names. It is read when an operator opens the page, never on a request path.

use std::sync::Arc;

use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, Statement,
};
use serde::Serialize;
use temps_core::topology::{ControlPlaneProcess, DatabaseAddress, KeyMaterialSource};
use temps_core::{LocalWorkloadPolicy, UtcDateTime};
use temps_entities::nodes::{self, PLACEMENT_HEARTBEAT_THRESHOLD_SECS};
use utoipa::ToSchema;

use super::node_scheduler::{BUILDER_NODE_ROLE, NODE_ROLE_LABEL};
use temps_core::node_labels::DEDICATED_NODE_ROLE;

/// Where the documented layouts and what each protects are described.
pub const TOPOLOGY_DOCS_URL: &str = "https://temps.sh/docs/multi-node#trust-boundaries";

/// A separate proxy process whose heartbeat is older than this has stopped.
/// Several of its 2-second heartbeat intervals, as the route confirmation
/// wait uses.
const PROXY_LIVENESS_WINDOW_SECS: i64 = 15;

/// Most separate proxy processes named in one status.
pub const MAX_PROXIES: u64 = 20;

/// Nodes read per query when counting workers, so the memory one status
/// takes does not grow with the number of nodes.
const NODE_PAGE_SIZE: u64 = 500;

/// `nodes.role` of the control plane's own row, which is not a worker.
const CONTROL_PLANE_NODE_ROLE: &str = "control-plane";

#[derive(Debug, thiserror::Error)]
pub enum TopologyError {
    #[error("Could not {operation} for the topology status: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },
}

/// The shape of the installation, by where new workloads are placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TopologyLayout {
    /// The control plane takes workloads and no worker that could has joined.
    /// An edge may have; it runs no workloads.
    SingleHost,
    /// Workers for applications or builds have joined, and the control plane
    /// takes workloads too.
    WorkersAndControlPlane,
    /// New workloads are placed on workers only (`--profile control-plane`).
    /// Containers already on the control plane are not accounted for.
    WorkersOnly,
}

/// Whether applications, builds and managed services are placed on the
/// machine that holds the installation key and the database credentials.
///
/// This is the placement policy, not a check of what runs there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControlPlaneWorkloads {
    /// New workloads can be placed on it.
    PlacedHere,
    /// No new workload is placed on it. Containers started on it before are
    /// neither stopped nor looked for, so this does not say that none run.
    NotPlacedExistingUnchecked,
}

/// Something a machine does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TopologyRole {
    /// The console and the administrative API.
    ConsoleApi,
    /// The public receivers: analytics, error and telemetry ingest, webhooks.
    PublicIngest,
    /// The proxy that takes public HTTP and HTTPS traffic.
    PublicProxy,
    /// Holds the installation key and the database credentials.
    KeyMaterial,
    /// Takes new applications and managed services.
    Workloads,
    /// Takes new image builds from source.
    Builds,
}

/// Where the control plane read the installation key from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum KeyMaterialLocation {
    /// A file in the data directory.
    DataDirectory,
    /// A file the process environment names, such as a mounted secret.
    InjectedFile,
    /// The process environment itself.
    Environment,
    /// This process did not report it.
    Unknown,
}

/// The kind of address the control plane reaches its database at. It does not
/// say which machine PostgreSQL runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseAddressKind {
    /// A loopback address or a Unix socket: a database on this machine, or a
    /// forward to one elsewhere.
    LocalAddress,
    /// Another address: another machine, or a container on this one.
    OtherAddress,
    /// This process did not report it.
    Unknown,
}

/// Which process takes public traffic on the control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PublicProxyPlacement {
    /// The control-plane process itself (`temps serve`).
    InProcess,
    /// A separate `temps proxy` process that is reporting.
    SeparateProcess,
    /// A separate `temps proxy` is expected and none is reporting.
    NotReporting,
    /// This process did not report it.
    Unknown,
}

/// The control plane's machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ControlPlaneMachine {
    /// What this machine does.
    pub roles: Vec<TopologyRole>,
    pub key_material: KeyMaterialLocation,
    pub database_address: DatabaseAddressKind,
    pub public_proxy: PublicProxyPlacement,
}

/// A separate `temps proxy` process (split topology).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProxyMachine {
    /// The host name the process reported.
    pub hostname: String,
    /// Whether it reported the same host name as the control plane. `None`
    /// when the control plane's own host name is unknown. A host name is not
    /// a machine identity (two machines can share one, and containers on one
    /// machine report different ones), so this is never taken as proof that
    /// the proxy runs on the control plane's machine.
    pub shares_control_plane_host_name: Option<bool>,
    /// A separate proxy reads the database and the installation key like the
    /// control plane does, so its machine holds them too.
    pub holds_key_material: bool,
}

/// Worker nodes, counted by what they are for and by what they can take now.
/// The node list names each one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct WorkerRoles {
    /// Every joined worker, whatever its state.
    pub total: u32,
    /// Workers whose status is `active`.
    pub active: u32,
    /// Joined workers that are for applications, whatever their state.
    pub applications: u32,
    /// Joined build-only nodes (`temps.sh/role=builder`), whatever their state.
    pub builders: u32,
    /// Workers any deployment can be placed on now, by the scheduler's rules:
    /// active, a recent heartbeat, not dedicated, and nothing blocking
    /// placement.
    pub accepting_applications: u32,
    /// How many of `accepting_applications` reported an architecture images
    /// can be built for. Only words the summary; not part of the response.
    #[serde(skip)]
    #[schema(ignore)]
    applications_that_build: u32,
    /// How many of `accepting_dedicated` reported an architecture images can
    /// be built for. Only words the summary; not part of the response.
    #[serde(skip)]
    #[schema(ignore)]
    dedicated_that_build: u32,
    /// Dedicated nodes (`temps.sh/role=dedicated`) that can take work now, by
    /// the same rules, but only from environments that select them.
    pub accepting_dedicated: u32,
    /// Build-only nodes a build can be placed on now, by the same rules.
    pub accepting_builds: u32,
    /// Dedicated edges (`temps.sh/role=edge`): public traffic, no workloads.
    pub edges: u32,
    /// Workers an administrator turned public ingress on for.
    pub public_ingress: u32,
}

/// Which roles this installation runs on which machines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct TopologyStatus {
    pub layout: TopologyLayout,
    /// The layout in one or two plain sentences.
    #[schema(
        example = "Applications and builds are placed on the same machine as the console, the database credentials and the installation key."
    )]
    pub summary: String,
    pub control_plane_workloads: ControlPlaneWorkloads,
    /// The serve profile: `full` or `control-plane`.
    #[schema(example = "full")]
    pub profile: String,
    pub control_plane: ControlPlaneMachine,
    /// Separate proxy processes that are reporting, at most 20.
    pub proxies: Vec<ProxyMachine>,
    pub workers: WorkerRoles,
    /// Where the layouts and what each protects are documented.
    #[schema(example = "https://temps.sh/docs/multi-node#trust-boundaries")]
    pub docs_url: String,
}

/// The columns of a node the status reads.
#[derive(Debug, Clone, FromQueryResult)]
struct NodeRoleRow {
    id: i32,
    role: String,
    status: String,
    labels: serde_json::Value,
    public_ingress_enabled: bool,
    last_heartbeat: Option<UtcDateTime>,
    architecture: Option<String>,
    private_address: String,
    mesh_wg_address: Option<String>,
    capacity: serde_json::Value,
}

impl NodeRoleRow {
    /// Whether the scheduler considers this node at all: active, with a
    /// heartbeat since `heartbeat_cutoff` (as `NodeService::list_active`).
    fn is_live(&self, heartbeat_cutoff: UtcDateTime) -> bool {
        self.status == "active"
            && self
                .last_heartbeat
                .is_some_and(|heartbeat| heartbeat >= heartbeat_cutoff)
    }

    /// Whether nothing blocks placing a deployment on it, as
    /// `NodeScheduler::scheduling_capability` decides.
    fn can_host_deployments(&self) -> bool {
        nodes::placement_block_of(
            &self.private_address,
            self.mesh_wg_address.as_deref(),
            &self.capacity,
        )
        .is_none()
    }

    /// Whether it reported an architecture images can be built for, as the
    /// scheduler requires of a build-only node and a build requires of the
    /// worker it is for.
    fn can_build(&self) -> bool {
        self.architecture
            .as_deref()
            .is_some_and(temps_deployer::platform::is_buildable_platform)
    }
}

pub struct TopologyService {
    db: Arc<DatabaseConnection>,
    policy: Arc<LocalWorkloadPolicy>,
    /// `None` when the bootstrap registered no process facts (an embedded or
    /// test context); every fact it would give is then reported as unknown.
    process: Option<Arc<ControlPlaneProcess>>,
}

impl TopologyService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        policy: Arc<LocalWorkloadPolicy>,
        process: Option<Arc<ControlPlaneProcess>>,
    ) -> Self {
        Self {
            db,
            policy,
            process,
        }
    }

    pub async fn status(&self) -> Result<TopologyStatus, TopologyError> {
        let workers = self.worker_roles().await?;
        // Read whatever this process does: a separate `temps proxy` can run
        // beside a console that serves traffic itself, and its machine holds
        // the installation key all the same. Only a separate proxy process
        // writes these heartbeats, so a single process lists none.
        let proxy_hosts = self.live_proxy_hosts().await?;
        Ok(describe(
            &self.policy,
            self.process.as_deref(),
            workers,
            proxy_hosts,
        ))
    }

    /// Counts the workers by role, reading the nodes in pages ordered by ID
    /// so only one page is held in memory at a time.
    async fn worker_roles(&self) -> Result<WorkerRoles, TopologyError> {
        let mut workers = WorkerRoles::default();
        let heartbeat_cutoff =
            chrono::Utc::now() - chrono::Duration::seconds(PLACEMENT_HEARTBEAT_THRESHOLD_SECS);
        let mut after_id = i32::MIN;
        loop {
            let rows = nodes::Entity::find()
                .select_only()
                .column(nodes::Column::Id)
                .column(nodes::Column::Role)
                .column(nodes::Column::Status)
                .column(nodes::Column::Labels)
                .column(nodes::Column::PublicIngressEnabled)
                .column(nodes::Column::LastHeartbeat)
                .column(nodes::Column::Architecture)
                .column(nodes::Column::PrivateAddress)
                .column(nodes::Column::MeshWgAddress)
                .column(nodes::Column::Capacity)
                .filter(nodes::Column::Id.gt(after_id))
                .order_by_asc(nodes::Column::Id)
                .limit(NODE_PAGE_SIZE)
                .into_model::<NodeRoleRow>()
                .all(self.db.as_ref())
                .await
                .map_err(|source| TopologyError::Database {
                    operation: "list the nodes",
                    source,
                })?;
            add_to_counts(&mut workers, &rows, heartbeat_cutoff);
            match rows.last() {
                Some(last) if rows.len() as u64 == NODE_PAGE_SIZE => after_id = last.id,
                _ => return Ok(workers),
            }
        }
    }

    async fn live_proxy_hosts(&self) -> Result<Vec<String>, TopologyError> {
        let read = |source| TopologyError::Database {
            operation: "list the separate proxy processes",
            source,
        };
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT DISTINCT hostname FROM proxy_route_state \
                 WHERE heartbeat_at > now() - make_interval(secs => $1) \
                 ORDER BY hostname LIMIT $2",
                [
                    (PROXY_LIVENESS_WINDOW_SECS as f64).into(),
                    (MAX_PROXIES as i64).into(),
                ],
            ))
            .await
            .map_err(read)?;
        rows.into_iter()
            .map(|row| row.try_get::<String>("", "hostname").map_err(read))
            .collect()
    }
}

/// Adds one page of nodes to the counts.
fn add_to_counts(workers: &mut WorkerRoles, rows: &[NodeRoleRow], heartbeat_cutoff: UtcDateTime) {
    for row in rows {
        if row.role == CONTROL_PLANE_NODE_ROLE {
            continue;
        }
        workers.total += 1;
        if row.status == "active" {
            workers.active += 1;
        }
        let label = row
            .labels
            .get(NODE_ROLE_LABEL)
            .and_then(serde_json::Value::as_str);
        let edge = temps_core::node_labels::is_edge_node(&row.role, &row.labels);
        let live = row.is_live(heartbeat_cutoff);
        if edge {
            workers.edges += 1;
        } else if label == Some(BUILDER_NODE_ROLE) {
            workers.builders += 1;
            workers.accepting_builds += u32::from(live && row.can_build());
        } else {
            workers.applications += 1;
            let accepts = u32::from(live && row.can_host_deployments());
            if label == Some(DEDICATED_NODE_ROLE) {
                workers.accepting_dedicated += accepts;
                workers.dedicated_that_build += accepts * u32::from(row.can_build());
            } else {
                workers.accepting_applications += accepts;
                workers.applications_that_build += accepts * u32::from(row.can_build());
            }
        }
        if row.public_ingress_enabled {
            workers.public_ingress += 1;
        }
    }
}

fn describe(
    policy: &LocalWorkloadPolicy,
    process: Option<&ControlPlaneProcess>,
    workers: WorkerRoles,
    proxy_hosts: Vec<String>,
) -> TopologyStatus {
    let shared = policy.local_workloads_enabled();
    // Edges run no workloads, so only workers for applications or builds
    // change the layout.
    let workload_workers = workers.applications + workers.builders;
    let layout = match (shared, workload_workers) {
        (false, _) => TopologyLayout::WorkersOnly,
        (true, 0) => TopologyLayout::SingleHost,
        (true, _) => TopologyLayout::WorkersAndControlPlane,
    };
    let hostname = process.and_then(|process| process.hostname.as_deref());
    let proxies: Vec<ProxyMachine> = proxy_hosts
        .into_iter()
        .map(|proxy_host| ProxyMachine {
            shares_control_plane_host_name: hostname
                .map(|own| own.eq_ignore_ascii_case(&proxy_host)),
            hostname: proxy_host,
            holds_key_material: true,
        })
        .collect();
    let public_proxy = match process {
        None => PublicProxyPlacement::Unknown,
        Some(process) if process.serves_public_traffic => PublicProxyPlacement::InProcess,
        Some(_) if proxies.is_empty() => PublicProxyPlacement::NotReporting,
        Some(_) => PublicProxyPlacement::SeparateProcess,
    };
    let key_material = match process.and_then(|process| process.key_material) {
        Some(KeyMaterialSource::DataDirectory) => KeyMaterialLocation::DataDirectory,
        Some(KeyMaterialSource::InjectedFile) => KeyMaterialLocation::InjectedFile,
        Some(KeyMaterialSource::Environment) => KeyMaterialLocation::Environment,
        None => KeyMaterialLocation::Unknown,
    };
    let database_address = match process.and_then(|process| process.database) {
        Some(DatabaseAddress::Local) => DatabaseAddressKind::LocalAddress,
        Some(DatabaseAddress::Other) => DatabaseAddressKind::OtherAddress,
        None => DatabaseAddressKind::Unknown,
    };

    let mut roles = vec![
        TopologyRole::ConsoleApi,
        TopologyRole::PublicIngest,
        TopologyRole::KeyMaterial,
    ];
    // Only the in-process proxy is known to be on this machine. Where a
    // separate proxy runs cannot be established from what it reports.
    if public_proxy == PublicProxyPlacement::InProcess {
        roles.push(TopologyRole::PublicProxy);
    }
    if shared {
        roles.push(TopologyRole::Workloads);
        roles.push(TopologyRole::Builds);
    }

    TopologyStatus {
        layout,
        summary: summary(layout, &workers),
        control_plane_workloads: if shared {
            ControlPlaneWorkloads::PlacedHere
        } else {
            ControlPlaneWorkloads::NotPlacedExistingUnchecked
        },
        profile: policy.profile().to_string(),
        control_plane: ControlPlaneMachine {
            roles,
            key_material,
            database_address,
            public_proxy,
        },
        proxies,
        workers,
        docs_url: TOPOLOGY_DOCS_URL.to_string(),
    }
}

fn nodes(count: u32, kind: &str) -> String {
    if count == 1 {
        format!("1 {kind} node")
    } else {
        format!("{count} {kind} nodes")
    }
}

/// Where applications and builds are placed, naming only the workers that can
/// take them now: a joined worker that is offline or blocked takes nothing.
/// Edges take neither, build-only nodes take builds and never applications,
/// and a dedicated node takes only the environments that select it.
///
/// Where the control plane takes workloads, builds run on it whatever has
/// joined, unless a project or environment sets another build location
/// (`choose_image_builder` in `temps-deployments`).
fn summary(layout: TopologyLayout, workers: &WorkerRoles) -> String {
    const HOLDS: &str = "the database credentials and the installation key";
    let apps = nodes(workers.accepting_applications, "worker");
    let builds = nodes(workers.accepting_builds, "build");
    let dedicated = nodes(workers.accepting_dedicated, "dedicated");
    let selected = if workers.accepting_dedicated == 1 {
        "it"
    } else {
        "them"
    };
    let accepting = (
        workers.accepting_applications,
        workers.accepting_dedicated,
        workers.accepting_builds,
    );
    match layout {
        TopologyLayout::SingleHost => format!(
            "Applications and builds are placed on the same machine as the console, {HOLDS}."
        ),
        TopologyLayout::WorkersAndControlPlane => {
            let applications = match accepting {
                (0, 0, _) => "and no joined worker node can take any right now".to_string(),
                (_, 0, _) => format!("and also on {apps}"),
                (0, _, _) => {
                    format!("and environments that select {selected} can also go to {dedicated}")
                }
                (_, _, _) => format!(
                    "and also on {apps}; environments that select {selected} can also go to {dedicated}"
                ),
            };
            format!(
                "Applications can be placed on the control plane, the machine that holds \
                 {HOLDS}, {applications}. Builds run on the control plane unless a project or \
                 environment sets another build location."
            )
        }
        TopologyLayout::WorkersOnly => {
            let mut takers = Vec::new();
            // A build is for the architecture of the worker that will run it,
            // so it is refused while none has reported one, build node or not.
            // That holds for the workers any deployment can go to. An
            // environment that selects a dedicated node builds for that
            // node's architecture, so the wait is theirs alone.
            let builds_wait =
                workers.accepting_applications > 0 && workers.applications_that_build == 0;
            if builds_wait {
                takers.push(format!(
                    "{apps} can take applications, but none has reported an architecture to \
                     build for, so builds for applications placed there have to wait"
                ));
            } else if workers.applications_that_build < workers.accepting_applications {
                takers.push(format!(
                    "{apps} can take applications and {} of them can take builds",
                    workers.applications_that_build
                ));
            } else if workers.accepting_applications > 0 {
                takers.push(format!("{apps} can take them"));
            }
            if workers.accepting_dedicated > 0 {
                takers.push(format!(
                    "{dedicated} can take only environments that select {selected}"
                ));
            }
            // Build nodes are named while some worker has an architecture
            // to build for: an ordinary one, or a dedicated one for the
            // environments that select it.
            if workers.accepting_builds > 0 && (!builds_wait || workers.dedicated_that_build > 0) {
                takers.push(format!("{builds} can take builds"));
            }
            if accepting.0 + accepting.1 == 0 && accepting.2 > 0 {
                takers.push("no worker node can take applications right now".to_string());
            }
            let takers = if !takers.is_empty() {
                takers.join(", ")
            } else if workers.applications + workers.builders == 0 {
                "no worker node that can take them has joined yet".to_string()
            } else {
                "no joined worker node can take them right now".to_string()
            };
            // The profile stops new placements. Nothing here looks at what
            // already runs on this machine, so say so.
            format!(
                "New applications and builds are not placed on the control plane, which holds \
                 {HOLDS}: {takers}. Containers already running there are not checked."
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{MockDatabase, Value};
    use std::collections::BTreeMap;

    fn process(serves_public_traffic: bool) -> ControlPlaneProcess {
        ControlPlaneProcess {
            serves_public_traffic,
            key_material: Some(KeyMaterialSource::DataDirectory),
            database: Some(DatabaseAddress::Local),
            hostname: Some("plane-1".to_string()),
        }
    }

    fn row(role: &str, status: &str, labels: serde_json::Value, ingress: bool) -> NodeRoleRow {
        NodeRoleRow {
            id: 0,
            role: role.to_string(),
            status: status.to_string(),
            labels,
            public_ingress_enabled: ingress,
            last_heartbeat: Some(chrono::Utc::now()),
            architecture: Some("linux/amd64".to_string()),
            private_address: "10.100.0.2".to_string(),
            mesh_wg_address: None,
            capacity: serde_json::json!({}),
        }
    }

    fn heartbeat_cutoff() -> UtcDateTime {
        chrono::Utc::now() - chrono::Duration::seconds(PLACEMENT_HEARTBEAT_THRESHOLD_SECS)
    }

    fn count_workers(rows: &[NodeRoleRow]) -> WorkerRoles {
        let mut workers = WorkerRoles::default();
        add_to_counts(&mut workers, rows, heartbeat_cutoff());
        workers
    }

    fn worker() -> NodeRoleRow {
        row("worker", "active", serde_json::json!({}), false)
    }

    /// A `nodes` row as the partial select reads it.
    fn node_result(
        role: &str,
        status: &str,
        labels: serde_json::Value,
    ) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([
            ("id", Value::from(0)),
            ("role", Value::from(role)),
            ("status", Value::from(status)),
            ("labels", Value::from(labels)),
            ("public_ingress_enabled", Value::from(false)),
            ("last_heartbeat", Value::from(chrono::Utc::now())),
            ("architecture", Value::from("linux/amd64")),
            ("private_address", Value::from("10.100.0.2")),
            ("mesh_wg_address", Value::from(None::<String>)),
            ("capacity", Value::from(serde_json::json!({}))),
        ])
    }

    fn proxy_result(hostname: &str) -> BTreeMap<&'static str, Value> {
        BTreeMap::from([("hostname", Value::from(hostname))])
    }

    #[test]
    fn a_single_host_says_workloads_share_the_machine_with_the_key() {
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            WorkerRoles::default(),
            Vec::new(),
        );
        assert_eq!(status.layout, TopologyLayout::SingleHost);
        assert_eq!(
            status.control_plane_workloads,
            ControlPlaneWorkloads::PlacedHere
        );
        assert_eq!(status.profile, "full");
        assert_eq!(
            status.control_plane.roles,
            vec![
                TopologyRole::ConsoleApi,
                TopologyRole::PublicIngest,
                TopologyRole::KeyMaterial,
                TopologyRole::PublicProxy,
                TopologyRole::Workloads,
                TopologyRole::Builds,
            ]
        );
        assert_eq!(
            status.control_plane.public_proxy,
            PublicProxyPlacement::InProcess
        );
        assert_eq!(
            status.summary,
            "Applications and builds are placed on the same machine as the console, the database \
             credentials and the installation key."
        );
        assert_eq!(status.docs_url, TOPOLOGY_DOCS_URL);
    }

    #[test]
    fn joining_workers_does_not_take_workloads_off_a_full_control_plane() {
        let workers = count_workers(&[worker(), worker()]);
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            workers,
            Vec::new(),
        );
        assert_eq!(status.layout, TopologyLayout::WorkersAndControlPlane);
        assert_eq!(
            status.control_plane_workloads,
            ControlPlaneWorkloads::PlacedHere
        );
        assert!(status
            .control_plane
            .roles
            .contains(&TopologyRole::Workloads));
        assert_eq!(
            status.summary,
            "Applications can be placed on the control plane, the machine that holds the \
             database credentials and the installation key, and also on 2 worker nodes. Builds run on \
             the control plane unless a project or environment sets another build location."
        );
    }

    #[test]
    fn the_control_plane_profile_reports_its_placement_policy_and_not_verified_isolation() {
        let status = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            count_workers(&[worker()]),
            Vec::new(),
        );
        assert_eq!(status.layout, TopologyLayout::WorkersOnly);
        assert_eq!(
            status.control_plane_workloads,
            ControlPlaneWorkloads::NotPlacedExistingUnchecked
        );
        assert_eq!(status.profile, "control-plane");
        assert!(!status
            .control_plane
            .roles
            .contains(&TopologyRole::Workloads));
        assert!(!status.control_plane.roles.contains(&TopologyRole::Builds));
        // The key and the public proxy are still on this machine.
        assert!(status
            .control_plane
            .roles
            .contains(&TopologyRole::KeyMaterial));
        assert!(status
            .control_plane
            .roles
            .contains(&TopologyRole::PublicProxy));
        assert_eq!(
            status.summary,
            "New applications and builds are not placed on the control plane, which holds the \
             database credentials and the installation key: 1 worker node can take them. Containers already \
             running there are not checked."
        );
    }

    fn edge() -> NodeRoleRow {
        row(
            "worker",
            "active",
            serde_json::json!({ "temps.sh/role": "edge" }),
            true,
        )
    }

    fn builder() -> NodeRoleRow {
        row(
            "worker",
            "active",
            serde_json::json!({ "temps.sh/role": "builder" }),
            false,
        )
    }

    #[test]
    fn an_edge_alone_is_not_a_place_where_workloads_run() {
        let separate = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            count_workers(&[edge()]),
            Vec::new(),
        );
        assert_eq!(separate.layout, TopologyLayout::WorkersOnly);
        assert_eq!(
            separate.summary,
            "New applications and builds are not placed on the control plane, which holds the \
             database credentials and the installation key: no worker node that \
             can take them has joined yet. Containers already \
             running there are not checked."
        );

        let full = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            count_workers(&[edge()]),
            Vec::new(),
        );
        assert_eq!(full.layout, TopologyLayout::SingleHost);
        assert_eq!(full.workers.edges, 1);
        assert_eq!(
            full.summary,
            "Applications and builds are placed on the same machine as the console, the database \
             credentials and the installation key."
        );
    }

    #[test]
    fn a_build_node_runs_builds_and_never_applications() {
        let separate = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            count_workers(&[builder(), edge()]),
            Vec::new(),
        );
        assert_eq!(
            separate.summary,
            "New applications and builds are not placed on the control plane, which holds the \
             database credentials and the installation key: 1 build node can take \
             builds, no worker node can take applications right now. Containers already \
             running there are not checked."
        );

        let full = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            count_workers(&[builder()]),
            Vec::new(),
        );
        assert_eq!(full.layout, TopologyLayout::WorkersAndControlPlane);
        assert_eq!(
            full.summary,
            "Applications can be placed on the control plane, the machine that holds the \
             database credentials and the installation key, and no joined worker node \
             can take any right now. Builds run on \
             the control plane unless a project or environment sets another build location."
        );
    }

    #[test]
    fn workers_and_build_nodes_are_named_apart() {
        let separate = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            count_workers(&[worker(), worker(), builder(), edge()]),
            Vec::new(),
        );
        assert_eq!(
            separate.summary,
            "New applications and builds are not placed on the control plane, which holds the \
             database credentials and the installation key: 2 worker nodes can take \
             them, 1 build node can take builds. Containers already \
             running there are not checked."
        );

        let full = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            count_workers(&[worker(), builder(), builder()]),
            Vec::new(),
        );
        assert_eq!(
            full.summary,
            "Applications can be placed on the control plane, the machine that holds the \
             database credentials and the installation key, and also on 1 worker node. Builds run on \
             the control plane unless a project or environment sets another build location."
        );
    }

    #[test]
    fn a_joined_worker_the_scheduler_would_refuse_is_counted_but_never_named_as_a_target() {
        let refused = [
            row("worker", "offline", serde_json::json!({}), false),
            row("worker", "draining", serde_json::json!({}), false),
            // Still `active`, but not heard from within the scheduler's limit.
            NodeRoleRow {
                last_heartbeat: Some(heartbeat_cutoff() - chrono::Duration::seconds(5)),
                ..worker()
            },
            NodeRoleRow {
                last_heartbeat: None,
                ..worker()
            },
            // App ports are never published on a public address.
            NodeRoleRow {
                private_address: "203.0.113.9".to_string(),
                ..worker()
            },
            NodeRoleRow {
                status: "offline".to_string(),
                ..builder()
            },
            // No image can be built for an architecture it never reported.
            NodeRoleRow {
                architecture: None,
                ..builder()
            },
        ];
        for node in refused {
            let described = format!("{node:?}");
            let workers = count_workers(&[node]);
            assert_eq!(workers.total, 1, "{described}");
            assert_eq!(workers.accepting_applications, 0, "{described}");
            assert_eq!(workers.accepting_builds, 0, "{described}");

            let separate = describe(
                &LocalWorkloadPolicy::control_plane(false),
                Some(&process(true)),
                workers,
                Vec::new(),
            );
            assert_eq!(
                separate.summary,
                "New applications and builds are not placed on the control plane, which holds \
                 the database credentials and the installation key: no joined worker node can \
                 take them right now. Containers already running there are not checked.",
                "{described}"
            );

            let full = describe(
                &LocalWorkloadPolicy::full(true),
                Some(&process(true)),
                workers,
                Vec::new(),
            );
            assert_eq!(full.layout, TopologyLayout::WorkersAndControlPlane);
            assert_eq!(
                full.summary,
                "Applications can be placed on the control plane, the machine that holds the \
                 database credentials and the installation key, and no joined \
                 worker node can take any right now. Builds run on \
                 the control plane unless a project or environment sets another build location.",
                "{described}"
            );
        }
    }

    /// A prebuilt image can go to a worker that never reported its
    /// architecture, but a build for it is refused, so the summary must not
    /// name it as a place for builds.
    #[test]
    fn a_worker_without_a_reported_architecture_is_not_said_to_take_builds() {
        let unreported = || NodeRoleRow {
            architecture: None,
            ..worker()
        };
        let summary_of = |rows: &[NodeRoleRow]| {
            describe(
                &LocalWorkloadPolicy::control_plane(false),
                Some(&process(true)),
                count_workers(rows),
                Vec::new(),
            )
            .summary
        };
        for rows in [vec![unreported()], vec![unreported(), builder()]] {
            assert_eq!(count_workers(&rows).accepting_applications, 1);
            let summary = summary_of(&rows);
            assert!(
                summary.contains(
                    ": 1 worker node can take applications, but none has reported an \
                     architecture to build for, so builds for applications placed there \
                     have to wait. Containers"
                ),
                "{summary}"
            );
        }
        let summary = summary_of(&[unreported(), worker()]);
        assert!(
            summary.contains(
                ": 2 worker nodes can take applications and 1 of them can take builds. Containers"
            ),
            "{summary}"
        );
    }

    /// An environment that selects a dedicated node builds for that node's
    /// architecture, so a worker that has not reported one holds up only the
    /// builds of applications placed on it, and a build node is still named.
    #[test]
    fn a_worker_without_an_architecture_does_not_make_a_dedicated_node_s_builds_wait() {
        let unreported = || NodeRoleRow {
            architecture: None,
            ..worker()
        };
        let dedicated = |architecture: Option<&str>| NodeRoleRow {
            architecture: architecture.map(str::to_string),
            ..row(
                "worker",
                "active",
                serde_json::json!({ "temps.sh/role": "dedicated" }),
                false,
            )
        };
        let summary_of = |rows: &[NodeRoleRow]| {
            describe(
                &LocalWorkloadPolicy::control_plane(false),
                Some(&process(true)),
                count_workers(rows),
                Vec::new(),
            )
            .summary
        };

        let rows = [unreported(), dedicated(Some("linux/amd64")), builder()];
        let counts = count_workers(&rows);
        assert_eq!(counts.accepting_dedicated, 1);
        assert_eq!(counts.dedicated_that_build, 1);
        let summary = summary_of(&rows);
        assert!(
            summary.contains(
                ": 1 worker node can take applications, but none has reported an architecture \
                 to build for, so builds for applications placed there have to wait, 1 \
                 dedicated node can take only environments that select it, 1 build node can \
                 take builds. Containers"
            ),
            "{summary}"
        );
        assert!(!summary.contains("so builds have to wait"), "{summary}");

        // With no architecture reported anywhere, nothing can be built for,
        // so the build node is still not named.
        let rows = [unreported(), dedicated(None), builder()];
        assert_eq!(count_workers(&rows).dedicated_that_build, 0);
        let summary = summary_of(&rows);
        assert!(!summary.contains("can take builds"), "{summary}");
    }

    /// The count that only words the summary is not in the API.
    #[test]
    fn the_response_and_its_schema_carry_only_the_documented_counts() {
        use utoipa::PartialSchema;
        let json = serde_json::to_string(&WorkerRoles::default()).expect("serializes");
        let schema = serde_json::to_string(&WorkerRoles::schema()).expect("serializes");
        for described in [json, schema] {
            assert!(described.contains("accepting_applications"));
            assert!(
                !described.contains("applications_that_build"),
                "{described}"
            );
        }
    }

    /// The scheduler places on a dedicated node only what selects it, so it
    /// is never a target for "applications" in general.
    #[test]
    fn a_dedicated_node_takes_only_environments_that_select_it() {
        let dedicated = || NodeRoleRow {
            labels: serde_json::json!({ "temps.sh/role": "dedicated" }),
            ..worker()
        };
        let workers = count_workers(&[dedicated()]);
        assert_eq!(workers.applications, 1);
        assert_eq!(workers.accepting_applications, 0);
        assert_eq!(workers.accepting_dedicated, 1);
        let status = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            workers,
            Vec::new(),
        );
        assert_eq!(
            status.summary,
            "New applications and builds are not placed on the control plane, which holds the \
             database credentials and the installation key: 1 dedicated node can take only \
             environments that select it. Containers already running there are not checked."
        );

        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            count_workers(&[dedicated(), worker()]),
            Vec::new(),
        );
        assert!(
            status.summary.contains(
                "and also on 1 worker node; environments that select it can also go to 1 \
                 dedicated node."
            ),
            "{}",
            status.summary
        );

        // Out of disk, it takes nothing either.
        let blocked = count_workers(&[NodeRoleRow {
            capacity: serde_json::json!({
                "disk_total_bytes": 100_000_000_000_u64,
                "disk_used_bytes": 99_999_999_000_u64,
            }),
            ..dedicated()
        }]);
        assert_eq!(blocked.accepting_dedicated, 0);
    }

    /// The API example in the multi-node guide is what this code returns for
    /// the layout the guide describes.
    #[test]
    fn the_documented_api_example_is_a_status_this_code_produces() {
        let page = include_str!("../../../../docs/features/multi-node/page.mdx");
        let example = page
            .split_once("/api/platform/topology")
            .and_then(|(_, rest)| rest.split_once("```json\n"))
            .and_then(|(_, rest)| rest.split_once("```"))
            .map(|(example, _)| example)
            .expect("the guide shows the topology response");
        let documented: serde_json::Value = serde_json::from_str(example).expect("valid JSON");
        let status = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            count_workers(&[worker(), builder()]),
            Vec::new(),
        );
        assert_eq!(
            documented,
            serde_json::to_value(status).expect("serializes")
        );
    }

    #[test]
    fn a_worker_behind_the_mesh_takes_applications_despite_its_public_address() {
        let workers = count_workers(&[NodeRoleRow {
            private_address: "203.0.113.9".to_string(),
            mesh_wg_address: Some("10.200.0.9".to_string()),
            ..worker()
        }]);
        assert_eq!(workers.accepting_applications, 1);
    }

    #[test]
    fn a_local_database_address_is_reported_without_claiming_the_database_runs_here() {
        // A loopback address can be a forward to PostgreSQL on another machine.
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            WorkerRoles::default(),
            Vec::new(),
        );
        assert_eq!(
            status.control_plane.database_address,
            DatabaseAddressKind::LocalAddress
        );
        let body = serde_json::to_value(&status).expect("serializes");
        assert_eq!(body["control_plane"]["database_address"], "local_address");
        assert!(
            !body["control_plane"]["roles"]
                .as_array()
                .expect("roles")
                .contains(&serde_json::json!("database")),
            "{body}"
        );
    }

    #[test]
    fn a_control_plane_without_workers_says_nothing_can_run_yet() {
        let status = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            WorkerRoles::default(),
            Vec::new(),
        );
        assert_eq!(status.layout, TopologyLayout::WorkersOnly);
        assert_eq!(
            status.summary,
            "New applications and builds are not placed on the control plane, which holds the \
             database credentials and the installation key: no worker node that \
             can take them has joined yet. Containers already \
             running there are not checked."
        );
    }

    #[test]
    fn workers_are_counted_by_role_and_the_control_plane_row_is_not_one() {
        let builder = serde_json::json!({ "temps.sh/role": "builder" });
        let edge = serde_json::json!({ "temps.sh/role": "edge", "region": "eu" });
        let dedicated = serde_json::json!({ "temps.sh/role": "dedicated" });
        let workers = count_workers(&[
            row("control-plane", "active", serde_json::json!({}), false),
            worker(),
            row("worker", "offline", serde_json::json!({}), true),
            row("worker", "active", builder, false),
            row("worker", "active", edge, true),
            // Registered by the retired `temps edge` command.
            row("edge", "active", serde_json::json!({}), false),
            row("worker", "draining", dedicated, false),
        ]);
        assert_eq!(
            workers,
            WorkerRoles {
                total: 6,
                active: 4,
                applications: 3,
                builders: 1,
                accepting_applications: 1,
                applications_that_build: 1,
                accepting_dedicated: 0,
                dedicated_that_build: 0,
                accepting_builds: 1,
                edges: 2,
                public_ingress: 2,
            }
        );
    }

    #[test]
    fn a_separate_proxy_on_another_machine_holds_key_material_there() {
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(false)),
            WorkerRoles::default(),
            vec!["front-1".to_string()],
        );
        assert_eq!(
            status.control_plane.public_proxy,
            PublicProxyPlacement::SeparateProcess
        );
        assert!(!status
            .control_plane
            .roles
            .contains(&TopologyRole::PublicProxy));
        assert_eq!(
            status.proxies,
            vec![ProxyMachine {
                hostname: "front-1".to_string(),
                shares_control_plane_host_name: Some(false),
                holds_key_material: true,
            }]
        );
    }

    #[test]
    fn a_matching_host_name_is_reported_but_never_taken_as_the_same_machine() {
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(false)),
            WorkerRoles::default(),
            vec!["PLANE-1".to_string()],
        );
        assert_eq!(status.proxies[0].shares_control_plane_host_name, Some(true));
        // Two machines can share a host name, so the proxy is not claimed as
        // a role of the control plane's machine.
        assert!(!status
            .control_plane
            .roles
            .contains(&TopologyRole::PublicProxy));
        assert_eq!(
            status.control_plane.public_proxy,
            PublicProxyPlacement::SeparateProcess
        );
    }

    #[test]
    fn a_split_control_plane_with_no_proxy_reporting_says_so() {
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(false)),
            WorkerRoles::default(),
            Vec::new(),
        );
        assert_eq!(
            status.control_plane.public_proxy,
            PublicProxyPlacement::NotReporting
        );
        assert!(status.proxies.is_empty());
    }

    #[test]
    fn facts_the_process_did_not_report_are_unknown_not_assumed() {
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            None,
            WorkerRoles::default(),
            Vec::new(),
        );
        assert_eq!(
            status.control_plane.key_material,
            KeyMaterialLocation::Unknown
        );
        assert_eq!(
            status.control_plane.database_address,
            DatabaseAddressKind::Unknown
        );
        assert_eq!(
            status.control_plane.public_proxy,
            PublicProxyPlacement::Unknown
        );
        assert!(!status
            .control_plane
            .roles
            .contains(&TopologyRole::PublicProxy));

        let partial = ControlPlaneProcess {
            serves_public_traffic: false,
            key_material: Some(KeyMaterialSource::Environment),
            database: Some(DatabaseAddress::Other),
            hostname: None,
        };
        let status = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&partial),
            WorkerRoles::default(),
            vec!["front-1".to_string()],
        );
        assert_eq!(
            status.control_plane.key_material,
            KeyMaterialLocation::Environment
        );
        assert_eq!(
            status.control_plane.database_address,
            DatabaseAddressKind::OtherAddress
        );
        // Without this machine's name nothing is compared.
        assert_eq!(status.proxies[0].shares_control_plane_host_name, None);
        assert!(!status
            .control_plane
            .roles
            .contains(&TopologyRole::PublicProxy));
    }

    #[tokio::test]
    async fn a_single_process_with_no_separate_proxy_reporting_lists_none() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                node_result("control-plane", "active", serde_json::json!({})),
                node_result("worker", "active", serde_json::json!({})),
                node_result(
                    "worker",
                    "active",
                    serde_json::json!({ "temps.sh/role": "builder" }),
                ),
            ]])
            .append_query_results(vec![Vec::<BTreeMap<&'static str, Value>>::new()])
            .into_connection();
        let service = TopologyService::new(
            Arc::new(db),
            Arc::new(LocalWorkloadPolicy::full(true)),
            Some(Arc::new(process(true))),
        );
        let status = service.status().await.expect("status");
        assert_eq!(status.workers.total, 2);
        assert_eq!(status.workers.builders, 1);
        assert_eq!(status.layout, TopologyLayout::WorkersAndControlPlane);
        assert!(status.proxies.is_empty());
    }

    /// A separate `temps proxy` can run beside a console that serves traffic
    /// itself. Its machine holds the installation key, so it is listed, and
    /// the console's own listener is still reported as in-process.
    #[tokio::test]
    async fn a_separate_proxy_beside_a_console_that_serves_traffic_itself_is_listed() {
        for process in [Some(Arc::new(process(true))), None] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<BTreeMap<&'static str, Value>>::new()])
                .append_query_results(vec![vec![proxy_result("front-1")]])
                .into_connection();
            let knows_itself = process.is_some();
            let service = TopologyService::new(
                Arc::new(db),
                Arc::new(LocalWorkloadPolicy::full(true)),
                process,
            );
            let status = service.status().await.expect("status");
            assert_eq!(
                status.proxies,
                vec![ProxyMachine {
                    hostname: "front-1".to_string(),
                    shares_control_plane_host_name: knows_itself.then_some(false),
                    holds_key_material: true,
                }]
            );
            assert_eq!(
                status.control_plane.public_proxy,
                if knows_itself {
                    PublicProxyPlacement::InProcess
                } else {
                    PublicProxyPlacement::Unknown
                }
            );
            // What this machine does is unchanged by the other one.
            assert_eq!(
                status
                    .control_plane
                    .roles
                    .contains(&TopologyRole::PublicProxy),
                knows_itself
            );
        }
    }

    #[tokio::test]
    async fn a_failed_proxy_read_names_the_read_that_failed() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<BTreeMap<&'static str, Value>>::new()])
            .append_query_errors(vec![DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let service = TopologyService::new(
            Arc::new(db),
            Arc::new(LocalWorkloadPolicy::full(true)),
            Some(Arc::new(process(true))),
        );
        let error = service.status().await.expect_err("the read fails");
        assert!(
            error
                .to_string()
                .contains("list the separate proxy processes"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn status_names_the_separate_proxies_of_a_split_control_plane() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<BTreeMap<&'static str, Value>>::new()])
            .append_query_results(vec![vec![proxy_result("front-1"), proxy_result("plane-1")]])
            .into_connection();
        let service = TopologyService::new(
            Arc::new(db),
            Arc::new(LocalWorkloadPolicy::control_plane(false)),
            Some(Arc::new(process(false))),
        );
        let status = service.status().await.expect("status");
        assert_eq!(
            status.control_plane.public_proxy,
            PublicProxyPlacement::SeparateProcess
        );
        assert_eq!(status.proxies.len(), 2);
        assert_eq!(
            status.proxies[0].shares_control_plane_host_name,
            Some(false)
        );
        assert_eq!(status.proxies[1].shares_control_plane_host_name, Some(true));
    }

    #[tokio::test]
    async fn workers_are_counted_across_pages_of_nodes() {
        let page_of_nodes = |first_id: i32, count: i32| {
            (first_id..first_id + count)
                .map(|id| {
                    let mut node = node_result("worker", "active", serde_json::json!({}));
                    node.insert("id", Value::from(id));
                    node
                })
                .collect::<Vec<_>>()
        };
        let full_page = NODE_PAGE_SIZE as i32;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![page_of_nodes(1, full_page)])
            .append_query_results(vec![page_of_nodes(full_page + 1, 1)])
            .append_query_results(vec![Vec::<BTreeMap<&'static str, Value>>::new()])
            .into_connection();
        let db = Arc::new(db);
        let service = TopologyService::new(
            db.clone(),
            Arc::new(LocalWorkloadPolicy::full(true)),
            Some(Arc::new(process(true))),
        );
        let status = service.status().await.expect("status");
        assert_eq!(status.workers.total, NODE_PAGE_SIZE as u32 + 1);
        assert_eq!(status.workers.applications, NODE_PAGE_SIZE as u32 + 1);

        // Each read is bounded, and the second continues after the last ID
        // of the first page.
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service dropped, leaving one DB reference")
            .into_transaction_log();
        // Two pages of nodes, then the separate proxy processes.
        assert_eq!(log.len(), 3, "{log:?}");
        let second = format!("{:?}", log[1]);
        assert!(second.contains("LIMIT"), "{second}");
        assert!(
            second.contains(&format!("Int(Some({full_page}))")),
            "{second}"
        );
    }

    #[tokio::test]
    async fn a_database_error_names_the_read_that_failed() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let service = TopologyService::new(
            Arc::new(db),
            Arc::new(LocalWorkloadPolicy::full(true)),
            Some(Arc::new(process(true))),
        );
        let error = service.status().await.expect_err("the read fails");
        assert!(matches!(
            error,
            TopologyError::Database {
                operation: "list the nodes",
                ..
            }
        ));
        assert!(error.to_string().contains("list the nodes"), "{error}");
    }
}
