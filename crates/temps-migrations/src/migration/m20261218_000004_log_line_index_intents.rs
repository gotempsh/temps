// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `log_line_index_intents`: chunks the reindexer is writing into the line
//! index, each with the deadline by which its write has landed or failed.
//! If the chunk is withdrawn, purged or expired before its rows land, the
//! forget that ran at that moment missed them; the intent is what turns
//! into a new forget once the write is over (or, if the reindexer stopped,
//! once the deadline passes), and is dropped for a chunk that is still live.
//!
//! Each write attempt has a row of its own (`id`), not one per chunk: two
//! reindexers (two servers on one database) can write the same chunk at
//! once, and the one that finishes first must settle only its own intent,
//! leaving the other's in place until that write is over too.
//!
//! Intents get a table of their own rather than a future-dated row in
//! `log_line_forget_backlog`: a server of the previous release forgets every
//! backlog row it finds, without looking at the time or at whether the
//! chunk is live, so during a rolling upgrade or after a rollback it would
//! hide a live chunk's lines from the index for good. It never reads this
//! table.
//!
//! A new, empty table: nothing is rewritten, and `down` drops it. Intents
//! left in it when the binary is rolled back are settled by the sweeper once
//! a release that knows the table runs again.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "CREATE TABLE IF NOT EXISTS log_line_index_intents (\
                    id BIGSERIAL PRIMARY KEY, \
                    chunk_seq BIGINT NOT NULL, \
                    deadline TIMESTAMPTZ NOT NULL)",
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS log_line_index_intents")
            .await?;
        Ok(())
    }
}
