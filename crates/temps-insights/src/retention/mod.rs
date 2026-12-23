// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Retention (ADR-126 D10): of the visitors whose first start event fell in
//! a week, the share that returned in each week after, optionally split by
//! a flag variant or by errors in their first session.

pub mod service;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use service::RetentionService;
pub use types::*;
