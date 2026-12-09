// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why sessions leave a funnel at a step (ADR-126 D6).

pub mod service;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use service::DropOffService;
pub use types::*;
