// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Monitoring services and utilities
//!
//! This crate provides system monitoring capabilities including:
//! - Alarm service for firing, resolving, and querying alarms (lives in
//!   `temps-alarms`, re-exported here)
//! - Container health monitoring (restart detection, resource usage)
//! - Disk space monitoring with configurable thresholds
//! - Outage detection and notification for status monitors
//! - Alert evaluator (metrics threshold alerts via MetricsStore)
//! - HTTP handlers for the unified alarms read/ack/resolve API (ADR-025 Phase 1)

pub mod container_health;
pub mod control_plane_reach;
pub mod disk_space;
pub mod evaluator;
pub mod handlers;
pub mod outage;
pub mod plugin;
pub mod services;

pub use container_health::*;
pub use disk_space::*;
pub use evaluator::{
    seed_default_container_rules, seed_default_rules, AlertEvaluator, DefaultRuleSeedError,
    MAX_ALERT_RULES_PER_SERVICE,
};
pub use outage::*;
pub use plugin::MonitoringPlugin;
pub use temps_alarms::alarm_service;
pub use temps_alarms::alarm_service::*;
// services module is documentation-only, no re-exports needed

pub mod http_checks;

pub mod cron_monitors;
