// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Two additions that keep Cloud telemetry approvals and spilled spans honest.
//!
//! # `cloud_telemetry_bulk_jobs.destination_credential_issued_at`
//!
//! A bulk activation job is approved for one Temps Cloud credential: the one
//! an operator's estimate or a purchase enrollment was made under. The column
//! records that credential's issue time, so a job is refused, before it is
//! queued and at every step while it runs, once the link holds a different
//! credential (a disconnect followed by another enrollment). `NULL` for jobs
//! created before this column existed; those keep the earlier rule (created
//! after the current credential was issued).
//!
//! # `cloud_telemetry_bulk_jobs.plan_token_digest`
//!
//! The digest of the signed plan token an operator confirmed. Unique, so the
//! same confirmed estimate creates at most one job: a retry after a lost
//! response, even after the first job finished, finds that job rather than
//! shipping the same history twice. `NULL` on the purchase path and for older
//! rows, which the partial index leaves out.
//!
//! # `telemetry_spill_windows`
//!
//! When queued Cloud-bound spans are written back to the local store (a
//! disconnect, a project returned to local storage, a credential renewal), they
//! land in a time range the ledger may say Cloud serves. One row per project
//! and spill episode records that range, so reads for it go to the local store
//! and the local span store is reported as still required while the spans are
//! within retention. No foreign key, like the ledger and the gap windows:
//! telemetry bookkeeping never blocks deleting a project.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
ALTER TABLE cloud_telemetry_bulk_jobs
    ADD COLUMN IF NOT EXISTS destination_credential_issued_at TIMESTAMPTZ NULL;
ALTER TABLE cloud_telemetry_bulk_jobs
    ADD COLUMN IF NOT EXISTS plan_token_digest TEXT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS cloud_telemetry_bulk_jobs_plan_token_digest_key
    ON cloud_telemetry_bulk_jobs (plan_token_digest)
    WHERE plan_token_digest IS NOT NULL;

CREATE TABLE IF NOT EXISTS telemetry_spill_windows (
    id BIGSERIAL PRIMARY KEY,
    project_id INTEGER NOT NULL,
    window_from TIMESTAMPTZ NOT NULL,
    window_to TIMESTAMPTZ NOT NULL,
    spans BIGINT NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT telemetry_spill_windows_ordered CHECK (window_to >= window_from)
);
CREATE INDEX IF NOT EXISTS telemetry_spill_windows_project_window_idx
    ON telemetry_spill_windows (project_id, window_to);
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
DROP TABLE IF EXISTS telemetry_spill_windows;
DROP INDEX IF EXISTS cloud_telemetry_bulk_jobs_plan_token_digest_key;
ALTER TABLE cloud_telemetry_bulk_jobs DROP COLUMN IF EXISTS plan_token_digest;
ALTER TABLE cloud_telemetry_bulk_jobs DROP COLUMN IF EXISTS destination_credential_issued_at;
"#,
            )
            .await?;
        Ok(())
    }
}
