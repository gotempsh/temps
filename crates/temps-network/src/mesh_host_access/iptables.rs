// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The mesh paths as iptables `INPUT` rules (what ufw hosts need).
//!
//! One rule per [`MeshPath`], at the top of `INPUT`, tagged
//! [`MESH_ACCESS_MARKER`]:
//!
//! ```text
//! -I INPUT 1 -i temps-wg0 -s <source> -d <this host>/32 -p <proto> -m <proto> \
//!     --dport <port> -m comment --comment temps-mesh-access-v1 -j ACCEPT
//! ```
//!
//! Like [`crate::resolver_access`], each reconcile rewrites stale or
//! misplaced owned rules in one `iptables-restore --noflush` transaction,
//! so a reboot, a firewall reload or a changed port heals on the next pass and
//! a failed write leaves the previous rules in place. Rules carrying another
//! version of the marker ([`MESH_ACCESS_PREFIX`]) are from an older rule set
//! and are replaced; with the mesh off every owned rule is deleted. The
//! resolver's rules and these share the top of the chain, and each counts the
//! other's as part of the leading block, so neither keeps displacing the
//! other.

use ipnet::Ipv4Net;

use super::{MeshHostAccess, Protocol, MESH_ACCESS_MARKER, MESH_ACCESS_PREFIX};
use crate::mesh::MESH_INTERFACE;
use crate::resolver_access::{comments, is_resolver_accept, tokenize};

const INPUT_CHAIN: &str = "INPUT";

/// One owned rule, in the semantic form iptables reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AccessRule {
    source: Ipv4Net,
    destination: Ipv4Net,
    protocol: Protocol,
    port: u16,
}

impl AccessRule {
    fn args(&self) -> String {
        let protocol = self.protocol.as_str();
        format!(
            "-i {MESH_INTERFACE} -s {} -d {} -p {protocol} -m {protocol} --dport {} -m comment \
             --comment {MESH_ACCESS_MARKER} -j ACCEPT",
            self.source, self.destination, self.port
        )
    }
}

fn desired(access: &MeshHostAccess) -> Vec<AccessRule> {
    access
        .paths()
        .iter()
        .map(|path| AccessRule {
            source: path.source,
            destination: Ipv4Net::from(path.destination),
            protocol: path.protocol,
            port: path.port,
        })
        .collect()
}

/// Parse a rule this version writes. Anything with a clause we did not write
/// (negation, another match, a different target or interface) returns
/// `None`, so it is rewritten rather than trusted because it resembles the
/// desired rule.
fn parse_rule(tokens: &[String]) -> Option<AccessRule> {
    let mut input = None;
    let mut source = None;
    let mut destination = None;
    let mut protocol: Option<&str> = None;
    let mut dport = None;
    let mut jump = None;
    let mut comment = None;
    let mut index = 2;
    while index < tokens.len() {
        let value = tokens.get(index + 1)?.as_str();
        match tokens[index].as_str() {
            "-i" if input.is_none() => input = Some(value),
            "-s" if source.is_none() => source = Some(value.parse::<Ipv4Net>().ok()?),
            "-d" if destination.is_none() => destination = Some(value.parse::<Ipv4Net>().ok()?),
            "-p" if protocol.is_none() => protocol = Some(value),
            "-m" if value == "comment" || Some(value) == protocol => {}
            "--dport" if dport.is_none() => dport = Some(value),
            "--comment" if comment.is_none() => comment = Some(value),
            "-j" if jump.is_none() => jump = Some(value),
            _ => return None,
        }
        index += 2;
    }
    if input != Some(MESH_INTERFACE)
        || jump != Some("ACCEPT")
        || comment != Some(MESH_ACCESS_MARKER)
    {
        return None;
    }
    Some(AccessRule {
        source: source?,
        destination: destination?,
        protocol: Protocol::parse(protocol?)?,
        port: dport?.parse::<u16>().ok().filter(|port| *port != 0)?,
    })
}

/// Whether `tokens` (one `-A INPUT` line) is a mesh-access ACCEPT rule of
/// this version, for the resolver's leading-block check.
pub(crate) fn is_mesh_accept(tokens: &[String]) -> bool {
    parse_rule(tokens).is_some()
}

/// What one backend's `INPUT` chain needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    Current,
    /// An empty chain with an ACCEPT policy drops nothing. Left untouched so
    /// probing an unused backend (typically `iptables-legacy` on an nftables
    /// host) never creates firewall state there; a firewall that later starts
    /// filtering is picked up on the next recheck.
    NotFiltering,
    /// An `iptables-restore --noflush` batch.
    Rewrite(String),
}

/// Decide from `iptables -S INPUT` output. With `desired`, its rules must sit
/// in the leading block of Temps accept rules and be the only rules carrying
/// any mesh-access marker; without it, no rule may carry one.
pub fn plan(listing: &str, desired_access: Option<&MeshHostAccess>) -> Plan {
    let rules: Vec<(&str, Option<Vec<String>>)> = listing
        .lines()
        .filter(|line| line.starts_with("-A INPUT "))
        .map(|line| (line, tokenize(line)))
        .collect();
    let owned: Vec<&str> = rules
        .iter()
        .filter(|(_, tokens)| {
            tokens.as_deref().is_some_and(|tokens| {
                comments(tokens).any(|comment| comment.starts_with(MESH_ACCESS_PREFIX))
            })
        })
        .map(|(line, _)| *line)
        .collect();
    let want = desired_access.map(desired).unwrap_or_default();

    if want.is_empty() {
        if owned.is_empty() {
            return Plan::Current;
        }
        return Plan::Rewrite(batch(&owned, &[]));
    }
    let accept_policy = listing.lines().any(|line| {
        line.split_ascii_whitespace()
            .eq(["-P", INPUT_CHAIN, "ACCEPT"])
    });
    if rules.is_empty() && accept_policy {
        return Plan::NotFiltering;
    }
    // The leading block ends at the first rule that is not a valid Temps
    // ACCEPT rule: anything below another tool's rule may already have been
    // dropped by it.
    let leading: Vec<AccessRule> = rules
        .iter()
        .take_while(|(_, tokens)| {
            tokens
                .as_deref()
                .is_some_and(|tokens| is_mesh_accept(tokens) || is_resolver_accept(tokens))
        })
        .filter_map(|(_, tokens)| parse_rule(tokens.as_deref()?))
        .collect();
    if owned.len() == want.len() && want.iter().all(|rule| leading.contains(rule)) {
        return Plan::Current;
    }
    Plan::Rewrite(batch(&owned, &want))
}

/// Delete every owned rule by the exact text iptables printed (quoting
/// included), then insert `want` at the top, bottom-up so they end up in
/// order.
fn batch(owned: &[&str], want: &[AccessRule]) -> String {
    let mut batch = String::from("*filter\n");
    for line in owned {
        batch.push_str("-D");
        batch.push_str(&line[2..]);
        batch.push('\n');
    }
    for rule in want.iter().rev() {
        batch.push_str(&format!("-I {INPUT_CHAIN} 1 {}\n", rule.args()));
    }
    batch.push_str("COMMIT\n");
    batch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::{MeshAgentApi, MeshLockdown};

    fn lockdown() -> MeshLockdown {
        MeshLockdown {
            vxlan_port: 4789,
            mesh: "10.201.0.0/16".parse().unwrap(),
            node_api_port: None,
            agent_api: Some(MeshAgentApi {
                from: "10.201.0.1".parse().unwrap(),
                port: 3100,
            }),
            relay: false,
        }
    }

    fn worker() -> MeshHostAccess {
        MeshHostAccess::new("10.201.0.5".parse().unwrap(), &lockdown()).unwrap()
    }

    fn control_plane() -> MeshHostAccess {
        MeshHostAccess::new(
            "10.201.0.1".parse().unwrap(),
            &MeshLockdown {
                node_api_port: Some(8443),
                agent_api: None,
                ..lockdown()
            },
        )
        .unwrap()
    }

    /// How `iptables -S INPUT` prints the worker's rules.
    const VXLAN: &str = "-A INPUT -s 10.201.0.0/16 -d 10.201.0.5/32 -i temps-wg0 -p udp -m udp --dport 4789 -m comment --comment temps-mesh-access-v1 -j ACCEPT";
    const AGENT: &str = "-A INPUT -s 10.201.0.1/32 -d 10.201.0.5/32 -i temps-wg0 -p tcp -m tcp --dport 3100 -m comment --comment temps-mesh-access-v1 -j ACCEPT";
    const RESOLVER: &str = "-A INPUT -s 172.20.5.0/24 -d 172.20.5.1/32 -i br-temps0 -p udp -m udp --dport 53 -m comment --comment temps-resolver-access-v1-node -j ACCEPT";
    const UFW_HOOK: &str = "-A INPUT -j ufw-before-logging-input";

    fn listing(rules: &[&str]) -> String {
        let mut text = String::from("-P INPUT DROP\n");
        for rule in rules {
            text.push_str(rule);
            text.push('\n');
        }
        text
    }

    fn batch_of(plan: Plan) -> String {
        match plan {
            Plan::Rewrite(batch) => batch,
            other => panic!("expected a rewrite, got {other:?}"),
        }
    }

    fn delete(rule: &str) -> String {
        rule.replacen("-A", "-D", 1)
    }

    /// The ufw case: a default-drop chain gets the worker's two rules,
    /// VXLAN from the mesh and the agent API from the control plane only,
    /// both on temps-wg0 and addressed to this host.
    #[test]
    fn a_worker_on_a_default_drop_chain_gets_vxlan_and_its_agent_api() {
        assert_eq!(
            batch_of(plan(&listing(&[UFW_HOOK]), Some(&worker()))),
            "*filter\n\
             -I INPUT 1 -i temps-wg0 -s 10.201.0.1/32 -d 10.201.0.5/32 -p tcp -m tcp --dport 3100 -m comment --comment temps-mesh-access-v1 -j ACCEPT\n\
             -I INPUT 1 -i temps-wg0 -s 10.201.0.0/16 -d 10.201.0.5/32 -p udp -m udp --dport 4789 -m comment --comment temps-mesh-access-v1 -j ACCEPT\n\
             COMMIT\n"
        );
    }

    #[test]
    fn the_control_plane_gets_vxlan_and_the_node_api_from_the_whole_mesh() {
        let batch = batch_of(plan(&listing(&[UFW_HOOK]), Some(&control_plane())));
        assert!(batch.contains("-s 10.201.0.0/16 -d 10.201.0.1/32 -p udp -m udp --dport 4789"));
        assert!(batch.contains("-s 10.201.0.0/16 -d 10.201.0.1/32 -p tcp -m tcp --dport 8443"));
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 2, "{batch}");
        assert!(!batch.contains("3100"), "{batch}");
    }

    /// A configured VXLAN port is the one opened, never the default.
    #[test]
    fn the_configured_vxlan_port_is_opened() {
        let access = MeshHostAccess::new(
            "10.201.0.5".parse().unwrap(),
            &MeshLockdown {
                vxlan_port: 8472,
                agent_api: None,
                ..lockdown()
            },
        )
        .unwrap();
        let batch = batch_of(plan(&listing(&[]), Some(&access)));
        assert!(batch.contains("--dport 8472"), "{batch}");
        assert!(!batch.contains("--dport 4789"), "{batch}");
    }

    #[test]
    fn what_it_inserts_is_current_afterwards() {
        assert_eq!(
            plan(&listing(&[VXLAN, AGENT, UFW_HOOK]), Some(&worker())),
            Plan::Current
        );
        // iptables-nft quotes comments.
        let quoted =
            |rule: &str| rule.replace(MESH_ACCESS_MARKER, &format!("\"{MESH_ACCESS_MARKER}\""));
        assert_eq!(
            plan(&listing(&[&quoted(VXLAN), &quoted(AGENT)]), Some(&worker())),
            Plan::Current
        );
    }

    /// The resolver's rules and ours share the top of INPUT in either order
    /// without either rewriting.
    #[test]
    fn resolver_rules_ahead_are_part_of_the_leading_block() {
        assert_eq!(
            plan(
                &listing(&[RESOLVER, VXLAN, AGENT, UFW_HOOK]),
                Some(&worker())
            ),
            Plan::Current
        );
        let tokens = tokenize(VXLAN).unwrap();
        assert!(is_mesh_accept(&tokens));
    }

    #[test]
    fn rules_pushed_below_another_tools_hook_are_moved_back_up() {
        let batch = batch_of(plan(&listing(&[UFW_HOOK, VXLAN, AGENT]), Some(&worker())));
        assert!(batch.contains(&delete(VXLAN)), "{batch}");
        assert!(batch.contains(&delete(AGENT)), "{batch}");
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 2);
    }

    /// Upgrade: an older rule set (another marker version, or the same
    /// marker with a port the cluster no longer uses) is replaced in the same
    /// transaction that inserts the current one.
    #[test]
    fn an_older_rule_set_is_replaced() {
        let older = VXLAN.replace("temps-mesh-access-v1", "temps-mesh-access-v0");
        let batch = batch_of(plan(&listing(&[&older, UFW_HOOK]), Some(&worker())));
        assert!(batch.contains(&delete(&older)), "{batch}");
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 2, "{batch}");

        let old_port = VXLAN.replace("--dport 4789", "--dport 8472");
        let batch = batch_of(plan(&listing(&[&old_port, AGENT]), Some(&worker())));
        assert!(batch.contains(&delete(&old_port)), "{batch}");
        assert!(batch.contains(&delete(AGENT)), "{batch}");
        assert!(batch.contains("--dport 4789"), "{batch}");

        // A worker whose agent stopped serving on the mesh loses that rule.
        let without_agent = MeshHostAccess::new(
            "10.201.0.5".parse().unwrap(),
            &MeshLockdown {
                agent_api: None,
                ..lockdown()
            },
        )
        .unwrap();
        let batch = batch_of(plan(&listing(&[VXLAN, AGENT]), Some(&without_agent)));
        assert!(batch.contains(&delete(AGENT)), "{batch}");
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 1, "{batch}");
    }

    #[test]
    fn an_owned_rule_someone_widened_is_rewritten_not_trusted() {
        let widened = AGENT.replace("-s 10.201.0.1/32 ", "");
        let batch = batch_of(plan(&listing(&[VXLAN, &widened]), Some(&worker())));
        assert!(batch.contains(&delete(&widened)), "{batch}");
        let other_interface = VXLAN.replace("temps-wg0", "eth0");
        let batch = batch_of(plan(&listing(&[&other_interface, AGENT]), Some(&worker())));
        assert!(batch.contains(&delete(&other_interface)), "{batch}");
    }

    /// Mesh off: every owned rule is deleted, nothing is inserted, and other
    /// tools' rules (the operator's own `ufw allow in on temps-wg0`
    /// included) are never touched.
    #[test]
    fn with_the_mesh_off_only_owned_rules_are_removed() {
        let operators = "-A INPUT -i temps-wg0 -j ACCEPT";
        let older = VXLAN.replace("temps-mesh-access-v1", "temps-mesh-access-v0");
        let batch = batch_of(plan(
            &listing(&[RESOLVER, VXLAN, AGENT, &older, operators, UFW_HOOK]),
            None,
        ));
        assert_eq!(
            batch,
            format!(
                "*filter\n{}\n{}\n{}\nCOMMIT\n",
                delete(VXLAN),
                delete(AGENT),
                delete(&older)
            )
        );
        // Nothing of ours: nothing to do, even on a default-drop chain.
        assert_eq!(
            plan(&listing(&[RESOLVER, operators, UFW_HOOK]), None),
            Plan::Current
        );
    }

    #[test]
    fn an_unused_backend_is_left_untouched() {
        assert_eq!(
            plan("-P INPUT ACCEPT\n", Some(&worker())),
            Plan::NotFiltering
        );
        assert!(matches!(
            plan("-P INPUT DROP\n", Some(&worker())),
            Plan::Rewrite(_)
        ));
    }

    #[test]
    fn our_marker_inside_another_comment_is_not_ours() {
        let embedded = "-A INPUT -p udp -m udp --dport 4789 -m comment --comment \"note temps-mesh-access-v1\" -j ACCEPT";
        assert_eq!(plan(&listing(&[embedded]), None), Plan::Current);
    }
}
