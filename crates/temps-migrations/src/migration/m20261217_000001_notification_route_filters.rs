// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Optional project and source filters on notification routes.
//!
//! A route used to match on its severity range only. It can now also be
//! narrowed to some projects (optionally to some of their environments) and to
//! some kinds of notification (`sources`). Both filters are optional and
//! combine with the severity range; a route without them matches as before, so
//! existing routes need no backfill and keep their behaviour.
//!
//! `project_filter` records that the operator narrowed the route to projects.
//! The rows in `notification_route_projects` cascade away with their project
//! or environment, and a route whose last project is deleted must then match
//! nothing rather than widen to every project: the flag keeps it narrowed.
//!
//! `down` drops the table and the columns: routes go back to matching on
//! severity alone, which widens a filtered route, never silences one.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub const UP_SQL: &str = r#"
ALTER TABLE notification_routes
    ADD COLUMN IF NOT EXISTS project_filter BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS sources TEXT[] NULL;
ALTER TABLE notification_routes DROP CONSTRAINT IF EXISTS notification_routes_sources_valid;
ALTER TABLE notification_routes
    ADD CONSTRAINT notification_routes_sources_valid
        CHECK (
            sources IS NULL
            OR (
                cardinality(sources) > 0
                AND sources <@ ARRAY['uptime', 'http_check', 'cron_monitor', 'error_tracking',
                                     'metric_alert', 'deployment', 'platform']::TEXT[]
            )
        );

CREATE TABLE IF NOT EXISTS notification_route_projects (
    id SERIAL PRIMARY KEY,
    route_id INTEGER NOT NULL REFERENCES notification_routes(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    -- NULL means every environment of the project.
    environment_id INTEGER NULL REFERENCES environments(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_notification_route_projects_unique
    ON notification_route_projects (route_id, project_id, COALESCE(environment_id, 0));
CREATE INDEX IF NOT EXISTS idx_notification_route_projects_project_id
    ON notification_route_projects (project_id);
CREATE INDEX IF NOT EXISTS idx_notification_route_projects_environment_id
    ON notification_route_projects (environment_id)
    WHERE environment_id IS NOT NULL;
"#;

pub const DOWN_SQL: &str = r#"
DROP TABLE IF EXISTS notification_route_projects;
ALTER TABLE notification_routes
    DROP CONSTRAINT IF EXISTS notification_routes_sources_valid,
    DROP COLUMN IF EXISTS sources,
    DROP COLUMN IF EXISTS project_filter;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_adds_optional_filters_that_default_to_matching_everything() {
        for fragment in [
            "ADD COLUMN IF NOT EXISTS project_filter BOOLEAN NOT NULL DEFAULT FALSE",
            "ADD COLUMN IF NOT EXISTS sources TEXT[] NULL",
            "REFERENCES notification_routes(id) ON DELETE CASCADE",
            "REFERENCES projects(id) ON DELETE CASCADE",
            "REFERENCES environments(id) ON DELETE CASCADE",
        ] {
            assert!(UP_SQL.contains(fragment), "up is missing `{fragment}`");
        }
    }

    /// The CHECK and the API must accept the same sources, or a source the
    /// API takes is refused by the database (or the reverse).
    #[test]
    fn the_sources_check_lists_every_notification_source() {
        for source in temps_core::notifications::NotificationSource::ALL {
            assert!(
                UP_SQL.contains(&format!("'{}'", source.as_str())),
                "the sources CHECK is missing `{source}`"
            );
        }
    }

    #[test]
    fn down_drops_the_table_and_both_columns() {
        for fragment in [
            "DROP TABLE IF EXISTS notification_route_projects",
            "DROP COLUMN IF EXISTS sources",
            "DROP COLUMN IF EXISTS project_filter",
            "DROP CONSTRAINT IF EXISTS notification_routes_sources_valid",
        ] {
            assert!(DOWN_SQL.contains(fragment), "down is missing `{fragment}`");
        }
    }

    #[test]
    fn is_registered() {
        assert!(crate::migration::Migrator::migrations()
            .into_iter()
            .any(|m| m.name() == "m20261217_000001_notification_route_filters"));
    }
}
