// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Give the sessions and grants written before ADR-131 phase 2 their consumer
//! reference.

use crate::error::{SchemaError, SchemaResult};
use sea_orm::DatabaseConnection;
pub use temps_migrations::AccessConsumerBackfillSummary;

/// Fill the consumer reference of every older access session and grant, in
/// committed batches. Safe on every startup and a no-op once complete. Readers
/// derive the consumer of a row not filled yet from its sandbox, so run it
/// detached rather than before serving.
pub async fn run_access_consumer_backfill(
    db: &DatabaseConnection,
) -> SchemaResult<AccessConsumerBackfillSummary> {
    temps_migrations::backfill_access_consumer_references(db)
        .await
        .map_err(|source| SchemaError::AccessConsumerBackfill { source })
}

/// Like [`run_access_consumer_backfill`], but stops between batches once
/// `stop` says so, after the batch under way commits or rolls back.
pub async fn run_access_consumer_backfill_until(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> SchemaResult<AccessConsumerBackfillSummary> {
    temps_migrations::backfill_access_consumer_references_until(db, stop)
        .await
        .map_err(|source| SchemaError::AccessConsumerBackfill { source })
}
