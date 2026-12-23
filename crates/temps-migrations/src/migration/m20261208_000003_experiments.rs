// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Experiments with safety checks (ADR-126 D7, amending ADR-110 D2).
//!
//! - `experiments`: one flag's variants compared on a goal or a funnel. At
//!   most one running experiment per flag. `previous_exposure_sample_rate`
//!   is the flag's rate before the experiment raised it, restored when it
//!   ends; `replaced_rules` keeps what an automatic stop replaced, so it can
//!   be restored by hand.
//! - `experiment_exposures`: the first variant each visitor saw. Keyed by
//!   experiment and visitor, so a later exposure never moves a visitor to
//!   another variant; deleting a visitor (person deletion) deletes theirs.
//! - `experiment_safety_settings`: per project, whether a breach stops the
//!   experiment automatically, and the thresholds. No row means the
//!   defaults with automatic stop off.
//!
//! New tables only, so existing rows are unaffected and nothing is
//! backfilled.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS experiments (
    id                            SERIAL PRIMARY KEY,
    project_id                    INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    flag_id                       INTEGER NOT NULL REFERENCES feature_flags(id) ON DELETE CASCADE,
    name                          TEXT NOT NULL,
    hypothesis                    TEXT NULL,
    status                        TEXT NOT NULL DEFAULT 'draft'
                                  CHECK (status IN ('draft', 'running', 'stopped', 'completed')),
    control_variant               TEXT NOT NULL,
    variants                      TEXT[] NOT NULL,
    primary_goal_id               INTEGER NULL REFERENCES analytics_goals(id) ON DELETE SET NULL,
    primary_funnel_id             INTEGER NULL REFERENCES funnels(id) ON DELETE SET NULL,
    secondary_goal_ids            INTEGER[] NOT NULL DEFAULT '{}',
    exposure_sample_rate          DOUBLE PRECISION NOT NULL DEFAULT 1
                                  CHECK (exposure_sample_rate > 0 AND exposure_sample_rate <= 1),
    previous_exposure_sample_rate DOUBLE PRECISION NULL,
    planned_days                  INTEGER NOT NULL DEFAULT 14
                                  CHECK (planned_days BETWEEN 1 AND 90),
    started_at                    TIMESTAMPTZ NULL,
    ends_at                       TIMESTAMPTZ NULL,
    stopped_at                    TIMESTAMPTZ NULL,
    stop_reason                   TEXT NULL,
    replaced_rules                JSONB NULL,
    breach_notified_at            TIMESTAMPTZ NULL,
    created_by                    INTEGER NULL REFERENCES users(id) ON DELETE SET NULL,
    created_at                    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (cardinality(variants) BETWEEN 2 AND 10),
    CHECK (control_variant = ANY (variants)),
    CHECK (cardinality(secondary_goal_ids) <= 5)
);

CREATE INDEX IF NOT EXISTS idx_experiments_project_created
    ON experiments (project_id, created_at DESC);

CREATE UNIQUE INDEX IF NOT EXISTS idx_experiments_one_running_per_flag
    ON experiments (flag_id) WHERE status = 'running';

CREATE TABLE IF NOT EXISTS experiment_exposures (
    experiment_id INTEGER NOT NULL REFERENCES experiments(id) ON DELETE CASCADE,
    visitor_id    INTEGER NOT NULL REFERENCES visitor(id) ON DELETE CASCADE,
    variant       TEXT NOT NULL,
    exposed_at    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (experiment_id, visitor_id)
);

CREATE INDEX IF NOT EXISTS idx_experiment_exposures_visitor
    ON experiment_exposures (visitor_id);

CREATE TABLE IF NOT EXISTS experiment_safety_settings (
    project_id                   INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    auto_stop                    BOOLEAN NOT NULL DEFAULT false,
    max_error_rate_increase      DOUBLE PRECISION NOT NULL DEFAULT 0.02
                                 CHECK (max_error_rate_increase >= 0 AND max_error_rate_increase <= 1),
    max_p95_latency_increase     DOUBLE PRECISION NOT NULL DEFAULT 0.25
                                 CHECK (max_p95_latency_increase >= 0),
    min_exposed_per_variant      INTEGER NOT NULL DEFAULT 100
                                 CHECK (min_exposed_per_variant >= 10),
    updated_by                   INTEGER NULL REFERENCES users(id) ON DELETE SET NULL,
    updated_at                   TIMESTAMPTZ NOT NULL DEFAULT now()
);
"#;

pub(crate) const DOWN_SQL: &str = r#"
DROP TABLE IF EXISTS experiment_safety_settings;
DROP INDEX IF EXISTS idx_experiment_exposures_visitor;
DROP TABLE IF EXISTS experiment_exposures;
DROP INDEX IF EXISTS idx_experiments_one_running_per_flag;
DROP INDEX IF EXISTS idx_experiments_project_created;
DROP TABLE IF EXISTS experiments;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    /// Drops experiments, their exposures and the safety settings. A flag an
    /// experiment changed keeps its current rules and sample rate.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN_SQL).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn down_removes_everything_up_creates() {
        for name in [
            "experiments",
            "experiment_exposures",
            "experiment_safety_settings",
            "idx_experiments_project_created",
            "idx_experiments_one_running_per_flag",
            "idx_experiment_exposures_visitor",
        ] {
            assert!(UP_SQL.contains(name), "{name}");
            assert!(DOWN_SQL.contains(name), "{name}");
        }
    }

    #[test]
    fn a_visitor_is_assigned_once_and_erased_with_its_person() {
        assert!(UP_SQL.contains("PRIMARY KEY (experiment_id, visitor_id)"));
        assert!(UP_SQL.contains("REFERENCES visitor(id) ON DELETE CASCADE"));
        assert!(UP_SQL.contains("WHERE status = 'running'"));
    }
}
