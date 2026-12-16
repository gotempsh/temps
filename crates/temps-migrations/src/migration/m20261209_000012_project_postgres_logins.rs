// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Credential policy for project deployments using managed PostgreSQL.
//!
//! A project without a settings row uses the existing service credentials.
//! The insert trigger records the new default for future projects without
//! backfilling existing ones or depending on which code path created them.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "
                CREATE TABLE IF NOT EXISTS project_postgres_login_settings (
                    project_id integer PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
                    enabled boolean NOT NULL,
                    legacy_databases jsonb NOT NULL DEFAULT '{}'::jsonb
                );

                CREATE TABLE IF NOT EXISTS project_postgres_logins (
                    id uuid PRIMARY KEY,
                    project_id integer NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                    service_id integer NOT NULL REFERENCES external_services(id) ON DELETE CASCADE,
                    password_encrypted text NOT NULL,
                    UNIQUE (project_id, service_id)
                );

                CREATE INDEX IF NOT EXISTS idx_project_postgres_logins_service_id
                    ON project_postgres_logins (service_id);

                ALTER TABLE service_members
                    ADD COLUMN IF NOT EXISTS project_login_guard_container_id text;

                CREATE OR REPLACE FUNCTION set_new_project_postgres_login_default()
                RETURNS trigger LANGUAGE plpgsql SET search_path = pg_catalog AS $$
                BEGIN
                    EXECUTE format(
                        'INSERT INTO %I.project_postgres_login_settings
                            (project_id, enabled)
                         VALUES ($1, true) ON CONFLICT (project_id) DO NOTHING',
                        TG_TABLE_SCHEMA
                    ) USING NEW.id;
                    RETURN NEW;
                END;
                $$;

                DROP TRIGGER IF EXISTS new_project_postgres_login_default ON projects;
                CREATE TRIGGER new_project_postgres_login_default
                    AFTER INSERT ON projects FOR EACH ROW
                    EXECUTE FUNCTION set_new_project_postgres_login_default();
                ",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let has_credentials = db
            .query_one(sea_orm_migration::sea_orm::Statement::from_string(
                db.get_database_backend(),
                "SELECT EXISTS (SELECT 1 FROM project_postgres_logins) AS has_credentials",
            ))
            .await?
            .ok_or_else(|| DbErr::Custom("Could not check for active PostgreSQL logins".into()))?
            .try_get::<bool>("", "has_credentials")?;
        if has_credentials {
            return Err(DbErr::Custom(
                "Project PostgreSQL logins have been allocated. Retain the credential tables when rolling back the application.".into(),
            ));
        }
        db.execute_unprepared(
            "
            DROP TRIGGER IF EXISTS new_project_postgres_login_default ON projects;
            DROP FUNCTION IF EXISTS set_new_project_postgres_login_default();
            DROP TABLE IF EXISTS project_postgres_logins;
            DROP TABLE IF EXISTS project_postgres_login_settings;
            ALTER TABLE service_members DROP COLUMN IF EXISTS project_login_guard_container_id;
            ",
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, Statement};

    #[tokio::test]
    async fn scoped_logins_default_on_only_for_projects_created_after_migration() {
        if !temps_test_utils::docker_available().await {
            eprintln!("Skipping project login migration test: Docker unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE projects (id integer PRIMARY KEY);
             CREATE TABLE external_services (id integer PRIMARY KEY);
             CREATE TABLE service_members (id integer PRIMARY KEY, container_id text);
             INSERT INTO projects (id) VALUES (10);
             INSERT INTO service_members (id, container_id) VALUES (1, 'existing-container');",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        let member = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT container_id, project_login_guard_container_id FROM service_members WHERE id = 1",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            member.try_get::<String>("", "container_id").unwrap(),
            "existing-container"
        );
        assert!(member
            .try_get::<Option<String>>("", "project_login_guard_container_id")
            .unwrap()
            .is_none());
        db.execute_unprepared("INSERT INTO projects (id) VALUES (20)")
            .await
            .unwrap();

        let rows = db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT project_id, enabled FROM project_postgres_login_settings",
            ))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].try_get::<i32>("", "project_id").unwrap(), 20);
        assert!(rows[0].try_get::<bool>("", "enabled").unwrap());

        db.execute_unprepared(
            "INSERT INTO external_services (id) VALUES (30);
             INSERT INTO project_postgres_logins (id, project_id, service_id, password_encrypted)
             VALUES ('00000000-0000-0000-0000-000000000001', 20, 30, 'encrypted-test-value');",
        )
        .await
        .unwrap();
        assert!(Migration.down(&manager).await.is_err());
        db.execute_unprepared("DELETE FROM project_postgres_logins")
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared("INSERT INTO projects (id) VALUES (30)")
            .await
            .unwrap();
    }
}
