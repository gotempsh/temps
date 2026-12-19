// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Second-person approvals for sensitive changes (ADR-136).
//!
//! While the instance setting is on, a gated action does not run on one
//! person's word. Its handler records the request it received and answers
//! `APPROVAL_REQUIRED`; a second person, who is never the requester, signs in
//! to the console, verifies a second factor enrolled in Temps and approves;
//! the stored request then runs unchanged.
//!
//! - [`gate`]: what a handler calls ([`ApprovalGate::require`]) and the
//!   extractors that keep the request for replay.
//! - [`service`]: the request record, the approver rules and the replay.
//! - [`settings`]: the instance setting and its guard against turning
//!   approvals on with nobody able to approve.
//! - [`handlers`]: the `/approvals` API the console uses.

pub mod audit;
pub mod error;
pub mod gate;
pub mod handlers;
mod replay;
pub mod service;
pub mod settings;
#[cfg(test)]
pub(crate) mod test_support;
pub mod types;

pub use error::ApprovalError;
pub use gate::{approval_required_problem, ApprovalGate, ApprovalSubmission, HeldJson, HeldTarget};
pub use handlers::{configure_routes, ApprovalsApiDoc};
pub use replay::ApprovalReplayHandle;
pub use service::{ApprovalService, ApprovalViewer};
pub use settings::{load_approval_settings, ApprovalSettings, ApprovalSettingsService};
pub use types::ApprovalsState;
