// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The standby resolver: a node's DNS keeps answering while its agent is
//! stopped, restarting, crashed or being upgraded.
//!
//! Containers have exactly one nameserver, the node resolver on the bridge
//! address, and that resolver runs inside the agent. With the agent down,
//! every lookup from every container on the node, public names included,
//! timed out. The standby is a second, long-lived process of the same binary
//! (`temps agent dns-standby`) that the agent starts and keeps armed with what
//! it would need to answer in the agent's place:
//!
//! - the listen addresses, the zone snapshot directory and the upstream
//!   servers of the agent's resolver ([`StandbyConfig`]);
//! - the network policy's DNS view, so restricted workloads stay refused
//!   exactly as the agent refused them, and nothing they ask is forwarded.
//!
//! **Who answers.** The agent holds a connection to the standby's control
//! socket for as long as its own resolver answers. While it is open the
//! standby only holds the last configuration. When it closes -- the agent
//! exited, was killed or crashed, which the kernel reports the same way, or
//! its resolver stopped answering -- the standby binds the same addresses and
//! answers from the zone snapshot the agent last persisted. Both bind with
//! `SO_REUSEPORT`, so when the agent comes back it binds next to the standby
//! first and only then tells it to stand down: no query finds the address
//! unbound in either direction.
//!
//! **What it answers.** `*.temps.local` from the last persisted generation
//! (the standby does not sync with the control plane; names change again once
//! the agent is back) and everything else forwarded to the same upstreams as
//! the agent. The zone is answered locally and never forwarded, exactly as
//! the agent's resolver does, because it is the same [`crate::ZoneAuthority`].
//!
//! **Lifetime.** The agent starts the standby outside its own service (its
//! own transient systemd unit where systemd runs), so stopping or upgrading
//! the agent does not stop it. An agent that finds a standby from another
//! build replaces it once its own resolver answers. A standby nobody arms
//! exits after [`StandbyTimings::unarmed_exit`]; an armed one keeps answering
//! until an agent tells it to exit (cluster DNS turned off, agent uninstalled).

mod link;
mod protocol;
mod server;

pub use link::{StandbyLauncher, StandbyLink, StandbyLinkState, StandbyLinkTimings};
pub use protocol::{build_identity, StandbyConfig, PROTOCOL_VERSION};
pub use server::{
    bind_control_socket, control_socket_lock_path, lock_control_socket, run, serve, StandbyTimings,
};

use std::path::PathBuf;

use thiserror::Error;

/// The control socket's file name inside the resolver's snapshot directory.
pub const CONTROL_SOCKET_NAME: &str = "standby.sock";

/// Why the standby, or the agent's link to it, failed.
#[derive(Debug, Error)]
pub enum StandbyError {
    #[error("standby resolver control socket {path}: could not {operation}: {source}")]
    ControlSocket {
        path: PathBuf,
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("a standby resolver already answers on {path}; this one exits and leaves it running")]
    AlreadyRunning { path: PathBuf },

    #[error("could not start the standby resolver with {program}: {source}")]
    Launch {
        program: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    #[error("could not encode a message for the standby resolver on {path}: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("standby resolver control connection on {path} failed while {operation}: {source}")]
    Frame {
        path: PathBuf,
        operation: &'static str,
        #[source]
        source: tokio_util::codec::LinesCodecError,
    },

    #[error("unreadable message on the standby resolver control connection {path} while {operation}: {source}")]
    Decode {
        path: PathBuf,
        operation: &'static str,
        #[source]
        source: serde_json::Error,
    },

    #[error(
        "the other end closed the standby resolver control connection {path} while {operation}"
    )]
    Closed {
        path: PathBuf,
        operation: &'static str,
    },

    #[error(
        "standby resolver control connection {path} got a {received} message while {operation}"
    )]
    UnexpectedMessage {
        path: PathBuf,
        operation: &'static str,
        received: &'static str,
    },

    #[error("standby resolver on {path} did not {operation} within {timeout_ms} ms")]
    Timeout {
        path: PathBuf,
        operation: &'static str,
        timeout_ms: u64,
    },

    #[error(
        "standby resolver on {path} is from another build ({found}) even after it was \
         replaced; expected {expected}"
    )]
    BuildMismatch {
        path: PathBuf,
        found: String,
        expected: String,
    },
}
