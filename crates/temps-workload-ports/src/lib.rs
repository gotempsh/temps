// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public TCP and UDP ports for workloads (ADR-142).
//!
//! A game server, an MQTT broker or a voice server needs a fixed port its
//! clients dial directly, outside the HTTP proxy. This crate decides who
//! holds which port:
//!
//! - **the pool** ([`pool`]): the ports an administrator opened on a server.
//!   Empty by default;
//! - **the claim** ([`service`]): one workload's port on one server, unique
//!   per server, transport and number, settled by the database;
//! - **its state**: pending until a deployment publishes it, active while it
//!   does, releasing until the container that published it is gone.
//!
//! It never talks to Docker. A deployment asks for its bindings with
//! [`PublicPortService::take_up`], publishes them, and reports how it went
//! with [`PublicPortService::settle`].
//!
//! **Three things must agree before a port opens**: the variable on the host
//! ([`temps_core::public_ports`]), the host's policy file
//! ([`temps_host_policy`]), and a pool. The first two are checked here for a
//! clear answer and enforced again by the process that creates the container.
//!
//! **What a kind provides** is one [`WorkloadPortsAdapter`]: where a workload
//! runs, why it cannot hold a port, how it is pinned to a server and how its
//! container is recreated without a port. Authorization stays with the kind's
//! own handlers.

pub mod adapter;
pub mod audit;
pub mod error;
pub mod handlers;
pub mod plugin;
pub mod pool;
pub mod server;
pub mod service;
pub mod types;

#[cfg(test)]
mod tests;

pub use adapter::{Blocker, PortsWorkload, Republish, ServerPin, WorkloadPortsAdapter};
pub use error::PublicPortError;
pub use plugin::WorkloadPortsPlugin;
pub use service::{Claimed, NewClaim, Outcome, PublicPortService, PublishedPort, Removal};
