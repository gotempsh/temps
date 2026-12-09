// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Analytics that join Temps' own signals, as an API agents can use
//! (ADR-126).
//!
//! Persons resolved from visitors, the impact of a deployment, flag change
//! or incident, funnel drop-off explanations, errors ranked by impact,
//! experiments with safety checks, cost per customer, "what changed", and
//! retention. Every endpoint is API only, typed, bounded and paginated, and
//! `GET /projects/{project_id}/insights/capabilities` says what a project can
//! answer and why not.

pub mod ai_cost;
pub mod capabilities;
pub mod common;
pub mod error;
pub mod errors;
pub mod experiments;
pub mod exports;
pub mod funnels;
pub mod handlers;
pub mod impact;
pub mod incidents;
pub mod persons;
pub mod plugin;
pub mod retention;
pub mod saved_insights;
pub mod what_changed;

pub use error::InsightsError;
pub use plugin::InsightsPlugin;
