// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a person deletion did to error text (ADR-126 D3). An error group
//! opened by one of the person's events took its title and message from
//! it, and the in-app notification of a new error repeats that title. The
//! job reports how many groups lost the person's text, and how many in-app
//! notifications and error alarms, which repeat it, were deleted.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    ADD COLUMN IF NOT EXISTS error_groups_redacted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS notifications_deleted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS alarms_deleted BIGINT NOT NULL DEFAULT 0;
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    DROP COLUMN IF EXISTS alarms_deleted,
    DROP COLUMN IF EXISTS notifications_deleted,
    DROP COLUMN IF EXISTS error_groups_redacted;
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
        for column in ["error_groups_redacted", "notifications_deleted", "alarms_deleted"] {
            assert!(UP_SQL.contains(&format!("ADD COLUMN IF NOT EXISTS {column}")));
            assert!(DOWN_SQL.contains(&format!("DROP COLUMN IF EXISTS {column}")));
        }
    }
}
