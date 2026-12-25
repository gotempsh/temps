// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Data keys: the keys below the installation key, so that key can be replaced
//! without losing what it protects (`temps_core::data_keys`).
//!
//! `encryption_data_keys` names each key and its purpose; the key itself is in
//! `encryption_data_key_wraps`, sealed by the installation key (or whatever
//! key provider holds it). It is a separate table because a key is sealed
//! twice while the installation key is being replaced: once for the old key
//! and once for the new. `check_value` recognizes the key, so a provider that
//! answers with another one is caught before that key is used.
//!
//! `encryption_installation` is one row with a random id of this installation.
//! Wrapped keys are bound to it, so two installations that share a provider's
//! key cannot open each other's.
//!
//! No backfill: every stored value stays readable as it is, and the control
//! plane adds the first row (the derivation key) when it starts.
//!
//! `down` refuses while a key that seals values exists, because dropping it
//! would make those values unreadable for good. The derivation key alone does
//! not stop it: until the installation key is replaced they are the same key.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS encryption_data_keys (
                     id text PRIMARY KEY CHECK (id ~ '^[a-z0-9]{1,32}$'),
                     purpose text NOT NULL,
                     check_value text NOT NULL,
                     created_at timestamptz NOT NULL DEFAULT now()
                 );
                 CREATE UNIQUE INDEX IF NOT EXISTS encryption_data_keys_one_derivation
                     ON encryption_data_keys (purpose) WHERE purpose = 'derivation';
                 CREATE TABLE IF NOT EXISTS encryption_data_key_wraps (
                     data_key_id text NOT NULL
                         REFERENCES encryption_data_keys (id) ON DELETE CASCADE,
                     key_ref text NOT NULL,
                     wrapped_key text NOT NULL,
                     created_at timestamptz NOT NULL DEFAULT now(),
                     PRIMARY KEY (data_key_id, key_ref)
                 );
                 CREATE TABLE IF NOT EXISTS encryption_installation (
                     id integer PRIMARY KEY CHECK (id = 1),
                     installation_id text NOT NULL,
                     created_at timestamptz NOT NULL DEFAULT now()
                 );
                 INSERT INTO encryption_installation (id, installation_id)
                     VALUES (1, gen_random_uuid()::text)
                     ON CONFLICT (id) DO NOTHING;",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DO $$ BEGIN
                     IF to_regclass('encryption_data_keys') IS NULL THEN
                         RETURN;
                     END IF;
                     LOCK TABLE encryption_data_keys IN ACCESS EXCLUSIVE MODE;
                     IF EXISTS (SELECT 1 FROM encryption_data_keys WHERE purpose <> 'derivation')
                     THEN
                         RAISE EXCEPTION 'cannot remove the data keys: stored values are \
                             encrypted with them and would become unreadable';
                     END IF;
                 END $$;
                 DROP TABLE IF EXISTS encryption_data_key_wraps;
                 DROP TABLE IF EXISTS encryption_data_keys;
                 DROP TABLE IF EXISTS encryption_installation;",
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_test_utils::TestDatabase;

    /// A migrated database, or `None` when there is none to use here.
    async fn migrated() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) =>
            {
                println!("Skipping: no database and no container runtime: {error:#}");
                None
            }
            Err(error) => panic!("could not migrate a test database: {error:#}"),
        }
    }

    #[tokio::test]
    async fn a_downgrade_removes_the_derivation_key_and_the_upgrade_runs_again() {
        let Some(database) = migrated().await else {
            return;
        };
        for sql in [
            "INSERT INTO encryption_data_keys (id, purpose, check_value) VALUES ('d1', 'derivation', '00')",
            "INSERT INTO encryption_data_key_wraps (data_key_id, key_ref, wrapped_key) \
             VALUES ('d1', 'local:00', 'sealed')",
        ] {
            database.execute_sql(sql).await.expect("the key is stored");
        }
        let manager = SchemaManager::new(database.connection());
        Migration.down(&manager).await.expect("the tables go");
        assert!(!manager.has_table("encryption_data_keys").await.unwrap());
        Migration.down(&manager).await.expect("twice is harmless");
        Migration.up(&manager).await.expect("the tables return");
        Migration.up(&manager).await.expect("twice is harmless");
        assert!(manager
            .has_table("encryption_data_key_wraps")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn a_downgrade_refuses_while_a_key_that_seals_values_exists() {
        let Some(database) = migrated().await else {
            return;
        };
        database
            .execute_sql(
                "INSERT INTO encryption_data_keys (id, purpose, check_value) \
                 VALUES ('c1', 'certificates', '00')",
            )
            .await
            .expect("the key is stored");
        let manager = SchemaManager::new(database.connection());
        let error = Migration
            .down(&manager)
            .await
            .expect_err("the values would be lost")
            .to_string();
        assert!(error.contains("would become unreadable"), "{error}");
        assert!(manager.has_table("encryption_data_keys").await.unwrap());
    }

    #[tokio::test]
    async fn there_is_one_derivation_key() {
        let Some(database) = migrated().await else {
            return;
        };
        let insert = |id: &str| {
            format!(
                "INSERT INTO encryption_data_keys (id, purpose, check_value) \
                 VALUES ('{id}', 'derivation', '00')"
            )
        };
        database.execute_sql(&insert("d1")).await.expect("one key");
        assert!(database.execute_sql(&insert("d2")).await.is_err());
    }

    #[tokio::test]
    async fn an_installation_has_one_id_and_keeps_it() {
        let Some(database) = migrated().await else {
            return;
        };
        let id = || async {
            let rows = database
                .query_sql("SELECT installation_id FROM encryption_installation")
                .await
                .expect("the id is read");
            assert_eq!(rows.len(), 1);
            rows[0].try_get::<String>("", "installation_id").unwrap()
        };
        let before = id().await;
        assert!(temps_core::key_provider::InstallationId::parse(&before).is_some());
        Migration
            .up(&SchemaManager::new(database.connection()))
            .await
            .expect("twice is harmless");
        assert_eq!(id().await, before);
        assert!(database
            .execute_sql("INSERT INTO encryption_installation VALUES (2, 'second')")
            .await
            .is_err());
    }
}
