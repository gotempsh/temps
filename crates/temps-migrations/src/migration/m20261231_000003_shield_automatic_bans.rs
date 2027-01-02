// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Automatic bans on what fleet learning proposes (ADR 066, D9).
//!
//! `shield_observed.status` stays the instance admin's decision. A ban the
//! platform's rule made is kept beside it, in columns of its own:
//!
//! - `banned_at`, `banned_until` and `ban_verdict`: the last ban, over once
//!   `banned_until` has passed;
//! - `offences`: how many bans in a row, which sets how long the next one is.
//!
//! Existing rows have never been banned, so no backfill is needed. The
//! previous binary reads only `status`, so after a rollback a banned row is
//! an ordinary pending proposal again and nothing keeps applying unseen.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = r#"
ALTER TABLE shield_observed
    ADD COLUMN IF NOT EXISTS banned_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS banned_until TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS ban_verdict VARCHAR(16),
    ADD COLUMN IF NOT EXISTS offences INTEGER NOT NULL DEFAULT 0;

DO $$ BEGIN
    ALTER TABLE shield_observed ADD CONSTRAINT shield_observed_ban_check
        CHECK ((banned_at IS NULL AND banned_until IS NULL AND ban_verdict IS NULL)
            OR (banned_at IS NOT NULL AND banned_until IS NOT NULL
                AND ban_verdict IS NOT NULL AND ban_verdict IN ('challenge', 'block')));
EXCEPTION WHEN duplicate_object THEN NULL;
END $$;

CREATE INDEX IF NOT EXISTS shield_observed_banned_until
    ON shield_observed (banned_until) WHERE banned_until IS NOT NULL;
"#;

const DOWN: &str = r#"
DROP INDEX IF EXISTS shield_observed_banned_until;
ALTER TABLE shield_observed
    DROP CONSTRAINT IF EXISTS shield_observed_ban_check,
    DROP COLUMN IF EXISTS offences,
    DROP COLUMN IF EXISTS ban_verdict,
    DROP COLUMN IF EXISTS banned_until,
    DROP COLUMN IF EXISTS banned_at;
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

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{Database, DatabaseBackend, Statement};
    use temps_test_containers::TestContainerExt;
    use testcontainers::{core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt};

    async fn offences(db: &sea_orm::DatabaseConnection) -> Result<i32, DbErr> {
        db.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT offences FROM shield_observed \
             WHERE subject = '203.0.113.7' AND status = 'approved' AND banned_until IS NULL",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("shield_observed".into()))?
        .try_get("", "offences")
    }

    /// Existing rows keep their decision and were never banned, a ban is
    /// stored whole or not at all, and `down` then `up` again is clean.
    #[tokio::test]
    async fn existing_proposals_were_never_banned() -> Result<(), Box<dyn std::error::Error>> {
        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            eprintln!("Docker unavailable; skipping Shield automatic bans migration integration");
            return Ok(());
        };
        if docker.ping().await.is_err() {
            eprintln!("Docker unavailable; skipping Shield automatic bans migration integration");
            return Ok(());
        }
        let container = GenericImage::new("postgres", "17-alpine")
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "shield-bans-test")
            .with_test_labels()
            .start()
            .await?;
        let port = container.get_host_port_ipv4(5432).await?;
        let db = Database::connect(format!(
            "postgres://postgres:shield-bans-test@127.0.0.1:{port}/postgres"
        ))
        .await?;
        // The columns the previous migrations left, with a decided row.
        db.execute_unprepared(
            "CREATE TABLE shield_observed ( \
                 id BIGSERIAL PRIMARY KEY, subject VARCHAR(64) NOT NULL, \
                 status VARCHAR(16) NOT NULL DEFAULT 'pending'); \
             INSERT INTO shield_observed (subject, status) VALUES ('203.0.113.7', 'approved');",
        )
        .await?;

        let manager = SchemaManager::new(&db);
        Migration.up(&manager).await?;
        assert_eq!(offences(&db).await?, 0);
        for refused in [
            "UPDATE shield_observed SET banned_until = now()",
            "UPDATE shield_observed SET banned_at = now(), banned_until = now()",
            "UPDATE shield_observed SET banned_at = now(), banned_until = now(), ban_verdict = 'allow'",
        ] {
            assert!(db.execute_unprepared(refused).await.is_err(), "{refused}");
        }
        db.execute_unprepared(
            "INSERT INTO shield_observed (subject, banned_at, banned_until, ban_verdict, offences) \
             VALUES ('203.0.113.8', now(), now() + interval '1 hour', 'block', 1)",
        )
        .await?;

        Migration.down(&manager).await?;
        Migration.up(&manager).await?;
        assert_eq!(offences(&db).await?, 0);
        Ok(())
    }
}
