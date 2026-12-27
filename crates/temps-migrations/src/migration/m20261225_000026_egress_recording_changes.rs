// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When a workload's outbound connections started (or stopped) being
//! recorded.
//!
//! The opt-in is a column on each kind's own row, which says whether it
//! records, not since when. An allow-list proposed from recorded connections
//! is only as good as the time they cover, so that is kept here: one row per
//! workload of any kind, overwritten by each change. A workload that was
//! already recording has no row: its start is unknown, and reported so.
//!
//! Triggers on the two tables that hold a switch write it, in the statement
//! that changes the switch. The start is therefore never older than the
//! switch: not when the request is cut off half way, and not when an older
//! binary that knows nothing of this table makes the change. The function
//! names the table by the schema of the row it was called for, so it works
//! whatever the `search_path` is (a restore of a backup sets it empty).
//!
//! No backfill, and no foreign key (`workload_id` names a row of a
//! different table per kind). `down` drops the triggers with the table.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "
                CREATE TABLE IF NOT EXISTS egress_recording_changes (
                    workload_kind TEXT NOT NULL,
                    workload_id BIGINT NOT NULL,
                    enabled BOOLEAN NOT NULL,
                    changed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                    PRIMARY KEY (workload_kind, workload_id));

                CREATE OR REPLACE FUNCTION note_egress_recording_change()
                RETURNS trigger LANGUAGE plpgsql SET search_path = pg_catalog AS $$
                BEGIN
                    IF TG_OP = 'INSERT' THEN
                        IF NOT NEW.egress_recording THEN
                            RETURN NULL;
                        END IF;
                    ELSIF NEW.egress_recording = OLD.egress_recording THEN
                        RETURN NULL;
                    END IF;
                    EXECUTE format(
                        'INSERT INTO %I.egress_recording_changes
                             (workload_kind, workload_id, enabled, changed_at)
                         VALUES ($1, $2, $3, clock_timestamp())
                         ON CONFLICT (workload_kind, workload_id) DO UPDATE
                         SET enabled = EXCLUDED.enabled, changed_at = EXCLUDED.changed_at',
                        TG_TABLE_SCHEMA
                    ) USING TG_ARGV[0], NEW.id::bigint, NEW.egress_recording;
                    RETURN NULL;
                END;
                $$;

                DROP TRIGGER IF EXISTS environments_egress_recording_change ON environments;
                CREATE TRIGGER environments_egress_recording_change
                    AFTER INSERT OR UPDATE OF egress_recording ON environments
                    FOR EACH ROW EXECUTE FUNCTION note_egress_recording_change('deployment');

                DROP TRIGGER IF EXISTS sandboxes_egress_recording_change ON sandboxes;
                CREATE TRIGGER sandboxes_egress_recording_change
                    AFTER INSERT OR UPDATE OF egress_recording ON sandboxes
                    FOR EACH ROW EXECUTE FUNCTION note_egress_recording_change('sandbox');
                ",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "
                DROP TRIGGER IF EXISTS environments_egress_recording_change ON environments;
                DROP TRIGGER IF EXISTS sandboxes_egress_recording_change ON sandboxes;
                DROP FUNCTION IF EXISTS note_egress_recording_change();
                DROP TABLE IF EXISTS egress_recording_changes;
                ",
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    /// Kind, id, the switch, and whether it was written after 2001.
    async fn changes(db: &impl ConnectionTrait) -> Vec<(String, i64, bool, bool)> {
        db.query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT workload_kind, workload_id, enabled, changed_at > '2001-01-01' AS fresh \
             FROM egress_recording_changes ORDER BY workload_kind, workload_id",
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get("", "workload_kind").unwrap(),
                row.try_get("", "workload_id").unwrap(),
                row.try_get("", "enabled").unwrap(),
                row.try_get("", "fresh").unwrap(),
            )
        })
        .collect()
    }

    /// Whoever writes the switch, the time is kept with it; a write that
    /// does not change it leaves the time alone.
    #[tokio::test]
    async fn every_write_of_the_switch_keeps_its_time() {
        if !temps_test_utils::docker_available().await {
            eprintln!("Skipping egress recording changes migration test: Docker unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        let run = |sql: &'static str| {
            let db = db.clone();
            async move { db.execute_unprepared(sql).await.unwrap() }
        };
        run(
            "CREATE TABLE environments (id integer PRIMARY KEY, name text, \
                 egress_recording boolean NOT NULL DEFAULT false); \
             CREATE TABLE sandboxes (id integer PRIMARY KEY, name text, \
                 egress_recording boolean NOT NULL DEFAULT false); \
             INSERT INTO environments VALUES (1, 'a', true), (2, 'b', false);",
        )
        .await;
        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
        assert_eq!(changes(db.as_ref()).await, [], "no start is made up");

        run("UPDATE environments SET egress_recording = true").await;
        run("INSERT INTO sandboxes VALUES (1, 'a', true), (2, 'b', false)").await;
        let row = |kind: &str, id, enabled, fresh| (kind.to_string(), id, enabled, fresh);
        assert_eq!(
            changes(db.as_ref()).await,
            [
                row("deployment", 2, true, true),
                row("sandbox", 1, true, true)
            ],
            "1 was on already, and sandbox 2 is off"
        );

        run("UPDATE egress_recording_changes SET changed_at = '2000-01-01'").await;
        run("UPDATE environments SET name = 'c', egress_recording = true").await;
        run("UPDATE sandboxes SET egress_recording = false").await;
        assert_eq!(
            changes(db.as_ref()).await,
            [
                row("deployment", 2, true, false),
                row("sandbox", 1, false, true)
            ]
        );

        Migration.down(&manager).await.unwrap();
        run("UPDATE environments SET egress_recording = false").await;
    }
}
