// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Wire protocol between a self-hosted Temps instance and an optional managed
//! backend.
//!
//! This crate is deliberately public and dependency-light. An operator running
//! a self-hosted instance must be able to read exactly what their instance
//! would send before deciding to connect anything.
//!
//! # Design constraints
//!
//! A released binary cannot be recalled, and instances are never force-upgraded.
//! Old versions will be talking to the backend for years. Two rules follow:
//!
//! 1. **Negotiate, never assume.** Every connection opens with [`Hello`],
//!    which carries the protocol version and a capability set. Neither side
//!    may use a capability the other did not advertise.
//! 2. **Additive changes only.** New fields are optional with defaults; new
//!    message kinds are ignored by peers that do not know them. Removing or
//!    repurposing a field requires a new [`PROTOCOL_VERSION`].
//!
//! # Boundaries
//!
//! This channel is a *control* plane: config, heartbeat, health, enrollment.
//! It never carries end-user application traffic, and the managed backend is
//! never in the request path of a deployed app. If the backend is unreachable,
//! the instance continues on its cached configuration.

#![forbid(unsafe_code)]

pub mod console_proxy;
pub mod messages;

pub use console_proxy::{
    ConsoleDataFrame, ConsoleFrameError, ConsoleFrameKind, ConsoleOidcConfig, ConsoleOidcRevoke,
    ConsoleRefusalReason, ConsoleResponseHead, ConsoleStreamCancel, ConsoleStreamEnd,
    ConsoleStreamEndReason, ConsoleStreamOpen, ConsoleStreamRefused, ConsoleWindowUpdate,
    CONSOLE_DATA_FRAME_HEADER_LEN, CONSOLE_DATA_FRAME_VERSION, CONSOLE_MAX_CONCURRENT_STREAMS,
    CONSOLE_MAX_FRAME_BYTES, CONSOLE_MAX_HEADER_BYTES, CONSOLE_STREAM_IDLE_TIMEOUT,
    CONSOLE_STREAM_WINDOW_BYTES,
};
pub use messages::{
    truncate_status_text, BackupCompression, BackupEngine, BackupFormat,
    BackupLifecycleEventAccepted, BackupLifecycleEventRequest, BackupLifecycleStage,
    BackupManifest, BackupManifestObjects, ConsoleLogout, ConsoleLogoutAck, ConsoleLogoutRejected,
    EnrollRequest, EnrollResponse, Envelope, Heartbeat, HeartbeatAck, HostedDefaults,
    HostedDefaultsRequest, IngestAck, ManagedAiAnalysisRequest, ManagedAiAnalysisResponse,
    ManagedAiCapability, ManagedAiChatRequest, ManagedAiChatResponse, ManagedAiCitation,
    ManagedAiEvidence, ManagedAiTask, ManagedBackupCapability, ManagedBackupScopedCredentials,
    ManagedBackupScopedCredentialsRequest, ManagedNotificationAccepted, ManagedNotificationRequest,
    ManagedNotificationSeverity, NativeSnapshot, NativeSnapshotIdentity,
    NativeSnapshotObjectDeclaration, NativeSnapshotObjectKind, NativeSnapshotRequest, SpanRecord,
    StatusAvailableUpdate, StatusReport, StatusRequest, StatusResourceSummary, StatusSelfUpdate,
    StatusSelfUpdateAttempt, StatusSelfUpdateAttemptOutcome, StatusSelfUpdateBlocker,
    StatusSelfUpdatePhase, StatusSelfUpdateRestartMode, StatusSupervisorKind, TelemetryBatch,
    WalGObjectCompleted, WalGObjectDeclaration, WalGObjectKind, WalGObjectTarget,
    WalGObjectTargetRequest, WalGSnapshot, WalGSnapshotCompleted, WalGSnapshotRequest,
    BACKUP_MANIFEST_VERSION, CONSOLE_LOGOUT_ACK_KIND, CONSOLE_LOGOUT_KIND,
    CONSOLE_LOGOUT_REJECTED_KIND, MANIFEST_DECLARATION_THRESHOLD, MAX_BACKUP_MANIFEST_BYTES,
    MAX_CONSOLE_LOGOUT_REJECTION_CHARS, MAX_STATUS_TEXT_CHARS,
};

use serde::{Deserialize, Serialize};

/// Bumped only for a breaking change. Additive changes must not bump it.
pub const PROTOCOL_VERSION: u16 = 1;

/// A capability one side is willing to use. Absent = unsupported; the peer
/// must fall back rather than error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Capability {
    /// Instance may ship telemetry to the managed backend for longer retention
    /// than local storage provides. Local storage is unaffected either way.
    TelemetryShipping,
    /// Instance accepts managed DNS records and certificate material for a
    /// subdomain issued by the backend.
    ManagedSubdomain,
    /// Instance may submit an operator-approved, locally redacted manifest for
    /// credit-backed managed inference. Source telemetry never moves implicitly.
    ManagedAiInference,
    /// Instance may *read* previously mirrored telemetry back out of the
    /// managed backend to serve console queries (ADR-040).
    ///
    /// Strictly narrower than [`Capability::TelemetryShipping`] and negotiated
    /// separately: shipping is a write the instance chooses to make, reading is
    /// a query surface the backend chooses to expose. A backend that accepts
    /// telemetry but cannot serve it back declines this one, and the instance
    /// then reports "not supported" rather than "unavailable" — a distinction
    /// an operator debugging alone needs, because only one of those two is
    /// worth retrying.
    TelemetryQuery,
    /// Instance reports its own status (version, uptime, resource counts, and
    /// self-update state) on the management channel, and will honor a
    /// [`crate::messages::StatusRequest`] nudge to send one sooner (ADR-039).
    ///
    /// Strictly advisory in both directions: every field the instance sends
    /// is a fact it already knows about itself, and every message the backend
    /// may send back is a request to report sooner, never a directive telling
    /// the instance what to do. See [`crate::messages::StatusReport`]'s own
    /// doc comment for why that boundary is load-bearing, not incidental.
    InstanceStatusReporting,
    /// Instance opens a second, dedicated outbound connection
    /// (`{backend}/v1/console-proxy`) and dispatches the HTTP/WebSocket frames
    /// defined in [`crate::console_proxy`] against its own admin router, so an
    /// operator can open this instance's console from the managed backend
    /// without exposing any inbound port (ADR-045).
    ///
    /// Negotiated independently of every other capability, on its own
    /// connection, for the same head-of-line-blocking reason heartbeat itself
    /// is split out: an old backend or an old instance on either end simply
    /// never opens the connection, exactly like [`Capability::TelemetryQuery`].
    ConsoleProxy,
    /// Instance verifies and applies a [`crate::messages::ConsoleLogout`]
    /// pushed on the management channel: an OpenID Connect Back-Channel
    /// Logout token, signed by the backend's identity provider, that ends one
    /// user's sessions issued through the backend-managed console provider
    /// (ADR-094).
    ///
    /// Advertised by the instance only. The backend sends the frame only to
    /// an instance that advertised it, so a peer that predates it never
    /// receives one. The instance trusts the token's signature, never the
    /// channel it arrived on.
    ConsoleSessionLogout,
    /// Instance asks the backend that hosts it which address it is served
    /// under, and applies the answer to settings its operator has not chosen
    /// (ADR-124). See [`crate::messages::HostedDefaults`].
    HostedDefaults,
    /// A capability introduced by a newer peer. Older agents retain the
    /// connection and simply decline to negotiate the unknown feature.
    #[serde(other)]
    Unknown,
}

/// First frame on every connection, sent by both sides.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u16,
    /// Human-readable build identifier, for support and skew diagnostics.
    pub agent_version: String,
    /// What this side is willing to do. The effective set is the intersection.
    pub capabilities: Vec<Capability>,
}

impl Hello {
    /// Capabilities usable on this connection: the intersection of both sides.
    ///
    /// Returns an error only for an incompatible major protocol version --
    /// a capability the peer lacks is a normal, non-fatal outcome.
    pub fn negotiate(&self, peer: &Hello) -> Result<Vec<Capability>, ProtocolError> {
        if peer.protocol_version != PROTOCOL_VERSION {
            return Err(ProtocolError::VersionMismatch {
                ours: PROTOCOL_VERSION,
                theirs: peer.protocol_version,
            });
        }
        Ok(self
            .capabilities
            .iter()
            .copied()
            .filter(|capability| *capability != Capability::Unknown)
            .filter(|c| peer.capabilities.contains(c))
            .collect())
    }
}

/// Why a managed feature is unavailable, so the instance can say something
/// specific instead of failing silently or showing a generic error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unavailable {
    /// No account is connected. The instance should offer to connect one.
    NotEnrolled,
    /// Enrolled, but the plan does not include this capability.
    NotEntitled { required_plan: String },
    /// Included, but the period allowance is exhausted.
    QuotaExhausted {
        used_bytes: u64,
        limit_bytes: u64,
        resets_at: chrono::DateTime<chrono::Utc>,
    },
    /// Backend reachable but degraded. The instance keeps buffering locally.
    Degraded {
        retry_after_secs: u32,
        detail: String,
    },
    /// A reason introduced by a newer peer. The feature remains unavailable,
    /// but version skew must not make the entire response unreadable.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("protocol version mismatch: ours {ours}, peer {theirs}")]
    VersionMismatch { ours: u16, theirs: u16 },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(caps: &[Capability]) -> Hello {
        Hello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "test".into(),
            capabilities: caps.to_vec(),
        }
    }

    #[test]
    fn negotiate_yields_the_intersection() {
        let ours = hello(&[
            Capability::TelemetryShipping,
            Capability::ManagedAiInference,
        ]);
        let theirs = hello(&[Capability::TelemetryShipping, Capability::ManagedSubdomain]);
        assert_eq!(
            ours.negotiate(&theirs).unwrap(),
            vec![Capability::TelemetryShipping]
        );
    }

    #[test]
    fn a_capability_the_peer_lacks_is_not_an_error() {
        let ours = hello(&[Capability::TelemetryShipping]);
        let theirs = hello(&[]);
        assert!(ours.negotiate(&theirs).unwrap().is_empty());
    }

    #[test]
    fn version_mismatch_is_fatal() {
        let ours = hello(&[]);
        let mut theirs = hello(&[]);
        theirs.protocol_version = PROTOCOL_VERSION + 1;
        assert!(matches!(
            ours.negotiate(&theirs),
            Err(ProtocolError::VersionMismatch { .. })
        ));
    }

    #[test]
    fn unknown_capabilities_are_tolerated_but_never_negotiated() {
        let peer: Hello = serde_json::from_str(
            r#"{"protocol_version":1,"agent_version":"future","capabilities":["telemetry_shipping","future_export"]}"#,
        )
        .unwrap();
        assert_eq!(
            peer.capabilities,
            vec![Capability::TelemetryShipping, Capability::Unknown]
        );
        assert_eq!(
            hello(&[Capability::TelemetryShipping, Capability::Unknown])
                .negotiate(&peer)
                .unwrap(),
            vec![Capability::TelemetryShipping]
        );
    }

    #[test]
    fn console_proxy_is_negotiated_like_any_other_capability_and_unknown_capabilities_still_tolerated(
    ) {
        // ADR-045: an old backend that has never heard of console proxying
        // must not stop the instance from negotiating everything else it
        // shares, and a peer sending a capability newer than both must still
        // parse rather than fail the whole `Hello`.
        let peer: Hello = serde_json::from_str(
            r#"{"protocol_version":1,"agent_version":"future","capabilities":["console_proxy","telemetry_shipping","future_export"]}"#,
        )
        .unwrap();
        assert_eq!(
            peer.capabilities,
            vec![
                Capability::ConsoleProxy,
                Capability::TelemetryShipping,
                Capability::Unknown
            ]
        );

        let ours = hello(&[Capability::ConsoleProxy, Capability::TelemetryShipping]);
        assert_eq!(
            ours.negotiate(&peer).unwrap(),
            vec![Capability::ConsoleProxy, Capability::TelemetryShipping]
        );

        let old_backend = hello(&[Capability::TelemetryShipping]);
        assert_eq!(
            ours.negotiate(&old_backend).unwrap(),
            vec![Capability::TelemetryShipping]
        );
    }

    #[test]
    fn console_proxy_survives_a_serde_round_trip_as_snake_case() {
        // The wire name is part of the contract with the backend; a rename
        // would silently read as `Unknown` on the peer.
        assert_eq!(
            serde_json::to_string(&Capability::ConsoleProxy).expect("capability must serialize"),
            r#""console_proxy""#
        );
        assert_eq!(
            serde_json::from_str::<Capability>(r#""console_proxy""#)
                .expect("capability must parse"),
            Capability::ConsoleProxy
        );
    }

    #[test]
    fn telemetry_query_is_negotiated_independently_of_shipping() {
        // ADR-040: an instance that ships telemetry to a backend which cannot
        // serve it back must end up with shipping enabled and reading absent,
        // not with reading assumed from shipping.
        let ours = hello(&[Capability::TelemetryShipping, Capability::TelemetryQuery]);
        let write_only_backend = hello(&[Capability::TelemetryShipping]);
        assert_eq!(
            ours.negotiate(&write_only_backend)
                .expect("capability absence is never fatal"),
            vec![Capability::TelemetryShipping]
        );
    }

    #[test]
    fn telemetry_query_survives_a_serde_round_trip_as_snake_case() {
        // The wire name is part of the contract with the backend; a rename
        // would silently read as `Unknown` on the peer.
        assert_eq!(
            serde_json::to_string(&Capability::TelemetryQuery).expect("capability must serialize"),
            r#""telemetry_query""#
        );
        assert_eq!(
            serde_json::from_str::<Capability>(r#""telemetry_query""#)
                .expect("capability must parse"),
            Capability::TelemetryQuery
        );
    }

    #[test]
    fn instance_status_reporting_is_negotiated_like_any_other_capability() {
        // ADR-039: a backend that doesn't yet know this capability must not
        // stop the instance from negotiating everything else it shares.
        let ours = hello(&[
            Capability::TelemetryShipping,
            Capability::InstanceStatusReporting,
        ]);
        let old_backend = hello(&[Capability::TelemetryShipping]);
        assert_eq!(
            ours.negotiate(&old_backend).unwrap(),
            vec![Capability::TelemetryShipping]
        );

        let new_backend = hello(&[
            Capability::TelemetryShipping,
            Capability::InstanceStatusReporting,
        ]);
        assert_eq!(
            ours.negotiate(&new_backend).unwrap(),
            vec![
                Capability::TelemetryShipping,
                Capability::InstanceStatusReporting
            ]
        );
    }

    #[test]
    fn instance_status_reporting_survives_a_serde_round_trip_as_snake_case() {
        // The wire name is part of the contract with the backend; a rename
        // would silently read as `Unknown` on the peer.
        assert_eq!(
            serde_json::to_string(&Capability::InstanceStatusReporting)
                .expect("capability must serialize"),
            r#""instance_status_reporting""#
        );
        assert_eq!(
            serde_json::from_str::<Capability>(r#""instance_status_reporting""#)
                .expect("capability must parse"),
            Capability::InstanceStatusReporting
        );
    }

    #[test]
    fn console_session_logout_is_spelled_as_the_backend_reads_it() {
        // The backend matches this wire name in the raw `Hello`, so a rename
        // would silently stop every console logout push.
        assert_eq!(
            serde_json::to_string(&Capability::ConsoleSessionLogout).unwrap(),
            r#""console_session_logout""#
        );
        let old_peer: Hello = serde_json::from_str(
            r#"{"protocol_version":1,"agent_version":"old","capabilities":["telemetry_shipping"]}"#,
        )
        .unwrap();
        let ours = hello(&[
            Capability::TelemetryShipping,
            Capability::ConsoleSessionLogout,
        ]);
        assert_eq!(
            ours.negotiate(&old_peer).unwrap(),
            vec![Capability::TelemetryShipping]
        );
    }

    #[test]
    fn unknown_unavailable_reasons_are_tolerated() {
        let unavailable: Unavailable =
            serde_json::from_str(r#"{"reason":"future_maintenance","window":"soon"}"#).unwrap();
        assert_eq!(unavailable, Unavailable::Unknown);
    }
}
