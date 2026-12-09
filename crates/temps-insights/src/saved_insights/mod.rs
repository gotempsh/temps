// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saved insights (ADR-126 D10): named analytics questions a project keeps,
//! each with the API path that answers it from current data.

pub mod service;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use service::SavedInsightService;
pub use types::*;
