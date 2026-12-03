// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Labels a node asks for, apart from the ones it has (ADR-124).
//!
//! `nodes.labels` used to follow whatever the node's heartbeat reported.
//! `reported_labels` holds what it reports instead, until an operator approves
//! it; `NULL` is a node that reports the labels it has. Existing nodes keep the
//! labels they carry, so nothing is rescheduled by the upgrade. An older binary
//! does not read the column and goes back to following the heartbeat.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE nodes ADD COLUMN IF NOT EXISTS reported_labels jsonb")
            .await?;
        Ok(())
    }

    /// A node still reporting other labels asks for them again on its next
    /// heartbeat, so nothing is lost.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("ALTER TABLE nodes DROP COLUMN IF EXISTS reported_labels")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, Statement};

    #[tokio::test]
    async fn existing_nodes_keep_their_labels_and_ask_for_none() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping nodes reported_labels migration: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            r#"CREATE TABLE nodes (id SERIAL PRIMARY KEY, labels jsonb NOT NULL DEFAULT '{}');
               INSERT INTO nodes (labels) VALUES ('{"region":"eu"}');"#,
        )
        .await
        .unwrap();

        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
        let row = db
            .query_one(Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT labels->>'region' AS region, reported_labels::text AS reported \
                 FROM nodes WHERE id = 1",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<String>("", "region").unwrap(), "eu");
        assert_eq!(
            row.try_get::<Option<String>>("", "reported").unwrap(),
            None
        );

        Migration.down(&manager).await.unwrap();
        Migration.down(&manager).await.unwrap();
        assert!(db
            .execute_unprepared("SELECT reported_labels FROM nodes")
            .await
            .is_err());
        test.cleanup().await;
    }
}
