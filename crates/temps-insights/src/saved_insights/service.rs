// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saved insights (ADR-126 D10): validate, store and list named analytics
//! questions, and resolve each to the API path that answers it now.
//!
//! A saved insight stores parameters, never results, so it costs one small
//! row; running it is a call to the endpoint it names, under that
//! endpoint's own permission and limits.

use std::sync::Arc;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, SqlErr, Statement,
    TransactionTrait,
};
use temps_entities::{funnel_steps, funnels, saved_insights};
use tracing::info;

use super::types::*;
use crate::common::{normalize_page, url_encode};
use crate::error::InsightsError;
use crate::funnels::service::check_drop_off_step;
use crate::impact::service::resolve_change;
use crate::impact::ChangeKind;
use crate::retention::RetentionSplitKind;

/// First key of the transaction-scoped advisory lock that serialises
/// creates in one project (the second key is the project id), so two
/// concurrent creates cannot both see room under the cap.
const CREATE_LOCK_CLASS: i32 = 0x7369_6e73; // "sins"

/// Longest event name or flag key a definition may carry.
const MAX_KEY_CHARS: usize = 200;
const MAX_IMPACT_WINDOW_HOURS: i64 = crate::impact::service::MAX_WINDOW_HOURS;
const MAX_WHAT_CHANGED_WINDOW_HOURS: i64 = crate::what_changed::service::MAX_WINDOW_DAYS * 24;
const MAX_WINDOW_DAYS: i64 = crate::funnels::service::MAX_WINDOW_DAYS;
const DEFAULT_WINDOW_DAYS: i64 = 30;
const DEFAULT_WHAT_CHANGED_HOURS: i64 = 24;
const KINDS: [&str; 5] = [
    "retention",
    "impact",
    "what_changed",
    "funnel_drop_off",
    "breakdown",
];

pub struct SavedInsightService {
    db: Arc<DatabaseConnection>,
}

impl SavedInsightService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    pub async fn list(
        &self,
        project_id: i32,
        query: &SavedInsightListQuery,
        now: DateTime<Utc>,
    ) -> Result<SavedInsightListResponse, InsightsError> {
        let (page, page_size) = normalize_page(query.page, query.page_size);
        let mut select =
            saved_insights::Entity::find().filter(saved_insights::Column::ProjectId.eq(project_id));
        if let Some(kind) = query.kind.as_deref() {
            if !KINDS.contains(&kind) {
                return Err(InsightsError::validation(
                    project_id,
                    format!("kind must be one of {} (got {kind:?})", KINDS.join(", ")),
                ));
            }
            select = select.filter(saved_insights::Column::Kind.eq(kind));
        }
        let total = select
            .clone()
            .count(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "count saved insights"))?;
        let rows = select
            .order_by_desc(saved_insights::Column::CreatedAt)
            .order_by_desc(saved_insights::Column::Id)
            .offset((page - 1) * page_size)
            .limit(page_size)
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "list saved insights"))?;
        if rows.is_empty() {
            crate::common::ensure_project(self.db.as_ref(), project_id).await?;
        }
        let items = rows
            .into_iter()
            .map(|row| to_response(row, now))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SavedInsightListResponse {
            items,
            total,
            page,
            page_size,
            total_pages: total.div_ceil(page_size),
        })
    }

    pub async fn get(
        &self,
        project_id: i32,
        saved_insight_id: i32,
        now: DateTime<Utc>,
    ) -> Result<SavedInsightResponse, InsightsError> {
        to_response(self.load(project_id, saved_insight_id).await?, now)
    }

    pub async fn create(
        &self,
        project_id: i32,
        request: CreateSavedInsightRequest,
        created_by: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<SavedInsightResponse, InsightsError> {
        let name = validate_name(project_id, &request.name)?;
        let description = validate_description(project_id, request.description)?;
        validate(project_id, &request.definition)?;
        self.check_references(project_id, &request.definition)
            .await?;
        let definition = definition_json(project_id, &request.definition)?;
        // Count and insert under one per-project lock: checked apart, two
        // creates at 499 would both see room and keep 501.
        let txn = self.db.begin().await.map_err(InsightsError::db(
            project_id,
            "begin creating a saved insight",
        ))?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock($1, $2)",
            [CREATE_LOCK_CLASS.into(), project_id.into()],
        ))
        .await
        .map_err(InsightsError::db(
            project_id,
            "lock saved insights for create",
        ))?;
        let existing = saved_insights::Entity::find()
            .filter(saved_insights::Column::ProjectId.eq(project_id))
            .count(&txn)
            .await
            .map_err(InsightsError::db(project_id, "count saved insights"))?;
        if existing >= MAX_SAVED_INSIGHTS_PER_PROJECT {
            return Err(InsightsError::Conflict {
                project_id,
                message: format!(
                    "the project already keeps {existing} saved insights, the most allowed \
                     ({MAX_SAVED_INSIGHTS_PER_PROJECT}); delete one first"
                ),
            });
        }
        let model = saved_insights::ActiveModel {
            project_id: Set(project_id),
            name: Set(name.clone()),
            description: Set(description),
            kind: Set(request.definition.kind().to_string()),
            definition: Set(definition),
            created_by: Set(created_by),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(|e| write_error(project_id, &name, "create saved insight", e))?;
        txn.commit()
            .await
            .map_err(InsightsError::db(project_id, "commit a saved insight"))?;
        info!(
            project_id,
            saved_insight_id = model.id,
            kind = %model.kind,
            "Saved insight created"
        );
        to_response(model, now)
    }

    pub async fn update(
        &self,
        project_id: i32,
        saved_insight_id: i32,
        request: UpdateSavedInsightRequest,
        now: DateTime<Utc>,
    ) -> Result<SavedInsightResponse, InsightsError> {
        let model = self.load(project_id, saved_insight_id).await?;
        let mut active: saved_insights::ActiveModel = model.clone().into();
        let mut name = model.name;
        if let Some(new_name) = request.name.as_deref() {
            name = validate_name(project_id, new_name)?;
            active.name = Set(name.clone());
        }
        if let Some(description) = request.description {
            active.description = Set(validate_description(project_id, Some(description))?);
        }
        if let Some(definition) = &request.definition {
            validate(project_id, definition)?;
            self.check_references(project_id, definition).await?;
            active.kind = Set(definition.kind().to_string());
            active.definition = Set(definition_json(project_id, definition)?);
        }
        active.updated_at = Set(now);
        let model = active
            .update(self.db.as_ref())
            .await
            .map_err(|e| write_error(project_id, &name, "update saved insight", e))?;
        info!(project_id, saved_insight_id, "Saved insight updated");
        to_response(model, now)
    }

    /// Delete it, returning what was deleted for the audit log.
    pub async fn delete(
        &self,
        project_id: i32,
        saved_insight_id: i32,
        now: DateTime<Utc>,
    ) -> Result<SavedInsightResponse, InsightsError> {
        let model = self.load(project_id, saved_insight_id).await?;
        saved_insights::Entity::delete_by_id(model.id)
            .exec(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "delete saved insight"))?;
        info!(project_id, saved_insight_id, "Saved insight deleted");
        to_response(model, now)
    }

    /// Look up what a definition names, the way running it does: the funnel
    /// (in this project) and whether the step has a next step, or the
    /// deployment, flag change or alarm. [`validate`] checks the parameters
    /// alone; together they make a saved insight that is accepted runnable.
    async fn check_references(
        &self,
        project_id: i32,
        definition: &SavedInsightDefinition,
    ) -> Result<(), InsightsError> {
        match definition {
            SavedInsightDefinition::FunnelDropOff {
                funnel_id, step, ..
            } => {
                let funnel = funnels::Entity::find_by_id(*funnel_id)
                    .filter(funnels::Column::ProjectId.eq(project_id))
                    .one(self.db.as_ref())
                    .await
                    .map_err(InsightsError::db(
                        project_id,
                        format!("load funnel {funnel_id}"),
                    ))?
                    .ok_or(InsightsError::ResourceNotFound {
                        project_id,
                        resource: "Funnel",
                        id: funnel_id.to_string(),
                    })?;
                let steps = funnel_steps::Entity::find()
                    .filter(funnel_steps::Column::FunnelId.eq(funnel.id))
                    .count(self.db.as_ref())
                    .await
                    .map_err(InsightsError::db(
                        project_id,
                        format!("count the steps of funnel {funnel_id}"),
                    ))?;
                check_drop_off_step(
                    project_id,
                    funnel.id,
                    *step,
                    usize::try_from(steps).unwrap_or(usize::MAX),
                )
            }
            SavedInsightDefinition::Impact {
                change_kind,
                change_id,
                at,
                ..
            } => resolve_change(self.db.as_ref(), project_id, *change_kind, *change_id, *at)
                .await
                .map(|_| ()),
            SavedInsightDefinition::Retention { .. }
            | SavedInsightDefinition::WhatChanged { .. }
            | SavedInsightDefinition::Breakdown { .. } => Ok(()),
        }
    }

    async fn load(
        &self,
        project_id: i32,
        saved_insight_id: i32,
    ) -> Result<saved_insights::Model, InsightsError> {
        saved_insights::Entity::find_by_id(saved_insight_id)
            .filter(saved_insights::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "load saved insight"))?
            .ok_or_else(|| InsightsError::ResourceNotFound {
                project_id,
                resource: "Saved insight",
                id: saved_insight_id.to_string(),
            })
    }
}

fn write_error(project_id: i32, name: &str, operation: &str, error: DbErr) -> InsightsError {
    match error.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => InsightsError::Conflict {
            project_id,
            message: format!("a saved insight named {name:?} already exists"),
        },
        Some(SqlErr::ForeignKeyConstraintViolation(_)) => {
            InsightsError::ProjectNotFound { project_id }
        }
        _ => InsightsError::db(project_id, operation)(error),
    }
}

fn definition_json(
    project_id: i32,
    definition: &SavedInsightDefinition,
) -> Result<serde_json::Value, InsightsError> {
    serde_json::to_value(definition).map_err(|e| InsightsError::Database {
        project_id,
        operation: format!("encode a {} saved insight", definition.kind()),
        source: DbErr::Json(e.to_string()),
    })
}

fn to_response(
    model: saved_insights::Model,
    now: DateTime<Utc>,
) -> Result<SavedInsightResponse, InsightsError> {
    let definition: SavedInsightDefinition =
        serde_json::from_value(model.definition).map_err(|e| InsightsError::Database {
            project_id: model.project_id,
            operation: format!("read the definition of saved insight {}", model.id),
            source: DbErr::Json(e.to_string()),
        })?;
    Ok(SavedInsightResponse {
        id: model.id,
        project_id: model.project_id,
        name: model.name,
        description: model.description,
        run_operation_id: definition.operation_id().to_string(),
        run_path: run_path(model.project_id, &definition, now),
        definition,
        created_by: model.created_by,
        created_at: model.created_at,
        updated_at: model.updated_at,
    })
}

fn validate_name(project_id: i32, name: &str) -> Result<String, InsightsError> {
    let name = name.trim();
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_NAME_CHARS {
        return Err(InsightsError::validation(
            project_id,
            format!("name must be 1 to {MAX_NAME_CHARS} characters (got {chars})"),
        ));
    }
    Ok(name.to_string())
}

fn validate_description(
    project_id: i32,
    description: Option<String>,
) -> Result<Option<String>, InsightsError> {
    let Some(description) = description else {
        return Ok(None);
    };
    let description = description.trim();
    let chars = description.chars().count();
    if chars > MAX_DESCRIPTION_CHARS {
        return Err(InsightsError::validation(
            project_id,
            format!("description must be at most {MAX_DESCRIPTION_CHARS} characters (got {chars})"),
        ));
    }
    Ok((!description.is_empty()).then(|| description.to_string()))
}

fn in_range<T: PartialOrd + std::fmt::Display + Copy>(
    project_id: i32,
    field: &str,
    value: Option<T>,
    min: T,
    max: T,
) -> Result<(), InsightsError> {
    match value {
        Some(v) if v < min || v > max => Err(InsightsError::validation(
            project_id,
            format!("{field} must be between {min} and {max} (got {v})"),
        )),
        _ => Ok(()),
    }
}

fn key(project_id: i32, field: &str, value: Option<&String>) -> Result<(), InsightsError> {
    match value {
        Some(v) if v.trim().is_empty() || v.chars().count() > MAX_KEY_CHARS => {
            Err(InsightsError::validation(
                project_id,
                format!("{field} must be 1 to {MAX_KEY_CHARS} characters"),
            ))
        }
        _ => Ok(()),
    }
}

/// Check a definition's parameters against the limits of the endpoint that
/// answers it, so a saved insight that is accepted can run.
pub fn validate(project_id: i32, definition: &SavedInsightDefinition) -> Result<(), InsightsError> {
    match definition {
        SavedInsightDefinition::Retention {
            start_event,
            return_event,
            cohorts,
            periods,
            split,
            flag_key,
            ..
        } => {
            key(project_id, "start_event", start_event.as_ref())?;
            key(project_id, "return_event", return_event.as_ref())?;
            key(project_id, "flag_key", flag_key.as_ref())?;
            in_range(project_id, "cohorts", *cohorts, 1, 12)?;
            in_range(project_id, "periods", *periods, 1, 12)?;
            match (split, flag_key) {
                (Some(RetentionSplitKind::FlagVariant), None) => Err(InsightsError::validation(
                    project_id,
                    "the flag_variant split needs flag_key",
                )),
                (Some(RetentionSplitKind::FlagVariant), Some(_)) => Ok(()),
                (_, Some(_)) => Err(InsightsError::validation(
                    project_id,
                    "flag_key is only used with the flag_variant split",
                )),
                _ => Ok(()),
            }
        }
        SavedInsightDefinition::Impact {
            change_kind,
            change_id,
            at,
            metrics,
            window_hours,
            ..
        } => {
            in_range(
                project_id,
                "window_hours",
                *window_hours,
                1,
                MAX_IMPACT_WINDOW_HOURS,
            )?;
            if metrics.as_ref().is_some_and(|m| m.is_empty()) {
                return Err(InsightsError::validation(
                    project_id,
                    "metrics must name at least one metric, or be left out for all",
                ));
            }
            match (change_kind, change_id, at) {
                (ChangeKind::Instant, _, None) => Err(InsightsError::validation(
                    project_id,
                    "an instant change needs at",
                )),
                (ChangeKind::Instant, _, Some(_)) => Ok(()),
                (_, None, _) => Err(InsightsError::validation(
                    project_id,
                    "a deployment, flag_change or alarm change needs change_id",
                )),
                _ => Ok(()),
            }
        }
        SavedInsightDefinition::WhatChanged {
            window_hours,
            limit,
            ..
        } => {
            in_range(
                project_id,
                "window_hours",
                *window_hours,
                1,
                MAX_WHAT_CHANGED_WINDOW_HOURS,
            )?;
            in_range(
                project_id,
                "limit",
                *limit,
                1,
                crate::what_changed::service::MAX_LIMIT,
            )
        }
        SavedInsightDefinition::FunnelDropOff {
            step, window_days, ..
        } => {
            in_range(project_id, "step", Some(*step), 1, u32::MAX)?;
            in_range(project_id, "window_days", *window_days, 1, MAX_WINDOW_DAYS)
        }
        SavedInsightDefinition::Breakdown {
            event_name,
            window_days,
            limit,
            ..
        } => {
            key(project_id, "event_name", event_name.as_ref())?;
            in_range(project_id, "window_days", *window_days, 1, MAX_WINDOW_DAYS)?;
            in_range(project_id, "limit", *limit, 1, 100)
        }
    }
}

/// Query string pairs, encoded.
#[derive(Default)]
struct QueryString(Vec<String>);

impl QueryString {
    fn put(&mut self, name: &str, value: impl ToString) -> &mut Self {
        self.0
            .push(format!("{name}={}", url_encode(&value.to_string())));
        self
    }

    fn opt(&mut self, name: &str, value: Option<impl ToString>) -> &mut Self {
        if let Some(value) = value {
            self.put(name, value);
        }
        self
    }

    fn render(&self, path: String) -> String {
        if self.0.is_empty() {
            path
        } else {
            format!("{path}?{}", self.0.join("&"))
        }
    }
}

fn instant(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn change_kind(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Deployment => "deployment",
        ChangeKind::FlagChange => "flag_change",
        ChangeKind::Alarm => "alarm",
        ChangeKind::Instant => "instant",
    }
}

fn split_kind(kind: RetentionSplitKind) -> &'static str {
    match kind {
        RetentionSplitKind::FlagVariant => "flag_variant",
        RetentionSplitKind::ErrorInFirstSession => "error_in_first_session",
    }
}

/// The GET path that answers `definition` now, with relative windows
/// resolved against `now`.
pub fn run_path(
    project_id: i32,
    definition: &SavedInsightDefinition,
    now: DateTime<Utc>,
) -> String {
    let mut q = QueryString::default();
    match definition {
        SavedInsightDefinition::Retention {
            start_event,
            return_event,
            cohorts,
            periods,
            environment_id,
            split,
            flag_key,
        } => {
            q.opt("start_event", start_event.as_ref())
                .opt("return_event", return_event.as_ref())
                .opt("cohorts", *cohorts)
                .opt("periods", *periods)
                .opt("environment_id", *environment_id)
                .opt("split", split.map(split_kind))
                .opt("flag_key", flag_key.as_ref());
            q.render(format!("/projects/{project_id}/insights/retention"))
        }
        SavedInsightDefinition::Impact {
            change_kind: kind,
            change_id,
            at,
            metrics,
            goal_id,
            window_hours,
        } => {
            q.put("change_kind", change_kind(*kind))
                .opt("change_id", *change_id)
                .opt("at", at.map(instant))
                .opt(
                    "metrics",
                    metrics.as_ref().map(|m| {
                        m.iter()
                            .map(|metric| metric.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    }),
                )
                .opt("goal_id", *goal_id)
                .opt("window_hours", *window_hours);
            q.render(format!("/projects/{project_id}/insights/impact"))
        }
        SavedInsightDefinition::WhatChanged {
            metric,
            window_hours,
            goal_id,
            limit,
        } => {
            let hours = window_hours.unwrap_or(DEFAULT_WHAT_CHANGED_HOURS);
            q.put("metric", metric.as_str())
                .put("start", instant(now - Duration::hours(hours)))
                .put("end", instant(now))
                .opt("goal_id", *goal_id)
                .opt("limit", *limit);
            q.render(format!("/projects/{project_id}/insights/what-changed"))
        }
        SavedInsightDefinition::FunnelDropOff {
            funnel_id,
            step,
            window_days,
            environment_id,
        } => {
            let days = window_days.unwrap_or(DEFAULT_WINDOW_DAYS);
            q.put("step", step)
                .put("start", instant(now - Duration::days(days)))
                .put("end", instant(now))
                .opt("environment_id", *environment_id);
            q.render(format!(
                "/projects/{project_id}/insights/funnels/{funnel_id}/drop-off"
            ))
        }
        SavedInsightDefinition::Breakdown {
            group_by,
            event_name,
            aggregation_level,
            window_days,
            limit,
            environment_id,
            custom_events_only,
        } => {
            let days = window_days.unwrap_or(DEFAULT_WINDOW_DAYS);
            q.put("start_date", instant(now - Duration::days(days)))
                .put("end_date", instant(now))
                .put("group_by", group_by.as_str())
                .opt(
                    "aggregation_level",
                    aggregation_level.map(|a| a.as_str().to_string()),
                )
                .opt("event_name", event_name.as_ref())
                .opt("limit", *limit)
                .opt("environment_id", *environment_id)
                .opt(
                    "custom_events_only",
                    custom_events_only.filter(|only| *only),
                );
            q.render(format!(
                "/projects/{project_id}/events/properties/breakdown"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impact::ImpactMetric;
    use temps_analytics_events::types::requests::{AggregationLevel, PropertyColumn};

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-06T12:00:00Z")
            .map(|d| d.with_timezone(&Utc))
            .unwrap()
    }

    fn parse(json: &str) -> Result<SavedInsightDefinition, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn a_definition_round_trips_with_its_kind_tag() {
        let definition = parse(
            r#"{"kind":"breakdown","group_by":"browser","aggregation_level":"visitors","window_days":7}"#,
        )
        .unwrap();
        assert_eq!(definition.kind(), "breakdown");
        let json = serde_json::to_value(&definition).unwrap();
        assert_eq!(json["kind"], "breakdown");
        assert_eq!(json["group_by"], "browser");
        assert_eq!(parse(&json.to_string()).unwrap(), definition);
    }

    #[test]
    fn a_misspelt_field_or_unknown_kind_is_refused() {
        let typo = parse(r#"{"kind":"what_changed","metric":"visitors","window_hour":3}"#);
        assert!(typo.unwrap_err().to_string().contains("window_hour"));
        assert!(parse(r#"{"kind":"sql","query":"select 1"}"#).is_err());
    }

    #[test]
    fn retention_split_rules_are_checked() {
        let needs_key = parse(r#"{"kind":"retention","split":"flag_variant"}"#).unwrap();
        assert!(validate(1, &needs_key)
            .unwrap_err()
            .to_string()
            .contains("needs flag_key"));
        let stray_key = parse(r#"{"kind":"retention","flag_key":"new-checkout"}"#).unwrap();
        assert!(validate(1, &stray_key).is_err());
        let too_many = parse(r#"{"kind":"retention","cohorts":13}"#).unwrap();
        assert!(validate(1, &too_many)
            .unwrap_err()
            .to_string()
            .contains("cohorts must be between 1 and 12 (got 13)"));
    }

    #[test]
    fn impact_needs_the_change_it_is_about() {
        let deployment = parse(r#"{"kind":"impact","change_kind":"deployment"}"#).unwrap();
        assert!(validate(1, &deployment)
            .unwrap_err()
            .to_string()
            .contains("change_id"));
        let instant = parse(r#"{"kind":"impact","change_kind":"instant"}"#).unwrap();
        assert!(validate(1, &instant)
            .unwrap_err()
            .to_string()
            .contains("at"));
        let empty =
            parse(r#"{"kind":"impact","change_kind":"alarm","change_id":4,"metrics":[]}"#).unwrap();
        assert!(validate(1, &empty).is_err());
        let long =
            parse(r#"{"kind":"impact","change_kind":"alarm","change_id":4,"window_hours":169}"#)
                .unwrap();
        assert!(validate(1, &long).is_err());
    }

    #[test]
    fn windows_and_limits_follow_the_endpoint_bounds() {
        let ok = SavedInsightDefinition::FunnelDropOff {
            funnel_id: 3,
            step: 1,
            window_days: Some(90),
            environment_id: None,
        };
        assert!(validate(1, &ok).is_ok());
        for bad in [
            SavedInsightDefinition::FunnelDropOff {
                funnel_id: 3,
                step: 0,
                window_days: None,
                environment_id: None,
            },
            SavedInsightDefinition::FunnelDropOff {
                funnel_id: 3,
                step: 1,
                window_days: Some(91),
                environment_id: None,
            },
            SavedInsightDefinition::WhatChanged {
                metric: ImpactMetric::Visitors,
                window_hours: Some(7 * 24 + 1),
                goal_id: None,
                limit: None,
            },
            SavedInsightDefinition::Breakdown {
                group_by: PropertyColumn::Browser,
                event_name: Some(" ".into()),
                aggregation_level: None,
                window_days: None,
                limit: None,
                environment_id: None,
                custom_events_only: None,
            },
        ] {
            assert!(validate(1, &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn names_and_descriptions_are_trimmed_and_bounded() {
        assert_eq!(
            validate_name(1, "  Weekly signups ").unwrap(),
            "Weekly signups"
        );
        assert!(validate_name(1, "   ").is_err());
        assert!(validate_name(1, &"x".repeat(MAX_NAME_CHARS + 1)).is_err());
        assert_eq!(validate_description(1, Some("  ".into())).unwrap(), None);
        assert!(validate_description(1, Some("y".repeat(MAX_DESCRIPTION_CHARS + 1))).is_err());
    }

    #[test]
    fn run_paths_resolve_relative_windows_against_now() {
        let what = SavedInsightDefinition::WhatChanged {
            metric: ImpactMetric::ErrorRate,
            window_hours: Some(6),
            goal_id: None,
            limit: Some(5),
        };
        assert_eq!(
            run_path(12, &what, now()),
            "/projects/12/insights/what-changed?metric=error_rate&start=2026-12-06T06%3A00%3A00Z&end=2026-12-06T12%3A00%3A00Z&limit=5"
        );
        let funnel = SavedInsightDefinition::FunnelDropOff {
            funnel_id: 3,
            step: 2,
            window_days: None,
            environment_id: Some(4),
        };
        assert_eq!(
            run_path(12, &funnel, now()),
            "/projects/12/insights/funnels/3/drop-off?step=2&start=2026-11-06T12%3A00%3A00Z&end=2026-12-06T12%3A00%3A00Z&environment_id=4"
        );
        let breakdown = SavedInsightDefinition::Breakdown {
            group_by: PropertyColumn::Country,
            event_name: Some("sign up".into()),
            aggregation_level: Some(AggregationLevel::Visitors),
            window_days: Some(1),
            limit: None,
            environment_id: None,
            custom_events_only: None,
        };
        assert_eq!(
            run_path(12, &breakdown, now()),
            "/projects/12/events/properties/breakdown?start_date=2026-12-05T12%3A00%3A00Z&end_date=2026-12-06T12%3A00%3A00Z&group_by=country&aggregation_level=visitors&event_name=sign%20up"
        );
    }

    #[test]
    fn run_paths_carry_every_set_parameter() {
        let retention = SavedInsightDefinition::Retention {
            start_event: Some("signup".into()),
            return_event: None,
            cohorts: Some(4),
            periods: None,
            environment_id: None,
            split: Some(RetentionSplitKind::FlagVariant),
            flag_key: Some("new-checkout".into()),
        };
        assert_eq!(
            run_path(5, &retention, now()),
            "/projects/5/insights/retention?start_event=signup&cohorts=4&split=flag_variant&flag_key=new-checkout"
        );
        let impact = SavedInsightDefinition::Impact {
            change_kind: ChangeKind::Instant,
            change_id: None,
            at: Some(now()),
            metrics: Some(vec![ImpactMetric::ErrorRate, ImpactMetric::P95Latency]),
            goal_id: None,
            window_hours: Some(12),
        };
        assert_eq!(
            run_path(5, &impact, now()),
            "/projects/5/insights/impact?change_kind=instant&at=2026-12-06T12%3A00%3A00Z&metrics=error_rate%2Cp95_latency&window_hours=12"
        );
        assert_eq!(impact.operation_id(), "get_change_impact");
    }
}
