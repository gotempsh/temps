// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Create `environment_image_sources`: the image an environment follows in a
//! registry (ADR-140).
//!
//! At most one row per environment, and none by default: an environment
//! without a row is deployed only by a push, exactly as before, so there is
//! nothing to backfill. A table of its own rather than columns on
//! `environments` because most of the row is scan state the reconciler rewrites
//! on every scan, and the environment row is read by the proxy and every
//! deployment.
//!
//! `next_scan_at` is the reconciler's claim: a scan moves it one interval ahead
//! in the statement that selects the row, so two control-plane processes never
//! scan the same source in the same interval. `generation` changes with every
//! configuration write; a scan that started before the write cannot store its
//! result over the new configuration.
//!
//! A claim can expire while its scan is still running (a registry slower than
//! the interval), and then two scans of one source run at once. `claim_seq`
//! is increased by every claim, and a scan stores a result only while the
//! number it claimed with is still the row's: the scan claimed last is the
//! only one that writes. The number a scan held when it recorded a digest as
//! attempted stays in `last_attempt_seq` and travels with the deployment it
//! asked for, so a deployment request that arrives after a newer attempt is
//! recognised and creates nothing.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        db.execute_unprepared(
            r#"
            CREATE TABLE IF NOT EXISTS environment_image_sources (
                id serial PRIMARY KEY,
                project_id integer NOT NULL
                    REFERENCES projects(id) ON DELETE CASCADE,
                environment_id integer NOT NULL
                    REFERENCES environments(id) ON DELETE CASCADE,
                registry_host text NOT NULL,
                repository text NOT NULL,
                policy text NOT NULL,
                tag text NULL,
                semver_range text NULL,
                tag_pattern text NULL,
                interval_seconds integer NOT NULL DEFAULT 300,
                paused boolean NOT NULL DEFAULT false,
                generation integer NOT NULL DEFAULT 0,
                claim_seq bigint NOT NULL DEFAULT 0,
                next_scan_at timestamptz NOT NULL DEFAULT now(),
                registry_wait_until timestamptz NULL,
                consecutive_failures integer NOT NULL DEFAULT 0,
                last_scan_at timestamptz NULL,
                last_scan_status text NULL,
                last_scan_error text NULL,
                last_seen_tag text NULL,
                last_seen_digest text NULL,
                last_attempted_tag text NULL,
                last_attempted_digest text NULL,
                last_attempted_at timestamptz NULL,
                last_attempt_seq bigint NULL,
                last_attempt_settled_at timestamptz NULL,
                last_attempt_resent_at timestamptz NULL,
                configured_by integer NULL
                    REFERENCES users(id) ON DELETE SET NULL,
                created_at timestamptz NOT NULL DEFAULT now(),
                updated_at timestamptz NOT NULL DEFAULT now(),
                CONSTRAINT environment_image_sources_policy_check
                    CHECK (policy IN ('tag', 'semver', 'alphabetical', 'numerical')),
                CONSTRAINT environment_image_sources_interval_check
                    CHECK (interval_seconds BETWEEN 60 AND 86400)
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_environment_image_sources_environment
                ON environment_image_sources (environment_id);
            CREATE INDEX IF NOT EXISTS idx_environment_image_sources_project
                ON environment_image_sources (project_id);
            CREATE INDEX IF NOT EXISTS idx_environment_image_sources_due
                ON environment_image_sources (next_scan_at)
                WHERE paused = false;
            "#,
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // The rows are configuration plus scan state; no deployment refers to
        // them, so dropping the table loses only the sources themselves.
        db.execute_unprepared("DROP TABLE IF EXISTS environment_image_sources;")
            .await?;

        Ok(())
    }
}
