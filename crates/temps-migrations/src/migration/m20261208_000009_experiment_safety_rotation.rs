// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! When the safety checker last looked at an experiment (ADR-126 D7). Each
//! tick takes the running experiments checked longest ago first, so every
//! one is reached however many are running, not only the first by id.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE experiments ADD COLUMN IF NOT EXISTS safety_checked_at TIMESTAMPTZ NULL;
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE experiments DROP COLUMN IF EXISTS safety_checked_at;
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
    fn the_column_is_added_and_dropped() {
        assert!(UP_SQL.contains("ADD COLUMN IF NOT EXISTS safety_checked_at"));
        assert!(DOWN_SQL.contains("DROP COLUMN IF EXISTS safety_checked_at"));
    }
}
