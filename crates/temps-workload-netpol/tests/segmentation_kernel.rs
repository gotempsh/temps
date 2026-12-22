// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Project isolation in a real kernel: two nodes, each a network namespace
//! with a bridge, containers that are namespaces on those bridges, and the
//! real [`NodeEnforcer`] applying its rules in each node.
//!
//! It needs root, `ip`, `nft`, `python3` and the `br_netfilter` module, and
//! touches nothing outside the namespaces it creates. It runs only when
//! `TEMPS_SEGMENTATION_KERNEL_TEST=1`, which `network-kernel-tests.yml` sets;
//! anywhere else it says so and passes.

#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a test: switched on through the environment, and failing by panicking"
)]

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::IpAddr;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_netpol::enforcer::{Endpoint, ObservedContainer, ENVIRONMENT_LABEL};
use temps_workload_netpol::{
    removal_ruleset, CrossProjectFlow, DnsPolicy, EgressTable, EnforcerError, IdentityMap,
    InstanceSource, NftError, NftExecutor, NodeEnforcer, NodeMode, OverlaySubnet, PolicySnapshot,
    PolicySource, PortQuery, PortResolver, SegmentMember, Segmentation, SegmentationMode,
    SegmentationReport, TableName, WorkloadNetwork,
};

const PORT: u16 = 8080;

fn ip(args: &str) {
    let output = Command::new("ip")
        .args(args.split_whitespace())
        .output()
        .expect("running ip");
    assert!(
        output.status.success(),
        "ip {args}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Every namespace this run made, and the servers in them.
struct Lab {
    prefix: String,
    namespaces: Vec<String>,
    children: Vec<Child>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        for namespace in &self.namespaces {
            let _ = Command::new("ip")
                .args(["netns", "del", namespace])
                .output();
        }
    }
}

const SERVER: &str = "
import socket, sys, threading
def serve(family, addr):
    s = socket.socket(family, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    if family == socket.AF_INET6: s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
    s.bind((addr, int(sys.argv[1]))); s.listen(16)
    print('ready', flush=True)
    def echo(c):
        while True:
            d = c.recv(64)
            if not d: return
            c.sendall(d)
    while True:
        c, _ = s.accept()
        threading.Thread(target=echo, args=(c,), daemon=True).start()
threading.Thread(target=serve, args=(socket.AF_INET6, '::'), daemon=True).start()
serve(socket.AF_INET, '0.0.0.0')
";

/// Connects, then echoes one byte per line read, answering `ok` or `cut`.
const CLIENT: &str = "
import socket, sys
try:
    s = socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=1.5)
except OSError:
    print('blocked', flush=True); sys.exit()
for _ in sys.stdin:
    try:
        s.sendall(b'x')
        print('ok' if s.recv(1) == b'x' else 'cut', flush=True)
    except OSError:
        print('cut', flush=True)
";

impl Lab {
    fn new() -> Self {
        Self {
            prefix: format!("tseg{}", std::process::id()),
            namespaces: Vec::new(),
            children: Vec::new(),
        }
    }

    fn namespace(&mut self, name: &str) -> String {
        let full = format!("{}{name}", self.prefix);
        ip(&format!("netns add {full}"));
        self.namespaces.push(full.clone());
        ip(&format!("-n {full} link set lo up"));
        full
    }

    fn serve(&mut self, namespace: &str) {
        let mut child = Command::new("ip")
            .args(["netns", "exec", namespace, "python3", "-c", SERVER])
            .arg(PORT.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("starting a server");
        let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
        for _ in 0..2 {
            lines.next().expect("the server is ready").expect("text");
        }
        self.children.push(child);
    }

    /// A container of `node` at `.host` of its subnets, serving [`PORT`].
    fn container(&mut self, node: &Node, name: &str, host: u8) -> String {
        let container = self.namespace(name);
        let n = &node.namespace;
        ip(&format!(
            "-n {n} link add v{name} type veth peer name eth0 netns {container}"
        ));
        ip(&format!("-n {n} link set v{name} master br0 up"));
        ip(&format!("-n {container} link set eth0 up"));
        ip(&format!(
            "-n {container} addr add 10.202.{}.{host}/24 dev eth0",
            node.index
        ));
        ip(&format!(
            "-n {container} addr add fd00:{}::{host}/64 dev eth0 nodad",
            node.index
        ));
        ip(&format!(
            "-n {container} route add default via 10.202.{}.1",
            node.index
        ));
        self.serve(&container);
        container
    }
}

struct Connection(Child, BufReader<std::process::ChildStdout>);

impl Connection {
    fn open(from: &str, to: &str) -> Self {
        let mut child = Command::new("ip")
            .args(["netns", "exec", from, "python3", "-c", CLIENT, to])
            .arg(PORT.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("starting a client");
        let out = BufReader::new(child.stdout.take().expect("piped"));
        Self(child, out)
    }

    fn echo(&mut self) -> bool {
        let stdin = self.0.stdin.as_mut().expect("piped");
        // The client is gone when it could not connect.
        let _ = stdin.write_all(b"\n").and_then(|()| stdin.flush());
        let mut answer = String::new();
        self.1.read_line(&mut answer).expect("text");
        answer.trim() == "ok"
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn reaches(from: &str, to: &str) -> bool {
    Connection::open(from, to).echo()
}

/// `nft` in a node's namespace.
struct NodeNft(String);

impl NodeNft {
    fn run(&self, args: &[&str], script: Option<&str>) -> (bool, String) {
        let mut child = Command::new("ip")
            .args(["netns", "exec", &self.0, "nft"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("running nft");
        let mut stdin = child.stdin.take().expect("piped");
        stdin
            .write_all(script.unwrap_or_default().as_bytes())
            .expect("writing the ruleset");
        drop(stdin);
        let output = child.wait_with_output().expect("nft");
        let text = [output.stdout, output.stderr].concat();
        (
            output.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }
}

#[async_trait]
impl NftExecutor for NodeNft {
    async fn apply(&self, ruleset: &str) -> Result<(), NftError> {
        match self.run(&["-f", "-"], Some(ruleset)) {
            (true, _) => Ok(()),
            (false, output) => Err(NftError::Rejected {
                location: self.location(),
                status: 1,
                output: format!("{output}\n{ruleset}"),
            }),
        }
    }
    async fn remove(&self, table: &TableName) -> Result<(), NftError> {
        self.apply(&removal_ruleset(table)).await
    }
    async fn list(&self, table: &TableName) -> Result<Option<String>, NftError> {
        let (found, output) = self.run(&["list", "table", "inet", table.as_str()], None);
        Ok(found.then_some(output))
    }
    fn location(&self) -> String {
        self.0.clone()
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

/// A node's containers (environment, last address byte) and what the control
/// plane tells it.
struct Facts {
    index: u8,
    containers: Mutex<Vec<(Option<i64>, u8)>>,
    mode: Mutex<(NodeMode, SegmentationMode)>,
    remote: Mutex<IdentityMap>,
    report: Mutex<SegmentationReport>,
}

/// Environments 1 and 2 are project 1, 3 and 4 project 2, 9 is in both, like
/// a database linked to the two.
fn members() -> Vec<SegmentMember> {
    [
        (1, vec![1]),
        (2, vec![1]),
        (3, vec![2]),
        (4, vec![2]),
        (9, vec![1, 2]),
    ]
    .into_iter()
    .map(|(id, projects)| SegmentMember {
        workload: environment(id),
        projects: projects.into_iter().collect(),
    })
    .collect()
}

fn environment(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Deployment, id)
}

#[async_trait]
impl InstanceSource for Facts {
    async fn observe(&self) -> Result<Vec<ObservedContainer>, EnforcerError> {
        let containers = self.containers.lock().unwrap();
        Ok(containers
            .iter()
            .map(|(id, host)| ObservedContainer {
                id: format!("c{host}"),
                name: format!("c{host}"),
                labels: id
                    .iter()
                    .map(|id| (ENVIRONMENT_LABEL.to_string(), id.to_string()))
                    .collect(),
                endpoints: vec![Endpoint {
                    network: "overlay".into(),
                    endpoint_id: String::new(),
                    mac: None,
                    ipv4: Some([10, 202, self.index, *host].into()),
                    ipv6: format!("fd00:{}::{host}", self.index).parse().ok(),
                }],
            })
            .collect())
    }
    async fn pid(&self, _container_id: &str) -> Result<Option<i64>, EnforcerError> {
        Ok(None)
    }
    async fn networks(
        &self,
        _names: &BTreeSet<String>,
    ) -> Result<Vec<WorkloadNetwork>, EnforcerError> {
        Ok(vec![WorkloadNetwork {
            name: "overlay".into(),
            bridge: Some("br0".into()),
            subnets: vec![
                format!("10.202.{}.0/24", self.index).parse().unwrap(),
                format!("fd00:{}::/64", self.index).parse().unwrap(),
            ],
        }])
    }
}

#[async_trait]
impl PolicySource for Facts {
    async fn mode(&self) -> Result<NodeMode, EnforcerError> {
        Ok(self.mode.lock().unwrap().0)
    }
    async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
        let other = 3 - self.index;
        let host = |addr: String| format!("{addr}/32").parse().unwrap();
        Ok(PolicySnapshot {
            node_hosts: vec![
                host(format!("192.168.50.{other}")),
                host(format!("10.202.{other}.1")),
            ],
            segmentation: Some(Segmentation {
                mode: self.mode.lock().unwrap().1,
                members: members(),
                subnet: format!("10.202.{}.0/24", self.index).parse().ok(),
                overlay: vec![OverlaySubnet {
                    cidr: format!("10.202.{other}.0/24").parse().unwrap(),
                    attributed: true,
                }],
                remote: self.remote.lock().unwrap().clone(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    fn segmented(&self, report: &SegmentationReport) {
        *self.report.lock().unwrap() = report.clone();
    }
}

struct Node {
    index: u8,
    namespace: String,
    facts: Arc<Facts>,
    enforcer: NodeEnforcer,
}

impl Node {
    fn new(lab: &mut Lab, index: u8, containers: &[(Option<i64>, u8)]) -> Self {
        let namespace = lab.namespace(&format!("n{index}"));
        ip(&format!("-n {namespace} link add br0 type bridge"));
        ip(&format!(
            "-n {namespace} addr add 10.202.{index}.1/24 dev br0"
        ));
        ip(&format!(
            "-n {namespace} addr add fd00:{index}::1/64 dev br0 nodad"
        ));
        ip(&format!("-n {namespace} link set br0 up"));
        ip(&format!(
            "netns exec {namespace} sysctl -qw net.ipv4.ip_forward=1"
        ));
        let facts = Arc::new(Facts {
            index,
            containers: Mutex::new(containers.to_vec()),
            mode: Mutex::new((NodeMode::Enforce, SegmentationMode::Off)),
            remote: Mutex::new(IdentityMap::new()),
            report: Mutex::new(SegmentationReport::default()),
        });
        let enforcer = Self::agent(&namespace, &facts);
        Self {
            index,
            namespace,
            facts,
            enforcer,
        }
    }

    fn agent(namespace: &str, facts: &Arc<Facts>) -> NodeEnforcer {
        NodeEnforcer::new(
            namespace,
            TableName::new("temps_netpol_kernel").unwrap(),
            Arc::new(NodeNft(namespace.to_string())),
            Arc::new(NoPorts),
            facts.clone(),
            facts.clone(),
            Arc::new(ArcSwap::from_pointee(DnsPolicy::open())),
            Arc::new(ArcSwap::from_pointee(EgressTable::default())),
        )
    }

    async fn set(&mut self, node: NodeMode, isolation: SegmentationMode) -> SegmentationReport {
        *self.facts.mode.lock().unwrap() = (node, isolation);
        self.pass().await
    }

    async fn pass(&mut self) -> SegmentationReport {
        self.enforcer.reconcile().await.expect("the pass succeeds");
        self.facts.report.lock().unwrap().clone()
    }
}

/// What the control plane does between passes: tells each node whose
/// addresses the other one reported.
fn exchange(a: &Node, b: &Node) {
    for (to, from) in [(a, b), (b, a)] {
        let mut workloads = from.facts.report.lock().unwrap().workloads.clone();
        workloads.retain_addresses(|addr| matches!(addr, IpAddr::V4(_)));
        *to.facts.remote.lock().unwrap() = workloads;
    }
}

#[tokio::test]
async fn projects_are_isolated_on_a_node_and_across_nodes() {
    if std::env::var("TEMPS_SEGMENTATION_KERNEL_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: set TEMPS_SEGMENTATION_KERNEL_TEST=1 and run as root");
        return;
    }
    let mut lab = Lab::new();
    // Node 1: shop (1), blog (3), their shared database (9), a helper.
    let mut a = Node::new(
        &mut lab,
        1,
        &[(Some(1), 11), (Some(3), 13), (Some(9), 19), (None, 50)],
    );
    // Node 2: shop again (2), blog again (4).
    let mut b = Node::new(&mut lab, 2, &[(Some(2), 12), (Some(4), 14)]);
    let (an, bn) = (a.namespace.clone(), b.namespace.clone());
    ip(&format!(
        "-n {an} link add up type veth peer name up netns {bn}"
    ));
    for (namespace, me, other) in [(&an, 1, 2), (&bn, 2, 1)] {
        ip(&format!(
            "-n {namespace} addr add 192.168.50.{me}/24 dev up"
        ));
        ip(&format!("-n {namespace} link set up up"));
        ip(&format!(
            "-n {namespace} route add 10.202.{other}.0/24 via 192.168.50.{other}"
        ));
    }
    let shop = lab.container(&a, "shop", 11);
    let blog = lab.container(&a, "blog", 13);
    lab.container(&a, "db", 19);
    let helper = lab.container(&a, "help", 50);
    let shop2 = lab.container(&b, "shop2", 12);
    let blog2 = lab.container(&b, "blog2", 14);
    lab.serve(&an);

    // Off: today's behaviour.
    a.pass().await;
    b.pass().await;
    assert!(reaches(&shop, "10.202.1.13"), "off, on one node");
    assert!(reaches(&shop, "10.202.2.14"), "off, across nodes");

    // Observe: everything passes, and is listed.
    for node in [&mut a, &mut b] {
        let report = node.set(NodeMode::Enforce, SegmentationMode::Observe).await;
        assert_eq!(report.applied, SegmentationMode::Observe, "{report:?}");
    }
    exchange(&a, &b);
    a.pass().await;
    b.pass().await;
    assert!(reaches(&shop, "10.202.1.13"), "observe, on one node");
    assert!(reaches(&shop, "10.202.2.14"), "observe, across nodes");
    assert!(reaches(&shop, "10.202.1.19"));
    let flow = |to| CrossProjectFlow {
        from: environment(1),
        to: environment(to),
        protocol: "tcp".into(),
        port: PORT,
    };
    assert_eq!(a.pass().await.flows, [flow(3), flow(4)]);

    // Enforce.
    let mut open = Connection::open(&shop, "10.202.1.13");
    assert!(open.echo(), "a connection between projects before enforce");
    for node in [&mut a, &mut b] {
        let report = node.set(NodeMode::Enforce, SegmentationMode::Enforce).await;
        assert_eq!(report.applied, SegmentationMode::Enforce, "{report:?}");
    }
    assert!(!open.echo(), "it is cut, not grandfathered");
    for (from, to, what) in [
        (&shop, "10.202.1.13", "shop to blog on one node"),
        (&blog, "10.202.1.11", "blog to shop on one node"),
        (&shop, "10.202.2.14", "shop to blog across nodes"),
        (&blog2, "10.202.1.11", "blog to shop across nodes"),
        (&shop, "fd00:1::13", "shop to blog over IPv6"),
    ] {
        assert!(!reaches(from, to), "{what} is refused");
    }
    for (from, to, what) in [
        (&shop, "10.202.2.12", "shop to itself across nodes"),
        (&shop2, "10.202.1.11", "and back"),
        (&shop, "10.202.1.19", "shop to its database"),
        (&blog, "10.202.1.19", "blog to the database it shares"),
        (&blog2, "10.202.1.19", "from another node too"),
        (&shop, "fd00:1::19", "shop to its database over IPv6"),
        (&an, "10.202.1.13", "this node's proxy to a workload"),
        (&bn, "10.202.1.13", "the other node's proxy to a workload"),
        (&shop, "10.202.1.1", "a workload to its node's resolver"),
        (&an, "192.168.50.2", "a node to the other"),
        (&helper, "10.202.1.11", "a helper to a workload"),
    ] {
        if to == "192.168.50.2" {
            lab.serve(&bn);
        }
        assert!(reaches(from, to), "{what} works");
    }

    // A new container is held until the node knows whose it is.
    let new = lab.container(&a, "new", 21);
    assert!(!reaches(&new, "10.202.1.11"), "not identified yet");
    assert!(reaches(&an, "10.202.1.21"), "its health check is not held");
    a.facts.containers.lock().unwrap().push((Some(2), 21));
    a.pass().await;
    assert!(reaches(&new, "10.202.1.11"), "identified as shop's");
    assert!(!reaches(&new, "10.202.1.13"));

    // A restarted agent leaves its rules alone; lost rules come back.
    let nft = NodeNft(an.clone());
    let table = TableName::new("temps_netpol_kernel_hp").unwrap();
    let before = nft.list(&table).await.unwrap().expect("the node table");
    let handle = |listing: &str| {
        listing
            .lines()
            .find(|line| line.contains("temps-segments "))
            .map(|line| line.trim().split(" comment ").nth(1).unwrap().to_string())
    };
    a.enforcer = Node::agent(&an, &a.facts);
    assert_eq!(a.pass().await.applied, SegmentationMode::Enforce);
    let after = nft.list(&table).await.unwrap().expect("the node table");
    assert_eq!(handle(&after), handle(&before));
    assert!(nft.run(&["flush", "ruleset"], None).0);
    assert!(reaches(&shop, "10.202.1.13"), "flushed by someone else");
    assert_eq!(a.pass().await.applied, SegmentationMode::Enforce);
    assert!(!reaches(&shop, "10.202.1.13"), "repaired by the next pass");

    // One node that does not enforce does not open the other.
    b.set(NodeMode::Off, SegmentationMode::Enforce).await;
    assert!(!reaches(&blog2, "10.202.1.11"), "arriving at the other");
    assert!(!reaches(&shop, "10.202.2.14"), "leaving the other");

    // Off again.
    a.set(NodeMode::Enforce, SegmentationMode::Off).await;
    assert!(reaches(&shop, "10.202.1.13"));
    a.set(NodeMode::Off, SegmentationMode::Off).await;
    assert_eq!(nft.list(&table).await.unwrap(), None);
}
