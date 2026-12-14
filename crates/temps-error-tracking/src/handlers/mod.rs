// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod activity_handler;
pub mod alert_rules_handler;
pub mod assignee_handler;
/// Attachments of events and feedback (ADR 111, D4).
pub mod attachment_handler;
pub mod audit;
/// A project's auto-resolve setting.
pub mod auto_resolve_handler;
/// Find an event by the ID an SDK returned.
pub mod event_lookup_handler;
pub mod group_workflow_handler;
#[cfg(test)]
pub(crate) mod guard_matrix;
pub mod handler;
pub mod inbound_filter_handler;
/// State of the durable error ingest spool.
pub mod ingest_status_handler;
/// The template issues opened from errors follow.
pub mod issue_template_handler;
#[cfg(test)]
mod page_size_tests;
pub mod performance_handler;
pub mod proguard_mapping_handler;
pub mod sentry_compat_handlers;
pub mod source_control_handler;
pub mod source_map_handlers;
pub mod types;

pub mod feedback_handler;

pub mod release_handler;
pub mod release_health_handler;

pub mod saved_search_handler;

pub mod client_outcome_handler;
