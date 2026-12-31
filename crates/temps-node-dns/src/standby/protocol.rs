// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The line protocol between an agent and its standby resolver: one JSON
//! object per line over a Unix socket only this user can open.
//!
//! ```text
//! standby -> agent   {"type":"hello","protocol":1,"build":"...","pid":42,"serving":false}
//! agent   -> standby {"type":"arm","config":{...},"policy":{...}}
//! standby -> agent   {"type":"armed"}
//! agent   -> standby {"type":"exit"}
//! ```
//!
//! An `arm` means "my resolver answers; stand by with this". It is sent
//! again whenever the configuration or the policy changes.

use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use temps_workload_netpol::dns::DnsPolicyWire;

use crate::config::ResolverConfig;

/// Bumped when a message changes shape. An agent replaces a standby that
/// speaks another version (or comes from another build) anyway.
pub const PROTOCOL_VERSION: u32 = 1;

/// Longest line either side reads. A policy naming thousands of restricted
/// workloads stays far below it; anything longer is a broken peer.
pub(crate) const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// What the standby needs to answer in the agent's place: the agent
/// resolver's listen addresses, zone snapshot directory and upstreams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyConfig {
    pub listen_addrs: Vec<SocketAddr>,
    pub snapshot_dir: PathBuf,
    pub upstream_resolvers: Vec<SocketAddr>,
    /// Those of `upstream_resolvers` that Temps added itself.
    #[serde(default)]
    pub added_public_resolvers: Vec<SocketAddr>,
    /// The agent's private server setting, which the standby has no control
    /// plane to hear from. The link fills in the current value and arms the
    /// standby again when it changes.
    #[serde(default)]
    pub private_server: bool,
}

impl StandbyConfig {
    /// The standby's view of the resolver `config` starts.
    pub fn from_resolver(config: &ResolverConfig) -> Self {
        Self {
            listen_addrs: config.listen_addrs.clone(),
            snapshot_dir: config.snapshot_dir.clone(),
            upstream_resolvers: config.upstream_resolvers.clone(),
            added_public_resolvers: config.added_public_resolvers.clone(),
            private_server: temps_core::outbound::is_private_server(),
        }
    }

    /// The resolver the standby runs: the agent's addresses, snapshot and
    /// upstreams, fed from the snapshot alone. It never syncs with the
    /// control plane, so it holds no node credentials.
    pub(crate) fn resolver_config(&self) -> ResolverConfig {
        let gateway = self
            .listen_addrs
            .first()
            .map_or(std::net::IpAddr::from([127, 0, 0, 1]), SocketAddr::ip);
        let mut config = ResolverConfig::new_local_feed(0, gateway, self.snapshot_dir.clone());
        config.listen_addrs = self.listen_addrs.clone();
        config.upstream_resolvers = self.upstream_resolvers.clone();
        config.added_public_resolvers = self.added_public_resolvers.clone();
        config.standby = true;
        config.share_address = true;
        config
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum AgentMessage {
    /// The agent's resolver answers: stand by with this configuration and
    /// policy, and stop answering if the standby was. Without a policy, keep
    /// the one the standby holds (open if it holds none): the agent has none
    /// to send yet (its enforcer has not run), and the one held is what the
    /// previous agent enforced.
    Arm {
        config: StandbyConfig,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<DnsPolicyWire>,
    },
    /// Stop answering and exit.
    Exit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum StandbyMessage {
    /// Sent once to every agent that connects.
    Hello {
        protocol: u32,
        build: String,
        pid: u32,
        serving: bool,
    },
    /// The last `arm` is held and the standby does not answer.
    Armed,
}

impl StandbyMessage {
    /// The message's `type`, for errors.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Armed => "armed",
        }
    }
}

/// Which build of Temps this process runs: the version and the identity of
/// the executable file, so two nightlies with the same version still differ.
/// An upgrade replaces the file, so a standby started before it reports the
/// old file and the restarted agent replaces it.
///
/// Read once, the first time it is asked (the standby and the agent's link
/// ask as they start) and kept: outside Linux the file is found by its path,
/// which names the replacement after an upgrade, so reading it again would
/// make an old standby claim the new build.
pub fn build_identity() -> String {
    static IDENTITY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            format!(
                "{}+{}",
                env!("CARGO_PKG_VERSION"),
                executable_identity().unwrap_or_else(|| "unknown".to_string())
            )
        })
        .clone()
}

#[cfg(target_os = "linux")]
fn executable_identity() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    // The file this process was started from, even after it was replaced.
    let metadata = std::fs::metadata("/proc/self/exe").ok()?;
    Some(format!("{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn executable_identity() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    Some(format!(
        "{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.mtime()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_tagged_json_lines() {
        let hello = StandbyMessage::Hello {
            protocol: PROTOCOL_VERSION,
            build: "1.0.0+1:2".into(),
            pid: 7,
            serving: true,
        };
        let line = serde_json::to_string(&hello).unwrap();
        assert!(line.starts_with("{\"type\":\"hello\""), "{line}");
        assert!(!line.contains('\n'));
        assert_eq!(
            serde_json::from_str::<StandbyMessage>(&line).unwrap(),
            hello
        );
        assert_eq!(
            serde_json::from_str::<AgentMessage>("{\"type\":\"exit\"}").unwrap(),
            AgentMessage::Exit
        );
    }

    #[test]
    fn the_standby_resolver_never_syncs_and_keeps_the_agents_addresses() {
        let agent = ResolverConfig::new(
            3,
            "node-token".into(),
            "https://control-plane.example".into(),
            "10.0.9.1".parse().unwrap(),
            PathBuf::from("/var/lib/temps/dns"),
        )
        .with_upstream_resolvers(vec!["192.0.2.53:53".parse().unwrap()]);
        let standby = StandbyConfig::from_resolver(&agent);
        let config = standby.resolver_config();
        assert!(config.disable_sync, "the standby holds no node credentials");
        assert!(config.node_token.is_empty());
        assert!(config.control_plane_url.is_empty());
        assert_eq!(config.listen_addrs, agent.listen_addrs);
        assert_eq!(config.upstream_resolvers, agent.upstream_resolvers);
        assert_eq!(config.snapshot_path(), agent.snapshot_path());
        // The token never reaches the wire.
        let wire = serde_json::to_string(&standby).unwrap();
        assert!(!wire.contains("node-token"));
    }

    #[test]
    fn this_build_has_an_identity() {
        let identity = build_identity();
        assert!(identity.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(!identity.ends_with("+unknown"), "{identity}");
    }
}
