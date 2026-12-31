// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_entities::{
    environments, error_alert_fires, error_alert_rules, error_events, error_groups,
};
use tracing::{error, info, warn};

use super::group_environments;
use super::types::ErrorTrackingError;

/// Error alert rules one project may hold (#1210). Rules are evaluated for
/// every ingested error, so an unbounded rule set is an unbounded per-event
/// cost an API caller controls.
pub const MAX_ERROR_ALERT_RULES_PER_PROJECT: u64 = 100;

/// Status-change notifications one bulk triage request may send. A bulk
/// resolve can select up to 1,000 groups; delivering one notification per
/// group per rule would turn a single click into an unbounded fan-out.
pub const BULK_STATUS_CHANGE_NOTIFICATION_LIMIT: usize = 50;

/// Trigger types that can fire an error alert
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AlertTriggerType {
    /// First event in a new error group or, for a rule limited to an
    /// environment, the group's first event in that environment
    NewIssue,
    /// Resolved/ignored issue gets a new event
    Regression,
    /// Error count exceeds threshold in time window
    Frequency,
    /// First event with a user context in this group
    NewUser,
    /// N unique users affected by this error group
    UserCount,
    /// Issue status changes (resolved, assigned, ignored)
    StatusChange,
}

impl AlertTriggerType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NewIssue => "new_issue",
            Self::Regression => "regression",
            Self::Frequency => "frequency",
            Self::NewUser => "new_user",
            Self::UserCount => "user_count",
            Self::StatusChange => "status_change",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "new_issue" => Some(Self::NewIssue),
            "regression" => Some(Self::Regression),
            "frequency" => Some(Self::Frequency),
            "new_user" => Some(Self::NewUser),
            "user_count" => Some(Self::UserCount),
            "status_change" => Some(Self::StatusChange),
            _ => None,
        }
    }
}

/// Event levels, most severe first. An event that names none is `error`,
/// as Sentry SDKs default to.
pub const EVENT_LEVELS: [&str; 5] = ["fatal", "error", "warning", "info", "debug"];

/// Largest `min_event_count` a rule may require.
pub const MAX_MIN_EVENT_COUNT: i32 = 1_000_000;

/// What a rule does besides notifying, and its filters on the group's event
/// count and the event's level.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleActions {
    /// When the rule fires, also open an issue for the group in the
    /// project's repository, once per group.
    pub open_issue: bool,
    /// Fire only for a group with at least this many events.
    pub min_event_count: Option<i32>,
    /// Fire only for an event at this level or a more severe one.
    pub min_level: Option<String>,
}

/// A change to [`RuleActions`]: `None` keeps a field; `Some(None)` clears a
/// filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleActionsUpdate {
    pub open_issue: Option<bool>,
    pub min_event_count: Option<Option<i32>>,
    pub min_level: Option<Option<String>>,
}

/// Where `level` ranks among [`EVENT_LEVELS`]; an unknown level ranks as
/// `error`. `warn` and `critical` are read as `warning` and `fatal`.
fn level_rank(level: &str) -> usize {
    let level = level.trim().to_ascii_lowercase();
    let level = match level.as_str() {
        "warn" => "warning",
        "critical" => "fatal",
        other => other,
    };
    EVENT_LEVELS
        .iter()
        .position(|known| *known == level)
        .unwrap_or(1)
}

/// Whether an event at `event_level` passes a rule's `min_level`. With no
/// event (a status change) the filter does not apply.
pub(crate) fn event_meets_level(min_level: Option<&str>, event_level: Option<&str>) -> bool {
    match (min_level, event_level) {
        (Some(filter), Some(level)) => level_rank(level) <= level_rank(filter),
        _ => true,
    }
}

fn normalize_min_level(filter: Option<String>) -> Result<Option<String>, ErrorTrackingError> {
    let Some(filter) = filter
        .map(|filter| filter.trim().to_ascii_lowercase())
        .filter(|filter| !filter.is_empty())
    else {
        return Ok(None);
    };
    if !EVENT_LEVELS.contains(&filter.as_str()) {
        return Err(invalid_rule(
            "min_level",
            format!("'{filter}' is not one of {}", EVENT_LEVELS.join(", ")),
        ));
    }
    Ok(Some(filter))
}

fn validate_min_event_count(count: Option<i32>) -> Result<(), ErrorTrackingError> {
    match count {
        Some(count) if !(1..=MAX_MIN_EVENT_COUNT).contains(&count) => Err(invalid_rule(
            "min_event_count",
            format!("must be 1 to {MAX_MIN_EVENT_COUNT}, got {count}"),
        )),
        _ => Ok(()),
    }
}

/// Longest alert rule name, in characters.
pub const MAX_ALERT_RULE_NAME_CHARS: usize = 255;

/// Longest error type a rule can filter on, in characters.
pub const MAX_ERROR_TYPE_FILTER_CHARS: usize = 255;

/// Notification priorities a rule may use.
const VALID_PRIORITIES: [&str; 4] = ["Low", "Normal", "High", "Critical"];

fn invalid_rule(field: &'static str, reason: impl Into<String>) -> ErrorTrackingError {
    ErrorTrackingError::InvalidAlertRule {
        field,
        reason: reason.into(),
    }
}

/// A rule name, trimmed: required and at most [`MAX_ALERT_RULE_NAME_CHARS`].
fn normalize_rule_name(name: &str) -> Result<String, ErrorTrackingError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(invalid_rule("name", "must not be empty"));
    }
    let chars = name.chars().count();
    if chars > MAX_ALERT_RULE_NAME_CHARS {
        return Err(invalid_rule(
            "name",
            format!("must be at most {MAX_ALERT_RULE_NAME_CHARS} characters, got {chars}"),
        ));
    }
    Ok(name.to_string())
}

/// The error type a rule filters on (`error_level_filter`), trimmed. An empty
/// one means "no filter": stored as an empty string it matched no error, so
/// a rule cleared that way never fired again.
fn normalize_error_type_filter(
    filter: Option<String>,
) -> Result<Option<String>, ErrorTrackingError> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let filter = filter.trim();
    if filter.is_empty() {
        return Ok(None);
    }
    let chars = filter.chars().count();
    if chars > MAX_ERROR_TYPE_FILTER_CHARS {
        return Err(invalid_rule(
            "error_level_filter",
            format!("must be at most {MAX_ERROR_TYPE_FILTER_CHARS} characters, got {chars}"),
        ));
    }
    Ok(Some(filter.to_string()))
}

fn validate_priority(priority: &str) -> Result<(), ErrorTrackingError> {
    if VALID_PRIORITIES.contains(&priority) {
        return Ok(());
    }
    Err(invalid_rule(
        "notification_priority",
        format!("'{priority}' is not one of {}", VALID_PRIORITIES.join(", ")),
    ))
}

fn validate_cooldown(cooldown_minutes: i32) -> Result<(), ErrorTrackingError> {
    if cooldown_minutes < 0 {
        return Err(invalid_rule(
            "cooldown_minutes",
            format!("must be zero or more, got {cooldown_minutes}"),
        ));
    }
    Ok(())
}

fn validate_trigger_type(trigger_type: &str) -> Result<(), ErrorTrackingError> {
    if AlertTriggerType::from_str(trigger_type).is_some() {
        return Ok(());
    }
    Err(invalid_rule(
        "trigger_type",
        format!(
            "'{trigger_type}' is not one of new_issue, regression, frequency, new_user, \
             user_count, status_change"
        ),
    ))
}

/// Keys a trigger type reads from its config. A key outside these is a typo
/// or a field meant for another type, and silently has no effect.
fn trigger_config_keys(trigger_type: &str) -> &'static [&'static str] {
    match AlertTriggerType::from_str(trigger_type) {
        Some(AlertTriggerType::Frequency) => &["count", "window_minutes"],
        // `threshold` is what consoles before #1749 saved.
        Some(AlertTriggerType::UserCount) => &["count", "threshold"],
        Some(AlertTriggerType::StatusChange) => &["statuses"],
        _ => &[],
    }
}

/// Refuses a supplied trigger config that is not an object or names a key
/// its trigger type does not read.
fn check_trigger_config_keys(
    trigger_type: &str,
    trigger_config: &serde_json::Value,
) -> Result<(), ErrorTrackingError> {
    let Some(object) = trigger_config.as_object() else {
        return Err(invalid_rule("trigger_config", "must be a JSON object"));
    };
    let allowed = trigger_config_keys(trigger_type);
    let mut unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    let accepted = if allowed.is_empty() {
        "it takes no settings ({})".to_string()
    } else {
        format!("it accepts {}", allowed.join(", "))
    };
    Err(invalid_rule(
        "trigger_config",
        format!(
            "unknown key(s) {} for trigger type '{trigger_type}'; {accepted}",
            unknown.join(", ")
        ),
    ))
}

/// Longest window a frequency rule can count over (30 days).
pub const MAX_FREQUENCY_WINDOW_MINUTES: i64 = 30 * 24 * 60;

/// Refuse a trigger config that could never evaluate. A window that overflows
/// date arithmetic used to panic ingest for every later event in a group, so
/// one saved rule lost events until someone found and deleted it.
fn validate_trigger_config(
    trigger_type: &str,
    trigger_config: &serde_json::Value,
) -> Result<(), ErrorTrackingError> {
    match AlertTriggerType::from_str(trigger_type) {
        Some(AlertTriggerType::Frequency) => {}
        Some(AlertTriggerType::UserCount) => return validate_user_count_config(trigger_config),
        Some(AlertTriggerType::StatusChange) => {
            return validate_status_change_config(trigger_config)
        }
        _ => return Ok(()),
    }
    let config: FrequencyConfig =
        serde_json::from_value(trigger_config.clone()).map_err(|error| {
            invalid_rule(
                "trigger_config",
                format!("'{trigger_type}' expects count and window_minutes: {error}"),
            )
        })?;
    if config.count < 1 {
        return Err(invalid_rule(
            "trigger_config",
            format!(
                "frequency rule count must be at least 1, got {}",
                config.count
            ),
        ));
    }
    if !(1..=MAX_FREQUENCY_WINDOW_MINUTES).contains(&config.window_minutes) {
        return Err(invalid_rule(
            "trigger_config",
            format!(
                "frequency rule window_minutes must be between 1 and \
                 {MAX_FREQUENCY_WINDOW_MINUTES}, got {}",
                config.window_minutes
            ),
        ));
    }
    Ok(())
}

/// Status changes a `status_change` rule can name: the group statuses, plus
/// `assigned`, which an assignment reports as its change.
const STATUS_CHANGE_STATUSES: [&str; 4] = ["unresolved", "resolved", "ignored", "assigned"];

/// `{}` fires on any status change. A `statuses` that is not a list of known
/// status names would fail to decode at evaluation, and an undecodable config
/// is treated as "any status", so the rule would silently ignore the
/// restriction it was saved with. An empty list could never fire.
fn validate_status_change_config(
    trigger_config: &serde_json::Value,
) -> Result<(), ErrorTrackingError> {
    let Some(statuses) = trigger_config.get("statuses") else {
        return Ok(());
    };
    let accepted = STATUS_CHANGE_STATUSES.join(", ");
    let Some(statuses) = statuses.as_array() else {
        return Err(invalid_rule(
            "trigger_config",
            format!(
                "'status_change' statuses must be a list of status names ({accepted}), \
                 got {statuses}; omit it to fire on any status change"
            ),
        ));
    };
    if statuses.is_empty() {
        return Err(invalid_rule(
            "trigger_config",
            "'status_change' statuses is empty, so the rule could never fire; omit it to \
             fire on any status change"
                .to_string(),
        ));
    }
    for status in statuses {
        if !status
            .as_str()
            .is_some_and(|name| STATUS_CHANGE_STATUSES.contains(&name))
        {
            return Err(invalid_rule(
                "trigger_config",
                format!("'status_change' status {status} is not one of {accepted}"),
            ));
        }
    }
    Ok(())
}

/// A user count rule without a count of at least 1 could never fire, and
/// nothing would say so.
fn validate_user_count_config(
    trigger_config: &serde_json::Value,
) -> Result<(), ErrorTrackingError> {
    let config: UserCountConfig =
        serde_json::from_value(trigger_config.clone()).map_err(|error| {
            invalid_rule(
                "trigger_config",
                format!("'user_count' expects a user threshold in count: {error}"),
            )
        })?;
    if config.count < 1 {
        // The console calls this value the threshold; older clients sent it
        // as `threshold`.
        return Err(invalid_rule(
            "trigger_config",
            format!(
                "user count rule threshold (count) must be at least 1, got {}",
                config.count
            ),
        ));
    }
    Ok(())
}

/// Start of a frequency rule's window, or `None` when `window_minutes` can't be
/// represented. Saves refuse such a value, but a rule stored before that check
/// existed still reaches here on the ingest path, which must not panic.
fn frequency_window_start(
    now: chrono::DateTime<Utc>,
    window_minutes: i64,
) -> Option<chrono::DateTime<Utc>> {
    now.checked_sub_signed(Duration::try_minutes(window_minutes)?)
}

/// Configuration for frequency-based triggers
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrequencyConfig {
    pub count: i64,
    pub window_minutes: i64,
}

/// Configuration for user count triggers
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "StoredUserCountConfig")]
pub struct UserCountConfig {
    pub count: i64,
}

/// A user count config as stored. Consoles before #1749 saved the value as
/// `threshold`, which the server never read, and could also carry a `count`
/// left over from a frequency rule. `count` wins when both are present (as the
/// console reads it back); `threshold` alone is read as the count. A serde
/// alias would refuse the both-present shape as a duplicate field, silencing
/// rules that worked before.
#[derive(Deserialize)]
struct StoredUserCountConfig {
    count: Option<i64>,
    threshold: Option<i64>,
}

impl TryFrom<StoredUserCountConfig> for UserCountConfig {
    type Error = &'static str;

    fn try_from(stored: StoredUserCountConfig) -> Result<Self, Self::Error> {
        stored
            .count
            .or(stored.threshold)
            .map(|count| Self { count })
            .ok_or("missing field `count`")
    }
}

/// Configuration for status change triggers
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusChangeConfig {
    /// Which statuses to trigger on (e.g., ["resolved", "assigned"])
    pub statuses: Vec<String>,
}

/// Events of the group stored after the one being evaluated, in the same
/// batch. The group row and the event table already count them; an
/// evaluation subtracts them, so each event sees the group as it was when
/// that event arrived, as it would have one event at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LaterInBatch {
    /// Later events of the group.
    pub events: i64,
    /// Later events of the group that carry a visitor.
    pub visitor_events: i64,
    /// Row IDs of the later events that carry a visitor, left out of a
    /// count of distinct users: a user only a later event brings is not one
    /// yet. Bounded by the batch size.
    pub visitor_event_ids: Vec<i64>,
    /// Row IDs of the later events that name a user in any way. Bounded by
    /// the batch size.
    pub user_event_ids: Vec<i64>,
}

impl LaterInBatch {
    /// The group as it was when the evaluated event arrived.
    fn group_as_of(&self, group: &error_groups::Model) -> error_groups::Model {
        let mut group = group.clone();
        let later = i32::try_from(self.events).unwrap_or(i32::MAX);
        group.total_count = group.total_count.saturating_sub(later).max(1);
        group
    }
}

/// The event rules are evaluated for.
#[derive(Debug, Clone, Default)]
pub(crate) struct EvaluatedEvent<'a> {
    pub has_user_context: bool,
    pub level: Option<&'a str>,
    /// Where the event happened. A rule with an environment filter is judged
    /// on this, not on where the group was first seen.
    pub environment_id: Option<i32>,
    /// This is the group's first event in `environment_id`.
    pub reached_environment: bool,
    pub later: LaterInBatch,
    /// The later events of the batch in the same environment.
    pub later_in_environment: LaterInBatch,
}

impl EvaluatedEvent<'_> {
    /// The later events a rule must not count: a rule with an environment
    /// filter counts only that environment, which is this event's.
    fn later_for(&self, rule: &error_alert_rules::Model) -> &LaterInBatch {
        if rule.environment_filter.is_some() {
            &self.later_in_environment
        } else {
            &self.later
        }
    }
}

/// Result of alert evaluation — carries rich context for notification rendering
#[derive(Debug, Clone)]
pub struct AlertNotification {
    pub rule_id: i32,
    /// When the fire was recorded; with the rule and group it names the
    /// fire row its delivery result is written to.
    pub fired_at: chrono::DateTime<Utc>,
    pub rule_name: String,
    pub trigger_type: String,
    pub group_title: String,
    pub group_id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub priority: String,
    pub message: String,
    // Enriched fields (set by ErrorTrackingService after evaluation)
    pub project_name: Option<String>,
    pub project_slug: Option<String>,
    pub environment_name: Option<String>,
    pub error_type: String,
    pub total_count: i32,
    pub first_seen: String,
    pub last_seen: String,
    /// The rule also opens an issue for the group in the repository.
    pub open_issue: bool,
    /// The group's number in its project; with the slug it is the short ID.
    pub short_id_number: Option<i32>,
}

impl AlertNotification {
    /// `SLUG-12`, once enrichment has set the project slug.
    pub fn short_id(&self) -> Option<String> {
        match (self.project_slug.as_deref(), self.short_id_number) {
            (Some(slug), Some(number)) => Some(super::group_workflow::short_id::format_short_id(
                slug, number,
            )),
            _ => None,
        }
    }
}

/// What became of an alert's notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertDelivery {
    Sent,
    /// Not sent, and why: no destination is configured, a similar
    /// notification was sent moments ago, or the provider failed.
    NotSent {
        reason: String,
    },
}

impl AlertDelivery {
    pub fn not_sent(reason: impl Into<String>) -> Self {
        Self::NotSent {
            reason: reason.into(),
        }
    }
}

/// Service for evaluating error alert rules and firing notifications
/// One time a rule fired, with the group it fired for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertRuleFire {
    pub id: i32,
    pub fired_at: chrono::DateTime<Utc>,
    pub notification_sent: bool,
    /// Why the notification was not sent, when it was not.
    pub notification_error: Option<String>,
    pub group_id: i32,
    /// `SLUG-12`; `None` only for a group an older binary inserted.
    pub group_short_id: Option<String>,
    pub group_title: String,
    pub group_status: String,
}

/// Days a rule's fires are kept, except a `new_issue` rule's: those say a
/// group was already announced, so they are kept for good.
pub const ALERT_FIRE_RETENTION_DAYS: i64 = 30;

/// When a rule last fired and how often in the last day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuleFireSummary {
    pub last_fired_at: Option<chrono::DateTime<Utc>>,
    pub fires_24h: u64,
}

impl RuleFireSummary {
    /// Days the rule's fires are kept; `None` for a `new_issue` rule, whose
    /// fires are kept for good.
    pub fn retention_days(trigger_type: &str) -> Option<i64> {
        (trigger_type != AlertTriggerType::NewIssue.as_str()).then_some(ALERT_FIRE_RETENTION_DAYS)
    }
}

#[derive(Debug, FromQueryResult)]
struct RuleFireSummaryRow {
    rule_id: i32,
    last_fired_at: Option<chrono::DateTime<Utc>>,
    fires_24h: i64,
}

/// A page of a rule's fires, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertRuleFirePage {
    pub fires: Vec<AlertRuleFire>,
    pub page: u64,
    pub page_size: u64,
    pub total: u64,
}

#[derive(Debug, FromQueryResult)]
struct AlertRuleFireRow {
    id: i32,
    fired_at: chrono::DateTime<Utc>,
    notification_sent: bool,
    notification_error: Option<String>,
    group_id: i32,
    group_title: String,
    group_status: String,
    short_id_number: Option<i32>,
    project_slug: String,
}

/// The environment an alert names: the rule's, or where the group was first
/// seen for a rule that covers every environment.
fn alert_environment(rule: &error_alert_rules::Model, group: &error_groups::Model) -> Option<i32> {
    rule.environment_filter.or(group.environment_id)
}

/// The events of `group_ids` ([`ErrorAlertService::rule_groups`]) a rule
/// counts: those of its environment, or all.
fn rule_events(
    rule: &error_alert_rules::Model,
    group_ids: Vec<i32>,
) -> sea_orm::Select<error_events::Entity> {
    let events =
        error_events::Entity::find().filter(error_events::Column::ErrorGroupId.is_in(group_ids));
    match rule.environment_filter {
        Some(environment_id) => {
            events.filter(error_events::Column::EnvironmentId.eq(environment_id))
        }
        None => events,
    }
}

pub struct ErrorAlertService {
    db: Arc<DatabaseConnection>,
}

impl ErrorAlertService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Evaluate rules after a new error group is created.
    /// Checks: new_issue, new_user rules.
    pub async fn evaluate_new_group(
        &self,
        group: &error_groups::Model,
        has_user_context: bool,
        event_level: Option<&str>,
    ) -> Vec<AlertNotification> {
        let Some(rules) = self.enabled_rules(group.project_id).await else {
            return Vec::new();
        };
        self.evaluate_new_group_with_rules(
            &rules,
            group,
            &EvaluatedEvent {
                has_user_context,
                level: event_level,
                environment_id: group.environment_id,
                reached_environment: true,
                ..Default::default()
            },
        )
        .await
    }

    /// The project's enabled rules, loaded once for several evaluations;
    /// `None` (logged) when they cannot be read, as no rule then fires.
    pub(crate) async fn enabled_rules(
        &self,
        project_id: i32,
    ) -> Option<Vec<error_alert_rules::Model>> {
        match self.get_enabled_rules(project_id).await {
            Ok(rules) => Some(rules),
            Err(e) => {
                error!(
                    "Failed to load alert rules for project {}: {}",
                    project_id, e
                );
                None
            }
        }
    }

    /// [`Self::evaluate_new_group`] against rules already loaded.
    pub(crate) async fn evaluate_new_group_with_rules(
        &self,
        rules: &[error_alert_rules::Model],
        group: &error_groups::Model,
        event: &EvaluatedEvent<'_>,
    ) -> Vec<AlertNotification> {
        let group = &event.later.group_as_of(group);
        let mut notifications = Vec::new();
        for rule in rules {
            if !self.matches_event(rule, group, event) {
                continue;
            }

            let trigger_type = match AlertTriggerType::from_str(&rule.trigger_type) {
                Some(t) => t,
                None => continue,
            };

            let should_fire = match trigger_type {
                AlertTriggerType::NewIssue => true,
                AlertTriggerType::NewUser if event.has_user_context => true,
                _ => false,
            };

            if should_fire {
                if let Some(notification) = self.try_fire_rule(rule, group, &trigger_type).await {
                    notifications.push(notification);
                }
            }
        }

        notifications
    }

    /// Evaluate rules after an event is added to an existing group.
    /// Checks: regression, frequency, new_user, user_count rules, and
    /// new_issue rules with a minimum event count, which cannot fire when
    /// the group is created (it has one event then): they fire once per
    /// group, at the first event that finds the group at or past the count
    /// (and passing the rule's other filters). A new_issue rule with an
    /// environment filter and no minimum count fires at the group's first
    /// event in that environment.
    /// Uses pre_ingestion_status for regression detection (the status before the new event was added).
    pub async fn evaluate_event_added_with_status(
        &self,
        group: &error_groups::Model,
        has_user_context: bool,
        pre_ingestion_status: &str,
        event_level: Option<&str>,
    ) -> Vec<AlertNotification> {
        let Some(rules) = self.enabled_rules(group.project_id).await else {
            return Vec::new();
        };
        self.evaluate_event_added_with_rules(
            &rules,
            group,
            pre_ingestion_status,
            &EvaluatedEvent {
                has_user_context,
                level: event_level,
                environment_id: group.environment_id,
                ..Default::default()
            },
        )
        .await
    }

    /// [`Self::evaluate_event_added_with_status`] against rules already
    /// loaded.
    pub(crate) async fn evaluate_event_added_with_rules(
        &self,
        rules: &[error_alert_rules::Model],
        group: &error_groups::Model,
        pre_ingestion_status: &str,
        event: &EvaluatedEvent<'_>,
    ) -> Vec<AlertNotification> {
        let group = &event.later.group_as_of(group);
        let mut notifications = Vec::new();
        for rule in rules {
            if !self.matches_event(rule, group, event) {
                continue;
            }

            let trigger_type = match AlertTriggerType::from_str(&rule.trigger_type) {
                Some(t) => t,
                None => continue,
            };

            let should_fire = match &trigger_type {
                // `matches_event` already checked the count.
                AlertTriggerType::NewIssue if rule.min_event_count.is_some() => {
                    !self.has_fired_for_group(rule, group).await
                        && !self.is_known_arrival(rule, group).await
                }
                AlertTriggerType::NewIssue => {
                    rule.environment_filter.is_some() && event.reached_environment
                }
                AlertTriggerType::Regression => {
                    // Use the pre-ingestion status to detect regression correctly
                    pre_ingestion_status == "resolved" || pre_ingestion_status == "ignored"
                }
                AlertTriggerType::Frequency => {
                    self.check_frequency_trigger(rule, group, event.later_for(rule))
                        .await
                }
                AlertTriggerType::NewUser if event.has_user_context => {
                    self.check_new_user_trigger(rule, group, event.later_for(rule))
                        .await
                }
                AlertTriggerType::UserCount => {
                    self.check_user_count_trigger(rule, group, event.later_for(rule))
                        .await
                }
                _ => false,
            };

            if should_fire {
                if let Some(notification) = self.try_fire_rule(rule, group, &trigger_type).await {
                    notifications.push(notification);
                }
            }
        }

        notifications
    }

    /// Evaluate rules after an error group status change.
    /// Checks: status_change rules.
    pub async fn evaluate_status_change(
        &self,
        group: &error_groups::Model,
        new_status: &str,
    ) -> Vec<AlertNotification> {
        let mut notifications = Vec::new();

        let rules = match self.get_enabled_rules(group.project_id).await {
            Ok(rules) => rules,
            Err(e) => {
                error!(
                    "Failed to load alert rules for project {}: {}",
                    group.project_id, e
                );
                return notifications;
            }
        };

        let seen = self
            .rule_environments_seen(&rules, std::slice::from_ref(group))
            .await;
        for rule in &rules {
            if !self.matches_status_change(rule, group, &seen) {
                continue;
            }

            let trigger_type = match AlertTriggerType::from_str(&rule.trigger_type) {
                Some(t) => t,
                None => continue,
            };

            if trigger_type != AlertTriggerType::StatusChange {
                continue;
            }

            let should_fire =
                match serde_json::from_value::<StatusChangeConfig>(rule.trigger_config.clone()) {
                    Ok(config) => config.statuses.contains(&new_status.to_string()),
                    Err(_) => true, // No config means trigger on any status change
                };

            if should_fire {
                if let Some(notification) = self.try_fire_rule(rule, group, &trigger_type).await {
                    notifications.push(notification);
                }
            }
        }

        notifications
    }

    /// Evaluate `status_change` rules for many groups changed by one bulk
    /// triage request (ADR 111, D1).
    ///
    /// Same rules, filters and cooldown as [`Self::evaluate_status_change`],
    /// but the work is bounded by the number of rules rather than by the
    /// number of groups: one cooldown query and one fire insert per rule, not
    /// per group. Notifications are capped at
    /// [`BULK_STATUS_CHANGE_NOTIFICATION_LIMIT`], because one triage click
    /// must not fan out into a thousand deliveries; a fire is recorded only
    /// for a group that is actually notified, so the rest stay eligible for
    /// the next request.
    pub async fn evaluate_status_change_many(
        &self,
        project_id: i32,
        groups: &[error_groups::Model],
        new_status: &str,
    ) -> Vec<AlertNotification> {
        if groups.is_empty() {
            return Vec::new();
        }
        let rules = match self.get_enabled_rules(project_id).await {
            Ok(rules) => rules,
            Err(e) => {
                error!("Failed to load alert rules for project {project_id}: {e}");
                return Vec::new();
            }
        };
        let mut notifications = Vec::new();
        let mut budget = BULK_STATUS_CHANGE_NOTIFICATION_LIMIT;
        let mut suppressed = 0_usize;
        let seen = self.rule_environments_seen(&rules, groups).await;
        for rule in &rules {
            if AlertTriggerType::from_str(&rule.trigger_type)
                != Some(AlertTriggerType::StatusChange)
            {
                continue;
            }
            let fires_on_this_status =
                match serde_json::from_value::<StatusChangeConfig>(rule.trigger_config.clone()) {
                    Ok(config) => config.statuses.iter().any(|s| s == new_status),
                    // No config means "any status change", as for one group.
                    Err(_) => true,
                };
            if !fires_on_this_status {
                continue;
            }
            let candidates: Vec<&error_groups::Model> = groups
                .iter()
                .filter(|group| self.matches_status_change(rule, group, &seen))
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let cooling_down = self
                .groups_in_cooldown(rule, &candidates.iter().map(|g| g.id).collect::<Vec<_>>())
                .await;
            let eligible: Vec<&error_groups::Model> = candidates
                .into_iter()
                .filter(|group| !cooling_down.contains(&group.id))
                .collect();
            let (notify, over_budget) = eligible.split_at(eligible.len().min(budget));
            suppressed += over_budget.len();
            if notify.is_empty() {
                continue;
            }
            budget -= notify.len();
            let fired_at = self
                .record_fires(rule, &notify.iter().map(|g| g.id).collect::<Vec<_>>())
                .await;
            for group in notify {
                info!(
                    "Alert rule '{}' (type: status_change) fired for error group {} in project {}",
                    rule.name, group.id, group.project_id
                );
                notifications.push(AlertNotification {
                    rule_id: rule.id,
                    fired_at,
                    rule_name: rule.name.clone(),
                    trigger_type: AlertTriggerType::StatusChange.as_str().to_string(),
                    group_title: group.title.clone(),
                    group_id: group.id,
                    project_id: group.project_id,
                    environment_id: alert_environment(rule, group),
                    priority: rule.notification_priority.clone(),
                    message: format!("Error group status changed to '{new_status}'."),
                    project_name: None,
                    project_slug: None,
                    environment_name: None,
                    error_type: group.error_type.clone(),
                    total_count: group.total_count,
                    first_seen: group.first_seen.to_rfc3339(),
                    last_seen: group.last_seen.to_rfc3339(),
                    open_issue: rule.open_issue,
                    short_id_number: group.short_id_number,
                });
            }
        }
        if suppressed > 0 {
            warn!(
                project_id,
                suppressed,
                "Bulk status change produced more alert notifications than the per-request limit of {}; the rest were not sent and not recorded as fired",
                BULK_STATUS_CHANGE_NOTIFICATION_LIMIT
            );
        }
        notifications
    }

    /// Which of `group_ids` have fired `rule` inside its cooldown window.
    /// One query for the whole set.
    async fn groups_in_cooldown(
        &self,
        rule: &error_alert_rules::Model,
        group_ids: &[i32],
    ) -> std::collections::HashSet<i32> {
        let threshold = Utc::now() - Duration::minutes(i64::from(rule.cooldown_minutes));
        match error_alert_fires::Entity::find()
            .filter(error_alert_fires::Column::RuleId.eq(rule.id))
            .filter(error_alert_fires::Column::ErrorGroupId.is_in(group_ids.to_vec()))
            .filter(error_alert_fires::Column::FiredAt.gte(threshold))
            .all(self.db.as_ref())
            .await
        {
            Ok(fires) => fires.into_iter().map(|fire| fire.error_group_id).collect(),
            Err(e) => {
                error!(
                    "Failed to read alert fires for rule {}: {}; treating every group as cooling down",
                    rule.id, e
                );
                group_ids.iter().copied().collect()
            }
        }
    }

    /// Record one fire per group in a single insert, and one `alert_fired`
    /// entry per group in their activity in another. A fire starts unsent;
    /// [`Self::record_delivery`] writes what became of its notification.
    /// Returns the time the fires were recorded at.
    async fn record_fires(
        &self,
        rule: &error_alert_rules::Model,
        group_ids: &[i32],
    ) -> chrono::DateTime<Utc> {
        let now = Utc::now();
        if group_ids.is_empty() {
            return now;
        }
        let rule_id = rule.id;
        let fires = group_ids
            .iter()
            .map(|group_id| error_alert_fires::ActiveModel {
                rule_id: Set(rule_id),
                error_group_id: Set(*group_id),
                fired_at: Set(now),
                notification_sent: Set(false),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        if let Err(e) = error_alert_fires::Entity::insert_many(fires)
            .exec(self.db.as_ref())
            .await
        {
            error!(
                "Failed to record {} alert fires for rule {}: {}",
                group_ids.len(),
                rule_id,
                e
            );
        }
        self.record_fired_activity(rule, group_ids).await;
        now
    }

    /// Write what became of a fire's notification. A failed write is logged.
    pub async fn record_delivery(
        &self,
        rule_id: i32,
        group_id: i32,
        fired_at: chrono::DateTime<Utc>,
        delivery: &AlertDelivery,
    ) {
        let (sent, reason) = match delivery {
            AlertDelivery::Sent => (true, None),
            AlertDelivery::NotSent { reason } => (false, Some(reason.clone())),
        };
        let result = error_alert_fires::Entity::update_many()
            .col_expr(error_alert_fires::Column::NotificationSent, sent.into())
            .col_expr(error_alert_fires::Column::NotificationError, reason.into())
            .filter(error_alert_fires::Column::RuleId.eq(rule_id))
            .filter(error_alert_fires::Column::ErrorGroupId.eq(group_id))
            .filter(error_alert_fires::Column::FiredAt.eq(fired_at))
            .exec(self.db.as_ref())
            .await;
        if let Err(e) = result {
            error!(
                "Failed to record the notification result of alert rule {} for group {}: {}",
                rule_id, group_id, e
            );
        }
    }

    /// The groups' activity says the rule fired. A failed write is logged
    /// and never stops the alert.
    async fn record_fired_activity(&self, rule: &error_alert_rules::Model, group_ids: &[i32]) {
        let details = super::group_workflow::ActivityDetails {
            rule_id: Some(rule.id),
            rule_name: Some(rule.name.clone()),
            ..Default::default()
        };
        if let Err(e) = super::group_workflow::activity::record_many(
            self.db.as_ref(),
            rule.project_id,
            group_ids,
            super::group_workflow::ActivityKind::AlertFired,
            None,
            &details,
        )
        .await
        {
            warn!(
                "Failed to record the alert_fired activity of rule {} for {} groups in project {}: {}",
                rule.id,
                group_ids.len(),
                rule.project_id,
                e
            );
        }
    }

    // === CRUD operations for alert rules ===

    pub async fn list_rules(
        &self,
        project_id: i32,
    ) -> Result<Vec<error_alert_rules::Model>, ErrorTrackingError> {
        // A missing project is a 404, not an empty list of rules.
        if !temps_entities::projects::live_project_exists(self.db.as_ref(), project_id).await? {
            return Err(ErrorTrackingError::ProjectNotFound { project_id });
        }
        let rules = error_alert_rules::Entity::find()
            .filter(error_alert_rules::Column::ProjectId.eq(project_id))
            .order_by_desc(error_alert_rules::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;
        Ok(rules)
    }

    /// When each of the project's rules last fired and how often in the
    /// last day, in one grouped query; a rule that never fired is absent.
    /// With `rule_id`, only that rule.
    pub async fn fire_summaries(
        &self,
        project_id: i32,
        rule_id: Option<i32>,
    ) -> Result<std::collections::HashMap<i32, RuleFireSummary>, ErrorTrackingError> {
        let rows = RuleFireSummaryRow::find_by_statement(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            r#"SELECT f.rule_id,
                      MAX(f.fired_at) AS last_fired_at,
                      COUNT(*) FILTER (WHERE f.fired_at >= now() - interval '24 hours') AS fires_24h
                 FROM error_alert_fires f
                 JOIN error_alert_rules r ON r.id = f.rule_id
                WHERE r.project_id = $1 AND ($2::int IS NULL OR r.id = $2)
                GROUP BY f.rule_id"#,
            [project_id.into(), rule_id.into()],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.rule_id,
                    RuleFireSummary {
                        last_fired_at: row.last_fired_at,
                        fires_24h: row.fires_24h.max(0) as u64,
                    },
                )
            })
            .collect())
    }

    /// When the rule last fired and how often in the last day.
    pub async fn fire_summary(
        &self,
        project_id: i32,
        rule_id: i32,
    ) -> Result<RuleFireSummary, ErrorTrackingError> {
        Ok(self
            .fire_summaries(project_id, Some(rule_id))
            .await?
            .remove(&rule_id)
            .unwrap_or_default())
    }

    pub async fn get_rule(
        &self,
        rule_id: i32,
        project_id: i32,
    ) -> Result<error_alert_rules::Model, ErrorTrackingError> {
        error_alert_rules::Entity::find_by_id(rule_id)
            .filter(error_alert_rules::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(ErrorTrackingError::AlertRuleNotFound {
                project_id,
                rule_id,
            })
    }

    /// The rule's fires, newest first: when it fired, for which group, and
    /// whether its notification was sent. Fires older than the retention
    /// period are cleaned up ([`Self::cleanup_old_fires`]), except a
    /// `new_issue` rule's, which are kept for good.
    pub async fn list_rule_fires(
        &self,
        project_id: i32,
        rule_id: i32,
        page: u64,
        page_size: u64,
    ) -> Result<AlertRuleFirePage, ErrorTrackingError> {
        // The rule must be the project's: another project's rule is a 404.
        self.get_rule(rule_id, project_id).await?;
        let page = temps_core::pagination::clamp_page(Some(page));
        let page_size = page_size.clamp(1, 100);
        let total = error_alert_fires::Entity::find()
            .filter(error_alert_fires::Column::RuleId.eq(rule_id))
            .count(self.db.as_ref())
            .await?;
        let rows = AlertRuleFireRow::find_by_statement(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            r#"SELECT f.id, f.fired_at, f.notification_sent, f.notification_error, g.id AS group_id,
                      g.title AS group_title, g.status AS group_status,
                      g.short_id_number, p.slug AS project_slug
                 FROM error_alert_fires f
                 JOIN error_groups g ON g.id = f.error_group_id AND g.project_id = $1
                 JOIN projects p ON p.id = g.project_id
                WHERE f.rule_id = $2
                ORDER BY f.fired_at DESC, f.id DESC
                LIMIT $3 OFFSET $4"#,
            [
                project_id.into(),
                rule_id.into(),
                (page_size as i64).into(),
                ((page - 1).saturating_mul(page_size) as i64).into(),
            ],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(AlertRuleFirePage {
            fires: rows
                .into_iter()
                .map(|row| AlertRuleFire {
                    id: row.id,
                    fired_at: row.fired_at,
                    notification_sent: row.notification_sent,
                    notification_error: row.notification_error,
                    group_id: row.group_id,
                    group_short_id: row.short_id_number.map(|number| {
                        super::group_workflow::short_id::format_short_id(&row.project_slug, number)
                    }),
                    group_title: row.group_title,
                    group_status: row.group_status,
                })
                .collect(),
            page,
            page_size,
            total,
        })
    }

    /// Refuses an environment filter naming an environment the project does
    /// not have (another project's, a deleted one, or none at all).
    async fn ensure_environment_in_project<C: ConnectionTrait>(
        conn: &C,
        project_id: i32,
        environment_id: i32,
    ) -> Result<(), ErrorTrackingError> {
        let found = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .count(conn)
            .await?;
        if found == 0 {
            return Err(ErrorTrackingError::AlertRuleEnvironmentNotFound {
                project_id,
                environment_id,
            });
        }
        Ok(())
    }

    /// Refuses a name another rule of the project already has (compared
    /// case-insensitively). A project holds at most
    /// [`MAX_ERROR_ALERT_RULES_PER_PROJECT`] rules, so this reads a bounded set.
    async fn ensure_name_free<C: ConnectionTrait>(
        conn: &C,
        project_id: i32,
        name: &str,
        except_rule_id: Option<i32>,
    ) -> Result<(), ErrorTrackingError> {
        let names: Vec<(i32, String)> = error_alert_rules::Entity::find()
            .select_only()
            .column(error_alert_rules::Column::Id)
            .column(error_alert_rules::Column::Name)
            .filter(error_alert_rules::Column::ProjectId.eq(project_id))
            .into_tuple()
            .all(conn)
            .await?;
        let wanted = name.to_lowercase();
        if let Some((rule_id, existing)) = names
            .into_iter()
            .find(|(id, existing)| Some(*id) != except_rule_id && existing.to_lowercase() == wanted)
        {
            return Err(ErrorTrackingError::AlertRuleNameTaken {
                project_id,
                name: existing,
                rule_id,
            });
        }
        Ok(())
    }

    /// Locks the project row so concurrent writes to one project's rules
    /// serialize (limit and name checks), or reports it missing.
    async fn lock_project<C: ConnectionTrait>(
        conn: &C,
        project_id: i32,
    ) -> Result<(), ErrorTrackingError> {
        temps_entities::projects::Entity::find_by_id(project_id)
            .filter(temps_entities::projects::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(conn)
            .await?
            .map(|_| ())
            .ok_or(ErrorTrackingError::ProjectNotFound { project_id })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_rule(
        &self,
        project_id: i32,
        name: String,
        trigger_type: String,
        trigger_config: serde_json::Value,
        environment_filter: Option<i32>,
        error_level_filter: Option<String>,
        notification_priority: String,
        cooldown_minutes: i32,
        enabled: bool,
        actions: RuleActions,
    ) -> Result<error_alert_rules::Model, ErrorTrackingError> {
        let name = normalize_rule_name(&name)?;
        validate_min_event_count(actions.min_event_count)?;
        let min_level = normalize_min_level(actions.min_level)?;
        validate_trigger_type(&trigger_type)?;
        validate_priority(&notification_priority)?;
        validate_cooldown(cooldown_minutes)?;
        check_trigger_config_keys(&trigger_type, &trigger_config)?;
        validate_trigger_config(&trigger_type, &trigger_config)?;
        let error_level_filter = normalize_error_type_filter(error_level_filter)?;

        let now = Utc::now();
        let rule = error_alert_rules::ActiveModel {
            project_id: Set(project_id),
            name: Set(name.clone()),
            trigger_type: Set(trigger_type),
            trigger_config: Set(trigger_config),
            environment_filter: Set(environment_filter),
            error_level_filter: Set(error_level_filter),
            notification_priority: Set(notification_priority),
            cooldown_minutes: Set(cooldown_minutes),
            enabled: Set(enabled),
            open_issue: Set(actions.open_issue),
            min_event_count: Set(actions.min_event_count),
            min_level: Set(min_level),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };

        // Count and insert under a lock on the project row so concurrent
        // creations for one project serialize and cannot overshoot the limit.
        // Dropping the transaction on an early return rolls it back.
        let txn = self.db.begin().await?;
        Self::lock_project(&txn, project_id).await?;
        if let Some(environment_id) = environment_filter {
            Self::ensure_environment_in_project(&txn, project_id, environment_id).await?;
        }
        Self::ensure_name_free(&txn, project_id, &name, None).await?;
        let existing = error_alert_rules::Entity::find()
            .filter(error_alert_rules::Column::ProjectId.eq(project_id))
            .count(&txn)
            .await?;
        if existing >= MAX_ERROR_ALERT_RULES_PER_PROJECT {
            txn.rollback().await?;
            return Err(ErrorTrackingError::AlertRuleLimitReached {
                project_id,
                existing,
                limit: MAX_ERROR_ALERT_RULES_PER_PROJECT,
            });
        }
        let result = rule.insert(&txn).await?;
        txn.commit().await?;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_rule(
        &self,
        rule_id: i32,
        project_id: i32,
        name: Option<String>,
        trigger_type: Option<String>,
        trigger_config: Option<serde_json::Value>,
        environment_filter: Option<Option<i32>>,
        error_level_filter: Option<Option<String>>,
        notification_priority: Option<String>,
        cooldown_minutes: Option<i32>,
        enabled: Option<bool>,
        actions: RuleActionsUpdate,
    ) -> Result<error_alert_rules::Model, ErrorTrackingError> {
        let name = name.as_deref().map(normalize_rule_name).transpose()?;
        if let Some(count) = actions.min_event_count {
            validate_min_event_count(count)?;
        }
        let min_level = actions.min_level.map(normalize_min_level).transpose()?;
        if let Some(trigger_type) = trigger_type.as_deref() {
            validate_trigger_type(trigger_type)?;
        }
        if let Some(priority) = notification_priority.as_deref() {
            validate_priority(priority)?;
        }
        if let Some(cooldown) = cooldown_minutes {
            validate_cooldown(cooldown)?;
        }
        let error_level_filter = error_level_filter
            .map(normalize_error_type_filter)
            .transpose()?;

        // Dropping the transaction on an early return rolls it back.
        let txn = self.db.begin().await?;
        Self::lock_project(&txn, project_id).await?;
        let existing = error_alert_rules::Entity::find_by_id(rule_id)
            .filter(error_alert_rules::Column::ProjectId.eq(project_id))
            .one(&txn)
            .await?
            .ok_or(ErrorTrackingError::AlertRuleNotFound {
                project_id,
                rule_id,
            })?;
        // Judged on what the rule will hold after this update, so changing only
        // the type or only the config can't leave an invalid pair behind.
        let next_type = trigger_type.as_deref().unwrap_or(&existing.trigger_type);
        if let Some(config) = trigger_config.as_ref() {
            check_trigger_config_keys(next_type, config)?;
        }
        if trigger_type.is_some() || trigger_config.is_some() {
            validate_trigger_config(
                next_type,
                trigger_config.as_ref().unwrap_or(&existing.trigger_config),
            )?;
        }
        // Only an environment the update changes the filter to is checked, so
        // a rule whose environment was deleted can still be edited (#2111).
        if let Some(Some(environment_id)) = environment_filter {
            if existing.environment_filter != Some(environment_id) {
                Self::ensure_environment_in_project(&txn, project_id, environment_id).await?;
            }
        }
        if let Some(name) = name.as_deref() {
            Self::ensure_name_free(&txn, project_id, name, Some(rule_id)).await?;
        }
        let mut rule: error_alert_rules::ActiveModel = existing.into();

        if let Some(name) = name {
            rule.name = Set(name);
        }
        if let Some(trigger_type) = trigger_type {
            rule.trigger_type = Set(trigger_type);
        }
        if let Some(trigger_config) = trigger_config {
            rule.trigger_config = Set(trigger_config);
        }
        // `Some(None)` (an explicit null) clears a filter; absent keeps it.
        if let Some(environment_filter) = environment_filter {
            rule.environment_filter = Set(environment_filter);
        }
        if let Some(error_level_filter) = error_level_filter {
            rule.error_level_filter = Set(error_level_filter);
        }
        if let Some(priority) = notification_priority {
            rule.notification_priority = Set(priority);
        }
        if let Some(cooldown) = cooldown_minutes {
            rule.cooldown_minutes = Set(cooldown);
        }
        if let Some(enabled) = enabled {
            rule.enabled = Set(enabled);
        }
        if let Some(open_issue) = actions.open_issue {
            rule.open_issue = Set(open_issue);
        }
        if let Some(min_event_count) = actions.min_event_count {
            rule.min_event_count = Set(min_event_count);
        }
        if let Some(min_level) = min_level {
            rule.min_level = Set(min_level);
        }

        rule.updated_at = Set(Utc::now());
        let result = rule.update(&txn).await?;
        txn.commit().await?;
        Ok(result)
    }

    pub async fn delete_rule(
        &self,
        rule_id: i32,
        project_id: i32,
    ) -> Result<(), ErrorTrackingError> {
        let result = error_alert_rules::Entity::delete_many()
            .filter(error_alert_rules::Column::Id.eq(rule_id))
            .filter(error_alert_rules::Column::ProjectId.eq(project_id))
            .exec(self.db.as_ref())
            .await?;

        if result.rows_affected == 0 {
            return Err(ErrorTrackingError::AlertRuleNotFound {
                project_id,
                rule_id,
            });
        }

        Ok(())
    }

    /// Creates the two rules every new project starts with: "New issue
    /// detected" (`new_issue`) and "Regression detected" (`regression`), both
    /// High priority with a 30-minute cooldown. They are ordinary rules that
    /// can be changed or deleted.
    pub async fn create_default_rules(
        &self,
        project_id: i32,
    ) -> Result<Vec<error_alert_rules::Model>, ErrorTrackingError> {
        let mut rules = Vec::new();

        // Default rule: Notify on new issue
        rules.push(
            self.create_rule(
                project_id,
                "New issue detected".to_string(),
                "new_issue".to_string(),
                serde_json::json!({}),
                None,
                None,
                "High".to_string(),
                30,
                true,
                RuleActions::default(),
            )
            .await?,
        );

        // Default rule: Notify on regression
        rules.push(
            self.create_rule(
                project_id,
                "Regression detected".to_string(),
                "regression".to_string(),
                serde_json::json!({}),
                None,
                None,
                "High".to_string(),
                30,
                true,
                RuleActions::default(),
            )
            .await?,
        );

        Ok(rules)
    }

    // === Internal helpers ===

    async fn get_enabled_rules(
        &self,
        project_id: i32,
    ) -> Result<Vec<error_alert_rules::Model>, ErrorTrackingError> {
        let rules = error_alert_rules::Entity::find()
            .filter(error_alert_rules::Column::ProjectId.eq(project_id))
            .filter(error_alert_rules::Column::Enabled.eq(true))
            .all(self.db.as_ref())
            .await?;
        tracing::debug!(
            "Found {} enabled alert rule(s) for project {}",
            rules.len(),
            project_id
        );
        Ok(rules)
    }

    /// The rule's filters against an event and its group.
    fn matches_event(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        event: &EvaluatedEvent<'_>,
    ) -> bool {
        self.matches_filters(rule, group, event.level, |environment_id| {
            event.environment_id == Some(environment_id)
        })
    }

    /// The rule's filters against a group whose status changed. No event has
    /// an environment here: the group counts for each one in `seen`.
    fn matches_status_change(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        seen: &std::collections::HashSet<(i32, i32)>,
    ) -> bool {
        self.matches_filters(rule, group, None, |environment_id| {
            group.environment_id == Some(environment_id)
                || seen.contains(&(group.id, environment_id))
        })
    }

    /// Which groups were seen in the environments the rules filter on, in
    /// one query, or none when no rule has such a filter. After a failed
    /// read (logged) only each group's first environment is known.
    async fn rule_environments_seen(
        &self,
        rules: &[error_alert_rules::Model],
        groups: &[error_groups::Model],
    ) -> std::collections::HashSet<(i32, i32)> {
        let environments: Vec<i32> = rules
            .iter()
            .filter(|rule| rule.trigger_type == AlertTriggerType::StatusChange.as_str())
            .filter_map(|rule| rule.environment_filter)
            .collect();
        if environments.is_empty() {
            return Default::default();
        }
        let group_ids = groups.iter().map(|group| group.id).collect();
        match group_environments::seen_pairs(self.db.as_ref(), group_ids, environments).await {
            Ok(seen) => seen,
            Err(e) => {
                error!(
                    "Failed to read the environments of {} error groups for status_change rules: {}",
                    groups.len(),
                    e
                );
                Default::default()
            }
        }
    }

    /// Whether the group's arrival in the rule's environment is no news
    /// ([`group_environments::known_before_recording`]), so that its next
    /// event must not announce it as new. A failed read counts as yes, so a
    /// database error never sends an alert.
    async fn is_known_arrival(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
    ) -> bool {
        let Some(environment_id) = rule.environment_filter else {
            return false;
        };
        match group_environments::known_before_recording(
            self.db.as_ref(),
            group.id,
            environment_id,
            group.environment_id == Some(environment_id),
        )
        .await
        {
            Ok(known) => known,
            Err(e) => {
                error!(
                    "Failed to read whether error group {} was known in environment {}: {}",
                    group.id, environment_id, e
                );
                true
            }
        }
    }

    fn matches_filters(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        event_level: Option<&str>,
        in_environment: impl Fn(i32) -> bool,
    ) -> bool {
        if rule
            .min_event_count
            .is_some_and(|min| group.total_count < min)
        {
            return false;
        }
        if !event_meets_level(rule.min_level.as_deref(), event_level) {
            return false;
        }
        // Check environment filter
        if let Some(env_filter) = rule.environment_filter {
            if !in_environment(env_filter) {
                return false;
            }
        }

        // Check error level filter
        if let Some(ref level_filter) = rule.error_level_filter {
            if group.error_type.to_lowercase() != level_filter.to_lowercase() {
                return false;
            }
        }

        true
    }

    /// Whether the rule ever fired for the group, or for one of the
    /// [`Self::rule_groups`] merged into it. A failed read counts as fired, so
    /// a database error never repeats an alert.
    async fn has_fired_for_group(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
    ) -> bool {
        let Some(group_ids) = self.rule_groups(rule, group).await else {
            return true;
        };
        match error_alert_fires::Entity::find()
            .filter(error_alert_fires::Column::RuleId.eq(rule.id))
            .filter(error_alert_fires::Column::ErrorGroupId.is_in(group_ids))
            .one(self.db.as_ref())
            .await
        {
            Ok(found) => found.is_some(),
            Err(e) => {
                error!(
                    "Failed to read alert fires of rule {} for error group {}: {}",
                    rule.id, group.id, e
                );
                true
            }
        }
    }

    async fn check_cooldown(&self, rule: &error_alert_rules::Model, group_id: i32) -> bool {
        let cooldown_threshold = Utc::now() - Duration::minutes(rule.cooldown_minutes as i64);

        let recent_fire = error_alert_fires::Entity::find()
            .filter(error_alert_fires::Column::RuleId.eq(rule.id))
            .filter(error_alert_fires::Column::ErrorGroupId.eq(group_id))
            .filter(error_alert_fires::Column::FiredAt.gte(cooldown_threshold))
            .one(self.db.as_ref())
            .await;

        match recent_fire {
            Ok(Some(_)) => false, // Still in cooldown
            Ok(None) => true,     // Cooldown expired, can fire
            Err(e) => {
                warn!("Failed to check cooldown for rule {}: {}", rule.id, e);
                false // Err on the side of not spamming
            }
        }
    }

    /// Record a fire, unsent until [`Self::record_delivery`]; returns its time.
    async fn record_fire(
        &self,
        rule: &error_alert_rules::Model,
        group_id: i32,
    ) -> chrono::DateTime<Utc> {
        let rule_id = rule.id;
        let fired_at = Utc::now();
        let fire = error_alert_fires::ActiveModel {
            rule_id: Set(rule_id),
            error_group_id: Set(group_id),
            fired_at: Set(fired_at),
            notification_sent: Set(false),
            ..Default::default()
        };

        if let Err(e) = fire.insert(self.db.as_ref()).await {
            error!(
                "Failed to record alert fire for rule {} group {}: {}",
                rule_id, group_id, e
            );
        }
        self.record_fired_activity(rule, &[group_id]).await;
        fired_at
    }

    async fn try_fire_rule(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        trigger_type: &AlertTriggerType,
    ) -> Option<AlertNotification> {
        if !self.check_cooldown(rule, group.id).await {
            return None;
        }

        let message = self.build_notification_message(rule, group, trigger_type);

        let fired_at = self.record_fire(rule, group.id).await;

        info!(
            "Alert rule '{}' (type: {}) fired for error group {} in project {}",
            rule.name,
            trigger_type.as_str(),
            group.id,
            group.project_id
        );

        Some(AlertNotification {
            rule_id: rule.id,
            fired_at,
            rule_name: rule.name.clone(),
            trigger_type: trigger_type.as_str().to_string(),
            group_title: group.title.clone(),
            group_id: group.id,
            project_id: group.project_id,
            environment_id: alert_environment(rule, group),
            priority: rule.notification_priority.clone(),
            message,
            // These get populated by enrich_notifications in ErrorTrackingService
            project_name: None,
            project_slug: None,
            environment_name: None,
            error_type: group.error_type.clone(),
            total_count: group.total_count,
            first_seen: group.first_seen.to_rfc3339(),
            last_seen: group.last_seen.to_rfc3339(),
            open_issue: rule.open_issue,
            short_id_number: group.short_id_number,
        })
    }

    fn build_notification_message(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        trigger_type: &AlertTriggerType,
    ) -> String {
        match trigger_type {
            AlertTriggerType::NewIssue
                if rule
                    .environment_filter
                    .is_some_and(|environment_id| group.environment_id != Some(environment_id)) =>
            {
                "An error first seen elsewhere has reached this environment.".to_string()
            }
            AlertTriggerType::NewIssue => "A new error has been detected.".to_string(),
            AlertTriggerType::Regression => {
                "A previously resolved error has reappeared.".to_string()
            }
            AlertTriggerType::Frequency => {
                let config: FrequencyConfig = serde_json::from_value(rule.trigger_config.clone())
                    .unwrap_or(FrequencyConfig {
                        count: 0,
                        window_minutes: 0,
                    });
                format!(
                    "Error count exceeded {} events in {} minutes.",
                    config.count, config.window_minutes
                )
            }
            AlertTriggerType::NewUser => "A new user has been affected by this error.".to_string(),
            AlertTriggerType::UserCount => {
                let config: UserCountConfig = serde_json::from_value(rule.trigger_config.clone())
                    .unwrap_or(UserCountConfig { count: 0 });
                format!("Error has affected {} or more unique users.", config.count)
            }
            AlertTriggerType::StatusChange => {
                format!("Error group status changed to '{}'.", group.status)
            }
        }
    }

    /// Clean up old alert fire records beyond the retention period.
    ///
    /// A new_issue rule's fire is kept: it is the record that the rule
    /// fired for the group at all, which decides whether it fires again
    /// ([`Self::has_fired_for_group`]). There is at most one per rule and
    /// group, so keeping them is bounded by the groups.
    pub async fn cleanup_old_fires(&self, retention_days: i64) {
        let cutoff = Utc::now() - Duration::days(retention_days);
        let result = error_alert_fires::Entity::delete_many()
            .filter(error_alert_fires::Column::FiredAt.lt(cutoff))
            .filter(
                error_alert_fires::Column::RuleId.not_in_subquery(
                    sea_orm::sea_query::Query::select()
                        .column(error_alert_rules::Column::Id)
                        .from(error_alert_rules::Entity)
                        .and_where(
                            error_alert_rules::Column::TriggerType
                                .eq(AlertTriggerType::NewIssue.as_str()),
                        )
                        .to_owned(),
                ),
            )
            .exec(self.db.as_ref())
            .await;

        match result {
            Ok(res) => {
                if res.rows_affected > 0 {
                    info!(
                        "Cleaned up {} old alert fire records (older than {} days)",
                        res.rows_affected, retention_days
                    );
                }
            }
            Err(e) => {
                error!("Failed to clean up old alert fire records: {}", e);
            }
        }
    }

    async fn check_frequency_trigger(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        later: &LaterInBatch,
    ) -> bool {
        let config: FrequencyConfig = match serde_json::from_value(rule.trigger_config.clone()) {
            Ok(c) => c,
            Err(_) => return false,
        };

        let Some(window_start) = frequency_window_start(Utc::now(), config.window_minutes) else {
            warn!(
                rule_id = rule.id,
                project_id = rule.project_id,
                window_minutes = config.window_minutes,
                "Skipping frequency alert rule: window_minutes is out of range"
            );
            return false;
        };

        let Some(group_ids) = self.rule_groups(rule, group).await else {
            return false;
        };
        let count = rule_events(rule, group_ids)
            .filter(error_events::Column::CreatedAt.gte(window_start))
            .count(self.db.as_ref())
            .await
            .unwrap_or(0);

        count as i64 - later.events >= config.count
    }

    async fn check_new_user_trigger(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        later: &LaterInBatch,
    ) -> bool {
        if let Some(environment_id) = rule.environment_filter {
            return self
                .is_first_user_in(rule, group, environment_id, later)
                .await;
        }
        // Check if this is the first event with user context in this group
        // by counting events that have visitor_id set
        let user_event_count = rule_events(rule, vec![group.id])
            .filter(error_events::Column::VisitorId.is_not_null())
            .count(self.db.as_ref())
            .await
            .unwrap_or(0);

        // Fire only when first user event (count == 1 means we just added the first one)
        user_event_count as i64 - later.visitor_events == 1
    }

    /// Whether the evaluated event, which names a user, is the group's first
    /// one in the environment that does. The user counts however the SDK named
    /// them, as when the group is created: a server SDK sends an ID or an
    /// email and no visitor.
    async fn is_first_user_in(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        environment_id: i32,
        later: &LaterInBatch,
    ) -> bool {
        let Some(group_ids) = self.rule_groups(rule, group).await else {
            return false;
        };
        // The newest two are enough to tell, and leave the payloads of the
        // others unread.
        let named = self
            .db
            .query_all(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT id FROM error_events \
                 WHERE error_group_id = ANY($1::int[]) AND environment_id = $2 \
                   AND id <> ALL($3::bigint[]) \
                   AND (visitor_id IS NOT NULL OR data #>> '{user,user_id}' IS NOT NULL \
                        OR data #>> '{user,email}' IS NOT NULL) \
                 ORDER BY timestamp DESC LIMIT 2",
                [
                    group_ids.into(),
                    environment_id.into(),
                    later.user_event_ids.clone().into(),
                ],
            ))
            .await;
        match named {
            Ok(events) => events.len() == 1,
            Err(e) => {
                error!(
                    "Failed to read the users of error group {} in environment {} for rule {}: {}",
                    group.id, environment_id, rule.id, e
                );
                false
            }
        }
    }

    /// The groups whose events a rule counts for `group`. For a rule limited
    /// to an environment these include the ones merged into it, as they do
    /// for the environments it was seen in. A rule for every environment
    /// counts only the group's own, as it always did. `None` (logged) after a
    /// failed read: a rule judged on some of the groups could alert wrongly.
    async fn rule_groups(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
    ) -> Option<Vec<i32>> {
        let mut ids = vec![group.id];
        if rule.environment_filter.is_none() {
            return Some(ids);
        }
        match error_groups::Entity::find()
            .select_only()
            .column(error_groups::Column::Id)
            .filter(error_groups::Column::MergedIntoGroupId.eq(group.id))
            .into_tuple::<i32>()
            .all(self.db.as_ref())
            .await
        {
            Ok(merged) => {
                ids.extend(merged);
                Some(ids)
            }
            Err(e) => {
                error!(
                    "Failed to read the groups merged into error group {} for rule {}: {}",
                    group.id, rule.id, e
                );
                None
            }
        }
    }

    /// The group's distinct users, as of the evaluated event, reach the
    /// rule's count. Users only later events of the same batch bring are
    /// left out, as one event at a time would have.
    async fn check_user_count_trigger(
        &self,
        rule: &error_alert_rules::Model,
        group: &error_groups::Model,
        later: &LaterInBatch,
    ) -> bool {
        let config: UserCountConfig = match serde_json::from_value(rule.trigger_config.clone()) {
            Ok(c) => c,
            Err(_) => return false,
        };

        let Some(group_ids) = self.rule_groups(rule, group).await else {
            return false;
        };

        #[derive(Debug, FromQueryResult)]
        struct CountResult {
            count: i64,
        }

        let result: Option<CountResult> =
            sea_orm::FromQueryResult::find_by_statement(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT COUNT(DISTINCT visitor_id) as count FROM error_events \
                 WHERE error_group_id = ANY($1::int[]) AND visitor_id IS NOT NULL \
                   AND id <> ALL($2::bigint[]) \
                   AND ($3::int IS NULL OR environment_id = $3)",
                vec![
                    group_ids.into(),
                    later.visitor_event_ids.clone().into(),
                    rule.environment_filter.into(),
                ],
            ))
            .one(self.db.as_ref())
            .await
            .unwrap_or(None);

        result.is_some_and(|r| r.count >= config.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alert_trigger_type_roundtrip() {
        let types = vec![
            AlertTriggerType::NewIssue,
            AlertTriggerType::Regression,
            AlertTriggerType::Frequency,
            AlertTriggerType::NewUser,
            AlertTriggerType::UserCount,
            AlertTriggerType::StatusChange,
        ];

        for t in types {
            let s = t.as_str();
            let parsed = AlertTriggerType::from_str(s);
            assert!(parsed.is_some(), "Failed to parse: {}", s);
            assert_eq!(parsed.unwrap(), t);
        }
    }

    #[test]
    fn test_invalid_trigger_type() {
        assert!(AlertTriggerType::from_str("invalid").is_none());
        assert!(AlertTriggerType::from_str("").is_none());
    }

    #[test]
    fn frequency_rule_config_is_refused_outside_its_range() {
        let config = |count: i64, window_minutes: i64| serde_json::json!({"count": count, "window_minutes": window_minutes});
        assert!(validate_trigger_config("frequency", &config(1, 1)).is_ok());
        assert!(
            validate_trigger_config("frequency", &config(10, MAX_FREQUENCY_WINDOW_MINUTES)).is_ok()
        );

        for bad in [
            config(0, 60),
            config(-1, 60),
            config(10, 0),
            config(10, -1),
            config(10, MAX_FREQUENCY_WINDOW_MINUTES + 1),
            config(10, i64::MAX),
            serde_json::json!({"count": 10}),
        ] {
            assert!(
                matches!(
                    validate_trigger_config("frequency", &bad),
                    Err(ErrorTrackingError::InvalidAlertRule {
                        field: "trigger_config",
                        ..
                    })
                ),
                "{bad}"
            );
        }

        // Other trigger types don't read these fields.
        assert!(validate_trigger_config("new_issue", &config(0, 0)).is_ok());
    }

    #[test]
    fn frequency_window_for_a_rule_saved_out_of_range_does_not_panic() {
        let now = Utc::now();
        assert_eq!(
            frequency_window_start(now, 60),
            Some(now - Duration::minutes(60))
        );
        assert_eq!(frequency_window_start(now, i64::MAX), None);
        assert_eq!(frequency_window_start(now, i64::MIN), None);
    }

    #[test]
    fn test_frequency_config_deserialization() {
        let json = serde_json::json!({"count": 100, "window_minutes": 60});
        let config: FrequencyConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.count, 100);
        assert_eq!(config.window_minutes, 60);
    }

    #[test]
    fn test_user_count_config_deserialization() {
        let json = serde_json::json!({"count": 10});
        let config: UserCountConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.count, 10);
    }

    /// #1749: rules the console saved under `threshold` never fired, because
    /// the server only read `count`. They now read the same.
    #[test]
    fn user_count_rule_saved_as_threshold_reads_its_count() {
        let config: UserCountConfig =
            serde_json::from_value(serde_json::json!({"threshold": 3})).unwrap();
        assert_eq!(config.count, 3);
        assert!(
            validate_trigger_config("user_count", &serde_json::json!({"threshold": 3})).is_ok()
        );
    }

    /// A rule saved by an older console can hold both keys (a `count` left
    /// from a frequency rule plus the `threshold` it showed). It must still
    /// load, reading `count` first, rather than fail as a duplicate field.
    #[test]
    fn user_count_rule_with_both_count_and_threshold_reads_the_count() {
        let both = serde_json::json!({"count": 5, "threshold": 9, "window_minutes": 60});
        let config: UserCountConfig = serde_json::from_value(both.clone()).unwrap();
        assert_eq!(config.count, 5);
        assert!(validate_trigger_config("user_count", &both).is_ok());
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            serde_json::json!({"count": 5})
        );
    }

    /// #1749: a user count rule saved with no count never fired, silently.
    #[test]
    fn user_count_rule_config_is_refused_without_a_positive_count() {
        assert!(validate_trigger_config("user_count", &serde_json::json!({"count": 1})).is_ok());
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"count": 0}),
            serde_json::json!({"count": -2}),
            serde_json::json!({"count": "ten"}),
        ] {
            match validate_trigger_config("user_count", &bad) {
                Err(ErrorTrackingError::InvalidAlertRule {
                    field: "trigger_config",
                    reason,
                }) => {
                    assert!(
                        reason.contains("user_count") || reason.contains("user count"),
                        "{reason}"
                    );
                }
                other => panic!("{bad} must be refused, got {other:?}"),
            }
        }
    }

    /// A `status_change` config the evaluator could not decode used to be
    /// saved and then fire on every status change, ignoring its restriction.
    #[test]
    fn status_change_statuses_must_be_known_status_names() {
        let check = |config: serde_json::Value| validate_trigger_config("status_change", &config);
        assert!(check(serde_json::json!({})).is_ok());
        assert!(check(serde_json::json!({"statuses": ["resolved", "assigned"]})).is_ok());
        for bad in [
            serde_json::json!({"statuses": "resolved"}),
            serde_json::json!({"statuses": []}),
            serde_json::json!({"statuses": ["resolved", "closed"]}),
            serde_json::json!({"statuses": [1]}),
            serde_json::json!({"statuses": null}),
        ] {
            let error = check(bad.clone()).expect_err(&format!("{bad} must be refused"));
            assert!(
                matches!(
                    &error,
                    ErrorTrackingError::InvalidAlertRule {
                        field: "trigger_config",
                        ..
                    }
                ),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn test_status_change_config_deserialization() {
        let json = serde_json::json!({"statuses": ["resolved", "assigned"]});
        let config: StatusChangeConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.statuses, vec!["resolved", "assigned"]);
    }

    #[test]
    fn event_levels_rank_from_fatal_to_debug() {
        assert!(event_meets_level(Some("error"), Some("fatal")));
        assert!(event_meets_level(Some("error"), Some("error")));
        assert!(!event_meets_level(Some("error"), Some("warning")));
        assert!(event_meets_level(Some("warning"), Some("WARN")));
        assert!(event_meets_level(Some("fatal"), Some("critical")));
        // An unknown level is an error, as is an event that names none.
        assert!(event_meets_level(Some("error"), Some("severe")));
        assert!(!event_meets_level(Some("fatal"), Some("severe")));
        // No filter, or no event (a status change): the filter does not apply.
        assert!(event_meets_level(None, Some("debug")));
        assert!(event_meets_level(Some("fatal"), None));
    }

    #[test]
    fn rule_filters_are_validated() {
        assert!(validate_min_event_count(None).is_ok());
        assert!(validate_min_event_count(Some(1)).is_ok());
        assert!(validate_min_event_count(Some(MAX_MIN_EVENT_COUNT)).is_ok());
        for bad in [0, -1, MAX_MIN_EVENT_COUNT + 1] {
            let error = validate_min_event_count(Some(bad)).expect_err("out of range");
            assert!(
                matches!(
                    error,
                    ErrorTrackingError::InvalidAlertRule {
                        field: "min_event_count",
                        ..
                    }
                ),
                "{bad}: {error}"
            );
        }
        assert_eq!(
            normalize_min_level(Some(" Warning ".into())).expect("valid"),
            Some("warning".to_string())
        );
        assert_eq!(normalize_min_level(Some("  ".into())).expect("blank"), None);
        let error = normalize_min_level(Some("loud".into())).expect_err("unknown level");
        assert!(
            matches!(
                error,
                ErrorTrackingError::InvalidAlertRule {
                    field: "min_level",
                    ..
                }
            ),
            "{error}"
        );
    }

    /// Retention removes old fires, but not the record that a new_issue
    /// rule fired for a group, which is what keeps it from firing again.
    #[test]
    fn a_notification_names_its_group_by_short_id_once_the_slug_is_known() {
        let mut notification = AlertNotification {
            rule_id: 1,
            fired_at: Utc::now(),
            rule_name: "Busy".into(),
            trigger_type: "frequency".into(),
            group_title: "TypeError".into(),
            group_id: 4,
            project_id: 1,
            environment_id: None,
            priority: "High".into(),
            message: "Error count exceeded 10 events in 5 minutes.".into(),
            project_name: None,
            project_slug: None,
            environment_name: None,
            error_type: "TypeError".into(),
            total_count: 10,
            first_seen: String::new(),
            last_seen: String::new(),
            open_issue: false,
            short_id_number: Some(12),
        };
        assert_eq!(notification.short_id(), None, "not enriched yet");
        notification.project_slug = Some("shop".into());
        assert_eq!(notification.short_id().as_deref(), Some("SHOP-12"));
        notification.short_id_number = None;
        assert_eq!(notification.short_id(), None, "a group without a number");
    }

    #[tokio::test]
    async fn a_fire_is_written_into_the_groups_activity_with_its_rule() {
        use crate::services::group_workflow::tests::{create_group, create_project, GroupSpec};
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping alert fire activity test: {error}");
                return;
            }
            Err(error) => panic!("alert fire activity test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group_id = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = ErrorAlertService::new(db.clone());
        let rule = service
            .create_rule(
                project,
                "Seen twice".into(),
                "new_issue".into(),
                serde_json::json!({}),
                None,
                None,
                "High".into(),
                30,
                true,
                RuleActions {
                    min_event_count: Some(2),
                    ..Default::default()
                },
            )
            .await
            .expect("create rule");
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("load")
            .expect("group");
        let fired = service
            .evaluate_event_added_with_status(&group, false, "unresolved", Some("error"))
            .await;
        assert!(
            fired.iter().any(|n| n.rule_name == "Seen twice"),
            "{fired:?}"
        );

        let rows = db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT kind, actor_user_id, details FROM error_group_activity \
                 WHERE error_group_id = $1 AND kind = 'alert_fired'",
                [group_id.into()],
            ))
            .await
            .expect("activity");
        assert_eq!(rows.len(), 1, "one entry per fire");
        let actor: Option<i32> = rows[0].try_get("", "actor_user_id").expect("actor");
        assert_eq!(actor, None, "a rule, not a person, fired");
        let details: serde_json::Value = rows[0].try_get("", "details").expect("details");
        assert_eq!(details["rule_id"], rule.id);
        assert_eq!(details["rule_name"], "Seen twice");

        let summary = service
            .fire_summary(project, rule.id)
            .await
            .expect("summary");
        assert_eq!(summary.fires_24h, 1);
        assert!(summary.last_fired_at.is_some());

        // A new_issue rule fires once per group, so nothing more is written.
        service
            .evaluate_event_added_with_status(&group, false, "unresolved", Some("error"))
            .await;
        let again = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT count(*) AS n FROM error_group_activity \
                 WHERE error_group_id = $1 AND kind = 'alert_fired'",
                [group_id.into()],
            ))
            .await
            .expect("count")
            .expect("row");
        assert_eq!(again.try_get::<i64>("", "n").expect("n"), 1);
    }

    #[tokio::test]
    async fn retention_keeps_the_fire_that_makes_a_new_issue_rule_fire_once() {
        use crate::services::group_workflow::tests::{create_group, create_project, GroupSpec};
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping alert fire retention test: {error}");
                return;
            }
            Err(error) => panic!("alert fire retention test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let group_id = create_group(db.as_ref(), project, GroupSpec::default()).await;
        let service = ErrorAlertService::new(db.clone());
        let new_issue = service
            .create_rule(
                project,
                "Seen twice".into(),
                "new_issue".into(),
                serde_json::json!({}),
                None,
                None,
                "High".into(),
                30,
                true,
                RuleActions {
                    min_event_count: Some(2),
                    ..Default::default()
                },
            )
            .await
            .expect("create rule");
        let frequency = service
            .create_rule(
                project,
                "Busy".into(),
                "frequency".into(),
                serde_json::json!({ "count": 1, "window_minutes": 60 }),
                None,
                None,
                "High".into(),
                30,
                true,
                RuleActions::default(),
            )
            .await
            .expect("create rule");
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("load")
            .expect("group");
        let fired = service
            .evaluate_event_added_with_status(&group, false, "unresolved", Some("error"))
            .await;
        assert!(
            fired.iter().any(|n| n.rule_name == "Seen twice"),
            "{fired:?}"
        );
        db.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "UPDATE error_alert_fires SET fired_at = now() - interval '40 days'",
        ))
        .await
        .expect("age fires");

        service.cleanup_old_fires(30).await;

        let remaining = |rule_id: i32| {
            let db = db.clone();
            async move {
                db.query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT count(*) AS n FROM error_alert_fires WHERE rule_id = $1",
                    [rule_id.into()],
                ))
                .await
                .expect("count")
                .expect("row")
                .try_get::<i64>("", "n")
                .expect("n")
            }
        };
        assert_eq!(
            remaining(new_issue.id).await,
            1,
            "the once-per-group record stays"
        );
        assert_eq!(remaining(frequency.id).await, 0, "other old fires go");
        let again = service
            .evaluate_event_added_with_status(&group, false, "unresolved", Some("error"))
            .await;
        assert!(
            !again.iter().any(|n| n.rule_name == "Seen twice"),
            "a new_issue rule fires once per group: {again:?}"
        );
    }

    /// A rule fires only for a group with enough events and an event at
    /// its level, and says whether it opens an issue.
    /// Without the merged groups an earlier user would be missing, and the
    /// current one look like the first.
    #[tokio::test]
    async fn a_rule_is_not_judged_when_the_merged_groups_cannot_be_read() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase, Value};
        let now = "2026-12-31T00:00:00Z";
        let rule: error_alert_rules::Model = serde_json::from_value(serde_json::json!({
            "id": 1, "project_id": 1, "name": "first user", "trigger_type": "new_user",
            "trigger_config": {}, "environment_filter": 2, "notification_priority": "High",
            "cooldown_minutes": 0, "enabled": true, "open_issue": false,
            "created_at": now, "updated_at": now,
        }))
        .expect("rule");
        let service = |merged: Result<Vec<i32>, DbErr>| {
            let ids = |ids: Vec<Value>| {
                ids.into_iter()
                    .map(|id| std::collections::BTreeMap::from([("id", id)]))
                    .collect::<Vec<_>>()
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres);
            let db = match merged {
                Ok(merged) => {
                    db.append_query_results([ids(merged.into_iter().map(Value::from).collect())])
                }
                Err(error) => db.append_query_errors([error]),
            };
            // One event names a user.
            let db = db.append_query_results([ids(vec![7_i64.into()])]);
            ErrorAlertService::new(Arc::new(db.into_connection()))
        };
        let group = group_with_id(3);
        let later = LaterInBatch::default();
        assert!(
            service(Ok(vec![4]))
                .check_new_user_trigger(&rule, &group, &later)
                .await
        );
        assert!(
            !service(Err(DbErr::Custom("connection reset".into())))
                .check_new_user_trigger(&rule, &group, &later)
                .await
        );
    }

    fn group_with_id(id: i32) -> error_groups::Model {
        let now = "2026-12-31T00:00:00Z";
        serde_json::from_value(serde_json::json!({
            "id": id, "project_id": 1, "title": "TypeError", "error_type": "TypeError",
            "first_seen": now, "last_seen": now, "total_count": 2, "status": "unresolved",
            "ignore_user_count": 0, "ignore_forever": false, "resolved_in_next_release": false,
            "issue_type": "error", "environment_id": 1, "created_at": now, "updated_at": now,
        }))
        .expect("group")
    }

    #[tokio::test]
    async fn a_rule_filters_on_event_count_and_level_and_carries_open_issue() {
        use crate::services::group_workflow::tests::create_project;
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping alert rule filter test: {error}");
                return;
            }
            Err(error) => panic!("alert rule filter test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = create_project(db.as_ref()).await;
        let service = ErrorAlertService::new(db.clone());
        let rule = service
            .create_rule(
                project,
                "Loud errors".into(),
                "new_issue".into(),
                serde_json::json!({}),
                None,
                None,
                "High".into(),
                30,
                true,
                RuleActions {
                    open_issue: true,
                    min_event_count: Some(5),
                    min_level: Some("Error".into()),
                },
            )
            .await
            .expect("create rule");
        assert_eq!(rule.min_level.as_deref(), Some("error"));
        // The count is reached through real events, as in production: the
        // group is created by the first one, with a count of 1.
        let tracking =
            crate::services::error_tracking_service::ErrorTrackingService::new(db.clone());
        let ingest = |level: &'static str| {
            let tracking = &tracking;
            async move {
                tracking
                    .process_error_event_with_receipt(
                        crate::services::types::CreateErrorEventData {
                            source: Some("sentry".into()),
                            exception_type: Some("TypeError".into()),
                            exception_value: Some("cart total is undefined".into()),
                            raw_sentry_event: Some(serde_json::json!({ "level": level })),
                            project_id: project,
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("ingest")
                    .group_id
            }
        };
        let fires = |group_id: i32| {
            let db = db.clone();
            let rule_id = rule.id;
            async move {
                db.query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT count(*) AS n FROM error_alert_fires \
                     WHERE rule_id = $1 AND error_group_id = $2",
                    [rule_id.into(), group_id.into()],
                ))
                .await
                .expect("count fires")
                .expect("row")
                .try_get::<i64>("", "n")
                .expect("n")
            }
        };
        let group_id = ingest("fatal").await;
        for _ in 0..3 {
            ingest("fatal").await;
        }
        assert_eq!(fires(group_id).await, 0, "4 events: below the rule's count");
        // The 5th event reaches the count, but it is a warning, below the
        // rule's level: not yet.
        ingest("warning").await;
        assert_eq!(
            fires(group_id).await,
            0,
            "a warning is below the rule's level"
        );
        // The next event at the rule's level fires it, once.
        ingest("fatal").await;
        assert_eq!(fires(group_id).await, 1);
        for _ in 0..3 {
            ingest("fatal").await;
        }
        assert_eq!(
            fires(group_id).await,
            1,
            "a new-issue rule fires once per group"
        );
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("load group")
            .expect("group");
        assert_eq!(group.total_count, 9);
        assert!(rule.open_issue);

        // Clearing the filters on update; omitted fields are kept.
        let updated = service
            .update_rule(
                rule.id,
                project,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                RuleActionsUpdate {
                    open_issue: None,
                    min_event_count: Some(None),
                    min_level: Some(None),
                },
            )
            .await
            .expect("update rule");
        assert!(updated.open_issue);
        assert_eq!(updated.min_event_count, None);
        assert_eq!(updated.min_level, None);
        let refused = service
            .update_rule(
                rule.id,
                project,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                RuleActionsUpdate {
                    min_event_count: Some(Some(0)),
                    ..RuleActionsUpdate::default()
                },
            )
            .await
            .expect_err("zero events");
        assert!(matches!(
            refused,
            ErrorTrackingError::InvalidAlertRule {
                field: "min_event_count",
                ..
            }
        ));
    }

    async fn create_numbered_rule(
        service: &ErrorAlertService,
        project_id: i32,
        n: usize,
    ) -> Result<error_alert_rules::Model, ErrorTrackingError> {
        service
            .create_rule(
                project_id,
                format!("Rule {n}"),
                "new_issue".to_string(),
                serde_json::json!({}),
                None,
                None,
                "Normal".to_string(),
                30,
                true,
                RuleActions::default(),
            )
            .await
    }

    /// #1210: rule creation stops at the per-project limit, counts only the
    /// project's own rules, and reports a missing project as not found.
    #[tokio::test]
    async fn create_rule_stops_at_the_per_project_limit() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping alert-rule limit test: {error}");
                return;
            }
            Err(error) => panic!("alert-rule limit test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let insert_project = |slug: &'static str| {
            let db = db.clone();
            async move {
                let now = Utc::now();
                temps_entities::projects::ActiveModel {
                    name: Set(slug.to_string()),
                    repo_name: Set("repo".to_string()),
                    repo_owner: Set("owner".to_string()),
                    directory: Set("/".to_string()),
                    main_branch: Set("main".to_string()),
                    slug: Set(format!("{slug}-{}", uuid::Uuid::new_v4())),
                    preset: Set(temps_entities::preset::Preset::NextJs),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("insert project")
            }
        };
        let project = insert_project("limit-project").await;
        let other = insert_project("other-project").await;
        let service = ErrorAlertService::new(db.clone());

        for n in 0..MAX_ERROR_ALERT_RULES_PER_PROJECT as usize {
            create_numbered_rule(&service, project.id, n)
                .await
                .expect("rules under the limit are created");
        }
        let over = create_numbered_rule(&service, project.id, 999).await;
        assert!(
            matches!(
                over,
                Err(ErrorTrackingError::AlertRuleLimitReached {
                    project_id,
                    existing: 100,
                    limit: 100,
                }) if project_id == project.id
            ),
            "{over:?}"
        );

        // Another project's budget is independent.
        create_numbered_rule(&service, other.id, 0)
            .await
            .expect("another project is not affected");

        let missing_id = project.id + 100_000;
        let missing = create_numbered_rule(&service, missing_id, 0).await;
        assert!(
            matches!(missing, Err(ErrorTrackingError::ProjectNotFound { project_id }) if project_id == missing_id),
            "{missing:?}"
        );

        // Listing a missing project is the same 404, not an empty list.
        let listed = service.list_rules(missing_id).await;
        assert!(
            matches!(listed, Err(ErrorTrackingError::ProjectNotFound { project_id }) if project_id == missing_id),
            "{listed:?}"
        );
    }
}
