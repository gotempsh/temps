// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! AI gateway cost per customer (ADR-126 D8): cost attributed to a person
//! only through an explicit `user:<user id>` tag, against their plan and
//! recurring revenue.

pub mod service;
pub mod types;

#[cfg(test)]
mod db_tests;

pub use service::AiCostService;
pub use types::*;
