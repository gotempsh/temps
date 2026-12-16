// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Incident impact (ADR-126 D6): what an alarm, an uptime incident or a
//! window cost in visitors, conversions and revenue, against the same
//! weekday and hour of the weeks before.

pub mod service;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use service::IncidentImpactService;
pub use types::*;
