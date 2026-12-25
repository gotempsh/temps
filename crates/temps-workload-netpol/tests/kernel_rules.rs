// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The rules a node applies, judged by a real kernel.
//!
//! The production enforcer and executor run against network namespaces laid
//! out like a Docker host: a bridge with three "containers" on it, a machine
//! on another network (an operator, a client) and the host itself. Containers
//! are namespaces, so no Docker daemon is involved; what the enforcer
//! observes is scripted.
//!
//! It loads nftables rules into the network namespace it runs in, so it
//! refuses to run in the host's. `network-kernel-tests.yml` runs it with
//! `sudo unshare --net --mount <test binary> --ignored`.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test: panicking is how a step fails"
)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use temps_workload::{labels, WorkloadKind, WorkloadRef};
use temps_workload_netpol::enforcer::{Endpoint, ObservedContainer};
use temps_workload_netpol::hold::ObservedNetwork;
use temps_workload_netpol::nft::PublishedPort;
use temps_workload_netpol::{
    Action, Direction, DnsPolicy, EgressTable, EnforcerError, HostNft, InstanceSource, L4Protocol,
    NftError, NodeEnforcer, NodeMode, Origin, PassOutcome, Peer, PolicySnapshot, PortQuery,
    PortRange, PortResolver, Profile, Rule, StaticPolicySource, TableName, WorkloadPolicy,
};

const SUBNET: &str = "10.231.0.0/24";
const HOST: &str = "10.231.0.1";
const SANDBOX: &str = "10.231.0.2";
const NEIGHBOUR: &str = "10.231.0.3";
const DATABASE: &str = "10.231.0.4";
const HOST_ON_LAN: &str = "10.232.0.1";

/// A service of the host (its resolver, its proxy).
const HOST_SERVICE: u16 = 9000;
/// The database's published port: on the host, as Docker's userland proxy
/// listens.
const PUBLISHED: u16 = 15432;
const ALLOWED: u16 = 7000;
const REFUSED: u16 = 7001;
/// Link-local addresses of the host and the database on the bridge.
const HOST_LINK_LOCAL: &str = "fe80::e7:1";
const DATABASE_LINK_LOCAL: &str = "fe80::e7:4";
const NEIGHBOUR_LINK_LOCAL: &str = "fe80::e7:3";
/// Where the host publishes the sandbox's `ALLOWED` port with DNAT.
const TRANSLATED: u16 = 18080;
const LAN: &str = "10.232.0.2";

const ECHO_SERVER: &str = r#"
import socket, socketserver, sys, threading, time
class Echo(socketserver.StreamRequestHandler):
    def handle(self):
        for line in self.rfile:
            if line == b"later\n":
                time.sleep(3)
            self.wfile.write(line)
class Server(socketserver.ThreadingTCPServer):
    # Dual stack: IPv4 as well.
    address_family = socket.AF_INET6
    allow_reuse_address = True
    daemon_threads = True
servers = [Server(("::", int(p)), Echo) for p in sys.argv[1:]]
for s in servers:
    threading.Thread(target=s.serve_forever).start()
print("ready", flush=True)
"#;

/// Connects once, then echoes a line for every line it is given.
const ECHO_CLIENT: &str = r#"
import socket, sys
s = socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=2)
f = s.makefile("rw")
print("open", flush=True)
for line in sys.stdin:
    s.settimeout(10 if line == "later\n" else 2)
    try:
        f.write(line); f.flush()
        print("ok" if f.readline() == line else "closed", flush=True)
    except OSError as e:
        print("lost", flush=True)
"#;

fn run(program: &str, args: &[&str]) {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ip(args: &str) {
    run("ip", &args.split_whitespace().collect::<Vec<_>>());
}

/// `python3 -c script args`, in a namespace or on the "host".
fn python(namespace: Option<&str>, script: &str, args: &[String]) -> Command {
    let mut command = match namespace {
        Some(namespace) => {
            let mut command = Command::new("ip");
            command.args(["netns", "exec", namespace, "python3"]);
            command
        }
        None => Command::new("python3"),
    };
    command.args(["-u", "-c", script]).args(args);
    command
}

/// A child process, killed when the test ends.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(namespace: Option<&str>, ports: &[u16]) -> Process {
    let ports: Vec<String> = ports.iter().map(ToString::to_string).collect();
    let mut child = python(namespace, ECHO_SERVER, &ports)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready", "echo server in {namespace:?}");
    Process(child)
}

/// A connection that stays open across passes.
struct Connection {
    process: Process,
    answers: BufReader<std::process::ChildStdout>,
}

impl Connection {
    fn open(namespace: Option<&str>, address: &str, port: u16) -> Option<Self> {
        let mut child = python(
            namespace,
            ECHO_CLIENT,
            &[address.to_string(), port.to_string()],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let mut connection = Self {
            answers: BufReader::new(child.stdout.take().unwrap()),
            process: Process(child),
        };
        (connection.answer() == "open").then_some(connection)
    }

    fn answer(&mut self) -> String {
        let mut line = String::new();
        self.answers.read_line(&mut line).unwrap();
        line.trim().to_string()
    }

    /// Whether a line still makes the round trip.
    fn alive(&mut self) -> bool {
        let stdin = self.process.0.stdin.as_mut().unwrap();
        writeln!(stdin, "ping").unwrap();
        self.answer() == "ok"
    }

    /// Asks for a line the server sends only a few seconds later.
    fn ask_for_later(&mut self) {
        writeln!(self.process.0.stdin.as_mut().unwrap(), "later").unwrap();
    }

    fn got_it(&mut self) -> bool {
        self.answer() == "ok"
    }
}

fn reaches(namespace: Option<&str>, address: &str, port: u16) -> bool {
    Connection::open(namespace, address, port).is_some_and(|mut c| c.alive())
}

fn lay_out_the_host() {
    let own = std::fs::read_link("/proc/self/ns/net").unwrap();
    let hosts = std::fs::read_link("/proc/1/ns/net").unwrap();
    assert_ne!(
        own, hosts,
        "this test loads firewall rules: run it as root with `unshare --net --mount`"
    );
    ip("link set lo up");
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
    ip("link add br-work type bridge");
    ip(&format!("addr add {HOST}/24 dev br-work"));
    ip("link set br-work up");
    std::fs::write("/proc/sys/net/bridge/bridge-nf-call-iptables", "1")
        .expect("br_netfilter is loaded");
    std::fs::write("/proc/sys/net/bridge/bridge-nf-call-ip6tables", "1").unwrap();
    std::fs::write("/proc/sys/net/ipv6/conf/br-work/disable_ipv6", "0").unwrap();
    ip(&format!(
        "-6 addr add {HOST_LINK_LOCAL}/64 dev br-work nodad"
    ));
    for (name, address) in [
        ("sandbox", SANDBOX),
        ("neighbour", NEIGHBOUR),
        ("database", DATABASE),
    ] {
        ip(&format!("netns add {name}"));
        ip(&format!(
            "link add v-{name} type veth peer name eth0 netns {name}"
        ));
        ip(&format!("link set v-{name} master br-work up"));
        ip(&format!("-n {name} addr add {address}/24 dev eth0"));
        ip(&format!("-n {name} link set eth0 up"));
        ip(&format!("-n {name} route add default via {HOST}"));
    }
    for (name, address) in [
        ("neighbour", NEIGHBOUR_LINK_LOCAL),
        ("database", DATABASE_LINK_LOCAL),
    ] {
        run(
            "ip",
            &[
                "netns",
                "exec",
                name,
                "sh",
                "-c",
                "echo 0 > /proc/sys/net/ipv6/conf/eth0/disable_ipv6",
            ],
        );
        ip(&format!(
            "-n {name} -6 addr add {address}/64 dev eth0 nodad"
        ));
    }
    ip("netns add lan");
    ip("link add v-lan type veth peer name eth0 netns lan");
    ip(&format!("addr add {HOST_ON_LAN}/24 dev v-lan"));
    ip("link set v-lan up");
    ip(&format!("-n lan addr add {LAN}/24 dev eth0"));
    ip("-n lan link set eth0 up");
    ip(&format!("-n lan route add default via {HOST_ON_LAN}"));
    // Docker's NAT rules make a host track connections; nothing would here.
    run(
        "nft",
        &["add table inet docker; add chain inet docker f { type filter hook forward priority 0; }; add rule inet docker f ct state new counter; add chain inet docker i { type filter hook input priority 0; }; add rule inet docker i ct state new counter; add chain inet docker o { type filter hook output priority 0; }; add rule inet docker o ct state new counter"],
    );
    // A port the host publishes, and workloads going out behind its address.
    run(
        "nft",
        &[&format!(
            "add table ip nat_test; \
             add chain ip nat_test pre {{ type nat hook prerouting priority -100; }}; \
             add rule ip nat_test pre ip daddr {HOST_ON_LAN} tcp dport {TRANSLATED} dnat to {SANDBOX}:{ALLOWED}; \
             add chain ip nat_test post {{ type nat hook postrouting priority 100; }}; \
             add rule ip nat_test post ip saddr {SUBNET} ip daddr {LAN} masquerade"
        )],
    );
}

#[derive(Default)]
struct Containers(Mutex<Vec<ObservedContainer>>);

#[async_trait]
impl InstanceSource for Containers {
    async fn observe(&self) -> Result<Vec<ObservedContainer>, EnforcerError> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn pid(&self, _container: &str) -> Result<Option<i64>, EnforcerError> {
        Ok(None)
    }
    async fn networks(&self) -> Result<Vec<ObservedNetwork>, EnforcerError> {
        Ok(vec![ObservedNetwork {
            name: "work".into(),
            subnets: vec![SUBNET.parse().unwrap()],
            reserved: Vec::new(),
            bridge: Some("br-work".into()),
            temps_owned: true,
        }])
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

fn container(workload: WorkloadRef, address: &str, published: Option<u16>) -> ObservedContainer {
    ObservedContainer {
        id: address.to_string(),
        name: address.to_string(),
        labels: HashMap::from([
            (labels::KIND.to_string(), workload.kind.as_str().to_string()),
            (labels::OWNER_ID.to_string(), workload.id.to_string()),
        ]),
        endpoints: vec![Endpoint {
            network: "work".into(),
            endpoint_id: address.to_string(),
            mac: None,
            ipv4: Some(address.parse().unwrap()),
            ipv6: None,
        }],
        host_network: false,
        published: published
            .map(|port| PublishedPort {
                address: "0.0.0.0".parse().unwrap(),
                port,
                udp: false,
            })
            .into_iter()
            .collect(),
    }
}

#[tokio::test]
#[ignore = "loads firewall rules: network-kernel-tests.yml runs it as root in a network namespace of its own"]
async fn a_starting_container_has_no_gap_and_the_host_is_never_cut_off() {
    lay_out_the_host();
    let sandbox = WorkloadRef::new(WorkloadKind::Sandbox, 1);
    let neighbour = WorkloadRef::new(WorkloadKind::Service, 5);
    let database = WorkloadRef::new(WorkloadKind::Service, 9);
    let snapshot = PolicySnapshot {
        policies: vec![
            WorkloadPolicy {
                subject: sandbox,
                egress: Profile::Restricted,
                ingress: Profile::Open,
                rules: [
                    Peer::Workload(neighbour),
                    Peer::Cidr(format!("{LAN}/32").parse().unwrap()),
                ]
                .into_iter()
                .zip(1..)
                .map(|(peer, id)| Rule {
                    id,
                    direction: Direction::Egress,
                    peer,
                    ports: Some(PortRange::single(ALLOWED)),
                    protocol: L4Protocol::Tcp,
                    action: Action::Allow,
                    origin: Origin::Link,
                })
                .collect(),
            },
            WorkloadPolicy {
                subject: database,
                egress: Profile::Open,
                ingress: Profile::Restricted,
                rules: Vec::new(),
            },
        ],
        ..Default::default()
    };
    let containers = Arc::new(Containers::default());
    let policies = Arc::new(StaticPolicySource::new(NodeMode::Enforce, snapshot));
    let mut enforcer = NodeEnforcer::new(
        "node-test",
        TableName::new("temps_netpol_kernel").unwrap(),
        Arc::new(HostNft::new()),
        Arc::new(NoPorts),
        containers.clone(),
        policies.clone(),
        Arc::new(ArcSwap::from_pointee(DnsPolicy::open())),
        Arc::new(ArcSwap::from_pointee(EgressTable::default())),
    );

    let _servers = [
        serve(None, &[HOST_SERVICE, PUBLISHED]),
        serve(Some("sandbox"), &[ALLOWED]),
        serve(Some("neighbour"), &[ALLOWED, REFUSED]),
        serve(Some("database"), &[ALLOWED]),
        serve(Some("lan"), &[ALLOWED, REFUSED]),
    ];

    // How the database and the host address each other without any address
    // Docker assigned.
    let host_link_local = format!("{HOST_LINK_LOCAL}%eth0");
    let neighbour_link_local = format!("{NEIGHBOUR_LINK_LOCAL}%eth0");
    let database_link_local = format!("{DATABASE_LINK_LOCAL}%br-work");

    // Nothing enforced: every path used below works.
    for (from, to, port) in [
        (Some("sandbox"), NEIGHBOUR, REFUSED),
        (Some("neighbour"), DATABASE, ALLOWED),
        (Some("neighbour"), HOST, PUBLISHED),
        (Some("neighbour"), HOST, HOST_SERVICE),
        (Some("database"), NEIGHBOUR, ALLOWED),
        (Some("database"), HOST, HOST_SERVICE),
        (Some("lan"), HOST_ON_LAN, HOST_SERVICE),
        (Some("lan"), NEIGHBOUR, ALLOWED),
        (Some("lan"), HOST_ON_LAN, TRANSLATED),
        (Some("sandbox"), LAN, REFUSED),
        (None, DATABASE, ALLOWED),
        (None, HOST, HOST_SERVICE),
        (Some("database"), &host_link_local, HOST_SERVICE),
        (Some("database"), &neighbour_link_local, ALLOWED),
        (None, &database_link_local, ALLOWED),
    ] {
        assert!(reaches(from, to, port), "{from:?} -> {to}:{port} before");
    }
    let open = |from, to, port| Connection::open(from, to, port).expect("opened before any rule");
    let mut refused = open(Some("sandbox"), NEIGHBOUR, REFUSED);
    let mut allowed = open(Some("sandbox"), NEIGHBOUR, ALLOWED);
    let mut health_check = open(None, SANDBOX, ALLOWED);
    let mut through_the_host = open(Some("neighbour"), HOST, PUBLISHED);
    let mut translated_refused = open(Some("sandbox"), LAN, REFUSED);
    // Both wait for an answer, which crosses a NAT mapping on its way back,
    // while the rules arrive.
    let mut translated_in = open(Some("lan"), HOST_ON_LAN, TRANSLATED);
    let mut translated_out = open(Some("sandbox"), LAN, ALLOWED);
    translated_in.ask_for_later();
    translated_out.ask_for_later();

    // The database has started, but no pass has seen it yet.
    *containers.0.lock().unwrap() = vec![
        container(sandbox, SANDBOX, None),
        container(neighbour, NEIGHBOUR, None),
    ];
    assert!(matches!(
        enforcer.reconcile().await.unwrap(),
        PassOutcome::Applied(_)
    ));
    assert!(!refused.alive(), "opened before the rules, refused by them");
    assert!(allowed.alive(), "opened before the rules, allowed by them");
    assert!(health_check.alive(), "the host's own connections stay");
    assert!(!translated_refused.alive(), "refused behind NAT too");
    assert!(
        translated_in.got_it() && translated_in.alive(),
        "a published port's answer finds its way back"
    );
    assert!(
        translated_out.got_it() && translated_out.alive(),
        "an answer from outside finds its way back"
    );
    assert!(!reaches(Some("database"), NEIGHBOUR, ALLOWED), "held: out");
    assert!(!reaches(Some("database"), HOST, HOST_SERVICE), "held: host");
    assert!(!reaches(Some("neighbour"), DATABASE, ALLOWED), "held: in");
    for (to, port) in [
        (&host_link_local, HOST_SERVICE),
        (&neighbour_link_local, ALLOWED),
    ] {
        assert!(!reaches(Some("database"), to, port), "held: {to}");
    }
    for to in [DATABASE, &database_link_local] {
        assert!(
            reaches(None, to, ALLOWED),
            "the host reaches a container that is still held at {to}"
        );
    }

    // The next pass identifies it.
    containers
        .0
        .lock()
        .unwrap()
        .push(container(database, DATABASE, Some(PUBLISHED)));
    enforcer.reconcile().await.unwrap();
    assert!(reaches(Some("database"), NEIGHBOUR, ALLOWED), "let go");
    assert!(reaches(Some("database"), HOST, HOST_SERVICE), "let go");
    assert!(!reaches(Some("neighbour"), DATABASE, ALLOWED), "ingress");
    assert!(
        !reaches(Some("neighbour"), HOST, PUBLISHED),
        "the published port follows the ingress rules"
    );
    assert!(
        !through_the_host.alive(),
        "even on a connection opened before"
    );
    assert!(
        reaches(Some("neighbour"), HOST, HOST_SERVICE),
        "other ports of the host stay open"
    );
    assert!(health_check.alive() && reaches(None, DATABASE, ALLOWED));

    // Whoever is not a workload never notices any of it.
    for (from, to, port) in [
        (Some("lan"), HOST_ON_LAN, HOST_SERVICE),
        (Some("lan"), HOST_ON_LAN, PUBLISHED),
        (Some("lan"), NEIGHBOUR, ALLOWED),
        (None, HOST, HOST_SERVICE),
        (None, HOST, PUBLISHED),
    ] {
        assert!(reaches(from, to, port), "{from:?} -> {to}:{port} enforced");
    }

    // Leaving enforce opens everything again.
    policies.set_mode(NodeMode::Off);
    enforcer.reconcile().await.unwrap();
    assert!(reaches(Some("neighbour"), DATABASE, ALLOWED));
    assert!(reaches(Some("neighbour"), HOST, PUBLISHED));
}
