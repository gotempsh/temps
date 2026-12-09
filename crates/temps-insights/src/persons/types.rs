// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of the person API (ADR-126 D3).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

/// Which trait a search matched on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PersonSearchField {
    /// Every field below.
    Any,
    /// The app's own user id set by `identify`: exact, or a prefix.
    UserId,
    /// The `email` trait, case-insensitive and exact.
    Email,
    /// The `name` trait, substring, among identified visitors.
    Name,
    /// The `plan` trait, exact, among identified visitors.
    Plan,
    /// The `customer_ref` trait: the payment provider's customer id.
    CustomerRef,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PersonSearchQuery {
    /// Text to look for, 1 to 256 characters. Example: `ada@example.com`.
    pub q: String,
    /// Restrict the search to one field. Default `any`.
    pub field: Option<PersonSearchField>,
    /// 1-based page. Default 1.
    pub page: Option<u64>,
    /// Page size, 1 to 100. Default 20.
    pub page_size: Option<u64>,
}

/// One person: a user id with every visitor that carries it, or one
/// anonymous visitor.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PersonSummary {
    /// The app's user id; `None` for an anonymous visitor.
    pub user_id: Option<String>,
    /// The visitor id when the person is anonymous.
    pub visitor_id: Option<i32>,
    /// Visitors (devices and browsers) that belong to the person.
    pub visitor_count: i64,
    pub email: Option<String>,
    pub name: Option<String>,
    pub plan: Option<String>,
    pub customer_ref: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub first_seen: DateTime<Utc>,
    #[schema(value_type = String, format = DateTime)]
    pub last_seen: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PersonSearchResponse {
    pub persons: Vec<PersonSummary>,
    /// Persons matching, across pages. Matching reads the 5,000 most
    /// recently seen matching visitors.
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
    /// More than 5,000 visitors matched: the persons of the less recently
    /// seen ones are left out. Narrow the query (an exact email, user id or
    /// customer reference) to reach them. False on a page past the end.
    pub truncated: bool,
}

/// Who a person request is about: exactly one of the two.
#[derive(Debug, Clone, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub struct PersonSelector {
    /// The app's user id. Every visitor identified with it is the person.
    pub user_id: Option<String>,
    /// A visitor's numeric id, for a person who never identified.
    pub visitor_id: Option<i32>,
}

/// One visitor of a person, labelled so an agent can tell devices apart.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PersonDevice {
    pub visitor_id: i32,
    /// `"Chrome on macOS (desktop)"`, from the visitor's latest event.
    pub label: String,
    pub browser: Option<String>,
    pub operating_system: Option<String>,
    pub device_type: Option<String>,
    /// `server` when the app's backend identified this visitor, `browser`
    /// when the page claimed it.
    pub identity_source: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub first_seen: DateTime<Utc>,
    #[schema(value_type = String, format = DateTime)]
    pub last_seen: DateTime<Utc>,
}

/// How the person first arrived and when they first converted.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct FirstTouch {
    /// The visitor the person was first seen as.
    pub visitor_id: i32,
    #[schema(value_type = String, format = DateTime)]
    pub first_seen: DateTime<Utc>,
    pub referrer: Option<String>,
    pub referrer_hostname: Option<String>,
    pub channel: Option<String>,
    pub utm_source: Option<String>,
    pub utm_medium: Option<String>,
    pub utm_campaign: Option<String>,
    /// The earliest conversion on any goal, within the last 366 days.
    pub first_conversion: Option<FirstConversion>,
    /// Seconds from first seen to the first conversion.
    pub seconds_to_first_conversion: Option<i64>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct FirstConversion {
    pub goal_id: i32,
    pub goal_name: String,
    #[schema(value_type = String, format = DateTime)]
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PersonProfile {
    pub person: PersonSummary,
    /// At most 100 visitors, most recently seen first.
    pub devices: Vec<PersonDevice>,
    /// `true` when the person has more visitors than `devices` lists.
    pub devices_truncated: bool,
    pub first_touch: FirstTouch,
    /// Other traits set by `identify` or enrichment, as text, at most 50.
    pub traits: BTreeMap<String, String>,
}

/// Kinds of timeline entries, in the order ties at the same instant sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimelineKind {
    PageView,
    CustomEvent,
    Conversion,
    SurveyResponse,
    FlagEvaluation,
    Error,
    Replay,
    EmailSent,
    EmailOpened,
    EmailClicked,
    Revenue,
}

impl TimelineKind {
    /// Rank used to order entries that share a timestamp, and in cursors.
    pub fn rank(self) -> u8 {
        match self {
            TimelineKind::PageView => 0,
            TimelineKind::CustomEvent => 1,
            TimelineKind::Conversion => 2,
            TimelineKind::SurveyResponse => 3,
            TimelineKind::FlagEvaluation => 4,
            TimelineKind::Error => 5,
            TimelineKind::Replay => 6,
            TimelineKind::EmailSent => 7,
            TimelineKind::EmailOpened => 8,
            TimelineKind::EmailClicked => 9,
            TimelineKind::Revenue => 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TimelineQuery {
    /// The app's user id (or give `visitor_id`).
    pub user_id: Option<String>,
    /// A visitor's numeric id, for a person who never identified.
    pub visitor_id: Option<i32>,
    /// ISO 8601 start. Default: 90 days before `end`. At most 366 days.
    pub start: Option<DateTime<Utc>>,
    /// ISO 8601 end. Default: now.
    pub end: Option<DateTime<Utc>>,
    /// `next_cursor` of the previous page.
    pub cursor: Option<String>,
    /// Entries per page, 1 to 100. Default 20.
    pub limit: Option<u64>,
}

/// The device a timeline entry came from.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DeviceLabel {
    pub visitor_id: i32,
    pub label: String,
}

/// What a timeline entry is about. One variant per kind.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TimelineDetail {
    PageView {
        session_id: Option<String>,
        path: String,
        title: Option<String>,
        /// The first page of a session.
        starts_session: bool,
        referrer_hostname: Option<String>,
        channel: Option<String>,
        utm_campaign: Option<String>,
    },
    CustomEvent {
        session_id: Option<String>,
        event_name: String,
        /// Top-level properties as text, at most 20, values cut at 200 characters.
        properties: BTreeMap<String, String>,
    },
    Conversion {
        goal_id: i32,
        goal_name: String,
        event_id: i64,
    },
    SurveyResponse {
        survey_id: Option<String>,
        event_id: i64,
    },
    FlagEvaluation {
        flag_key: Option<String>,
        variant: Option<String>,
    },
    Error {
        error_group_id: i32,
        error_event_id: i64,
        exception_type: String,
        message: Option<String>,
    },
    Replay {
        /// The replay's record id, which the console's replay page and
        /// `/visitors/{visitor_id}/session-replays/{id}` take.
        id: i32,
        replay_id: String,
        duration_ms: Option<i32>,
        url: Option<String>,
    },
    Email {
        email_id: String,
        subject: String,
        status: String,
        link_url: Option<String>,
    },
    Revenue {
        revenue_event_id: i64,
        event_type: String,
        provider: String,
        amount_minor: Option<i64>,
        mrr_minor: Option<i64>,
        currency: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TimelineItem {
    pub kind: TimelineKind,
    #[schema(value_type = String, format = DateTime)]
    pub at: DateTime<Utc>,
    /// The visitor (device) the entry came from, when it has one.
    pub device: Option<DeviceLabel>,
    pub detail: TimelineDetail,
    /// The API path with the full record, when one exists.
    pub api_path: Option<String>,
}

/// A source the timeline could not include, and why.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UnavailableSource {
    pub kind: TimelineKind,
    pub reason: String,
}

/// The sources that have a permission of their own, as the caller holds them
/// on the project. One the caller may not read is never queried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineAccess {
    /// `emails:read`: subjects, recipients' opens and clicked links.
    pub emails: bool,
    /// `error_tracking:read`: exception types and messages.
    pub errors: bool,
}

impl TimelineAccess {
    pub const ALL: Self = Self {
        emails: true,
        errors: true,
    };
}

/// Who reads a person's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineReader {
    /// A direct API caller: every source its permissions allow.
    Api,
    /// An assistant tool call. Payment rows are left out (and listed under
    /// `unavailable_sources`): the revenue tools an assistant may call expose
    /// totals only, never one customer's payments.
    Assistant,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TimelineResponse {
    pub person: PersonSummary,
    pub first_touch: FirstTouch,
    /// Newest first.
    pub items: Vec<TimelineItem>,
    /// Pass as `cursor` for the next page; `None` on the last page.
    pub next_cursor: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub window_start: DateTime<Utc>,
    #[schema(value_type = String, format = DateTime)]
    pub window_end: DateTime<Utc>,
    /// Sources left out, such as emails when the person has no `email` trait.
    pub unavailable_sources: Vec<UnavailableSource>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct UnlinkVisitorRequest {
    /// The visitor whose `user_id` to clear.
    pub visitor_id: i32,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UnlinkVisitorResponse {
    pub visitor_id: i32,
    /// The user id the visitor carried before; `None` if it had none.
    pub previous_user_id: Option<String>,
    /// The traits removed with it (`email`, `customer_ref`, and any other
    /// key identify or enrichment set), sorted.
    pub traits_cleared: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreatePersonDeletionRequest {
    /// Delete every visitor identified with this user id.
    pub user_id: Option<String>,
    /// Delete one anonymous visitor.
    pub visitor_id: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PersonDeletionStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

impl PersonDeletionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PersonDeletionStatus::Pending => "pending",
            PersonDeletionStatus::Running => "running",
            PersonDeletionStatus::Completed => "completed",
            PersonDeletionStatus::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PersonDeletionResponse {
    pub id: i32,
    pub project_id: i32,
    /// `user_id` or `visitor`. The user id itself is never stored.
    pub subject_kind: String,
    pub status: PersonDeletionStatus,
    pub visitors_requested: i32,
    pub visitors_deleted: i32,
    pub events_deleted: i64,
    pub replays_deleted: i32,
    pub error_events_deleted: i64,
    /// Request logs deleted (PostgreSQL `proxy_logs` and `request_logs`;
    /// the ClickHouse copies are purged with the events).
    pub request_logs_deleted: i64,
    /// Request sessions deleted (IP address, user agent, referrer).
    pub sessions_deleted: i64,
    /// Web-vitals samples deleted.
    pub performance_metrics_deleted: i64,
    /// Sent emails addressed only to the person, deleted with their opens
    /// and clicks.
    pub emails_deleted: i64,
    /// Sent emails also addressed to others: the person's address and their
    /// opens and clicks were removed, the email kept for the others.
    pub emails_redacted: i64,
    /// Revenue records kept for accounting (amount, currency, time,
    /// product) with the customer and subscription references, trace id and
    /// raw provider payload removed.
    pub revenue_events_anonymized: i64,
    /// AI usage rows whose `user:<user id>` tag was removed; token counts
    /// and cost stay.
    pub ai_usage_untagged: i64,
    /// Error groups opened by one of the person's events, whose title and
    /// message (taken from that event) were replaced with those of the
    /// group's earliest remaining event, or the bare error type.
    pub error_groups_redacted: i64,
    /// In-app notifications of those errors, deleted with the old title.
    /// Copies already sent by email, Slack or webhook cannot be recalled.
    pub notifications_deleted: i64,
    /// Error alarms of those groups (Monitoring → Alarms), deleted with the
    /// old title.
    pub alarms_deleted: i64,
    /// Email addresses among the person's traits whose mail was kept: the
    /// browser set the address (so the backend never vouched for it), or a
    /// visitor of another person in the project carries it too.
    pub emails_kept: i64,
    /// `customer_ref` traits whose billing records were kept, for the same
    /// reasons: set by the browser, or shared with another person (two
    /// people of one company can share a billing customer).
    pub customer_refs_kept: i64,
    pub attempts: i32,
    pub last_error: Option<String>,
    /// When a `pending` job that failed a pass is tried again. Each failure
    /// doubles the wait, from 30 seconds up to one hour.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub retry_after: Option<DateTime<Utc>>,
    /// Visitors already deleted from PostgreSQL whose ClickHouse replica
    /// copies are still to be purged. A completed job always has 0.
    pub replica_visitors_pending: i32,
    /// When the final ClickHouse sweep runs: the proxy can write request
    /// logs under a deleted visitor's id for up to an hour after the
    /// purge, so the job purges the same ids once more then. `null` when
    /// it ran, or when there is no ClickHouse replica to sweep.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub replica_sweep_after: Option<DateTime<Utc>>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTime<Utc>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub started_at: Option<DateTime<Utc>>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PersonDeletionListResponse {
    pub deletions: Vec<PersonDeletionResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PageQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}
