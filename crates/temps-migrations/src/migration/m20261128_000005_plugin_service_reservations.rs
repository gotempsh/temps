// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A service can be set aside for a plugin before it is first deployed.
//!
//! Every deployment is handed a token for its own project
//! (`TEMPS_API_TOKEN`). The API refuses that token while the service is a
//! plugin, but a service only becomes one after its container answered as a
//! plugin, so a plugin's image would hold a working token from its first
//! start until it is added. A row here says "this service is for a plugin"
//! from before the first deployment, and the token lookup leaves the service
//! out from then on.
//!
//! A table rather than a column on `projects` or on the plugin's own row:
//! the plugin has no row yet (its name is only known once it answers), and
//! being set aside is not a setting of a service anyone edits.
//!
//! The row goes with the service (`ON DELETE CASCADE`) and outlives the user
//! who made it (`ON DELETE SET NULL`). Existing services are not set aside.
//!
//! `down` drops the table. The previous binary does not read it, and under
//! it a service that was set aside has a working token again until it is a
//! plugin.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS plugin_service_reservations ( \
                     project_id INTEGER PRIMARY KEY \
                         REFERENCES projects(id) ON DELETE CASCADE, \
                     reserved_by INTEGER NULL \
                         REFERENCES users(id) ON DELETE SET NULL, \
                     created_at TIMESTAMPTZ NOT NULL DEFAULT now() \
                 )",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS plugin_service_reservations")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, Statement};

    #[tokio::test]
    async fn a_reservation_goes_with_its_service_and_outlives_who_made_it() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping plugin service reservations migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        // The tables this one refers to, reduced to their keys.
        db.execute_unprepared(
            "CREATE TABLE users (id SERIAL PRIMARY KEY);
             INSERT INTO users DEFAULT VALUES;
             CREATE TABLE projects (id SERIAL PRIMARY KEY);
             INSERT INTO projects DEFAULT VALUES;
             INSERT INTO projects DEFAULT VALUES;",
        )
        .await
        .unwrap();

        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        // Idempotent.
        Migration.up(&manager).await.unwrap();

        let reserved = || async {
            db.query_all(Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT project_id, reserved_by FROM plugin_service_reservations \
                 ORDER BY project_id"
                    .to_string(),
            ))
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.try_get::<i32>("", "project_id").unwrap(),
                    row.try_get::<Option<i32>>("", "reserved_by").unwrap(),
                )
            })
            .collect::<Vec<_>>()
        };
        // Existing services are not set aside.
        assert!(reserved().await.is_empty());

        db.execute_unprepared(
            "INSERT INTO plugin_service_reservations (project_id, reserved_by) \
             SELECT id, (SELECT id FROM users LIMIT 1) FROM projects",
        )
        .await
        .unwrap();
        assert_eq!(reserved().await.len(), 2);
        // A service is set aside once, and only a service that exists.
        db.execute_unprepared(
            "INSERT INTO plugin_service_reservations (project_id) SELECT min(id) FROM projects",
        )
        .await
        .expect_err("a service is set aside once");
        db.execute_unprepared(
            "INSERT INTO plugin_service_reservations (project_id) VALUES (999999)",
        )
        .await
        .expect_err("a service that does not exist is refused");

        // Deleting the user keeps the reservation; deleting a service takes
        // its own with it.
        db.execute_unprepared("DELETE FROM users").await.unwrap();
        let kept = reserved().await;
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|(_, by)| by.is_none()), "{kept:?}");
        db.execute_unprepared("DELETE FROM projects WHERE id = (SELECT min(id) FROM projects)")
            .await
            .unwrap();
        assert_eq!(reserved().await.len(), 1);

        Migration.down(&manager).await.unwrap();
        // Idempotent, and the services survive.
        Migration.down(&manager).await.unwrap();
        db.execute_unprepared("SELECT 1 FROM plugin_service_reservations")
            .await
            .expect_err("the table is gone");
        let services = db
            .query_all(Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT id FROM projects".to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(services.len(), 1);
    }
}
