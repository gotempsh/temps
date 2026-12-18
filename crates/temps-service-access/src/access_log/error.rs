// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use thiserror::Error;

#[derive(Debug, Error)]
pub enum AccessLogError {
    #[error("Cannot resolve {count} grants of a vault access log batch: database query failed")]
    ResolveGrants {
        count: usize,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Cannot look up which of {count} sandboxes have a vault linked to them directly: database query failed")]
    SandboxLinks {
        count: usize,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Cannot store {rows} vault access log rows: database insert failed")]
    Insert {
        rows: usize,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Cannot list vault access events ({filter}): database query failed")]
    List {
        filter: String,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Invalid vault access log filter {field}: {reason}")]
    InvalidFilter { field: &'static str, reason: String },
}
