// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saved insights (ADR-126 D10): a named, typed analytics question a project
//! keeps so a person or an agent can run it again. `definition` holds the
//! question's parameters with relative windows (`window_days`), never a
//! result, so a saved insight is always answered from current data.
//!
//! A new table only, so existing rows are unaffected and nothing is
//! backfilled.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS saved_insights (
    id          SERIAL PRIMARY KEY,
    project_id  INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name        TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 200),
    description TEXT NULL,
    kind        TEXT NOT NULL
                CHECK (kind IN ('retention', 'impact', 'what_changed', 'funnel_drop_off', 'breakdown')),
    definition  JSONB NOT NULL,
    created_by  INTEGER NULL REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_saved_insights_project_name
    ON saved_insights (project_id, name);

CREATE INDEX IF NOT EXISTS idx_saved_insights_project_created
    ON saved_insights (project_id, created_at DESC);
"#;

pub(crate) const DOWN_SQL: &str = r#"
DROP INDEX IF EXISTS idx_saved_insights_project_created;
DROP INDEX IF EXISTS idx_saved_insights_project_name;
DROP TABLE IF EXISTS saved_insights;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    /// Drops every saved insight. Nothing else refers to them.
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
            "saved_insights",
            "idx_saved_insights_project_name",
            "idx_saved_insights_project_created",
        ] {
            assert!(UP_SQL.contains(name), "{name}");
            assert!(DOWN_SQL.contains(name), "{name}");
        }
    }

    #[test]
    fn names_are_unique_per_project_and_go_with_it() {
        assert!(UP_SQL.contains("ON saved_insights (project_id, name)"));
        assert!(UP_SQL.contains("REFERENCES projects(id) ON DELETE CASCADE"));
    }
}
