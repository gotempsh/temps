// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Give the sessions and grants written before ADR-131 phase 2 their consumer
//! reference.

use super::access_foundation_backfill::{
    run_access_foundation_backfill_until, AccessFoundationBackfillSummary,
};
use crate::error::{SchemaError, SchemaResult};
use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};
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

/// What one run of [`run_access_data_model_backfill_until`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccessDataModelBackfillSummary {
    /// The copy of the access data that predates the foundation migration.
    pub foundation: AccessFoundationBackfillSummary,
    /// The consumer reference fill, once the copy is complete; `None` while
    /// it is not, or when the run was stopped before reaching it.
    pub consumers: Option<AccessConsumerBackfillSummary>,
    /// Phase 2's references were validated against existing rows by this run,
    /// which only happens once both steps above are complete.
    pub references_validated: bool,
    /// The run returned early, between batches or steps, because its caller
    /// asked it to stop.
    pub stopped: bool,
}

/// The access data model's work after the migrations commit, in order: copy
/// what predates the foundation migration, then fill the consumer reference
/// of older sessions and grants, then add phase 2's foreign keys and
/// validate its references against existing rows. Each step relies on the one before (the references point
/// at the copied consumers and revisions), so a later step never starts
/// before the earlier one is complete. Checks `stop` between batches and
/// between steps; a batch already started always commits or rolls back
/// first. Safe on every startup, and a few reads once complete.
pub async fn run_access_data_model_backfill_until(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> SchemaResult<AccessDataModelBackfillSummary> {
    let foundation = run_access_foundation_backfill_until(db, stop).await?;
    let mut summary = AccessDataModelBackfillSummary {
        foundation,
        stopped: foundation.stopped,
        ..Default::default()
    };
    if !foundation.complete {
        return Ok(summary);
    }
    if stop() {
        summary.stopped = true;
        return Ok(summary);
    }
    let consumers = run_access_consumer_backfill_until(db, stop).await?;
    summary.consumers = Some(consumers);
    // Pending only when a copy started again between the two steps (a
    // downgrade and upgrade meanwhile): the next run picks it up.
    if consumers.stopped || consumers.foundation_pending {
        summary.stopped = consumers.stopped;
        return Ok(summary);
    }
    if stop() {
        summary.stopped = true;
        return Ok(summary);
    }
    let present = temps_migrations::add_post_copy_foreign_keys(db)
        .await
        .map_err(|source| SchemaError::AccessReferenceForeignKeys { source })?;
    if !present {
        return Ok(summary);
    }
    validate_access_references(db).await?;
    summary.references_validated = true;
    Ok(summary)
}

/// Validate the constraints phase 2 added `NOT VALID`. Each is one short
/// transaction: `VALIDATE CONSTRAINT` takes a lock that lets reads and
/// writes through, and an already validated constraint is skipped at once.
async fn validate_access_references(db: &DatabaseConnection) -> SchemaResult<()> {
    for &(constraint, table) in temps_migrations::ACCESS_REFERENCE_CONSTRAINTS {
        let validate = async {
            let tx = db.begin().await?;
            tx.execute_unprepared(&format!(
                "SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='600s'; \
                 ALTER TABLE {table} VALIDATE CONSTRAINT {constraint}"
            ))
            .await?;
            tx.commit().await
        };
        validate
            .await
            .map_err(|error: sea_orm::DbErr| SchemaError::VaultConstraint {
                constraint,
                table,
                reason: error.to_string(),
            })?;
    }
    Ok(())
}
