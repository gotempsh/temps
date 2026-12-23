// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Copy the access data that predates the consolidated access data model
//! (ADR-131) into its tables.

use crate::error::{SchemaError, SchemaResult};
use sea_orm::DatabaseConnection;
pub use temps_migrations::AccessFoundationBackfillSummary;

/// Copy the consumers, revisions and vault members that predate the access
/// data model foundation, in committed batches, resuming a previous run.
/// Safe on every startup and a single read once complete. Nothing reads the
/// tables before ADR-131 phase 2, so run it detached rather than before
/// serving. Checks `stop` before each batch and returns early, with
/// `stopped` set, once it says so; a batch already started always commits
/// or rolls back first.
pub async fn run_access_foundation_backfill_until(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> SchemaResult<AccessFoundationBackfillSummary> {
    temps_migrations::backfill_access_foundation_until(db, stop)
        .await
        .map_err(|source| SchemaError::AccessFoundationBackfill { source })
}
