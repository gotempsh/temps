// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Host-firewall access from the app bridge to the Temps DNS resolver and
//! internal proxy.
//!
//! The `*.temps.local` resolver listens on the app bridge's gateway address
//! (ADR-024), so every query from a container is addressed to the host
//! itself and traverses the host's `INPUT` chain -- not `FORWARD`, which is
//! the only chain Docker programs. A host firewall that drops inbound traffic
//! by default (ufw's stock policy on Ubuntu) therefore drops every container
//! DNS query while the resolver keeps answering the host's own probe, which
//! arrives on loopback. Containers then lose *all* name resolution, public
//! names included, because the resolver is usually their only upstream.
//!
//! The internal proxy that answers `<environment>.<project>.temps.local`
//! (ADR-098) has the same problem: a container calls port 80 of the gateway,
//! nftables rewrites that to [`INTERNAL_PROXY_PORT`] of the same address
//! before `INPUT` runs, and a default-drop `INPUT` then drops the call. Names
//! resolve and every call times out.
//!
//! [`ResolverAccessGuard`] keeps exactly three rules per owner at the top of
//! `INPUT` -- UDP and TCP port 53, and TCP port [`INTERNAL_PROXY_PORT`], from
//! the bridge's subnet, arriving on the bridge, addressed to its gateway --
//! on every iptables backend that has the chain.
//! Each reconcile rewrites stale or misplaced owned rules in one
//! `iptables-restore --noflush` transaction, so a reboot, a firewall reload
//! or a recreated bridge (new `br-<id>` name) heals on the next pass and a
//! failed write leaves the previous rules in place.
//!
//! Firewalls that are pure nftables (an `inet` table with a drop policy, or
//! firewalld's nftables backend) cannot be opened from iptables: a drop in
//! any nftables base chain is final. Those hosts are detected by probing the
//! resolver from inside a container's network namespace, and reported with
//! the exact rule the operator needs to add.

// The planning logic is exercised by tests everywhere but only applied on Linux.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use ipnet::Ipv4Net;

use crate::error::NetworkError;

/// Prefix of every ownership marker this module writes. Rules are owned per
/// [`ResolverAccessOwner`], so two owners on one host never delete each
/// other's rules.
pub const RESOLVER_ACCESS_COMMENT_PREFIX: &str = "temps-resolver-access-v1-";
const INPUT_CHAIN: &str = "INPUT";
const DNS_PORT: u16 = 53;

/// The internal proxy's own port on the bridge address (ADR-098 D1): where
/// nftables sends containers' port-80 calls to `*.temps.local` names, so the
/// port the host firewall sees them on. Below 1024 so only root can hold it.
pub const INTERNAL_PROXY_PORT: u16 = 591;

/// Every port a rule of this module may open, so another owner's rule for
/// any of them is recognised as part of the leading block.
const OPENED_PORTS: [u16; 2] = [DNS_PORT, INTERNAL_PROXY_PORT];

/// How long a reconcile result is trusted before the firewall is read again,
/// successful or not. Bounds how long a firewall reload can leave containers
/// without DNS, and how often a failing backend is retried.
pub const RESOLVER_ACCESS_RECHECK: Duration = Duration::from_secs(30);

/// Which Temps process owns a set of rules. `temps serve` (the control
/// plane's resolver on the app bridge) and `temps agent` (a node's resolver
/// on its overlay bridge) can both run natively on one host, each with its
/// own bridge; each deletes only rules carrying its own marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolverAccessOwner {
    ControlPlane,
    Node,
}

impl ResolverAccessOwner {
    /// Every owner, for recognising another owner's valid rules.
    pub const ALL: [Self; 2] = [Self::ControlPlane, Self::Node];

    /// The exact `--comment` value on this owner's rules.
    pub fn marker(self) -> &'static str {
        match self {
            Self::ControlPlane => "temps-resolver-access-v1-control-plane",
            Self::Node => "temps-resolver-access-v1-node",
        }
    }
}

/// The single path the resolver and the internal proxy must accept: traffic
/// from `subnet`, arriving on `bridge`, addressed to `gateway`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolverAccess {
    owner: ResolverAccessOwner,
    bridge: String,
    subnet: Ipv4Net,
    gateway: Ipv4Addr,
}

impl ResolverAccess {
    /// Validate the bridge description before it is turned into firewall
    /// arguments. The interface name comes from Docker and the gateway from
    /// IPAM; both are checked so a malformed value can never widen the rule.
    pub fn new(
        owner: ResolverAccessOwner,
        bridge: &str,
        subnet: Ipv4Net,
        gateway: Ipv4Addr,
    ) -> Result<Self, NetworkError> {
        let valid_name = !bridge.is_empty()
            && bridge.len() <= 15
            && bridge
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if !valid_name {
            return Err(NetworkError::InvalidConfig {
                reason: format!(
                    "bridge interface name '{bridge}' is not a valid Linux interface name"
                ),
            });
        }
        let subnet = subnet.trunc();
        if !subnet.contains(&gateway) {
            return Err(NetworkError::InvalidConfig {
                reason: format!(
                    "resolver gateway {gateway} is outside bridge '{bridge}' subnet {subnet}"
                ),
            });
        }
        Ok(Self {
            owner,
            bridge: bridge.to_string(),
            subnet,
            gateway,
        })
    }

    pub fn owner(&self) -> ResolverAccessOwner {
        self.owner
    }

    pub fn bridge(&self) -> &str {
        &self.bridge
    }

    pub fn subnet(&self) -> Ipv4Net {
        self.subnet
    }

    pub fn gateway(&self) -> Ipv4Addr {
        self.gateway
    }

    /// DNS over UDP first (what containers use almost always), then DNS
    /// over TCP, then the internal proxy.
    fn desired(&self) -> [AccessRule; 3] {
        [
            ("udp", DNS_PORT),
            ("tcp", DNS_PORT),
            ("tcp", INTERNAL_PROXY_PORT),
        ]
        .map(|(protocol, port)| AccessRule {
            input: self.bridge.clone(),
            source: self.subnet,
            destination: Ipv4Net::from(self.gateway),
            protocol: protocol.to_string(),
            port,
        })
    }

    /// The rules an operator must add by hand when iptables cannot open the
    /// path (nftables-only firewalls). Shown verbatim in diagnostics.
    pub fn manual_rule_hint(&self) -> String {
        format!(
            "allow UDP and TCP port {DNS_PORT}, and TCP port {INTERNAL_PROXY_PORT} (the internal \
             proxy), arriving on interface {} from {} to {}",
            self.bridge, self.subnet, self.gateway
        )
    }
}

/// One owned rule, in the semantic form iptables reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AccessRule {
    input: String,
    source: Ipv4Net,
    destination: Ipv4Net,
    protocol: String,
    port: u16,
}

impl AccessRule {
    fn args(&self, marker: &str) -> Vec<String> {
        let port = self.port.to_string();
        [
            "-i",
            &self.input,
            "-s",
            &self.source.to_string(),
            "-d",
            &self.destination.to_string(),
            "-p",
            &self.protocol,
            "-m",
            &self.protocol,
            "--dport",
            &port,
            "-m",
            "comment",
            "--comment",
            marker,
            "-j",
            "ACCEPT",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }
}

/// Split one `iptables -S` line the way `iptables-restore` reads it:
/// whitespace separates arguments, double quotes group them, and a backslash
/// escapes the next character. A comment containing spaces is therefore one
/// argument, so text inside it can never pass for a separate `--comment`.
/// `None` for an unterminated quote; such a line is never treated as ours.
pub(crate) fn tokenize(line: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quoted = false;
    let mut chars = line.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => {
                current.push(chars.next()?);
                in_token = true;
            }
            '"' => {
                quoted = !quoted;
                in_token = true;
            }
            character if character.is_ascii_whitespace() && !quoted => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            character => {
                current.push(character);
                in_token = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if in_token {
        tokens.push(current);
    }
    Some(tokens)
}

/// The rule's complete `--comment` values.
pub(crate) fn comments(tokens: &[String]) -> impl Iterator<Item = &str> {
    tokens
        .windows(2)
        .filter(|pair| pair[0] == "--comment")
        .map(|pair| pair[1].as_str())
}

/// Parse a rule carrying `marker`. Anything with a clause we did not write
/// (negation, another match, a different target) returns `None`, so it is
/// rewritten rather than trusted because it resembles the desired rule.
fn parse_rule(tokens: &[String], marker: &str) -> Option<AccessRule> {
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
            "-i" if input.is_none() => input = Some(value.to_string()),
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
    let port = dport?.parse::<u16>().ok()?;
    if !OPENED_PORTS.contains(&port) || jump != Some("ACCEPT") || comment != Some(marker) {
        return None;
    }
    Some(AccessRule {
        input: input?,
        source: source?,
        destination: destination?,
        protocol: protocol?.to_string(),
        port,
    })
}

/// Whether `tokens` (one `-A INPUT` line) is a valid resolver-access ACCEPT
/// rule of any owner, for the mesh rules' leading-block check
/// ([`crate::mesh_host_access::iptables`]).
pub(crate) fn is_resolver_accept(tokens: &[String]) -> bool {
    ResolverAccessOwner::ALL
        .iter()
        .any(|owner| parse_rule(tokens, owner.marker()).is_some())
}

/// What one backend's `INPUT` chain needs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Plan {
    Current,
    /// An empty chain with an ACCEPT policy drops nothing. Left untouched so
    /// probing an unused backend (typically `iptables-legacy` on an nftables
    /// host) never creates firewall state there; a firewall that later starts
    /// filtering is picked up on the next recheck.
    NotFiltering,
    /// An `iptables-restore --noflush` batch: delete every rule this owner
    /// wrote, then insert the desired rules at the top of the chain.
    Rewrite(String),
}

/// One `-A INPUT` line: as printed (for an exact `-D`), and split.
struct ListedRule<'a> {
    line: &'a str,
    tokens: Option<Vec<String>>,
}

impl ListedRule<'_> {
    fn has_comment(&self, predicate: impl Fn(&str) -> bool) -> bool {
        self.tokens
            .as_deref()
            .is_some_and(|tokens| comments(tokens).any(predicate))
    }
}

/// Decide from `iptables -S INPUT` output. The desired rules must sit in the
/// leading block of resolver-access rules (any owner's, so the control plane
/// and a node on one host do not keep displacing each other) and be the only
/// rules carrying this owner's marker. Anything after a rule another tool
/// inserted may already have been dropped by it.
fn plan(listing: &str, access: &ResolverAccess) -> Plan {
    let marker = access.owner.marker();
    let rules: Vec<ListedRule> = listing
        .lines()
        .filter(|line| line.starts_with("-A INPUT "))
        .map(|line| ListedRule {
            line,
            tokens: tokenize(line),
        })
        .collect();
    let accept_policy = listing.lines().any(|line| {
        line.split_ascii_whitespace()
            .eq(["-P", INPUT_CHAIN, "ACCEPT"])
    });
    if rules.is_empty() && accept_policy {
        return Plan::NotFiltering;
    }
    let owned: Vec<&ListedRule> = rules
        .iter()
        .filter(|rule| rule.has_comment(|comment| comment == marker))
        .collect();
    // The leading block ends at the first rule that is not a valid Temps
    // ACCEPT rule (a resolver rule of some owner, or a mesh-access rule,
    // which shares the top of the chain): a rule that merely carries a Temps
    // marker (edited to `-j DROP`, say) may block DNS, so nothing below it
    // counts.
    let leading: Vec<AccessRule> = rules
        .iter()
        .take_while(|rule| {
            rule.tokens.as_deref().is_some_and(|tokens| {
                is_resolver_accept(tokens)
                    || crate::mesh_host_access::iptables::is_mesh_accept(tokens)
            })
        })
        .filter_map(|rule| parse_rule(rule.tokens.as_deref()?, marker))
        .collect();
    let desired = access.desired();
    if owned.len() == desired.len() && desired.iter().all(|want| leading.contains(want)) {
        return Plan::Current;
    }

    let mut batch = String::from("*filter\n");
    for rule in owned {
        // Deleted by the exact text iptables printed, quoting included.
        batch.push_str("-D");
        batch.push_str(&rule.line[2..]);
        batch.push('\n');
    }
    // Inserted bottom-up so they end up in `desired` order, UDP DNS first.
    // An owner's older pair (DNS only) has fewer rules than `desired`, so it
    // is rewritten here: an upgrade opens the internal proxy on its first
    // pass, and a downgrade goes back to the pair the same way.
    for rule in desired.iter().rev() {
        batch.push_str(&format!(
            "-I {INPUT_CHAIN} 1 {}\n",
            rule.args(marker).join(" ")
        ));
    }
    batch.push_str("COMMIT\n");
    Plan::Rewrite(batch)
}

/// What a reconcile pass found on each iptables backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolverAccessReport {
    /// Backends whose rules were (re)written this pass.
    pub changed: Vec<&'static str>,
    /// Backends whose rules were already in place.
    pub current: Vec<&'static str>,
    /// Backends whose chain could not be read or written, with the reason.
    pub failed: Vec<(&'static str, String)>,
}

impl ResolverAccessReport {
    /// No iptables backend filters `INPUT` on this host (none installed, or
    /// only empty chains with an ACCEPT policy), so nothing was needed.
    pub fn no_iptables(&self) -> bool {
        self.changed.is_empty() && self.current.is_empty() && self.failed.is_empty()
    }
}

/// Keeps the resolver path open across reboots and firewall reloads. Repeated
/// calls on a fast reconcile loop read the firewall at most every
/// [`RESOLVER_ACCESS_RECHECK`] for unchanged access, whether the last attempt
/// succeeded or failed; a change of bridge, subnet or gateway is reconciled
/// immediately.
#[derive(Debug, Default)]
pub struct ResolverAccessGuard {
    last_attempt: Option<(ResolverAccess, Instant)>,
}

impl ResolverAccessGuard {
    pub const fn new() -> Self {
        Self { last_attempt: None }
    }

    /// Forget the last attempt so the next call reads the firewall again,
    /// e.g. after a probe from a container shows DNS is still unreachable.
    pub fn invalidate(&mut self) {
        self.last_attempt = None;
    }

    fn due(&self, access: &ResolverAccess, now: Instant) -> bool {
        !self.last_attempt.as_ref().is_some_and(|(attempted, at)| {
            attempted == access && now.saturating_duration_since(*at) < RESOLVER_ACCESS_RECHECK
        })
    }

    /// Reconcile `access`. Returns `None` when it was attempted recently and
    /// the firewall was not read.
    pub async fn ensure(&mut self, access: &ResolverAccess) -> Option<ResolverAccessReport> {
        if !self.due(access, Instant::now()) {
            return None;
        }
        let report = reconcile(access).await;
        self.last_attempt = Some((access.clone(), Instant::now()));
        Some(report)
    }
}

#[cfg(not(target_os = "linux"))]
async fn reconcile(_access: &ResolverAccess) -> ResolverAccessReport {
    ResolverAccessReport::default()
}

#[cfg(target_os = "linux")]
async fn reconcile(access: &ResolverAccess) -> ResolverAccessReport {
    use crate::linux::firewall::{classify_chain_probe, ChainProbe, IPTABLES_BACKENDS};
    use tokio::process::Command;

    let mut report = ResolverAccessReport::default();
    // Sequential on purpose: `iptables` is an alias of one of the others, so
    // the second listing sees what the first one wrote and is a no-op.
    for backend in IPTABLES_BACKENDS {
        let listing = match Command::new(backend)
            .args(["-w", "5", "-S", INPUT_CHAIN])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await
        {
            Ok(output) => match classify_chain_probe(
                output.status.code(),
                &String::from_utf8_lossy(&output.stderr),
            ) {
                ChainProbe::Present => String::from_utf8_lossy(&output.stdout).into_owned(),
                ChainProbe::Absent | ChainProbe::NoBinary => continue,
                ChainProbe::Failed(reason) => {
                    report.failed.push((backend, reason));
                    continue;
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                report
                    .failed
                    .push((backend, format!("spawn {backend}: {error}")));
                continue;
            }
        };
        match plan(&listing, access) {
            Plan::Current => report.current.push(backend),
            Plan::NotFiltering => {}
            Plan::Rewrite(batch) => match restore(backend, &batch).await {
                Ok(()) => report.changed.push(backend),
                Err(reason) => report.failed.push((backend, reason)),
            },
        }
    }
    report
}

/// Apply one batch atomically. `-w` without a value waits for the xtables
/// lock; the outer timeout bounds that wait.
#[cfg(target_os = "linux")]
pub(crate) async fn restore(backend: &'static str, batch: &str) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let binary = format!("{backend}-restore");
    let run = async {
        let mut child = tokio::process::Command::new(&binary)
            .args(["-w", "--noflush"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("spawn {binary}: {error}"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("{binary} did not expose stdin"))?;
        stdin
            .write_all(batch.as_bytes())
            .await
            .map_err(|error| format!("write rules to {binary}: {error}"))?;
        drop(stdin);
        let output = child
            .wait_with_output()
            .await
            .map_err(|error| format!("wait for {binary}: {error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{binary} exited with status {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    };
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap_or_else(|_| Err(format!("{binary} did not finish within 10 seconds")))
}

/// A UDP socket that lives in the network namespace of process `pid` -- a
/// container's init process -- so a query sent from it takes the same path
/// through the host firewall as one from the container itself. A probe from
/// the host would arrive on loopback and pass a firewall that drops every
/// container.
///
/// `setns` changes only the calling thread, and a socket stays in the
/// namespace it was created in, so the switch happens on a short-lived
/// thread that exits afterwards; no runtime thread ever changes namespace.
/// Needs `CAP_SYS_ADMIN`.
pub async fn udp_socket_in_process_netns(pid: u32) -> std::io::Result<std::net::UdpSocket> {
    #[cfg(target_os = "linux")]
    {
        tokio::task::spawn_blocking(move || {
            std::thread::Builder::new()
                .name("temps-netns-probe".into())
                .spawn(move || {
                    let namespace = std::fs::File::open(format!("/proc/{pid}/ns/net"))?;
                    nix::sched::setns(&namespace, nix::sched::CloneFlags::CLONE_NEWNET)
                        .map_err(std::io::Error::from)?;
                    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
                    socket.set_nonblocking(true)?;
                    Ok(socket)
                })?
                .join()
                .map_err(|_| {
                    std::io::Error::other(format!("netns probe thread for pid {pid} panicked"))
                })?
        })
        .await
        .map_err(|error| {
            std::io::Error::other(format!("netns probe task for pid {pid}: {error}"))
        })?
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("network namespaces are Linux-only (pid {pid})"),
        ))
    }
}

/// Open a TCP connection to `target` from the network namespace of process
/// `pid` (a container's init process) and close it again: whether a
/// container on that network can reach `target`, through the routes and the
/// host firewall its own traffic takes.
///
/// Like [`udp_socket_in_process_netns`], the namespace switch and the
/// blocking connect happen on a short-lived thread that exits afterwards.
/// Needs `CAP_SYS_ADMIN`. Off Linux, or without the capability, the probe
/// could not run, which says nothing about the target: that is
/// [`NetnsConnectError::Namespace`], while a connection that was tried and
/// did not open is [`NetnsConnectError::Connect`].
pub async fn tcp_connect_in_process_netns(
    pid: u32,
    target: std::net::SocketAddr,
    timeout: Duration,
) -> Result<(), NetnsConnectError> {
    #[cfg(target_os = "linux")]
    {
        tokio::task::spawn_blocking(move || {
            std::thread::Builder::new()
                .name("temps-netns-probe".into())
                .spawn(move || {
                    let namespace = std::fs::File::open(format!("/proc/{pid}/ns/net"))
                        .map_err(NetnsConnectError::Namespace)?;
                    nix::sched::setns(&namespace, nix::sched::CloneFlags::CLONE_NEWNET)
                        .map_err(|errno| NetnsConnectError::Namespace(errno.into()))?;
                    std::net::TcpStream::connect_timeout(&target, timeout)
                        .map(drop)
                        .map_err(|source| NetnsConnectError::Connect { target, source })
                })
                .map_err(NetnsConnectError::Namespace)?
                .join()
                .map_err(|_| {
                    NetnsConnectError::Namespace(std::io::Error::other(format!(
                        "netns probe thread for pid {pid} panicked"
                    )))
                })?
        })
        .await
        .map_err(|error| {
            NetnsConnectError::Namespace(std::io::Error::other(format!(
                "netns probe task for pid {pid}: {error}"
            )))
        })?
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, timeout);
        Err(NetnsConnectError::Namespace(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("network namespaces are Linux-only (pid {pid})"),
        )))
    }
}

/// Why a connection from another process's network namespace did not open.
#[derive(Debug, thiserror::Error)]
pub enum NetnsConnectError {
    /// The namespace could not be entered, so nothing was tried: this says
    /// nothing about the target.
    #[error("could not enter the network namespace: {0}")]
    Namespace(#[source] std::io::Error),
    /// The namespace was entered and the connection did not open.
    #[error("connection to {target} did not open: {source}")]
    Connect {
        target: std::net::SocketAddr,
        #[source]
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access() -> ResolverAccess {
        ResolverAccess::new(
            ResolverAccessOwner::ControlPlane,
            "br-0a1b2c3d4e5f",
            "172.18.0.0/16".parse().unwrap(),
            "172.18.0.1".parse().unwrap(),
        )
        .unwrap()
    }

    /// From its own namespace the probe either opens the connection or
    /// reports that it could not enter the namespace (no `CAP_SYS_ADMIN`,
    /// or not Linux). It never reports a listening port as unreachable.
    #[tokio::test]
    async fn a_listening_port_is_never_reported_as_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap();
        match tcp_connect_in_process_netns(std::process::id(), target, Duration::from_secs(2)).await
        {
            Ok(()) | Err(NetnsConnectError::Namespace(_)) => {}
            Err(error @ NetnsConnectError::Connect { .. }) => {
                panic!("a listening port was reported unreachable: {error}")
            }
        }
    }

    /// A closed port, when the namespace can be entered, is a failed
    /// connection and not a probe that could not run.
    #[tokio::test]
    async fn a_closed_port_is_a_failed_connection() {
        let target = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        match tcp_connect_in_process_netns(std::process::id(), target, Duration::from_secs(2)).await
        {
            Err(NetnsConnectError::Namespace(_)) => {}
            Err(error @ NetnsConnectError::Connect { .. }) => {
                assert!(
                    error
                        .to_string()
                        .starts_with(&format!("connection to {target} did not open: ")),
                    "{error}"
                );
            }
            Ok(()) => panic!("a closed port was reported reachable"),
        }
    }

    /// How `iptables -S INPUT` prints the control plane's pair.
    const OWNED_UDP: &str = "-A INPUT -s 172.18.0.0/16 -d 172.18.0.1/32 -i br-0a1b2c3d4e5f -p udp -m udp --dport 53 -m comment --comment temps-resolver-access-v1-control-plane -j ACCEPT";
    const OWNED_TCP: &str = "-A INPUT -s 172.18.0.0/16 -d 172.18.0.1/32 -i br-0a1b2c3d4e5f -p tcp -m tcp --dport 53 -m comment --comment temps-resolver-access-v1-control-plane -j ACCEPT";
    /// The control plane's internal proxy rule, as listed.
    const OWNED_PROXY: &str = "-A INPUT -s 172.18.0.0/16 -d 172.18.0.1/32 -i br-0a1b2c3d4e5f -p tcp -m tcp --dport 591 -m comment --comment temps-resolver-access-v1-control-plane -j ACCEPT";
    /// A node agent's rules on the same host, for its own bridge.
    const NODE_UDP: &str = "-A INPUT -s 172.20.5.0/24 -d 172.20.5.1/32 -i br-temps0 -p udp -m udp --dport 53 -m comment --comment temps-resolver-access-v1-node -j ACCEPT";
    const NODE_TCP: &str = "-A INPUT -s 172.20.5.0/24 -d 172.20.5.1/32 -i br-temps0 -p tcp -m tcp --dport 53 -m comment --comment temps-resolver-access-v1-node -j ACCEPT";
    const NODE_PROXY: &str = "-A INPUT -s 172.20.5.0/24 -d 172.20.5.1/32 -i br-temps0 -p tcp -m tcp --dport 591 -m comment --comment temps-resolver-access-v1-node -j ACCEPT";
    const UFW_HOOK: &str = "-A INPUT -j ufw-before-logging-input";

    fn listing(rules: &[&str]) -> String {
        let mut text = String::from("-P INPUT DROP\n");
        for rule in rules {
            text.push_str(rule);
            text.push('\n');
        }
        text
    }

    fn batch(plan: Plan) -> String {
        match plan {
            Plan::Rewrite(batch) => batch,
            Plan::Current | Plan::NotFiltering => panic!("expected a rewrite"),
        }
    }

    fn delete(rule: &str) -> String {
        rule.replacen("-A", "-D", 1)
    }

    #[test]
    fn a_default_drop_chain_without_our_rules_gets_all_three_inserted_first() {
        let batch = batch(plan(&listing(&[UFW_HOOK]), &access()));
        assert_eq!(
            batch,
            "*filter\n\
             -I INPUT 1 -i br-0a1b2c3d4e5f -s 172.18.0.0/16 -d 172.18.0.1/32 -p tcp -m tcp --dport 591 -m comment --comment temps-resolver-access-v1-control-plane -j ACCEPT\n\
             -I INPUT 1 -i br-0a1b2c3d4e5f -s 172.18.0.0/16 -d 172.18.0.1/32 -p tcp -m tcp --dport 53 -m comment --comment temps-resolver-access-v1-control-plane -j ACCEPT\n\
             -I INPUT 1 -i br-0a1b2c3d4e5f -s 172.18.0.0/16 -d 172.18.0.1/32 -p udp -m udp --dport 53 -m comment --comment temps-resolver-access-v1-control-plane -j ACCEPT\n\
             COMMIT\n"
        );
    }

    /// The proxy rule is exactly as narrow as the DNS ones: TCP to the
    /// internal proxy's own port, from the bridge's subnet, arriving on the
    /// bridge, addressed to its gateway. Never port 80, never the whole
    /// interface.
    #[test]
    fn the_internal_proxy_rule_opens_tcp_591_to_the_gateway_only() {
        let node = ResolverAccess::new(
            ResolverAccessOwner::Node,
            "br-temps0",
            "172.20.5.0/24".parse().unwrap(),
            "172.20.5.1".parse().unwrap(),
        )
        .unwrap();
        let batch = batch(plan(&listing(&[UFW_HOOK]), &node));
        let proxy: Vec<&str> = batch
            .lines()
            .filter(|line| line.contains("--dport 591"))
            .collect();
        assert_eq!(
            proxy,
            ["-I INPUT 1 -i br-temps0 -s 172.20.5.0/24 -d 172.20.5.1/32 -p tcp -m tcp --dport 591 -m comment --comment temps-resolver-access-v1-node -j ACCEPT"]
        );
        assert_eq!(INTERNAL_PROXY_PORT, 591);
        // What it inserts is what it recognises as current afterwards.
        assert_eq!(
            plan(&listing(&[NODE_UDP, NODE_TCP, NODE_PROXY, UFW_HOOK]), &node),
            Plan::Current
        );
        assert!(node.manual_rule_hint().contains("TCP port 591"));
    }

    #[test]
    fn the_rules_at_the_top_are_current() {
        assert_eq!(
            plan(
                &listing(&[OWNED_UDP, OWNED_TCP, OWNED_PROXY, UFW_HOOK]),
                &access()
            ),
            Plan::Current
        );
    }

    /// A host an older version set up has only the DNS pair: the upgrade
    /// rewrites it to the three rules in one batch.
    #[test]
    fn an_older_dns_only_pair_gains_the_internal_proxy_rule() {
        let batch = batch(plan(&listing(&[OWNED_UDP, OWNED_TCP, UFW_HOOK]), &access()));
        assert!(batch.contains(&delete(OWNED_UDP)), "{batch}");
        assert!(batch.contains(&delete(OWNED_TCP)), "{batch}");
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 3);
        assert!(batch.contains("--dport 591"), "{batch}");
    }

    #[test]
    fn a_rule_for_another_port_is_not_ours_to_trust() {
        let other_port = OWNED_PROXY.replace("--dport 591", "--dport 22");
        let batch = batch(plan(
            &listing(&[OWNED_UDP, OWNED_TCP, &other_port]),
            &access(),
        ));
        // Not parsed as one of ours, so the leading block ends before it and
        // the rules are inserted again; the foreign-looking rule is deleted
        // only because it carries our marker.
        assert!(batch.contains(&delete(&other_port)), "{batch}");
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 3);
    }

    #[test]
    fn quoted_comments_from_iptables_nft_are_recognised() {
        let marker = ResolverAccessOwner::ControlPlane.marker();
        let quoted = |rule: &str| rule.replace(marker, &format!("\"{marker}\""));
        assert_eq!(
            plan(
                &listing(&[&quoted(OWNED_UDP), &quoted(OWNED_TCP), &quoted(OWNED_PROXY)]),
                &access()
            ),
            Plan::Current
        );
    }

    #[test]
    fn rules_pushed_below_another_tools_hook_are_moved_back_up() {
        let batch = batch(plan(
            &listing(&[UFW_HOOK, OWNED_UDP, OWNED_TCP, OWNED_PROXY]),
            &access(),
        ));
        assert!(batch.contains(&delete(OWNED_UDP)));
        assert!(batch.contains(&delete(OWNED_TCP)));
        assert!(batch.contains(&delete(OWNED_PROXY)));
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 3);
    }

    #[test]
    fn a_recreated_bridge_replaces_this_owners_rules_for_the_old_one() {
        let stale = OWNED_UDP.replace("br-0a1b2c3d4e5f", "br-ffffffffffff");
        let batch = batch(plan(
            &listing(&[&stale, OWNED_UDP, OWNED_TCP, OWNED_PROXY]),
            &access(),
        ));
        assert!(batch.contains(&delete(&stale)));
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 3);
    }

    #[test]
    fn another_owners_rules_are_never_deleted() {
        // The node's rules first, ours after them: all sit in the leading
        // block of resolver-access rules, so neither owner rewrites.
        assert_eq!(
            plan(
                &listing(&[
                    NODE_UDP,
                    NODE_TCP,
                    NODE_PROXY,
                    OWNED_UDP,
                    OWNED_TCP,
                    OWNED_PROXY,
                    UFW_HOOK
                ]),
                &access()
            ),
            Plan::Current
        );
        // A node that has not upgraded yet (DNS pair only) still leads the
        // block without displacing ours.
        assert_eq!(
            plan(
                &listing(&[NODE_UDP, NODE_TCP, OWNED_UDP, OWNED_TCP, OWNED_PROXY]),
                &access()
            ),
            Plan::Current
        );
        // Ours missing: only ours is inserted; the node's rules are left alone.
        let batch = batch(plan(
            &listing(&[NODE_UDP, NODE_TCP, NODE_PROXY, UFW_HOOK]),
            &access(),
        ));
        assert!(!batch.contains("-D"), "{batch}");
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 3);
    }

    /// The mesh-access rules (`crate::mesh_host_access`) share the top of
    /// `INPUT`: inserted above ours, they do not push ours out of the
    /// leading block, so the two never keep displacing each other.
    #[test]
    fn mesh_access_rules_ahead_are_part_of_the_leading_block() {
        let mesh = "-A INPUT -s 10.201.0.0/16 -d 10.201.0.5/32 -i temps-wg0 -p udp -m udp --dport 4789 -m comment --comment temps-mesh-access-v1 -j ACCEPT";
        assert_eq!(
            plan(
                &listing(&[mesh, OWNED_UDP, OWNED_TCP, OWNED_PROXY, UFW_HOOK]),
                &access()
            ),
            Plan::Current
        );
    }

    #[test]
    fn a_marked_rule_that_does_not_accept_ends_the_leading_block() {
        // Another owner's marker on a DROP sits above our rules: they are no
        // longer ahead of everything that can drop, so they are reinserted.
        let blocking = NODE_UDP.replace("-j ACCEPT", "-j DROP");
        let batch = batch(plan(
            &listing(&[&blocking, OWNED_UDP, OWNED_TCP, OWNED_PROXY]),
            &access(),
        ));
        assert!(batch.contains(&delete(OWNED_UDP)), "{batch}");
        assert_eq!(batch.matches("-I INPUT 1 ").count(), 3);
        // The other owner's rule is still not ours to delete.
        assert!(!batch.contains(&delete(&blocking)), "{batch}");
    }

    #[test]
    fn an_owned_rule_someone_widened_is_rewritten_not_trusted() {
        let widened = OWNED_PROXY.replace("-d 172.18.0.1/32 ", "");
        let batch = batch(plan(&listing(&[OWNED_UDP, OWNED_TCP, &widened]), &access()));
        assert!(batch.contains(&delete(&widened)));
    }

    #[test]
    fn other_tools_rules_are_never_deleted() {
        let foreign = "-A INPUT -i br-0a1b2c3d4e5f -p udp -m udp --dport 53 -j ACCEPT";
        // Our marker inside a longer comment is not our marker.
        let embedded = "-A INPUT -p udp -m udp --dport 53 -m comment --comment \"audit --comment temps-resolver-access-v1-control-plane note\" -j ACCEPT";
        let batch = batch(plan(&listing(&[foreign, embedded]), &access()));
        assert!(!batch.contains("-D"), "{batch}");
    }

    #[test]
    fn tokenize_keeps_quoted_comments_whole() {
        assert_eq!(
            tokenize(r#"-A INPUT -m comment --comment "a \"b\" c" -j ACCEPT"#).unwrap(),
            [
                "-A",
                "INPUT",
                "-m",
                "comment",
                "--comment",
                "a \"b\" c",
                "-j",
                "ACCEPT"
            ]
        );
        assert_eq!(tokenize(r#"-A INPUT --comment "open"#), None);
    }

    #[test]
    fn an_unused_backend_is_left_untouched() {
        assert_eq!(plan("-P INPUT ACCEPT\n", &access()), Plan::NotFiltering);
        // A drop policy, or any rule at all, means the chain may filter.
        assert!(matches!(
            plan("-P INPUT DROP\n", &access()),
            Plan::Rewrite(_)
        ));
        assert!(matches!(
            plan(&format!("-P INPUT ACCEPT\n{UFW_HOOK}\n"), &access()),
            Plan::Rewrite(_)
        ));
    }

    #[test]
    fn owners_have_distinct_markers_under_one_prefix() {
        let control_plane = ResolverAccessOwner::ControlPlane.marker();
        let node = ResolverAccessOwner::Node.marker();
        assert_ne!(control_plane, node);
        assert!(control_plane.starts_with(RESOLVER_ACCESS_COMMENT_PREFIX));
        assert!(node.starts_with(RESOLVER_ACCESS_COMMENT_PREFIX));
    }

    #[test]
    fn attempts_are_throttled_whether_or_not_they_succeeded() {
        let now = Instant::now();
        let mut guard = ResolverAccessGuard::new();
        assert!(guard.due(&access(), now));
        guard.last_attempt = Some((access(), now));
        assert!(!guard.due(&access(), now + Duration::from_secs(5)));
        assert!(guard.due(&access(), now + RESOLVER_ACCESS_RECHECK));
        // A different bridge is reconciled at once.
        let other = ResolverAccess::new(
            ResolverAccessOwner::ControlPlane,
            "br-ffffffffffff",
            "172.18.0.0/16".parse().unwrap(),
            "172.18.0.1".parse().unwrap(),
        )
        .unwrap();
        assert!(guard.due(&other, now));
        guard.invalidate();
        assert!(guard.due(&access(), now));
    }

    #[test]
    fn invalid_bridge_names_and_foreign_gateways_are_refused() {
        let owner = ResolverAccessOwner::ControlPlane;
        let subnet: Ipv4Net = "172.18.0.0/16".parse().unwrap();
        let gateway: Ipv4Addr = "172.18.0.1".parse().unwrap();
        for name in ["", "br x", "br-0a1b2c3d4e5f00", "-j ACCEPT", "br+"] {
            assert!(
                ResolverAccess::new(owner, name, subnet, gateway).is_err(),
                "{name:?}"
            );
        }
        assert!(
            ResolverAccess::new(owner, "docker0", subnet, "10.0.0.1".parse().unwrap()).is_err()
        );
        // A host-bits subnet from IPAM is normalised, not rejected.
        let access =
            ResolverAccess::new(owner, "docker0", "172.18.0.1/16".parse().unwrap(), gateway)
                .unwrap();
        assert_eq!(access.subnet().to_string(), "172.18.0.0/16");
    }

    #[test]
    fn a_report_with_nothing_found_means_no_iptables() {
        assert!(ResolverAccessReport::default().no_iptables());
        let report = ResolverAccessReport {
            failed: vec![("iptables", "locked".into())],
            ..Default::default()
        };
        assert!(!report.no_iptables());
    }
}
