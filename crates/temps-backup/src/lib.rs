// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! backup services and utilities

pub mod engines;
pub mod execution;
pub mod handlers;
pub mod managed_schedule;
pub mod node_busy;
pub mod plugin;
pub mod pre_migration;
pub mod services;
pub mod start_backup;
pub mod telemetry;

#[cfg(test)]
pub(crate) mod test_rustfs;

pub use handlers::{configure_routes, create_backup_app_state, BackupAppState};
pub use services::*;

// Export plugin
pub use plugin::BackupPlugin;
