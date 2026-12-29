// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! providers services and utilities

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
use temps_providers_core::utils;
pub use temps_providers_core::{cluster_dns, readiness, workload};

mod alert_rule_service;
pub mod continuous_archive;
pub mod data_import;
pub use temps_providers_core::env_overrides;
pub mod env_vars_provider_impl;
pub mod externalsvc;
pub mod health_monitor;
pub mod managed_names;
pub mod managed_tls;
mod node_alert_rule_service;
pub mod node_lookup;
pub mod node_runtime;
pub mod parameter_strategies;
pub mod pg_stat_statements;
pub mod postgres_lifecycle;
pub mod postgres_upgrade_service;
pub mod query_service;
pub mod remote_service_client;
pub mod sandbox_access;
pub mod sandbox_engines;
pub mod sandbox_mariadb;
pub mod sandbox_mongodb;
pub mod sandbox_redis;
pub mod sandbox_s3;
pub mod service_dns;
pub mod services;
pub mod worker_s3_scope;
mod workflow_journal;
pub use services::*;
pub mod plugin;
mod types;
pub use externalsvc::ClusterRole;
pub use externalsvc::PgAutoFailoverState;
pub use externalsvc::S3Credentials;
pub use externalsvc::ServiceType;
pub use query_service::QueryService;
pub use service_dns::{
    standalone_service_fqdn, CrossNodeBlockReason, ServiceCrossNodeLink, INTERNAL_DNS_ZONE,
};

// Re-export `DnsRegistry` so downstream callers that construct
// `ExternalServiceManager` don't need a separate `temps-dns` dependency.
// The registry is required by `ExternalServiceManager::new`.
pub use temps_dns::DnsRegistry;

pub mod handlers;

// Export plugin
pub use env_vars_provider_impl::ExternalServicesEnvProvider;
pub use plugin::ProvidersPlugin;
