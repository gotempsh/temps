// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which connections opened before a node's rules those rules would let
//! through.
//!
//! A refused one has to be forgotten by the kernel (see
//! [`crate::conntrack`]). An allowed one must not be: its entry also holds
//! its NAT mapping, and a packet already on its way back (the answer of a
//! published port, or of a server a workload dialled) cannot rebuild it.
//!
//! This follows the chains [`crate::nft`] writes. Where the two could differ
//! the answer here is "refused": the kernel then judges the connection's next
//! packet itself, which at worst costs a reconnection.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;

use temps_workload::WorkloadRef;

use crate::identity::IdentityMap;
use crate::nft::NODE_INGRESS_PORTS;
use crate::rule::{Action, Cidr, Direction, L4Protocol, Peer, Profile, Rule, WorkloadPolicy};

const TCP: u8 = 6;
const UDP: u8 = 17;
/// A connection whose protocol could not be read: never allowed.
pub(crate) const UNKNOWN_PROTOCOL: u8 = 0;

/// A tracked connection, in the direction it was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Connection {
    pub source: IpAddr,
    /// What the source dialled, before any DNAT.
    pub dialled: IpAddr,
    pub dialled_port: Option<u16>,
    /// Who answers, after DNAT.
    pub receiver: IpAddr,
    pub receiver_port: Option<u16>,
    /// The IP protocol number.
    pub protocol: u8,
}

/// The rules of one pass.
#[derive(Debug, Clone, Default)]
pub struct Standing {
    policies: Vec<WorkloadPolicy>,
    identities: IdentityMap,
    /// This node's own workloads, which may not dial published ports through
    /// a host address (see [`crate::nft::host_port_ruleset`]).
    local: BTreeSet<IpAddr>,
    node_hosts: Vec<Cidr>,
}

impl Standing {
    pub fn new(
        policies: &[WorkloadPolicy],
        identities: &IdentityMap,
        local: &BTreeSet<IpAddr>,
        node_hosts: &[Cidr],
    ) -> Self {
        Self {
            policies: policies.iter().filter(|p| !p.is_noop()).cloned().collect(),
            identities: identities.clone(),
            local: local.clone(),
            node_hosts: node_hosts.to_vec(),
        }
    }

    /// The rules in a form that answers for one address at a time.
    pub(crate) fn index(&self) -> StandingIndex<'_> {
        let mut by_address: HashMap<IpAddr, Vec<&WorkloadPolicy>> = HashMap::new();
        for policy in &self.policies {
            for addr in self.identities.addresses(&policy.subject) {
                by_address.entry(addr).or_default().push(policy);
            }
        }
        StandingIndex {
            rules: self,
            by_address,
        }
    }

    fn is_workload(&self, addr: IpAddr, workload: &WorkloadRef) -> bool {
        self.identities.addresses(workload).any(|a| a == addr)
    }
}

pub(crate) struct StandingIndex<'a> {
    rules: &'a Standing,
    by_address: HashMap<IpAddr, Vec<&'a WorkloadPolicy>>,
}

impl StandingIndex<'_> {
    /// Whether every rule in force would let `connection` be opened now.
    pub(crate) fn allows(&self, connection: &Connection) -> bool {
        if connection.protocol == UNKNOWN_PROTOCOL || self.dials_a_published_port(connection) {
            return false;
        }
        let policies = |addr| self.by_address.get(&addr).into_iter().flatten();
        policies(connection.source)
            .all(|p| self.passes(p, Direction::Egress, connection.receiver, connection))
            && policies(connection.receiver)
                .all(|p| self.passes(p, Direction::Ingress, connection.source, connection))
    }

    /// A workload of this node going through a host address, on any port but
    /// the public ingress's.
    fn dials_a_published_port(&self, connection: &Connection) -> bool {
        let public =
            |port: Option<u16>| port.is_some_and(|port| NODE_INGRESS_PORTS.contains(&port));
        let translated = connection.dialled != connection.receiver
            || connection.dialled_port != connection.receiver_port;
        let to_a_node = self
            .rules
            .node_hosts
            .iter()
            .any(|host| host.contains(connection.receiver));
        self.rules.local.contains(&connection.source)
            && ((translated && !public(connection.dialled_port))
                || (to_a_node && !public(connection.receiver_port)))
    }

    /// Denies first, then allows, then the profile, like the chain.
    fn passes(
        &self,
        policy: &WorkloadPolicy,
        direction: Direction,
        peer: IpAddr,
        connection: &Connection,
    ) -> bool {
        let named = |action: Action| {
            policy
                .rules
                .iter()
                .filter(|rule| rule.direction == direction && rule.action == action)
                .any(|rule| self.names(rule, peer) && matches_l4(rule, connection))
        };
        if named(Action::Deny) {
            return false;
        }
        match policy.profile(direction) {
            Profile::Open => true,
            Profile::Restricted => named(Action::Allow),
            Profile::None => false,
        }
    }

    fn names(&self, rule: &Rule, peer: IpAddr) -> bool {
        match &rule.peer {
            Peer::Workload(workload) => self.rules.is_workload(peer, workload),
            Peer::Cidr(cidr) => cidr.contains(peer),
        }
    }
}

fn matches_l4(rule: &Rule, connection: &Connection) -> bool {
    let protocol = match rule.protocol {
        L4Protocol::Tcp => connection.protocol == TCP,
        L4Protocol::Udp => connection.protocol == UDP,
        L4Protocol::Any => rule.ports.is_none() || matches!(connection.protocol, TCP | UDP),
    };
    protocol
        && rule.ports.is_none_or(|ports| {
            connection
                .receiver_port
                .is_some_and(|port| (ports.start..=ports.end).contains(&port))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::{Origin, PortRange};
    use temps_workload::WorkloadKind;

    const SANDBOX: &str = "172.20.0.5";
    const DATABASE: &str = "172.20.0.9";
    const CLIENT: &str = "198.51.100.7";
    const NODE: &str = "203.0.113.4";

    fn sandbox() -> WorkloadRef {
        WorkloadRef::new(WorkloadKind::Sandbox, 1)
    }

    fn database() -> WorkloadRef {
        WorkloadRef::new(WorkloadKind::Service, 9)
    }

    fn rule(direction: Direction, peer: Peer, port: Option<u16>, action: Action) -> Rule {
        Rule {
            id: 1,
            direction,
            peer,
            ports: port.map(PortRange::single),
            protocol: L4Protocol::Tcp,
            action,
            origin: Origin::Operator,
        }
    }

    fn policy(
        subject: WorkloadRef,
        egress: Profile,
        ingress: Profile,
        rules: Vec<Rule>,
    ) -> WorkloadPolicy {
        WorkloadPolicy {
            subject,
            egress,
            ingress,
            rules,
        }
    }

    fn standing(policies: &[WorkloadPolicy]) -> Standing {
        let addresses = [SANDBOX, DATABASE].map(|a| a.parse().unwrap());
        Standing::new(
            policies,
            &IdentityMap::new()
                .with(sandbox(), addresses[0])
                .with(database(), addresses[1]),
            &BTreeSet::from(addresses),
            &["203.0.113.0/24".parse().unwrap()],
        )
    }

    fn tcp(source: &str, dialled: (&str, u16), receiver: (&str, u16)) -> Connection {
        Connection {
            source: source.parse().unwrap(),
            dialled: dialled.0.parse().unwrap(),
            dialled_port: Some(dialled.1),
            receiver: receiver.0.parse().unwrap(),
            receiver_port: Some(receiver.1),
            protocol: TCP,
        }
    }

    fn direct(source: &str, receiver: (&str, u16)) -> Connection {
        tcp(source, receiver, receiver)
    }

    fn allowed(policies: &[WorkloadPolicy], connection: Connection) -> bool {
        standing(policies).index().allows(&connection)
    }

    #[test]
    fn a_restricted_workload_keeps_only_what_a_rule_allows() {
        let to_database = |action, port| {
            rule(
                Direction::Egress,
                Peer::Workload(database()),
                Some(port),
                action,
            )
        };
        let egress = [policy(
            sandbox(),
            Profile::Restricted,
            Profile::Open,
            vec![to_database(Action::Allow, 5432)],
        )];
        assert!(allowed(&egress, direct(SANDBOX, (DATABASE, 5432))));
        assert!(!allowed(&egress, direct(SANDBOX, (DATABASE, 22))), "port");
        assert!(!allowed(&egress, direct(SANDBOX, (CLIENT, 5432))), "peer");
        let udp = Connection {
            protocol: UDP,
            ..direct(SANDBOX, (DATABASE, 5432))
        };
        assert!(!allowed(&egress, udp), "protocol");
        assert!(
            allowed(&egress, direct(DATABASE, (SANDBOX, 22))),
            "ingress is open"
        );

        let none = [policy(
            sandbox(),
            Profile::None,
            Profile::Open,
            vec![to_database(Action::Allow, 5432)],
        )];
        assert!(!allowed(&none, direct(SANDBOX, (DATABASE, 5432))));

        let denied = [policy(
            sandbox(),
            Profile::Open,
            Profile::Open,
            vec![to_database(Action::Deny, 22)],
        )];
        assert!(!allowed(&denied, direct(SANDBOX, (DATABASE, 22))));
        assert!(allowed(&denied, direct(SANDBOX, (DATABASE, 5432))));
    }

    /// The policy names the receiver's own port, not the published one.
    #[test]
    fn a_published_port_is_judged_as_the_receiver_sees_it() {
        let ingress = [policy(
            database(),
            Profile::Open,
            Profile::Restricted,
            vec![rule(
                Direction::Ingress,
                Peer::Cidr("198.51.100.0/24".parse().unwrap()),
                Some(5432),
                Action::Allow,
            )],
        )];
        let published = |source| tcp(source, (NODE, 15432), (DATABASE, 5432));
        assert!(allowed(&ingress, published(CLIENT)));
        assert!(!allowed(&ingress, published("192.0.2.1")));
    }

    /// Both ends have rules: either may refuse.
    #[test]
    fn both_ends_have_to_allow_a_connection() {
        let egress = policy(
            sandbox(),
            Profile::Restricted,
            Profile::Open,
            vec![rule(
                Direction::Egress,
                Peer::Workload(database()),
                None,
                Action::Allow,
            )],
        );
        let ingress = policy(database(), Profile::Open, Profile::Restricted, Vec::new());
        let connection = direct(SANDBOX, (DATABASE, 5432));
        assert!(allowed(std::slice::from_ref(&egress), connection));
        assert!(!allowed(&[egress, ingress], connection));
    }

    /// The host-port rules refuse these whatever the policy says.
    #[test]
    fn a_workload_never_keeps_a_way_through_a_host_address() {
        let open = [policy(
            sandbox(),
            Profile::Open,
            Profile::Restricted,
            Vec::new(),
        )];
        assert!(!allowed(
            &open,
            tcp(SANDBOX, (NODE, 15432), (DATABASE, 5432))
        ));
        assert!(!allowed(&open, direct(SANDBOX, (NODE, 5432))));
        assert!(allowed(&open, direct(SANDBOX, (NODE, 443))), "the ingress");
    }

    #[test]
    fn a_connection_without_ports_matches_only_rules_without_them() {
        let icmp = Connection {
            dialled_port: None,
            receiver_port: None,
            protocol: 1,
            ..direct(SANDBOX, (DATABASE, 1))
        };
        let with = |port, protocol| {
            [policy(
                sandbox(),
                Profile::Restricted,
                Profile::Open,
                vec![Rule {
                    protocol,
                    ..rule(
                        Direction::Egress,
                        Peer::Workload(database()),
                        port,
                        Action::Allow,
                    )
                }],
            )]
        };
        assert!(allowed(&with(None, L4Protocol::Any), icmp));
        assert!(!allowed(&with(None, L4Protocol::Tcp), icmp));
        assert!(!allowed(&with(Some(1), L4Protocol::Any), icmp));
    }
}
