// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Returning visitors: the visitors of a range who were here before it.
//!
//! A visitor of the range is one with a counted page view in it (in the
//! project, and in the environment when one is given). Whether that visitor
//! was here before is read from `visitor.first_seen`, the time the visitor
//! row was first written, which every writer only ever moves earlier. The
//! query therefore reads the range and one row per visitor of it, whatever
//! the age of the installation.
//!
//! It used to ask the events themselves: "does this visitor have a counted
//! page view before the range, anywhere in the retained history". That reads
//! every chunk the retention keeps on each load and was the statement the
//! analytics overview waited for. Both forms agree for a visitor whose
//! earlier visits left a counted page view that is still retained, which is
//! what a returning visitor is. They differ at the edges, each held by a test
//! below that states both answers:
//!
//! - the earlier visit recorded no counted page view (only custom events, or
//!   page views a traffic filter excluded): now returning, before not;
//! - the earlier page views are older than the events retention while the
//!   visitor row is still kept: now returning, before not;
//! - an environment is given and the earlier page views were in another one:
//!   now returning, before not. A visitor id belongs to one host, so this
//!   takes a host that moved between environments, or a cookieless visitor
//!   who opened two environments on the same day;
//! - `first_seen` is later than the visitor's first page view and the range
//!   starts between the two (clocks of two machines that disagree): now not
//!   returning, before returning.
//!
//! A deployment filter is the one case where the two meanings are far apart:
//! "came back to this deployment" is not "was seen before", and a deployment
//! younger than the range would go from no returning visitors to most of
//! them. A request for one deployment therefore keeps the history query,
//! unchanged.
//!
//! The ClickHouse backend (`clickhouse_backend.rs`) keeps the history meaning
//! for every request: it has no visitor rows to read a first-seen time from.
//! The two backends therefore give different counts at the edges above, a
//! known exception to the parity `AnalyticsEvents` asks of them.

use sea_orm::{DatabaseBackend, FromQueryResult, Statement};
use temps_core::UtcDateTime;

use super::{AnalyticsEventsService, EventsError};
use crate::types::UniqueCountsResponse;

/// Returning visitors from the stored first-seen time. Parameters: `$1`
/// project, `$2`/`$3` range, `$4` environment or NULL.
///
/// The bounds are `timestamptz`, so TimescaleDB opens only the chunks of the
/// range while planning. `first_seen` is compared on the visitor row; no
/// index on it is needed. Written as a semi-join so that parallel workers
/// share one scan of the range: as a join against the distinct visitors of
/// the range, every worker repeated that scan.
///
/// `visitor.project_id` repeats what the events already say (ingest resolves
/// a visitor by its id and project, so an event's visitor is one of its own
/// project). It is there for the planner: when most of the project's visitors
/// are in the range it reads the visitor side whole, and this keeps that to
/// the project's visitors instead of those of every project on the host.
const BY_FIRST_SEEN_SQL: &str = r#"
    SELECT COUNT(*)::bigint AS count
    FROM visitor
    WHERE visitor.project_id = $1
      AND visitor.first_seen < $2::timestamptz
      AND EXISTS (
        SELECT 1
        FROM events
        WHERE events.visitor_id = visitor.id
          AND events.project_id = $1
          AND events.timestamp >= $2::timestamptz
          AND events.timestamp <= $3::timestamptz
          AND events.event_type = 'page_view'
          AND events.is_crawler = false
          AND ($4::int IS NULL OR events.environment_id = $4)
      )
"#;

/// Returning visitors from the events: a counted page view in the range and
/// another before it, in the same scope. Parameters: `$1` project, `$2`/`$3`
/// range, `$4` environment or NULL, `$5` deployment or NULL.
///
/// Reads the whole retained history. Kept for a deployment filter only; see
/// the module documentation.
const BY_HISTORY_SQL: &str = r#"
    WITH current_visitors AS (
        SELECT DISTINCT visitor_id
        FROM events
        WHERE project_id = $1
          AND timestamp >= $2::timestamp
          AND timestamp <= $3::timestamp
          AND visitor_id IS NOT NULL
          AND event_type = 'page_view'
          AND is_crawler = false
          AND ($4::int IS NULL OR environment_id = $4)
          AND ($5::int IS NULL OR deployment_id = $5)
    )
    SELECT COUNT(*)::bigint AS count
    FROM current_visitors cv
    WHERE EXISTS (
        SELECT 1
        FROM events previous
        WHERE previous.project_id = $1
          AND previous.visitor_id = cv.visitor_id
          AND previous.timestamp < $2::timestamp
          AND previous.event_type = 'page_view'
          AND previous.is_crawler = false
          AND ($4::int IS NULL OR previous.environment_id = $4)
          AND ($5::int IS NULL OR previous.deployment_id = $5)
    )
"#;

#[derive(FromQueryResult)]
struct ReturningVisitorsResult {
    count: i64,
}

/// The statement that counts the returning visitors of a range.
fn statement(
    start_date: UtcDateTime,
    end_date: UtcDateTime,
    project_id: i32,
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
) -> Statement {
    match deployment_id {
        None => Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            BY_FIRST_SEEN_SQL,
            [
                project_id.into(),
                start_date.into(),
                end_date.into(),
                environment_id.into(),
            ],
        ),
        Some(deployment_id) => Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            BY_HISTORY_SQL,
            [
                project_id.into(),
                start_date.into(),
                end_date.into(),
                environment_id.into(),
                deployment_id.into(),
            ],
        ),
    }
}

impl AnalyticsEventsService {
    /// Visitors with a counted page view in `[start_date, end_date]` who were
    /// here before `start_date`.
    pub(super) async fn count_returning_visitors(
        &self,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> Result<UniqueCountsResponse, EventsError> {
        let result = ReturningVisitorsResult::find_by_statement(statement(
            start_date,
            end_date,
            project_id,
            environment_id,
            deployment_id,
        ))
        .one(self.db.as_ref())
        .await?
        .unwrap_or(ReturningVisitorsResult { count: 0 });

        Ok(UniqueCountsResponse {
            count: result.count,
        })
    }
}

#[cfg(test)]
mod tests {
    //! Each case states two answers: what the history query says (the
    //! meaning before this module) and what the service returns now.

    use std::collections::BTreeMap;
    use std::sync::Arc;

    use chrono::{Duration, SubsecRound, Utc};
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseConnection, DbErr,
        EntityTrait, MockDatabase, Value,
    };
    use temps_entities::upstream_config::UpstreamList;
    use temps_entities::{deployments, environments, events, projects, visitor};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    use super::*;

    /// One project with two environments and a deployment in each, and the
    /// range `[start, end]` the cases ask about.
    struct Site {
        db: Arc<DatabaseConnection>,
        service: AnalyticsEventsService,
        project: i32,
        environment: i32,
        other_environment: i32,
        deployment: i32,
        other_deployment: i32,
        start: UtcDateTime,
        end: UtcDateTime,
        _database: TestDatabase,
    }

    /// An event to record; a counted page view of the site's first
    /// environment and deployment unless a field says otherwise.
    #[derive(Clone, Copy)]
    struct Event {
        event_type: &'static str,
        environment: i32,
        deployment: i32,
        excluded: bool,
    }

    impl Site {
        /// `None` when no container runtime is reachable, so the test skips.
        /// A database that starts but cannot be prepared fails the test: it
        /// must not pass without having asserted anything.
        async fn new() -> Option<Self> {
            let database = match TestDatabase::with_migrations().await {
                Ok(database) => database,
                Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                    println!("SKIPPED: no container runtime, this test asserted NOTHING: {error}");
                    return None;
                }
                Err(error) => panic!("test database setup failed: {error:#}"),
            };
            let db = database.connection_arc();
            let project = insert_project(&db, "returning").await;
            let environment = insert_environment(&db, project, "production").await;
            let other_environment = insert_environment(&db, project, "staging").await;
            let deployment = insert_deployment(&db, project, environment, "first").await;
            let other_deployment =
                insert_deployment(&db, project, other_environment, "second").await;
            // Whole seconds, so a bound and a row written at it are the same instant.
            let end = Utc::now().trunc_subsecs(0);
            Some(Self {
                service: AnalyticsEventsService::new(db.clone()),
                db,
                project,
                environment,
                other_environment,
                deployment,
                other_deployment,
                start: end - Duration::hours(24),
                end,
                _database: database,
            })
        }

        fn page_view(&self) -> Event {
            Event {
                event_type: "page_view",
                environment: self.environment,
                deployment: self.deployment,
                excluded: false,
            }
        }

        async fn visitor(&self, name: &str, first_seen: UtcDateTime) -> i32 {
            visitor_of(&self.db, self.project, name, first_seen).await
        }

        async fn record(&self, visitor: i32, at: UtcDateTime, event: Event) {
            record(&self.db, self.project, visitor, at, event).await;
        }

        /// A visitor first seen at `first_seen`, with a counted page view
        /// then and another inside the range.
        async fn visitor_with_page_views(&self, name: &str, first_seen: UtcDateTime) -> i32 {
            let visitor = self.visitor(name, first_seen).await;
            self.record(visitor, first_seen, self.page_view()).await;
            self.record(visitor, self.end - Duration::hours(1), self.page_view())
                .await;
            visitor
        }

        /// What the service answers.
        async fn returning(&self, environment: Option<i32>, deployment: Option<i32>) -> i64 {
            self.service
                .get_unique_counts(
                    self.start,
                    self.end,
                    self.project,
                    environment,
                    deployment,
                    "returning_visitors".to_string(),
                )
                .await
                .expect("count returning visitors")
                .count
        }

        /// What the events say: the answer before `first_seen` was read.
        async fn by_history(&self, environment: Option<i32>, deployment: Option<i32>) -> i64 {
            by_history(
                &self.db,
                self.project,
                self.start,
                self.end,
                environment,
                deployment,
            )
            .await
        }
    }

    async fn by_history(
        db: &DatabaseConnection,
        project: i32,
        start: UtcDateTime,
        end: UtcDateTime,
        environment: Option<i32>,
        deployment: Option<i32>,
    ) -> i64 {
        ReturningVisitorsResult::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            BY_HISTORY_SQL,
            [
                project.into(),
                start.into(),
                end.into(),
                environment.into(),
                deployment.into(),
            ],
        ))
        .one(db)
        .await
        .expect("run the history query")
        .expect("the history query returns a row")
        .count
    }

    async fn insert_project(db: &DatabaseConnection, slug: &str) -> i32 {
        projects::ActiveModel {
            name: Set(slug.to_string()),
            repo_name: Set(slug.to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            slug: Set(slug.to_string()),
            is_deleted: Set(false),
            is_public_repo: Set(false),
            deleted_at: Set(None),
            last_deployment: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert project")
        .id
    }

    async fn insert_environment(db: &DatabaseConnection, project: i32, slug: &str) -> i32 {
        let slug = format!("{slug}-{project}");
        environments::ActiveModel {
            project_id: Set(project),
            name: Set(slug.clone()),
            slug: Set(slug.clone()),
            subdomain: Set(slug),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            current_deployment_id: Set(None),
            last_deployment: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert environment")
        .id
    }

    async fn insert_deployment(
        db: &DatabaseConnection,
        project: i32,
        environment: i32,
        slug: &str,
    ) -> i32 {
        deployments::ActiveModel {
            project_id: Set(project),
            environment_id: Set(environment),
            slug: Set(format!("{slug}-{project}")),
            state: Set("ready".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert deployment")
        .id
    }

    async fn visitor_of(
        db: &DatabaseConnection,
        project: i32,
        name: &str,
        first_seen: UtcDateTime,
    ) -> i32 {
        visitor::ActiveModel {
            visitor_id: Set(name.to_string()),
            project_id: Set(project),
            first_seen: Set(first_seen),
            last_seen: Set(first_seen),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert visitor")
        .id
    }

    async fn record(
        db: &DatabaseConnection,
        project: i32,
        visitor: i32,
        at: UtcDateTime,
        event: Event,
    ) {
        events::ActiveModel {
            project_id: Set(project),
            environment_id: Set(Some(event.environment)),
            deployment_id: Set(Some(event.deployment)),
            visitor_id: Set(Some(visitor)),
            session_id: Set(Some(format!("session-{visitor}-{}", at.timestamp_micros()))),
            event_type: Set(event.event_type.to_string()),
            hostname: Set("app.example.test".to_string()),
            pathname: Set("/".to_string()),
            page_path: Set("/".to_string()),
            href: Set("https://app.example.test/".to_string()),
            timestamp: Set(at),
            is_crawler: Set(event.excluded),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert event");
    }

    #[tokio::test]
    async fn counts_the_visitor_seen_before_the_range_and_none_of_its_neighbours() {
        let Some(site) = Site::new().await else {
            return;
        };
        let before = site.start - Duration::days(3);
        let inside = site.end - Duration::hours(2);

        site.visitor_with_page_views("returning", before).await;

        // First seen inside the range.
        let new = site.visitor("new", inside).await;
        site.record(new, inside, site.page_view()).await;
        // Seen before, not in the range.
        let lapsed = site.visitor("lapsed", before).await;
        site.record(lapsed, before, site.page_view()).await;
        // Seen before; in the range only an event that is not a page view.
        let clicked = site.visitor("clicked", before).await;
        site.record(clicked, before, site.page_view()).await;
        site.record(
            clicked,
            inside,
            Event {
                event_type: "signup_click",
                ..site.page_view()
            },
        )
        .await;
        // Seen before; in the range only a page view a traffic filter excluded.
        let filtered = site.visitor("filtered", before).await;
        site.record(filtered, before, site.page_view()).await;
        site.record(
            filtered,
            inside,
            Event {
                excluded: true,
                ..site.page_view()
            },
        )
        .await;
        // The same visit in another project.
        let other_project = insert_project(&site.db, "neighbour").await;
        let other_environment = insert_environment(&site.db, other_project, "production").await;
        let other_deployment =
            insert_deployment(&site.db, other_project, other_environment, "first").await;
        let elsewhere = Event {
            event_type: "page_view",
            environment: other_environment,
            deployment: other_deployment,
            excluded: false,
        };
        for name in ["neighbour-a", "neighbour-b"] {
            let visitor = visitor_of(&site.db, other_project, name, before).await;
            for at in [before, inside] {
                record(&site.db, other_project, visitor, at, elsewhere).await;
            }
        }

        assert_eq!(site.by_history(None, None).await, 1);
        assert_eq!(site.returning(None, None).await, 1);
        assert_eq!(site.returning(Some(site.environment), None).await, 1);
        assert_eq!(
            site.returning(Some(site.other_environment), None).await,
            0,
            "nobody has a page view in the other environment"
        );

        let neighbour = site
            .service
            .get_unique_counts(
                site.start,
                site.end,
                other_project,
                None,
                None,
                "returning_visitors".to_string(),
            )
            .await
            .expect("count the other project's returning visitors");
        assert_eq!(neighbour.count, 2);
    }

    #[tokio::test]
    async fn the_range_start_is_exclusive_and_its_end_inclusive_as_before() {
        let Some(site) = Site::new().await else {
            return;
        };

        // First seen exactly when the range starts: not before it.
        let at_start = site.visitor("at-start", site.start).await;
        site.record(at_start, site.start, site.page_view()).await;
        site.record(at_start, site.end - Duration::hours(1), site.page_view())
            .await;
        // First seen one microsecond earlier, and back exactly at the end.
        let just_before = site.start - Duration::microseconds(1);
        let edge = site.visitor("edge", just_before).await;
        site.record(edge, just_before, site.page_view()).await;
        site.record(edge, site.end, site.page_view()).await;
        // Seen before, back one microsecond after the range.
        let late = site.visitor("late", just_before).await;
        site.record(late, just_before, site.page_view()).await;
        site.record(late, site.end + Duration::microseconds(1), site.page_view())
            .await;

        assert_eq!(site.by_history(None, None).await, 1);
        assert_eq!(site.returning(None, None).await, 1);
    }

    #[tokio::test]
    async fn an_earlier_visit_without_a_counted_page_view_now_counts() {
        let Some(site) = Site::new().await else {
            return;
        };
        let before = site.start - Duration::days(2);
        let inside = site.end - Duration::hours(1);

        // Before the range: only a custom event.
        let clicked = site.visitor("clicked-before", before).await;
        site.record(
            clicked,
            before,
            Event {
                event_type: "signup_click",
                ..site.page_view()
            },
        )
        .await;
        site.record(clicked, inside, site.page_view()).await;
        // Before the range: only a page view a traffic filter excluded.
        let filtered = site.visitor("filtered-before", before).await;
        site.record(
            filtered,
            before,
            Event {
                excluded: true,
                ..site.page_view()
            },
        )
        .await;
        site.record(filtered, inside, site.page_view()).await;

        assert_eq!(
            site.by_history(None, None).await,
            0,
            "the events hold no counted page view before the range"
        );
        assert_eq!(
            site.returning(None, None).await,
            2,
            "both visitors were seen before the range"
        );
    }

    #[tokio::test]
    async fn a_visitor_whose_earlier_page_views_expired_still_counts() {
        let Some(site) = Site::new().await else {
            return;
        };

        // The visitor row outlives the events retention: first seen long
        // ago, and the page views of that time are gone.
        let old = site
            .visitor("kept-row", site.start - Duration::days(400))
            .await;
        site.record(old, site.end - Duration::hours(1), site.page_view())
            .await;

        assert_eq!(site.by_history(None, None).await, 0);
        assert_eq!(site.returning(None, None).await, 1);
    }

    #[tokio::test]
    async fn an_environment_filter_counts_a_visitor_first_seen_in_another_environment() {
        let Some(site) = Site::new().await else {
            return;
        };
        let before = site.start - Duration::days(2);

        // Earlier page view in the other environment, back in this one.
        let moved = site.visitor("moved", before).await;
        site.record(
            moved,
            before,
            Event {
                environment: site.other_environment,
                deployment: site.other_deployment,
                ..site.page_view()
            },
        )
        .await;
        site.record(moved, site.end - Duration::hours(1), site.page_view())
            .await;

        // Without a filter both forms agree.
        assert_eq!(site.by_history(None, None).await, 1);
        assert_eq!(site.returning(None, None).await, 1);
        // In this environment the events hold no earlier page view.
        assert_eq!(site.by_history(Some(site.environment), None).await, 0);
        assert_eq!(site.returning(Some(site.environment), None).await, 1);
        // The other environment has no visitor in the range either way.
        assert_eq!(site.by_history(Some(site.other_environment), None).await, 0);
        assert_eq!(site.returning(Some(site.other_environment), None).await, 0);
    }

    #[tokio::test]
    async fn a_first_seen_later_than_the_first_page_view_hides_the_visitor() {
        let Some(site) = Site::new().await else {
            return;
        };

        // Two clocks that disagree: the page view is stamped before the
        // range, the visitor row after it started.
        let skewed = site
            .visitor("skewed", site.start + Duration::seconds(2))
            .await;
        site.record(skewed, site.start - Duration::seconds(1), site.page_view())
            .await;
        site.record(skewed, site.end - Duration::hours(1), site.page_view())
            .await;

        assert_eq!(site.by_history(None, None).await, 1);
        assert_eq!(site.returning(None, None).await, 0);
    }

    #[tokio::test]
    async fn a_deployment_filter_still_asks_the_events() {
        let Some(site) = Site::new().await else {
            return;
        };
        let before = site.start - Duration::days(2);
        let inside = site.end - Duration::hours(1);

        // Came back to the same deployment.
        site.visitor_with_page_views("same-deployment", before)
            .await;
        // Seen before on the other deployment, in the range on this one.
        let moved = site.visitor("new-to-this-deployment", before).await;
        site.record(
            moved,
            before,
            Event {
                deployment: site.other_deployment,
                ..site.page_view()
            },
        )
        .await;
        site.record(moved, inside, site.page_view()).await;

        let deployment = Some(site.deployment);
        assert_eq!(site.by_history(None, deployment).await, 1);
        assert_eq!(
            site.returning(None, deployment).await,
            1,
            "only one visitor came back to this deployment"
        );
        assert_eq!(site.returning(Some(site.environment), deployment).await, 1);
        assert_eq!(
            site.returning(None, None).await,
            2,
            "both were seen before the range"
        );
        assert_eq!(site.returning(None, Some(site.other_deployment)).await, 0);
    }

    #[tokio::test]
    async fn a_visitor_created_again_after_its_row_was_deleted_is_new() {
        let Some(site) = Site::new().await else {
            return;
        };
        let before = site.start - Duration::days(5);

        // The visitor retention deletes the row; its events stay, detached.
        let expired = site.visitor("same-cookie", before).await;
        site.record(expired, before, site.page_view()).await;
        visitor::Entity::delete_by_id(expired)
            .exec(site.db.as_ref())
            .await
            .expect("delete the visitor row");
        // The same browser comes back and gets a new row.
        let inside = site.end - Duration::hours(1);
        let again = site.visitor("same-cookie", inside).await;
        site.record(again, inside, site.page_view()).await;

        assert_eq!(site.by_history(None, None).await, 0);
        assert_eq!(site.returning(None, None).await, 0);
    }

    /// The chunks of `events` named in the plan of `statement`.
    async fn chunks_in_plan(db: &DatabaseConnection, statement: Statement) -> Vec<String> {
        let explain = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!("EXPLAIN {}", statement.sql),
            statement.values.map(|values| values.0).unwrap_or_default(),
        );
        let plan: Vec<String> = db
            .query_all(explain)
            .await
            .expect("explain the statement")
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).expect("plan line"))
            .collect();
        let mut chunks: Vec<String> = plan
            .iter()
            .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')))
            .filter(|word| word.starts_with("_hyper_") && word.ends_with("_chunk"))
            .map(str::to_string)
            .collect();
        chunks.sort();
        chunks.dedup();
        chunks
    }

    #[tokio::test]
    async fn reads_only_the_chunks_of_the_range() {
        let Some(site) = Site::new().await else {
            return;
        };

        // Twelve days of history, one chunk a day or more.
        for day in 1..=12 {
            let at = site.end - Duration::days(day) - Duration::hours(1);
            let visitor = site.visitor(&format!("day-{day}"), at).await;
            site.record(visitor, at, site.page_view()).await;
            site.record(visitor, site.end - Duration::minutes(day), site.page_view())
                .await;
        }
        assert_eq!(site.returning(None, None).await, 12);

        let outside_the_range: Vec<String> = site
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT chunk_name::text FROM timescaledb_information.chunks \
                 WHERE hypertable_name = 'events' AND hypertable_schema = current_schema() \
                   AND (range_end <= $1 OR range_start > $2)",
                [site.start.into(), site.end.into()],
            ))
            .await
            .expect("list the chunks outside the range")
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).expect("chunk name"))
            .collect();
        assert!(
            outside_the_range.len() >= 10,
            "the fixture must leave history outside the range, found {} chunks",
            outside_the_range.len()
        );

        let read = chunks_in_plan(
            &site.db,
            statement(site.start, site.end, site.project, None, None),
        )
        .await;
        assert!(!read.is_empty(), "the plan names the chunks it reads");
        let strays: Vec<&String> = read
            .iter()
            .filter(|chunk| outside_the_range.contains(chunk))
            .collect();
        assert!(
            strays.is_empty(),
            "the returning-visitors query opened {} chunks outside its range: {strays:?}",
            strays.len()
        );

        // The history query opens them, which is what this check must catch.
        let history = chunks_in_plan(
            &site.db,
            statement(
                site.start,
                site.end,
                site.project,
                None,
                Some(site.deployment),
            ),
        )
        .await;
        assert!(
            history
                .iter()
                .any(|chunk| outside_the_range.contains(chunk)),
            "the history query is expected to read chunks outside the range"
        );
    }

    fn at(hour: u32) -> UtcDateTime {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 6, 1, hour, 0, 0)
            .single()
            .expect("a valid instant")
    }

    #[test]
    fn a_deployment_filter_selects_the_history_query() {
        let by_first_seen = statement(at(0), at(12), 7, Some(3), None);
        assert_eq!(by_first_seen.sql, BY_FIRST_SEEN_SQL);
        assert_eq!(
            by_first_seen.values.map(|values| values.0),
            Some(vec![
                Value::from(7),
                Value::from(at(0)),
                Value::from(at(12)),
                Value::from(Some(3)),
            ])
        );

        let by_history = statement(at(0), at(12), 7, None, Some(9));
        assert_eq!(by_history.sql, BY_HISTORY_SQL);
        assert_eq!(
            by_history.values.map(|values| values.0),
            Some(vec![
                Value::from(7),
                Value::from(at(0)),
                Value::from(at(12)),
                Value::from(None::<i32>),
                Value::from(9),
            ])
        );
    }

    #[tokio::test]
    async fn returns_the_count_the_database_reports() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![BTreeMap::from([("count", Value::BigInt(Some(42)))])]])
                .into_connection(),
        );
        let service = AnalyticsEventsService::new(db);

        let counted = service
            .get_unique_counts(
                at(0),
                at(12),
                7,
                None,
                None,
                "returning_visitors".to_string(),
            )
            .await
            .expect("count returning visitors");

        assert_eq!(counted.count, 42);
    }

    #[tokio::test]
    async fn no_row_is_no_returning_visitor() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<BTreeMap<&str, Value>>::new()])
                .into_connection(),
        );
        let service = AnalyticsEventsService::new(db);

        let counted = service
            .get_unique_counts(
                at(0),
                at(12),
                7,
                Some(3),
                None,
                "returning_visitors".to_string(),
            )
            .await
            .expect("count returning visitors");

        assert_eq!(counted.count, 0);
    }

    #[tokio::test]
    async fn a_database_error_is_returned_not_counted_as_zero() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection reset".to_string())])
                .into_connection(),
        );
        let service = AnalyticsEventsService::new(db);

        let error = service
            .get_unique_counts(
                at(0),
                at(12),
                7,
                None,
                None,
                "returning_visitors".to_string(),
            )
            .await
            .expect_err("the query failed");

        assert!(
            matches!(&error, EventsError::Database(DbErr::Custom(reason)) if reason == "connection reset"),
            "unexpected error: {error:?}"
        );
    }
}
