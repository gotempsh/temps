// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared host-port selection helpers for Docker-backed services.
//!
//! Picking a free host port for a container is inherently racy: we can check
//! that a port is bindable *now*, but Docker only binds it later when the
//! container starts. Between those two moments a concurrent allocator can grab
//! the same port, producing `Bind for 0.0.0.0:<port> failed: port is already
//! allocated`. We saw this in CI when several `temps-providers` Docker tests
//! created Postgres containers in parallel and all landed on 5433.
//!
//! Two mitigations live here:
//!
//! 1. [`find_available_port`] advances a process-wide counter on every call so
//!    that two near-simultaneous allocations start scanning from *different*
//!    offsets, making them pick different ports even when both observe the
//!    base port as free.
//! 2. [`find_available_port_async`] additionally consults Docker's
//!    currently-published ports, so a leftover/leaked container holding a port
//!    is skipped even though the OS reports the port as bindable.

use bollard::query_parameters::ListContainersOptions;
use bollard::Docker;
use std::collections::HashSet;
use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, Ordering};

/// Width of the window scanned starting from a base port.
const SCAN_WINDOW: u16 = 1000;

/// Advances on every allocation so concurrent callers diverge instead of all
/// starting from the same base port. Wraps within `SCAN_WINDOW`.
///
/// Starts at a per-process offset, not 0: a counter only separates callers
/// within one process, and separate processes allocating at once (nextest runs
/// every test in its own process; two `temps` binaries on one host) would
/// otherwise all start at offset 0 and probe the same ports first.
static NEXT_OFFSET: std::sync::LazyLock<AtomicU16> =
    std::sync::LazyLock::new(|| AtomicU16::new(process_start_offset()));

/// Spreads this process's first scan position across `SCAN_WINDOW`, from the
/// pid and the start time (pids alone are often sequential in CI).
fn process_start_offset() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    let mixed = std::process::id().wrapping_mul(2_654_435_761) ^ nanos;
    (mixed % u32::from(SCAN_WINDOW)) as u16
}

/// Returns `true` if the OS will let us bind the port right now. This does not
/// reserve the port — see the module docs for why that matters.
///
/// Both the wildcard address and loopback are probed, because these containers
/// publish to `127.0.0.1` (see `utils::local_port_binding`) and a successful
/// `0.0.0.0` bind is not evidence that `127.0.0.1` is free. `TcpListener::bind`
/// sets `SO_REUSEADDR` on Unix, so binding the wildcard address can succeed
/// while another process already holds the same port on loopback — an SSH
/// tunnel forwarding it, for example. Checking only `0.0.0.0` therefore hands
/// back a port Docker then fails to bind when the container starts:
/// `ports are not available: exposing port TCP 127.0.0.1:<port>`.
pub fn is_port_available(port: u16) -> bool {
    // Probe one address at a time and release each listener before the next:
    // holding the wildcard binding open while testing loopback would collide
    // with ourselves and report every port as taken.
    for addr in ["0.0.0.0", "127.0.0.1"] {
        match TcpListener::bind((addr, port)) {
            Ok(listener) => drop(listener),
            Err(_) => return false,
        }
    }
    true
}

/// Find an OS-bindable host port at or after `start_port`.
///
/// Each call begins its scan at a different offset (via [`NEXT_OFFSET`]) so two
/// concurrent allocations are unlikely to return the same port even though both
/// see `start_port` as free.
pub fn find_available_port(start_port: u16) -> Option<u16> {
    let offset = NEXT_OFFSET.fetch_add(1, Ordering::Relaxed) % SCAN_WINDOW;
    (0..SCAN_WINDOW)
        .map(|i| start_port.wrapping_add((offset + i) % SCAN_WINDOW))
        .find(|&port| port >= start_port && is_port_available(port))
}

/// Check both OS bindability and that no running Docker container has already
/// published `port`.
pub async fn is_port_available_async(docker: &Docker, port: u16) -> bool {
    if !is_port_available(port) {
        return false;
    }
    !docker_published_ports(docker).await.contains(&port)
}

/// Docker-aware port finder: skips ports already published by any container in
/// addition to the OS bindability and divergence checks of
/// [`find_available_port`]. Falls back to the OS-only scan if Docker can't be
/// queried.
pub async fn find_available_port_async(docker: &Docker, start_port: u16) -> Option<u16> {
    let docker_ports = docker_published_ports(docker).await;
    let offset = NEXT_OFFSET.fetch_add(1, Ordering::Relaxed) % SCAN_WINDOW;
    (0..SCAN_WINDOW)
        .map(|i| start_port.wrapping_add((offset + i) % SCAN_WINDOW))
        .find(|&port| {
            port >= start_port && !docker_ports.contains(&port) && is_port_available(port)
        })
}

/// Returns true if a Docker container create/start error indicates the
/// requested host port lost the race described in the module docs — i.e. the
/// port was bindable when we checked but Docker's own bind failed because
/// another allocator grabbed it first. Safe to retry with a fresh port when
/// this returns true; any other error should propagate as-is.
pub fn is_port_conflict_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("port is already allocated")
        || message.contains("address already in use")
        || message.contains("port is already in use")
        || message.contains("ports are not available")
        || message.contains("failed to bind host port")
        || message.contains("only one usage of each socket address")
}

/// Collect every host port currently published by a Docker container. Returns
/// an empty set (treat all ports as free) if Docker can't be listed, so callers
/// degrade to the OS-only check instead of failing.
async fn docker_published_ports(docker: &Docker) -> HashSet<u16> {
    let containers = match docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            ..Default::default()
        }))
        .await
    {
        Ok(c) => c,
        Err(_) => return HashSet::new(),
    };

    let mut ports = HashSet::new();
    for container in containers {
        if let Some(port_mappings) = container.ports {
            for mapping in port_mappings {
                if let Some(public_port) = mapping.public_port {
                    ports.insert(public_port);
                }
            }
        }
    }
    ports
}

/// Drift between the host ports a managed container is bound to and the ones
/// its service is now configured with (#2454).
///
/// `desired` pairs each container port key (`"6379/tcp"`) with the host port
/// the service's stored parameters now say, so an engine passes every port it
/// publishes (an S3 engine has an API port and a console port). An entry whose
/// desired value is empty is skipped: a configuration that does not name a
/// port is not a request to move one.
///
/// Only a binding this function can read with certainty counts as drift: the
/// key is present and carries a non-empty host port that differs. A missing
/// key, an empty binding list or an unreadable `HostConfig` leaves the
/// container alone -- an unknown state must never trigger a recreate, exactly
/// as [`crate::env_overrides::container_drift`] does for a container it
/// cannot inspect.
///
/// Only port *numbers* appear in the reason; they are not secret, and the
/// operator needs both to understand why the container is being replaced.
pub fn host_port_drift(
    host_config: Option<&bollard::models::HostConfig>,
    desired: &[(&str, &str)],
) -> Option<String> {
    let bindings = host_config?.port_bindings.as_ref()?;
    let mut reasons = Vec::new();
    for (container_port, wanted) in desired {
        if wanted.is_empty() {
            continue;
        }
        let Some(actual) = bindings
            .get(*container_port)
            .and_then(|binding| binding.as_ref())
            .and_then(|binding| binding.first())
            .and_then(|binding| binding.host_port.as_deref())
            .filter(|port| !port.is_empty())
        else {
            continue;
        };
        if actual != *wanted {
            reasons.push(format!(
                "host port for {container_port} is {actual}, not {wanted}"
            ));
        }
    }
    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    }
}

/// Whether a container publishes every port in `desired` on the host port asked
/// for, so it needs no replacement to answer there. An entry whose desired value
/// is empty is skipped; when all are, nothing was asked for and this is `false`.
/// Unlike the absence of [`host_port_drift`], this is also `false` for a binding
/// that cannot be read.
pub fn publishes_host_ports(
    host_config: Option<&bollard::models::HostConfig>,
    desired: &[(&str, &str)],
) -> bool {
    let bindings = host_config.and_then(|config| config.port_bindings.as_ref());
    let mut asked = desired
        .iter()
        .filter(|(_, wanted)| !wanted.is_empty())
        .peekable();
    asked.peek().is_some()
        && asked.all(|(container_port, wanted)| {
            bindings
                .and_then(|bindings| bindings.get(*container_port))
                .and_then(|binding| binding.as_ref())
                .and_then(|binding| binding.first())
                .and_then(|binding| binding.host_port.as_deref())
                == Some(*wanted)
        })
}

/// Inspect `container_name` and report its [`host_port_drift`] against
/// `desired`. `None` when the container cannot be inspected: an unknown state
/// must not trigger a recreate.
pub async fn container_host_port_drift(
    docker: &Docker,
    container_name: &str,
    desired: &[(&str, &str)],
) -> Option<String> {
    let info = match docker
        .inspect_container(
            container_name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        Ok(info) => info,
        Err(error) => {
            tracing::warn!(
                "Could not inspect container {} for host port drift, keeping it as is: {}",
                container_name,
                error
            );
            return None;
        }
    };
    host_port_drift(info.host_config.as_ref(), desired)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_available_port_returns_at_or_after_base() {
        let port = find_available_port(28000).expect("a port should be free");
        assert!(port >= 28000, "port {} must be >= base 28000", port);
        assert!(is_port_available(port), "returned port must be bindable");
    }

    /// A port held on loopback only — an SSH tunnel forwarding it, say — must
    /// read as unavailable. Probing just `0.0.0.0` misses this, because
    /// `TcpListener::bind` sets `SO_REUSEADDR` on Unix and the wildcard bind
    /// succeeds anyway; the finder then returns a port Docker cannot publish
    /// to `127.0.0.1`, and container creation dies at start with
    /// `ports are not available`.
    #[test]
    fn loopback_only_listener_makes_a_port_unavailable() {
        let held = TcpListener::bind(("127.0.0.1", 0)).expect("bind an ephemeral loopback port");
        let port = held.local_addr().expect("local addr").port();

        assert!(
            !is_port_available(port),
            "port {port} is held on 127.0.0.1, which is exactly where containers publish"
        );
    }

    /// The loopback probe must not reject ports that are genuinely free —
    /// otherwise the fix above would starve every allocation.
    #[test]
    fn a_free_port_is_still_reported_available() {
        let port = {
            let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
            probe.local_addr().expect("local addr").port()
            // listener dropped here, so the port is free again
        };

        assert!(
            is_port_available(port),
            "port {port} was released and should be usable"
        );
    }

    /// The reported bug (#2454): a managed service whose stored `port` was
    /// edited keeps a container bound to the old host port, and nothing
    /// noticed. The drift is what makes the engines recreate it.
    #[test]
    fn an_edited_port_reads_as_drift() {
        let host_config = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding("6379/tcp", "6460")),
            ..Default::default()
        };

        let drift = host_port_drift(Some(&host_config), &[("6379/tcp", "6390")])
            .expect("the container is bound to 6460 while the service now says 6390");

        assert!(drift.contains("6379/tcp"), "{drift}");
        assert!(drift.contains("6460") && drift.contains("6390"), "{drift}");
    }

    /// Only a binding read as the port asked for counts as published: no
    /// binding, an unpublished port and an empty request do not.
    #[test]
    fn a_port_counts_as_published_only_when_its_binding_says_so() {
        let host_config = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding("6379/tcp", "6460")),
            ..Default::default()
        };
        let published =
            |desired: &[(&str, &str)]| publishes_host_ports(Some(&host_config), desired);

        assert!(published(&[("6379/tcp", "6460")]));
        assert!(published(&[("6379/tcp", "6460"), ("9001/tcp", "")]));
        assert!(!published(&[("6379/tcp", "6390")]));
        assert!(!published(&[("6379/tcp", "6460"), ("9001/tcp", "9101")]));
        assert!(!published(&[("6379/tcp", "")]));
    }

    /// The port that is already applied is not drift: an unchanged service
    /// must not have its container replaced on every initialization.
    #[test]
    fn the_applied_port_is_not_drift() {
        let host_config = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding("6379/tcp", "6460")),
            ..Default::default()
        };

        assert_eq!(
            host_port_drift(Some(&host_config), &[("6379/tcp", "6460")]),
            None
        );
    }

    /// An engine with more than one published port (an S3 engine's API and
    /// console ports) reports every port that moved, and only those.
    #[test]
    fn every_moved_port_is_reported_and_only_those() {
        let mut bindings = crate::utils::local_port_binding("9000/tcp", "9000");
        bindings.extend(crate::utils::local_port_binding("9001/tcp", "9001"));
        let host_config = bollard::models::HostConfig {
            port_bindings: Some(bindings),
            ..Default::default()
        };

        let drift = host_port_drift(
            Some(&host_config),
            &[("9000/tcp", "9000"), ("9001/tcp", "9101")],
        )
        .expect("the console port moved");

        assert!(
            drift.contains("9001/tcp") && drift.contains("9101"),
            "{drift}"
        );
        assert!(
            !drift.contains("9000/tcp"),
            "the API port did not move: {drift}"
        );
    }

    /// A state the inspect cannot report is never drift: replacing a
    /// container on a guess would cost an unnecessary restart, and for a
    /// container Temps cannot read, possibly its data.
    #[test]
    fn an_unreadable_binding_is_never_drift() {
        assert_eq!(host_port_drift(None, &[("6379/tcp", "6390")]), None);
        assert!(!publishes_host_ports(None, &[("6379/tcp", "6390")]));
        assert_eq!(
            host_port_drift(
                Some(&bollard::models::HostConfig::default()),
                &[("6379/tcp", "6390")]
            ),
            None,
            "no PortBindings at all"
        );
        let unpublished = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding("5432/tcp", "5432")),
            ..Default::default()
        };
        assert_eq!(
            host_port_drift(Some(&unpublished), &[("6379/tcp", "6390")]),
            None,
            "the port key this engine publishes is absent"
        );
        let empty = bollard::models::HostConfig {
            port_bindings: Some(std::collections::HashMap::from([(
                "6379/tcp".to_string(),
                Some(vec![bollard::models::PortBinding {
                    host_ip: Some("127.0.0.1".to_string()),
                    host_port: Some(String::new()),
                }]),
            )])),
            ..Default::default()
        };
        assert_eq!(
            host_port_drift(Some(&empty), &[("6379/tcp", "6390")]),
            None,
            "an empty host port says nothing about where the container is bound"
        );
    }

    /// A configuration that does not name a port is not a request to move
    /// one: a service whose optional console port was never stored keeps its
    /// container.
    #[test]
    fn an_unset_desired_port_is_not_drift() {
        let host_config = bollard::models::HostConfig {
            port_bindings: Some(crate::utils::local_port_binding("9001/tcp", "9001")),
            ..Default::default()
        };

        assert_eq!(
            host_port_drift(Some(&host_config), &[("9001/tcp", "")]),
            None
        );
    }

    #[test]
    fn test_concurrent_allocations_diverge() {
        // Two back-to-back allocations from the same base should not collide,
        // because the offset counter advances between them.
        let a = find_available_port(28100).expect("first port");
        let b = find_available_port(28100).expect("second port");
        assert_ne!(
            a, b,
            "consecutive allocations must not return the same port"
        );
    }

    #[test]
    fn recognizes_docker_port_conflict_variants() {
        for message in [
            "Ports are not available: exposing port TCP 127.0.0.1:27017",
            "failed to bind host port for 127.0.0.1:27017: port is already in use",
            "Only one usage of each socket address is normally permitted",
        ] {
            assert!(
                is_port_conflict_error(message),
                "Docker port conflict was not recognized: {message}"
            );
        }
    }
}
