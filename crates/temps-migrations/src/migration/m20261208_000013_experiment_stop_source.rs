// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who ended an experiment (ADR-126 D7): a user, the safety check's
//! automatic stop, or its planned end. Recorded when the stop claims the
//! experiment, so a stop resumed after a failure keeps its source.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE experiments ADD COLUMN IF NOT EXISTS stop_source TEXT NULL
    CHECK (stop_source IN ('user', 'safety_check', 'planned_end'));
ALTER TABLE experiments ADD COLUMN IF NOT EXISTS stopped_by INTEGER NULL
    REFERENCES users(id) ON DELETE SET NULL;
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE experiments DROP COLUMN IF EXISTS stopped_by;
ALTER TABLE experiments DROP COLUMN IF EXISTS stop_source;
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
        for column in ["stop_source", "stopped_by"] {
            assert!(UP_SQL.contains(&format!("ADD COLUMN IF NOT EXISTS {column}")));
            assert!(DOWN_SQL.contains(&format!("DROP COLUMN IF EXISTS {column}")));
        }
    }
}
