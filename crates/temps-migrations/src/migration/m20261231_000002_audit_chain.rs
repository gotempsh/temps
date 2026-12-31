// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tables behind the tamper-evident audit log (ADR-139).
//!
//! `audit_logs` itself is not altered: no column is added, no row is read or
//! rewritten and no index is built on it, so the upgrade costs the same on a
//! table of any size. The chain lives beside it:
//!
//! - `audit_chain_links`: one link per audit row, in chain order. It has no
//!   foreign key to `audit_logs` on purpose: a link outliving its row is what
//!   shows that the row was deleted. Retention replaces runs of links whose
//!   rows expired with one `expired` link covering the run.
//! - `audit_chain_pending`: rows written and not linked yet, filled by a
//!   trigger in the writer's own transaction. Every writer is covered,
//!   including one that inserts inside a larger transaction and the previous
//!   binary after a rollback, and no writer takes a shared lock.
//! - `audit_chain_state`: the head of the chain, the signing key (encrypted
//!   with `EncryptionService`; the application creates it on first use) and
//!   the last row that predates the chain.
//!
//! Rows that exist already are not backfilled. Linking them now would vouch
//! for content nobody protected until today; they are reported as predating
//! the chain instead. `max(id)` is one step on the primary key. It is read
//! after `CREATE TRIGGER` took its lock on `audit_logs`, which waits for
//! writers in flight, so no row falls between the boundary and the trigger.
//!
//! `down` drops the chain and keeps every audit row. The links cannot be
//! recreated: export the log first if they matter.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
-- CREATE TRIGGER waits for transactions writing audit rows, and new writers
-- queue behind it. Fail instead of holding them for long.
SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS audit_chain_links (
 seq bigint PRIMARY KEY CHECK (seq > 0),
 last_seq bigint NOT NULL,
 kind text NOT NULL CHECK (kind IN ('entry', 'expired')),
 version smallint NOT NULL,
 audit_log_id integer,
 user_id integer,
 operation_type text NOT NULL,
 audit_date timestamptz NOT NULL,
 content_hash bytea,
 prev_hash bytea NOT NULL,
 hash bytea NOT NULL,
 seal bytea NOT NULL,
 sealed_at timestamptz NOT NULL,
 CHECK (last_seq >= seq)
);
-- Not unique: a row deleted and inserted again under the same id must be
-- reported, not stop the chain.
CREATE INDEX IF NOT EXISTS audit_chain_links_audit_log
 ON audit_chain_links(audit_log_id) WHERE audit_log_id IS NOT NULL;
-- Links retention may collapse, oldest first.
CREATE INDEX IF NOT EXISTS audit_chain_links_expiring
 ON audit_chain_links(audit_date, seq)
 WHERE kind = 'entry' AND operation_type = 'PERMISSION_DENIED';

CREATE TABLE IF NOT EXISTS audit_chain_pending (
 audit_log_id integer PRIMARY KEY,
 -- Kept here as well: retention may delete the row before it is linked.
 operation_type text NOT NULL,
 audit_date timestamptz NOT NULL,
 recorded_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS audit_chain_state (
 singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
 signing_key_encrypted text,
 started_at timestamptz NOT NULL DEFAULT now(),
 predates_max_id integer NOT NULL,
 head_seq bigint NOT NULL DEFAULT 0,
 head_hash bytea,
 head_seal bytea,
 updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE OR REPLACE FUNCTION audit_chain_enqueue() RETURNS trigger
LANGUAGE plpgsql AS $$ BEGIN
 INSERT INTO audit_chain_pending(audit_log_id, operation_type, audit_date)
  VALUES (NEW.id, NEW.operation_type, NEW.audit_date) ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS audit_chain_enqueue ON audit_logs;
CREATE TRIGGER audit_chain_enqueue AFTER INSERT ON audit_logs
 FOR EACH ROW EXECUTE FUNCTION audit_chain_enqueue();

INSERT INTO audit_chain_state(singleton, predates_max_id)
 SELECT true, coalesce(max(id), 0) FROM audit_logs ON CONFLICT DO NOTHING;
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
SET LOCAL lock_timeout = '5s';
DROP TRIGGER IF EXISTS audit_chain_enqueue ON audit_logs;
DROP FUNCTION IF EXISTS audit_chain_enqueue();
DROP TABLE IF EXISTS audit_chain_pending;
DROP TABLE IF EXISTS audit_chain_links;
DROP TABLE IF EXISTS audit_chain_state;
"#,
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};

    async fn number(db: &impl ConnectionTrait, sql: &str) -> i64 {
        db.query_one(Statement::from_string(DbBackend::Postgres, sql))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap()
    }

    const INSERT_ROW: &str = "INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) VALUES('fixture','FIXTURE','{}',now(),now())";

    async fn test_database() -> Option<temps_test_utils::TestDatabase> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping audit chain migration: database unavailable");
            return None;
        }
        Some(
            temps_test_utils::TestDatabase::with_migrations()
                .await
                .unwrap(),
        )
    }

    /// Existing rows stay as they are and fall before the boundary; rows
    /// written afterwards are queued with their transaction, and the reversal
    /// keeps every audit row.
    #[tokio::test]
    async fn audit_chain_applies_to_an_existing_log_without_touching_its_rows() {
        let Some(mut test) = test_database().await else {
            return;
        };
        let db = test.connection_arc();
        let manager = SchemaManager::new(db.as_ref());
        Migration.down(&manager).await.unwrap();
        for _ in 0..3 {
            db.execute_unprepared(INSERT_ROW).await.unwrap();
        }
        let storage = "SELECT pg_relation_filenode('audit_logs')::bigint";
        let before = number(db.as_ref(), storage).await;
        let tx = db.begin().await.unwrap();
        Migration.up(&SchemaManager::new(&tx)).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(number(db.as_ref(), storage).await, before, "rewritten");
        let last = number(db.as_ref(), "SELECT max(id)::bigint FROM audit_logs").await;
        assert_eq!(
            number(
                db.as_ref(),
                "SELECT predates_max_id::bigint FROM audit_chain_state"
            )
            .await,
            last
        );
        let pending = "SELECT count(*) FROM audit_chain_pending";
        assert_eq!(number(db.as_ref(), pending).await, 0);

        db.execute_unprepared(INSERT_ROW).await.unwrap();
        assert_eq!(number(db.as_ref(), pending).await, 1);
        let tx = db.begin().await.unwrap();
        tx.execute_unprepared(INSERT_ROW).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(number(db.as_ref(), pending).await, 1, "rolled back together");

        Migration.down(&manager).await.unwrap();
        assert_eq!(
            number(db.as_ref(), "SELECT count(*) FROM audit_logs").await,
            4
        );
        db.execute_unprepared(INSERT_ROW).await.unwrap();
        Migration.up(&manager).await.unwrap();
        test.cleanup().await;
    }

    /// Two transactions writing audit rows never wait for each other.
    #[tokio::test]
    async fn audit_chain_writers_in_open_transactions_do_not_block_each_other() {
        let Some(mut test) = test_database().await else {
            return;
        };
        let db = test.connection_arc();
        let open = db.begin().await.unwrap();
        open.execute_unprepared(INSERT_ROW).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            db.execute_unprepared(INSERT_ROW),
        )
        .await
        .expect("the second writer waited for the first one's transaction")
        .unwrap();
        open.commit().await.unwrap();
        assert_eq!(
            number(db.as_ref(), "SELECT count(*) FROM audit_chain_pending").await,
            2
        );
        test.cleanup().await;
    }
}
