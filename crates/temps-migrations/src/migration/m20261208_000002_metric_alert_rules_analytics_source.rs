// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Analytics series as a metric alert source (ADR-126 D5, amending
//! ADR-109 D8).
//!
//! A rule with `source = 'analytics'` watches distinct visitors per window
//! (`analytics_series = 'visitors'`) or distinct visitors converting on a
//! goal (`'conversions'` with `analytics_goal_id`). The goal reference
//! cascades like a log rule's saved search: a rule that counts a deleted
//! goal has nothing left to watch.
//!
//! The revision trigger now covers both columns, so an edit that switches
//! series or goal restarts a breach like any other verdict-changing edit.
//!
//! Additive: an older binary never writes `analytics`, and reads such a row
//! as an unreadable source that it skips.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const TRIGGER_FUNCTION: &str = r#"
CREATE OR REPLACE FUNCTION metric_alert_rules_bump_config_revision()
RETURNS trigger AS $$
BEGIN
    IF ROW(
        NEW.environment_id, NEW.metric_name, NEW.aggregation,
        NEW.detection_kind, NEW.detection_config::jsonb,
        NEW.label_filters::jsonb, NEW.group_by::jsonb,
        NEW.dynamic_alerts, NEW.max_series, NEW.window_secs,
        NEW.for_duration_secs, NEW.enabled, NEW.source,
        NEW.saved_search_id, NEW.analytics_series, NEW.analytics_goal_id
    ) IS DISTINCT FROM ROW(
        OLD.environment_id, OLD.metric_name, OLD.aggregation,
        OLD.detection_kind, OLD.detection_config::jsonb,
        OLD.label_filters::jsonb, OLD.group_by::jsonb,
        OLD.dynamic_alerts, OLD.max_series, OLD.window_secs,
        OLD.for_duration_secs, OLD.enabled, OLD.source,
        OLD.saved_search_id, OLD.analytics_series, OLD.analytics_goal_id
    ) THEN
        NEW.config_revision := OLD.config_revision + 1;
    ELSE
        NEW.config_revision := OLD.config_revision;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql
"#;

/// The function as `m20261121_112004_metric_alert_rule_revision` left it.
const PREVIOUS_TRIGGER_FUNCTION: &str = r#"
CREATE OR REPLACE FUNCTION metric_alert_rules_bump_config_revision()
RETURNS trigger AS $$
BEGIN
    IF ROW(
        NEW.environment_id, NEW.metric_name, NEW.aggregation,
        NEW.detection_kind, NEW.detection_config::jsonb,
        NEW.label_filters::jsonb, NEW.group_by::jsonb,
        NEW.dynamic_alerts, NEW.max_series, NEW.window_secs,
        NEW.for_duration_secs, NEW.enabled, NEW.source,
        NEW.saved_search_id
    ) IS DISTINCT FROM ROW(
        OLD.environment_id, OLD.metric_name, OLD.aggregation,
        OLD.detection_kind, OLD.detection_config::jsonb,
        OLD.label_filters::jsonb, OLD.group_by::jsonb,
        OLD.dynamic_alerts, OLD.max_series, OLD.window_secs,
        OLD.for_duration_secs, OLD.enabled, OLD.source,
        OLD.saved_search_id
    ) THEN
        NEW.config_revision := OLD.config_revision + 1;
    ELSE
        NEW.config_revision := OLD.config_revision;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "ALTER TABLE metric_alert_rules ADD COLUMN IF NOT EXISTS analytics_series TEXT",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE metric_alert_rules \
             ADD COLUMN IF NOT EXISTS analytics_goal_id INTEGER \
             REFERENCES analytics_goals(id) ON DELETE CASCADE",
        )
        .await?;
        db.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS idx_metric_alert_rules_analytics_goal \
             ON metric_alert_rules(analytics_goal_id) WHERE analytics_goal_id IS NOT NULL",
        )
        .await?;
        db.execute_unprepared(TRIGGER_FUNCTION).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(PREVIOUS_TRIGGER_FUNCTION).await?;
        db.execute_unprepared("DROP INDEX IF EXISTS idx_metric_alert_rules_analytics_goal")
            .await?;
        db.execute_unprepared(
            "ALTER TABLE metric_alert_rules DROP COLUMN IF EXISTS analytics_goal_id",
        )
        .await?;
        db.execute_unprepared(
            "ALTER TABLE metric_alert_rules DROP COLUMN IF EXISTS analytics_series",
        )
        .await?;
        Ok(())
    }
}
