// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Did a change move a metric? (ADR-126 D4)
//!
//! One service compares a window before a change with a window after it,
//! for a deployment, a flag change, an alarm or any instant, and answers
//! with the values, the change, a 95% interval and a verdict, including
//! "not enough data". The same series feed metric alert rules (D5).

pub mod series;
pub mod service;
pub mod stats;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use series::AnalyticsSeriesProvider;
pub use service::{ImpactService, RequestTraffic, RouteTraffic};
pub use types::*;
