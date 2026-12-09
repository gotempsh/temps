// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Experiments with safety checks (ADR-126 D7, amending ADR-110 D2).

pub mod exposure;
pub mod flags;
pub mod results;
pub mod safety;
pub mod service;
pub mod stats;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use exposure::ExposureRecorder;
pub use flags::ExperimentFlags;
pub use safety::{spawn_safety_checker, SafetyChecker};
pub use service::{EndedBy, ExperimentService, StopIntent};
pub use types::*;
