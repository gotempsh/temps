// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long one node keeps serving public traffic without the control plane.
//!
//! An ingress node serves its last snapshot for a lease the control plane
//! grants with every sync (ADR-080 D7, ADR-119 D4). `public_ingress_lease_secs`
//! is that lease for one node, in seconds; `NULL` is the default the control
//! plane already sends, seven days. Existing nodes get `NULL`, so they keep
//! what they have, and an older binary that does not read the column sends
//! the default.
//!
//! The bounds are the ones every agent applies to what it is sent
//! (`temps_core::worker_ingress`): five minutes to thirty days.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE nodes \
                 ADD COLUMN IF NOT EXISTS public_ingress_lease_secs integer \
                 CONSTRAINT nodes_public_ingress_lease_secs_range \
                 CHECK (public_ingress_lease_secs BETWEEN 300 AND 2592000)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // A lease is the operator's own choice and nothing else records it.
        // Without the column every node goes back to seven days, so a node
        // set to stop within minutes of losing the control plane would keep
        // serving for a week, silently. Refused while any node has one.
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}

const DOWN: &str = r#"
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'nodes' AND column_name = 'public_ingress_lease_secs'
    ) THEN
        LOCK TABLE nodes IN ACCESS EXCLUSIVE MODE;
        IF EXISTS (SELECT 1 FROM nodes WHERE public_ingress_lease_secs IS NOT NULL) THEN
            RAISE EXCEPTION 'Cannot drop nodes.public_ingress_lease_secs while nodes have their own ingress lease: they would go back to the seven-day default. Set those nodes back to the default lease before downgrading';
        END IF;
        ALTER TABLE nodes DROP COLUMN IF EXISTS public_ingress_lease_secs;
    END IF;
END $$;
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

    async fn lease(db: &DatabaseConnection, id: i32) -> Option<i32> {
        db.query_one(Statement::from_string(
            sea_orm::DbBackend::Postgres,
            format!("SELECT public_ingress_lease_secs AS lease FROM nodes WHERE id = {id}"),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<Option<i32>>("", "lease")
        .unwrap()
    }

    #[tokio::test]
    async fn existing_nodes_keep_the_default_and_down_keeps_a_lease_someone_chose() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping nodes public_ingress_lease_secs migration: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE nodes (
                 id SERIAL PRIMARY KEY,
                 name TEXT NOT NULL
             );
             INSERT INTO nodes (name) VALUES ('ingress-a');",
        )
        .await
        .unwrap();

        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        // Idempotent.
        Migration.up(&manager).await.unwrap();
        // A node from before keeps the default.
        assert_eq!(lease(&db, 1).await, None);
        // An older binary inserts without the column.
        db.execute_unprepared("INSERT INTO nodes (name) VALUES ('ingress-b')")
            .await
            .unwrap();
        assert_eq!(lease(&db, 2).await, None);

        // Only what an agent would apply unchanged can be stored.
        for out_of_range in [0, 299, 2_592_001] {
            assert!(
                db.execute_unprepared(&format!(
                    "UPDATE nodes SET public_ingress_lease_secs = {out_of_range} WHERE id = 2"
                ))
                .await
                .is_err(),
                "{out_of_range} seconds was stored"
            );
        }
        for in_range in [300, 2_592_000] {
            db.execute_unprepared(&format!(
                "UPDATE nodes SET public_ingress_lease_secs = {in_range} WHERE id = 2"
            ))
            .await
            .unwrap();
            assert_eq!(lease(&db, 2).await, Some(in_range));
        }

        // Down refuses while a lease would be lost, and changes nothing.
        let refused = Migration.down(&manager).await.expect_err("a lease is set");
        assert!(refused.to_string().contains("ingress lease"), "{refused}");
        assert_eq!(lease(&db, 2).await, Some(2_592_000));

        db.execute_unprepared("UPDATE nodes SET public_ingress_lease_secs = NULL")
            .await
            .unwrap();
        Migration.down(&manager).await.unwrap();
        // Idempotent, and the column is gone.
        Migration.down(&manager).await.unwrap();
        assert!(db
            .execute_unprepared("SELECT public_ingress_lease_secs FROM nodes")
            .await
            .is_err());
        test.cleanup().await;
    }
}
