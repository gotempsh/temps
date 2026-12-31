// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub mod archive_target_handlers;
pub mod audit;
pub mod cluster_dns_handlers;
#[cfg(test)]
mod container_import_tests;
pub mod data_import_handlers;
pub mod environment_postgres_login_handlers;
#[allow(clippy::module_inception)]
pub mod handlers;
pub mod healthcheck_handlers;
pub mod link_database_handlers;
pub mod metrics_handlers;
pub mod pg_stat_statements_handlers;
pub mod project_postgres_login_handlers;
pub mod query_handlers;
pub mod server_tls_handlers;
#[cfg(test)]
mod service_access_tests;
#[cfg(test)]
mod service_permission_tests;
pub mod types;
pub mod workload_handlers;
pub use audit::*;
pub use handlers::*;
pub use metrics_handlers::*;
pub use query_handlers::*;
