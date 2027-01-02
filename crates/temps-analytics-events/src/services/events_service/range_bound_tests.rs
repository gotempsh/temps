// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The range bounds of the headline counts and the bucketed series are
//! `timestamptz`, the type of `events.timestamp`.
//!
//! A bound cast to `timestamp` compares through the session time zone, which
//! PostgreSQL cannot evaluate while planning, so the planner opens every
//! chunk of the hypertable and leaves the exclusion to the executor. The plan
//! test counts the chunks a query locks (`temps_test_utils::chunks_locked_by`):
//! the planner locks each chunk it opens, so a locked chunk outside the range
//! means the exclusion moved back to run time. The time zone test pins the
//! results to be the same in a session that is not in UTC.

use std::collections::HashSet;

use chrono::{DateTime, Duration, NaiveTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, Statement,
};
use temps_entities::{events, projects, visitor};
use temps_test_utils::{chunks_locked_by, is_container_runtime_unavailable, TestDatabase};

use super::AnalyticsEventsService;
use crate::types::AggregationLevel;

/// Days of events the fixture writes. `events` has one chunk per day and
/// hash partition, so this is also how many days of chunks exist.
const DAYS: i64 = 12;
/// One event every 30 minutes.
const EVENTS_PER_DAY: i64 = 48;

struct Row {
    at: DateTime<Utc>,
    session: String,
    /// Index into the fixture's visitors.
    visitor: usize,
    page_path: String,
    event_type: &'static str,
    is_crawler: bool,
}

struct Fixture {
    project_id: i32,
    first_day: DateTime<Utc>,
    rows: Vec<Row>,
}

impl Fixture {
    /// A range that starts and ends on an event, crosses midnight in UTC
    /// (00:00) and in `Asia/Kolkata` (18:30 UTC), and touches two days.
    fn range(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        (
            self.first_day + Duration::days(5) + Duration::minutes(16 * 60 + 30),
            self.first_day + Duration::days(6) + Duration::minutes(2 * 60 + 30),
        )
    }

    /// Page views by people, the population of the headline counts.
    fn page_views(&self) -> impl Iterator<Item = &Row> {
        self.rows
            .iter()
            .filter(|row| row.event_type == "page_view" && !row.is_crawler)
    }

    fn page_views_in_range(&self) -> Vec<&Row> {
        let (start, end) = self.range();
        self.page_views()
            .filter(|row| row.at >= start && row.at <= end)
            .collect()
    }

    fn expected(&self, metric: &str) -> i64 {
        let in_range = self.page_views_in_range();
        let count = match metric {
            "page_views" => in_range.len(),
            "visitors" => in_range
                .iter()
                .map(|r| r.visitor)
                .collect::<HashSet<_>>()
                .len(),
            "sessions" => in_range
                .iter()
                .map(|r| &r.session)
                .collect::<HashSet<_>>()
                .len(),
            "paths" => in_range
                .iter()
                .map(|r| &r.page_path)
                .collect::<HashSet<_>>()
                .len(),
            "returning_visitors" => {
                let (start, _) = self.range();
                let seen_before: HashSet<usize> = self
                    .page_views()
                    .filter(|row| row.at < start)
                    .map(|row| row.visitor)
                    .collect();
                in_range
                    .iter()
                    .map(|r| r.visitor)
                    .filter(|visitor| seen_before.contains(visitor))
                    .collect::<HashSet<_>>()
                    .len()
            }
            other => panic!("no expectation for metric {other}"),
        };
        count as i64
    }

    /// Every event in the range: the bucketed series counts all of them.
    fn events_in_range(&self) -> i64 {
        let (start, end) = self.range();
        self.rows
            .iter()
            .filter(|row| row.at >= start && row.at <= end)
            .count() as i64
    }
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

    // Six visitors come back every day; one more per day is only seen that day.
    let mut visitor_ids = Vec::new();
    for index in 0..(6 + DAYS) {
        let row = visitor::ActiveModel {
            visitor_id: Set(format!("range-bounds-{index}")),
            project_id: Set(project.id),
            first_seen: Set(first_day),
            last_seen: Set(first_day),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert visitor");
        visitor_ids.push(row.id);
    }

    let mut rows = Vec::new();
    for day in 0..DAYS {
        for n in 0..EVENTS_PER_DAY {
            rows.push(Row {
                at: first_day + Duration::days(day) + Duration::minutes(30 * n),
                session: format!("session-{day}-{}", n / 8),
                visitor: if n % 8 == 3 {
                    (6 + day) as usize
                } else {
                    (n % 6) as usize
                },
                page_path: format!("/page-{}", n % 3),
                event_type: if n % 4 == 1 {
                    "page_leave"
                } else {
                    "page_view"
                },
                is_crawler: n % 12 == 5,
            });
        }
    }

    let models = rows.iter().map(|row| events::ActiveModel {
        project_id: Set(project.id),
        visitor_id: Set(Some(visitor_ids[row.visitor])),
        session_id: Set(Some(row.session.clone())),
        event_type: Set(row.event_type.to_string()),
        hostname: Set("example.com".to_string()),
        pathname: Set(row.page_path.clone()),
        page_path: Set(row.page_path.clone()),
        href: Set(format!("https://example.com{}", row.page_path)),
        timestamp: Set(row.at),
        is_crawler: Set(row.is_crawler),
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

#[derive(Clone, Copy, Debug)]
enum Query {
    UniqueCount(&'static str),
    Buckets(AggregationLevel),
}

const QUERIES: [Query; 8] = [
    Query::UniqueCount("page_views"),
    Query::UniqueCount("visitors"),
    Query::UniqueCount("sessions"),
    Query::UniqueCount("paths"),
    Query::UniqueCount("returning_visitors"),
    Query::Buckets(AggregationLevel::Events),
    Query::Buckets(AggregationLevel::Sessions),
    Query::Buckets(AggregationLevel::Visitors),
];

/// Runs the query over the fixture's range and returns its headline number:
/// the count, or the total of the buckets.
async fn run(service: &AnalyticsEventsService, fixture: &Fixture, query: Query) -> i64 {
    let (start, end) = fixture.range();
    match query {
        Query::UniqueCount(metric) => {
            service
                .get_unique_counts(
                    start,
                    end,
                    fixture.project_id,
                    None,
                    None,
                    metric.to_string(),
                )
                .await
                .unwrap_or_else(|error| panic!("{query:?} failed: {error}"))
                .count
        }
        Query::Buckets(level) => {
            service
                .get_aggregated_buckets(
                    start,
                    end,
                    fixture.project_id,
                    None,
                    None,
                    level,
                    "1 hour".to_string(),
                )
                .await
                .unwrap_or_else(|error| panic!("{query:?} failed: {error}"))
                .total
        }
    }
}

/// A query over a two-day range must open the chunks of those two days, not
/// every chunk of the hypertable.
#[tokio::test]
async fn range_queries_exclude_chunks_while_planning() {
    let Some(test_db) = database_or_skip("range_queries_exclude_chunks_while_planning").await
    else {
        return;
    };
    let fixture = seed(test_db.connection()).await;
    let (start, end) = fixture.range();

    let session = test_db.single_session().await.expect("one session");
    let service = AnalyticsEventsService::new(session.clone());

    // Returning visitors is left out: it also asks whether a visitor was seen
    // at any time before the range. That look-back has no lower end, so it
    // reads every chunk before the range whatever the type of its bounds,
    // and its bounds are still `timestamp`.
    let bounded = QUERIES
        .into_iter()
        .filter(|query| !matches!(query, Query::UniqueCount("returning_visitors")));
    for query in bounded {
        let (count, locks) = chunks_locked_by(&session, "events", start, end, || {
            run(&service, &fixture, query)
        })
        .await
        .expect("count locked chunks");

        assert!(count > 0, "{query:?} must read something");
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

/// The bounds are instants, so a session in another time zone counts the
/// same rows, also for a range that crosses its local midnight.
#[tokio::test]
async fn range_queries_count_the_same_rows_outside_utc() {
    let Some(test_db) = database_or_skip("range_queries_count_the_same_rows_outside_utc").await
    else {
        return;
    };
    let fixture = seed(test_db.connection()).await;

    let session = test_db.single_session().await.expect("one session");
    session
        .execute_unprepared("SET TIME ZONE 'Asia/Kolkata'")
        .await
        .expect("set time zone");
    let zone = session
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT current_setting('TimeZone') AS zone",
        ))
        .await
        .expect("read time zone")
        .expect("time zone row")
        .try_get::<String>("", "zone")
        .expect("zone column");
    assert_eq!(
        zone, "Asia/Kolkata",
        "the service must run in the session that left UTC"
    );

    let utc = AnalyticsEventsService::new(test_db.connection_arc());
    let kolkata = AnalyticsEventsService::new(session.clone());

    for query in QUERIES {
        let expected = match query {
            Query::UniqueCount(metric) => Some(fixture.expected(metric)),
            Query::Buckets(AggregationLevel::Events) => Some(fixture.events_in_range()),
            // Distinct per bucket, then summed: compared between sessions only.
            Query::Buckets(_) => None,
        };
        let in_utc = run(&utc, &fixture, query).await;
        let in_kolkata = run(&kolkata, &fixture, query).await;

        assert!(
            in_utc > 0,
            "{query:?} must count something for the comparison to mean anything"
        );
        if let Some(expected) = expected {
            assert_eq!(in_utc, expected, "{query:?} in a UTC session");
        }
        assert_eq!(in_kolkata, in_utc, "{query:?} in an Asia/Kolkata session");
    }

    // The fixture separates the metrics: someone seen for the first time in
    // the range is a visitor but not a returning one.
    assert!(fixture.expected("returning_visitors") < fixture.expected("visitors"));
}
