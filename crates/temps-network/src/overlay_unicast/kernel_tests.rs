// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The unicast plans applied to a real Linux kernel.
//!
//! One privileged container holds three overlay nodes, each a network
//! namespace with the production device layout: an underlay link on a shared
//! underlay bridge, a VXLAN device with learning off enslaved to the overlay
//! bridge, and workloads (network namespaces with a veth on the bridge) in
//! the node's subnet. The commands the plans produce run in the node
//! namespaces exactly as the agent runs them on a host. What crosses each
//! node's VXLAN device is read from its interface counters, which is how
//! traffic copied to the wrong node shows up.
//!
//! Skips, with a message, only when Docker is unreachable. Once Docker
//! answers, anything that keeps the lab from coming up (the privileged
//! container, iproute2, network namespaces) fails the test rather than
//! letting it pass without having run.

use super::{
    arp_notify_path, bootstrap, bridge_mac, bridge_mac_update, flood_entry, gateway,
    gateways_to_resolve, observe_routed, reconcile, repair, Devices, KernelCommand,
};
use crate::config::Peer;
use bollard::container::LogOutput;
use bollard::exec::StartExecResults;
use bollard::Docker;
use futures::StreamExt;
use ipnet::Ipv4Net;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex;
use std::time::Duration;
use temps_test_containers::TestContainerExt;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use uuid::Uuid;

const DEVICES: Devices<'static> = Devices {
    bridge: "br0",
    vxlan: "vx0",
};

/// Echo requests per traffic burst, and their payload.
const PINGS: u64 = 100;
const PAYLOAD: u64 = 1200;
/// What a node outside a conversation may still receive while it runs:
/// broadcast ARP for gateways and workloads, a few hundred bytes. Copies of
/// the burst itself would be more than `PINGS * PAYLOAD`.
const BROADCAST_ONLY: u64 = 8 * 1024;

struct Output {
    code: i64,
    stdout: String,
    stderr: String,
}

/// A node: namespace `n<index>`, subnet `10.244.<index>.0/24`.
#[derive(Clone, Copy)]
struct Node {
    index: u8,
    underlay: Ipv4Addr,
}

impl Node {
    fn new(index: u8, underlay_host: u8) -> Self {
        Self {
            index,
            underlay: Ipv4Addr::new(192, 0, 2, underlay_host),
        }
    }

    fn ns(self) -> String {
        format!("n{}", self.index)
    }

    fn cidr(self) -> Ipv4Net {
        Ipv4Net::new(Ipv4Addr::new(10, 244, self.index, 0), 24).unwrap()
    }

    fn gateway(self) -> Ipv4Addr {
        gateway(self.cidr())
    }

    fn workload_ip(self, host: u8) -> Ipv4Addr {
        Ipv4Addr::new(10, 244, self.index, host)
    }

    fn peer(self) -> Peer {
        Peer {
            node_id: Uuid::from_u128(u128::from(self.index)),
            compute_cidr: self.cidr(),
            underlay_address: IpAddr::V4(self.underlay),
        }
    }
}

fn peers_of(node: Node, nodes: &[Node]) -> Vec<Peer> {
    nodes
        .iter()
        .filter(|other| other.index != node.index)
        .map(|other| other.peer())
        .collect()
}

/// The Alpine release of the lab and its package helper.
const LAB_IMAGE_TAG: &str = "3.22";

/// Run `argv` in container `id`.
async fn exec(docker: &Docker, id: &str, argv: &[&str]) -> Output {
    let exec = docker
        .create_exec(
            id,
            bollard::models::ExecConfig {
                cmd: Some(argv.iter().map(|arg| (*arg).to_string()).collect()),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("create exec");
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let StartExecResults::Attached { mut output, .. } =
        docker.start_exec(&exec.id, None).await.expect("start exec")
    {
        while let Some(chunk) = output.next().await {
            match chunk.expect("exec output") {
                LogOutput::StdOut { message } => {
                    stdout.push_str(&String::from_utf8_lossy(&message))
                }
                LogOutput::StdErr { message } => {
                    stderr.push_str(&String::from_utf8_lossy(&message))
                }
                _ => {}
            }
        }
    }
    let code = docker
        .inspect_exec(&exec.id)
        .await
        .expect("inspect exec")
        .exit_code
        .unwrap_or(-1);
    Output {
        code,
        stdout,
        stderr,
    }
}

/// Fail the test, naming the setup step, when it did not succeed.
fn expect_step(step: &str, output: &Output) {
    assert_eq!(
        output.code, 0,
        "lab setup step `{step}` failed with exit code {}\nstdout: {}\nstderr: {}",
        output.code, output.stdout, output.stderr
    );
}

struct Lab {
    docker: Docker,
    container: ContainerAsync<GenericImage>,
    /// Per node, the peers it routes, as the agent keeps it between ticks.
    routed: Mutex<HashMap<u8, HashSet<Uuid>>>,
}

impl Lab {
    async fn start() -> Option<Self> {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) => docker,
            Err(error) => {
                eprintln!("skipping overlay kernel test: no Docker client: {error}");
                return None;
            }
        };
        if let Err(error) = docker.ping().await {
            eprintln!("skipping overlay kernel test: Docker is unreachable: {error}");
            return None;
        }
        // The lab installs iproute2 offline. A container on its own network
        // may have no working DNS (nested Docker gives it none), so a helper
        // on the host's network, which reaches the registry like the daemon
        // does, fetches the packages and they are copied across. The lab
        // itself never needs the network.
        let helper = GenericImage::new("alpine", LAB_IMAGE_TAG)
            .with_cmd(["sleep", "300"])
            .with_network("host")
            .with_test_labels()
            .start()
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "lab setup: Docker is reachable but the package helper did not start: {error}"
                )
            });
        let fetched = exec(
            &docker,
            helper.id(),
            &[
                "sh",
                "-c",
                "apk update -q && mkdir -p /lab-packages \
                 && apk fetch -q -R -o /lab-packages iproute2",
            ],
        )
        .await;
        expect_step("fetch iproute2 packages on the host network", &fetched);
        let packages = docker
            .download_from_container(
                helper.id(),
                Some(
                    bollard::query_parameters::DownloadFromContainerOptionsBuilder::new()
                        .path("/lab-packages")
                        .build(),
                ),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|error| panic!("lab setup: copying the packages out: {error}"));
        drop(helper);

        let container = GenericImage::new("alpine", LAB_IMAGE_TAG)
            .with_cmd(["sleep", "900"])
            .with_privileged(true)
            .with_test_labels()
            .start()
            .await
            .unwrap_or_else(|error| {
                panic!("lab setup: Docker is reachable but the privileged lab container did not start: {error}")
            });
        docker
            .upload_to_container(
                container.id(),
                Some(
                    bollard::query_parameters::UploadToContainerOptionsBuilder::new()
                        .path("/")
                        .build(),
                ),
                bollard::body_stream(futures::stream::iter(packages)),
            )
            .await
            .unwrap_or_else(|error| panic!("lab setup: copying the packages in: {error}"));
        let lab = Self {
            docker,
            container,
            routed: Mutex::new(HashMap::new()),
        };
        expect_step(
            "install iproute2 offline",
            &lab.sh("apk add -q --no-network /lab-packages/*.apk").await,
        );
        let probe = lab.sh("ip netns add probe && ip netns del probe").await;
        if probe.code != 0 {
            eprintln!(
                "skipping overlay kernel test: this kernel or runtime cannot create a network \
                 namespace even in a privileged container (exit {}): {}",
                probe.code,
                probe.stderr.trim()
            );
            return None;
        }
        expect_step(
            "create the underlay bridge",
            &lab.sh("ip link add ul0 type bridge && ip link set ul0 up")
                .await,
        );
        Some(lab)
    }

    async fn run(&self, argv: Vec<String>) -> Output {
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        exec(&self.docker, self.container.id(), &argv).await
    }

    async fn sh(&self, script: &str) -> Output {
        self.run(vec!["sh".into(), "-c".into(), script.into()])
            .await
    }

    async fn ok(&self, script: &str) -> String {
        let out = self.sh(script).await;
        assert_eq!(
            out.code, 0,
            "`{script}` failed\nstdout: {}\nstderr: {}",
            out.stdout, out.stderr
        );
        out.stdout
    }

    /// Run plan commands in `node`'s namespace with the agent's rule: a
    /// delete of something already gone succeeds.
    async fn apply(&self, node: Node, commands: &[KernelCommand]) {
        for command in commands {
            let mut argv = vec![
                "ip".to_string(),
                "netns".to_string(),
                "exec".to_string(),
                node.ns(),
                command.program.as_str().to_string(),
            ];
            argv.extend(command.args.iter().cloned());
            let out = self.run(argv).await;
            assert!(
                out.code == 0 || command.failure_is_absence(&out.stderr),
                "`{command}` failed in {}: {}",
                node.ns(),
                out.stderr
            );
        }
    }

    /// A node with the production device layout and no peers yet.
    async fn add_node(&self, node: Node) {
        let ns = node.ns();
        let i = node.index;
        let underlay = node.underlay;
        let gw = node.gateway();
        self.ok(&format!(
            "set -e
             ip netns add {ns}
             ip link add u{i} type veth peer name ul netns {ns}
             ip link set u{i} master ul0 up
             ip -n {ns} link set lo up
             ip -n {ns} addr add {underlay}/24 dev ul
             ip -n {ns} link set ul up
             ip -n {ns} link add br0 type bridge
             ip -n {ns} addr add {gw}/24 dev br0
             ip -n {ns} link set br0 up
             ip -n {ns} link add vx0 type vxlan id 42 local {underlay} dstport 4789 dev ul nolearning
             ip -n {ns} link set vx0 master br0 up
             ip netns exec {ns} sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward; \
               echo 1 > /proc/sys/net/ipv4/conf/all/rp_filter; \
               echo 1 > /proc/sys/net/ipv4/conf/default/rp_filter'"
        ))
        .await;
    }

    /// Move `node` to a new underlay address, rebuilding its VXLAN device
    /// as the agent's bootstrap does when the local address changes.
    async fn move_underlay(&self, from: Node, to: Node) {
        let ns = from.ns();
        let (old, new) = (from.underlay, to.underlay);
        self.ok(&format!(
            "set -e
             ip -n {ns} addr del {old}/24 dev ul
             ip -n {ns} addr add {new}/24 dev ul
             ip -n {ns} link del vx0
             ip -n {ns} link add vx0 type vxlan id 42 local {new} dstport 4789 dev ul nolearning
             ip -n {ns} link set vx0 master br0 up"
        ))
        .await;
    }

    /// A workload namespace `name` on `node`'s bridge at `address`.
    async fn add_workload(&self, node: Node, name: &str, address: Ipv4Addr) {
        let ns = node.ns();
        let gw = node.gateway();
        self.ok(&format!(
            "set -e
             ip netns add {name}
             ip link add h-{name} netns {ns} type veth peer name eth0 netns {name}
             ip -n {ns} link set h-{name} master br0 up
             ip -n {name} link set lo up
             ip -n {name} addr add {address}/24 dev eth0
             ip -n {name} link set eth0 up
             ip -n {name} route add default via {gw}"
        ))
        .await;
    }

    /// Remove a workload at once. `ip netns del` alone only unmounts the
    /// namespace: the kernel destroys it, and its veth with it, later and
    /// asynchronously, so for a moment the workload could still answer.
    /// Deleting the veth removes both of its ends before this returns.
    async fn remove_workload(&self, name: &str) {
        self.ok(&format!(
            "ip -n {name} link del eth0 && ip netns del {name}"
        ))
        .await;
    }

    /// The layout before this change: broadcast entries only, and each
    /// peer's subnet routed straight onto the bridge.
    async fn apply_flooding_layout(&self, node: Node, nodes: &[Node]) {
        for peer in peers_of(node, nodes) {
            self.apply(node, &[flood_entry(DEVICES.vxlan, peer.underlay_address)])
                .await;
            self.ok(&format!(
                "ip -n {} route add {} dev br0 src {}",
                node.ns(),
                peer.compute_cidr,
                node.gateway()
            ))
            .await;
        }
    }

    fn routed_of(&self, node: Node) -> HashSet<Uuid> {
        self.routed
            .lock()
            .unwrap()
            .get(&node.index)
            .cloned()
            .unwrap_or_default()
    }

    fn set_routed(&self, node: Node, routed: HashSet<Uuid>) {
        self.routed.lock().unwrap().insert(node.index, routed);
    }

    async fn arp_table(&self, node: Node) -> String {
        self.ok(&format!("ip netns exec {} cat /proc/net/arp", node.ns()))
            .await
    }

    /// Upgrade every node in `nodes`, then let each settle: what restarting
    /// them one after another and their next reconcile tick do.
    async fn apply_unicast_layout_everywhere(&self, nodes: &[Node]) {
        for node in nodes {
            self.upgrade(*node, nodes).await;
        }
        for node in nodes {
            self.settle(*node, nodes).await;
        }
    }

    /// What the agent's reconcile tick does on `node` with an unchanged peer
    /// list: resolve the gateways of peers not seen routed yet (the agent
    /// sends each a datagram; a ping does the same here), then move every
    /// peer seen routed to its gateway.
    async fn settle(&self, node: Node, nodes: &[Node]) {
        let peers = peers_of(node, nodes);
        let before = self.routed_of(node);
        let table = self.arp_table(node).await;
        for gateway in gateways_to_resolve(&table, DEVICES.bridge, &peers, &before) {
            let _ = self
                .sh(&format!(
                    "ip netns exec {} ping -q -c 1 -W 1 {gateway}",
                    node.ns()
                ))
                .await;
        }
        let table = self.arp_table(node).await;
        let after = observe_routed(&table, DEVICES.bridge, &peers, &before);
        let plan = reconcile(
            DEVICES,
            Some(node.gateway()),
            (&peers, &before),
            (&peers, &after),
        );
        self.apply(node, &plan).await;
        self.set_routed(node, after);
    }

    /// Whether the VXLAN port floods unknown unicast: its `flood` flag, not
    /// `mcast_flood` or `bcast_flood`, which are printed beside it.
    async fn flooding(&self, node: Node) -> bool {
        let shown = self
            .ok(&format!("bridge -n {} -d link show dev vx0", node.ns()))
            .await;
        let fields: Vec<&str> = shown.split_whitespace().collect();
        let flag = fields
            .windows(2)
            .find(|pair| pair[0] == "flood")
            .map(|pair| pair[1]);
        match flag {
            Some("on") => true,
            Some("off") => false,
            other => panic!("no flood flag on vx0 of {} ({other:?}): {shown}", node.ns()),
        }
    }

    /// What the agent's bootstrap does on `node`: the bridge MAC (announced
    /// through `arp_notify`), then every peer in the layout this node's ARP
    /// table shows for it.
    async fn upgrade(&self, node: Node, nodes: &[Node]) {
        let current = self
            .ok(&format!(
                "ip netns exec {} cat /sys/class/net/br0/address",
                node.ns()
            ))
            .await;
        if let Some(command) = bridge_mac_update(DEVICES, node.cidr(), &current) {
            self.ok(&format!(
                "ip netns exec {} sh -c 'echo 1 > {}'",
                node.ns(),
                arp_notify_path(DEVICES.bridge)
            ))
            .await;
            self.apply(node, &[command]).await;
        }
        let peers = peers_of(node, nodes);
        let table = self.arp_table(node).await;
        let routed = observe_routed(&table, DEVICES.bridge, &peers, &self.routed_of(node));
        let plan = bootstrap(DEVICES, Some(node.gateway()), &peers, &routed);
        self.apply(node, &plan).await;
        self.set_routed(node, routed);
    }

    async fn vxlan_rx_bytes(&self, node: Node) -> u64 {
        self.ok(&format!(
            "ip netns exec {} cat /sys/class/net/vx0/statistics/rx_bytes",
            node.ns()
        ))
        .await
        .trim()
        .parse()
        .expect("rx_bytes is a number")
    }

    /// A burst of echo requests; true when they were answered.
    async fn ping(&self, from: &str, to: Ipv4Addr) -> bool {
        self.sh(&format!(
            "ip netns exec {from} ping -q -c {PINGS} -s {PAYLOAD} -i 0.01 -w 15 {to}"
        ))
        .await
        .code
            == 0
    }

    /// Bytes each of `watched` received on its VXLAN device while `from`
    /// pinged `to`, and whether the pings were answered.
    async fn burst(&self, from: &str, to: Ipv4Addr, watched: &[Node]) -> (bool, Vec<u64>) {
        let mut before = Vec::new();
        for node in watched {
            before.push(self.vxlan_rx_bytes(*node).await);
        }
        let answered = self.ping(from, to).await;
        let mut received = Vec::new();
        for (node, before) in watched.iter().zip(before) {
            received.push(self.vxlan_rx_bytes(*node).await - before);
        }
        (answered, received)
    }

    /// The VXLAN port's configured forwarding entries, sorted; entries the
    /// bridge learned from passing traffic come and go and are left out.
    async fn fdb(&self, node: Node) -> String {
        let shown = self
            .ok(&format!("bridge -n {} fdb show dev vx0", node.ns()))
            .await;
        let mut lines: Vec<&str> = shown
            .lines()
            .filter(|line| line.contains("static") || line.contains("permanent"))
            .collect();
        lines.sort_unstable();
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    async fn bridge_address(&self, node: Node) -> String {
        self.ok(&format!(
            "ip netns exec {} cat /sys/class/net/br0/address",
            node.ns()
        ))
        .await
        .trim()
        .to_string()
    }

    /// Attach a port whose MAC sorts below every other to `node`'s bridge,
    /// then detach it, returning the bridge MAC while it was attached and
    /// after it left.
    async fn attach_and_detach_low_port(&self, node: Node) -> (String, String) {
        let ns = node.ns();
        self.ok(&format!(
            "set -e
             ip -n {ns} link add low0 type dummy
             ip -n {ns} link set low0 address 02:00:00:00:00:01
             ip -n {ns} link set low0 master br0 up"
        ))
        .await;
        let attached = self.bridge_address(node).await;
        self.ok(&format!("ip -n {ns} link del low0")).await;
        (attached, self.bridge_address(node).await)
    }

    async fn routes(&self, node: Node) -> String {
        self.ok(&format!("ip -n {} route show", node.ns())).await
    }
}

#[tokio::test]
async fn a_frame_for_a_remote_workload_reaches_only_the_node_hosting_it() {
    let Some(lab) = Lab::start().await else {
        return;
    };
    let (n1, n2, n3) = (Node::new(1, 11), Node::new(2, 12), Node::new(3, 13));
    let nodes = [n1, n2, n3];
    for node in nodes {
        lab.add_node(node).await;
    }
    lab.add_workload(n1, "w1", n1.workload_ip(10)).await;
    lab.add_workload(n2, "w2", n2.workload_ip(10)).await;
    lab.add_workload(n3, "w3", n3.workload_ip(10)).await;

    // The layout before the change copies the conversation to the third
    // node: this is the defect, reproduced.
    for node in nodes {
        lab.apply_flooding_layout(node, &nodes).await;
    }
    let (answered, received) = lab.burst("w1", n2.workload_ip(10), &[n3]).await;
    assert!(answered, "the flooding layout still delivers");
    assert!(
        received[0] > PINGS * PAYLOAD,
        "without unicast entries the bystander receives the traffic ({} bytes)",
        received[0]
    );

    // Upgrade every node in place, as a restarted agent does.
    let gateway_mac = bridge_mac(n1.cidr()).to_string();
    // A neighbour entry refreshed less than a second ago ignores an
    // unsolicited update (the kernel's `locktime`).
    tokio::time::sleep(Duration::from_millis(1200)).await;
    lab.apply_unicast_layout_everywhere(&nodes).await;
    for node in nodes {
        assert_eq!(
            lab.routed_of(node).len(),
            2,
            "every upgraded peer is seen routed from {}",
            node.ns()
        );
        assert!(
            !lab.flooding(node).await,
            "no unknown-unicast flooding on {}",
            node.ns()
        );
    }
    let mut announced = false;
    for _ in 0..20 {
        let neighbour = lab
            .ok(&format!("ip -n w1 neigh show {}", n1.gateway()))
            .await;
        if neighbour.contains(&gateway_mac) {
            announced = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        announced,
        "the gratuitous ARP moves the workload's gateway entry to the new bridge MAC"
    );
    let routes = lab.routes(n1).await;
    assert!(
        routes.contains(&format!("{} via {} dev br0", n2.cidr(), n2.gateway())),
        "the route through the bridge was replaced, not duplicated:\n{routes}"
    );
    assert_eq!(
        routes.matches(&n2.cidr().to_string()).count(),
        1,
        "{routes}"
    );

    let (answered, received) = lab.burst("w1", n2.workload_ip(10), &[n2, n3]).await;
    assert!(
        answered,
        "workloads on different nodes still reach each other"
    );
    assert!(
        received[0] > PINGS * PAYLOAD,
        "the destination node carries the traffic"
    );
    assert!(
        received[1] < BROADCAST_ONLY,
        "the bystander receives at most broadcast ({} bytes)",
        received[1]
    );
    let (answered, received) = lab.burst("w3", n1.workload_ip(10), &[n2]).await;
    assert!(answered);
    assert!(received[0] < BROADCAST_ONLY, "{} bytes", received[0]);

    // A workload added, moved and removed needs no command at all: its
    // address belongs to its node's subnet, which is already routed.
    let fdb_before = lab.fdb(n1).await;
    let routes_before = lab.routes(n1).await;

    lab.add_workload(n2, "w4", n2.workload_ip(11)).await;
    let (answered, received) = lab.burst("w1", n2.workload_ip(11), &[n3]).await;
    assert!(answered, "a new workload is reachable at once");
    assert!(received[0] < BROADCAST_ONLY, "{} bytes", received[0]);

    lab.remove_workload("w4").await;
    lab.add_workload(n3, "w4", n3.workload_ip(11)).await;
    let (answered, received) = lab.burst("w1", n3.workload_ip(11), &[n2]).await;
    assert!(
        answered,
        "a workload moved to another node is reachable there"
    );
    assert!(
        received[0] < BROADCAST_ONLY,
        "its old node no longer sees its traffic ({} bytes)",
        received[0]
    );

    lab.remove_workload("w4").await;
    let unanswered = lab
        .sh(&format!(
            "ip netns exec w1 ping -q -c 3 -W 1 {}",
            n3.workload_ip(11)
        ))
        .await;
    assert_ne!(unanswered.code, 0, "a removed workload no longer answers");
    let received = lab.vxlan_rx_bytes(n2).await;
    let _ = lab
        .sh(&format!(
            "ip netns exec w1 ping -q -c {PINGS} -s {PAYLOAD} -i 0.01 -w 3 {}",
            n3.workload_ip(11)
        ))
        .await;
    let received = lab.vxlan_rx_bytes(n2).await - received;
    assert!(
        received < BROADCAST_ONLY,
        "traffic to a removed workload is not flooded to other nodes ({received} bytes)"
    );

    assert_eq!(
        lab.fdb(n1).await,
        fdb_before,
        "workload churn wrote no FDB entry"
    );
    assert_eq!(
        lab.routes(n1).await,
        routes_before,
        "workload churn wrote no route"
    );
}

#[tokio::test]
async fn a_peer_that_moves_or_leaves_has_only_its_own_entries_rewritten() {
    let Some(lab) = Lab::start().await else {
        return;
    };
    let (n1, n2, n3) = (Node::new(1, 11), Node::new(2, 12), Node::new(3, 13));
    let nodes = [n1, n2, n3];
    for node in nodes {
        lab.add_node(node).await;
    }
    lab.add_workload(n1, "w1", n1.workload_ip(10)).await;
    lab.add_workload(n2, "w2", n2.workload_ip(10)).await;
    lab.add_workload(n3, "w3", n3.workload_ip(10)).await;

    // Left to the kernel, the bridge takes its lowest port's MAC and changes
    // it when that port goes: the gateway every workload resolved is gone.
    let unset = lab.bridge_address(n1).await;
    let (attached, _) = lab.attach_and_detach_low_port(n1).await;
    assert_eq!(attached, "02:00:00:00:00:01", "the defect, reproduced");
    assert_ne!(attached, unset);

    lab.apply_unicast_layout_everywhere(&nodes).await;
    let fixed = bridge_mac(n1.cidr()).to_string();
    assert_eq!(lab.bridge_address(n1).await, fixed);
    let (attached, detached) = lab.attach_and_detach_low_port(n1).await;
    assert_eq!(
        attached, fixed,
        "a lower-MAC port does not move the bridge MAC"
    );
    assert_eq!(detached, fixed, "nor does its departure");
    assert!(lab.ping("w1", n2.workload_ip(10)).await);

    // Idempotent: a second bootstrap changes nothing.
    let fdb = lab.fdb(n1).await;
    let routes = lab.routes(n1).await;
    lab.upgrade(n1, &nodes).await;
    assert_eq!(lab.fdb(n1).await, fdb);
    assert_eq!(
        lab.routes(n1).await,
        routes,
        "the peers stay routed across a restart"
    );
    assert_eq!(
        lab.bridge_address(n1).await,
        fixed,
        "and does not touch the MAC"
    );
    assert!(lab.ping("w1", n2.workload_ip(10)).await);

    // An apply that fails part-way, then the control plane sends the old
    // peer list again: the repair restores exactly the healthy state. Here
    // n2's removal stops after its route and bridge entry are gone.
    let healthy_fdb = lab.fdb(n1).await;
    let healthy_routes = lab.routes(n1).await;
    let attempted = peers_of(n1, &[n1, n3]);
    let routed = lab.routed_of(n1);
    let removal = reconcile(
        DEVICES,
        Some(n1.gateway()),
        (&peers_of(n1, &nodes), &routed),
        (&attempted, &routed),
    );
    lab.apply(n1, &removal[..2]).await;
    assert!(
        !lab.ping("w1", n2.workload_ip(10)).await,
        "the half-applied removal cut n2 off"
    );
    let mut seen = peers_of(n1, &nodes);
    seen.extend(attempted);
    lab.apply(
        n1,
        &repair(
            DEVICES,
            Some(n1.gateway()),
            &seen,
            &peers_of(n1, &nodes),
            &routed,
        ),
    )
    .await;
    assert_eq!(
        lab.fdb(n1).await,
        healthy_fdb,
        "the repair restores every entry"
    );
    assert_eq!(lab.routes(n1).await, healthy_routes, "and every route");
    assert!(
        lab.ping("w1", n2.workload_ip(10)).await,
        "n2 is reachable again"
    );

    // n2 moves to a new underlay address.
    let moved = Node::new(2, 22);
    lab.move_underlay(n2, moved).await;
    let after = [n1, moved, n3];
    lab.upgrade(moved, &after).await;
    lab.settle(moved, &after).await;
    for node in [n1, n3] {
        let routed = lab.routed_of(node);
        let plan = reconcile(
            DEVICES,
            Some(node.gateway()),
            (&peers_of(node, &nodes), &routed),
            (&peers_of(node, &after), &routed),
        );
        lab.apply(node, &plan).await;
    }
    let fdb = lab.fdb(n1).await;
    let mac = bridge_mac(n2.cidr()).to_string();
    assert!(
        fdb.contains(&format!("{mac} dst {}", moved.underlay)),
        "the peer's MAC follows it to its new underlay:\n{fdb}"
    );
    assert!(
        !fdb.contains(&n2.underlay.to_string()),
        "nothing points at the old underlay any more:\n{fdb}"
    );
    let (answered, received) = lab.burst("w1", n2.workload_ip(10), &[moved, n3]).await;
    assert!(answered, "the moved peer is reachable");
    assert!(received[0] > PINGS * PAYLOAD);
    assert!(received[1] < BROADCAST_ONLY, "{} bytes", received[1]);

    // n2 leaves the cluster.
    let remaining = [n1, n3];
    let routed = lab.routed_of(n1);
    let plan = reconcile(
        DEVICES,
        Some(n1.gateway()),
        (&peers_of(n1, &after), &routed),
        (&peers_of(n1, &remaining), &routed),
    );
    lab.apply(n1, &plan).await;
    // Applying a removal twice finds everything already gone and succeeds.
    lab.apply(n1, &plan).await;
    let fdb = lab.fdb(n1).await;
    assert!(
        !fdb.contains(&mac),
        "the departed peer's MAC is gone:\n{fdb}"
    );
    assert!(
        !fdb.contains(&moved.underlay.to_string()),
        "its broadcast entry is gone:\n{fdb}"
    );
    assert!(
        fdb.contains(&bridge_mac(n3.cidr()).to_string()),
        "the remaining peer's entries stay:\n{fdb}"
    );
    let routes = lab.routes(n1).await;
    assert!(
        !routes.contains(&n2.cidr().to_string()),
        "the departed peer's route is gone:\n{routes}"
    );
    assert!(
        lab.ping("w1", n3.workload_ip(10)).await,
        "the remaining peer is reachable"
    );
}

#[tokio::test]
async fn a_cluster_mid_upgrade_stays_reachable_both_ways_and_routes_upgraded_pairs() {
    let Some(lab) = Lab::start().await else {
        return;
    };
    let (n1, n2, n3) = (Node::new(1, 11), Node::new(2, 12), Node::new(3, 13));
    let nodes = [n1, n2, n3];
    for node in nodes {
        lab.add_node(node).await;
    }
    lab.add_workload(n1, "w1", n1.workload_ip(10)).await;
    lab.add_workload(n2, "w2", n2.workload_ip(10)).await;
    lab.add_workload(n3, "w3", n3.workload_ip(10)).await;

    // n1 still runs the earlier version; n2 and n3 have been upgraded.
    lab.apply_flooding_layout(n1, &nodes).await;
    lab.upgrade(n2, &nodes).await;
    lab.upgrade(n3, &nodes).await;
    lab.settle(n2, &nodes).await;
    lab.settle(n3, &nodes).await;

    let routes = lab.routes(n2).await;
    assert!(
        routes.contains(&format!("{} via {} dev br0", n3.cidr(), n3.gateway())),
        "the upgraded peer is routed through its gateway:\n{routes}"
    );
    assert!(
        routes.contains(&format!("{} dev br0", n1.cidr()))
            && !routes.contains(&format!("{} via", n1.cidr())),
        "the earlier node keeps the route it expects:\n{routes}"
    );
    assert!(
        lab.flooding(n2).await,
        "unknown unicast still floods while a peer is on the earlier layout"
    );

    let workloads = [("w1", n1), ("w2", n2), ("w3", n3)];
    for (from, _) in workloads {
        for (to_name, to) in workloads {
            if from != to_name {
                assert!(
                    lab.ping(from, to.workload_ip(10)).await,
                    "{from} reaches {to_name} mid-upgrade"
                );
            }
        }
    }
    // n2 still holds a neighbour entry for w1, but the bridge forgets the
    // port it learned w1's MAC on, as when that entry ages out first: the
    // frame must still reach the earlier node.
    let neighbour = lab
        .ok(&format!(
            "ip -n {} neigh show {}",
            n2.ns(),
            n1.workload_ip(10)
        ))
        .await;
    assert!(
        neighbour.contains("lladdr"),
        "n2 resolved w1 through the bridged route: {neighbour}"
    );
    lab.ok(&format!(
        "ip -n {} link set vx0 type bridge_slave fdb_flush",
        n2.ns()
    ))
    .await;
    let learned = lab
        .ok(&format!("bridge -n {} fdb show dev vx0 master", n2.ns()))
        .await;
    assert!(
        !learned.lines().any(|line| !line.contains("static")
            && !line.contains("permanent")
            && !line.contains("00:00:00:00:00:00")),
        "the learned entries are gone: {learned}"
    );
    assert!(
        lab.ping("w2", n1.workload_ip(10)).await,
        "w2 reaches w1 on the earlier node with its MAC forgotten by the bridge"
    );

    let (answered, received) = lab.burst("w2", n3.workload_ip(10), &[n1]).await;
    assert!(answered);
    assert!(
        received[0] < BROADCAST_ONLY,
        "traffic between upgraded nodes is not copied to the earlier one ({} bytes)",
        received[0]
    );

    // n1 upgrades; its new bridge MAC is announced and the others route it.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    lab.upgrade(n1, &nodes).await;
    for node in nodes {
        lab.settle(node, &nodes).await;
    }
    for node in nodes {
        assert_eq!(
            lab.routed_of(node).len(),
            2,
            "{} routes both peers once all are upgraded",
            node.ns()
        );
        assert!(!lab.flooding(node).await, "{} stops flooding", node.ns());
    }
    for (from, _) in workloads {
        for (to_name, to) in workloads {
            if from != to_name {
                assert!(
                    lab.ping(from, to.workload_ip(10)).await,
                    "{from} reaches {to_name} after the upgrade"
                );
            }
        }
    }
}
