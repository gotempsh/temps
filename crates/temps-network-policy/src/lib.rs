// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Network policy for every workload kind (ADR-052 §4, ADR-055 phase 7).
//!
//! * `network_policy_rules`: link rules (written by database triggers when a
//!   service is linked to a project or a sandbox) and operator allow/deny
//!   rules (written through the API).
//! * `network_policy_profiles`: a subject's egress/ingress profile when it
//!   differs from its kind's default.
//! * `nodes.network_policy_mode` (`control_plane_node_settings` for node 0):
//!   `off` (default, today's behaviour), `shadow`, `enforce`.
//! * `internal_access_grants`: which other projects may call a project's
//!   `*.temps.local` addresses through the internal proxy (ADR 101).
//! * `network_policy_settings.project_isolation`: whether workloads of
//!   different projects reach each other at all ([`isolation`]).
//! * The node-0 enforcer: `temps-workload-netpol`'s [`NodeEnforcer`] with the
//!   database as its policy source.
//!
//! [`NodeEnforcer`]: temps_workload_netpol::NodeEnforcer

pub mod enforcement;
pub mod error;
pub mod handlers;
pub mod idle;
pub mod internal_access;
pub mod isolation;
pub mod model;
pub mod node_api;
pub mod plugin;
pub mod recording;
pub mod service;
pub mod settings;
pub mod source;

pub use enforcement::{Enforcement, EnforcementNode};
pub use error::NetworkPolicyError;
pub use handlers::NetworkPolicyApiDoc;
pub use internal_access::{InternalAccessApiDoc, InternalAccessService};
pub use isolation::{NodeIsolation, NodeIsolationState, ProjectIsolation};
pub use node_api::{node_routes, NetworkPolicyNodeState};
pub use plugin::NetworkPolicyPlugin;
pub use recording::NodeRecordingStatus;
pub use service::NetworkPolicyService;
pub use settings::InstanceSettings;
pub use source::DbPolicySource;
