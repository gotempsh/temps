// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "What changed" (ADR-126 D9): why did a metric move? The window against
//! the one before it, and candidate causes ranked by a deterministic score.

pub mod score;
pub mod service;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use service::WhatChangedService;
pub use types::*;
