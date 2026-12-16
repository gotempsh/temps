// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Errors ranked by the people and revenue they reach, and page speed
//! against conversion (ADR-126 D6).

pub mod service;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use service::ErrorImpactService;
pub use types::*;
