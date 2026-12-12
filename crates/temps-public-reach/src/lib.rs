// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether the internet reaches a Temps instance on ports 80 and 443 (#2003).
//!
//! - [`observer`]: the reachability observer, a server Temps runs that
//!   connects back to whoever asks and reports per-port outcomes.
//! - [`client`], [`service`], [`handlers`], [`plugin`]: the instance side,
//!   which asks the configured observer, answers it through the proxy's
//!   one-time challenges (`temps_core::public_reach`), and exposes the
//!   result as a capability.

pub mod client;
pub mod error;
pub mod handlers;
pub mod observer;
pub mod plugin;
pub mod protocol;
pub mod service;

pub use error::PublicReachError;
pub use plugin::PublicReachPlugin;
