// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which roles this installation runs on which machines (ADR-134).
//!
//! One statement for the console and the CLI: where the console, the public
//! proxy, the installation key and the database credentials are, and whether
//! applications and builds can run on that same machine. It reports the
//! layout as it is; it does not grade it.
//!
//! Bounded: workers are counted by role (the node list shows each one), and
//! at most [`MAX_PROXIES`] separate proxy processes are named. Two reads per
//! call, four columns of each node row and the live proxy host names. It is
//! read when an operator opens the page, never on a request path.

use std::sync::Arc;

use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, Statement,
};
use serde::Serialize;
use temps_core::topology::{ControlPlaneProcess, DatabaseAddress, KeyMaterialSource};
use temps_core::LocalWorkloadPolicy;
use temps_entities::nodes;
use utoipa::ToSchema;

use super::node_scheduler::{BUILDER_NODE_ROLE, NODE_ROLE_LABEL};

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

/// The shape of the installation, by where workloads run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TopologyLayout {
    /// Applications and builds run only on the control plane's machine. An
    /// edge may have joined; it runs no workloads.
    SingleHost,
    /// Workers that run applications or builds have joined, and the control
    /// plane runs workloads too.
    WorkersAndControlPlane,
    /// The control plane runs no workloads (`--profile control-plane`).
    SeparateWorkloads,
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
    /// Reaches its database at a local address.
    Database,
    /// Runs applications and managed services.
    Workloads,
    /// Builds images from source.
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

/// The kind of address the control plane reaches its database at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseLocation {
    /// A loopback address or a Unix socket: this machine.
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
    pub database: DatabaseLocation,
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

/// Worker nodes, counted by what they do. The node list names each one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct WorkerRoles {
    /// Every joined worker, whatever its state.
    pub total: u32,
    /// Workers whose status is `active`.
    pub active: u32,
    /// Workers that run applications.
    pub applications: u32,
    /// Build-only nodes (`temps.sh/role=builder`).
    pub builders: u32,
    /// Dedicated edges (`temps.sh/role=edge`): public traffic, no workloads.
    pub edges: u32,
    /// Workers an administrator turned public ingress on for.
    pub public_ingress: u32,
}

/// Which roles this installation runs on which machines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct TopologyStatus {
    pub layout: TopologyLayout,
    /// One plain sentence describing the layout.
    #[schema(
        example = "Applications and builds run on the same machine as the console, the database credentials and the installation key."
    )]
    pub summary: String,
    /// Whether applications, builds and managed services can run on the
    /// machine that holds the installation key and the database credentials.
    pub workloads_share_control_plane: bool,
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
        // Only a split control plane has separate proxy processes to look for.
        let proxy_hosts = match self.process.as_deref() {
            Some(process) if !process.serves_public_traffic => self.live_proxy_hosts().await?,
            _ => Vec::new(),
        };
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
        let mut after_id = i32::MIN;
        loop {
            let rows = nodes::Entity::find()
                .select_only()
                .column(nodes::Column::Id)
                .column(nodes::Column::Role)
                .column(nodes::Column::Status)
                .column(nodes::Column::Labels)
                .column(nodes::Column::PublicIngressEnabled)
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
            add_to_counts(&mut workers, &rows);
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
fn add_to_counts(workers: &mut WorkerRoles, rows: &[NodeRoleRow]) {
    for row in rows {
        if row.role == CONTROL_PLANE_NODE_ROLE {
            continue;
        }
        workers.total += 1;
        if row.status == "active" {
            workers.active += 1;
        }
        let builder = row
            .labels
            .get(NODE_ROLE_LABEL)
            .and_then(serde_json::Value::as_str)
            == Some(BUILDER_NODE_ROLE);
        let edge = temps_core::node_labels::is_edge_node(&row.role, &row.labels);
        if builder {
            workers.builders += 1;
        } else if edge {
            workers.edges += 1;
        } else {
            workers.applications += 1;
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
    // Edges run no workloads, so only workers that take applications or
    // builds change where workloads run.
    let workload_workers = workers.applications + workers.builders;
    let layout = match (shared, workload_workers) {
        (false, _) => TopologyLayout::SeparateWorkloads,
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
    let database = match process.and_then(|process| process.database) {
        Some(DatabaseAddress::Local) => DatabaseLocation::LocalAddress,
        Some(DatabaseAddress::Other) => DatabaseLocation::OtherAddress,
        None => DatabaseLocation::Unknown,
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
    if database == DatabaseLocation::LocalAddress {
        roles.push(TopologyRole::Database);
    }
    if shared {
        roles.push(TopologyRole::Workloads);
        roles.push(TopologyRole::Builds);
    }

    TopologyStatus {
        layout,
        summary: summary(layout, &workers),
        workloads_share_control_plane: shared,
        profile: policy.profile().to_string(),
        control_plane: ControlPlaneMachine {
            roles,
            key_material,
            database,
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

/// One sentence on where applications and builds run, counting only the
/// workers that can take them: edges run neither, and build-only nodes run
/// builds and never applications.
fn summary(layout: TopologyLayout, workers: &WorkerRoles) -> String {
    const HOLDS: &str = "the database credentials and the installation key";
    let apps = nodes(workers.applications, "worker");
    let builds = nodes(workers.builders, "build");
    match (layout, workers.applications, workers.builders) {
        (TopologyLayout::SingleHost, _, _) => {
            format!("Applications and builds run on the same machine as the console, {HOLDS}.")
        }
        (TopologyLayout::WorkersAndControlPlane, 0, _) => format!(
            "Applications run on the control plane, the machine that holds {HOLDS}; builds run \
             on {builds} and can also run there."
        ),
        (TopologyLayout::WorkersAndControlPlane, _, 0) => format!(
            "Applications and builds run on {apps} and also on the control plane, the machine \
             that holds {HOLDS}."
        ),
        (TopologyLayout::WorkersAndControlPlane, _, _) => format!(
            "Applications run on {apps}, builds on {builds} or those workers, and both can also \
             run on the control plane, the machine that holds {HOLDS}."
        ),
        (TopologyLayout::SeparateWorkloads, 0, 0) => "This control plane runs no applications \
             or builds, and no worker node that can run them has joined yet."
            .to_string(),
        (TopologyLayout::SeparateWorkloads, 0, _) => format!(
            "Builds run on {builds}, and no worker node that runs applications has joined yet; \
             neither runs on the control plane, which holds {HOLDS}."
        ),
        (TopologyLayout::SeparateWorkloads, _, 0) => format!(
            "Applications and builds run on {apps}, never on the control plane, which holds \
             {HOLDS}."
        ),
        (TopologyLayout::SeparateWorkloads, _, _) => format!(
            "Applications run on {apps}, builds on {builds} or those workers, and neither on \
             the control plane, which holds {HOLDS}."
        ),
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
        }
    }

    fn count_workers(rows: &[NodeRoleRow]) -> WorkerRoles {
        let mut workers = WorkerRoles::default();
        add_to_counts(&mut workers, rows);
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
        assert!(status.workloads_share_control_plane);
        assert_eq!(status.profile, "full");
        assert_eq!(
            status.control_plane.roles,
            vec![
                TopologyRole::ConsoleApi,
                TopologyRole::PublicIngest,
                TopologyRole::KeyMaterial,
                TopologyRole::PublicProxy,
                TopologyRole::Database,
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
            "Applications and builds run on the same machine as the console, the database \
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
        assert!(status.workloads_share_control_plane);
        assert!(status
            .control_plane
            .roles
            .contains(&TopologyRole::Workloads));
        assert_eq!(
            status.summary,
            "Applications and builds run on 2 worker nodes and also on the control plane, the \
             machine that holds the database credentials and the installation key."
        );
    }

    #[test]
    fn the_control_plane_profile_keeps_workloads_off_the_machine_with_the_key() {
        let status = describe(
            &LocalWorkloadPolicy::control_plane(false),
            Some(&process(true)),
            count_workers(&[worker()]),
            Vec::new(),
        );
        assert_eq!(status.layout, TopologyLayout::SeparateWorkloads);
        assert!(!status.workloads_share_control_plane);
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
            "Applications and builds run on 1 worker node, never on the control plane, which \
             holds the database credentials and the installation key."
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
        assert_eq!(separate.layout, TopologyLayout::SeparateWorkloads);
        assert_eq!(
            separate.summary,
            "This control plane runs no applications or builds, and no worker node that can \
             run them has joined yet."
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
            "Applications and builds run on the same machine as the console, the database \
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
            "Builds run on 1 build node, and no worker node that runs applications has joined \
             yet; neither runs on the control plane, which holds the database credentials and \
             the installation key."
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
            "Applications run on the control plane, the machine that holds the database \
             credentials and the installation key; builds run on 1 build node and can also run \
             there."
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
            "Applications run on 2 worker nodes, builds on 1 build node or those workers, and \
             neither on the control plane, which holds the database credentials and the \
             installation key."
        );

        let full = describe(
            &LocalWorkloadPolicy::full(true),
            Some(&process(true)),
            count_workers(&[worker(), builder(), builder()]),
            Vec::new(),
        );
        assert_eq!(
            full.summary,
            "Applications run on 1 worker node, builds on 2 build nodes or those workers, and \
             both can also run on the control plane, the machine that holds the database \
             credentials and the installation key."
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
        assert_eq!(status.layout, TopologyLayout::SeparateWorkloads);
        assert_eq!(
            status.summary,
            "This control plane runs no applications or builds, and no worker node that can \
             run them has joined yet."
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
        assert_eq!(status.control_plane.database, DatabaseLocation::Unknown);
        assert_eq!(
            status.control_plane.public_proxy,
            PublicProxyPlacement::Unknown
        );
        assert!(!status
            .control_plane
            .roles
            .contains(&TopologyRole::PublicProxy));
        assert!(!status.control_plane.roles.contains(&TopologyRole::Database));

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
            status.control_plane.database,
            DatabaseLocation::OtherAddress
        );
        // Without this machine's name nothing is compared.
        assert_eq!(status.proxies[0].shares_control_plane_host_name, None);
        assert!(!status
            .control_plane
            .roles
            .contains(&TopologyRole::PublicProxy));
    }

    #[tokio::test]
    async fn status_reads_the_nodes_and_skips_the_proxy_read_in_a_single_process() {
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
            .into_connection();
        let service = TopologyService::new(
            Arc::new(db),
            Arc::new(LocalWorkloadPolicy::full(true)),
            Some(Arc::new(process(true))),
        );
        // One result was queued: a second read would fail the test.
        let status = service.status().await.expect("status");
        assert_eq!(status.workers.total, 2);
        assert_eq!(status.workers.builders, 1);
        assert_eq!(status.layout, TopologyLayout::WorkersAndControlPlane);
        assert!(status.proxies.is_empty());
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
        assert_eq!(log.len(), 2, "{log:?}");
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
