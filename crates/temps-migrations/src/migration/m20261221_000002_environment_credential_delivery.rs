// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How an environment's deployments receive credentials (ADR-137).
//!
//! Adds `environments.credential_delivery`:
//!
//! - `env` (the default): every variable is part of the container's
//!   configured environment, as before this column existed.
//! - `file`: variables that hold a credential are delivered only as files
//!   under `/run/secrets`, the way declared secrets already are, and are
//!   absent from the configured environment.
//!
//! It lives on the environment's own row, so an operator moves one
//! environment at a time through the API, the change is audit-logged by
//! that write and it survives redeploys.
//!
//! Every existing environment reads `env`, so the migration changes no
//! behaviour. Additive: the previous binary ignores the column. The check
//! constraint lists the modes this release implements; a later mode is
//! added by replacing the constraint.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub const UP_SQL: &str = r#"
ALTER TABLE environments
    ADD COLUMN IF NOT EXISTS credential_delivery TEXT NOT NULL DEFAULT 'env';
ALTER TABLE environments
    DROP CONSTRAINT IF EXISTS environments_credential_delivery_valid;
ALTER TABLE environments
    ADD CONSTRAINT environments_credential_delivery_valid
        CHECK (credential_delivery IN ('env', 'file'));
"#;

pub const DOWN_SQL: &str = r#"
ALTER TABLE environments
    DROP CONSTRAINT IF EXISTS environments_credential_delivery_valid;
ALTER TABLE environments DROP COLUMN IF EXISTS credential_delivery;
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
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    #[test]
    fn is_registered() {
        let names: Vec<String> = crate::migration::Migrator::migrations()
            .into_iter()
            .map(|m| m.name().to_string())
            .collect();
        assert!(names
            .iter()
            .any(|n| n == "m20261221_000002_environment_credential_delivery"));
    }

    #[tokio::test]
    async fn existing_environments_keep_env_delivery_and_unknown_modes_are_refused() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping environment credential delivery migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE environments(id integer PRIMARY KEY, name text NOT NULL);
             INSERT INTO environments VALUES (1, 'production')",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        // Applying it twice is harmless.
        Migration.up(&manager).await.unwrap();

        let mode = |id: i32| {
            let db = db.clone();
            async move {
                db.query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    format!("SELECT credential_delivery FROM environments WHERE id = {id}"),
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get::<String>("", "credential_delivery")
                .unwrap()
            }
        };
        assert_eq!(mode(1).await, "env", "an existing environment is unchanged");

        db.execute_unprepared("INSERT INTO environments VALUES (2, 'staging')")
            .await
            .unwrap();
        assert_eq!(mode(2).await, "env", "a new environment defaults to env");

        db.execute_unprepared("UPDATE environments SET credential_delivery = 'file' WHERE id = 2")
            .await
            .unwrap();
        assert_eq!(mode(2).await, "file");
        assert_eq!(mode(1).await, "env", "the other environment is untouched");

        assert!(
            db.execute_unprepared(
                "UPDATE environments SET credential_delivery = 'elsewhere' WHERE id = 1"
            )
            .await
            .is_err(),
            "a mode this release does not implement is refused by the database"
        );

        Migration.down(&manager).await.unwrap();
        assert!(!manager
            .has_column("environments", "credential_delivery")
            .await
            .unwrap());
    }
}
