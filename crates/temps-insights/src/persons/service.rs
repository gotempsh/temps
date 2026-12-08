// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Persons resolved at query time (ADR-126 D3).
//!
//! A person is a `user_id` within a project: every visitor row carrying it.
//! Nothing is merged or rewritten, so clearing one visitor's `user_id`
//! ([`PersonService::unlink_visitor`]) is the whole undo of a wrong
//! `identify`. A visitor without a `user_id` is its own person.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use temps_analytics_funnels::goals::{
    goal_match_sql, AnalyticsGoal, AnalyticsGoalService, CONVERSION_TRAFFIC,
};

use super::timeline::{self, TimelineSources};
use super::types::*;
use crate::common::{normalize_page, statement, Binds, TimeWindow};
use crate::error::InsightsError;

/// A person's visitors read at most; the rest are reported as truncated.
pub const MAX_PERSON_VISITORS: u64 = 500;
/// Visitors a search looks at before grouping them into persons.
const MAX_SEARCH_VISITORS: u64 = 5_000;
const MAX_QUERY_LEN: usize = 256;
const MAX_DEVICES: usize = 100;
const MAX_TRAITS: usize = 50;
/// Timeline period limits.
pub const TIMELINE_DEFAULT_DAYS: i64 = 90;
pub const TIMELINE_MAX_DAYS: i64 = 366;
/// Traits the person API reads by name; everything else is listed in `traits`.
const KNOWN_TRAITS: [&str; 4] = ["email", "name", "plan", "customer_ref"];

/// One visitor row of a person.
#[derive(Debug, Clone, FromQueryResult)]
pub struct PersonVisitor {
    pub id: i32,
    pub user_id: Option<String>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub identity_source: Option<String>,
    pub custom_data: Option<serde_json::Value>,
    pub first_referrer: Option<String>,
    pub first_referrer_hostname: Option<String>,
    pub first_channel: Option<String>,
    pub first_utm_source: Option<String>,
    pub first_utm_medium: Option<String>,
    pub first_utm_campaign: Option<String>,
}

impl PersonVisitor {
    pub fn trait_text(&self, key: &str) -> Option<String> {
        trait_text(self.custom_data.as_ref(), key)
    }
}

/// A trait as text: strings as they are, numbers and booleans formatted,
/// objects and arrays left out.
pub fn trait_text(data: Option<&serde_json::Value>, key: &str) -> Option<String> {
    match data?.get(key)? {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A person and their visitors, most recently seen first.
#[derive(Debug, Clone)]
pub struct ResolvedPerson {
    pub summary: PersonSummary,
    pub visitors: Vec<PersonVisitor>,
    pub truncated: bool,
}

impl ResolvedPerson {
    pub fn visitor_ids(&self) -> Vec<i32> {
        self.visitors.iter().map(|v| v.id).collect()
    }

    /// Distinct non-empty values of a trait across the person's visitors.
    pub fn trait_values(&self, key: &str) -> Vec<String> {
        let mut seen = HashSet::new();
        self.visitors
            .iter()
            .filter_map(|v| v.trait_text(key))
            .filter(|value| seen.insert(value.clone()))
            .collect()
    }

    fn earliest(&self) -> Option<&PersonVisitor> {
        self.visitors.iter().min_by_key(|v| v.first_seen)
    }
}

const VISITOR_COLUMNS: &str = "v.id, v.user_id, v.first_seen, v.last_seen, \
     v.identity_source::text AS identity_source, v.custom_data, v.first_referrer, \
     v.first_referrer_hostname, v.first_channel, v.first_utm_source, v.first_utm_medium, \
     v.first_utm_campaign";

#[derive(Debug, FromQueryResult)]
struct SearchCountRow {
    total: i64,
    truncated: bool,
}

#[derive(Debug, FromQueryResult)]
struct SearchRow {
    user_id: Option<String>,
    anon_id: Option<i32>,
    visitor_count: i64,
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    email: Option<String>,
    name: Option<String>,
    plan: Option<String>,
    customer_ref: Option<String>,
    total: i64,
    truncated: bool,
}

#[derive(Debug, FromQueryResult)]
struct CountRow {
    count: i64,
}

#[derive(Debug, FromQueryResult)]
struct FirstConversionRow {
    goal_id: i32,
    at: DateTime<Utc>,
}

#[derive(Debug, FromQueryResult)]
struct DeviceRow {
    visitor_id: i32,
    browser: Option<String>,
    operating_system: Option<String>,
    device_type: Option<String>,
}

#[derive(Debug, FromQueryResult)]
struct UnlinkRow {
    previous_user_id: Option<String>,
    traits_cleared: Vec<String>,
}

/// `"Chrome on macOS (desktop)"`, or `"Unknown device"`.
pub fn device_label(browser: Option<&str>, os: Option<&str>, device: Option<&str>) -> String {
    let browser = browser.filter(|s| !s.is_empty());
    let os = os.filter(|s| !s.is_empty());
    let mut label = match (browser, os) {
        (Some(b), Some(o)) => format!("{b} on {o}"),
        (Some(b), None) => b.to_string(),
        (None, Some(o)) => o.to_string(),
        (None, None) => "Unknown device".to_string(),
    };
    if let Some(device) = device.filter(|s| !s.is_empty()) {
        label.push_str(&format!(" ({device})"));
    }
    label
}

/// Escape `%`, `_` and `\` for a `LIKE ... ESCAPE '\'` pattern.
pub fn like_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub struct PersonService {
    db: Arc<DatabaseConnection>,
    goals: Arc<AnalyticsGoalService>,
}

impl PersonService {
    pub fn new(db: Arc<DatabaseConnection>, goals: Arc<AnalyticsGoalService>) -> Self {
        Self { db, goals }
    }

    /// Find persons by user id or trait. Matching looks at the 5,000 most
    /// recently seen matching visitors (ties by id), so the same query
    /// always reads the same visitors and pages never shift; `truncated`
    /// says more matched. Matched persons then count all their visitors.
    pub async fn search(
        &self,
        project_id: i32,
        query: &PersonSearchQuery,
    ) -> Result<PersonSearchResponse, InsightsError> {
        let q = query.q.trim();
        if q.is_empty() || q.chars().count() > MAX_QUERY_LEN {
            return Err(InsightsError::validation(
                project_id,
                format!("q must be 1 to {MAX_QUERY_LEN} characters"),
            ));
        }
        let field = query.field.unwrap_or(PersonSearchField::Any);
        let (page, page_size) = normalize_page(query.page, query.page_size);

        let mut binds = Binds::default();
        let project = binds.push(project_id);
        let exact = binds.push(q.to_string());
        let lower = binds.push(q.to_lowercase());
        let prefix = binds.push(format!("{}%", like_escape(q)));
        let contains = binds.push(format!("%{}%", like_escape(q)));
        let user_id = format!("(v.user_id = {exact} OR v.user_id LIKE {prefix} ESCAPE '\\')");
        let email = format!("lower(v.custom_data ->> 'email') = {lower}");
        let customer_ref = format!("(v.custom_data ->> 'customer_ref') = {exact}");
        let name = format!(
            "(v.user_id IS NOT NULL AND (v.custom_data ->> 'name') ILIKE {contains} ESCAPE '\\')"
        );
        let plan = format!("(v.user_id IS NOT NULL AND (v.custom_data ->> 'plan') = {exact})");
        let condition = match field {
            PersonSearchField::UserId => user_id,
            PersonSearchField::Email => email,
            PersonSearchField::Name => name,
            PersonSearchField::Plan => plan,
            PersonSearchField::CustomerRef => customer_ref,
            PersonSearchField::Any => {
                format!("({user_id} OR {email} OR {customer_ref} OR {name} OR {plan})")
            }
        };
        // The count of a page past the end reuses the condition's binds.
        let count_binds = binds.clone();
        let limit = binds.push(page_size as i64);
        let offset = binds.push(((page - 1) * page_size) as i64);
        // One more than the cap, to tell "exactly 5,000" from "more".
        let over = MAX_SEARCH_VISITORS + 1;
        let ctes = format!(
            "WITH hits AS ( \
                 SELECT v.id, v.user_id, \
                        row_number() OVER (ORDER BY v.last_seen DESC, v.id DESC) AS n \
                 FROM visitor v \
                 WHERE v.project_id = {project} AND {condition} \
                 ORDER BY v.last_seen DESC, v.id DESC \
                 LIMIT {over} \
             ), keys AS ( \
                 SELECT DISTINCT user_id, CASE WHEN user_id IS NULL THEN id END AS anon_id \
                 FROM hits WHERE n <= {MAX_SEARCH_VISITORS} \
             ), members AS ( \
                 SELECT k.user_id, k.anon_id, v.first_seen, v.last_seen, v.custom_data \
                 FROM keys k JOIN visitor v ON v.project_id = {project} AND v.user_id = k.user_id \
                 WHERE k.user_id IS NOT NULL \
                 UNION ALL \
                 SELECT k.user_id, k.anon_id, v.first_seen, v.last_seen, v.custom_data \
                 FROM keys k JOIN visitor v ON v.id = k.anon_id \
                 WHERE k.user_id IS NULL \
             )"
        );
        let sql = format!(
            "{ctes} \
             SELECT user_id, anon_id, COUNT(*)::bigint AS visitor_count, \
                    MIN(first_seen) AS first_seen, MAX(last_seen) AS last_seen, \
                    (array_agg(custom_data ->> 'email' ORDER BY last_seen DESC) \
                        FILTER (WHERE custom_data ->> 'email' IS NOT NULL))[1] AS email, \
                    (array_agg(custom_data ->> 'name' ORDER BY last_seen DESC) \
                        FILTER (WHERE custom_data ->> 'name' IS NOT NULL))[1] AS name, \
                    (array_agg(custom_data ->> 'plan' ORDER BY last_seen DESC) \
                        FILTER (WHERE custom_data ->> 'plan' IS NOT NULL))[1] AS plan, \
                    (array_agg(custom_data ->> 'customer_ref' ORDER BY last_seen DESC) \
                        FILTER (WHERE custom_data ->> 'customer_ref' IS NOT NULL))[1] AS customer_ref, \
                    COUNT(*) OVER ()::bigint AS total, \
                    (SELECT COUNT(*) FROM hits) > {MAX_SEARCH_VISITORS} AS truncated \
             FROM members GROUP BY user_id, anon_id \
             ORDER BY MAX(last_seen) DESC, user_id, anon_id \
             LIMIT {limit} OFFSET {offset}"
        );
        let rows = SearchRow::find_by_statement(statement(sql, binds))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "search persons"))?;
        let (total, truncated) = match rows.first() {
            Some(r) => (r.total.max(0) as u64, r.truncated),
            None => {
                crate::common::ensure_project(self.db.as_ref(), project_id).await?;
                if page > 1 {
                    // A page past the end still reports how many there are.
                    let sql = format!(
                        "{ctes} SELECT \
                             (SELECT COUNT(*) FROM (SELECT 1 FROM members GROUP BY user_id, anon_id) g)::bigint AS total, \
                             (SELECT COUNT(*) FROM hits) > {MAX_SEARCH_VISITORS} AS truncated"
                    );
                    let count = SearchCountRow::find_by_statement(statement(sql, count_binds))
                        .one(self.db.as_ref())
                        .await
                        .map_err(InsightsError::db(project_id, "count matching persons"))?;
                    count.map_or((0, false), |c| (c.total.max(0) as u64, c.truncated))
                } else {
                    (0, false)
                }
            }
        };
        Ok(PersonSearchResponse {
            persons: rows
                .into_iter()
                .map(|row| PersonSummary {
                    user_id: row.user_id,
                    visitor_id: row.anon_id,
                    visitor_count: row.visitor_count,
                    email: row.email,
                    name: row.name,
                    plan: row.plan,
                    customer_ref: row.customer_ref,
                    first_seen: row.first_seen,
                    last_seen: row.last_seen,
                })
                .collect(),
            total,
            page,
            page_size,
            total_pages: total.div_ceil(page_size),
            truncated,
        })
    }

    /// Validate a selector: exactly one of `user_id` and `visitor_id`.
    pub fn selector(
        project_id: i32,
        user_id: Option<&str>,
        visitor_id: Option<i32>,
    ) -> Result<PersonKey, InsightsError> {
        match (user_id.map(str::trim).filter(|s| !s.is_empty()), visitor_id) {
            (Some(user_id), None) => {
                if user_id.chars().count() > MAX_QUERY_LEN {
                    return Err(InsightsError::validation(
                        project_id,
                        format!("user_id is longer than {MAX_QUERY_LEN} characters"),
                    ));
                }
                Ok(PersonKey::User(user_id.to_string()))
            }
            (None, Some(visitor_id)) => Ok(PersonKey::Visitor(visitor_id)),
            _ => Err(InsightsError::validation(
                project_id,
                "give exactly one of user_id and visitor_id",
            )),
        }
    }

    /// The person and up to [`MAX_PERSON_VISITORS`] of their visitors.
    pub async fn resolve(
        &self,
        project_id: i32,
        key: &PersonKey,
    ) -> Result<ResolvedPerson, InsightsError> {
        let mut binds = Binds::default();
        let project = binds.push(project_id);
        let condition = match key {
            PersonKey::User(user_id) => format!("v.user_id = {}", binds.push(user_id.clone())),
            PersonKey::Visitor(id) => format!("v.id = {}", binds.push(*id)),
        };
        let sql = format!(
            "SELECT {VISITOR_COLUMNS} FROM visitor v \
             WHERE v.project_id = {project} AND {condition} \
             ORDER BY v.last_seen DESC, v.id DESC LIMIT {}",
            MAX_PERSON_VISITORS + 1
        );
        let mut visitors = PersonVisitor::find_by_statement(statement(sql, binds))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(project_id, "load the person's visitors"))?;
        if visitors.is_empty() {
            return Err(match key {
                PersonKey::User(user_id) => InsightsError::PersonNotFound {
                    project_id,
                    subject: format!("user_id '{user_id}'"),
                },
                PersonKey::Visitor(visitor_id) => InsightsError::VisitorNotFound {
                    project_id,
                    visitor_id: *visitor_id,
                },
            });
        }
        let truncated = visitors.len() as u64 > MAX_PERSON_VISITORS;
        visitors.truncate(MAX_PERSON_VISITORS as usize);
        let visitor_count = if truncated {
            let PersonKey::User(user_id) = key else {
                return Err(InsightsError::validation(
                    project_id,
                    "a visitor id selects one visitor",
                ));
            };
            let mut binds = Binds::default();
            let sql = format!(
                "SELECT COUNT(*)::bigint AS count FROM visitor WHERE project_id = {} AND user_id = {}",
                binds.push(project_id),
                binds.push(user_id.clone())
            );
            CountRow::find_by_statement(statement(sql, binds))
                .one(self.db.as_ref())
                .await
                .map_err(InsightsError::db(project_id, "count the person's visitors"))?
                .map_or(visitors.len() as i64, |r| r.count)
        } else {
            visitors.len() as i64
        };
        let pick = |key: &str| visitors.iter().find_map(|v| v.trait_text(key));
        let summary = PersonSummary {
            user_id: match key {
                PersonKey::User(user_id) => Some(user_id.clone()),
                PersonKey::Visitor(_) => visitors[0].user_id.clone(),
            },
            visitor_id: match key {
                PersonKey::User(_) => None,
                PersonKey::Visitor(id) => Some(*id),
            },
            visitor_count,
            email: pick("email"),
            name: pick("name"),
            plan: pick("plan"),
            customer_ref: pick("customer_ref"),
            first_seen: visitors
                .iter()
                .map(|v| v.first_seen)
                .min()
                .unwrap_or_else(Utc::now),
            last_seen: visitors
                .iter()
                .map(|v| v.last_seen)
                .max()
                .unwrap_or_else(Utc::now),
        };
        Ok(ResolvedPerson {
            summary,
            visitors,
            truncated,
        })
    }

    /// The person's devices, traits and first touch.
    pub async fn profile(
        &self,
        project_id: i32,
        key: &PersonKey,
    ) -> Result<PersonProfile, InsightsError> {
        let person = self.resolve(project_id, key).await?;
        let first_touch = self.first_touch(project_id, &person).await?;
        let shown: Vec<&PersonVisitor> = person.visitors.iter().take(MAX_DEVICES).collect();
        let ids: Vec<i32> = shown.iter().map(|v| v.id).collect();
        let labels = self.device_rows(project_id, &ids).await?;
        let devices = shown
            .iter()
            .map(|v| {
                let row = labels.get(&v.id);
                PersonDevice {
                    visitor_id: v.id,
                    label: device_label(
                        row.and_then(|r| r.browser.as_deref()),
                        row.and_then(|r| r.operating_system.as_deref()),
                        row.and_then(|r| r.device_type.as_deref()),
                    ),
                    browser: row.and_then(|r| r.browser.clone()),
                    operating_system: row.and_then(|r| r.operating_system.clone()),
                    device_type: row.and_then(|r| r.device_type.clone()),
                    identity_source: v.identity_source.clone(),
                    first_seen: v.first_seen,
                    last_seen: v.last_seen,
                }
            })
            .collect();
        let mut traits = BTreeMap::new();
        for visitor in &person.visitors {
            let Some(serde_json::Value::Object(map)) = visitor.custom_data.as_ref() else {
                continue;
            };
            for key in map.keys() {
                if traits.len() >= MAX_TRAITS || KNOWN_TRAITS.contains(&key.as_str()) {
                    continue;
                }
                if let Some(value) = trait_text(visitor.custom_data.as_ref(), key) {
                    traits.entry(key.clone()).or_insert(value);
                }
            }
        }
        Ok(PersonProfile {
            devices_truncated: person.visitors.len() > MAX_DEVICES || person.truncated,
            person: person.summary,
            devices,
            first_touch,
            traits,
        })
    }

    /// Latest browser, OS and device type of each visitor: one indexed
    /// probe per visitor, at most [`MAX_DEVICES`] of them.
    pub(crate) async fn device_rows(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<HashMap<i32, DeviceRowView>, InsightsError> {
        if visitor_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut binds = Binds::default();
        let sql = format!(
            "SELECT ids.id AS visitor_id, last.browser, last.operating_system, last.device_type \
             FROM unnest({ids}::int4[]) AS ids(id) \
             CROSS JOIN LATERAL ( \
                 SELECT e.browser, e.operating_system, e.device_type FROM events e \
                 WHERE e.visitor_id = ids.id AND e.project_id = {project} \
                 ORDER BY e.timestamp DESC LIMIT 1 \
             ) last",
            ids = binds.push(visitor_ids.to_vec()),
            project = binds.push(project_id),
        );
        let rows = DeviceRow::find_by_statement(statement(sql, binds))
            .all(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "read the devices of the person's visitors",
            ))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.visitor_id,
                    DeviceRowView {
                        browser: r.browser,
                        operating_system: r.operating_system,
                        device_type: r.device_type,
                    },
                )
            })
            .collect())
    }

    /// The earliest visitor's attribution and the first conversion on any
    /// goal within the last 366 days.
    pub async fn first_touch(
        &self,
        project_id: i32,
        person: &ResolvedPerson,
    ) -> Result<FirstTouch, InsightsError> {
        let Some(first) = person.earliest() else {
            return Err(InsightsError::PersonNotFound {
                project_id,
                subject: "no visitors".into(),
            });
        };
        let goals = self
            .goals
            .all(project_id)
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "conversion goals",
                operation: "list goals".into(),
                reason: e.to_string(),
            })?;
        let since = Utc::now() - Duration::days(TIMELINE_MAX_DAYS);
        let first_conversion = self
            .first_conversion(project_id, &person.visitor_ids(), &goals, since)
            .await?;
        let seconds = first_conversion
            .as_ref()
            .map(|c| (c.at - first.first_seen).num_seconds().max(0));
        Ok(FirstTouch {
            visitor_id: first.id,
            first_seen: first.first_seen,
            referrer: first.first_referrer.clone(),
            referrer_hostname: first.first_referrer_hostname.clone(),
            channel: first.first_channel.clone(),
            utm_source: first.first_utm_source.clone(),
            utm_medium: first.first_utm_medium.clone(),
            utm_campaign: first.first_utm_campaign.clone(),
            first_conversion,
            seconds_to_first_conversion: seconds,
        })
    }

    async fn first_conversion(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
        goals: &[AnalyticsGoal],
        since: DateTime<Utc>,
    ) -> Result<Option<FirstConversion>, InsightsError> {
        let mut binds = Binds::default();
        let project = binds.push(project_id);
        let ids = binds.push(visitor_ids.to_vec());
        let since_ph = binds.push(since);
        let Some(lateral) = goal_lateral(goals, &mut binds) else {
            return Ok(None);
        };
        let sql = format!(
            "SELECT g.goal_id, MIN(e.timestamp) AS at FROM events e \
             CROSS JOIN LATERAL ({lateral}) g \
             WHERE e.project_id = {project} AND e.visitor_id = ANY({ids}::int4[]) \
               AND e.timestamp >= {since_ph} AND {CONVERSION_TRAFFIC} \
             GROUP BY g.goal_id ORDER BY at ASC LIMIT 1"
        );
        let row = FirstConversionRow::find_by_statement(statement(sql, binds))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                "find the person's first conversion",
            ))?;
        Ok(row.and_then(|row| {
            goals
                .iter()
                .find(|g| g.id == row.goal_id)
                .map(|goal| FirstConversion {
                    goal_id: goal.id,
                    goal_name: goal.name.clone(),
                    at: row.at,
                })
        }))
    }

    /// One page of the person's timeline.
    pub async fn timeline(
        &self,
        project_id: i32,
        query: &TimelineQuery,
        reader: TimelineReader,
        access: TimelineAccess,
    ) -> Result<TimelineResponse, InsightsError> {
        let key = Self::selector(project_id, query.user_id.as_deref(), query.visitor_id)?;
        let window = TimeWindow::resolve(
            project_id,
            query.start,
            query.end,
            Duration::days(TIMELINE_DEFAULT_DAYS),
            Duration::days(TIMELINE_MAX_DAYS),
            Utc::now(),
        )?;
        let limit = query.limit.unwrap_or(20).clamp(1, 100);
        let cursor = query
            .cursor
            .as_deref()
            .map(|c| crate::common::cursor::Position::decode(project_id, c))
            .transpose()?;
        let person = self.resolve(project_id, &key).await?;
        let goals = self
            .goals
            .all(project_id)
            .await
            .map_err(|e| InsightsError::Dependency {
                project_id,
                service: "conversion goals",
                operation: "list goals".into(),
                reason: e.to_string(),
            })?;
        let first_touch = self.first_touch(project_id, &person).await?;
        let sources = TimelineSources {
            db: self.db.as_ref(),
            project_id,
            visitor_ids: person.visitor_ids(),
            emails: person
                .trait_values("email")
                .into_iter()
                .map(|e| e.to_lowercase())
                .collect(),
            customer_refs: person.trait_values("customer_ref"),
            reader,
            access,
            goals: &goals,
            window,
            cursor: cursor.as_ref(),
            limit,
        };
        let page = timeline::read_page(&sources).await?;
        let mut items = page.items;
        // Label entries that carry only a visitor id with that visitor's device.
        let unlabeled: Vec<i32> = items
            .iter()
            .filter_map(|item| {
                item.device
                    .as_ref()
                    .filter(|d| d.label.is_empty())
                    .map(|d| d.visitor_id)
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !unlabeled.is_empty() {
            let labels = self.device_rows(project_id, &unlabeled).await?;
            for item in &mut items {
                if let Some(device) = item.device.as_mut().filter(|d| d.label.is_empty()) {
                    let row = labels.get(&device.visitor_id);
                    device.label = device_label(
                        row.and_then(|r| r.browser.as_deref()),
                        row.and_then(|r| r.operating_system.as_deref()),
                        row.and_then(|r| r.device_type.as_deref()),
                    );
                }
            }
        }
        Ok(TimelineResponse {
            person: person.summary,
            first_touch,
            items,
            next_cursor: page.next_cursor,
            window_start: window.start,
            window_end: window.end,
            unavailable_sources: page.unavailable,
        })
    }

    /// Clear one visitor's `user_id`, undoing a wrong `identify`. The traits
    /// that identify attached go with it: the well-known identity keys and
    /// every key `trait_sources` records as set by identify or enrichment.
    /// Left behind, a wrong person's email or `customer_ref` would make the
    /// device look like theirs again, and a later deletion of whoever the
    /// device is identified as next would erase that person's mail and
    /// billing. The visitor's events stay.
    pub async fn unlink_visitor(
        &self,
        project_id: i32,
        visitor_id: i32,
    ) -> Result<UnlinkVisitorResponse, InsightsError> {
        let mut binds = Binds::default();
        let sql = format!(
            "WITH before AS ( \
                 SELECT id, user_id, custom_data, trait_sources FROM visitor \
                 WHERE project_id = {project} AND id = {visitor} FOR UPDATE \
             ), cleared AS ( \
                 SELECT before.id, \
                        COALESCE(array_agg(k ORDER BY k) FILTER (WHERE k IS NOT NULL), '{{}}') AS keys \
                 FROM before LEFT JOIN LATERAL ( \
                     SELECT k FROM jsonb_object_keys(CASE WHEN jsonb_typeof(before.custom_data) = 'object' \
                                                          THEN before.custom_data ELSE '{{}}'::jsonb END) AS k \
                     WHERE k = ANY({known}::text[]) \
                        OR (jsonb_typeof(before.trait_sources) = 'object' AND before.trait_sources ? k) \
                 ) keys ON true \
                 GROUP BY before.id \
             ) \
             UPDATE visitor v SET user_id = NULL, identity_source = NULL, identified_at = now(), \
                    custom_data = CASE WHEN jsonb_typeof(v.custom_data) = 'object' \
                                       THEN v.custom_data - cleared.keys ELSE v.custom_data END, \
                    trait_sources = NULL \
             FROM before JOIN cleared ON cleared.id = before.id WHERE v.id = before.id \
             RETURNING before.user_id AS previous_user_id, cleared.keys AS traits_cleared",
            project = binds.push(project_id),
            visitor = binds.push(visitor_id),
            known = binds.push(KNOWN_TRAITS.map(String::from).to_vec()),
        );
        let row = UnlinkRow::find_by_statement(statement(sql, binds))
            .one(self.db.as_ref())
            .await
            .map_err(InsightsError::db(
                project_id,
                format!("unlink visitor {visitor_id}"),
            ))?
            .ok_or(InsightsError::VisitorNotFound {
                project_id,
                visitor_id,
            })?;
        Ok(UnlinkVisitorResponse {
            visitor_id,
            previous_user_id: row.previous_user_id,
            traits_cleared: row.traits_cleared,
        })
    }
}

/// Devices of a visitor, from their latest event.
#[derive(Debug, Clone, Default)]
pub struct DeviceRowView {
    pub browser: Option<String>,
    pub operating_system: Option<String>,
    pub device_type: Option<String>,
}

/// Who a person request is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersonKey {
    User(String),
    Visitor(i32),
}

/// `SELECT <goal id>, <ordinal> WHERE <match> UNION ALL ...` over `events e`,
/// with every goal value bound in `binds`. `None` when no goal can match.
pub fn goal_lateral(goals: &[AnalyticsGoal], binds: &mut Binds) -> Option<String> {
    let mut branches = Vec::new();
    for (ordinal, goal) in goals.iter().enumerate() {
        let Some(sql) = goal_match_sql(goal, binds.next_index()) else {
            continue;
        };
        binds.extend(sql.values);
        branches.push(format!(
            "SELECT {}::int AS goal_id, {}::int AS ordinal, {} AS revenue WHERE {}",
            goal.id, ordinal, sql.revenue, sql.condition
        ));
    }
    (!branches.is_empty()).then(|| branches.join(" UNION ALL "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn service(db: MockDatabase) -> PersonService {
        let db = Arc::new(db.into_connection());
        PersonService::new(db.clone(), Arc::new(AnalyticsGoalService::new(db)))
    }

    #[test]
    fn device_labels_read_like_a_sentence() {
        assert_eq!(
            device_label(Some("Chrome"), Some("macOS"), Some("desktop")),
            "Chrome on macOS (desktop)"
        );
        assert_eq!(device_label(None, None, None), "Unknown device");
        assert_eq!(device_label(Some(""), Some("iOS"), None), "iOS");
    }

    #[test]
    fn like_patterns_match_wildcards_literally() {
        assert_eq!(like_escape("a_b%c\\"), "a\\_b\\%c\\\\");
    }

    #[test]
    fn a_selector_needs_exactly_one_subject() {
        assert_eq!(
            PersonService::selector(1, Some(" u-1 "), None).unwrap(),
            PersonKey::User("u-1".into())
        );
        assert_eq!(
            PersonService::selector(1, None, Some(5)).unwrap(),
            PersonKey::Visitor(5)
        );
        for (user, visitor) in [(None, None), (Some("u"), Some(5)), (Some("  "), None)] {
            let error = PersonService::selector(2, user, visitor).unwrap_err();
            assert!(
                matches!(error, InsightsError::Validation { project_id: 2, .. }),
                "{error}"
            );
        }
    }

    #[test]
    fn traits_are_read_as_text_and_objects_are_left_out() {
        let data = serde_json::json!({"email": "a@b.c", "seats": 3, "pro": true, "nested": {"x": 1}, "empty": ""});
        assert_eq!(trait_text(Some(&data), "email").as_deref(), Some("a@b.c"));
        assert_eq!(trait_text(Some(&data), "seats").as_deref(), Some("3"));
        assert_eq!(trait_text(Some(&data), "pro").as_deref(), Some("true"));
        assert_eq!(trait_text(Some(&data), "nested"), None);
        assert_eq!(trait_text(Some(&data), "empty"), None);
        assert_eq!(trait_text(None, "email"), None);
    }

    #[tokio::test]
    async fn search_refuses_an_empty_or_huge_query() {
        let svc = service(MockDatabase::new(DatabaseBackend::Postgres));
        for q in ["   ".to_string(), "x".repeat(257)] {
            let error = svc
                .search(
                    3,
                    &PersonSearchQuery {
                        q,
                        field: None,
                        page: None,
                        page_size: None,
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                InsightsError::Validation { project_id: 3, .. }
            ));
        }
    }

    #[tokio::test]
    async fn an_unknown_user_id_is_a_not_found_naming_it() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
            ]);
        let error = service(db)
            .resolve(8, &PersonKey::User("ghost".into()))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "No person with user_id 'ghost' in project 8"
        );
    }

    #[tokio::test]
    async fn an_unknown_visitor_is_a_not_found_naming_it() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
            ]);
        let error = service(db)
            .resolve(8, &PersonKey::Visitor(77))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            InsightsError::VisitorNotFound {
                project_id: 8,
                visitor_id: 77
            }
        ));
    }

    #[tokio::test]
    async fn a_database_failure_names_the_operation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())]);
        let error = service(db)
            .search(
                5,
                &PersonSearchQuery {
                    q: "ada".into(),
                    field: None,
                    page: None,
                    page_size: None,
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("search persons"), "{error}");
        assert!(error.to_string().contains("project 5"), "{error}");
    }

    #[tokio::test]
    async fn unlinking_an_unknown_visitor_is_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
            ]);
        let error = service(db).unlink_visitor(2, 9).await.unwrap_err();
        assert!(matches!(
            error,
            InsightsError::VisitorNotFound {
                project_id: 2,
                visitor_id: 9
            }
        ));
    }

    #[test]
    fn the_goal_lateral_numbers_goal_placeholders_after_the_statement() {
        let goal = AnalyticsGoal {
            id: 11,
            project_id: 1,
            name: "Signup".into(),
            kind: temps_analytics_funnels::goals::AnalyticsGoalKind::Event,
            event_name: Some("signup".into()),
            event_filter: vec![],
            page_path: None,
            revenue_property: None,
            revenue_currency: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let mut binds = Binds::default();
        binds.push(1);
        binds.push(2);
        let sql = goal_lateral(&[goal], &mut binds).unwrap();
        assert!(sql.contains("= $3"), "{sql}");
        assert_eq!(binds.values.len(), 3);
        assert!(goal_lateral(&[], &mut Binds::default()).is_none());
    }
}
