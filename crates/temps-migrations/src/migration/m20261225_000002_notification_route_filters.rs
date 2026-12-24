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
//! `filtered_enabled` holds whether a route with a project or source filter
//! is enabled; such a route always keeps `enabled = FALSE`. A binary from
//! before this migration reads only `enabled` and ignores the filters, so on
//! this schema (a binary-only rollback) it sees every filtered route as
//! disabled and never forwards other projects' or kinds' notifications
//! through it. A route without filters keeps using `enabled` exactly as
//! before, so that binary keeps delivering through it.
//!
//! That binary can also be asked to enable such a route (`routes update
//! --enabled true`), and it would then forward every project's and kind's
//! notifications through it. The `notification_routes_filtered_not_enabled`
//! CHECK refuses the write: `enabled` stays false while a route has a project
//! or source filter, whichever binary writes it. This binary never writes
//! that combination, and lifts the filters and sets `enabled` in one UPDATE.
//!
//! `down` disables any enabled route that still has a project or source
//! filter (none, while the CHECK holds), then drops the table and the
//! columns. Without the filters such a route would match on severity alone
//! and send other projects' notifications to its destinations; disabled, it
//! waits for an operator to re-enable it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub const UP_SQL: &str = r#"
ALTER TABLE notification_routes
    ADD COLUMN IF NOT EXISTS project_filter BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS sources TEXT[] NULL,
    ADD COLUMN IF NOT EXISTS filtered_enabled BOOLEAN NOT NULL DEFAULT FALSE;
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
-- `enabled` is all a binary from before this migration reads. Every existing
-- row passes: the filter columns were just added without a filter.
ALTER TABLE notification_routes DROP CONSTRAINT IF EXISTS notification_routes_filtered_not_enabled;
ALTER TABLE notification_routes
    ADD CONSTRAINT notification_routes_filtered_not_enabled
        CHECK (NOT enabled OR (NOT project_filter AND sources IS NULL));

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
UPDATE notification_routes
    SET enabled = FALSE, updated_at = NOW()
    WHERE enabled AND (project_filter OR sources IS NOT NULL);
DROP TABLE IF EXISTS notification_route_projects;
ALTER TABLE notification_routes
    DROP CONSTRAINT IF EXISTS notification_routes_filtered_not_enabled,
    DROP CONSTRAINT IF EXISTS notification_routes_sources_valid,
    DROP COLUMN IF EXISTS filtered_enabled,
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
            "ADD COLUMN IF NOT EXISTS filtered_enabled BOOLEAN NOT NULL DEFAULT FALSE",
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
    fn down_disables_filtered_routes_before_dropping_their_filters() {
        let disable = DOWN_SQL
            .find("SET enabled = FALSE")
            .expect("down must disable filtered routes");
        assert!(DOWN_SQL.contains("WHERE enabled AND (project_filter OR sources IS NOT NULL)"));
        let drop = DOWN_SQL
            .find("DROP COLUMN IF EXISTS sources")
            .expect("down drops the source filter");
        assert!(disable < drop, "routes are disabled while the filters still say which");
    }

    /// A binary from before this migration reads only `enabled`: the schema
    /// must refuse it enabling a route that has a filter it ignores.
    #[test]
    fn a_filtered_route_cannot_be_enabled_in_the_column_older_binaries_read() {
        assert!(UP_SQL.contains(
            "CHECK (NOT enabled OR (NOT project_filter AND sources IS NULL))"
        ));
        let constraint = DOWN_SQL
            .find("DROP CONSTRAINT IF EXISTS notification_routes_filtered_not_enabled")
            .expect("down drops the constraint");
        let column = DOWN_SQL
            .find("DROP COLUMN IF EXISTS project_filter")
            .expect("down drops the project filter");
        assert!(constraint < column, "the constraint goes before its columns");
    }

    #[test]
    fn down_drops_the_table_and_both_columns() {
        for fragment in [
            "DROP TABLE IF EXISTS notification_route_projects",
            "DROP COLUMN IF EXISTS sources",
            "DROP COLUMN IF EXISTS project_filter",
            "DROP COLUMN IF EXISTS filtered_enabled",
            "DROP CONSTRAINT IF EXISTS notification_routes_sources_valid",
        ] {
            assert!(DOWN_SQL.contains(fragment), "down is missing `{fragment}`");
        }
    }

    #[test]
    fn is_registered() {
        assert!(crate::migration::Migrator::migrations()
            .into_iter()
            .any(|m| m.name() == "m20261225_000002_notification_route_filters"));
    }
}
