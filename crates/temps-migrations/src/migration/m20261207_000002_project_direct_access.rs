// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Lets a project's owners share it with people directly, without an
//! instance administrator.
//!
//! - `teams.project_id`: set on the one team that holds a project's *direct*
//!   access (the people given access to that project one by one, through
//!   `/projects/{id}/access/users`). Such a team holds exactly one grant, on
//!   its own project, so the checker, the ingress gate and every other reader
//!   of `team_members`/`project_team_access` see direct access with no change.
//!   A unique index keeps it to one team per project; `ON DELETE CASCADE`
//!   removes it with the project. NULL on every existing team: they are
//!   ordinary teams.
//! - `project_creators`: who created a project. Until a project has a grant it
//!   is open to everyone, so nobody holds a project role on it; its creator is
//!   the one person (besides instance administrators) who may then share it
//!   and so restrict it. A table rather than a `projects` column keeps the
//!   project row (built by hand in many tests and readers) unchanged.
//!
//! Backfill: projects created before this release get their creator from the
//! earliest `PROJECT_CREATED` audit row naming them, when that user still
//! exists. Projects with no such row have no recorded creator, and only an
//! instance administrator can give them their first grant, as before.
//!
//! `down` drops both. Teams that held direct access stay as ordinary teams
//! with their members and grant, so nobody loses access by a rollback; the
//! next `up` binds them to their projects again (`REBIND_DIRECT_ACCESS_TEAMS_SQL`),
//! so their members stay manageable.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE teams ADD COLUMN IF NOT EXISTS project_id integer NULL \
             REFERENCES projects(id) ON DELETE CASCADE",
        )
        .await?;
        db.execute_unprepared(REBIND_DIRECT_ACCESS_TEAMS_SQL).await?;
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_teams_project_id \
             ON teams (project_id) WHERE project_id IS NOT NULL",
        )
        .await?;
        db.execute_unprepared(
            "CREATE TABLE IF NOT EXISTS project_creators (
                project_id integer PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
                user_id integer NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                created_at timestamptz NOT NULL DEFAULT now()
            )",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS idx_project_creators_user_id \
             ON project_creators (user_id)",
        )
        .await?;
        db.execute_unprepared(BACKFILL_CREATORS_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("DROP TABLE IF EXISTS project_creators")
            .await?;
        db.execute_unprepared("DROP INDEX IF EXISTS idx_teams_project_id")
            .await?;
        db.execute_unprepared("ALTER TABLE teams DROP COLUMN IF EXISTS project_id")
            .await?;
        Ok(())
    }
}

/// After a rollback and a new upgrade: binds each team this feature created
/// back to its project. Only a team with the slug and description the
/// direct-access service gives it, whose grants are all `owner` on that one
/// project, and only where the project exists and has no bound team yet; one
/// per project. An ordinary team that merely shares the slug keeps
/// `project_id` NULL. On a first upgrade no team matches.
const REBIND_DIRECT_ACCESS_TEAMS_SQL: &str = r#"
UPDATE teams t
SET project_id = m.project_id
FROM (
    SELECT DISTINCT ON (c.project_id) c.id, c.project_id
    FROM (
        SELECT
            id,
            substring(slug FROM '^project-([0-9]{1,9})-direct-access(?:-[0-9]+)?$')::integer
                AS project_id
        FROM teams
        WHERE project_id IS NULL
          AND slug ~ '^project-[0-9]{1,9}-direct-access(-[0-9]+)?$'
          AND description LIKE 'People given access to project % directly by its owners.%'
    ) c
    JOIN projects p ON p.id = c.project_id
    WHERE NOT EXISTS (
        SELECT 1 FROM project_team_access a
        WHERE a.team_id = c.id AND (a.project_id <> c.project_id OR a.role <> 'owner')
    )
      AND NOT EXISTS (SELECT 1 FROM teams o WHERE o.project_id = c.project_id)
    ORDER BY c.project_id, c.id
) m
WHERE t.id = m.id
"#;

/// The earliest `PROJECT_CREATED` audit row per live project and user.
///
/// Read through `temps_audit_json`, which answers NULL for a payload that is
/// not JSON, so one malformed historical row cannot fail the migration; and
/// the id must look like an integer before it is cast.
const BACKFILL_CREATORS_SQL: &str = r#"
INSERT INTO project_creators (project_id, user_id, created_at)
SELECT DISTINCT ON (a.project_id) a.project_id, a.user_id, a.created_at
FROM (
    SELECT
        CASE WHEN temps_audit_json(data)->>'project_id' ~ '^[0-9]{1,9}$'
             THEN (temps_audit_json(data)->>'project_id')::integer
        END AS project_id,
        user_id,
        created_at,
        id
    FROM audit_logs
    WHERE operation_type = 'PROJECT_CREATED' AND user_id IS NOT NULL
) a
JOIN projects p ON p.id = a.project_id
JOIN users u ON u.id = a.user_id
WHERE a.project_id IS NOT NULL
ORDER BY a.project_id, a.created_at, a.id
ON CONFLICT (project_id) DO NOTHING
"#;
