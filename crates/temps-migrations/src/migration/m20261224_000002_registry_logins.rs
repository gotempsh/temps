// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Logins to container registries.
//!
//! - `registry_logins`: one account at one registry. `password_encrypted` is
//!   only ever ciphertext. `from_settings` marks the row that mirrors the
//!   single login kept in the settings document until now; the server fills
//!   it at startup, because a migration has no encryption key.
//! - `registry_login_projects`: the projects a login is limited to.
//!   `all_projects` says whether it is limited at all, so deleting the last
//!   project of a limited login leaves it serving nobody instead of everybody.
//!
//! The unique indexes make the choice of a login unambiguous: at most one
//! enabled login per registry serves every project, and a project is listed
//! by at most one login per registry.
//!
//! The previous binary ignores both tables and keeps reading the settings
//! document, which this release still writes. `down` drops the tables.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = r#"
CREATE TABLE IF NOT EXISTS registry_logins (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    registry TEXT NOT NULL,
    plain_http BOOLEAN NOT NULL DEFAULT false,
    username TEXT NOT NULL,
    password_encrypted TEXT NOT NULL,
    enabled BOOLEAN NOT NULL DEFAULT true,
    all_projects BOOLEAN NOT NULL DEFAULT true,
    from_settings BOOLEAN NOT NULL DEFAULT false,
    expires_at TIMESTAMPTZ NULL,
    check_status TEXT NOT NULL DEFAULT 'unchecked',
    check_detail TEXT NULL,
    checked_at TIMESTAMPTZ NULL,
    revision INTEGER NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS registry_logins_every_project
    ON registry_logins (registry) WHERE all_projects AND enabled;
CREATE UNIQUE INDEX IF NOT EXISTS registry_logins_from_settings
    ON registry_logins (from_settings) WHERE from_settings;
CREATE TABLE IF NOT EXISTS registry_login_projects (
    registry_login_id INTEGER NOT NULL REFERENCES registry_logins(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    registry TEXT NOT NULL,
    PRIMARY KEY (registry_login_id, project_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS registry_login_projects_one_per_registry
    ON registry_login_projects (project_id, registry);
"#;

const DOWN: &str = r#"
DROP TABLE IF EXISTS registry_login_projects;
DROP TABLE IF EXISTS registry_logins;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}
