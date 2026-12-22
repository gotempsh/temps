// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Passes against a stand-in for the kernel that keeps tables the way the
//! real one does: past the process that applied them, until someone removes
//! them.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use super::*;
use crate::ebpf::{ApplyStats, Counters, DatapathPlan};
use crate::ports::PortQuery;
use crate::segmentation::SegmentMember;

#[derive(Default)]
struct Kernel {
    tables: Mutex<HashMap<String, String>>,
    applies: AtomicUsize,
    lists: AtomicUsize,
    /// Refuses a ruleset holding isolation rules, as an old nft would.
    refuses_segments: AtomicBool,
    no_nft: AtomicBool,
    in_a_vm: AtomicBool,
    no_bridged_ipv6: AtomicBool,
}

const NODE_TABLE: &str = "temps_netpol_t_hp";

impl Kernel {
    fn node_table(&self) -> Option<String> {
        self.tables.lock().unwrap().get(NODE_TABLE).cloned()
    }
    fn flush(&self) {
        self.tables.lock().unwrap().clear();
    }
    fn missing_nft(&self) -> Result<(), NftError> {
        if self.no_nft.load(Ordering::Relaxed) {
            return Err(NftError::Spawn {
                location: self.location(),
                program: "nft".into(),
                reason: "No such file or directory".into(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl NftExecutor for Kernel {
    async fn apply(&self, ruleset: &str) -> Result<(), NftError> {
        self.missing_nft()?;
        if self.refuses_segments.load(Ordering::Relaxed) && ruleset.contains("seg_") {
            return Err(NftError::Rejected {
                location: self.location(),
                status: 1,
                output: "syntax error".into(),
            });
        }
        self.applies.fetch_add(1, Ordering::Relaxed);
        let mut tables = self.tables.lock().unwrap();
        for line in ruleset.lines() {
            if let Some(name) = line.strip_prefix("delete table inet ") {
                tables.remove(name);
            } else if let Some(name) = line
                .strip_prefix("table inet ")
                .and_then(|rest| rest.strip_suffix(" {"))
            {
                tables.insert(name.to_string(), ruleset.to_string());
            }
        }
        Ok(())
    }
    async fn remove(&self, table: &TableName) -> Result<(), NftError> {
        self.apply(&removal_ruleset(table)).await
    }
    async fn list(&self, table: &TableName) -> Result<Option<String>, NftError> {
        self.missing_nft()?;
        self.lists.fetch_add(1, Ordering::Relaxed);
        Ok(self.tables.lock().unwrap().get(table.as_str()).cloned())
    }
    async fn filters_bridged_ipv6(&self) -> bool {
        !self.no_bridged_ipv6.load(Ordering::Relaxed)
    }
    fn segmentation_unsupported(&self) -> Option<String> {
        self.in_a_vm
            .load(Ordering::Relaxed)
            .then(|| "needs a Linux node".to_string())
    }
    fn location(&self) -> String {
        "a test kernel".to_string()
    }
}

struct Containers {
    running: Mutex<Vec<(i64, &'static str)>>,
    subnets: Mutex<Vec<Cidr>>,
}

#[async_trait]
impl InstanceSource for Containers {
    async fn observe(&self) -> Result<Vec<ObservedContainer>, EnforcerError> {
        Ok(self
            .running
            .lock()
            .unwrap()
            .iter()
            .map(|(environment, addr)| ObservedContainer {
                id: format!("c{environment}"),
                name: format!("app-{environment}"),
                labels: HashMap::from([(ENVIRONMENT_LABEL.into(), environment.to_string())]),
                endpoints: vec![Endpoint {
                    network: "app".into(),
                    endpoint_id: String::new(),
                    mac: None,
                    ipv4: addr.parse().ok(),
                    ipv6: None,
                }],
            })
            .collect())
    }
    async fn pid(&self, _container_id: &str) -> Result<Option<i64>, EnforcerError> {
        Ok(None)
    }
    async fn networks(
        &self,
        names: &BTreeSet<String>,
    ) -> Result<Vec<WorkloadNetwork>, EnforcerError> {
        assert_eq!(names.iter().collect::<Vec<_>>(), ["app"]);
        Ok(vec![WorkloadNetwork {
            name: "app".into(),
            bridge: Some("br-app".into()),
            subnets: self.subnets.lock().unwrap().clone(),
        }])
    }
}

/// A control plane that can stop answering, and keeps every report.
struct ControlPlane {
    mode: Mutex<NodeMode>,
    setting: Mutex<SegmentationMode>,
    down: AtomicBool,
    reports: Mutex<Vec<SegmentationReport>>,
}

#[async_trait]
impl PolicySource for ControlPlane {
    async fn mode(&self) -> Result<NodeMode, EnforcerError> {
        if self.down.load(Ordering::Relaxed) {
            return Err(EnforcerError::Source {
                node: "node-a".into(),
                reason: "connection refused".into(),
            });
        }
        Ok(*self.mode.lock().unwrap())
    }
    async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
        let mode = *self.setting.lock().unwrap();
        Ok(PolicySnapshot {
            node_hosts: vec!["192.168.50.2/32".parse().unwrap()],
            segmentation: (mode != SegmentationMode::Off).then(|| Segmentation {
                mode,
                members: [(1, 1), (2, 2)]
                    .map(|(id, project)| SegmentMember {
                        workload: environment(id),
                        projects: BTreeSet::from([project]),
                    })
                    .to_vec(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    fn segmented(&self, report: &SegmentationReport) {
        self.reports.lock().unwrap().push(report.clone());
    }
}

struct NoPorts;

#[async_trait]
impl PortResolver for NoPorts {
    async fn resolve(
        &self,
        _queries: &[PortQuery],
    ) -> Result<HashMap<PortQuery, String>, NftError> {
        Ok(HashMap::new())
    }
}

struct NoPrograms;

impl CgroupDatapath for NoPrograms {
    fn set_mode(&mut self, _mode: NodeMode) -> Result<(), DatapathError> {
        Ok(())
    }
    fn apply(
        &mut self,
        _plan: &DatapathPlan,
        _targets: &[CgroupTarget],
    ) -> Result<ApplyStats, DatapathError> {
        Ok(ApplyStats::default())
    }
    fn counters(&self) -> Result<Counters, DatapathError> {
        Ok(Counters::default())
    }
    fn drain_samples(&mut self, _max: usize) -> Vec<temps_netpol_ebpf_common::Sample> {
        Vec::new()
    }
}

fn environment(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Deployment, id)
}

struct Node {
    kernel: Arc<Kernel>,
    containers: Arc<Containers>,
    control_plane: Arc<ControlPlane>,
    enforcer: NodeEnforcer,
}

impl Node {
    fn new(mode: NodeMode, setting: SegmentationMode) -> Self {
        let kernel = Arc::new(Kernel::default());
        let containers = Arc::new(Containers {
            running: Mutex::new(vec![(1, "172.30.0.2"), (2, "172.30.0.3")]),
            subnets: Mutex::new(vec!["172.30.0.0/16".parse().unwrap()]),
        });
        let control_plane = Arc::new(ControlPlane {
            mode: Mutex::new(mode),
            setting: Mutex::new(setting),
            down: AtomicBool::new(false),
            reports: Mutex::new(Vec::new()),
        });
        let enforcer = agent(&kernel, &containers, &control_plane);
        Self {
            kernel,
            containers,
            control_plane,
            enforcer,
        }
    }

    /// The agent's process is replaced; the kernel keeps what it has.
    fn restart_agent(&mut self) {
        self.enforcer = agent(&self.kernel, &self.containers, &self.control_plane);
    }

    async fn pass(&mut self) -> SegmentationReport {
        self.enforcer.reconcile().await.expect("the pass succeeds");
        self.report()
    }

    fn report(&self) -> SegmentationReport {
        let reports = self.control_plane.reports.lock().unwrap();
        reports.last().expect("every pass reports").clone()
    }

    fn applies(&self) -> usize {
        self.kernel.applies.swap(0, Ordering::Relaxed)
    }

    fn isolates(&self) -> bool {
        self.kernel
            .node_table()
            .is_some_and(|table| table.contains("temps-segments enforce "))
    }
}

fn agent(
    kernel: &Arc<Kernel>,
    containers: &Arc<Containers>,
    control_plane: &Arc<ControlPlane>,
) -> NodeEnforcer {
    NodeEnforcer::new(
        "node-a",
        TableName::new("temps_netpol_t").unwrap(),
        kernel.clone(),
        Arc::new(NoPorts),
        containers.clone(),
        control_plane.clone(),
        Arc::new(ArcSwap::from_pointee(DnsPolicy::open())),
        Arc::new(ArcSwap::from_pointee(EgressTable::default())),
    )
}

fn with_ebpf(enforcer: NodeEnforcer) -> NodeEnforcer {
    enforcer.with_datapath(
        Box::new(|| Ok(Box::new(NoPrograms))),
        &DatapathConfig::default(),
    )
}

#[tokio::test]
async fn a_node_reports_enforcing_once_the_rules_are_in_its_kernel() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Enforce);
    assert_eq!(report.problem, None);
    assert!(node.isolates());
    let table = node.kernel.node_table().unwrap();
    assert!(
        table.contains("chain forward {"),
        "next to the host-port rules, not instead of them"
    );
    assert_eq!(
        report.workloads.owner_of("172.30.0.2".parse().unwrap()),
        Some(environment(1)),
        "other nodes learn whose addresses these are"
    );
    node.applies();
    assert_eq!(node.pass().await.applied, SegmentationMode::Enforce);
    assert_eq!(node.applies(), 0, "nothing changed, nothing is applied");
}

#[tokio::test]
async fn a_restarted_agent_finds_its_rules_and_leaves_them_alone() {
    for ebpf in [false, true] {
        let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
        if ebpf {
            node.enforcer = with_ebpf(agent(&node.kernel, &node.containers, &node.control_plane));
        }
        node.pass().await;
        let before = node.kernel.node_table();
        node.restart_agent();
        if ebpf {
            node.enforcer = with_ebpf(node.enforcer);
        }
        node.applies();
        // A removal, however short, would show as a table that comes back.
        node.kernel.refuses_segments.store(true, Ordering::Relaxed);
        let report = node.pass().await;
        assert_eq!(report.applied, SegmentationMode::Enforce, "ebpf: {ebpf}");
        assert_eq!(node.kernel.node_table(), before, "ebpf: {ebpf}");
    }
}

#[tokio::test]
async fn rules_lost_to_a_flush_or_a_reboot_come_back_on_the_next_pass() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    node.pass().await;
    node.kernel.flush();
    assert!(!node.isolates());
    assert_eq!(node.pass().await.applied, SegmentationMode::Enforce);
    assert!(node.isolates());
}

#[tokio::test]
async fn a_ruleset_the_kernel_refuses_is_a_reported_problem_not_a_claim() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    node.kernel.refuses_segments.store(true, Ordering::Relaxed);
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Off);
    assert!(report.problem.unwrap().contains("syntax error"));
    let table = node.kernel.node_table().expect("the host-port rules");
    assert!(table.contains("chain forward {") && !table.contains("seg_"));

    node.kernel.refuses_segments.store(false, Ordering::Relaxed);
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Enforce);
    assert_eq!(report.problem, None);
}

#[tokio::test]
async fn rules_that_cannot_be_replaced_stay_and_the_node_stops_claiming_them() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    node.pass().await;
    let before = node.kernel.node_table();
    node.containers.running.lock().unwrap()[0].1 = "172.30.0.9";
    node.kernel.refuses_segments.store(true, Ordering::Relaxed);
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Off);
    assert!(report.problem.is_some());
    assert_eq!(node.kernel.node_table(), before, "never opened up instead");
}

#[tokio::test]
async fn a_shadow_node_only_observes() {
    let mut node = Node::new(NodeMode::Shadow, SegmentationMode::Enforce);
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Observe);
    let table = node.kernel.node_table().unwrap();
    assert!(table.contains("temps-segments observe "));
    assert!(!table.contains("reject") && !table.contains("drop"));
}

#[tokio::test]
async fn observed_flows_are_reported_and_outlive_a_new_ruleset() {
    let mut node = Node::new(NodeMode::Shadow, SegmentationMode::Observe);
    node.pass().await;
    {
        let mut tables = node.kernel.tables.lock().unwrap();
        let table = tables.get_mut(NODE_TABLE).unwrap();
        table.push_str(
            "\tset seg_flows_v4 {\n\t\telements = { 172.30.0.2 . 172.30.0.3 . tcp . 5432 expires 59m }\n\t}\n",
        );
    }
    let expected = CrossProjectFlow {
        from: environment(1),
        to: environment(2),
        protocol: "tcp".into(),
        port: 5432,
    };
    assert_eq!(node.pass().await.flows, std::slice::from_ref(&expected));
    node.kernel.flush();
    assert_eq!(node.pass().await.flows, [expected]);
}

#[tokio::test]
async fn with_the_setting_off_a_node_does_what_it_did_before() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Off);
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Off);
    assert_eq!(report.problem, None);
    assert_eq!(
        node.kernel.node_table().unwrap(),
        crate::nft::host_port_ruleset(
            node.enforcer.table(),
            &["172.30.0.2", "172.30.0.3"]
                .map(|a| a.parse().unwrap())
                .into(),
            &["192.168.50.2/32".parse().unwrap()],
        )
    );
    assert_eq!(node.kernel.lists.load(Ordering::Relaxed), 0);

    let mut shadow = Node::new(NodeMode::Shadow, SegmentationMode::Off);
    shadow.pass().await;
    assert_eq!(shadow.kernel.node_table(), None);
}

#[tokio::test]
async fn turning_it_off_removes_the_rules_and_the_claim() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    node.pass().await;
    *node.control_plane.setting.lock().unwrap() = SegmentationMode::Off;
    assert_eq!(node.pass().await.applied, SegmentationMode::Off);
    assert!(!node.kernel.node_table().unwrap().contains("seg_"));

    for (mode, restart) in [
        (NodeMode::Off, false),
        (NodeMode::Off, true),
        (NodeMode::Shadow, true),
    ] {
        let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
        node.pass().await;
        *node.control_plane.mode.lock().unwrap() = mode;
        *node.control_plane.setting.lock().unwrap() = SegmentationMode::Off;
        if restart {
            node.restart_agent();
        }
        assert_eq!(node.pass().await.applied, SegmentationMode::Off);
        assert_eq!(node.kernel.node_table(), None, "{mode}, restart {restart}");
    }
}

#[tokio::test]
async fn a_container_restarted_during_an_outage_is_followed() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    node.pass().await;
    node.control_plane.down.store(true, Ordering::Relaxed);
    node.containers.running.lock().unwrap()[0].1 = "172.30.0.9";
    assert!(node.enforcer.reconcile().await.is_err());
    let table = node.kernel.node_table().unwrap();
    assert!(node.isolates());
    assert!(table.contains("172.30.0.9 : goto seg_from_"));
    assert!(!table.contains("172.30.0.2"));
}

#[tokio::test]
async fn a_node_whose_containers_run_in_a_vm_says_it_cannot() {
    for setting in [SegmentationMode::Off, SegmentationMode::Enforce] {
        let mut node = Node::new(NodeMode::Enforce, setting);
        node.kernel.in_a_vm.store(true, Ordering::Relaxed);
        let report = node.pass().await;
        assert!(report.unsupported);
        assert_eq!(report.applied, SegmentationMode::Off);
        assert_eq!(report.problem.as_deref(), Some("needs a Linux node"));
        assert_eq!(node.kernel.lists.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn ipv6_the_filter_never_sees_is_a_problem_only_where_there_is_ipv6() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    node.kernel.no_bridged_ipv6.store(true, Ordering::Relaxed);
    assert_eq!(node.pass().await.applied, SegmentationMode::Enforce);
    node.containers
        .subnets
        .lock()
        .unwrap()
        .push("fd00::/64".parse().unwrap());
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Off);
    assert!(report
        .problem
        .unwrap()
        .contains("bridge-nf-call-ip6tables=1"));
    assert!(node.isolates(), "IPv4 stays isolated");
}

#[tokio::test]
async fn a_node_without_nft_reports_it_and_keeps_its_policies() {
    let mut node = Node::new(NodeMode::Enforce, SegmentationMode::Enforce);
    node.enforcer = with_ebpf(node.enforcer);
    node.kernel.no_nft.store(true, Ordering::Relaxed);
    let report = node.pass().await;
    assert_eq!(report.applied, SegmentationMode::Off);
    assert!(report.problem.unwrap().contains("nft"));
}

#[test]
fn a_docker_network_names_its_bridge_or_is_named_after_its_id() {
    let network = |options: Option<(&str, &str)>, driver: &str| bollard::models::Network {
        name: Some("app".into()),
        id: Some("0123456789abcdef".into()),
        driver: Some(driver.into()),
        options: options.map(|(k, v)| HashMap::from([(k.to_string(), v.to_string())])),
        ipam: Some(bollard::models::Ipam {
            config: Some(vec![bollard::models::IpamConfig {
                subnet: Some("172.30.0.0/16".into()),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let named = workload_network(network(
        Some(("com.docker.network.bridge.name", "br-temps")),
        "bridge",
    ))
    .unwrap();
    assert_eq!(named.bridge.as_deref(), Some("br-temps"));
    assert_eq!(named.subnets, ["172.30.0.0/16".parse().unwrap()]);
    let unnamed = workload_network(network(None, "bridge")).unwrap();
    assert_eq!(unnamed.bridge.as_deref(), Some("br-0123456789ab"));
    assert_eq!(
        workload_network(network(None, "macvlan")).unwrap().bridge,
        None
    );
}
