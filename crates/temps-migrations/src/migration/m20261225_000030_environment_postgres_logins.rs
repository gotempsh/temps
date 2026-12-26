// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! PostgreSQL logins that belong to one environment instead of its project.
//!
//! No environment has a settings row after the upgrade, so every deployment
//! keeps the credentials its project uses.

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
                CREATE TABLE IF NOT EXISTS environment_postgres_login_settings (
                    environment_id integer PRIMARY KEY REFERENCES environments(id) ON DELETE CASCADE,
                    enabled boolean NOT NULL,
                    legacy_databases jsonb NOT NULL DEFAULT '{}'::jsonb,
                    changed_at timestamptz NOT NULL DEFAULT now()
                );

                -- No foreign key on the environment. Its login still owns the
                -- database after the environment is deleted, and an
                -- environment created again under the same name needs this
                -- record to prove the database belongs to the project.
                CREATE TABLE IF NOT EXISTS environment_postgres_logins (
                    id uuid PRIMARY KEY,
                    project_id integer NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                    environment_id integer NOT NULL,
                    service_id integer NOT NULL REFERENCES external_services(id) ON DELETE CASCADE,
                    password_encrypted text NOT NULL,
                    UNIQUE (environment_id, service_id)
                );

                CREATE INDEX IF NOT EXISTS idx_environment_postgres_logins_service_project
                    ON environment_postgres_logins (service_id, project_id);
                CREATE INDEX IF NOT EXISTS idx_environment_postgres_logins_project_id
                    ON environment_postgres_logins (project_id);

                -- No foreign key here either. A switch still has to be
                -- finished on the database server when its environment goes.
                CREATE TABLE IF NOT EXISTS postgres_login_handovers (
                    service_id integer NOT NULL REFERENCES external_services(id) ON DELETE CASCADE,
                    environment_id integer NOT NULL,
                    database_name text NOT NULL,
                    previous_login uuid NOT NULL,
                    current_login uuid,
                    switched_at timestamptz NOT NULL,
                    recorded_at timestamptz NOT NULL DEFAULT now(),
                    PRIMARY KEY (service_id, environment_id, database_name)
                );

                CREATE INDEX IF NOT EXISTS idx_postgres_login_handovers_environment_id
                    ON postgres_login_handovers (environment_id);
                ",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let in_use = db
            .query_one(sea_orm_migration::sea_orm::Statement::from_string(
                db.get_database_backend(),
                "SELECT EXISTS (SELECT 1 FROM environment_postgres_logins)
                    OR EXISTS (SELECT 1 FROM postgres_login_handovers) AS in_use",
            ))
            .await?
            .ok_or_else(|| {
                DbErr::Custom("Could not check for environment PostgreSQL logins".into())
            })?
            .try_get::<bool>("", "in_use")?;
        if in_use {
            return Err(DbErr::Custom(
                "Environment PostgreSQL logins have been allocated and may own databases, or still have access to end. Retain their tables when rolling back the application.".into(),
            ));
        }
        db.execute_unprepared(
            "
            DROP TABLE IF EXISTS postgres_login_handovers;
            DROP TABLE IF EXISTS environment_postgres_logins;
            DROP TABLE IF EXISTS environment_postgres_login_settings;
            ",
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_upgrade_switches_no_environment_and_a_rollback_keeps_used_credentials() {
        if !temps_test_utils::docker_available().await {
            eprintln!("Skipping environment login migration test: Docker unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE projects (id integer PRIMARY KEY);
             CREATE TABLE environments (id integer PRIMARY KEY);
             CREATE TABLE external_services (id integer PRIMARY KEY);
             INSERT INTO projects (id) VALUES (10);
             INSERT INTO environments (id) VALUES (20);
             INSERT INTO external_services (id) VALUES (30);",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        // Safe to run again.
        Migration.up(&manager).await.unwrap();
        let settings = db
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT environment_id FROM environment_postgres_login_settings",
            ))
            .await
            .unwrap();
        assert!(settings.is_empty());

        db.execute_unprepared(
            "INSERT INTO environment_postgres_logins
                (id, project_id, environment_id, service_id, password_encrypted)
             VALUES ('00000000-0000-0000-0000-000000000001', 10, 20, 30, 'encrypted-test-value');
             DELETE FROM environments WHERE id = 20;",
        )
        .await
        .unwrap();
        // The login outlives its environment, and blocks a rollback that
        // would lose the password of a role that may own a database.
        assert!(Migration.down(&manager).await.is_err());
        // So does access that was not ended yet, whose login goes with its
        // project.
        db.execute_unprepared(
            "DELETE FROM environment_postgres_logins;
             INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, switched_at)
             VALUES (30, 20, 'shop', '00000000-0000-0000-0000-000000000001', now());",
        )
        .await
        .unwrap();
        assert!(Migration.down(&manager).await.is_err());
        db.execute_unprepared("DELETE FROM postgres_login_handovers")
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
    }
}
