// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One page of a person's timeline across signals (ADR-126 D3).
//!
//! Each source is one statement reading at most `limit + 1` rows past the
//! cursor, newest first; the sources are merged in memory. A page therefore
//! costs a fixed number of bounded, indexed queries whatever the person's
//! history. Ties at the same instant are ordered by the kind's rank and the
//! row id, which is also what the cursor records.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics_funnels::goals::{AnalyticsGoal, CONVERSION_TRAFFIC};

use super::service::{device_label, goal_lateral};
use super::types::*;
use crate::common::cursor::Position;
use crate::common::{statement, Binds, TimeWindow};
use crate::error::InsightsError;

const MAX_PROPERTIES: usize = 20;
const MAX_PROPERTY_LEN: usize = 200;

pub struct TimelineSources<'a> {
    pub db: &'a DatabaseConnection,
    pub project_id: i32,
    pub visitor_ids: Vec<i32>,
    /// Lower-cased `email` traits of the person.
    pub emails: Vec<String>,
    pub customer_refs: Vec<String>,
    /// Whether payment rows may be read ([`TimelineReader`]).
    pub reader: TimelineReader,
    pub access: TimelineAccess,
    pub goals: &'a [AnalyticsGoal],
    pub window: TimeWindow,
    pub cursor: Option<&'a Position>,
    pub limit: u64,
}

pub struct TimelinePage {
    pub items: Vec<TimelineItem>,
    pub next_cursor: Option<String>,
    pub unavailable: Vec<UnavailableSource>,
}

/// `AND (at, rank, id) < cursor`, with the cursor bound in `binds`.
fn after(binds: &mut Binds, cursor: Option<&Position>, at: &str, rank: &str, id: &str) -> String {
    match cursor {
        None => String::new(),
        Some(c) => {
            let c_at = binds.push(c.at);
            let c_rank = binds.push(i32::from(c.rank));
            let c_id = binds.push(c.id);
            format!(
                " AND {at} <= {c_at} AND ({at}, ({rank})::int, ({id})::bigint) < ({c_at}, {c_rank}::int, {c_id}::bigint)"
            )
        }
    }
}

fn properties(props: Option<&serde_json::Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(serde_json::Value::Object(map)) = props else {
        return out;
    };
    for (key, value) in map.iter().take(MAX_PROPERTIES) {
        let text = match value {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Null => continue,
            other => other.to_string(),
        };
        out.insert(key.clone(), text.chars().take(MAX_PROPERTY_LEN).collect());
    }
    out
}

fn text_prop(props: Option<&serde_json::Value>, key: &str) -> Option<String> {
    props?.get(key)?.as_str().map(str::to_string)
}

#[derive(Debug, FromQueryResult)]
struct EventRow {
    id: i64,
    rank: i32,
    timestamp: DateTime<Utc>,
    visitor_id: Option<i32>,
    session_id: Option<String>,
    event_name: String,
    pathname: String,
    page_title: Option<String>,
    is_entry: bool,
    referrer_hostname: Option<String>,
    channel: Option<String>,
    utm_campaign: Option<String>,
    browser: Option<String>,
    operating_system: Option<String>,
    device_type: Option<String>,
    props: Option<serde_json::Value>,
}

#[derive(Debug, FromQueryResult)]
struct ConversionRow {
    item_id: i64,
    event_id: i64,
    goal_id: i32,
    timestamp: DateTime<Utc>,
    visitor_id: Option<i32>,
}

#[derive(Debug, FromQueryResult)]
struct ErrorRow {
    id: i64,
    error_group_id: i32,
    timestamp: DateTime<Utc>,
    visitor_id: Option<i32>,
    exception_type: String,
    exception_value: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct ReplayRow {
    id: i32,
    session_replay_id: String,
    visitor_id: i32,
    created_at: DateTime<Utc>,
    duration: Option<i32>,
    url: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct EmailRow {
    item_id: i64,
    rank: i32,
    at: DateTime<Utc>,
    email_id: String,
    subject: String,
    status: String,
    link_url: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct RevenueRow {
    id: i64,
    occurred_at: DateTime<Utc>,
    event_type: String,
    provider: String,
    amount_minor: Option<i64>,
    mrr_minor: Option<i64>,
    currency: Option<String>,
}

/// `TimelineKind` for an event row's rank.
fn event_kind(rank: i32) -> TimelineKind {
    match rank {
        0 => TimelineKind::PageView,
        3 => TimelineKind::SurveyResponse,
        4 => TimelineKind::FlagEvaluation,
        _ => TimelineKind::CustomEvent,
    }
}

/// SQL rank of an `events e` row, matching [`TimelineKind::rank`].
const EVENT_RANK: &str = "CASE WHEN e.event_type = 'page_view' THEN 0 \
     WHEN COALESCE(e.event_name, e.event_type) = 'survey_sent' THEN 3 \
     WHEN COALESCE(e.event_name, e.event_type) = 'flag_exposure' THEN 4 ELSE 1 END";

/// Recipient condition on `emails m` for the person's lower-cased addresses
/// among its To, CC and BCC recipients, accepting both `a@b.c` and
/// `Name <a@b.c>`, as person deletion matches them.
fn recipient_condition(binds: &mut Binds, emails: &[String]) -> String {
    let list = binds.push(emails.to_vec());
    let everyone = super::deletion::all_recipients();
    format!("EXISTS (SELECT 1 FROM {everyone} x WHERE x.r = ANY({list}::text[]))")
}

type Entries = Vec<(Position, TimelineItem)>;

pub async fn read_page(s: &TimelineSources<'_>) -> Result<TimelinePage, InsightsError> {
    let fetch = (s.limit + 1) as i64;
    let mut entries: Entries = Vec::new();
    let mut unavailable = Vec::new();
    read_events(s, fetch, &mut entries).await?;
    read_conversions(s, fetch, &mut entries, &mut unavailable).await?;
    if s.access.errors {
        read_errors(s, fetch, &mut entries).await?;
    } else {
        unavailable.push(UnavailableSource {
            kind: TimelineKind::Error,
            reason: "Reading errors requires the error_tracking:read permission".into(),
        });
    }
    read_replays(s, fetch, &mut entries).await?;
    if s.access.emails {
        read_emails(s, fetch, &mut entries, &mut unavailable).await?;
    } else {
        for kind in [
            TimelineKind::EmailSent,
            TimelineKind::EmailOpened,
            TimelineKind::EmailClicked,
        ] {
            unavailable.push(UnavailableSource {
                kind,
                reason: "Reading emails requires the emails:read permission".into(),
            });
        }
    }
    read_revenue(s, fetch, &mut entries, &mut unavailable).await?;
    Ok(merge(entries, s.limit, unavailable))
}

/// Page views, custom events, survey answers and flag evaluations.
async fn read_events(
    s: &TimelineSources<'_>,
    fetch: i64,
    entries: &mut Entries,
) -> Result<(), InsightsError> {
    let project_id = s.project_id;
    let mut b = Binds::default();
    let sql = format!(
            "SELECT e.id, ({EVENT_RANK}) AS rank, e.timestamp, e.visitor_id, e.session_id, \
                    COALESCE(e.event_name, e.event_type) AS event_name, e.pathname, e.page_title, \
                    e.is_entry, e.referrer_hostname, e.channel, e.utm_campaign, e.browser, \
                    e.operating_system, e.device_type, COALESCE(e.props, e.event_data::jsonb) AS props \
             FROM events e \
             WHERE e.project_id = {p} AND e.visitor_id = ANY({ids}::int4[]) \
               AND e.timestamp >= {start} AND e.timestamp < {end} \
               AND COALESCE(e.event_name, e.event_type) NOT IN ('page_leave', 'heartbeat'){after} \
             ORDER BY e.timestamp DESC, rank DESC, e.id DESC LIMIT {fetch}",
            p = b.push(project_id),
            ids = b.push(s.visitor_ids.clone()),
            start = b.push(s.window.start),
            end = b.push(s.window.end),
            after = after(&mut b, s.cursor, "e.timestamp", EVENT_RANK, "e.id"),
        );
    let rows = EventRow::find_by_statement(statement(sql, b))
        .all(s.db)
        .await
        .map_err(InsightsError::db(project_id, "read the person's events"))?;
    for row in rows {
        let kind = event_kind(row.rank);
        let device = row.visitor_id.map(|visitor_id| DeviceLabel {
            visitor_id,
            label: device_label(
                row.browser.as_deref(),
                row.operating_system.as_deref(),
                row.device_type.as_deref(),
            ),
        });
        let detail = match kind {
            TimelineKind::PageView => TimelineDetail::PageView {
                session_id: row.session_id.clone(),
                path: row.pathname.clone(),
                title: row.page_title.clone(),
                starts_session: row.is_entry,
                referrer_hostname: row.referrer_hostname.clone(),
                channel: row.channel.clone(),
                utm_campaign: row.utm_campaign.clone(),
            },
            TimelineKind::SurveyResponse => TimelineDetail::SurveyResponse {
                survey_id: text_prop(row.props.as_ref(), "survey_id"),
                event_id: row.id,
            },
            TimelineKind::FlagEvaluation => TimelineDetail::FlagEvaluation {
                flag_key: text_prop(row.props.as_ref(), "flag_key"),
                variant: text_prop(row.props.as_ref(), "variant"),
            },
            _ => TimelineDetail::CustomEvent {
                session_id: row.session_id.clone(),
                event_name: row.event_name.clone(),
                properties: properties(row.props.as_ref()),
            },
        };
        entries.push((
            Position {
                at: row.timestamp,
                rank: kind.rank(),
                id: row.id,
            },
            TimelineItem {
                kind,
                at: row.timestamp,
                device,
                detail,
                api_path: None,
            },
        ));
    }
    Ok(())
}

/// Conversions: events that match a goal, one entry per goal matched.
async fn read_conversions(
    s: &TimelineSources<'_>,
    fetch: i64,
    entries: &mut Entries,
    unavailable: &mut Vec<UnavailableSource>,
) -> Result<(), InsightsError> {
    let project_id = s.project_id;
    let mut b = Binds::default();
    let p = b.push(project_id);
    let ids = b.push(s.visitor_ids.clone());
    let start = b.push(s.window.start);
    let end = b.push(s.window.end);
    let rank = TimelineKind::Conversion.rank();
    if let Some(lateral) = goal_lateral(s.goals, &mut b) {
        let item_id = "(e.id * 64 + g.ordinal)";
        let after = after(&mut b, s.cursor, "e.timestamp", &rank.to_string(), item_id);
        let sql = format!(
                "SELECT {item_id} AS item_id, e.id AS event_id, g.goal_id, e.timestamp, e.visitor_id \
                 FROM events e CROSS JOIN LATERAL ({lateral}) g \
                 WHERE e.project_id = {p} AND e.visitor_id = ANY({ids}::int4[]) \
                   AND e.timestamp >= {start} AND e.timestamp < {end} AND {CONVERSION_TRAFFIC}{after} \
                 ORDER BY e.timestamp DESC, item_id DESC LIMIT {fetch}"
            );
        let rows = ConversionRow::find_by_statement(statement(sql, b))
            .all(s.db)
            .await
            .map_err(InsightsError::db(
                project_id,
                "read the person's conversions",
            ))?;
        for row in rows {
            let name = s
                .goals
                .iter()
                .find(|g| g.id == row.goal_id)
                .map(|g| g.name.clone())
                .unwrap_or_default();
            entries.push((
                Position {
                    at: row.timestamp,
                    rank,
                    id: row.item_id,
                },
                TimelineItem {
                    kind: TimelineKind::Conversion,
                    at: row.timestamp,
                    device: row.visitor_id.map(unlabeled),
                    detail: TimelineDetail::Conversion {
                        goal_id: row.goal_id,
                        goal_name: name,
                        event_id: row.event_id,
                    },
                    api_path: Some(format!(
                        "/projects/{project_id}/analytics/goals/{}",
                        row.goal_id
                    )),
                },
            ));
        }
    } else {
        unavailable.push(UnavailableSource {
                kind: TimelineKind::Conversion,
                reason: "The project defines no conversion goals; create one with POST /projects/{project_id}/analytics/goals".into(),
            });
    }
    Ok(())
}

/// Error events the person's visitors hit.
async fn read_errors(
    s: &TimelineSources<'_>,
    fetch: i64,
    entries: &mut Entries,
) -> Result<(), InsightsError> {
    let project_id = s.project_id;
    let mut b = Binds::default();
    let rank = TimelineKind::Error.rank();
    let sql = format!(
            "SELECT e.id, e.error_group_id, e.timestamp, e.visitor_id, e.exception_type, e.exception_value \
             FROM error_events e \
             WHERE e.project_id = {p} AND e.visitor_id = ANY({ids}::int4[]) \
               AND e.timestamp >= {start} AND e.timestamp < {end}{after} \
             ORDER BY e.timestamp DESC, e.id DESC LIMIT {fetch}",
            p = b.push(project_id),
            ids = b.push(s.visitor_ids.clone()),
            start = b.push(s.window.start),
            end = b.push(s.window.end),
            after = after(&mut b, s.cursor, "e.timestamp", &rank.to_string(), "e.id"),
        );
    let rows = ErrorRow::find_by_statement(statement(sql, b))
        .all(s.db)
        .await
        .map_err(InsightsError::db(
            project_id,
            "read the person's error events",
        ))?;
    for row in rows {
        entries.push((
            Position {
                at: row.timestamp,
                rank,
                id: row.id,
            },
            TimelineItem {
                kind: TimelineKind::Error,
                at: row.timestamp,
                device: row.visitor_id.map(unlabeled),
                detail: TimelineDetail::Error {
                    error_group_id: row.error_group_id,
                    error_event_id: row.id,
                    exception_type: row.exception_type,
                    message: row.exception_value.map(|m| m.chars().take(500).collect()),
                },
                api_path: Some(format!(
                    "/projects/{project_id}/error-groups/{}",
                    row.error_group_id
                )),
            },
        ));
    }
    Ok(())
}

/// Replay recordings.
async fn read_replays(
    s: &TimelineSources<'_>,
    fetch: i64,
    entries: &mut Entries,
) -> Result<(), InsightsError> {
    let project_id = s.project_id;
    let mut b = Binds::default();
    let rank = TimelineKind::Replay.rank();
    let sql = format!(
        "SELECT r.id, r.session_replay_id, r.visitor_id, r.created_at, r.duration, r.url \
             FROM session_replay_sessions r \
             WHERE r.project_id = {p} AND r.visitor_id = ANY({ids}::int4[]) \
               AND r.created_at >= {start} AND r.created_at < {end}{after} \
             ORDER BY r.created_at DESC, r.id DESC LIMIT {fetch}",
        p = b.push(project_id),
        ids = b.push(s.visitor_ids.clone()),
        start = b.push(s.window.start),
        end = b.push(s.window.end),
        after = after(&mut b, s.cursor, "r.created_at", &rank.to_string(), "r.id"),
    );
    let rows = ReplayRow::find_by_statement(statement(sql, b))
        .all(s.db)
        .await
        .map_err(InsightsError::db(project_id, "read the person's replays"))?;
    for row in rows {
        entries.push((
            Position {
                at: row.created_at,
                rank,
                id: i64::from(row.id),
            },
            TimelineItem {
                kind: TimelineKind::Replay,
                at: row.created_at,
                device: Some(unlabeled(row.visitor_id)),
                detail: TimelineDetail::Replay {
                    id: row.id,
                    replay_id: row.session_replay_id,
                    duration_ms: row.duration,
                    url: row.url,
                },
                api_path: Some(format!(
                    "/visitors/{}/session-replays/{}",
                    row.visitor_id, row.id
                )),
            },
        ));
    }
    Ok(())
}

/// Emails sent to the person, and their own opens and clicks.
async fn read_emails(
    s: &TimelineSources<'_>,
    fetch: i64,
    entries: &mut Entries,
    unavailable: &mut Vec<UnavailableSource>,
) -> Result<(), InsightsError> {
    let project_id = s.project_id;
    if s.emails.is_empty() {
        for kind in [
            TimelineKind::EmailSent,
            TimelineKind::EmailOpened,
            TimelineKind::EmailClicked,
        ] {
            unavailable.push(UnavailableSource {
                kind,
                reason: "The person has no `email` trait; set it with identify to link emails"
                    .into(),
            });
        }
    } else {
        let mut b = Binds::default();
        let rank = TimelineKind::EmailSent.rank();
        let p = b.push(project_id);
        let start = b.push(s.window.start);
        let end = b.push(s.window.end);
        let recipients = recipient_condition(&mut b, &s.emails);
        let item_id = "hashtextextended(m.id::text, 0)";
        let after_sent = after(&mut b, s.cursor, "m.created_at", &rank.to_string(), item_id);
        let sent_sql = format!(
            "SELECT {item_id} AS item_id, {rank}::int AS rank, m.created_at AS at, m.id::text AS email_id, \
                    m.subject, m.status, NULL::text AS link_url \
             FROM emails m \
             WHERE m.project_id = {p} AND m.created_at >= {start} AND m.created_at < {end} \
               AND {recipients}{after_sent} \
             ORDER BY m.created_at DESC, item_id DESC LIMIT {fetch}"
        );
        let mut rows = EmailRow::find_by_statement(statement(sent_sql, b))
            .all(s.db)
            .await
            .map_err(InsightsError::db(
                project_id,
                "read emails sent to the person",
            ))?;

        let mut b = Binds::default();
        let ev_rank = format!(
            "CASE WHEN ev.event_type = 'opened' THEN {} ELSE {} END",
            TimelineKind::EmailOpened.rank(),
            TimelineKind::EmailClicked.rank()
        );
        let p = b.push(project_id);
        let start = b.push(s.window.start);
        let end = b.push(s.window.end);
        let recipients = recipient_condition(&mut b, &s.emails);
        // An open or click is the person's when its recipient is one of
        // their addresses. One without a recipient (a tracking pixel) is
        // theirs only when every recipient of the email is them: on a
        // shared email it could be anyone's, so it is left out, as person
        // deletion leaves it.
        let list = b.push(s.emails.to_vec());
        let recipient = super::deletion::NORMALIZED_ADDRESS.replace("a.addr", "ev.recipient");
        let everyone = super::deletion::all_recipients();
        let theirs = format!(
            "({recipient} = ANY({list}::text[]) \
              OR (ev.recipient IS NULL \
                  AND NOT EXISTS (SELECT 1 FROM {everyone} x WHERE x.r <> ALL({list}::text[]))))"
        );
        let after_events = after(&mut b, s.cursor, "ev.created_at", &ev_rank, "ev.id");
        let events_sql = format!(
            "SELECT ev.id AS item_id, ({ev_rank}) AS rank, ev.created_at AS at, m.id::text AS email_id, \
                    m.subject, m.status, ev.link_url \
             FROM email_events ev JOIN emails m ON m.id = ev.email_id \
             WHERE m.project_id = {p} AND ev.event_type IN ('opened', 'clicked') \
               AND ev.created_at >= {start} AND ev.created_at < {end} AND {recipients} \
               AND {theirs}{after_events} \
             ORDER BY ev.created_at DESC, rank DESC, ev.id DESC LIMIT {fetch}"
        );
        rows.extend(
            EmailRow::find_by_statement(statement(events_sql, b))
                .all(s.db)
                .await
                .map_err(InsightsError::db(
                    project_id,
                    "read the person's email opens and clicks",
                ))?,
        );
        for row in rows {
            let kind = match row.rank {
                8 => TimelineKind::EmailOpened,
                9 => TimelineKind::EmailClicked,
                _ => TimelineKind::EmailSent,
            };
            let api_path = Some(format!("/emails/{}", row.email_id));
            entries.push((
                Position {
                    at: row.at,
                    rank: kind.rank(),
                    id: row.item_id,
                },
                TimelineItem {
                    kind,
                    at: row.at,
                    device: None,
                    detail: TimelineDetail::Email {
                        email_id: row.email_id,
                        subject: row.subject,
                        status: row.status,
                        link_url: row.link_url,
                    },
                    api_path,
                },
            ));
        }
    }
    Ok(())
}

/// Revenue events of the person's payment-provider customer.
async fn read_revenue(
    s: &TimelineSources<'_>,
    fetch: i64,
    entries: &mut Entries,
    unavailable: &mut Vec<UnavailableSource>,
) -> Result<(), InsightsError> {
    let project_id = s.project_id;
    if s.reader == TimelineReader::Assistant {
        unavailable.push(UnavailableSource {
            kind: TimelineKind::Revenue,
            reason: "Payments are left out of assistant calls: the revenue tools an assistant can use show totals only, never one customer's payments. A direct API call with analytics:read lists them".into(),
        });
    } else if s.customer_refs.is_empty() {
        unavailable.push(UnavailableSource {
            kind: TimelineKind::Revenue,
            reason: "The person has no `customer_ref` trait; set it to the payment provider's customer id with identify to link revenue".into(),
        });
    } else {
        let mut b = Binds::default();
        let rank = TimelineKind::Revenue.rank();
        let sql = format!(
            "SELECT r.id, r.occurred_at, r.event_type, r.provider, r.amount_minor, r.mrr_minor, r.currency \
             FROM revenue_events r \
             WHERE r.project_id = {p} AND r.customer_ref = ANY({refs}::text[]) \
               AND r.occurred_at >= {start} AND r.occurred_at < {end}{after} \
             ORDER BY r.occurred_at DESC, r.id DESC LIMIT {fetch}",
            p = b.push(project_id),
            refs = b.push(s.customer_refs.clone()),
            start = b.push(s.window.start),
            end = b.push(s.window.end),
            after = after(&mut b, s.cursor, "r.occurred_at", &rank.to_string(), "r.id"),
        );
        let rows = RevenueRow::find_by_statement(statement(sql, b))
            .all(s.db)
            .await
            .map_err(InsightsError::db(
                project_id,
                "read the person's revenue events",
            ))?;
        for row in rows {
            entries.push((
                Position {
                    at: row.occurred_at,
                    rank,
                    id: row.id,
                },
                TimelineItem {
                    kind: TimelineKind::Revenue,
                    at: row.occurred_at,
                    device: None,
                    detail: TimelineDetail::Revenue {
                        revenue_event_id: row.id,
                        event_type: row.event_type,
                        provider: row.provider,
                        amount_minor: row.amount_minor,
                        mrr_minor: row.mrr_minor,
                        currency: row.currency,
                    },
                    api_path: None,
                },
            ));
        }
    }
    Ok(())
}

/// A device reference whose label the caller fills in from the visitor.
fn unlabeled(visitor_id: i32) -> DeviceLabel {
    DeviceLabel {
        visitor_id,
        label: String::new(),
    }
}

/// Newest first; keep `limit`; a cursor when anything was left over.
pub fn merge(
    mut entries: Vec<(Position, TimelineItem)>,
    limit: u64,
    unavailable: Vec<UnavailableSource>,
) -> TimelinePage {
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    let has_more = entries.len() as u64 > limit;
    entries.truncate(limit as usize);
    let next_cursor = if has_more {
        entries.last().map(|(position, _)| position.encode())
    } else {
        None
    };
    TimelinePage {
        items: entries.into_iter().map(|(_, item)| item).collect(),
        next_cursor,
        unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(secs: i64, kind: TimelineKind, id: i64) -> (Position, TimelineItem) {
        let at = DateTime::<Utc>::from_timestamp(secs, 0).unwrap();
        (
            Position {
                at,
                rank: kind.rank(),
                id,
            },
            TimelineItem {
                kind,
                at,
                device: None,
                detail: TimelineDetail::FlagEvaluation {
                    flag_key: None,
                    variant: None,
                },
                api_path: None,
            },
        )
    }

    #[test]
    fn merging_orders_newest_first_and_breaks_ties_by_kind_then_id() {
        let page = merge(
            vec![
                entry(100, TimelineKind::PageView, 1),
                entry(300, TimelineKind::Error, 2),
                entry(200, TimelineKind::Revenue, 3),
                entry(200, TimelineKind::PageView, 4),
            ],
            10,
            vec![],
        );
        let order: Vec<_> = page
            .items
            .iter()
            .map(|i| (i.at.timestamp(), i.kind))
            .collect();
        assert_eq!(
            order,
            vec![
                (300, TimelineKind::Error),
                (200, TimelineKind::Revenue),
                (200, TimelineKind::PageView),
                (100, TimelineKind::PageView),
            ]
        );
        assert!(page.next_cursor.is_none(), "everything fit on the page");
    }

    #[test]
    fn a_full_page_returns_a_cursor_at_its_last_entry() {
        let page = merge(
            (0..5)
                .map(|i| entry(1_000 + i, TimelineKind::CustomEvent, i))
                .collect(),
            3,
            vec![],
        );
        assert_eq!(page.items.len(), 3);
        let cursor = Position::decode(1, page.next_cursor.as_deref().unwrap()).unwrap();
        assert_eq!(cursor.at.timestamp(), 1_002);
        // The next page is everything strictly older than the cursor.
        assert!(entry(1_001, TimelineKind::CustomEvent, 1).0 < cursor);
        assert!(entry(1_003, TimelineKind::CustomEvent, 3).0 > cursor);
    }

    #[test]
    fn the_cursor_condition_binds_its_values() {
        let mut b = Binds::default();
        b.push(1);
        let c = Position {
            at: Utc::now(),
            rank: 2,
            id: 9,
        };
        let sql = after(&mut b, Some(&c), "e.timestamp", "2", "e.id");
        assert!(sql.contains("e.timestamp <= $2"), "{sql}");
        assert!(sql.contains("($2, $3::int, $4::bigint)"), "{sql}");
        assert_eq!(b.values.len(), 4);
        assert_eq!(after(&mut Binds::default(), None, "t", "0", "i"), "");
    }

    #[test]
    fn event_ranks_match_the_timeline_kinds() {
        for kind in [
            TimelineKind::PageView,
            TimelineKind::SurveyResponse,
            TimelineKind::FlagEvaluation,
            TimelineKind::CustomEvent,
        ] {
            assert_eq!(event_kind(i32::from(kind.rank())), kind);
        }
    }

    #[test]
    fn properties_are_flattened_bounded_and_cut() {
        let mut map = serde_json::Map::new();
        for i in 0..30 {
            map.insert(format!("k{i:02}"), serde_json::json!("x".repeat(300)));
        }
        map.insert("a_null".into(), serde_json::Value::Null);
        let props = properties(Some(&serde_json::Value::Object(map)));
        assert!(props.len() <= MAX_PROPERTIES);
        assert!(props
            .values()
            .all(|v| v.chars().count() <= MAX_PROPERTY_LEN));
        assert!(!props.contains_key("a_null"));
    }
}
