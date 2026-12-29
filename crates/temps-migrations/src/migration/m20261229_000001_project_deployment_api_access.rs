// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a project's deployments may do in the Temps API, and a send-only
//! telemetry token of their own.
//!
//! `project_deployment_api_access` holds a project's choice. A project without
//! a row has full access, as before, so nothing changes for the projects that
//! exist when this runs. The insert trigger records the instance's default for
//! every project created later, whichever code path creates it: full access until
//! an administrator chooses another default, and none for a default it does not
//! know.
//!
//! `deployment_tokens.managed_purpose` marks a token Temps mints for one
//! purpose: `telemetry` is the one the OTLP exporter of a deployment
//! authenticates with. One per project and environment. It is not
//! `auto_injected`, so it is never handed out as `TEMPS_API_TOKEN`.
//! `telemetry_replaced` is one that another took the place of: running
//! deployments still send with it, and it may do nothing else either.
//! `api_replaced` is an injected token another took the place of: it still is
//! the `TEMPS_API_TOKEN` of running deployments and follows the project's choice.
//!
//! `down` deletes the telemetry tokens along with the column. Kept, they would
//! look like the deploy pipeline's own API token to the backfill of
//! `m20261222_000001` if that one is reverted and applied again. A running
//! deployment then sends no telemetry until it is deployed again.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "
                CREATE TABLE IF NOT EXISTS project_deployment_api_access (
                    project_id integer PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
                    mode text NOT NULL CHECK (mode IN ('none', 'features', 'full')),
                    features jsonb NOT NULL DEFAULT '[]'::jsonb,
                    updated_at timestamptz NOT NULL DEFAULT now()
                );

                ALTER TABLE deployment_tokens
                    ADD COLUMN IF NOT EXISTS managed_purpose text;

                CREATE UNIQUE INDEX IF NOT EXISTS idx_deployment_tokens_one_managed_per_scope
                    ON deployment_tokens
                        (project_id, COALESCE(environment_id, 0), managed_purpose)
                    WHERE managed_purpose = 'telemetry';

                CREATE OR REPLACE FUNCTION set_new_project_deployment_api_access()
                RETURNS trigger LANGUAGE plpgsql SET search_path = pg_catalog AS $$
                BEGIN
                    EXECUTE format(
                        'INSERT INTO %1$I.project_deployment_api_access (project_id, mode)
                         SELECT $1, CASE WHEN chosen.mode IS NULL THEN ''full''
                                         WHEN chosen.mode IN (''features'', ''full'')
                                         THEN chosen.mode ELSE ''none'' END
                         FROM (SELECT (SELECT data::jsonb ->> ''default_deployment_api_access''
                                       FROM %1$I.settings WHERE id = 1) AS mode) AS chosen
                         ON CONFLICT (project_id) DO NOTHING',
                        TG_TABLE_SCHEMA
                    ) USING NEW.id;
                    RETURN NEW;
                END;
                $$;

                DROP TRIGGER IF EXISTS new_project_deployment_api_access ON projects;
                CREATE TRIGGER new_project_deployment_api_access
                    AFTER INSERT ON projects FOR EACH ROW
                    EXECUTE FUNCTION set_new_project_deployment_api_access();
                ",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "
                DROP TRIGGER IF EXISTS new_project_deployment_api_access ON projects;
                DROP FUNCTION IF EXISTS set_new_project_deployment_api_access();
                DROP TABLE IF EXISTS project_deployment_api_access;
                DO $$
                BEGIN
                    IF EXISTS (
                        SELECT 1 FROM information_schema.columns
                        WHERE table_schema = current_schema()
                          AND table_name = 'deployment_tokens'
                          AND column_name = 'managed_purpose'
                    ) THEN
                        DELETE FROM deployment_tokens
                        WHERE managed_purpose IN ('telemetry', 'telemetry_replaced');
                    END IF;
                END $$;
                DROP INDEX IF EXISTS idx_deployment_tokens_one_managed_per_scope;
                ALTER TABLE deployment_tokens DROP COLUMN IF EXISTS managed_purpose;
                ",
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    async fn modes(db: &impl ConnectionTrait) -> Vec<(i32, String)> {
        db.query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT project_id, mode FROM project_deployment_api_access ORDER BY project_id",
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get("", "project_id").unwrap(),
                row.try_get("", "mode").unwrap(),
            )
        })
        .collect()
    }

    /// Projects that exist get no row, which is full access, and keep their
    /// tokens as they are. Every new one follows the instance's default, which
    /// is full access with no settings stored and with settings from before the
    /// default existed, and none with one this release does not know. Applying it twice
    /// changes nothing, and `down` takes the telemetry tokens with it and
    /// leaves the others.
    #[tokio::test]
    async fn only_new_projects_follow_the_default_and_down_keeps_other_tokens() {
        if !temps_test_utils::docker_available().await {
            eprintln!("Skipping deployment API access migration test: Docker unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE projects (id integer PRIMARY KEY);
             CREATE TABLE settings (id integer PRIMARY KEY, data json NOT NULL);
             CREATE TABLE deployment_tokens
                 (id integer PRIMARY KEY, project_id integer, environment_id integer);
             INSERT INTO projects (id) VALUES (10);
             INSERT INTO deployment_tokens VALUES (1, 10, 5);",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        db.execute_unprepared("INSERT INTO projects (id) VALUES (20)")
            .await
            .unwrap();
        assert_eq!(modes(db.as_ref()).await, [(20, "full".to_string())]);

        db.execute_unprepared(
            r#"INSERT INTO settings VALUES (1, '{"preview_domain":"localho.st"}');
               INSERT INTO projects (id) VALUES (25);
               UPDATE settings SET data = '{"default_deployment_api_access":"features"}';
               INSERT INTO projects (id) VALUES (30);
               UPDATE settings SET data = '{"default_deployment_api_access":"none"}';
               INSERT INTO projects (id) VALUES (40);
               UPDATE settings SET data = '{"default_deployment_api_access":"full"}';
               INSERT INTO projects (id) VALUES (50);
               UPDATE settings SET data = '{"default_deployment_api_access":"later"}';
               INSERT INTO projects (id) VALUES (60);"#,
        )
        .await
        .unwrap();
        let expected: Vec<(i32, String)> = [
            (20, "full"),
            (25, "full"),
            (30, "features"),
            (40, "none"),
            (50, "full"),
            (60, "none"),
        ]
        .map(|(id, mode)| (id, mode.to_string()))
        .into();
        assert_eq!(modes(db.as_ref()).await, expected);

        db.execute_unprepared(
            "INSERT INTO deployment_tokens (id, project_id, environment_id, managed_purpose)
             VALUES (2, 10, 5, 'telemetry')",
        )
        .await
        .unwrap();
        assert!(
            db.execute_unprepared(
                "INSERT INTO deployment_tokens (id, project_id, environment_id, managed_purpose)
                 VALUES (3, 10, 5, 'telemetry')",
            )
            .await
            .is_err(),
            "one telemetry token per environment"
        );
        db.execute_unprepared(
            "INSERT INTO deployment_tokens (id, project_id, environment_id, managed_purpose)
             VALUES (4, 10, 5, 'telemetry_replaced'), (5, 10, 5, 'telemetry_replaced'),
                    (6, 10, 5, 'api_replaced')",
        )
        .await
        .expect("any number that were replaced");

        Migration.up(&manager).await.unwrap();
        assert_eq!(modes(db.as_ref()).await, expected);

        Migration.down(&manager).await.unwrap();
        let left: Vec<i32> = db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT id FROM deployment_tokens ORDER BY id",
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get("", "id").unwrap())
            .collect();
        assert_eq!(left, vec![1, 6], "running deployments still use token 6");
        Migration.down(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
    }

    /// An upgrade of an installation in use: its projects and the tokens their
    /// apps hold are byte for byte what they were, and a project created
    /// afterwards has the same access unless the default is changed.
    #[tokio::test]
    async fn an_upgrade_leaves_every_existing_project_its_access() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping deployment API access upgrade test: Docker unavailable");
            return;
        }
        // A database of its own, taken back to where the previous release left
        // it: a schema beside other tests' shares their extensions.
        let test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        Migration
            .down(&SchemaManager::new(db.as_ref()))
            .await
            .unwrap();
        db.execute_unprepared(&format!(
            "DELETE FROM seaql_migrations WHERE version = '{}';",
            Migration.name()
        ))
        .await
        .unwrap();
        let add_project = |id: i32| {
            format!(
                "INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch,
                                       preset, slug, created_at, updated_at)
                 VALUES ({id}, 'App {id}', 'repo', 'owner', '/', 'main', 'nodejs', 'app-{id}',
                         now(), now());"
            )
        };
        db.execute_unprepared(&format!(
            r#"{}{}
               INSERT INTO settings (id, data, created_at, updated_at)
               VALUES (1, '{{"preview_domain":"localho.st"}}', now(), now())
               ON CONFLICT (id) DO UPDATE SET data = excluded.data;
               INSERT INTO deployment_tokens
                   (id, project_id, name, token_hash, token_prefix, permissions, is_active,
                    auto_injected, created_at, updated_at)
               VALUES (1, 10, 'default', 'hash-1', 'dt_aaaaa', '["*"]', true, true, now(), now()),
                      (2, 11, 'narrowed', 'hash-2', 'dt_bbbbb', '["flags:read"]', true, true,
                       now(), now()),
                      (3, 11, 'mine', 'hash-3', 'dt_ccccc', '["*"]', false, false, now(), now());"#,
            add_project(10),
            add_project(11),
        ))
        .await
        .unwrap();
        let tokens = || async {
            db.query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT jsonb_agg(to_jsonb(t) - 'managed_purpose' ORDER BY id)::text AS tokens
                 FROM deployment_tokens t",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<String>("", "tokens")
            .unwrap()
        };
        let held = tokens().await;

        crate::Migrator::up(db.as_ref(), None).await.unwrap();
        assert_eq!(tokens().await, held);
        assert_eq!(modes(db.as_ref()).await, [], "no row is full access");

        db.execute_unprepared(&add_project(12)).await.unwrap();
        assert_eq!(modes(db.as_ref()).await, [(12, "full".to_string())]);
        assert_eq!(tokens().await, held);
    }
}
