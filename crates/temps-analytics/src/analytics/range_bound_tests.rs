// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The page sparklines and the page's hourly sessions compare
//! `events.timestamp` with `timestamptz` bounds, so TimescaleDB excludes the
//! chunks outside the range while planning (see
//! `temps_test_utils::chunks_locked_by`), and a session that is not in UTC
//! reads the same rows.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, DurationRound, NaiveTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseConnection, EntityTrait,
};
use temps_entities::{events, projects};
use temps_test_utils::{chunks_locked_by, is_container_runtime_unavailable, TestDatabase};

use super::AnalyticsService;
use crate::traits::Analytics;

/// Days of events the fixture writes. `events` has one chunk per day and
/// hash partition, so this is also how many days of chunks exist.
const DAYS: i64 = 12;
/// One event every 30 minutes.
const EVENTS_PER_DAY: i64 = 48;
const PAGES: [&str; 3] = ["/page-0", "/page-1", "/page-2"];

struct Row {
    at: DateTime<Utc>,
    session: String,
    page_path: &'static str,
    event_type: &'static str,
}

struct Fixture {
    project_id: i32,
    first_day: DateTime<Utc>,
    rows: Vec<Row>,
}

impl Fixture {
    /// A range that starts and ends on an event, touches two days, and
    /// crosses midnight in UTC (00:00) and at UTC+5 (19:00 UTC).
    fn range(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        (
            self.first_day + Duration::days(5) + Duration::minutes(16 * 60 + 30),
            self.first_day + Duration::days(6) + Duration::minutes(2 * 60 + 30),
        )
    }

    fn in_range(&self) -> impl Iterator<Item = &Row> {
        let (start, end) = self.range();
        self.rows
            .iter()
            .filter(move |row| row.at >= start && row.at <= end)
    }

    /// Distinct sessions of `rows` per hour they fall in.
    fn sessions_by_hour<'a>(rows: impl Iterator<Item = &'a Row>) -> BTreeMap<DateTime<Utc>, i64> {
        let mut hours: BTreeMap<DateTime<Utc>, HashSet<&str>> = BTreeMap::new();
        for row in rows {
            hours
                .entry(hour_of(row.at))
                .or_default()
                .insert(&row.session);
        }
        hours
            .into_iter()
            .map(|(hour, sessions)| (hour, sessions.len() as i64))
            .collect()
    }

    /// What the queries return for the range, worked out from the rows.
    fn expected(&self, query: Query) -> Totals {
        let (start, end) = self.range();
        match query {
            // One point per page and hour that has a page view.
            Query::Sparklines => {
                let per_page: Vec<BTreeMap<DateTime<Utc>, i64>> =
                    PAGES
                        .iter()
                        .map(|page| {
                            Self::sessions_by_hour(self.in_range().filter(|row| {
                                row.page_path == *page && row.event_type == "page_view"
                            }))
                        })
                        .collect();
                Totals {
                    buckets: per_page.iter().map(BTreeMap::len).sum(),
                    sessions: per_page.iter().map(|hours| hours.values().sum()).collect(),
                    events: Vec::new(),
                    first_label: label(*per_page[0].keys().next().expect("a page view")),
                }
            }
            // One row per hour of the range, with or without events, counting
            // every event on the page.
            Query::HourlySessions => {
                let on_page = || self.in_range().filter(|row| row.page_path == PAGES[0]);
                Totals {
                    buckets: ((hour_of(end) - hour_of(start)).num_hours() + 1) as usize,
                    sessions: vec![Self::sessions_by_hour(on_page()).values().sum()],
                    events: vec![on_page().count() as i64],
                    first_label: label(hour_of(start)),
                }
            }
        }
    }
}

fn hour_of(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(Duration::hours(1)).expect("hour")
}

/// How the queries print a bucket.
fn label(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// `DAYS` days of events ending two days ago, so every row is far inside the
/// table's retention and no chunk is still being written to.
async fn seed(db: &DatabaseConnection) -> Fixture {
    let project = projects::ActiveModel {
        name: Set("range-bounds".to_string()),
        repo_name: Set("range-bounds".to_string()),
        repo_owner: Set("test-owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        slug: Set("range-bounds".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert project");

    let first_day = (Utc::now() - Duration::days(DAYS + 2))
        .with_time(NaiveTime::MIN)
        .single()
        .expect("midnight");

    let mut rows = Vec::new();
    for day in 0..DAYS {
        for n in 0..EVENTS_PER_DAY {
            rows.push(Row {
                at: first_day + Duration::days(day) + Duration::minutes(30 * n),
                session: format!("session-{day}-{}", n / 5),
                page_path: PAGES[(n % 3) as usize],
                event_type: if n % 4 == 1 {
                    "page_leave"
                } else {
                    "page_view"
                },
            });
        }
    }

    let models = rows.iter().map(|row| events::ActiveModel {
        project_id: Set(project.id),
        session_id: Set(Some(row.session.clone())),
        event_type: Set(row.event_type.to_string()),
        hostname: Set("example.com".to_string()),
        pathname: Set(row.page_path.to_string()),
        page_path: Set(row.page_path.to_string()),
        href: Set(format!("https://example.com{}", row.page_path)),
        timestamp: Set(row.at),
        ..Default::default()
    });
    events::Entity::insert_many(models)
        .exec(db)
        .await
        .expect("insert events");

    Fixture {
        project_id: project.id,
        first_day,
        rows,
    }
}

/// A migrated database, or `None` when no container runtime can be reached.
async fn database_or_skip(test: &str) -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) => {
            if !is_container_runtime_unavailable(&error.to_string()) {
                panic!("{test} setup failed: {error}");
            }
            eprintln!("Skipping {test}: container runtime unavailable: {error}");
            None
        }
    }
}

fn service(db: Arc<DatabaseConnection>) -> AnalyticsService {
    let cookie_crypto =
        Arc::new(temps_core::CookieCrypto::new("test_key_32_bytes_long_for_tests").expect("key"));
    AnalyticsService::new(db, cookie_crypto)
}

#[derive(Clone, Copy, Debug)]
enum Query {
    Sparklines,
    HourlySessions,
}

/// What one query returned, reduced to numbers that do not depend on how the
/// session labels a bucket.
#[derive(Debug, PartialEq, Eq)]
struct Totals {
    /// Buckets returned, over all pages.
    buckets: usize,
    /// Sessions per page, summed over its buckets, in `PAGES` order.
    sessions: Vec<i64>,
    /// Events per page, where the query counts them.
    events: Vec<i64>,
    first_label: String,
}

async fn run(service: &AnalyticsService, fixture: &Fixture, query: Query) -> Totals {
    let (start, end) = fixture.range();
    match query {
        Query::Sparklines => {
            let pages: Vec<String> = PAGES.iter().map(|page| page.to_string()).collect();
            let response = service
                .get_page_paths_sparklines(fixture.project_id, &pages, start, end, None)
                .await
                .expect("page sparklines");
            let listed: Vec<&str> = response
                .sparklines
                .iter()
                .map(|line| line.page_path.as_str())
                .collect();
            assert_eq!(listed, PAGES, "one sparkline per requested page, in order");
            Totals {
                buckets: response.sparklines.iter().map(|l| l.points.len()).sum(),
                sessions: response
                    .sparklines
                    .iter()
                    .map(|line| line.points.iter().map(|point| point.session_count).sum())
                    .collect(),
                events: Vec::new(),
                first_label: response.sparklines[0].points[0].timestamp.clone(),
            }
        }
        Query::HourlySessions => {
            let response = service
                .get_page_hourly_sessions(fixture.project_id, PAGES[0], start, end, None)
                .await
                .expect("page hourly sessions");
            Totals {
                buckets: response.hourly_data.len(),
                sessions: vec![response.hourly_data.iter().map(|h| h.session_count).sum()],
                events: vec![response.hourly_data.iter().map(|h| h.event_count).sum()],
                first_label: response.hourly_data[0].timestamp.clone(),
            }
        }
    }
}

/// A query over a two-day range must open the chunks of those two days, not
/// every chunk of the hypertable.
#[tokio::test]
async fn page_range_queries_exclude_chunks_while_planning() {
    let Some(test_db) = database_or_skip("page_range_queries_exclude_chunks_while_planning").await
    else {
        return;
    };
    let fixture = seed(test_db.connection()).await;
    let (start, end) = fixture.range();

    let session = test_db.single_session().await.expect("one session");
    let service = service(session.clone());

    for query in [Query::Sparklines, Query::HourlySessions] {
        let (totals, locks) = chunks_locked_by(&session, "events", start, end, || {
            run(&service, &fixture, query)
        })
        .await
        .expect("count locked chunks");

        assert!(totals.buckets > 0, "{query:?} must read something");
        assert!(
            locks.total >= 2 * DAYS,
            "the fixture must spread events over many chunks to mean anything, found {}",
            locks.total
        );
        assert!(
            locks.locked > 0,
            "{query:?} locked no chunk: the transaction that holds its locks was lost"
        );
        assert_eq!(
            locks.outside, 0,
            "{query:?} opened {} of {} chunks, {} of them outside its range: \
             chunks are no longer excluded while planning",
            locks.locked, locks.total, locks.outside
        );
    }
}

/// The bounds are instants, so a session in another time zone reads the same
/// rows, also for a range that crosses its local midnight.
#[tokio::test]
async fn page_range_queries_read_the_same_rows_outside_utc() {
    let Some(test_db) = database_or_skip("page_range_queries_read_the_same_rows_outside_utc").await
    else {
        return;
    };
    let fixture = seed(test_db.connection()).await;

    // Five hours ahead of UTC all year (POSIX names invert the sign). A whole
    // hour keeps the hourly buckets the same as in UTC, so only the labels,
    // which these queries print in the session's local time, may differ.
    let session = test_db.single_session().await.expect("one session");
    session
        .execute_unprepared("SET TIME ZONE 'Etc/GMT-5'")
        .await
        .expect("set time zone");

    let utc = service(test_db.connection_arc());
    let ahead = service(session.clone());

    for query in [Query::Sparklines, Query::HourlySessions] {
        let expected = fixture.expected(query);
        let in_utc = run(&utc, &fixture, query).await;
        let in_ahead = run(&ahead, &fixture, query).await;

        assert!(
            expected.sessions.iter().all(|count| *count > 0),
            "{query:?}: the fixture must count something on every page"
        );
        assert_eq!(in_utc, expected, "{query:?} in a UTC session");

        assert_ne!(
            in_ahead.first_label, in_utc.first_label,
            "{query:?} must have run in the session that left UTC"
        );
        assert_eq!(
            Totals {
                first_label: in_utc.first_label.clone(),
                ..in_ahead
            },
            in_utc,
            "{query:?} at UTC+5 reads the rows a UTC session reads"
        );
    }
}
