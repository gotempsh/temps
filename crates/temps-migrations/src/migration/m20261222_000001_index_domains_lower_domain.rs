// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Indexes certificate rows (`domains`) by their lowercase name.
//!
//! A host resolves to its `domains` row ignoring case
//! (`temps_entities::domains::find_by_name`): rows written before names were
//! normalized keep their capitals (`App.Example.com`) and must still answer
//! for the lowercase host, so every lookup filters on `lower(domain)`. The
//! existing unique index on `domain` cannot serve that predicate, so without
//! this one each lookup, including the proxy's certificate load on a TLS
//! handshake that misses its cache, scans the table. Additive only: no row is
//! rewritten, and the case-sensitive unique index stays as it is, so legacy
//! rows that differ only in case keep working.

use sea_orm_migration::prelude::*;

const INDEX_NAME: &str = "idx_domains_lower_domain";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // SeaORM wraps PostgreSQL migrations in a transaction, so CREATE
        // INDEX CONCURRENTLY is not legal here. lock_timeout bounds lock
        // acquisition; statement_timeout bounds the whole build. The table
        // holds one row per certificate name, so a short non-concurrent build
        // is preferable to an unbounded wait.
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared("SET LOCAL statement_timeout = '30s'")
            .await?;
        db.execute_unprepared(&format!(
            "CREATE INDEX IF NOT EXISTS {INDEX_NAME} ON domains ((lower(domain)))"
        ))
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared("SET LOCAL statement_timeout = '30s'")
            .await?;
        db.execute_unprepared(&format!("DROP INDEX IF EXISTS {INDEX_NAME}"))
            .await?;
        Ok(())
    }
}
