// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The notifications alarms owe (`alarm_notifications`).
//!
//! A notification is stored by the statement that changes its alarm, so
//! neither exists without the other, and is sent again until a destination
//! accepts it or its attempts run out. Whoever changed the alarm makes the
//! first attempt; a change inside somebody else's transaction leaves it to the
//! worker ([`AlarmService::start_delivery`]), which makes every later one.
//!
//! - **Once.** An attempt holds a claim that expires, so two processes never
//!   send one notification together and a crashed one's is picked up. Every
//!   attempt carries the same id, under which the notification service
//!   remembers that a destination accepted it: an attempt whose outcome was
//!   lost sends nothing again.
//! - **In order.** A notification waits for the earlier ones about its alarm,
//!   or about its cron monitor. Others are not held back.
//! - **Not for nothing.** One that every destination refused for good, such as
//!   for a credential it does not accept, is not sent again.
//! - **Bounded.** Attempts, age, notifications waiting and how long settled
//!   ones are kept all have a limit. One that could not be sent is `failed`
//!   with its reason, which the alarm shows.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DbErr, EntityTrait, FromQueryResult,
    PaginatorTrait, QueryFilter, QueryOrder, QueryResult, Statement, Value,
};
use serde::{Deserialize, Serialize};
use temps_core::notifications::{
    AlertDelivery, AlertOutcome, NotificationData, NotificationError, NotificationSource,
};
use temps_core::retry::RetryConfig;
use temps_entities::{alarm_notifications, alarms, notifications};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{
    AlarmError, AlarmService, AlarmSeverity, AlarmStatus, RecoveryAudience, ScopeNames,
    STORED_SILENTLY_KEY,
};

/// Attempts at one notification, the first included.
const MAX_ATTEMPTS: i32 = 10;
/// How long after the first failed attempt the second one is made. Each later
/// wait is [`RETRY_FACTOR`] times the one before, up to [`LONGEST_RETRY_DELAY`]:
/// about 15 hours over all of them.
const FIRST_RETRY_DELAY: StdDuration = StdDuration::from_secs(30);
const RETRY_FACTOR: u32 = 3;
const LONGEST_RETRY_DELAY: StdDuration = StdDuration::from_secs(4 * 3_600);
/// A notification older than this is not sent any more.
const MAX_AGE_HOURS: i64 = 24;
/// Longest one attempt may take. Every destination is tried at the same time,
/// for 180 seconds at most.
const SEND_TIMEOUT: StdDuration = StdDuration::from_secs(240);
/// How long a claim holds: an attempt, and recording what came of it.
const CLAIM_SECONDS: i64 = 360;
/// Notifications the worker sends at a time.
const MAX_CONCURRENT: usize = 16;
/// How often the worker looks for due notifications.
const POLL: StdDuration = StdDuration::from_secs(5);
/// How long a page waits for its cron monitor's state to settle.
const MONITOR_RECHECK_SECONDS: i64 = 15;
/// Notifications waiting at most. Over it, the oldest are given up.
const MAX_WAITING: i64 = 10_000;
/// How long a settled notification is kept, and longer while its alarm is open.
const KEEP_SETTLED_DAYS: i64 = 30;
/// How long a digest waits for its sender to finish it ([`with_digest`]).
const DIGEST_WAIT_SECONDS: i64 = 300;
const MAINTENANCE_EVERY: StdDuration = StdDuration::from_secs(300);
/// Rows one maintenance statement touches.
const MAINTENANCE_BATCH: i64 = 1_000;
/// Statements of each kind one maintenance runs.
const MAINTENANCE_ROUNDS: usize = 20;

const PENDING: &str = "pending";
const DELIVERED: &str = "delivered";
const FAILED: &str = "failed";
const NO_DESTINATION: &str = "no_destination";
const THROTTLED: &str = "throttled";
const DROPPED: &str = "dropped";

pub(super) const RECOVERY_KEPT_OFF: &str =
    "The alarm's settings keep its recovery off the notification channels";
const HELD_BACK: &str = "Held back: a similar notification was sent recently";

/// Notifications that share it are sent in order: those of a cron monitor,
/// whose failures each have their own alarm, or else those of the alarm `c`.
const ORDER_KEY: &str = "COALESCE('cron_monitor:' || (c.metadata->>'cron_monitor_id'), \
                         'alarm:' || c.id)";

/// What a notification announces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Fired,
    Raised,
    Resolved,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Fired => "fired",
            Self::Raised => "raised",
            Self::Resolved => "resolved",
        }
    }
}

/// The notification a change to alarms owes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Owes<'a> {
    pub(super) kind: Kind,
    /// The provider types left out, `None` when the alarm's raiser decides.
    pub(super) excluded: Option<&'a [&'a str]>,
    /// One notification for all the alarms of a severity that the same
    /// destinations were told of, not one per alarm.
    pub(super) together: bool,
    /// Whether whoever makes the change sends it: not inside a transaction,
    /// which could still roll back and holds its locks meanwhile.
    pub(super) send_now: bool,
}

impl<'a> Owes<'a> {
    pub(super) const fn page(excluded: &'a [&'a str]) -> Self {
        Self {
            kind: Kind::Fired,
            excluded: Some(excluded),
            together: false,
            send_now: true,
        }
    }

    pub(super) const fn recovery(excluded: Option<&'a [&'a str]>) -> Self {
        Self {
            kind: Kind::Resolved,
            excluded,
            together: false,
            send_now: true,
        }
    }

    pub(super) const fn together(mut self) -> Self {
        self.together = true;
        self
    }

    pub(super) const fn later(mut self) -> Self {
        self.send_now = false;
        self
    }
}

/// A stored notification, as the statement that stored it returned it.
#[derive(Debug, Clone)]
pub(super) struct Owed {
    id: i64,
    notification_id: String,
    /// `None` when somebody else sends it: an earlier one is still waiting.
    claim: Option<Uuid>,
    /// See [`alarm_notifications::Model::cloud_account`].
    account: Option<String>,
    /// The destinations that received the alarm's pages, for its recovery.
    /// `None` when not known: whoever the routes select.
    recipients: Option<Vec<String>>,
}

/// The notification a changed alarm owes, read from its row.
#[derive(Debug, Clone)]
pub(super) enum Stored {
    /// It owes none: nobody is told of it, or nobody was told it fired.
    Nothing,
    Owed(Owed),
    /// The row does not say. It is sent once: a notification nothing tries
    /// again is better than none.
    Unknown,
}

impl Stored {
    /// Which notification it is, when that is known.
    pub(super) fn id(&self) -> Option<i64> {
        match self {
            Self::Owed(owed) => Some(owed.id),
            Self::Nothing | Self::Unknown => None,
        }
    }

    pub(super) fn from_row(row: &QueryResult) -> Self {
        // A missing column reads as no value, so the row says that it has them.
        if row.try_get::<bool>("", "owed_known").is_err() {
            return Self::Unknown;
        }
        let id = match row.try_get::<Option<i64>>("", "owed_id") {
            Ok(Some(id)) => id,
            Ok(None) => return Self::Nothing,
            Err(_) => return Self::Unknown,
        };
        match (
            row.try_get::<String>("", "owed_notification_id"),
            row.try_get::<Option<Uuid>>("", "owed_claim"),
        ) {
            (Ok(notification_id), Ok(claim)) => Self::Owed(Owed {
                id,
                notification_id,
                claim,
                account: row
                    .try_get::<Option<String>>("", "owed_account")
                    .ok()
                    .flatten(),
                recipients: row
                    .try_get::<Option<serde_json::Value>>("", "page_destinations")
                    .ok()
                    .flatten()
                    .and_then(recipients),
            }),
            _ => Self::Unknown,
        }
    }
}

/// The destinations in `pages`, one list per page sent. `None` when one of
/// them does not say who received it.
fn recipients(pages: serde_json::Value) -> Option<Vec<String>> {
    let pages: Vec<Vec<String>> = serde_json::from_value(pages).ok()?;
    if pages.is_empty() || pages.iter().any(Vec::is_empty) {
        return None;
    }
    let mut all: Vec<String> = pages.into_iter().flatten().collect();
    all.sort_unstable();
    all.dedup();
    Some(all)
}

/// The alarm `{alarm}` was named in the delivered notification `{page}`.
fn told(page: &str, alarm: &str) -> String {
    format!(
        "({page}.status = 'delivered' \
         AND {alarm} = ANY(COALESCE({page}.sent_alarm_ids, {page}.alarm_ids)))"
    )
}

/// The alarm `{alarm}` belonged to a project or environment that was deleted
/// since, which the notification `{stored}` still names.
fn orphaned(alarm: &str, stored: &str) -> String {
    format!(
        "(({stored}.project_id IS NOT NULL AND {alarm}.project_id IS NULL) \
         OR ({stored}.environment_id IS NOT NULL AND {alarm}.environment_id IS NULL))"
    )
}

/// `change`, an `INSERT` or `UPDATE` of `alarms` that returns every column,
/// storing in the same statement what each alarm it touches `owes`. Returns
/// the alarms' rows, with what [`Stored::from_row`] reads. `account` is the
/// linked Temps Cloud account, empty for none and `None` when not known: an
/// alarm keeps the one it fired under.
///
/// An alarm stored silently owes nothing, nor does one whose project was
/// deleted. Neither does the recovery of one whose page reached nobody:
/// failed, dropped, or never had a destination. An alarm with no page on
/// record, because a release that kept none raised it, owes its recovery to
/// whoever the routes select.
pub(super) fn with_notification(
    change: &str,
    values: Vec<Value>,
    owes: &Owes<'_>,
    account: Option<String>,
) -> Statement {
    let first = values.len() + 1;
    let (kind, excluded, linked, claim) = (first, first + 1, first + 2, first + 3);
    // What a page still to be sent will reach is not known, so the recovery of
    // its alarm is on its own.
    let group = if owes.together {
        format!(
            "CASE WHEN EXISTS (SELECT 1 FROM alarm_notifications p WHERE p.status = 'pending' \
                 AND p.alarm_ids @> ARRAY[c.id] AND p.kind <> 'resolved') THEN 'alarm:' || c.id \
             ELSE c.severity || ':' || COALESCE((SELECT string_agg(DISTINCT d.key, ',' ORDER BY d.key) \
                 FROM alarm_notifications p \
                 CROSS JOIN LATERAL jsonb_array_elements_text(p.destinations) d(key) \
                 WHERE p.alarm_ids @> ARRAY[c.id] AND p.kind <> 'resolved' AND {told}), '') END",
            told = told("p", "c.id"),
        )
    } else {
        "'alarm:' || c.id".to_string()
    };
    let sql = format!(
        "WITH changed AS ({change}), \
         owing AS (SELECT c.id, c.severity, c.project_id, c.environment_id, \
                 {ORDER_KEY} AS order_key, {group} AS together, \
                 COALESCE((SELECT p.cloud_account FROM alarm_notifications p \
                     WHERE p.alarm_ids @> ARRAY[c.id] AND p.cloud_account IS NOT NULL \
                     ORDER BY p.id LIMIT 1), ${linked}::text) AS account \
             FROM changed c \
             WHERE COALESCE(c.metadata->>'{STORED_SILENTLY_KEY}', 'false') <> 'true' \
             AND NOT EXISTS (SELECT 1 FROM alarm_notifications p \
                 WHERE p.alarm_ids @> ARRAY[c.id] AND {orphaned}) \
             AND (${kind} <> 'resolved' \
                 OR NOT EXISTS (SELECT 1 FROM alarm_notifications p \
                     WHERE p.alarm_ids @> ARRAY[c.id] AND p.kind = 'fired') \
                 OR EXISTS (SELECT 1 FROM alarm_notifications p \
                     WHERE p.alarm_ids @> ARRAY[c.id] AND p.kind <> 'resolved' \
                     AND (p.status = 'pending' OR {told})))), \
         hurried AS (UPDATE alarm_notifications p SET next_attempt_at = clock_timestamp() \
             FROM changed c WHERE p.status = 'pending' \
             AND NOT (p.attempts = 0 \
                 AND COALESCE((p.content->>'unfinished')::boolean, FALSE)) \
             AND (p.order_key = {ORDER_KEY} OR p.alarm_ids @> ARRAY[c.id])), \
         owed AS (INSERT INTO alarm_notifications \
             (alarm_id, alarm_ids, project_id, environment_id, cloud_account, kind, order_key, \
              notification_id, severity, excluded_kinds, content, attempts, claim, claimed_until) \
             SELECT min(c.id), array_agg(c.id ORDER BY c.id), min(c.project_id), \
                 min(c.environment_id), \
                 c.account, ${kind}, min(c.order_key), \
                 gen_random_uuid()::text, min(c.severity), ${excluded}::jsonb, \
                 CASE WHEN (SELECT count(DISTINCT (together, account)) FROM owing) > 1 \
                         AND count(*) > 1 \
                     THEN '{{\"mixed\": true}}'::jsonb END, \
                 CASE WHEN {free} THEN 1 ELSE 0 END, \
                 CASE WHEN {free} THEN ${claim}::uuid END, \
                 CASE WHEN {free} THEN now() + interval '{CLAIM_SECONDS} seconds' END \
             FROM owing c GROUP BY c.together, c.account \
             RETURNING id, alarm_ids, notification_id, claim, cloud_account) \
         SELECT c.*, TRUE AS owed_known, o.id AS owed_id, o.notification_id AS owed_notification_id, \
             o.claim AS owed_claim, o.cloud_account AS owed_account, \
             (SELECT CASE WHEN bool_and(EXISTS (SELECT 1 FROM alarm_notifications f \
                     WHERE f.alarm_ids @> ARRAY[a.id] AND f.kind = 'fired')) \
                 THEN (SELECT jsonb_agg(p.destinations) FROM alarm_notifications p \
                     WHERE p.alarm_ids && o.alarm_ids AND p.kind <> 'resolved' \
                     AND p.status = 'delivered' \
                     AND COALESCE(p.sent_alarm_ids, p.alarm_ids) && o.alarm_ids) END \
                 FROM unnest(o.alarm_ids) a(id)) AS page_destinations \
         FROM changed c LEFT JOIN owed o ON o.alarm_ids @> ARRAY[c.id] ORDER BY c.id",
        orphaned = orphaned("c", "p"),
        told = told("p", "c.id"),
        free = format_args!(
            "${claim}::uuid IS NOT NULL AND NOT EXISTS (SELECT 1 FROM alarm_notifications e \
             WHERE e.status = 'pending' \
             AND (e.order_key = min(c.order_key) OR e.alarm_ids && array_agg(c.id)))"
        ),
    );
    let mut values = values;
    values.extend([
        owes.kind.as_str().into(),
        owes.excluded.map(|kinds| serde_json::json!(kinds)).into(),
        account.into(),
        owes.send_now.then(Uuid::new_v4).into(),
    ]);
    Statement::from_sql_and_values(DatabaseBackend::Postgres, sql, values)
}

/// `insert`, which stores one alarm and returns every column, adding it in the
/// same statement to what the digest `digest` announces. Its sender finishes
/// the digest once it stored every alarm, and until then nothing makes it due:
/// it would go out without the alarms still to come. One that stopped before
/// that leaves it to the worker, which names the alarms it finds.
pub(super) fn with_digest(
    insert: &str,
    values: Vec<Value>,
    digest: Uuid,
    account: String,
) -> Result<Statement, AlarmError> {
    let content = encode(&Digest {
        environment_id: None,
        title: String::new(),
        message: String::new(),
        metadata: None,
        unfinished: true,
    })?;
    let first = values.len() + 1;
    let (id, linked, content_value) = (first, first + 1, first + 2);
    let sql = format!(
        "WITH changed AS ({insert}), \
         owed AS (INSERT INTO alarm_notifications \
             (alarm_id, alarm_ids, project_id, environment_id, cloud_account, kind, order_key, \
              notification_id, severity, excluded_kinds, content, next_attempt_at) \
             SELECT c.id, ARRAY[c.id], c.project_id, c.environment_id, ${linked}::text, 'fired', \
                 {ORDER_KEY}, ${id}::text, c.severity, '[]'::jsonb, ${content_value}::jsonb, \
                 now() + interval '{DIGEST_WAIT_SECONDS} seconds' FROM changed c \
             ON CONFLICT (notification_id) DO UPDATE \
                 SET alarm_ids = alarm_notifications.alarm_ids || excluded.alarm_ids, \
                     next_attempt_at = excluded.next_attempt_at) \
         SELECT c.* FROM changed c"
    );
    let mut values = values;
    values.extend([digest.to_string().into(), account.into(), content.into()]);
    Ok(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        values,
    ))
}

fn encode(content: &Digest) -> Result<serde_json::Value, AlarmError> {
    serde_json::to_value(content).map_err(|error| AlarmError::Database {
        operation: "encode a digest notification".to_string(),
        reason: error.to_string(),
    })
}

/// What a notification about several alarms at once says.
#[derive(Debug, Serialize, Deserialize)]
struct Digest {
    environment_id: Option<i32>,
    title: String,
    message: String,
    metadata: Option<serde_json::Value>,
    /// Its sender has not said yet what it says ([`with_digest`]).
    #[serde(default)]
    unfinished: bool,
}

/// The alarms a digest lists by name at most.
const DIGEST_MAX_LISTED: usize = 20;

impl Digest {
    /// What is left to say when only `open` of its alarms still are.
    fn about(mut self, open: &[&alarms::Model]) -> Self {
        let first = open.first().map_or("", |alarm| alarm.title.as_str());
        self.title = format!("{} alarms: {first}", open.len());
        let mut lines: Vec<&str> = open
            .iter()
            .take(DIGEST_MAX_LISTED)
            .map(|alarm| alarm.title.as_str())
            .collect();
        let more = format!("and {} more", open.len().saturating_sub(DIGEST_MAX_LISTED));
        if open.len() > DIGEST_MAX_LISTED {
            lines.push(&more);
        }
        self.message = lines.join("\n");
        // Entries about one alarm each, such as the series that breached.
        let still_open = |entry: &serde_json::Value| {
            entry
                .get("alarm_id")
                .and_then(serde_json::Value::as_i64)
                .is_none_or(|id| open.iter().any(|alarm| i64::from(alarm.id) == id))
        };
        if let Some(serde_json::Value::Object(metadata)) = &mut self.metadata {
            for entries in metadata
                .values_mut()
                .filter_map(|value| value.as_array_mut())
            {
                entries.retain(still_open);
            }
        }
        self
    }
}

/// A digest of alarms that were stored without a page each.
#[derive(Debug, Clone)]
pub struct AlarmDigest {
    /// The one its alarms were stored for
    /// ([`AlarmService::fire_alarm_for_digest`]).
    pub id: Uuid,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub severity: AlarmSeverity,
    pub title: String,
    pub message: String,
    pub metadata: Option<serde_json::Value>,
    /// The alarms it announces.
    pub alarm_ids: Vec<i32>,
}

/// What became of an alarm's latest notification.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct AlarmNotificationState {
    pub alarm_id: i32,
    /// `fired`, `raised` or `resolved`.
    pub kind: String,
    /// `pending`, `delivered`, `failed`, `no_destination` or `throttled`.
    pub status: String,
    pub attempts: i32,
    /// When it is sent next, while `pending`.
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// Why it has not been delivered.
    pub last_error: Option<String>,
    pub settled_at: Option<DateTime<Utc>>,
}

/// What an attempt leaves a notification as.
#[derive(Debug, PartialEq, Eq)]
struct Settled {
    status: &'static str,
    reason: Option<String>,
    destinations: Vec<String>,
    attempts: i32,
    /// When it is due again, while `pending`.
    again_at: Option<DateTime<Utc>>,
    /// Whether this attempt was held back.
    held_back: bool,
}

impl Settled {
    fn over(status: &'static str, reason: Option<String>, attempts: i32) -> Self {
        Self {
            status,
            reason,
            destinations: Vec::new(),
            attempts,
            again_at: None,
            held_back: false,
        }
    }
}

/// A notification as the attempt being made at it finds it.
#[derive(Debug, Clone, Copy)]
struct Attempt {
    kind: Kind,
    /// The ones made so far, this one included.
    number: i32,
    /// Whether a similar notification already held it back once.
    was_held_back: bool,
    created_at: DateTime<Utc>,
}

/// A claimed attempt, and the alarms it names.
#[derive(Debug)]
struct Claimed<'a> {
    id: i64,
    claim: Uuid,
    attempt: Attempt,
    severity: &'a str,
    /// `None` when it names all of its alarms.
    named: Option<Vec<i32>>,
}

/// Who may get a notification.
#[derive(Debug, Clone, Copy, Default)]
struct Audience<'a> {
    excluded: &'a [&'a str],
    only: Option<&'a [String]>,
    account: Option<&'a str>,
}

/// What becomes of a notification after `attempt` ended in `outcome`.
fn after(
    attempt: Attempt,
    outcome: Result<AlertOutcome, NotificationError>,
    now: DateTime<Utc>,
) -> Settled {
    let gives_up_at = attempt.created_at + Duration::hours(MAX_AGE_HOURS);
    let reason = match outcome {
        Ok(AlertOutcome::Delivered { destinations }) => {
            return Settled {
                destinations,
                ..Settled::over(DELIVERED, None, attempt.number)
            }
        }
        Ok(AlertOutcome::NoDestination) => {
            return Settled::over(
                NO_DESTINATION,
                Some("No enabled notification destination is selected for it".to_string()),
                attempt.number,
            )
        }
        Ok(AlertOutcome::Throttled { until, accepted }) => {
            // A page waits for the throttle once. Held back again by one that
            // was delivered, another like it went out meanwhile, and a
            // recovery nobody was sent in time is old news. One still being
            // sent may reach nobody, so it is waited for.
            let covered = accepted && (attempt.kind == Kind::Resolved || attempt.was_held_back);
            return if covered || until > gives_up_at {
                Settled {
                    held_back: true,
                    ..Settled::over(THROTTLED, Some(HELD_BACK.to_string()), attempt.number)
                }
            } else {
                Settled {
                    again_at: Some(until),
                    held_back: true,
                    // Nothing was tried.
                    ..Settled::over(PENDING, Some(HELD_BACK.to_string()), attempt.number - 1)
                }
            };
        }
        Ok(AlertOutcome::Undelivered { reason, for_good }) => {
            if for_good {
                return Settled::over(FAILED, Some(reason), attempt.number);
            }
            reason
        }
        // Its text can name a host or an address, so it stays in the log.
        Err(_) => "The notification could not be sent; the server log has the details".to_string(),
    };
    let again_at = now + retry_delay(attempt.number);
    if attempt.number < MAX_ATTEMPTS && again_at < gives_up_at {
        Settled {
            again_at: Some(again_at),
            ..Settled::over(PENDING, Some(reason), attempt.number)
        }
    } else {
        Settled::over(FAILED, Some(reason), attempt.number)
    }
}

/// How long after failed attempt `number`, counted from 1, the next one is made.
fn retry_delay(number: i32) -> Duration {
    let delay = RetryConfig::default()
        .with_base_delay(FIRST_RETRY_DELAY)
        .with_backoff_factor(RETRY_FACTOR)
        .with_max_delay(LONGEST_RETRY_DELAY)
        .compute_delay(u32::try_from(number - 1).unwrap_or(0));
    Duration::seconds(i64::try_from(delay.as_secs()).unwrap_or(i64::MAX))
}

/// What became of the pages of an alarm that is over.
#[derive(Debug, FromQueryResult)]
struct AlarmPages {
    alarm_id: i32,
    /// Whether the page it fired with was recorded.
    on_record: bool,
    /// Whether a destination accepted one.
    told: bool,
    /// Who accepted each.
    destinations: Option<serde_json::Value>,
    /// Its project or environment was deleted.
    orphaned: bool,
    /// The same is wrong again, as a newer alarm.
    again: bool,
}

/// What the worker does with a notification it claimed.
enum Decision {
    Send {
        notification: Box<NotificationData>,
        excluded: Vec<String>,
        recipients: Option<Vec<String>>,
        severity: String,
        /// The alarms it names, `None` for all of its own.
        named: Option<Vec<i32>>,
    },
    /// Not now, without counting an attempt.
    Wait,
    Drop(&'static str),
}

fn database_error(operation: &str) -> impl FnOnce(sea_orm::DbErr) -> AlarmError + '_ {
    move |error| AlarmError::Database {
        operation: operation.to_string(),
        reason: error.to_string(),
    }
}

impl AlarmService {
    /// Send `notification`, which `stored` is the record of, unless somebody
    /// else does, and record what came of it.
    pub(super) async fn send_stored(
        &self,
        stored: &Stored,
        kind: Kind,
        severity: &str,
        mut notification: NotificationData,
        excluded: &[&str],
    ) {
        let owed = match stored {
            Stored::Nothing => return,
            Stored::Owed(owed) => Some(owed),
            Stored::Unknown => None,
        };
        let linked = self.linked_account();
        let Some(owed) = owed else {
            let to = Audience {
                excluded,
                account: Some(&linked),
                only: None,
            };
            if let Err(error) = self.attempt(notification, to, false).await {
                error!(kind = kind.as_str(), %error, "Failed to send an alarm notification");
            }
            return;
        };
        let Some(claim) = owed.claim else {
            self.wake.notify_one();
            return;
        };
        // Several stored together are sent one after another, and a slow
        // destination can outlast the claims of the last ones.
        match self.renew(owed.id, claim, None).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                error!(alarm_notification_id = owed.id, %error, "Failed to start sending an alarm notification; the worker will");
                return;
            }
        }
        notification.id = owed.notification_id.clone();
        let created_at = Utc::now();
        let to = Audience {
            excluded,
            only: owed.recipients.as_deref(),
            account: owed.account.as_deref(),
        };
        let outcome = self.attempt(notification, to, false).await;
        let attempt = Attempt {
            kind,
            number: 1,
            was_held_back: false,
            created_at,
        };
        let claimed = Claimed {
            id: owed.id,
            claim,
            attempt,
            severity,
            named: None,
        };
        self.settle(claimed, outcome).await;
    }

    /// The linked Temps Cloud account, empty for none.
    pub(super) fn linked_account(&self) -> String {
        self.notification_service
            .cloud_account()
            .unwrap_or_default()
    }

    /// Hold the claim for a whole attempt from now, which names only the alarms
    /// `named`, or all of them. Stored before the attempt, so that one cut
    /// short still says whom it was about. `false` when somebody else took the
    /// notification over.
    async fn renew(&self, id: i64, claim: Uuid, named: Option<&[i32]>) -> Result<bool, AlarmError> {
        let renewed = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE alarm_notifications \
                     SET claimed_until = now() + interval '{CLAIM_SECONDS} seconds', \
                     sent_alarm_ids = CASE WHEN $3::jsonb IS NOT NULL \
                         THEN ARRAY(SELECT jsonb_array_elements_text($3::jsonb)::int) END \
                     WHERE id = $1 AND claim = $2 AND status = 'pending'"
                ),
                [
                    id.into(),
                    claim.into(),
                    named.map(|named| serde_json::json!(named)).into(),
                ],
            ))
            .await
            .map_err(database_error("renew the claim of an alarm notification"))?;
        Ok(renewed.rows_affected() > 0)
    }

    /// Settle what was stored for a recovery nobody is to be told of.
    pub(super) async fn drop_stored(&self, stored: &Stored, reason: &str) {
        let Stored::Owed(Owed {
            id,
            claim: Some(claim),
            ..
        }) = stored
        else {
            return;
        };
        let settled = Settled::over(DROPPED, Some(reason.to_string()), 0);
        if let Err(error) = self.record(*id, *claim, &settled, None, None).await {
            error!(alarm_notification_id = id, %error, "Failed to record an alarm notification");
        }
    }

    async fn attempt(
        &self,
        notification: NotificationData,
        to: Audience<'_>,
        counted: bool,
    ) -> Result<AlertOutcome, NotificationError> {
        let send = self.notification_service.deliver_alert(AlertDelivery {
            notification,
            excluded_provider_kinds: to.excluded,
            only_destinations: to.only,
            cloud_account: to.account.filter(|account| !account.is_empty()),
            counted,
        });
        match tokio::time::timeout(SEND_TIMEOUT, send).await {
            Ok(outcome) => outcome,
            Err(_) => Ok(AlertOutcome::Undelivered {
                reason: format!(
                    "No destination answered within {} seconds",
                    SEND_TIMEOUT.as_secs()
                ),
                for_good: false,
            }),
        }
    }

    /// Record what came of an attempt. A failure to record it is logged: the
    /// claim expires, and the next attempt finds what was already accepted.
    async fn settle(&self, claimed: Claimed<'_>, outcome: Result<AlertOutcome, NotificationError>) {
        let Claimed {
            id,
            claim,
            attempt,
            severity,
            named,
        } = claimed;
        if let Err(error) = &outcome {
            warn!(alarm_notification_id = id, attempt = attempt.number, %error, "An alarm notification could not be sent");
        }
        let settled = after(attempt, outcome, Utc::now());
        match settled.status {
            FAILED => error!(
                alarm_notification_id = id,
                attempts = settled.attempts,
                reason = settled.reason.as_deref().unwrap_or_default(),
                "Gave up on an alarm notification: nobody was told"
            ),
            PENDING => warn!(
                alarm_notification_id = id,
                attempts = settled.attempts,
                reason = settled.reason.as_deref().unwrap_or_default(),
                again_at = ?settled.again_at,
                "An alarm notification was not delivered; it will be sent again"
            ),
            _ => debug!(
                alarm_notification_id = id,
                status = settled.status,
                "An alarm notification is settled"
            ),
        }
        if let Err(error) = self
            .record(id, claim, &settled, Some(severity), named)
            .await
        {
            error!(alarm_notification_id = id, %error, "Failed to record what came of an alarm notification");
        }
        // Whatever waited for it can be sent.
        self.wake.notify_one();
    }

    /// Store `settled`. That it was delivered counts whoever holds the claim
    /// now; anything else only from the holder. A notification another one
    /// began to wait for during the attempt ([`with_notification`]) is due at
    /// once.
    async fn record(
        &self,
        id: i64,
        claim: Uuid,
        settled: &Settled,
        severity: Option<&str>,
        named: Option<Vec<i32>>,
    ) -> Result<(), AlarmError> {
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "UPDATE alarm_notifications SET status = $3, last_error = $4, \
                     destinations = $5, attempts = $6, severity = COALESCE($8, severity), \
                     held_back = held_back OR $9, \
                     sent_alarm_ids = CASE WHEN $10::jsonb IS NOT NULL \
                         THEN ARRAY(SELECT jsonb_array_elements_text($10::jsonb)::int) \
                         ELSE sent_alarm_ids END, \
                     next_attempt_at = CASE \
                         WHEN next_attempt_at > claimed_until - interval '{CLAIM_SECONDS} seconds' \
                             THEN now() \
                         ELSE COALESCE($7, next_attempt_at) END, \
                     claim = NULL, claimed_until = NULL, \
                     settled_at = CASE WHEN $3 <> 'pending' THEN now() END \
                     WHERE id = $1 AND status = 'pending' AND (claim = $2 OR $3 = 'delivered')"
                ),
                [
                    id.into(),
                    claim.into(),
                    settled.status.into(),
                    settled.reason.clone().into(),
                    serde_json::json!(settled.destinations).into(),
                    settled.attempts.into(),
                    settled.again_at.into(),
                    severity.map(str::to_string).into(),
                    settled.held_back.into(),
                    named.map(|named| serde_json::json!(named)).into(),
                ],
            ))
            .await
            .map_err(database_error("record an alarm notification"))?;
        Ok(())
    }

    /// Finish the one notification for all the alarms of `digest` and send it.
    /// They were stored without one each ([`Self::fire_alarm_for_digest`]), and
    /// with the digest: when it cannot be finished, it is left to the worker,
    /// because sending it here too could tell everybody twice.
    pub async fn send_digest_notification(&self, digest: AlarmDigest) {
        let content = Digest {
            environment_id: digest.environment_id,
            title: digest.title,
            message: digest.message,
            metadata: digest.metadata,
            unfinished: false,
        };
        let stored = match self
            .store_digest(
                digest.id,
                &digest.alarm_ids,
                digest.project_id,
                digest.severity,
                &content,
            )
            .await
        {
            Ok(stored) => stored,
            Err(error) => {
                error!(project_id = digest.project_id, digest = %digest.id, %error, "Failed to finish a digest notification; it is sent without its details");
                return;
            }
        };
        let severity = digest.severity.as_str();
        let notification = self
            .digest_notification(Some(digest.project_id), digest.severity, content)
            .await;
        self.send_stored(&stored, Kind::Fired, severity, notification, &[])
            .await;
    }

    async fn store_digest(
        &self,
        digest: Uuid,
        alarm_ids: &[i32],
        project_id: i32,
        severity: AlarmSeverity,
        content: &Digest,
    ) -> Result<Stored, AlarmError> {
        let Some(first) = alarm_ids.iter().min() else {
            return Ok(Stored::Unknown);
        };
        let environment_id = content.environment_id;
        let content = encode(content)?;
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO alarm_notifications (alarm_id, alarm_ids, kind, order_key, \
                     notification_id, severity, excluded_kinds, content, attempts, claim, \
                     claimed_until, project_id, environment_id, cloud_account) \
                     VALUES ($1, ARRAY(SELECT jsonb_array_elements_text($2)::int), 'fired', \
                     'alarm:' || $1, $9, $3, '[]'::jsonb, $4, 1, $5, \
                     now() + interval '{CLAIM_SECONDS} seconds', $6, $7, $8) \
                     ON CONFLICT (notification_id) DO UPDATE SET severity = excluded.severity, \
                         content = excluded.content, attempts = 1, claim = excluded.claim, \
                         claimed_until = excluded.claimed_until, next_attempt_at = now() \
                         WHERE alarm_notifications.status = 'pending' \
                         AND alarm_notifications.attempts = 0 \
                     RETURNING TRUE AS owed_known, id AS owed_id, notification_id AS owed_notification_id, \
                     claim AS owed_claim, cloud_account AS owed_account"
                ),
                [
                    (*first).into(),
                    serde_json::json!(alarm_ids).into(),
                    severity.as_str().into(),
                    content.into(),
                    Uuid::new_v4().into(),
                    project_id.into(),
                    environment_id.into(),
                    self.linked_account().into(),
                    digest.to_string().into(),
                ],
            ))
            .await
            .map_err(database_error("store a digest notification"))?;
        // No row: the worker took it over already.
        Ok(row.as_ref().map_or(Stored::Nothing, Stored::from_row))
    }

    async fn digest_notification(
        &self,
        project_id: Option<i32>,
        severity: AlarmSeverity,
        content: Digest,
    ) -> NotificationData {
        let mut metadata = self
            .build_notification_metadata(project_id, None, None)
            .await;
        super::merge_metadata(&mut metadata, content.metadata.as_ref());
        NotificationData {
            id: Uuid::new_v4().to_string(),
            title: content.title,
            message: content.message,
            notification_type: severity.to_notification_type(),
            priority: severity.to_notification_priority(),
            severity: Some(severity.as_str().to_string()),
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: severity == AlarmSeverity::Critical,
            project_id,
            environment_id: content.environment_id,
            // Its only sender is the metric alert evaluator.
            source: Some(NotificationSource::MetricAlert),
            extra_sources: Vec::new(),
        }
    }

    /// Raise an open alarm to `severity` inside the caller's transaction, and
    /// owe a notification of it at the new severity. Returns whether it was
    /// lower. A severity that goes down changes nothing: the alarm keeps the
    /// one it was announced at.
    pub async fn raise_severity_in<C: ConnectionTrait>(
        db: &C,
        alarm_id: i32,
        project_id: i32,
        severity: AlarmSeverity,
    ) -> Result<bool, DbErr> {
        let lower = match severity {
            AlarmSeverity::Critical => "'info', 'warning'",
            AlarmSeverity::Warning => "'info'",
            AlarmSeverity::Info => return Ok(false),
        };
        let owes = Owes {
            kind: Kind::Raised,
            excluded: Some(&[]),
            together: false,
            send_now: false,
        };
        let row = db
            .query_one(with_notification(
                &format!(
                    "UPDATE alarms SET severity = $3, updated_at = clock_timestamp() \
                     WHERE id = $1 AND project_id = $2 \
                     AND status IN ('firing', 'acknowledged') AND severity IN ({lower}) \
                     RETURNING *"
                ),
                vec![alarm_id.into(), project_id.into(), severity.as_str().into()],
                &owes,
                None,
            ))
            .await?;
        Ok(row.is_some())
    }

    /// What became of the latest notification of each of `alarm_ids`. An alarm
    /// that owed none, or raised by a release that kept no record, is left
    /// out, and one dropped because it no longer applied, or sent without
    /// naming the alarm, is passed over.
    pub async fn notification_states(
        &self,
        alarm_ids: &[i32],
    ) -> Result<HashMap<i32, AlarmNotificationState>, AlarmError> {
        if alarm_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let states = AlarmNotificationState::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT a.id AS alarm_id, n.kind, n.status, n.attempts, \
             CASE WHEN n.status = 'pending' THEN n.next_attempt_at END AS next_attempt_at, \
             n.last_error, n.settled_at \
             FROM (SELECT value::int AS id FROM jsonb_array_elements_text($1)) a \
             CROSS JOIN LATERAL (SELECT * FROM alarm_notifications n \
                 WHERE n.alarm_ids @> ARRAY[a.id] AND n.status <> 'dropped' \
                 AND (n.status <> 'delivered' OR n.sent_alarm_ids IS NULL \
                     OR a.id = ANY(n.sent_alarm_ids)) \
                 ORDER BY n.id DESC LIMIT 1) n",
            [serde_json::json!(alarm_ids).into()],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(database_error("read the notifications of alarms"))?;
        Ok(states
            .into_iter()
            .map(|state| (state.alarm_id, state))
            .collect())
    }

    /// Deliver what is owed for as long as the process runs: what a
    /// transaction stored, and what failed or was cut short, whichever process
    /// it happened in.
    pub fn start_delivery(self: &Arc<Self>) {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let mut sending = JoinSet::new();
            let mut maintained: Option<tokio::time::Instant> = None;
            loop {
                let free = MAX_CONCURRENT.saturating_sub(sending.len());
                match service.claim_due(free).await {
                    Ok(due) => {
                        for owed in due {
                            let service = Arc::clone(&service);
                            sending.spawn(async move { service.deliver(owed).await });
                        }
                    }
                    Err(error) => error!(%error, "Failed to look for due alarm notifications"),
                }
                if maintained.is_none_or(|last| last.elapsed() >= MAINTENANCE_EVERY) {
                    maintained = Some(tokio::time::Instant::now());
                    if let Err(error) = service.maintain_outbox().await {
                        error!(%error, "Failed to clean up alarm notifications");
                    }
                }
                tokio::select! {
                    () = tokio::time::sleep(POLL) => {}
                    () = service.wake.notified() => {}
                    Some(sent) = sending.join_next() => {
                        if let Err(error) = sent {
                            // Its claim expires, and it is sent again.
                            error!(%error, "Sending an alarm notification stopped unexpectedly");
                        }
                    }
                }
            }
        });
    }

    /// Deliver everything that is due now, one after another. Returns how many
    /// notifications were looked at.
    pub async fn deliver_due(&self) -> Result<usize, AlarmError> {
        let mut delivered = 0;
        loop {
            let due = self.claim_due(MAX_CONCURRENT).await?;
            if due.is_empty() {
                return Ok(delivered);
            }
            for owed in due {
                self.deliver(owed).await;
                delivered += 1;
            }
        }
    }

    /// Claim up to `limit` due notifications. One waits for every earlier one
    /// that shares its order or an alarm.
    async fn claim_due(&self, limit: usize) -> Result<Vec<alarm_notifications::Model>, AlarmError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        alarm_notifications::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "WITH due AS (SELECT n.id FROM alarm_notifications n \
                 WHERE n.status = 'pending' AND n.next_attempt_at <= now() \
                 AND (n.claimed_until IS NULL OR n.claimed_until <= now()) \
                 AND NOT EXISTS (SELECT 1 FROM alarm_notifications e \
                     WHERE e.status = 'pending' AND e.id < n.id \
                     AND (e.order_key = n.order_key OR e.alarm_ids && n.alarm_ids)) \
                 ORDER BY n.next_attempt_at, n.id LIMIT $1 FOR UPDATE SKIP LOCKED) \
                 UPDATE alarm_notifications n SET claim = $2, attempts = n.attempts + 1, \
                 cloud_account = COALESCE(n.cloud_account, $3), \
                 claimed_until = now() + interval '{CLAIM_SECONDS} seconds' \
                 FROM due WHERE n.id = due.id RETURNING n.*"
            ),
            [
                limit.into(),
                Uuid::new_v4().into(),
                self.linked_account().into(),
            ],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(database_error("claim due alarm notifications"))
    }

    /// Make one attempt at a claimed notification.
    async fn deliver(&self, owed: alarm_notifications::Model) {
        let (Some(claim), Some(kind)) = (owed.claim, kind_of(&owed.kind)) else {
            return;
        };
        let now = Utc::now();
        let too_old = owed.created_at + Duration::hours(MAX_AGE_HOURS) <= now;
        let accepted = self.accepted_before(&owed).await;
        let settled = if matches!(accepted, Ok(true)) {
            Settled::over(DELIVERED, None, owed.attempts - 1)
        } else if accepted.is_ok() && (owed.attempts > MAX_ATTEMPTS || too_old) {
            // Attempts cut short count: one that never ends must not repeat
            // forever.
            error!(
                alarm_notification_id = owed.id,
                alarm_id = owed.alarm_id,
                "Gave up on an alarm notification: nobody was told"
            );
            Settled::over(
                FAILED,
                Some(
                    owed.last_error
                        .clone()
                        .unwrap_or_else(|| "It could not be sent in time".to_string()),
                ),
                owed.attempts - 1,
            )
        } else {
            let decision = match accepted {
                Ok(_) => self.decide(&owed, kind).await,
                Err(error) => Err(error),
            };
            match decision {
                Ok(Decision::Send {
                    mut notification,
                    excluded,
                    recipients,
                    severity,
                    named,
                }) => {
                    notification.id = owed.notification_id.clone();
                    let excluded: Vec<&str> = excluded.iter().map(String::as_str).collect();
                    let to = Audience {
                        excluded: &excluded,
                        only: recipients.as_deref(),
                        account: owed.cloud_account.as_deref(),
                    };
                    match self.renew(owed.id, claim, named.as_deref()).await {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(error) => {
                            // Its claim expires, and it is sent then.
                            error!(alarm_notification_id = owed.id, %error, "Failed to start sending an alarm notification");
                            return;
                        }
                    }
                    let outcome = self.attempt(*notification, to, owed.held_back).await;
                    let claimed = Claimed {
                        id: owed.id,
                        claim,
                        attempt: Attempt {
                            kind,
                            number: owed.attempts,
                            was_held_back: owed.held_back,
                            created_at: owed.created_at,
                        },
                        severity: &severity,
                        named,
                    };
                    self.settle(claimed, outcome).await;
                    return;
                }
                Ok(Decision::Wait) => Settled {
                    again_at: Some(now + Duration::seconds(MONITOR_RECHECK_SECONDS)),
                    ..Settled::over(PENDING, owed.last_error.clone(), owed.attempts - 1)
                },
                Ok(Decision::Drop(reason)) => {
                    info!(
                        alarm_notification_id = owed.id,
                        alarm_id = owed.alarm_id,
                        reason,
                        "Dropped an alarm notification that no longer applies"
                    );
                    Settled::over(DROPPED, Some(reason.to_string()), owed.attempts - 1)
                }
                Err(error) => {
                    error!(alarm_notification_id = owed.id, %error, "Failed to prepare an alarm notification");
                    Settled {
                        again_at: Some(now + Duration::seconds(MONITOR_RECHECK_SECONDS)),
                        ..Settled::over(PENDING, owed.last_error.clone(), owed.attempts - 1)
                    }
                }
            }
        };
        if let Err(error) = self.record(owed.id, claim, &settled, None, None).await {
            error!(alarm_notification_id = owed.id, %error, "Failed to record an alarm notification");
        }
        self.wake.notify_one();
    }

    /// Whether a destination accepted an earlier attempt that was cut short
    /// before it was recorded here. It counts also when the notification no
    /// longer applies: whoever received it is told of the recovery.
    async fn accepted_before(&self, owed: &alarm_notifications::Model) -> Result<bool, AlarmError> {
        if owed.attempts <= 1 {
            return Ok(false);
        }
        let accepted = notifications::Entity::find()
            .filter(notifications::Column::NotificationId.eq(&owed.notification_id))
            .filter(notifications::Column::SentAt.is_not_null())
            .count(self.db.as_ref())
            .await?;
        Ok(accepted > 0)
    }

    /// Whether a claimed notification still applies, and what it says now.
    async fn decide(
        &self,
        owed: &alarm_notifications::Model,
        kind: Kind,
    ) -> Result<Decision, AlarmError> {
        let about = alarms::Entity::find()
            .filter(alarms::Column::Id.is_in(owed.alarm_ids.iter().copied()))
            .order_by_asc(alarms::Column::Id)
            .all(self.db.as_ref())
            .await?;
        if kind == Kind::Resolved {
            return self.decide_recovery(owed, about).await;
        }
        let now = Utc::now();
        let open = |alarm: &&alarms::Model| {
            alarm.status != AlarmStatus::Resolved.as_str()
                && alarm.silenced_until.is_none_or(|until| until <= now)
        };
        let open: Vec<&alarms::Model> = about.iter().filter(open).collect();
        let Some(alarm) = open.first().copied() else {
            return Ok(Decision::Drop(
                "The alarm was resolved or silenced before it was sent",
            ));
        };
        // What it depends on besides the alarm, and the severity already sent.
        let state = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("SELECT NOT {orphaned} AND (a.project_id IS NULL OR EXISTS (SELECT 1 FROM projects p \
                     WHERE p.id = a.project_id AND NOT p.is_deleted)) \
                 AND (a.environment_id IS NULL OR EXISTS (SELECT 1 FROM environments e \
                     WHERE e.id = a.environment_id AND e.deleted_at IS NULL)) AS scope_live, \
                 (a.metadata->>'cron_monitor_id') IS NULL OR EXISTS (SELECT 1 \
                     FROM cron_monitors m WHERE m.id::text = a.metadata->>'cron_monitor_id' \
                     AND m.enabled AND m.status = 'failing') AS still_failing, \
                 EXISTS (SELECT 1 FROM alarm_notifications n WHERE n.id < $2 \
                     AND n.alarm_ids @> ARRAY[a.id] AND n.kind <> 'resolved' \
                     AND {told} AND n.severity = a.severity) AS already_sent \
                 FROM alarms a JOIN alarm_notifications o ON o.id = $2 WHERE a.id = $1",
                 orphaned = orphaned("a", "o"), told = told("n", "a.id")),
                [alarm.id.into(), owed.id.into()],
            ))
            .await?;
        let Some(state) = state else {
            return Ok(Decision::Drop("The alarm no longer exists"));
        };
        if !state.try_get::<bool>("", "scope_live")? {
            return Ok(Decision::Drop(
                "The alarm's project or environment was deleted",
            ));
        }
        if kind == Kind::Raised && state.try_get::<bool>("", "already_sent")? {
            return Ok(Decision::Drop(
                "The alarm was already announced at this severity",
            ));
        }
        if !state.try_get::<bool>("", "still_failing")? {
            // The sweep is about to close the alarm.
            return Ok(Decision::Wait);
        }
        let excluded = match &owed.excluded_kinds {
            Some(kinds) => serde_json::from_value(kinds.clone()).unwrap_or_default(),
            None => Vec::new(),
        };
        let (notification, severity, named) = match &owed.content {
            Some(content) => {
                let mut content: Digest =
                    serde_json::from_value(content.clone()).map_err(|error| {
                        AlarmError::Database {
                            operation: format!("read digest notification {}", owed.id),
                            reason: error.to_string(),
                        }
                    })?;
                if content.unfinished {
                    // Its routes can depend on it.
                    content.environment_id = owed.environment_id;
                }
                if open.len() == owed.alarm_ids.len() && !content.unfinished {
                    let severity = AlarmSeverity::of_rule(&owed.severity);
                    let notification = self
                        .digest_notification(alarm.project_id, severity, content)
                        .await;
                    (notification, owed.severity.clone(), None)
                } else {
                    let named = open.iter().map(|alarm| alarm.id).collect();
                    let notification = match open.as_slice() {
                        [only] => self.page_notification(only, None).await,
                        open => {
                            let severity = AlarmSeverity::of_rule(&owed.severity);
                            self.digest_notification(
                                alarm.project_id,
                                severity,
                                content.about(open),
                            )
                            .await
                        }
                    };
                    (notification, owed.severity.clone(), Some(named))
                }
            }
            None => {
                // Its severity may have been raised again since this was
                // stored, and is then announced only once.
                let detail = (kind == Kind::Raised)
                    .then(|| format!("Its severity was raised to {}.", alarm.severity));
                (
                    self.page_notification(alarm, detail.as_deref()).await,
                    alarm.severity.clone(),
                    None,
                )
            }
        };
        Ok(Decision::Send {
            notification: Box::new(notification),
            excluded,
            recipients: None,
            severity,
            named,
        })
    }

    /// A recovery names the alarms somebody was told of, and goes to who
    /// received their pages. One that happens again meanwhile is left out: an
    /// all-clear must not follow the page of the next outage.
    async fn decide_recovery(
        &self,
        owed: &alarm_notifications::Model,
        about: Vec<alarms::Model>,
    ) -> Result<Decision, AlarmError> {
        let superseded = owed.attempts > 1
            && alarm_notifications::Entity::find()
                .filter(alarm_notifications::Column::Id.gt(owed.id))
                .filter(alarm_notifications::Column::Status.eq(PENDING))
                .filter(alarm_notifications::Column::OrderKey.eq(&owed.order_key))
                .count(self.db.as_ref())
                .await?
                > 0;
        if superseded {
            return Ok(Decision::Drop("It failed again before this could be sent"));
        }
        let pages = AlarmPages::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT a.id AS alarm_id, \
                 COALESCE(bool_or(p.kind = 'fired'), FALSE) AS on_record, \
                 COALESCE(bool_or({told}), FALSE) AS told, \
                 jsonb_agg(p.destinations) FILTER (WHERE {told}) AS destinations, \
                 {orphaned} AS orphaned, \
                 EXISTS (SELECT 1 FROM alarms l WHERE l.id > a.id \
                     AND l.status IN ('firing', 'acknowledged') \
                     AND l.alarm_type = a.alarm_type AND l.title = a.title \
                     AND l.project_id IS NOT DISTINCT FROM a.project_id \
                     AND l.environment_id IS NOT DISTINCT FROM a.environment_id \
                     AND l.container_id IS NOT DISTINCT FROM a.container_id \
                     AND l.service_id IS NOT DISTINCT FROM a.service_id \
                     AND l.metadata->>'cron_monitor_id' \
                         IS NOT DISTINCT FROM a.metadata->>'cron_monitor_id') AS again \
                 FROM alarm_notifications o JOIN alarms a ON a.id = ANY(o.alarm_ids) \
                 LEFT JOIN alarm_notifications p \
                     ON p.alarm_ids @> ARRAY[a.id] AND p.kind <> 'resolved' \
                 WHERE o.id = $1 GROUP BY o.id, a.id",
                told = told("p", "a.id"),
                orphaned = orphaned("a", "o"),
            ),
            [owed.id.into()],
        ))
        .all(self.db.as_ref())
        .await?;
        if pages.iter().any(|page| page.orphaned) {
            return Ok(Decision::Drop(
                "The alarm's project or environment was deleted",
            ));
        }
        let heard_of = |page: &&AlarmPages| page.told || !page.on_record;
        if !pages.iter().any(|page| heard_of(&page)) {
            return Ok(Decision::Drop("Nobody was told that the alarm fired"));
        }
        let over: Vec<&AlarmPages> = pages
            .iter()
            .filter(heard_of)
            .filter(|page| !page.again)
            .collect();
        let alarms: Vec<&alarms::Model> = about
            .iter()
            .filter(|alarm| over.iter().any(|page| page.alarm_id == alarm.id))
            .collect();
        let [first, ..] = alarms.as_slice() else {
            return Ok(Decision::Drop(
                "It happened again before this could be sent",
            ));
        };
        // One with no page on record may have been announced to anybody.
        let to = if over.iter().all(|page| page.on_record) {
            recipients(serde_json::Value::Array(
                over.iter()
                    .filter_map(|page| page.destinations.as_ref()?.as_array())
                    .flatten()
                    .cloned()
                    .collect(),
            ))
        } else {
            None
        };
        let named = (alarms.len() < owed.alarm_ids.len())
            .then(|| alarms.iter().map(|alarm| alarm.id).collect());
        let excluded = match &owed.excluded_kinds {
            Some(kinds) => serde_json::from_value(kinds.clone()).unwrap_or_default(),
            None => match self.policy_audiences(&[*first]).await.into_iter().next() {
                Some(Some(RecoveryAudience::Nobody)) => {
                    return Ok(Decision::Drop(RECOVERY_KEPT_OFF))
                }
                Some(Some(RecoveryAudience::RoutedExcept(kinds))) => {
                    kinds.into_iter().map(str::to_string).collect()
                }
                Some(None) | None => Vec::new(),
            },
        };
        let notification = if alarms.len() > 1 {
            let mixed = owed
                .content
                .as_ref()
                .and_then(|content| content.get("mixed"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            self.recovery_of_several(first, &alarms, mixed).await
        } else {
            self.recovery_notification(first, &mut ScopeNames::default())
                .await
        };
        Ok(Decision::Send {
            notification: Box::new(notification),
            excluded,
            recipients: to,
            severity: owed.severity.clone(),
            named,
        })
    }

    /// Keep the table within its bounds.
    async fn maintain_outbox(&self) -> Result<(), AlarmError> {
        let given_up = self
            .in_batches(
                "UPDATE alarm_notifications SET status = 'failed', settled_at = now(), \
                 last_error = 'Too many notifications were waiting; the oldest were given up' \
                 WHERE id IN (SELECT id FROM alarm_notifications WHERE status = 'pending' \
                     AND id <= (SELECT id FROM alarm_notifications WHERE status = 'pending' \
                         ORDER BY id DESC OFFSET $1 LIMIT 1) \
                     AND (claimed_until IS NULL OR claimed_until <= now()) \
                     ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED)",
                MAX_WAITING,
            )
            .await?;
        if given_up > 0 {
            error!(
                given_up,
                "Gave up on the oldest alarm notifications: more than {MAX_WAITING} were waiting"
            );
        }
        // A recovery still to be sent is decided by the pages before it.
        self.in_batches(
            "DELETE FROM alarm_notifications WHERE id IN (SELECT n.id \
             FROM alarm_notifications n WHERE n.settled_at < now() - $1 * interval '1 day' \
             AND NOT EXISTS (SELECT 1 FROM alarms a WHERE a.id = ANY(n.alarm_ids) \
                 AND a.status <> 'resolved') \
             AND NOT EXISTS (SELECT 1 FROM alarm_notifications w \
                 WHERE w.status = 'pending' AND w.alarm_ids && n.alarm_ids) \
             ORDER BY n.settled_at LIMIT $2 FOR UPDATE SKIP LOCKED)",
            KEEP_SETTLED_DAYS,
        )
        .await?;
        Ok(())
    }

    /// Run `statement`, which touches at most `$2` rows, until it finds none
    /// left or ran [`MAINTENANCE_ROUNDS`] times; the next maintenance goes on.
    async fn in_batches(&self, statement: &str, limit: i64) -> Result<u64, AlarmError> {
        let mut touched = 0;
        for _ in 0..MAINTENANCE_ROUNDS {
            let batch = self
                .db
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    statement,
                    [limit.into(), MAINTENANCE_BATCH.into()],
                ))
                .await?
                .rows_affected();
            touched += batch;
            if batch < MAINTENANCE_BATCH.unsigned_abs() {
                break;
            }
        }
        Ok(touched)
    }
}

fn kind_of(stored: &str) -> Option<Kind> {
    [Kind::Fired, Kind::Raised, Kind::Resolved]
        .into_iter()
        .find(|kind| kind.as_str() == stored)
}

#[cfg(test)]
mod tests;
