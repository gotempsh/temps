// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Passive outlier detection: what a request learns about its replica when
//! it connects, fed back into replica selection so a replica that refuses or
//! times out connections leaves rotation before the active health probe
//! notices it.
//!
//! Both hooks run once per new upstream connection, touch only the
//! replica's atomics and allocate nothing unless a replica is ejected.

use pingora::{Error, ErrorSource, ErrorType};
use temps_routes::replica_policy::{ConnectFailureKind, ConnectFailureOutcome, InFlightGuard};
use tracing::warn;

/// What a failed connect says about the replica. TLS and socket-setup
/// errors are left out: they say nothing about whether the replica is up.
fn connect_failure_kind(error: &Error) -> Option<ConnectFailureKind> {
    match error.etype() {
        ErrorType::ConnectRefused => Some(ConnectFailureKind::Refused),
        ErrorType::ConnectTimedout | ErrorType::ConnectNoRoute => {
            Some(ConnectFailureKind::Unreachable)
        }
        _ => None,
    }
}

/// Whether an error on an established connection means the replica's host
/// stopped answering: the kernel gave up on unacknowledged data or on
/// keep-alive probes (`ETIMEDOUT`, see `upstream_tcp_keepalive`), or the
/// host or its network became unreachable. Only an error on the upstream
/// side counts: the client's connection timing out says nothing about the
/// replica. A slow application is not one either: the proxy's own read
/// timeout is `ReadTimedout`, and a closed or reset connection is a live
/// host answering.
pub(super) fn is_dead_peer(error: &Error) -> bool {
    if error.esource() != &ErrorSource::Upstream
        || !matches!(error.etype(), ErrorType::ReadError | ErrorType::WriteError)
    {
        return false;
    }
    let mut cause: Option<&(dyn std::error::Error + 'static)> = error
        .cause
        .as_deref()
        .map(|c| c as &(dyn std::error::Error + 'static));
    while let Some(current) = cause {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable
            );
        }
        cause = current.source();
    }
    false
}

fn record(
    replica: &InFlightGuard,
    peer_address: &impl std::fmt::Display,
    error: &Error,
    kind: ConnectFailureKind,
) -> ConnectFailureOutcome {
    let outcome = replica.state().record_connect_failure(kind);
    if let ConnectFailureOutcome::Ejected(backoff) = outcome {
        warn!(
            upstream = %peer_address,
            ejected_for_ms = u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX),
            error = ?error.etype(),
            kind = ?kind,
            "Replica taken out of rotation after failed connects; it gets one request again when the ejection runs out"
        );
    }
    outcome
}

/// Called from `fail_to_connect` with the replica the request was given.
pub(super) fn record_connect_failure(
    replica: Option<&InFlightGuard>,
    peer_address: &impl std::fmt::Display,
    error: &Error,
) -> Option<ConnectFailureOutcome> {
    let replica = replica?;
    let kind = connect_failure_kind(error)?;
    Some(record(replica, peer_address, error, kind))
}

/// Called from `error_while_proxy`: a connection that was made (often a
/// pooled one, reused after its replica's node died) failed in a way only a
/// dead host produces. Counted like an unreachable connect, so the replica
/// leaves rotation instead of every request reusing a connection to it.
pub(super) fn record_dead_peer(
    replica: Option<&InFlightGuard>,
    peer_address: &impl std::fmt::Display,
    error: &Error,
) -> Option<ConnectFailureOutcome> {
    let replica = replica?;
    if !is_dead_peer(error) {
        return None;
    }
    Some(record(
        replica,
        peer_address,
        error,
        ConnectFailureKind::Unreachable,
    ))
}

/// Called from `connected_to_upstream`. A reused pooled connection proves
/// nothing about the replica accepting new ones, so only a new one counts.
pub(super) fn record_connect_success(replica: Option<&InFlightGuard>, reused: bool) {
    if let (Some(replica), false) = (replica, reused) {
        replica.state().record_connect_success();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use temps_routes::replica_policy::{ReplicaState, OUTLIER_CONSECUTIVE_CONNECT_FAILURES};

    fn refused() -> Box<Error> {
        Error::new(ErrorType::ConnectRefused)
    }

    #[test]
    fn refused_connects_take_the_replica_out_of_rotation() {
        let state = Arc::new(ReplicaState::default());
        let mut last = None;
        for _ in 0..OUTLIER_CONSECUTIVE_CONNECT_FAILURES {
            let guard = InFlightGuard::acquire(state.clone());
            last = record_connect_failure(Some(&guard), &"10.0.0.2:3000", &refused());
        }
        assert!(matches!(last, Some(ConnectFailureOutcome::Ejected(_))));
        assert!(state.out_of_rotation());
    }

    #[test]
    fn tls_errors_do_not_count() {
        let state = Arc::new(ReplicaState::default());
        let guard = InFlightGuard::acquire(state.clone());
        for _ in 0..OUTLIER_CONSECUTIVE_CONNECT_FAILURES * 2 {
            assert_eq!(
                record_connect_failure(
                    Some(&guard),
                    &"10.0.0.2:3000",
                    &Error::new(ErrorType::TLSHandshakeFailure)
                ),
                None
            );
        }
        assert!(!state.out_of_rotation());
    }

    /// A node that died answers nothing: one timed-out or unroutable connect
    /// takes its replica out of rotation, where a refused one takes three.
    #[test]
    fn one_timed_out_or_unroutable_connect_ejects() {
        for etype in [ErrorType::ConnectTimedout, ErrorType::ConnectNoRoute] {
            let state = Arc::new(ReplicaState::default());
            let guard = InFlightGuard::acquire(state.clone());
            let outcome =
                record_connect_failure(Some(&guard), &"10.0.0.2:3000", &Error::new(etype.clone()));
            assert!(
                matches!(outcome, Some(ConnectFailureOutcome::Ejected(_))),
                "{etype:?}"
            );
            assert!(state.out_of_rotation(), "{etype:?}");
        }
        let state = Arc::new(ReplicaState::default());
        let guard = InFlightGuard::acquire(state.clone());
        record_connect_failure(Some(&guard), &"10.0.0.2:3000", &refused());
        assert!(!state.out_of_rotation(), "one refusal is not enough");
    }

    fn io_error(etype: ErrorType, kind: std::io::ErrorKind) -> Box<Error> {
        Error::because(etype, "upstream", std::io::Error::from(kind)).into_up()
    }

    /// A client whose connection times out during a large response is a
    /// downstream error with the same kind: its replica stays in rotation.
    #[test]
    fn a_client_timing_out_does_not_eject_the_replica() {
        let state = Arc::new(ReplicaState::default());
        let guard = InFlightGuard::acquire(state.clone());
        let client_timeout = Error::because(
            ErrorType::WriteError,
            "downstream",
            std::io::Error::from(std::io::ErrorKind::TimedOut),
        )
        .into_down();
        assert_eq!(
            record_dead_peer(Some(&guard), &"10.0.0.2:3000", &client_timeout),
            None
        );
        assert!(!state.out_of_rotation());
    }

    /// A pooled connection reused after its replica's node died: the kernel
    /// gives up on the unacknowledged request (`TCP_USER_TIMEOUT`) and the
    /// replica leaves rotation. A slow application, a closed connection and
    /// the proxy's own read timeout do not count.
    #[test]
    fn only_a_dead_host_on_an_established_connection_ejects() {
        let state = Arc::new(ReplicaState::default());
        let guard = InFlightGuard::acquire(state.clone());
        for error in [
            Error::new(ErrorType::ReadTimedout),
            Error::new(ErrorType::ConnectionClosed),
            io_error(ErrorType::ReadError, std::io::ErrorKind::ConnectionReset),
            io_error(ErrorType::WriteError, std::io::ErrorKind::BrokenPipe),
            io_error(ErrorType::H1Error, std::io::ErrorKind::TimedOut),
        ] {
            assert_eq!(
                record_dead_peer(Some(&guard), &"10.0.0.2:3000", &error),
                None,
                "{error}"
            );
        }
        assert!(!state.out_of_rotation());
        let outcome = record_dead_peer(
            Some(&guard),
            &"10.0.0.2:3000",
            &io_error(ErrorType::ReadError, std::io::ErrorKind::TimedOut),
        );
        assert!(matches!(outcome, Some(ConnectFailureOutcome::Ejected(_))));
        assert!(state.out_of_rotation());

        let state = Arc::new(ReplicaState::default());
        let guard = InFlightGuard::acquire(state.clone());
        record_dead_peer(
            Some(&guard),
            &"10.0.0.2:3000",
            &io_error(ErrorType::WriteError, std::io::ErrorKind::HostUnreachable),
        );
        assert!(state.out_of_rotation());
        assert_eq!(
            record_dead_peer(
                None,
                &"10.0.0.2:3000",
                &io_error(ErrorType::ReadError, std::io::ErrorKind::TimedOut)
            ),
            None
        );
    }

    #[test]
    fn only_a_new_connection_clears_the_failures() {
        let state = Arc::new(ReplicaState::default());
        let guard = InFlightGuard::acquire(state.clone());
        for _ in 1..OUTLIER_CONSECUTIVE_CONNECT_FAILURES {
            record_connect_failure(Some(&guard), &"10.0.0.2:3000", &refused());
        }
        record_connect_success(Some(&guard), true);
        record_connect_failure(Some(&guard), &"10.0.0.2:3000", &refused());
        assert!(state.out_of_rotation(), "a reused connection reset nothing");

        record_connect_success(Some(&guard), false);
        assert!(!state.out_of_rotation());
    }

    #[test]
    fn a_request_without_a_replica_records_nothing() {
        assert_eq!(
            record_connect_failure(None, &"10.0.0.2:3000", &refused()),
            None
        );
        record_connect_success(None, false);
    }
}
