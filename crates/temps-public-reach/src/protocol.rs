// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a Temps instance and the reachability observer say to each other.
//!
//! The instance sends `POST /v1/measure` with one challenge per port. The
//! observer never takes an address from the request: it connects back to
//! the TCP peer the request arrived from. The answer lists one outcome per
//! port and never carries an address.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The observer's measurement route.
pub const MEASURE_PATH: &str = "/v1/measure";

/// The only ports the observer connects to.
pub const ALLOWED_PORTS: [u16; 2] = [80, 443];

/// Shortest and longest token or nonce accepted. Instances send 43
/// characters (32 random bytes, base64url).
pub const MIN_SECRET_LEN: usize = 32;
pub const MAX_SECRET_LEN: usize = 128;

/// The request body. Unknown fields (`target`, `host`, `address`, …) are
/// ignored: nothing in the request can choose where the observer connects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeasureRequest {
    /// One challenge per port, at most one per port.
    pub challenges: Vec<PortChallenge>,
    /// Name sent as the TLS server name and the HTTP `Host` header, so the
    /// instance's proxy presents the certificate it would show a visitor.
    /// Never resolved: the connection goes to the request's own peer.
    #[serde(default)]
    pub server_name: Option<String>,
}

/// What the observer requests on one port and what it expects back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortChallenge {
    pub port: u16,
    /// Requested as `/.well-known/temps-reach/<token>`.
    pub token: String,
    /// The body the answer must carry, compared in constant time.
    pub nonce: String,
}

/// What happened on one port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PortOutcome {
    /// The connection opened on the caller's own address and the answer
    /// carried the nonce.
    Reachable,
    /// Something answered, but not with the nonce: another server, a
    /// redirect, an error status or an oversized answer.
    WrongAnswer,
    /// The connection was refused or reset.
    Refused,
    /// No connection, or no complete answer, before the deadline.
    TimedOut,
    /// The TLS handshake on port 443 failed.
    TlsFailed,
    /// The socket's peer was not the address dialled. Never expected; it is
    /// reported rather than trusted.
    PeerMismatch,
    /// The observer could not attempt the connection itself (no socket, no
    /// local address, out of memory). Says nothing about the port.
    ObserverFailed,
}

/// The outcome for one port, without any address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortResult {
    pub port: u16,
    pub outcome: PortOutcome,
}

/// The response body of a measurement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasureResponse {
    pub ports: Vec<PortResult>,
}

/// The body of every refusal, so a client can tell a rate limit from a
/// refused origin without parsing prose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObserverRefusal {
    pub code: RefusalCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    /// The request itself is invalid (ports, tokens, server name).
    InvalidRequest,
    /// The connection's peer cannot be measured (CDN, private, reserved,
    /// documentation or the observer's own address).
    OriginRefused,
    /// Too many measurements from this origin, or in flight overall.
    RateLimited,
}
