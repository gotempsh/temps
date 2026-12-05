// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The mesh paths under firewalld.
//!
//! With firewalld's nftables backend (Rocky 9 and every current RHEL
//! rebuild), firewalld filters `INPUT` in its own `inet firewalld` table and
//! rejects whatever the zone of the arriving interface does not allow. An
//! accept in Temps' tables (or in iptables, which firewalld does not read)
//! does not stop that, so the paths are opened through firewalld itself:
//!
//! * a zone of our own, [`FIREWALLD_ZONE`], bound to [`MESH_INTERFACE`]: its
//!   rules apply only to traffic arriving on the mesh interface, which a rich
//!   rule in a shared zone (`public`) cannot express;
//! * target `default` (reject the rest), with nothing in it but one rich
//!   rule per path, each with its source, destination, protocol and port,
//!   and intra-zone forwarding only on the mesh hub;
//! * written to the permanent configuration so it survives reboots and
//!   reloads, and mirrored into the runtime one with the same commands, so a
//!   change never needs a reload.
//!
//! Only creating the zone needs one: firewalld cannot create a zone at
//! runtime. A reload discards every runtime-only change on the host, so it
//! is done only when the runtime and permanent configurations of every other
//! zone and policy match; otherwise the zone is left saved and the operator
//! is told to reload ([`FirewalldOutcome::ReloadPending`]).
//!
//! `firewall-cmd` is used rather than firewalld's D-Bus API: it is the
//! interface firewalld documents and keeps stable, ships with every
//! firewalld, and needs no D-Bus client in this binary.
//!
//! The zone replaces nothing the operator relies on: the mesh lockdown
//! already drops everything else arriving on the mesh interface, and the
//! zone the interface leaves (`public` by default, or `trusted` where an
//! operator worked around this by hand) allowed at least as much. With the
//! mesh off the zone is deleted and the interface falls back to the default
//! zone.

use std::collections::BTreeMap;

use ipnet::Ipv4Net;

use super::{
    CommandOutcome, FirewallCommandError, FirewallHost, MeshHostAccess, MeshPath, Protocol,
    FIREWALLD_ZONE,
};
use crate::mesh::MESH_INTERFACE;

/// What firewalld needed this pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FirewalldOutcome {
    /// firewalld is not installed: nothing to open or remove.
    #[default]
    NotInstalled,
    /// firewalld is installed but not running: nothing filters now, but a
    /// saved zone (to remove) would come back when it starts.
    Stopped,
    Current,
    Changed,
    /// The zone is saved but not active, because activating it needs a
    /// reload that would discard runtime-only changes in `differing` (zones
    /// and policies).
    ReloadPending {
        differing: Vec<String>,
    },
    Failed(FirewallCommandError),
}

impl FirewalldOutcome {
    /// What the outcome means and what to run, for logs.
    pub fn describe(&self) -> String {
        match self {
            Self::NotInstalled => "firewalld is not installed".to_string(),
            Self::Stopped => "firewalld is not running".to_string(),
            Self::Current => format!("zone {FIREWALLD_ZONE} is current"),
            Self::Changed => format!("zone {FIREWALLD_ZONE} was updated"),
            Self::ReloadPending { differing } => format!(
                "zone {FIREWALLD_ZONE} for {MESH_INTERFACE} is saved but not active: activating \
                 it needs a reload, which would discard runtime-only firewalld changes in {}. \
                 Run `sudo firewall-cmd --runtime-to-permanent` to keep those changes (or accept \
                 losing them), then `sudo firewall-cmd --reload`",
                differing.join(", ")
            ),
            Self::Failed(error) => error.to_string(),
        }
    }
}

/// One rich rule in the form this module writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RichRule {
    source: Ipv4Net,
    destination: Option<Ipv4Net>,
    protocol: Protocol,
    port: u16,
}

impl RichRule {
    fn of(path: &MeshPath) -> Self {
        Self {
            source: path.source,
            destination: Some(Ipv4Net::from(path.destination)),
            protocol: path.protocol,
            port: path.port,
        }
    }
}

/// The rich rule that opens `path`.
pub fn render_rich_rule(path: &MeshPath) -> String {
    format!(
        "rule family=\"ipv4\" source address=\"{}\" destination address=\"{}\" port \
         port=\"{}\" protocol=\"{}\" accept",
        path.source,
        Ipv4Net::from(path.destination),
        path.port,
        path.protocol.as_str()
    )
}

/// Split a rich rule into `key="value"` and bare words, the quotes removed.
fn rich_tokens(text: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in text.chars() {
        match character {
            '"' => quoted = !quoted,
            character if character.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            character => current.push(character),
        }
    }
    if quoted {
        return None;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Some(tokens)
}

/// Parse a rule this module could have written; anything else (another
/// element, `not`, a log or limit clause, IPv6) is `None` and gets removed
/// from our zone.
fn parse_rich_rule(text: &str) -> Option<RichRule> {
    let tokens = rich_tokens(text)?;
    let mut tokens = tokens.iter().map(String::as_str);
    if tokens.next()? != "rule" {
        return None;
    }
    let mut family = None;
    let mut source = None;
    let mut destination = None;
    let mut port = None;
    let mut protocol = None;
    let mut accept = false;
    while let Some(token) = tokens.next() {
        match token {
            "source" if source.is_none() => {
                source = Some(tokens.next()?.strip_prefix("address=")?.parse().ok()?)
            }
            "destination" if destination.is_none() => {
                destination = Some(tokens.next()?.strip_prefix("address=")?.parse().ok()?)
            }
            "port" if port.is_none() => {
                for _ in 0..2 {
                    let element = tokens.next()?;
                    if let Some(value) = element.strip_prefix("port=") {
                        port = Some(value.parse::<u16>().ok()?);
                    } else {
                        let value = element.strip_prefix("protocol=")?;
                        protocol = Some(Protocol::parse(value)?);
                    }
                }
            }
            "accept" if !accept => accept = true,
            token => {
                if let Some(value) = token.strip_prefix("family=") {
                    if family.is_some() {
                        return None;
                    }
                    family = Some(value);
                } else if token != "priority=0" {
                    return None;
                }
            }
        }
    }
    if family != Some("ipv4") || !accept {
        return None;
    }
    Some(RichRule {
        source: source?,
        destination,
        protocol: protocol?,
        port: port.filter(|port| *port != 0)?,
    })
}

/// A zone as `firewall-cmd --zone=<zone> --list-all` prints it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ZoneView {
    target: String,
    interfaces: Vec<String>,
    sources: Vec<String>,
    services: Vec<String>,
    ports: Vec<String>,
    protocols: Vec<String>,
    source_ports: Vec<String>,
    icmp_blocks: Vec<String>,
    forward_ports: Vec<String>,
    rich_rules: Vec<String>,
    masquerade: bool,
    icmp_block_inversion: bool,
    /// Intra-zone forwarding; `None` before firewalld 1.0, which has none.
    forward: Option<bool>,
}

/// Parse `--list-all`. Keys are `  key: value` lines; forward ports and rich
/// rules follow their key one per tab-indented line.
pub(crate) fn parse_zone(text: &str) -> Result<ZoneView, String> {
    let mut view = ZoneView::default();
    let mut target = None;
    let mut continuation: Option<&str> = None;
    for line in text.lines() {
        if line.starts_with('\t') {
            let value = line.trim().to_string();
            match continuation {
                Some("rich rules") => view.rich_rules.push(value),
                Some("forward-ports") => view.forward_ports.push(value),
                _ => return Err(format!("unexpected line in firewall-cmd output: {line:?}")),
            }
            continue;
        }
        let Some((key, value)) = line.trim().split_once(':') else {
            continuation = None;
            continue;
        };
        let key = key.trim();
        let list = || value.split_whitespace().map(str::to_string).collect();
        let yes = value.trim() == "yes";
        continuation = None;
        match key {
            "target" => target = Some(value.trim().to_string()),
            "interfaces" => view.interfaces = list(),
            "sources" => view.sources = list(),
            "services" => view.services = list(),
            "ports" => view.ports = list(),
            "protocols" => view.protocols = list(),
            "source-ports" => view.source_ports = list(),
            "icmp-blocks" => view.icmp_blocks = list(),
            "masquerade" => view.masquerade = yes,
            "icmp-block-inversion" => view.icmp_block_inversion = yes,
            "forward" => view.forward = Some(yes),
            "forward-ports" | "rich rules" => {
                continuation = Some(key);
                // Old firewalld prints forward ports on the key's own line.
                if key == "forward-ports" {
                    view.forward_ports
                        .extend(value.split_whitespace().map(str::to_string));
                }
            }
            _ => {}
        }
    }
    view.target = target.ok_or_else(|| {
        format!("firewall-cmd --list-all printed no target for zone {FIREWALLD_ZONE}: {text:?}")
    })?;
    Ok(view)
}

/// What it takes to make a zone hold exactly `access`'s paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ZoneChanges {
    /// `--set-target=default`: permanent only, so at runtime it needs a
    /// reload.
    set_target: bool,
    /// `firewall-cmd` arguments, valid both with `--permanent` and at
    /// runtime, after `--zone=<zone>`.
    commands: Vec<String>,
}

pub(crate) fn zone_changes(view: &ZoneView, access: &MeshHostAccess) -> ZoneChanges {
    let mut commands = Vec::new();
    let mut remove = |option: &str, values: &[String]| {
        commands.extend(
            values
                .iter()
                .map(|value| format!("--remove-{option}={value}")),
        );
    };
    remove("source", &view.sources);
    remove("service", &view.services);
    remove("port", &view.ports);
    remove("protocol", &view.protocols);
    remove("source-port", &view.source_ports);
    remove("icmp-block", &view.icmp_blocks);
    remove("forward-port", &view.forward_ports);
    let others: Vec<String> = view
        .interfaces
        .iter()
        .filter(|interface| *interface != MESH_INTERFACE)
        .cloned()
        .collect();
    remove("interface", &others);
    if view.masquerade {
        commands.push("--remove-masquerade".to_string());
    }
    if view.icmp_block_inversion {
        commands.push("--remove-icmp-block-inversion".to_string());
    }
    if let Some(forward) = view.forward {
        if forward != access.relay() {
            commands.push(
                if access.relay() {
                    "--add-forward"
                } else {
                    "--remove-forward"
                }
                .to_string(),
            );
        }
    }

    let wanted: Vec<RichRule> = access.paths().iter().map(RichRule::of).collect();
    let mut kept = Vec::new();
    for text in &view.rich_rules {
        match parse_rich_rule(text) {
            Some(rule) if wanted.contains(&rule) && !kept.contains(&rule) => kept.push(rule),
            _ => commands.push(format!("--remove-rich-rule={text}")),
        }
    }
    for path in access.paths() {
        if !kept.contains(&RichRule::of(path)) {
            commands.push(format!("--add-rich-rule={}", render_rich_rule(path)));
        }
    }
    // Last, so a zone that is wrong otherwise never takes the interface
    // before its rules are right.
    if !view
        .interfaces
        .iter()
        .any(|interface| interface == MESH_INTERFACE)
    {
        commands.push(format!("--change-interface={MESH_INTERFACE}"));
    }
    ZoneChanges {
        set_target: view.target != "default",
        commands,
    }
}

fn args<const N: usize>(values: [&str; N]) -> Vec<String> {
    values.into_iter().map(str::to_string).collect()
}

async fn run(host: &dyn FirewallHost, args: Vec<String>) -> Result<String, FirewallCommandError> {
    let what = args.join(" ");
    host.firewall_cmd(&args).await.success(&what)
}

/// Whether firewalld runs: `Some(outcome)` when it does not.
async fn not_running(
    host: &dyn FirewallHost,
) -> Result<Option<FirewalldOutcome>, FirewallCommandError> {
    match host.firewall_cmd(&args(["--state"])).await {
        CommandOutcome::Missing => Ok(Some(FirewalldOutcome::NotInstalled)),
        CommandOutcome::Exited {
            code,
            stdout,
            stderr,
        } => {
            if code == Some(0) && stdout.trim() == "running" {
                Ok(None)
            } else if code == Some(252)
                || stdout.contains("not running")
                || stderr.contains("not running")
            {
                Ok(Some(FirewalldOutcome::Stopped))
            } else {
                Err(FirewallCommandError::Exited {
                    command: "firewall-cmd --state".to_string(),
                    code,
                    stderr: stderr.trim().to_string(),
                })
            }
        }
        CommandOutcome::Failed(error) => Err(error),
    }
}

async fn has_zone(host: &dyn FirewallHost, permanent: bool) -> Result<bool, FirewallCommandError> {
    let mut query = Vec::new();
    if permanent {
        query.push("--permanent".to_string());
    }
    query.push("--get-zones".to_string());
    Ok(run(host, query)
        .await?
        .split_whitespace()
        .any(|zone| zone == FIREWALLD_ZONE))
}

fn zone_args(permanent: bool, rest: &[String]) -> Vec<String> {
    let mut all = Vec::with_capacity(rest.len() + 2);
    if permanent {
        all.push("--permanent".to_string());
    }
    all.push(format!("--zone={FIREWALLD_ZONE}"));
    all.extend(rest.iter().cloned());
    all
}

async fn view(host: &dyn FirewallHost, permanent: bool) -> Result<ZoneView, FirewallCommandError> {
    let query = zone_args(permanent, &args(["--list-all"]));
    let output = run(host, query.clone()).await?;
    parse_zone(&output).map_err(|reason| FirewallCommandError::UnreadableOutput {
        command: format!("firewall-cmd {}", query.join(" ")),
        reason,
    })
}

/// Reconcile firewalld with `desired` (`None`: remove our zone).
pub async fn reconcile(
    host: &dyn FirewallHost,
    desired: Option<&MeshHostAccess>,
) -> FirewalldOutcome {
    match not_running(host).await {
        Ok(None) => {}
        Ok(Some(outcome)) => return outcome,
        Err(error) => return FirewalldOutcome::Failed(error),
    }
    let result = match desired {
        Some(access) => install(host, access).await,
        None => remove(host).await,
    };
    result.unwrap_or_else(FirewalldOutcome::Failed)
}

async fn install(
    host: &dyn FirewallHost,
    access: &MeshHostAccess,
) -> Result<FirewalldOutcome, FirewallCommandError> {
    let mut changed = false;
    if !has_zone(host, true).await? {
        run(
            host,
            args(["--permanent", &format!("--new-zone={FIREWALLD_ZONE}")]),
        )
        .await?;
        changed = true;
    }
    let permanent = zone_changes(&view(host, true).await?, access);
    if permanent.set_target {
        run(host, zone_args(true, &args(["--set-target=default"]))).await?;
        changed = true;
    }
    for command in &permanent.commands {
        run(host, zone_args(true, std::slice::from_ref(command))).await?;
        changed = true;
    }

    let needs_reload = !has_zone(host, false).await? || {
        let runtime = zone_changes(&view(host, false).await?, access);
        if !runtime.set_target {
            changed |= apply_runtime(host, &runtime).await?;
        }
        runtime.set_target
    };
    if needs_reload {
        let differing = runtime_only_changes(host).await?;
        if !differing.is_empty() {
            return Ok(FirewalldOutcome::ReloadPending { differing });
        }
        run(host, args(["--reload"])).await?;
        changed = true;
        // NetworkManager may hand the interface back to its own zone on a
        // reload; take it again at runtime.
        let runtime = zone_changes(&view(host, false).await?, access);
        apply_runtime(host, &runtime).await?;
    }
    Ok(if changed {
        FirewalldOutcome::Changed
    } else {
        FirewalldOutcome::Current
    })
}

async fn apply_runtime(
    host: &dyn FirewallHost,
    changes: &ZoneChanges,
) -> Result<bool, FirewallCommandError> {
    for command in &changes.commands {
        run(host, zone_args(false, std::slice::from_ref(command))).await?;
    }
    Ok(!changes.commands.is_empty())
}

/// Mesh off: empty the runtime zone (the interface returns to the default
/// zone) and delete the permanent one. The empty runtime zone goes with the
/// next reload, whoever does it; it matches nothing meanwhile.
async fn remove(host: &dyn FirewallHost) -> Result<FirewalldOutcome, FirewallCommandError> {
    let mut changed = false;
    if has_zone(host, false).await? {
        let runtime = view(host, false).await?;
        let commands = runtime
            .rich_rules
            .iter()
            .map(|rule| format!("--remove-rich-rule={rule}"))
            .chain(
                runtime
                    .interfaces
                    .iter()
                    .map(|interface| format!("--remove-interface={interface}")),
            );
        for command in commands {
            run(host, zone_args(false, &[command])).await?;
            changed = true;
        }
    }
    if has_zone(host, true).await? {
        run(
            host,
            args(["--permanent", &format!("--delete-zone={FIREWALLD_ZONE}")]),
        )
        .await?;
        changed = true;
    }
    Ok(if changed {
        FirewalldOutcome::Changed
    } else {
        FirewalldOutcome::Current
    })
}

/// `--list-all-zones` (or `--list-all-policies`) output keyed by zone, our
/// own zone and the interface bindings left out: NetworkManager binds
/// interfaces at runtime only, and firewalld keeps those across a reload.
fn blocks(text: &str) -> BTreeMap<String, Vec<String>> {
    let mut blocks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            let name = line
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            current = (name != FIREWALLD_ZONE).then_some(name);
            if let Some(name) = &current {
                blocks.entry(name.clone()).or_default();
            }
            continue;
        }
        if line.trim_start().starts_with("interfaces:") {
            continue;
        }
        if let Some(lines) = current.as_ref().and_then(|name| blocks.get_mut(name)) {
            lines.push(line.trim_end().to_string());
        }
    }
    blocks
}

/// The names whose runtime and permanent blocks differ.
fn differing(runtime: &str, permanent: &str) -> Vec<String> {
    let (runtime, permanent) = (blocks(runtime), blocks(permanent));
    let mut names: Vec<String> = runtime
        .keys()
        .chain(permanent.keys())
        .filter(|name| runtime.get(*name) != permanent.get(*name))
        .cloned()
        .collect();
    names.dedup();
    names
}

/// A reload makes the permanent configuration the runtime one. The zones
/// and policies (ours aside) whose runtime configuration differs from the
/// permanent one, which a reload would change: empty when it is safe.
async fn runtime_only_changes(
    host: &dyn FirewallHost,
) -> Result<Vec<String>, FirewallCommandError> {
    let runtime = run(host, args(["--list-all-zones"])).await?;
    let permanent = run(host, args(["--permanent", "--list-all-zones"])).await?;
    let mut changed: Vec<String> = differing(&runtime, &permanent)
        .into_iter()
        .map(|zone| format!("zone {zone}"))
        .collect();
    // Policies exist since firewalld 0.9; older ones fail both queries.
    let runtime = run(host, args(["--list-all-policies"])).await;
    let permanent = run(host, args(["--permanent", "--list-all-policies"])).await;
    match (runtime, permanent) {
        (Ok(runtime), Ok(permanent)) => changed.extend(
            differing(&runtime, &permanent)
                .into_iter()
                .map(|policy| format!("policy {policy}")),
        ),
        (Err(_), Err(_)) => {}
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => return Err(error),
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::{MeshAgentApi, MeshLockdown};
    use crate::mesh_host_access::tests::FakeHost;

    fn worker() -> MeshHostAccess {
        MeshHostAccess::new(
            "10.201.0.5".parse().unwrap(),
            &MeshLockdown {
                vxlan_port: 4789,
                mesh: "10.201.0.0/16".parse().unwrap(),
                node_api_port: None,
                agent_api: Some(MeshAgentApi {
                    from: "10.201.0.1".parse().unwrap(),
                    port: 3100,
                }),
                relay: false,
            },
        )
        .unwrap()
    }

    const VXLAN_RULE: &str = "rule family=\"ipv4\" source address=\"10.201.0.0/16\" destination address=\"10.201.0.5/32\" port port=\"4789\" protocol=\"udp\" accept";
    const AGENT_RULE: &str = "rule family=\"ipv4\" source address=\"10.201.0.1/32\" destination address=\"10.201.0.5/32\" port port=\"3100\" protocol=\"tcp\" accept";

    /// `--list-all` for a zone, as firewalld 1.x prints it.
    fn zone(header: &str, interfaces: &str, rules: &[&str], forward: &str) -> String {
        let mut text = format!(
            "{header}\n  target: default\n  ingress-priority: 0\n  egress-priority: 0\n  \
             icmp-block-inversion: no\n  interfaces: {interfaces}\n  sources: \n  services: \n  \
             ports: \n  protocols: \n  forward: {forward}\n  masquerade: no\n  forward-ports: \n  \
             source-ports: \n  icmp-blocks: \n  rich rules: \n"
        );
        for rule in rules {
            text.push('\t');
            text.push_str(rule);
            text.push('\n');
        }
        text
    }

    #[test]
    fn each_path_is_one_rich_rule_scoped_to_its_source_and_this_host() {
        let rules: Vec<String> = worker().paths().iter().map(render_rich_rule).collect();
        assert_eq!(rules, [VXLAN_RULE, AGENT_RULE]);
        // What it writes is what it recognises.
        for (rule, path) in rules.iter().zip(worker().paths()) {
            assert_eq!(parse_rich_rule(rule), Some(RichRule::of(path)));
        }
    }

    #[test]
    fn rules_it_did_not_write_are_not_recognised() {
        for foreign in [
            "rule family=\"ipv4\" source NOT address=\"10.201.0.0/16\" port port=\"4789\" protocol=\"udp\" accept",
            "rule family=\"ipv4\" source address=\"10.201.0.0/16\" port port=\"4789\" protocol=\"udp\" log prefix=\"x\" accept",
            "rule family=\"ipv6\" source address=\"fd00::/8\" port port=\"4789\" protocol=\"udp\" accept",
            "rule family=\"ipv4\" source address=\"10.201.0.0/16\" port port=\"4789\" protocol=\"udp\" drop",
            "rule family=\"ipv4\" source address=\"10.201.0.0/16\" service name=\"ssh\" accept",
            "rule family=\"ipv4\" port port=\"4789\" protocol=\"udp\" accept",
        ] {
            assert_eq!(parse_rich_rule(foreign), None, "{foreign}");
        }
        // firewalld's own normalisation: a zero priority, attributes in
        // another order.
        assert!(parse_rich_rule(
            "rule priority=\"0\" family=\"ipv4\" source address=\"10.201.0.0/16\" port protocol=\"udp\" port=\"4789\" accept"
        )
        .is_some());
    }

    #[test]
    fn an_empty_zone_gets_the_rules_and_then_the_interface() {
        let view = parse_zone(&zone("temps-mesh", "", &[], "no")).unwrap();
        let changes = zone_changes(&view, &worker());
        assert!(!changes.set_target);
        assert_eq!(
            changes.commands,
            [
                format!("--add-rich-rule={VXLAN_RULE}"),
                format!("--add-rich-rule={AGENT_RULE}"),
                "--change-interface=temps-wg0".to_string(),
            ]
        );
    }

    #[test]
    fn a_current_zone_needs_nothing() {
        let view = parse_zone(&zone(
            "temps-mesh (active)",
            "temps-wg0",
            &[VXLAN_RULE, AGENT_RULE],
            "no",
        ))
        .unwrap();
        assert_eq!(zone_changes(&view, &worker()), ZoneChanges::default());
    }

    /// Upgrade from an older rule set: a rule for a port the cluster no
    /// longer uses goes, the current one comes, and anything else someone
    /// added to our zone (a service, a port, another interface) is removed so
    /// the zone never opens more than the mesh paths.
    #[test]
    fn an_older_or_widened_zone_is_brought_back_to_exactly_the_paths() {
        let old_vxlan = VXLAN_RULE.replace("4789", "8472");
        let mut text = zone(
            "temps-mesh",
            "temps-wg0 eth1",
            &[&old_vxlan, AGENT_RULE],
            "no",
        );
        text = text.replace("services: \n", "services: ssh\n");
        text = text.replace("\n  ports: \n", "\n  ports: 8080/tcp\n");
        text = text.replace("target: default", "target: ACCEPT");
        let changes = zone_changes(&parse_zone(&text).unwrap(), &worker());
        assert!(changes.set_target);
        assert_eq!(
            changes.commands,
            [
                "--remove-service=ssh".to_string(),
                "--remove-port=8080/tcp".to_string(),
                "--remove-interface=eth1".to_string(),
                format!("--remove-rich-rule={old_vxlan}"),
                format!("--add-rich-rule={VXLAN_RULE}"),
            ]
        );
    }

    #[test]
    fn only_the_hub_forwards_within_the_zone() {
        let hub = MeshHostAccess::new(
            "10.201.0.1".parse().unwrap(),
            &MeshLockdown {
                vxlan_port: 4789,
                mesh: "10.201.0.0/16".parse().unwrap(),
                node_api_port: Some(8443),
                agent_api: None,
                relay: true,
            },
        )
        .unwrap();
        let view = parse_zone(&zone("temps-mesh", "temps-wg0", &[], "no")).unwrap();
        assert!(zone_changes(&view, &hub)
            .commands
            .contains(&"--add-forward".to_string()));
        let view = parse_zone(&zone(
            "temps-mesh",
            "temps-wg0",
            &[VXLAN_RULE, AGENT_RULE],
            "yes",
        ))
        .unwrap();
        assert_eq!(
            zone_changes(&view, &worker()).commands,
            ["--remove-forward".to_string()]
        );
        // firewalld before 1.0 has no intra-zone forwarding to set.
        let old = zone("temps-mesh", "temps-wg0", &[VXLAN_RULE, AGENT_RULE], "no")
            .replace("  forward: no\n", "");
        let commands = zone_changes(&parse_zone(&old).unwrap(), &hub).commands;
        assert!(
            !commands.iter().any(|command| command.contains("forward")),
            "{commands:?}"
        );
    }

    #[test]
    fn unreadable_output_is_an_error_not_an_empty_zone() {
        assert!(parse_zone("").is_err());
        assert!(parse_zone("temps-mesh\n\tstray\n").is_err());
    }

    /// Zones whose runtime and permanent configuration differ, ignoring
    /// interface bindings and our own zone.
    #[test]
    fn runtime_only_changes_are_found_per_zone() {
        let public = zone("public (default, active)", "eth0", &[], "yes");
        let public_saved = zone("public (default)", "", &[], "yes");
        let ours = zone("temps-mesh", "temps-wg0", &[VXLAN_RULE], "no");
        let runtime = format!("{public}\n{ours}");
        assert!(differing(&runtime, &public_saved).is_empty());
        let extra = public.replace("\n  ports: \n", "\n  ports: 9000/tcp\n");
        assert_eq!(differing(&extra, &public_saved), ["public"]);
    }

    fn running_host() -> FakeHost {
        let host = FakeHost::default();
        host.script("--state", Ok("running\n"));
        host
    }

    /// First install on a host with no runtime-only changes: create the
    /// zone, fill it, reload once to activate it, then bind the interface at
    /// runtime in case NetworkManager took it back.
    #[tokio::test]
    async fn the_first_install_creates_the_zone_and_reloads_once() {
        let host = running_host();
        host.script("--permanent --get-zones", Ok("public trusted\n"));
        host.script(
            "--permanent --zone=temps-mesh --list-all",
            Ok(&zone("temps-mesh", "", &[], "no")),
        );
        host.script("--get-zones", Ok("public trusted\n"));
        let zones = zone("public", "", &[], "yes");
        host.script("--list-all-zones", Ok(&zones));
        host.script("--permanent --list-all-zones", Ok(&zones));
        host.script("--list-all-policies", Ok(""));
        host.script("--permanent --list-all-policies", Ok(""));
        host.script(
            "--zone=temps-mesh --list-all",
            Ok(&zone(
                "temps-mesh (active)",
                "",
                &[VXLAN_RULE, AGENT_RULE],
                "no",
            )),
        );

        assert_eq!(
            reconcile(&host, Some(&worker())).await,
            FirewalldOutcome::Changed
        );
        let writes = host.firewalld_writes();
        assert_eq!(
            writes,
            [
                "--permanent --new-zone=temps-mesh".to_string(),
                format!("--permanent --zone=temps-mesh --add-rich-rule={VXLAN_RULE}"),
                format!("--permanent --zone=temps-mesh --add-rich-rule={AGENT_RULE}"),
                "--permanent --zone=temps-mesh --change-interface=temps-wg0".to_string(),
                "--reload".to_string(),
                "--zone=temps-mesh --change-interface=temps-wg0".to_string(),
            ]
        );
    }

    /// Runtime-only changes elsewhere are never discarded: the zone stays
    /// saved and the operator is told exactly what to run.
    #[tokio::test]
    async fn a_reload_that_would_lose_runtime_changes_is_left_to_the_operator() {
        let host = running_host();
        host.script("--permanent --get-zones", Ok("public temps-mesh\n"));
        host.script(
            "--permanent --zone=temps-mesh --list-all",
            Ok(&zone(
                "temps-mesh",
                "temps-wg0",
                &[VXLAN_RULE, AGENT_RULE],
                "no",
            )),
        );
        host.script("--get-zones", Ok("public\n"));
        let saved = zone("public", "", &[], "yes");
        host.script(
            "--list-all-zones",
            Ok(&saved.replace("\n  ports: \n", "\n  ports: 9000/tcp\n")),
        );
        host.script("--permanent --list-all-zones", Ok(&saved));
        host.script("--list-all-policies", Err(1));
        host.script("--permanent --list-all-policies", Err(1));

        let outcome = reconcile(&host, Some(&worker())).await;
        let FirewalldOutcome::ReloadPending { differing } = &outcome else {
            panic!("expected a pending reload, got {outcome:?}");
        };
        assert_eq!(differing, &["zone public".to_string()]);
        let reason = outcome.describe();
        assert!(reason.contains("firewall-cmd --reload"), "{reason}");
        assert!(
            host.firewalld_writes().is_empty(),
            "{:?}",
            host.firewalld_writes()
        );
    }

    /// Steady state: both configurations current, nothing written, no
    /// reload.
    #[tokio::test]
    async fn a_current_zone_is_left_alone() {
        let host = running_host();
        host.script("--permanent --get-zones", Ok("public temps-mesh\n"));
        host.script("--get-zones", Ok("public temps-mesh\n"));
        let current = zone("temps-mesh", "temps-wg0", &[VXLAN_RULE, AGENT_RULE], "no");
        host.script("--permanent --zone=temps-mesh --list-all", Ok(&current));
        host.script("--zone=temps-mesh --list-all", Ok(&current));
        assert_eq!(
            reconcile(&host, Some(&worker())).await,
            FirewalldOutcome::Current
        );
        assert!(host.firewalld_writes().is_empty());
    }

    /// A port change is applied to both configurations without a reload.
    #[tokio::test]
    async fn a_changed_port_is_applied_without_a_reload() {
        let host = running_host();
        host.script("--permanent --get-zones", Ok("public temps-mesh\n"));
        host.script("--get-zones", Ok("public temps-mesh\n"));
        let old = zone(
            "temps-mesh",
            "temps-wg0",
            &[&VXLAN_RULE.replace("4789", "8472"), AGENT_RULE],
            "no",
        );
        host.script("--permanent --zone=temps-mesh --list-all", Ok(&old));
        host.script("--zone=temps-mesh --list-all", Ok(&old));
        assert_eq!(
            reconcile(&host, Some(&worker())).await,
            FirewalldOutcome::Changed
        );
        let writes = host.firewalld_writes();
        assert_eq!(writes.len(), 4, "{writes:?}");
        assert!(!writes.contains(&"--reload".to_string()), "{writes:?}");
    }

    /// Mesh off: the runtime zone is emptied (the interface falls back to
    /// the default zone) and the permanent one deleted; no reload.
    #[tokio::test]
    async fn with_the_mesh_off_the_zone_is_removed() {
        let host = running_host();
        host.script("--get-zones", Ok("public temps-mesh\n"));
        host.script(
            "--zone=temps-mesh --list-all",
            Ok(&zone(
                "temps-mesh (active)",
                "temps-wg0",
                &[VXLAN_RULE],
                "no",
            )),
        );
        host.script("--permanent --get-zones", Ok("public temps-mesh\n"));
        assert_eq!(reconcile(&host, None).await, FirewalldOutcome::Changed);
        assert_eq!(
            host.firewalld_writes(),
            [
                format!("--zone=temps-mesh --remove-rich-rule={VXLAN_RULE}"),
                "--zone=temps-mesh --remove-interface=temps-wg0".to_string(),
                "--permanent --delete-zone=temps-mesh".to_string(),
            ]
        );

        // Already gone: nothing to do.
        let host = running_host();
        host.script("--get-zones", Ok("public\n"));
        host.script("--permanent --get-zones", Ok("public\n"));
        assert_eq!(reconcile(&host, None).await, FirewalldOutcome::Current);
    }

    #[tokio::test]
    async fn a_host_without_firewalld_is_not_touched() {
        let host = FakeHost::default();
        assert_eq!(
            reconcile(&host, Some(&worker())).await,
            FirewalldOutcome::NotInstalled
        );
        let stopped = FakeHost::default();
        stopped.script("--state", Err(252));
        assert_eq!(
            reconcile(&stopped, Some(&worker())).await,
            FirewalldOutcome::Stopped
        );
        let broken = FakeHost::default();
        broken.script("--state", Err(1));
        assert!(matches!(
            reconcile(&broken, Some(&worker())).await,
            FirewalldOutcome::Failed(_)
        ));
    }
}
