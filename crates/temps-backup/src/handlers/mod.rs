// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub(crate) mod audit;
#[cfg(test)]
mod audit_route_tests;
pub(crate) mod authz;
pub(crate) mod backup_handler;
pub(crate) mod database_backup;
pub(crate) mod pg_upgrade_handler;
pub(crate) mod restore_handler;
#[cfg(test)]
mod schedule_update_route_tests;
#[cfg(test)]
pub(crate) mod test_support;
pub(crate) mod types;

// Re-export commonly used types and functions
pub use backup_handler::configure_routes;
pub use database_backup::DatabaseBackupAppState;
pub use types::{create_backup_app_state, BackupAppState};
