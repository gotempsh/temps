// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Restrict an API key to the source addresses it may be used from
//! (ADR-137).
//!
//! Adds `api_keys.allowed_cidrs`: the IPv4/IPv6 networks a request
//! presenting the key must come from. `NULL` means no restriction, which is
//! what every existing key reads, so the migration changes no behaviour and
//! needs no backfill. A stored list is never empty (an empty list would
//! read as "nowhere") and holds at most 32 networks, since it is checked on
//! every request the key authenticates.
//!
//! Additive: the previous binary ignores the column.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub const UP_SQL: &str = r#"
ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS allowed_cidrs text[];
ALTER TABLE api_keys DROP CONSTRAINT IF EXISTS api_keys_allowed_cidrs_size;
ALTER TABLE api_keys
    ADD CONSTRAINT api_keys_allowed_cidrs_size
        CHECK (allowed_cidrs IS NULL OR cardinality(allowed_cidrs) BETWEEN 1 AND 32);
"#;

pub const DOWN_SQL: &str = r#"
ALTER TABLE api_keys DROP CONSTRAINT IF EXISTS api_keys_allowed_cidrs_size;
ALTER TABLE api_keys DROP COLUMN IF EXISTS allowed_cidrs;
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
            .any(|n| n == "m20261222_000005_api_key_allowed_cidrs"));
    }

    #[tokio::test]
    async fn existing_keys_stay_unrestricted_and_a_list_is_bounded() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping API key allowed CIDRs migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE api_keys(id integer PRIMARY KEY, user_id integer NOT NULL);
             INSERT INTO api_keys VALUES (1, 7), (2, 8)",
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();

        let list = |id: i32| {
            let db = db.clone();
            async move {
                db.query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    format!("SELECT allowed_cidrs FROM api_keys WHERE id = {id}"),
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get::<Option<Vec<String>>>("", "allowed_cidrs")
                .unwrap()
            }
        };
        assert_eq!(list(1).await, None, "an existing key has no restriction");

        db.execute_unprepared(
            "UPDATE api_keys SET allowed_cidrs = ARRAY['203.0.113.0/24', '2001:db8::/32'] \
             WHERE id = 1",
        )
        .await
        .unwrap();
        assert_eq!(
            list(1).await,
            Some(vec!["203.0.113.0/24".to_string(), "2001:db8::/32".to_string()])
        );
        assert_eq!(list(2).await, None, "another key is untouched");

        assert!(
            db.execute_unprepared("UPDATE api_keys SET allowed_cidrs = '{}' WHERE id = 2")
                .await
                .is_err(),
            "an empty list is refused: it would allow no source at all"
        );
        assert!(
            db.execute_unprepared(
                "UPDATE api_keys SET allowed_cidrs = \
                 (SELECT array_agg('10.0.' || n || '.0/24') FROM generate_series(1, 33) AS n) \
                 WHERE id = 2",
            )
            .await
            .is_err(),
            "more than 32 networks is refused"
        );

        Migration.down(&manager).await.unwrap();
        assert!(!manager.has_column("api_keys", "allowed_cidrs").await.unwrap());
    }
}
