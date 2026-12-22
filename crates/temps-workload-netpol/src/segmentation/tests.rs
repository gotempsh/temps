// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The generated rules are checked by running packets through them: a small
//! evaluator reads the very text that goes to `nft`. That the kernel accepts
//! the text and agrees is checked by `tests/segmentation_kernel.rs`.

use std::cell::Cell;

use super::*;
use crate::enforcer::Endpoint;
use crate::rule::PortRange;
use temps_workload::labels;

fn env(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Deployment, id)
}
fn service(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Service, id)
}
fn sandbox(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Sandbox, id)
}
fn ip(value: &str) -> IpAddr {
    value.parse().unwrap()
}
fn cidr(value: &str) -> Cidr {
    value.parse().unwrap()
}
fn member(workload: WorkloadRef, projects: &[i32]) -> SegmentMember {
    SegmentMember {
        workload,
        projects: projects.iter().copied().collect(),
    }
}

// ------------------------------------------------------------- evaluator

#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Pass,
    Refused,
    Held,
}

struct Packet {
    src: IpAddr,
    dst: IpAddr,
    proto: &'static str,
    sport: u16,
    dport: u16,
    reply: bool,
    iif: &'static str,
}

fn tcp(src: &str, dst: &str, dport: u16) -> Packet {
    Packet {
        src: ip(src),
        dst: ip(dst),
        proto: "tcp",
        sport: 40000,
        dport,
        reply: false,
        iif: "br-app",
    }
}

fn reply_to(packet: &Packet) -> Packet {
    Packet {
        src: packet.dst,
        dst: packet.src,
        proto: packet.proto,
        sport: packet.dport,
        dport: packet.sport,
        reply: true,
        iif: packet.iif,
    }
}

struct Table<'a> {
    body: &'a str,
    /// Whether the last packet reached the end of `seg_blocked`/`seg_held`.
    counted: Cell<bool>,
}

impl<'a> Table<'a> {
    fn new(body: &'a str) -> Self {
        Self {
            body,
            counted: Cell::new(false),
        }
    }

    fn elements(&self, name: &str) -> Vec<&'a str> {
        let line = self
            .body
            .lines()
            .find(|line| {
                let mut words = line.split_whitespace();
                matches!(words.next(), Some("set" | "map")) && words.next() == Some(name)
            })
            .unwrap_or_else(|| panic!("no set or map {name}"));
        line.split_once("elements = {")
            .and_then(|(_, rest)| rest.split('}').next())
            .map(|list| list.split(',').map(str::trim).collect())
            .unwrap_or_default()
    }

    fn chain(&self, name: &str) -> Vec<&'a str> {
        self.body
            .split_once(&format!("\tchain {name} {{\n"))
            .unwrap_or_else(|| panic!("no chain {name}"))
            .1
            .split("\n\t}")
            .next()
            .unwrap()
            .lines()
            .map(str::trim)
            .collect()
    }

    fn run(&self, packet: &Packet) -> Verdict {
        self.counted.set(false);
        let mut chain = "segments".to_string();
        'chain: loop {
            for rule in self.chain(&chain) {
                match self.rule(rule, packet, &chain) {
                    Step::Next => {}
                    Step::Goto(next) => {
                        chain = next;
                        continue 'chain;
                    }
                    Step::Done(verdict) => return verdict,
                }
            }
            return Verdict::Pass;
        }
    }

    fn within(addr: IpAddr, element: &str) -> bool {
        element
            .parse::<IpAddr>()
            .map(|a| a == addr)
            .is_ok_and(|x| x)
            || element.parse::<Cidr>().is_ok_and(|c| c.contains(addr))
    }

    fn rule(&self, rule: &str, packet: &Packet, chain: &str) -> Step {
        let tokens: Vec<&str> = rule.split_whitespace().collect();
        let mut at = 0;
        let next = |at: &mut usize| -> &str {
            let token = tokens.get(*at).copied().unwrap_or_default();
            *at += 1;
            token
        };
        // `{ a, b }`, `@set` or one value, after an optional `!=`.
        let operand = |at: &mut usize| -> (bool, Vec<String>) {
            let mut token = next(at);
            let negated = token == "!=";
            if negated {
                token = next(at);
            }
            if let Some(set) = token.strip_prefix('@') {
                let set = self.elements(set);
                return (negated, set.iter().map(ToString::to_string).collect());
            }
            if token != "{" {
                return (negated, vec![token.to_string()]);
            }
            let mut list = Vec::new();
            loop {
                match next(at) {
                    "}" => return (negated, list),
                    "" => panic!("unclosed set in {rule}"),
                    item => list.push(item.trim_end_matches(',').to_string()),
                }
            }
        };
        while at < tokens.len() {
            let matched = match next(&mut at) {
                "type" | "comment" => return Step::Next,
                "counter" => {
                    self.counted
                        .set(chain == "seg_blocked" || chain == "seg_held");
                    true
                }
                "return" => return Step::Done(Verdict::Pass),
                "reject" => return Step::Done(Verdict::Refused),
                "drop" => return Step::Done(Verdict::Held),
                "goto" => return Step::Goto(next(&mut at).to_string()),
                "update" => return Step::Next,
                family @ ("ip" | "ip6") => {
                    let addr = match next(&mut at) {
                        "saddr" => packet.src,
                        "daddr" => packet.dst,
                        other => panic!("{other} in {rule}"),
                    };
                    let of_family = addr.is_ipv4() == (family == "ip");
                    if tokens.get(at) == Some(&"vmap") {
                        at += 1;
                        let map = next(&mut at).trim_start_matches('@');
                        let hit = self.elements(map).into_iter().find_map(|element| {
                            let (key, verdict) = element.split_once(" : ")?;
                            Self::within(addr, key).then(|| verdict.trim_start_matches("goto "))
                        });
                        return match hit {
                            Some(chain) => Step::Goto(chain.to_string()),
                            None => Step::Next,
                        };
                    }
                    let (negated, list) = operand(&mut at);
                    of_family && list.iter().any(|e| Self::within(addr, e)) != negated
                }
                "iifname" => {
                    let (_, list) = operand(&mut at);
                    list.contains(&format!("\"{}\"", packet.iif))
                }
                "meta" => {
                    assert_eq!(next(&mut at), "l4proto", "{rule}");
                    let (negated, list) = operand(&mut at);
                    list.iter().any(|p| p == packet.proto) != negated
                }
                "ct" => {
                    assert_eq!(next(&mut at), "direction", "{rule}");
                    (next(&mut at) == "reply") == packet.reply
                }
                l4 @ ("tcp" | "udp" | "th") => {
                    let port = match next(&mut at) {
                        "dport" => packet.dport,
                        "sport" => packet.sport,
                        other => panic!("{other} in {rule}"),
                    };
                    let range = next(&mut at);
                    let (start, end) = range.split_once('-').unwrap_or((range, range));
                    (l4 == "th" || l4 == packet.proto)
                        && (start.parse::<u16>().unwrap()..=end.parse().unwrap()).contains(&port)
                }
                other => panic!("the evaluator does not know '{other}' in: {rule}"),
            };
            if !matched {
                return Step::Next;
            }
        }
        Step::Next
    }
}

enum Step {
    Next,
    Goto(String),
    Done(Verdict),
}

// --------------------------------------------------------------- fixture

/// Node A, overlay 10.202.0.0/24 and app network 172.30.0.0/16:
/// project 1: environment 1, service 9 (linked to 1 and 2), environment 2 on
/// node B; project 2: environment 3; service 8: unlinked; sandbox 5: no
/// project; a helper at .50 that is nobody's.
fn tenants() -> Tenants {
    let mut tenants = Tenants {
        workloads: IdentityMap::new()
            .with(env(1), ip("10.202.0.11"))
            .with(env(1), ip("172.30.0.11"))
            .with(env(3), ip("10.202.0.13"))
            .with(env(3), ip("172.30.0.13"))
            .with(service(9), ip("10.202.0.19"))
            .with(service(8), ip("10.202.0.18"))
            .with(sandbox(5), ip("172.30.0.15")),
        platform_containers: 1,
        ..Default::default()
    };
    tenants.platform.insert(ip("172.30.0.50"));
    tenants
}

fn segmentation() -> Segmentation {
    Segmentation {
        mode: SegmentationMode::Enforce,
        members: vec![
            member(env(1), &[1]),
            member(env(2), &[1]),
            member(env(3), &[2]),
            member(env(4), &[2]),
            member(service(9), &[1, 2]),
            member(service(8), &[]),
            member(sandbox(5), &[]),
        ],
        allows: Vec::new(),
        subnet: Some(cidr("10.202.0.0/24")),
        overlay: vec![
            OverlaySubnet {
                cidr: cidr("10.202.1.0/24"),
                attributed: true,
            },
            OverlaySubnet {
                cidr: cidr("10.202.2.0/24"),
                attributed: false,
            },
        ],
        remote: IdentityMap::new()
            .with(env(2), ip("10.202.1.12"))
            .with(env(4), ip("10.202.1.14")),
        remote_platform: vec![ip("10.202.1.50")],
    }
}

fn app_network() -> WorkloadNetwork {
    WorkloadNetwork {
        name: "app".into(),
        bridge: Some("br-app".into()),
        subnets: vec![cidr("172.30.0.0/16")],
    }
}

fn rules(mode: SegmentationMode, segmentation: &Segmentation, tenants: &Tenants) -> SegmentRules {
    compile(SegmentInput {
        mode,
        segmentation,
        tenants,
        networks: &[app_network()],
        // Node B's host address and overlay gateway.
        system: &[cidr("192.168.50.2/32"), cidr("10.202.1.1/32")],
    })
}

fn verdict(packet: Packet) -> Verdict {
    let compiled = rules(SegmentationMode::Enforce, &segmentation(), &tenants());
    Table::new(&compiled.body).run(&packet)
}

// ----------------------------------------------------------------- rules

#[test]
fn workloads_of_different_projects_on_one_node_do_not_reach_each_other() {
    assert_eq!(
        verdict(tcp("10.202.0.11", "10.202.0.13", 8080)),
        Verdict::Refused
    );
    assert_eq!(
        verdict(tcp("172.30.0.13", "172.30.0.11", 8080)),
        Verdict::Refused,
        "on the node's own network too, and the other way"
    );
    // Not only the first packet: an open connection's are refused too.
    let open = tcp("10.202.0.11", "10.202.0.13", 8080);
    assert_eq!(verdict(reply_to(&open)), Verdict::Refused);
}

#[test]
fn workloads_of_different_projects_on_two_nodes_do_not_reach_each_other() {
    assert_eq!(
        verdict(tcp("10.202.0.11", "10.202.1.14", 8080)),
        Verdict::Refused,
        "leaving this node"
    );
    assert_eq!(
        verdict(tcp("10.202.1.14", "10.202.0.11", 8080)),
        Verdict::Refused,
        "arriving here"
    );
}

#[test]
fn a_projects_own_workloads_reach_each_other_on_one_node_and_across_nodes() {
    assert_eq!(
        verdict(tcp("10.202.0.11", "172.30.0.11", 80)),
        Verdict::Pass,
        "itself"
    );
    assert_eq!(
        verdict(tcp("10.202.0.11", "10.202.1.12", 80)),
        Verdict::Pass
    );
    assert_eq!(
        verdict(tcp("10.202.1.12", "10.202.0.11", 80)),
        Verdict::Pass
    );
}

#[test]
fn a_managed_service_is_reached_by_every_project_linked_to_it_and_connects_none() {
    for client in ["10.202.0.11", "10.202.0.13", "10.202.1.12", "10.202.1.14"] {
        let query = tcp(client, "10.202.0.19", 5432);
        assert_eq!(verdict(reply_to(&query)), Verdict::Pass, "{client}");
        assert_eq!(verdict(query), Verdict::Pass, "{client}");
    }
    assert_eq!(
        verdict(tcp("10.202.0.11", "10.202.0.13", 5432)),
        Verdict::Refused,
        "sharing a database does not join two projects"
    );
}

#[test]
fn a_workload_of_no_project_reaches_only_itself() {
    for (from, to) in [
        ("10.202.0.11", "10.202.0.18"),
        ("10.202.0.18", "10.202.0.11"),
        ("172.30.0.15", "172.30.0.11"),
        ("172.30.0.15", "10.202.0.18"),
    ] {
        assert_eq!(verdict(tcp(from, to, 5432)), Verdict::Refused, "{from}");
    }
    // A workload the control plane has not described yet counts as one.
    let mut unknown = segmentation();
    unknown.members.retain(|m| m.workload != env(1));
    let compiled = rules(SegmentationMode::Enforce, &unknown, &tenants());
    let table = Table::new(&compiled.body);
    assert_eq!(
        table.run(&tcp("10.202.0.11", "10.202.1.12", 80)),
        Verdict::Refused
    );
    assert_eq!(
        table.run(&tcp("10.202.0.11", "172.30.0.11", 80)),
        Verdict::Pass
    );
}

#[test]
fn the_proxies_and_health_checks_of_other_nodes_reach_every_workload() {
    for source in ["192.168.50.2", "10.202.1.1"] {
        let probe = tcp(source, "10.202.0.13", 8080);
        assert_eq!(verdict(reply_to(&probe)), Verdict::Pass, "{source}");
        assert_eq!(verdict(probe), Verdict::Pass, "{source}");
    }
}

#[test]
fn the_internet_is_none_of_isolations_business() {
    assert_eq!(verdict(tcp("10.202.0.11", "1.1.1.1", 443)), Verdict::Pass);
    assert_eq!(verdict(tcp("1.1.1.1", "10.202.0.11", 443)), Verdict::Pass);
}

#[test]
fn containers_that_act_for_no_workload_keep_their_reach() {
    assert_eq!(
        verdict(tcp("172.30.0.50", "172.30.0.11", 80)),
        Verdict::Pass
    );
    assert_eq!(
        verdict(tcp("172.30.0.11", "172.30.0.50", 80)),
        Verdict::Pass
    );
    assert_eq!(
        verdict(tcp("10.202.1.50", "10.202.0.19", 5432)),
        Verdict::Pass,
        "a backup job on another node"
    );
    assert_eq!(
        verdict(tcp("10.202.0.19", "10.202.1.50", 9000)),
        Verdict::Pass
    );
}

#[test]
fn a_container_nobody_has_identified_yet_is_held_not_guessed() {
    let new = "10.202.0.99";
    assert_eq!(verdict(tcp(new, "10.202.0.11", 80)), Verdict::Held);
    assert_eq!(verdict(tcp("10.202.0.11", new, 80)), Verdict::Held);
    assert_eq!(verdict(tcp(new, "10.202.1.14", 80)), Verdict::Held);
    assert_eq!(verdict(tcp("10.202.1.14", new, 80)), Verdict::Held);
    // Starting is not held up otherwise.
    assert_eq!(verdict(tcp(new, "1.1.1.1", 443)), Verdict::Pass);
    assert_eq!(
        verdict(tcp("192.168.50.2", new, 80)),
        Verdict::Pass,
        "its first health check"
    );
}

#[test]
fn an_unnamed_address_on_another_node_is_held_only_if_that_node_names_its_containers() {
    assert_eq!(
        verdict(tcp("10.202.0.11", "10.202.1.99", 80)),
        Verdict::Held
    );
    assert_eq!(
        verdict(tcp("10.202.0.11", "10.202.2.99", 80)),
        Verdict::Pass,
        "a node that names nothing would lose all its traffic"
    );
    assert_eq!(
        verdict(tcp("10.202.1.99", "10.202.0.11", 80)),
        Verdict::Pass,
        "its own node holds it"
    );
}

#[test]
fn an_allow_rule_opens_its_port_one_way() {
    let mut allowed = segmentation();
    allowed.allows.push(SegmentAllow {
        from: env(1),
        to: env(3),
        ports: Some(PortRange::single(8080)),
        protocol: L4Protocol::Tcp,
    });
    let compiled = rules(SegmentationMode::Enforce, &allowed, &tenants());
    let table = Table::new(&compiled.body);
    let call = tcp("10.202.0.11", "10.202.0.13", 8080);
    assert_eq!(table.run(&call), Verdict::Pass);
    assert_eq!(table.run(&reply_to(&call)), Verdict::Pass);
    assert_eq!(
        table.run(&tcp("10.202.0.11", "10.202.0.13", 5432)),
        Verdict::Refused,
        "another port"
    );
    assert_eq!(
        table.run(&tcp("10.202.0.13", "10.202.0.11", 8080)),
        Verdict::Refused,
        "the other way"
    );
    let mut forged = tcp("10.202.0.13", "10.202.0.11", 22);
    forged.sport = 8080;
    assert_eq!(
        table.run(&forged),
        Verdict::Refused,
        "a new connection sent from the allowed port is not a reply"
    );
    assert_eq!(
        table.run(&tcp("10.202.1.12", "10.202.0.13", 8080)),
        Verdict::Refused,
        "the rule names one environment, not its project"
    );
}

#[test]
fn an_allow_without_ports_opens_every_protocol() {
    let mut allowed = segmentation();
    allowed.allows.push(SegmentAllow {
        from: env(4),
        to: env(1),
        ports: None,
        protocol: L4Protocol::Any,
    });
    let compiled = rules(SegmentationMode::Enforce, &allowed, &tenants());
    let table = Table::new(&compiled.body);
    let mut ping = tcp("10.202.1.14", "10.202.0.11", 0);
    ping.proto = "icmp";
    assert_eq!(table.run(&ping), Verdict::Pass);
    assert_eq!(table.run(&reply_to(&ping)), Verdict::Pass);
    assert!(
        !compiled.body.contains("  return"),
        "no empty match is left behind"
    );
}

#[test]
fn an_allow_between_workloads_that_already_share_a_project_adds_nothing() {
    let mut linked = segmentation();
    linked.allows.push(SegmentAllow {
        from: env(1),
        to: service(9),
        ports: Some(PortRange::single(5432)),
        protocol: L4Protocol::Tcp,
    });
    assert_eq!(
        rules(SegmentationMode::Enforce, &linked, &tenants()),
        rules(SegmentationMode::Enforce, &segmentation(), &tenants())
    );
}

#[test]
fn one_datagram_to_every_container_of_a_bridge_is_refused() {
    let mut mdns = tcp("172.30.0.11", "224.0.0.251", 5353);
    mdns.proto = "udp";
    assert_eq!(verdict(mdns), Verdict::Refused);
    let mut igmp = tcp("172.30.0.11", "224.0.0.22", 0);
    igmp.proto = "igmp";
    assert_eq!(verdict(igmp), Verdict::Pass, "group membership is no data");
}

#[test]
fn a_remote_record_of_an_address_in_this_nodes_subnet_is_ignored() {
    let mut stale = segmentation();
    stale.remote.insert(env(4), ip("10.202.0.11"));
    assert_eq!(
        rules(SegmentationMode::Enforce, &stale, &tenants()),
        rules(SegmentationMode::Enforce, &segmentation(), &tenants()),
        "what this node sees wins"
    );
}

#[test]
fn observing_counts_and_never_refuses() {
    let compiled = rules(SegmentationMode::Observe, &segmentation(), &tenants());
    let table = Table::new(&compiled.body);
    for (packet, counted) in [
        (tcp("10.202.0.11", "10.202.0.13", 8080), true),
        (tcp("10.202.0.99", "10.202.0.11", 80), true),
        (tcp("10.202.0.11", "10.202.1.99", 80), true),
        (tcp("10.202.0.11", "10.202.0.19", 5432), false),
    ] {
        assert_eq!(table.run(&packet), Verdict::Pass);
        assert_eq!(
            table.counted.get(),
            counted,
            "{} {}",
            packet.src,
            packet.dst
        );
    }
    for verdict in ["reject", "drop"] {
        assert!(!compiled.body.contains(verdict), "{verdict}");
    }
}

#[test]
fn off_has_no_rules() {
    assert_eq!(
        rules(SegmentationMode::Off, &segmentation(), &tenants()),
        SegmentRules::default()
    );
}

#[test]
fn ipv6_is_isolated_like_ipv4_and_link_local_is_not_a_way_around() {
    let mut tenants = tenants();
    tenants.workloads.insert(env(1), ip("fd00::11"));
    tenants.workloads.insert(env(3), ip("fd00::13"));
    tenants.workloads.insert(service(9), ip("fd00::19"));
    let mut network = app_network();
    network.subnets.push(cidr("fd00::/64"));
    let segmentation = segmentation();
    let compiled = compile(SegmentInput {
        mode: SegmentationMode::Enforce,
        segmentation: &segmentation,
        tenants: &tenants,
        networks: &[network],
        system: &[],
    });
    assert!(compiled.ipv6);
    let table = Table::new(&compiled.body);
    assert_eq!(
        table.run(&tcp("fd00::11", "fd00::13", 80)),
        Verdict::Refused
    );
    assert_eq!(table.run(&tcp("fd00::11", "fd00::19", 80)), Verdict::Pass);
    assert_eq!(table.run(&tcp("fd00::99", "fd00::11", 80)), Verdict::Held);
    assert_eq!(table.run(&tcp("fe80::1", "fe80::2", 80)), Verdict::Refused);
    let mut discovery = tcp("fe80::1", "ff02::1", 0);
    discovery.proto = "ipv6-icmp";
    assert_eq!(table.run(&discovery), Verdict::Pass);
    let mut elsewhere = tcp("fe80::1", "fe80::2", 80);
    elsewhere.iif = "virbr0";
    assert_eq!(
        table.run(&elsewhere),
        Verdict::Pass,
        "bridges that are not ours are left alone"
    );
    assert!(!rules(SegmentationMode::Enforce, &segmentation, &self::tenants()).ipv6);
}

#[test]
fn a_bridge_name_cannot_leave_its_quotes() {
    let mut network = app_network();
    network.subnets.push(cidr("fd00::/64"));
    network.bridge = Some("br\" drop #".into());
    let compiled = compile(SegmentInput {
        mode: SegmentationMode::Enforce,
        segmentation: &segmentation(),
        tenants: &tenants(),
        networks: &[network],
        system: &[],
    });
    assert!(!compiled.body.contains("iifname"));
}

#[test]
fn projects_with_the_same_reach_share_their_chains() {
    let mut tenants = Tenants::default();
    let mut segmentation = Segmentation {
        mode: SegmentationMode::Enforce,
        ..Default::default()
    };
    for id in 0..200u8 {
        tenants
            .workloads
            .insert(env(i64::from(id)), ip(&format!("172.30.1.{id}")));
        segmentation
            .members
            .push(member(env(i64::from(id)), &[i32::from(id % 2)]));
    }
    let compiled = rules(SegmentationMode::Enforce, &segmentation, &tenants);
    assert_eq!(compiled.body.matches("\tchain seg_from_").count(), 2);
    assert!(
        compiled.body.lines().count() < 100,
        "200 environments of two projects do not cost 200 chains"
    );
}

// ------------------------------------------------------------- identities

fn container(name: &str, network: &str, addr: &str, labels: &[(&str, &str)]) -> ObservedContainer {
    ObservedContainer {
        id: name.into(),
        name: name.into(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        endpoints: vec![Endpoint {
            network: network.into(),
            endpoint_id: String::new(),
            mac: None,
            ipv4: addr.parse().ok(),
            ipv6: None,
        }],
    }
}

#[test]
fn a_scheduled_job_belongs_to_its_environment_and_a_backup_to_nobody() {
    let containers = [
        container(
            "cron",
            "app",
            "172.30.0.2",
            &[
                (labels::KIND, "job"),
                (labels::OWNER_ID, "9"),
                (ENVIRONMENT_LABEL, "1"),
            ],
        ),
        container(
            "backup",
            "app",
            "172.30.0.3",
            &[(labels::KIND, "job"), (labels::OWNER_ID, "9")],
        ),
        container("app", "app", "172.30.0.4", &[(ENVIRONMENT_LABEL, "1")]),
        container("stranger", "other", "172.31.0.5", &[]),
        container("host-network", "host", "", &[(ENVIRONMENT_LABEL, "1")]),
    ];
    let tenants = Tenants::observe(&containers, &HashMap::new());
    assert_eq!(
        tenants.workloads,
        IdentityMap::new()
            .with(env(1), ip("172.30.0.2"))
            .with(env(1), ip("172.30.0.4"))
    );
    assert_eq!(
        tenants.platform.iter().copied().collect::<Vec<_>>(),
        [ip("172.30.0.3"), ip("172.31.0.5")]
    );
    assert_eq!(
        tenants.platform_containers, 1,
        "only what shares a network with a workload is worth telling"
    );
    assert_eq!(tenants.networks.iter().collect::<Vec<_>>(), ["app"]);
}

// ------------------------------------------------------- modes and marker

#[test]
fn a_nodes_mode_is_the_ceiling() {
    use NodeMode::*;
    use SegmentationMode as S;
    for (asked, node, does) in [
        (S::Enforce, Off, S::Off),
        (S::Observe, Off, S::Off),
        (S::Enforce, Shadow, S::Observe),
        (S::Observe, Shadow, S::Observe),
        (S::Off, Shadow, S::Off),
        (S::Enforce, Enforce, S::Enforce),
        (S::Observe, Enforce, S::Observe),
        (S::Off, Enforce, S::Off),
    ] {
        assert_eq!(asked.on_node(node), does, "{asked} on a node in {node}");
    }
    for mode in S::ALL {
        assert_eq!(mode.as_str().parse::<S>().unwrap(), mode);
    }
    assert!("legacy".parse::<S>().is_err());
}

#[test]
fn the_marker_names_the_ruleset_and_the_mode() {
    let enforce = rules(SegmentationMode::Enforce, &segmentation(), &tenants());
    let (ruleset, marker) = mark(&enforce.body, SegmentationMode::Enforce);
    assert!(ruleset.contains(&format!("counter comment \"{marker}\"")));
    assert_eq!(mark(&enforce.body, SegmentationMode::Enforce).1, marker);
    let mut fewer = tenants();
    fewer.platform.clear();
    let other = rules(SegmentationMode::Enforce, &segmentation(), &fewer);
    assert_ne!(mark(&other.body, SegmentationMode::Enforce).1, marker);
}

#[test]
fn flows_are_read_back_from_a_listing_and_named() {
    let compiled = rules(SegmentationMode::Observe, &segmentation(), &tenants());
    let listing = "table inet temps_netpol_t_hp {\n\
        \tset seg_flows_v4 {\n\
        \t\ttype ipv4_addr . ipv4_addr . inet_proto . inet_service\n\
        \t\tsize 4096\n\t\tflags dynamic,timeout\n\t\ttimeout 1h\n\
        \t\telements = { 10.202.0.11 . 10.202.0.13 . tcp . 8080 expires 59m3s,\n\
        \t\t\t     172.30.0.11 . 172.30.0.13 . 6 . 8080 timeout 1h expires 2s,\n\
        \t\t\t     10.202.1.14 . 10.202.0.11 . 17 . 53 expires 1m,\n\
        \t\t\t     10.202.0.11 . 10.9.9.9 . tcp . 1 expires 1m,\n\
        \t\t\t     garbage }\n\
        \t}\n\
        \tset seg_flows_v6 {\n\t\tflags dynamic,timeout\n\t}\n\
        \tmap seg_from_v4 {\n\t\telements = { 10.202.0.11 : goto seg_from_0 }\n\t}\n}\n";
    let flow = |from, to, protocol: &str, port| CrossProjectFlow {
        from,
        to,
        protocol: protocol.into(),
        port,
    };
    assert_eq!(
        parse_flows(listing, &compiled.owners)
            .into_iter()
            .collect::<Vec<_>>(),
        [
            flow(env(1), env(3), "tcp", 8080),
            flow(env(4), env(1), "udp", 53)
        ]
    );
    assert!(parse_flows("", &compiled.owners).is_empty());
}

#[test]
fn an_older_peer_reads_what_a_newer_one_sends_and_the_reverse() {
    use crate::enforcer::{NodePolicyReport, PolicySnapshot};
    let quiet = serde_json::to_value(PolicySnapshot::default()).unwrap();
    assert!(
        quiet.get("segmentation").is_none(),
        "with the setting off a snapshot is what it always was"
    );
    let old: NodePolicyReport = serde_json::from_str(r#"{"backend":"nftables"}"#).unwrap();
    assert_eq!(old.segmentation, None, "an agent that predates isolation");
    let snapshot = PolicySnapshot {
        segmentation: Some(segmentation()),
        ..Default::default()
    };
    let read: PolicySnapshot =
        serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
    assert_eq!(read.segmentation, Some(segmentation()));
}
