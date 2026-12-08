// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a person deletion left alone (ADR-126 D3). Mail and billing records
//! exist independently of any visitor, so a deletion erases them by an
//! email or `customer_ref` trait only when the backend vouched for it and
//! no other person carries it. The job counts the values it kept.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    ADD COLUMN IF NOT EXISTS emails_kept BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS customer_refs_kept BIGINT NOT NULL DEFAULT 0;
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    DROP COLUMN IF EXISTS customer_refs_kept,
    DROP COLUMN IF EXISTS emails_kept;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN_SQL).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_columns_are_added_and_dropped() {
        for column in ["emails_kept", "customer_refs_kept"] {
            assert!(UP_SQL.contains(&format!("ADD COLUMN IF NOT EXISTS {column}")));
            assert!(DOWN_SQL.contains(&format!("DROP COLUMN IF EXISTS {column}")));
        }
    }
}
