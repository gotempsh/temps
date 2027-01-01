// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The host policy file (ADR-135): what one machine refuses to do, whatever
//! the API is asked.
//!
//! Every other control in Temps is a column an instance administrator can
//! change through the API. This one is a file on the host, read once when
//! `temps serve` or `temps agent` starts. It can only deny, nothing reachable
//! over HTTP changes it, and a change takes effect at the next restart of
//! that process.
//!
//! - [`HostPolicy`] is the loaded, immutable policy. It is passed through
//!   constructors as an `Arc<HostPolicy>`; there is no process-wide global.
//! - [`HostPolicy::load`] applies the fail-closed rules: anything the file
//!   says that this binary does not understand refuses to start.
//! - [`HostPolicy::effective_compose_policy`] removes the exceptions this
//!   host pins from a project's Compose security policy.
//! - [`HostPolicy::ensure_allowed`] is the check a handler and an execution
//!   site both make for a [`HostCapability`]; its error becomes a `403`
//!   Problem. This version enforces `container_exec`, `node_ssh_enrollment`,
//!   `self_update` and `public_ports`. The loader refuses a file that
//!   denies `sandboxes` or `external_plugins`, which are not enforced yet,
//!   rather than accept a line it would not enforce
//!   ([`HostCapability::is_enforced`]).

mod advertisement;
mod error;
mod loader;
mod policy;
mod trusted_path;

// The Compose types a policy is computed against, so a crate that only
// applies a host policy does not need its own dependency on the entities.
pub use temps_entities::compose_security::{ComposeSecurityCheck, ComposeSecurityPolicy};

pub use advertisement::{
    HostPolicyAdvertisement, HostPolicyDiff, NODE_CAPACITY_KEY, NODE_RECORDED_CAPACITY_KEY,
    NODE_RECORDING_CAPACITY_KEY,
};
pub use error::{
    HostPolicyDenialBody, HostPolicyDenied, HostPolicyError, PinnedComposeException,
    HOST_POLICY_DENIED_CODE, HOST_POLICY_DENIED_HEADER, HOST_POLICY_DENIED_PROBLEM_TYPE,
    PINNED_COMPOSE_EXCEPTION_CODE, PINNED_COMPOSE_EXCEPTION_PROBLEM_TYPE,
};
pub use loader::{DEFAULT_HOST_POLICY_PATH, MAX_HOST_POLICY_FILE_BYTES, SUPPORTED_VERSION};
pub use policy::{
    ComposePins, HostCapability, HostPolicy, HostPolicySource, LocalHostPolicy, ALL_COMPOSE_CHECKS,
    HOST_POLICY_CHANGE_INSTRUCTIONS,
};
pub use trusted_path::trusted_owner;
