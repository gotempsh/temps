// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The host-level gate for public TCP and UDP ports (ADR-143 D0).
//!
//! A public port sends traffic straight to a container: the proxy's TLS,
//! sign-in, IP rules and rate limits never see it. Whether a machine may do
//! that is decided by someone with a shell on it, through
//! `TEMPS_PUBLIC_PORTS_ENABLED`, read once at startup by every process that
//! creates containers (`temps serve` and `temps agent`). It is a variable and
//! not a column so that no account or token can turn it on.
//!
//! Everything finer, the ports a server gives out and who claimed them, is in
//! the database. A worker reports its own answer in its heartbeat, for the
//! control plane to show; the worker enforces it itself.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

/// The variable that lets this host publish claimed ports.
pub const PUBLIC_PORTS_ENV: &str = "TEMPS_PUBLIC_PORTS_ENABLED";

/// Key under a node's agent-reported `capacity` JSON that carries its
/// [`PublicPortsHost`].
pub const NODE_CAPACITY_KEY: &str = "public_ports";

/// The ephemeral range assumed for a host that does not report its own: the
/// Linux default, widened to the top for the systems that go that far.
pub const DEFAULT_EPHEMERAL_RANGE: (u16, u16) = (32768, 65535);

/// How long a container that holds a public port gets to save and exit when
/// nothing sets its stop timeout. Longer than the platform's default, because
/// a game server writes its world first. One that exits sooner is replaced
/// sooner.
pub const STOP_TIMEOUT_WITH_PORT_SECONDS: i32 = 60;

/// A boolean read from an environment variable. Empty counts as `false`,
/// which is what `VAR=` and Compose's `${VAR:-}` produce for "not set".
/// Anything that is not clearly a boolean is an error, so that a typo cannot
/// silently turn a safety setting on or off.
pub fn parse_bool_setting(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "no" | "off" | "n" | "f" => Ok(false),
        "1" | "true" | "yes" | "on" | "y" | "t" => Ok(true),
        _ => Err(format!(
            "'{raw}' is not a boolean; use true or false (also accepted: 1, 0, yes, no, on, off)"
        )),
    }
}

/// `TEMPS_PUBLIC_PORTS_ENABLED` holds something that is not a boolean. The
/// process must not start: guessing either way would be wrong.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{PUBLIC_PORTS_ENV}: {reason}")]
pub struct InvalidPublicPortsSetting {
    pub reason: String,
}

/// What one host says about publishing ports: its answer to the gate, and the
/// two facts about its network that the control plane needs to hand out a
/// port there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicPortsHost {
    /// Whether this host publishes claimed ports.
    pub enabled: bool,
    /// The IPv4 address of the interface that holds the default route, where
    /// ports are published unless the pool names another. `None` when the
    /// host has none, or runs in a container and sees only that container's.
    #[serde(default)]
    pub address: Option<Ipv4Addr>,
    /// First and last port the host hands to outgoing connections and to
    /// containers that ask for any port. A claimed port in it could be taken
    /// while its own container is stopped.
    #[serde(default = "default_ephemeral")]
    pub ephemeral: (u16, u16),
    /// Whether this host's own policy file denies public ports (ADR-135).
    /// Only for this process's own checks: a worker reports its whole policy
    /// separately.
    #[serde(skip)]
    pub denied_by_host_policy: bool,
}

fn default_ephemeral() -> (u16, u16) {
    DEFAULT_EPHEMERAL_RANGE
}

impl Default for PublicPortsHost {
    fn default() -> Self {
        Self {
            enabled: false,
            address: None,
            ephemeral: DEFAULT_EPHEMERAL_RANGE,
            denied_by_host_policy: false,
        }
    }
}

/// This host was asked to publish a port to the internet and does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PublicPortsRefused {
    #[error(
        "this server publishes no public ports: {PUBLIC_PORTS_ENV} is not set to true for its \
         Temps process"
    )]
    Off,
    #[error("this server publishes no public ports: its host policy file denies `public_ports`")]
    DeniedByHostPolicy,
}

impl PublicPortsHost {
    /// What a worker's heartbeat `capacity` says, or `None` from an agent
    /// that predates the feature.
    pub fn from_capacity(capacity: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(capacity.get(NODE_CAPACITY_KEY)?.clone()).ok()
    }

    /// Adds this host's answer to a heartbeat's `capacity`.
    pub fn write_to(&self, capacity: &mut serde_json::Value) {
        if let (Some(fields), Ok(host)) = (capacity.as_object_mut(), serde_json::to_value(self)) {
            fields.insert(NODE_CAPACITY_KEY.to_string(), host);
        }
    }

    /// This host's answer to `raw`, the variable's value.
    fn detect(
        raw: Option<&str>,
        denied_by_host_policy: bool,
    ) -> Result<Self, InvalidPublicPortsSetting> {
        let enabled = parse_bool_setting(raw.unwrap_or_default())
            .map_err(|reason| InvalidPublicPortsSetting { reason })?;
        Ok(Self {
            enabled,
            address: default_route_address(),
            ephemeral: ephemeral_range(),
            denied_by_host_policy,
        })
    }

    /// Asked where a container is created, whatever the control plane
    /// decided: a worker answers for itself.
    pub fn allow_publishing(&self) -> Result<(), PublicPortsRefused> {
        if self.denied_by_host_policy {
            Err(PublicPortsRefused::DeniedByHostPolicy)
        } else if !self.enabled {
            Err(PublicPortsRefused::Off)
        } else {
            Ok(())
        }
    }

    /// The one startup line that says whether this host opens ports. Logged
    /// either way: "off" is the answer an operator with a refused claim needs.
    pub fn log_startup(&self, process: &str) {
        match self.allow_publishing() {
            Ok(()) => tracing::info!(
                process,
                env = PUBLIC_PORTS_ENV,
                address = ?self.address,
                "Public TCP and UDP ports: on. Containers on this host may publish the ports \
                 their projects claimed, outside the Temps proxy"
            ),
            // The variable can be set and the host policy still deny it.
            Err(reason) => tracing::info!(
                process,
                env = PUBLIC_PORTS_ENV,
                %reason,
                "Public TCP and UDP ports: off. No container on this host gets a new public port"
            ),
        }
    }
}

static PROCESS: OnceLock<PublicPortsHost> = OnceLock::new();

/// Read the variable and freeze the answer for the life of the process. Call
/// once at startup, and stop if it fails.
#[allow(
    clippy::disallowed_methods,
    reason = "documented host-level operator policy: TEMPS_PUBLIC_PORTS_ENABLED (docs/reference/environment-variables.md, ADR-143)"
)]
pub fn init_process(
    denied_by_host_policy: bool,
) -> Result<&'static PublicPortsHost, InvalidPublicPortsSetting> {
    let host = PublicPortsHost::detect(
        std::env::var(PUBLIC_PORTS_ENV).ok().as_deref(),
        denied_by_host_policy,
    )?;
    Ok(PROCESS.get_or_init(|| host))
}

/// This process's answer. Off until [`init_process`] has run, so a process
/// that never reads the variable publishes nothing.
pub fn process_host() -> PublicPortsHost {
    PROCESS.get().cloned().unwrap_or_default()
}

/// The source address the kernel picks for the default IPv4 route. Connecting
/// a UDP socket sends nothing; it only resolves the route. In a container the
/// answer is the container's own address, where nobody outside can connect.
fn default_route_address() -> Option<Ipv4Addr> {
    if std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
    {
        return None;
    }
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

fn ephemeral_range() -> (u16, u16) {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|raw| parse_ephemeral_range(&raw))
        .unwrap_or(DEFAULT_EPHEMERAL_RANGE)
}

fn parse_ephemeral_range(raw: &str) -> Option<(u16, u16)> {
    let mut ports = raw.split_whitespace().map(str::parse::<u16>);
    match (ports.next(), ports.next(), ports.next()) {
        (Some(Ok(first)), Some(Ok(last)), None) if first <= last => Some((first, last)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_and_empty_are_off() {
        for raw in [None, Some(""), Some("  "), Some("false"), Some("0")] {
            assert!(
                !PublicPortsHost::detect(raw, false).unwrap().enabled,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_boolean_turns_it_on_and_anything_else_is_an_error() {
        for raw in ["true", "TRUE", " 1 ", "yes", "on"] {
            assert!(
                PublicPortsHost::detect(Some(raw), false).unwrap().enabled,
                "{raw}"
            );
        }
        let error = PublicPortsHost::detect(Some("enabled"), false).unwrap_err();
        assert!(error.to_string().contains(PUBLIC_PORTS_ENV), "{error}");
        assert!(error.to_string().contains("'enabled'"), "{error}");
    }

    #[test]
    fn publishing_needs_the_variable_and_no_denial() {
        assert_eq!(
            PublicPortsHost::default().allow_publishing(),
            Err(PublicPortsRefused::Off),
            "a process that never read the variable"
        );
        let allow = |raw, denied| {
            PublicPortsHost::detect(Some(raw), denied)
                .unwrap()
                .allow_publishing()
        };
        assert_eq!(allow("true", false), Ok(()));
        assert_eq!(allow("false", false), Err(PublicPortsRefused::Off));
        assert_eq!(
            allow("true", true),
            Err(PublicPortsRefused::DeniedByHostPolicy)
        );
    }

    #[test]
    fn a_heartbeat_round_trips_and_an_older_agent_reports_nothing() {
        let host = PublicPortsHost {
            enabled: true,
            address: Some(Ipv4Addr::new(203, 0, 113, 7)),
            ephemeral: (40000, 50000),
            ..Default::default()
        };
        let mut capacity = serde_json::json!({ "cpu": 4 });
        host.write_to(&mut capacity);
        assert_eq!(PublicPortsHost::from_capacity(&capacity), Some(host));
        assert_eq!(
            PublicPortsHost::from_capacity(&serde_json::json!({ "cpu": 4 })),
            None
        );
        // Unreadable is unknown, never "on".
        assert_eq!(
            PublicPortsHost::from_capacity(&serde_json::json!({ "public_ports": "yes" })),
            None
        );
    }

    #[test]
    fn the_kernels_range_is_parsed_or_ignored() {
        assert_eq!(
            parse_ephemeral_range("32768\t60999\n"),
            Some((32768, 60999))
        );
        assert_eq!(parse_ephemeral_range("60999 32768"), None);
        assert_eq!(parse_ephemeral_range("32768"), None);
        assert_eq!(parse_ephemeral_range("a b"), None);
    }
}
