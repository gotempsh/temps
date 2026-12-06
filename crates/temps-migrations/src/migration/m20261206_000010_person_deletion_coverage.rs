// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a person deletion removed beyond visitors, events and replays
//! (ADR-126 D3): their error events, request logs, request sessions and
//! web-vitals samples are deleted; emails addressed only to them are
//! deleted and shared ones lose their address; their revenue records keep
//! amounts but lose every customer identifier; their AI usage loses its
//! `user:` tag. Each count is reported on the job.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub(crate) const UP_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    ADD COLUMN IF NOT EXISTS error_events_deleted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS request_logs_deleted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS sessions_deleted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS performance_metrics_deleted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS emails_deleted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS emails_redacted BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS revenue_events_anonymized BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS ai_usage_untagged BIGINT NOT NULL DEFAULT 0;
"#;

pub(crate) const DOWN_SQL: &str = r#"
ALTER TABLE analytics_person_deletions
    DROP COLUMN IF EXISTS ai_usage_untagged,
    DROP COLUMN IF EXISTS revenue_events_anonymized,
    DROP COLUMN IF EXISTS emails_redacted,
    DROP COLUMN IF EXISTS emails_deleted,
    DROP COLUMN IF EXISTS performance_metrics_deleted,
    DROP COLUMN IF EXISTS sessions_deleted,
    DROP COLUMN IF EXISTS request_logs_deleted,
    DROP COLUMN IF EXISTS error_events_deleted;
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
    fn every_count_is_added_and_dropped() {
        let added = UP_SQL.matches("ADD COLUMN IF NOT EXISTS").count();
        let dropped = DOWN_SQL.matches("DROP COLUMN IF EXISTS").count();
        assert_eq!((added, dropped), (8, 8));
    }
}
