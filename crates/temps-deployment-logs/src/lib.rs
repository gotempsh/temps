// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps Logs - Logging services for pipeline operations
//!
//! This crate provides two main logging services:
//!
//! ## File-based Logging (`file_logs`)
//! - Creating structured log files with date-based organization
//! - Appending to logs asynchronously
//! - Tailing logs in real-time
//! - Reading log content
//!
//! ## Docker Container Logging (`docker_logs`)
//! - Retrieving container logs efficiently
//! - Following container logs in real-time
//! - Checking container status
//! - Saving container logs to files

pub mod docker_logs;
pub mod file_logs;
mod late_lines;
pub mod log_archive;
pub mod plugin;
pub mod structured_logs;

// Re-export the main types for convenience
pub use docker_logs::{DockerLogError, DockerLogService};
pub use file_logs::LogService;
pub use log_archive::{LogArchiveStorage, LogArchiveStorageError, S3LogArchive};
pub use plugin::LogsPlugin;
pub use structured_logs::{LogEntry, LogLevel, StructuredLogService};
