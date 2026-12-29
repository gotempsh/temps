// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: Apache-2.0

//! Reader for the parts of Sentry's wire format Temps ingests.
//!
//! - [`envelope`] splits an envelope into items;
//! - [`event`] reads the fields of an event Temps stores and groups by;
//! - [`session`] reads release-health sessions;
//! - [`security`] turns a browser's CSP report into an event.
//!
//! Everything here reads input anyone on the internet can send, so:
//!
//! - Nothing panics, and work and memory grow linearly with the input. The
//!   limits are the `MAX_` constants; nesting is bounded by `serde_json`.
//! - **One malformed field never loses the event.** SDKs of every age and
//!   quality send events, so a field of the wrong type reads as absent and
//!   the rest is kept. Only an envelope that cannot be split into items, or
//!   an event that is not JSON, is an error.
//!
//! What comes from where, and under which licence, is in `PROVENANCE.md`.
//! Do not open the source of a Relay release less than two years old to write
//! or review this crate.

pub mod envelope;
pub mod event;
pub mod security;
pub mod session;

#[cfg(test)]
mod hostile_tests;
