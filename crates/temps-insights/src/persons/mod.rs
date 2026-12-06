// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The identity spine (ADR-126 D3): persons resolved at query time from
//! visitors sharing a `user_id`, their timeline, and their deletion.

#[cfg(test)]
pub(crate) mod db_tests;
pub mod deletion;
#[cfg(test)]
mod deletion_db_tests;
pub mod service;
pub mod timeline;
pub mod types;

pub use deletion::{spawn_deletion_worker, PersonDeletionService, ReplicaPurge};
pub use service::{PersonKey, PersonService, ResolvedPerson};
