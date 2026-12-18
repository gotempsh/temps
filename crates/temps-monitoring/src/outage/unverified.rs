// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Resolving what was opened by a check that said nothing about the
//! application.
//!
//! Temps used to count its own refusals (an IP rule's 403, a rate limit's 429)
//! and the checks it could not run as outages. Such a check is now unverified,
//! which opens nothing but, rightly, resolves nothing either, so what it once
//! opened would stay open for as long as Temps cannot see the application.
//!
//! Only that is resolved, and never as a recovery: the incident's opening
//! message and every failing check since must be of that class. One check that
//! failed any other way, or one this cannot read, leaves it open.

use super::open_outage::UNTOUCHED_AUTOMATIC_INCIDENT;
use super::*;
use crate::alarm_service::MonitorAlarmResolution;
use sea_orm::FromQueryResult;
use temps_core::environment_address::TEMPS_ANSWERED_PREFIX;
use temps_core::uptime_monitor_ip_access::is_monitor_ip_block_message;

/// How far back the failing checks of an incident are complete: `status_checks`
/// keeps 90 days. An older incident cannot be judged, so it stays open.
const HISTORY_DAYS: i64 = 85;

/// The distinct failing messages read of one monitor, the latest first. An
/// incident with more than these since it opened is not an outage of one kind.
const MAX_MESSAGES: usize = 200;

/// Messages of a check Temps could not run, as recorded when that counted as
/// a failure.
const NOT_RUN_PREFIXES: [&str; 8] = [
    "Failed to determine public URL: ",
    "Failed to configure health probe: ",
    "Managed HTTPS health URL has no configured local TLS proxy listener",
    "Failed to configure local proxy probe: ",
    "Local proxy requires HTTPS, but no local TLS listener is configured",
    "Failed to configure local HTTPS proxy probe: ",
    "Legacy local proxy redirect could not be verified through HTTPS: ",
    "Local proxy returned a redirect without probe capability metadata",
];

/// The status Temps is answering in the application's place, from the reason
/// of an unverified check. `None` when the check could not be run at all.
fn refused_status(reason: &str) -> Option<u16> {
    if is_monitor_ip_block_message(reason) {
        return Some(403);
    }
    leading_code(reason.strip_prefix(TEMPS_ANSWERED_PREFIX)?).map(|(code, _)| code)
}

/// A status code at the start of `text`, and what follows it.
fn leading_code(text: &str) -> Option<(u16, &str)> {
    let (digits, rest) = text.split_at_checked(3)?;
    if rest.starts_with(|next: char| next.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, rest))
}

/// Whether the message of a failing check says only that Temps refused or
/// could not run it. `refused` is the status Temps is answering now.
///
/// Checks used to record a bare `HTTP 403 Forbidden (after 1 attempts)`
/// whoever answered, so one counts only when Temps answers that same status
/// now. Never a 404, which an address that serves nothing answers too.
fn says_nothing_of_the_application(message: &str, refused: Option<u16>) -> bool {
    if NOT_RUN_PREFIXES
        .iter()
        .any(|prefix| message.starts_with(prefix))
        || is_monitor_ip_block_message(message)
    {
        return true;
    }
    let Some((code, rest)) = message.strip_prefix("HTTP ").and_then(leading_code) else {
        return false;
    };
    let old_format = rest
        .split_once(" (after ")
        .is_some_and(|(phrase, _)| !phrase.contains(':') && !phrase.starts_with(" from "))
        && rest.starts_with(' ');
    old_format && (400..500).contains(&code) && code != 404 && refused == Some(code)
}

/// What was open for a monitor, and the status Temps was answering, when its
/// open incidents and alarms were last judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Reviewed {
    refused: Option<u16>,
    newest_incident: Option<i32>,
    newest_alarm: Option<i32>,
}

/// Something left open for a monitor: when it began, and what it says failed.
#[derive(Debug, FromQueryResult)]
struct Opened {
    id: i32,
    started_at: DateTime<Utc>,
    message: Option<String>,
}

impl Opened {
    /// Whether every check since is still stored.
    fn has_a_history(&self) -> bool {
        self.started_at >= Utc::now() - Duration::days(HISTORY_DAYS)
    }

    /// The check is recorded just before what it opens.
    fn history_start(&self) -> DateTime<Utc> {
        self.started_at - Duration::minutes(1)
    }
}

/// One message of failing checks, and when the last of them was.
#[derive(Debug, FromQueryResult)]
struct Failure {
    error_message: Option<String>,
    last_at: DateTime<Utc>,
}

/// Whether `failures`, the latest [`MAX_MESSAGES`] there are, hold every one
/// since `start`: what was left out was last seen no later than the last read.
fn reach_back_to(failures: &[Failure], start: DateTime<Utc>) -> bool {
    failures.len() < MAX_MESSAGES || failures.last().is_some_and(|oldest| oldest.last_at < start)
}

/// Whether what opened `opened`, and every failing check since, said nothing
/// about the application. `failures` are the latest, the last seen first.
fn was_never_shown_down(opened: &Opened, failures: &[Failure], refused: Option<u16>) -> bool {
    let says_nothing = |message: &Option<String>| {
        message
            .as_deref()
            .is_some_and(|message| says_nothing_of_the_application(message, refused))
    };
    if !opened.has_a_history()
        || !says_nothing(&opened.message)
        || !reach_back_to(failures, opened.history_start())
    {
        return false;
    }
    let mut since = failures
        .iter()
        .filter(|failure| failure.last_at >= opened.history_start())
        .peekable();
    since.peek().is_some() && since.all(|failure| says_nothing(&failure.error_message))
}

impl OutageDetectionService {
    /// Resolve what is open for `monitor_id` only because earlier checks that
    /// said nothing about its application counted as failures. `reason` is why
    /// the current one is unverified.
    ///
    /// Returns whether anything was resolved. Idempotent: three small queries
    /// when nothing is open, and what stays open has its history read once per
    /// status Temps answers.
    pub(super) async fn resolve_never_shown_down(
        &self,
        monitor_id: i32,
        reason: &str,
    ) -> Result<bool, OutageError> {
        let Some(monitor) = status_monitors::Entity::find_by_id(monitor_id)
            .one(self.db.as_ref())
            .await?
        else {
            return Ok(false);
        };
        let incidents = self.open_incidents(&monitor).await?;
        let alarms = self.open_alarms(&monitor).await?;
        if incidents.is_empty() && alarms.is_empty() {
            return Ok(false);
        }
        if self.is_deployment_paused(monitor.environment_id).await
            || self.is_in_maintenance(monitor_id, Utc::now()).await
        {
            return Ok(false);
        }

        let refused = refused_status(reason);
        // What an earlier check with the same reason left open stays open:
        // a failure that showed the application down is not unseen later.
        let reviewed = Reviewed {
            refused,
            newest_incident: incidents.last().map(|incident| incident.id),
            newest_alarm: alarms.last().map(|alarm| alarm.id),
        };
        if self.reviewed_unverified.read().await.get(&monitor_id) == Some(&reviewed) {
            return Ok(false);
        }
        let failures = self
            .failures_since_the_oldest(monitor_id, incidents.iter().chain(&alarms))
            .await?;
        let never_shown_down = |opened: Vec<Opened>| -> Vec<i32> {
            opened
                .iter()
                .filter(|opened| was_never_shown_down(opened, &failures, refused))
                .map(|opened| opened.id)
                .collect()
        };
        let incidents = never_shown_down(incidents);
        let alarms = never_shown_down(alarms);

        let detail = format!(
            "Resolved: Temps could not verify this application; it was not shown to be down. \
             {reason}"
        );
        // Alarms first: if they cannot be resolved, nothing else has changed
        // and the next check tries all of it again.
        let alarms = self
            .alarm_service
            .resolve_monitor_outage_alarms(
                monitor.project_id,
                monitor_id,
                Some(&alarms),
                MonitorAlarmResolution::CouldNotVerify,
                &detail,
            )
            .await
            .map_err(|error| OutageError::Alarms {
                monitor_id,
                reason: error.to_string(),
            })?;
        let mut resolved = 0;
        for incident_id in &incidents {
            resolved += self
                .resolve_unverified_incident(&monitor, *incident_id, &detail)
                .await?;
        }
        self.reviewed_unverified
            .write()
            .await
            .insert(monitor_id, reviewed);
        if resolved == 0 && alarms.is_empty() {
            return Ok(false);
        }
        self.clear_monitor_state(monitor_id).await;
        info!(
            monitor_id,
            incidents = resolved,
            alarms = alarms.len(),
            "Resolved what was open for an application that was never shown to be down"
        );
        self.send_unverified_notification(&monitor, &detail).await?;
        Ok(true)
    }

    async fn open_incidents(
        &self,
        monitor: &status_monitors::Model,
    ) -> Result<Vec<Opened>, OutageError> {
        Ok(Opened::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT i.id, i.started_at, i.description AS message FROM status_incidents i \
                 WHERE {UNTOUCHED_AUTOMATIC_INCIDENT} ORDER BY i.id LIMIT 100"
            ),
            [monitor.project_id.into(), monitor.id.into()],
        ))
        .all(self.db.as_ref())
        .await?)
    }

    /// The message of an outage alarm is the status change, then the check's.
    async fn open_alarms(
        &self,
        monitor: &status_monitors::Model,
    ) -> Result<Vec<Opened>, OutageError> {
        let alarms = Opened::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, fired_at AS started_at, message FROM alarms \
             WHERE project_id = $1 AND status IN ('firing', 'acknowledged') \
               AND alarm_type = 'outage' AND metadata->>'monitor_id' = $2 \
             ORDER BY id LIMIT 100",
            [monitor.project_id.into(), monitor.id.to_string().into()],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(alarms
            .into_iter()
            .map(|alarm| Opened {
                message: alarm
                    .message
                    .as_deref()
                    .and_then(|message| message.split_once("\n\n"))
                    .map(|(_, check)| check.to_string()),
                ..alarm
            })
            .collect())
    }

    /// The messages of the failing checks since the oldest of `opened` that
    /// can be judged, the last seen first, in one query however many are open.
    async fn failures_since_the_oldest(
        &self,
        monitor_id: i32,
        opened: impl Iterator<Item = &Opened>,
    ) -> Result<Vec<Failure>, OutageError> {
        let Some(oldest) = opened
            .filter(|opened| opened.has_a_history())
            .map(Opened::history_start)
            .min()
        else {
            return Ok(Vec::new());
        };
        Ok(Failure::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT error_message, MAX(checked_at) AS last_at FROM status_checks \
                 WHERE monitor_id = $1 AND checked_at >= $2 \
                   AND status NOT IN ('operational', 'unknown', 'no_address') \
                 GROUP BY error_message ORDER BY last_at DESC LIMIT {MAX_MESSAGES}"
            ),
            [monitor_id.into(), oldest.into()],
        ))
        .all(self.db.as_ref())
        .await?)
    }

    /// Resolve one incident, if it is still untouched, and say why in its
    /// timeline. The update is private and Temps' own, so a status page shows
    /// the incident as resolved and nothing of the reason.
    async fn resolve_unverified_incident(
        &self,
        monitor: &status_monitors::Model,
        incident_id: i32,
        detail: &str,
    ) -> Result<u64, OutageError> {
        let inserted = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "WITH resolved AS ( \
                         UPDATE status_incidents i \
                         SET status = 'resolved', resolved_at = NOW(), updated_at = NOW() \
                         WHERE i.id = $3 AND {UNTOUCHED_AUTOMATIC_INCIDENT} \
                         RETURNING i.id) \
                     INSERT INTO status_incident_updates \
                         (incident_id, status, message, is_public, is_system, created_at) \
                     SELECT id, 'resolved', $4, FALSE, TRUE, NOW() FROM resolved"
                ),
                [
                    monitor.project_id.into(),
                    monitor.id.into(),
                    incident_id.into(),
                    detail.into(),
                ],
            ))
            .await?;
        Ok(inserted.rows_affected())
    }

    /// The one message of it, and not a recovery: nothing showed the
    /// application up.
    async fn send_unverified_notification(
        &self,
        monitor: &status_monitors::Model,
        detail: &str,
    ) -> Result<(), OutageError> {
        let project_slug = self.project_slug(monitor.project_id).await;
        self.notification_service
            .send_notification(NotificationData {
                id: uuid::Uuid::new_v4().to_string(),
                title: format!("{}: not verified, incident resolved", monitor.name),
                message: format!("Monitor '{}'. {detail}", monitor.name),
                notification_type: NotificationType::Info,
                priority: NotificationPriority::Normal,
                severity: None,
                timestamp: Utc::now(),
                metadata: [
                    ("monitor_id".to_string(), monitor.id.to_string()),
                    ("monitor_name".to_string(), monitor.name.clone()),
                    ("project_id".to_string(), monitor.project_id.to_string()),
                    ("project_slug".to_string(), project_slug),
                    ("status".to_string(), "unverified".to_string()),
                ]
                .into_iter()
                .collect(),
                bypass_throttling: false,
                project_id: Some(monitor.project_id),
                environment_id: monitor.environment_id,
                source: Some(NotificationSource::Uptime),
                extra_sources: Vec::new(),
            })
            .await
            .map_err(|e| OutageError::Notification {
                monitor_id: monitor.id,
                kind: "unverified resolution",
                reason: e.to_string(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_temps_answers_is_read_from_the_reason() {
        for (reason, expected) in [
            (
                "Temps answered HTTP 429 itself, so the application was not checked: a rate limit \
                 refused the check",
                Some(429),
            ),
            (
                "Blocked by this environment's IP access list: the saved list cannot be read",
                Some(403),
            ),
            ("Failed to configure health probe: bad URL", None),
            ("Temps answered HTTP 4", None),
            ("Temps answered HTTP ééé", None),
        ] {
            assert_eq!(refused_status(reason), expected, "{reason}");
        }
    }

    #[test]
    fn a_full_read_reaches_back_only_past_its_last_message() {
        let now = Utc::now();
        let mut failures: Vec<Failure> = (0..MAX_MESSAGES as i64)
            .map(|minutes| Failure {
                error_message: None,
                last_at: now - Duration::minutes(minutes),
            })
            .collect();
        let oldest = now - Duration::minutes(MAX_MESSAGES as i64 - 1);
        assert!(reach_back_to(&failures, oldest + Duration::seconds(1)));
        assert!(!reach_back_to(&failures, oldest));
        assert!(!reach_back_to(&failures, oldest - Duration::days(1)));
        failures.pop();
        assert!(reach_back_to(&failures, oldest - Duration::days(1)));
        assert!(reach_back_to(&[], now));
    }

    #[test]
    fn only_a_refusal_or_a_check_that_did_not_run_says_nothing() {
        let refused = Some(403);
        for message in NOT_RUN_PREFIXES {
            assert!(says_nothing_of_the_application(message, None), "{message}");
        }
        for (message, expected) in [
            ("HTTP 403 Forbidden (after 1 attempts)", true),
            ("HTTP 403 <unknown status code> (after 1 attempts)", true),
            ("HTTP 401 Unauthorized (after 1 attempts)", false),
            ("HTTP 4030 (after 1 attempts)", false),
            ("HTTP 403", false),
            // What the current version records of the application itself.
            ("HTTP 403, expected 200", false),
            ("HTTP 403, expected 200 (after 4 attempts)", false),
            ("HTTP 403 from Temps: reason (after 1 attempts)", false),
            ("HTTP 503 Service Unavailable (after 4 attempts)", false),
            ("Health check timeout after 4 attempts", false),
            ("Connection failed: refused (after 1 attempts)", false),
            ("DNS resolution failed: no such host", false),
            ("", false),
        ] {
            assert_eq!(
                says_nothing_of_the_application(message, refused),
                expected,
                "{message}"
            );
        }
        assert!(!says_nothing_of_the_application(
            "HTTP 404 Not Found (after 1 attempts)",
            Some(404)
        ));
        assert!(!says_nothing_of_the_application(
            "HTTP 503 Service Unavailable (after 1 attempts)",
            Some(503)
        ));
        assert!(!says_nothing_of_the_application(
            "HTTP 403 Forbidden (after 1 attempts)",
            None
        ));
    }
}
