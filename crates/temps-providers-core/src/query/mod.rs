// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! # temps-query
//!
//! Core abstractions for querying heterogeneous data sources in Temps.
//!
//! This crate provides a unified interface for accessing data from different backends:
//! - PostgreSQL (SQL)
//! - Redis (Key-Value)
//! - MongoDB (Document)
//! - S3/MinIO (Object Store)
//! - MySQL (SQL)
//!
//! ## Architecture
//!
//! The crate uses a trait-based architecture with capability detection:
//!
//! - **DataSource**: Core trait that all backends must implement
//! - **Introspect**: Optional trait for schema inspection
//! - **Queryable**: Optional trait for filtering and querying
//! - **ItemAccess**: Optional trait for key-based access
//! - **Transactional**: Optional trait for transaction support
//! - **Extensible**: Optional trait for backend-specific operations
//!
//! ## Example
//!
//! ```rust
//! use crate::query::{
//!     ConnectionConfig, QueryRegistry, DataSource, Queryable,
//!     EntityRef, QueryOptions, Capability,
//! };
//!
//! # async fn example() -> crate::query::error::Result<()> {
//! // Create registry
//! let registry = QueryRegistry::new();
//!
//! // Create connection config
//! let config = ConnectionConfig::new("postgres")
//!     .with_host("localhost")
//!     .with_port(5432)
//!     .with_database("mydb");
//!
//! // Create data source (requires factory registration first)
//! // let source = registry.create_source("my-postgres", config).await?;
//!
//! // Check capabilities
//! // if source.supports(Capability::Sql) {
//! //     // Use SQL features
//! // }
//!
//! # Ok(())
//! # }
//! ```
//!
//! ## Backend Implementation
//!
//! To implement a new backend:
//!
//! 1. Create a struct that implements `DataSource`
//! 2. Implement optional traits based on backend capabilities
//! 3. Create a `DataSourceFactory` implementation
//! 4. Register the factory with `QueryRegistry`
//!
//! Example backend crates:
//! - `temps-query-postgres` - PostgreSQL implementation
//! - `temps-query-redis` - Redis implementation (future)
//! - `temps-query-mongodb` - MongoDB implementation (future)

mod budget;
pub mod error;
pub mod registry;
pub mod traits;
pub mod types;

// Re-export commonly used items
pub use budget::BoundedRows;

/// `url` with its credentials (the `user:password@` before the host)
/// replaced by `***@`, for logs: a connection URL carries the service's
/// password, and a log line is no place for it (#2555 review). The scheme,
/// hosts, port, path and query are kept, so the line still says where the
/// connection went. Text that is not a URL with credentials is returned as
/// is.
pub fn redact_url_credentials(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let authority_start = scheme_end + 3;
    let rest = &url[authority_start..];
    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_len];
    match authority.rfind('@') {
        Some(at) => format!(
            "{}***@{}{}",
            &url[..authority_start],
            &authority[at + 1..],
            &rest[authority_len..]
        ),
        None => url.to_string(),
    }
}

pub use error::{DataError, Result};
pub use registry::{ConnectionConfig, DataSourceFactory, QueryRegistry};
pub use traits::{
    DataSource, Downloadable, Extensible, Introspect, ItemAccess, QuerySchemaProvider, Queryable,
    Transactional,
};
pub use types::{
    Capability, ContainerCapabilities, ContainerInfo, ContainerPath, ContainerType, DataRow,
    DatabaseInfo, DatasetSchema, EntityCountHint, EntityInfo, EntityRef, FieldDef, FieldType,
    NamespaceInfo, NamespaceRef, QueryBudget, QueryOptions, QueryResult, QueryStats,
};

#[cfg(test)]
mod redact_tests {
    use super::redact_url_credentials;

    #[test]
    fn a_logged_url_never_carries_its_password() {
        for (url, expected) in [
            (
                "redis://:s3cr%40t@localhost:6379/0",
                "redis://***@localhost:6379/0",
            ),
            (
                "mongodb://app:p@ss@db-1:27017,db-2:27017/app?replicaSet=rs0",
                "mongodb://***@db-1:27017,db-2:27017/app?replicaSet=rs0",
            ),
            (
                "postgresql://user:pw@host:5432/db",
                "postgresql://***@host:5432/db",
            ),
            ("redis://localhost:6379", "redis://localhost:6379"),
            ("not a url", "not a url"),
        ] {
            let redacted = redact_url_credentials(url);
            assert_eq!(redacted, expected);
            assert!(!redacted.contains("s3cr") && !redacted.contains(":pw@"));
        }
    }
}
