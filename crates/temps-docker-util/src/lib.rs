// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Docker helpers that several crates need and none should own.
//!
//! - [`exec`]: run a command in a container and capture its output under an
//!   explicit limit.
//! - [`pull`]: pull an image, optionally reporting progress and bounding the
//!   wait.
//! - [`network`]: create a named bridge network, tolerating a concurrent
//!   creator.
//! - [`own_network`]: the network a helper container needs to reach what this
//!   process reaches.
//! - [`dump_script`]: the shell script that compresses a dump without losing
//!   the dump's exit status.
//! - [`helper_limits`]: bound the memory of the containers Temps runs its own
//!   work in.
//! - [`image_archive`]: give an image archive one name before Docker loads it.
//! - [`image_removal`]: remove images only when no container, running or
//!   stopped, was created from them.
//! - [`image_reference`]: the one spelling image references are compared by,
//!   as Docker resolves them.
//! - [`terminal_session`]: start an interactive shell in a container, and end
//!   the one whose client is gone.
//! - [`upload`]: stream a tar archive into a container, bounded by a stall
//!   timeout rather than a total deadline.
//! - [`image_user`]: resolve an image's `USER` against its own `/etc/passwd`
//!   and `/etc/group`, and tell whether it runs as root.
//!
//! This crate sits at the bottom of the dependency graph: bollard and the
//! little it strictly needs, no `temps-*` crate. It does not log, because a
//! log line belongs to the caller that knows why the operation ran: helpers
//! hand back what happened (see [`exec::ExecOutput::stream_error`]) and accept
//! a progress callback instead.
//!
//! Every behaviour on which existing callers differ is a parameter with no
//! default a caller could pick up by accident. In particular there is no
//! default output limit: a caller that keeps unbounded output in memory says
//! [`exec::OutputLimit::Unbounded`], so those callers can be found with grep.

pub mod dump_script;
pub mod error;
pub mod exec;
pub mod helper_limits;
pub mod image_archive;
pub mod image_names;
pub mod image_reference;
pub mod image_removal;
pub mod image_user;
pub mod network;
pub mod own_network;
pub mod pull;
pub mod terminal_session;
pub mod upload;

#[cfg(test)]
mod test_support;

pub use error::DockerUtilError;
pub use exec::{
    exec_capture, ExecCaptureOptions, ExecOutput, ExitCodePolicy, OtherFrames, OutputLimit,
    RingBuffer, StreamErrorPolicy,
};
pub use image_removal::{
    list_labelled_images, remove_unused_images, ImageRemovalOutcome, ImageRemovalRequest,
    ImageRemovalStatus, LabelledImage, LabelledImages, ListCursor, OwnerGuard,
};
pub use network::{ensure_bridge_network, NetworkEnsured};
pub use own_network::helper_network_mode;
pub use pull::{pull_image, pull_image_with_progress, PullSpec, PullTimeouts};
