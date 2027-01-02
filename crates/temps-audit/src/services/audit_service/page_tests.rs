// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The audit log page and the indexes it is read through:
//! `idx_audit_logs_audit_date_id` for every event and
//! `idx_audit_logs_user_audit_date_id` for one user's, both built after boot
//! by `temps_schema::run_post_migration_indexes`.

use super::*;
use chrono::{Duration, TimeZone};
use sea_orm::QueryTrait;
use temps_geo::geoip_service::{GeoIpService, MockGeoIpService};

const PAGE_INDEX: &str = "idx_audit_logs_audit_date_id";
const USER_INDEX: &str = "idx_audit_logs_user_audit_date_id";

/// Events of the fixture's quiet user: one row in 400, less the third of
/// them no user caused.
const QUIET_USER_EVENTS: f64 = 50.0;

/// Rows in the fixture: enough that PostgreSQL plans for a table, not a page.
const HISTORY: i32 = 30_000;

/// Fixture rows that share each `audit_date`, so every page boundary falls
/// inside a tie and only `id` decides the order there.
const TIE: i32 = 7;

fn no_filter() -> AuditLogFilter<'static> {
    AuditLogFilter {
        action: None,
        resource_id: None,
        user_id: None,
        from: None,
        to: None,
        limit: 20,
        offset: 0,
    }
}

fn newest() -> UtcDateTime {
    Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0)
        .single()
        .expect("a valid fixture date")
}

/// A database with its migrations applied and the fixture history written,
/// but without the post-migration indexes: the state an existing
/// installation is in when it upgrades. `None` without a database.
async fn history() -> Option<(temps_test_utils::TestDatabase, Arc<DbConnection>)> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping audit page index test: database unavailable");
        return None;
    }
    let test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .expect("a migrated test database");
    let db = test.connection_arc();
    // Two actors and events no user caused; five operations; `TIE` rows per
    // timestamp, one second apart, newest at `newest()`.
    db.execute_unprepared(&format!(
        r#"INSERT INTO users (id, name, email, email_verified, mfa_enabled, created_at, updated_at) VALUES
 (9001, 'Busy', 'busy@example.test', true, false, now(), now()),
 (9002, 'Quiet', 'quiet@example.test', true, false, now(), now());
 INSERT INTO audit_logs (user_id, user_agent, operation_type, audit_date, created_at, data)
 SELECT CASE WHEN n % 3 = 0 THEN NULL WHEN n % 400 = 1 THEN 9002 ELSE 9001 END,
        'fixture',
        (ARRAY['PROJECT_CREATED','PROJECT_UPDATED','ENV_VAR_UPDATED','LOGIN_SUCCESS','DOMAIN_DELETED'])[1 + n % 5],
        timestamptz '2026-06-01 12:00:00+00' - ((({HISTORY} - n) / {TIE}) * interval '1 second'),
        now(),
        '{{}}'
 FROM generate_series(1, {HISTORY}) n;
 ANALYZE audit_logs;"#
    ))
    .await
    .expect("the fixture history");
    Some((test, db))
}

fn service(db: &Arc<DbConnection>) -> AuditService {
    let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
    let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
    AuditService::new(db.clone(), ip_service)
}

/// Every read the console and the user page make of the fixture, by name.
fn reads() -> Vec<(&'static str, AuditLogFilter<'static>)> {
    let window = |hours: i64| AuditLogFilter {
        from: Some(newest() - Duration::hours(hours)),
        to: Some(newest()),
        ..no_filter()
    };
    vec![
        ("first page", no_filter()),
        (
            "second page",
            AuditLogFilter {
                offset: 20,
                ..no_filter()
            },
        ),
        (
            "a page that starts inside a tie",
            AuditLogFilter {
                offset: 3,
                ..no_filter()
            },
        ),
        (
            "a hundred rows",
            AuditLogFilter {
                limit: 100,
                ..no_filter()
            },
        ),
        (
            "the last, short page",
            AuditLogFilter {
                offset: HISTORY - 5,
                ..no_filter()
            },
        ),
        (
            "past the end",
            AuditLogFilter {
                offset: HISTORY + 40,
                ..no_filter()
            },
        ),
        ("the last hour", window(1)),
        (
            "the last hour, third page",
            AuditLogFilter {
                offset: 40,
                ..window(1)
            },
        ),
        (
            "a window that ends before the newest events",
            AuditLogFilter {
                from: Some(newest() - Duration::minutes(50)),
                to: Some(newest() - Duration::minutes(40)),
                ..no_filter()
            },
        ),
        (
            "a window with nothing in it",
            AuditLogFilter {
                from: Some(newest() + Duration::hours(1)),
                to: Some(newest() + Duration::hours(2)),
                ..no_filter()
            },
        ),
        (
            "one operation",
            AuditLogFilter {
                action: Some("LOGIN_SUCCESS"),
                ..no_filter()
            },
        ),
        (
            "part of an operation name",
            AuditLogFilter {
                action: Some("PROJECT_"),
                ..no_filter()
            },
        ),
        (
            "an operation nothing has",
            AuditLogFilter {
                action: Some("NO_SUCH_OPERATION"),
                ..no_filter()
            },
        ),
        (
            "a busy user",
            AuditLogFilter {
                user_id: Some(9001),
                ..no_filter()
            },
        ),
        (
            "a quiet user, second page",
            AuditLogFilter {
                user_id: Some(9002),
                offset: 20,
                ..no_filter()
            },
        ),
        (
            "a user without events",
            AuditLogFilter {
                user_id: Some(424_242),
                ..no_filter()
            },
        ),
        (
            "a user's last login",
            AuditLogFilter {
                action: Some("LOGIN_SUCCESS"),
                user_id: Some(9001),
                limit: 1,
                ..no_filter()
            },
        ),
        (
            "an operation by a user in the last hour",
            AuditLogFilter {
                action: Some("ENV_VAR_UPDATED"),
                user_id: Some(9001),
                ..window(1)
            },
        ),
    ]
}

/// What a read must return, worked out here from every row rather than by
/// the database: the filters, newest first, `id` breaking ties, one page.
fn expected(rows: &[audit_logs::Model], filter: &AuditLogFilter<'_>) -> Vec<i32> {
    let mut matching: Vec<&audit_logs::Model> = rows
        .iter()
        .filter(|row| {
            filter
                .action
                .is_none_or(|action| row.operation_type.contains(action))
                && filter.user_id.is_none_or(|user| row.user_id == Some(user))
                && filter.from.is_none_or(|from| row.audit_date >= from)
                && filter.to.is_none_or(|to| row.audit_date <= to)
        })
        .collect();
    matching.sort_by_key(|row| std::cmp::Reverse((row.audit_date, row.id)));
    matching
        .into_iter()
        .skip(filter.offset as usize)
        .take(filter.limit as usize)
        .map(|row| row.id)
        .collect()
}

async fn page(service: &AuditService, filter: AuditLogFilter<'_>) -> Vec<i32> {
    service
        .filter_audit_logs(filter)
        .await
        .expect("the audit page")
        .into_iter()
        .map(|row| row.log.id)
        .collect()
}

async fn index_is_valid(db: &DbConnection, index: &str) -> Option<bool> {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT indisvalid AS valid FROM pg_index WHERE indexrelid = to_regclass($1)",
        [index.into()],
    ))
    .await
    .expect("the index catalog")
    .map(|row| row.try_get("", "valid").expect("indisvalid"))
}

/// The plan PostgreSQL runs for the page statement, with what it did.
async fn plan(db: &DbConnection, filter: &AuditLogFilter<'_>) -> serde_json::Value {
    let mut statement = audit_page_select(filter, None).build(DatabaseBackend::Postgres);
    statement.sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", statement.sql);
    let row = db
        .query_one(statement)
        .await
        .expect("the page plan")
        .expect("one plan row");
    let plan: serde_json::Value = row.try_get("", "QUERY PLAN").expect("a JSON plan");
    plan[0]["Plan"].clone()
}

fn nodes<'a>(node: &'a serde_json::Value, found: &mut Vec<&'a serde_json::Value>) {
    found.push(node);
    for child in node["Plans"].as_array().into_iter().flatten() {
        nodes(child, found);
    }
}

/// The audit rows a plan read: the ones it returned plus the ones a filter
/// rejected, over every scan of `audit_logs`.
fn audit_rows_read(plan: &serde_json::Value) -> f64 {
    let mut all = Vec::new();
    nodes(plan, &mut all);
    all.into_iter()
        .filter(|node| node["Relation Name"] == "audit_logs")
        .map(|node| {
            (node["Actual Rows"].as_f64().unwrap_or(0.0)
                + node["Rows Removed by Filter"].as_f64().unwrap_or(0.0))
                * node["Actual Loops"].as_f64().unwrap_or(0.0)
        })
        .sum()
}

fn sorts(plan: &serde_json::Value) -> bool {
    let mut all = Vec::new();
    nodes(plan, &mut all);
    all.into_iter().any(|node| {
        node["Node Type"]
            .as_str()
            .is_some_and(|kind| kind.contains("Sort"))
    })
}

/// Whether the plan walks `index` from its newest entry, which is what lets
/// it stop at the end of the page.
fn reads_backward(plan: &serde_json::Value, index: &str) -> bool {
    let mut all = Vec::new();
    nodes(plan, &mut all);
    all.into_iter().any(|node| {
        node["Index Name"] == index
            && node["Scan Direction"] == "Backward"
            && node["Node Type"] == "Index Scan"
    })
}

fn reads_page_index_backward(plan: &serde_json::Value) -> bool {
    reads_backward(plan, PAGE_INDEX)
}

#[test]
fn the_page_statement_orders_by_the_indexed_columns() {
    // No database needed: the statement the page index serves is the one the
    // service sends. A different order here puts the sort back.
    let statement = audit_page_select(
        &AuditLogFilter {
            action: Some("LOGIN"),
            user_id: Some(7),
            from: Some(newest() - Duration::hours(24)),
            to: Some(newest()),
            limit: 20,
            offset: 40,
            resource_id: None,
        },
        None,
    )
    .build(DatabaseBackend::Postgres);
    let from = statement
        .sql
        .find(r#" FROM "audit_logs""#)
        .expect("the page reads audit_logs");
    assert_eq!(
        &statement.sql[from..],
        r#" FROM "audit_logs" LEFT JOIN "users" ON "audit_logs"."user_id" = "users"."id" LEFT JOIN "ip_geolocations" ON "audit_logs"."ip_address_id" = "ip_geolocations"."id" WHERE "audit_logs"."operation_type" LIKE $1 AND "audit_logs"."user_id" = $2 AND "audit_logs"."audit_date" >= $3 AND "audit_logs"."audit_date" <= $4 ORDER BY "audit_logs"."audit_date" DESC, "audit_logs"."id" DESC LIMIT $5 OFFSET $6"#
    );

    let unfiltered = audit_page_select(&no_filter(), None).build(DatabaseBackend::Postgres);
    assert!(
        unfiltered.sql.ends_with(
            r#" FROM "audit_logs" LEFT JOIN "users" ON "audit_logs"."user_id" = "users"."id" LEFT JOIN "ip_geolocations" ON "audit_logs"."ip_address_id" = "ip_geolocations"."id" ORDER BY "audit_logs"."audit_date" DESC, "audit_logs"."id" DESC LIMIT $1 OFFSET $2"#
        ),
        "{}",
        unfiltered.sql
    );

    // A resource's page is already resolved to ids, and read whole.
    let resolved = audit_page_select(
        &AuditLogFilter {
            offset: 40,
            ..no_filter()
        },
        Some(vec![3, 2, 1]),
    )
    .build(DatabaseBackend::Postgres);
    assert!(
        resolved.sql.ends_with(
            r#" WHERE "audit_logs"."id" IN ($1, $2, $3) ORDER BY "audit_logs"."audit_date" DESC, "audit_logs"."id" DESC LIMIT $4 OFFSET $5"#
        ),
        "{}",
        resolved.sql
    );
    assert_eq!(
        resolved.values.expect("bound values").0[4],
        sea_orm::Value::BigUnsigned(Some(0))
    );
}

#[tokio::test]
async fn every_audit_read_returns_the_same_rows_in_the_same_order_once_the_index_is_built() {
    let Some((mut test, db)) = history().await else {
        return;
    };
    let service = service(&db);
    let rows = audit_logs::Entity::find()
        .all(db.as_ref())
        .await
        .expect("every fixture row");
    assert_eq!(rows.len(), HISTORY as usize);

    // An upgraded installation serves the page before the indexes exist.
    assert_eq!(index_is_valid(db.as_ref(), PAGE_INDEX).await, None);
    assert_eq!(index_is_valid(db.as_ref(), USER_INDEX).await, None);
    let mut before = Vec::new();
    for (name, filter) in reads() {
        let ids = page(&service, filter).await;
        assert_eq!(ids, expected(&rows, &filter), "{name}, without the indexes");
        before.push(ids);
    }

    // Built over the existing history, as after an upgrade.
    temps_schema::run_post_migration_indexes(db.as_ref())
        .await
        .expect("the post-migration indexes");
    assert_eq!(index_is_valid(db.as_ref(), PAGE_INDEX).await, Some(true));
    assert_eq!(index_is_valid(db.as_ref(), USER_INDEX).await, Some(true));

    for ((name, filter), before) in reads().into_iter().zip(before) {
        let ids = page(&service, filter).await;
        assert_eq!(ids, before, "{name}, with the indexes");
    }

    // The first page is entirely inside ties: the newest timestamp is shared
    // by `TIE` rows, and `id` orders them.
    let first = page(&service, no_filter()).await;
    let newest_ids: Vec<i32> = rows
        .iter()
        .filter(|row| row.audit_date == newest())
        .map(|row| row.id)
        .collect();
    assert_eq!(newest_ids.len(), TIE as usize);
    let mut newest_first = newest_ids.clone();
    newest_first.sort_unstable_by_key(|id| std::cmp::Reverse(*id));
    assert_eq!(&first[..TIE as usize], newest_first.as_slice());

    test.cleanup().await;
}

#[tokio::test]
async fn the_audit_page_reads_only_its_rows_through_the_index() {
    let Some((mut test, db)) = history().await else {
        return;
    };

    // Without the index the first page reads the whole history and sorts it.
    let unindexed = plan(db.as_ref(), &no_filter()).await;
    assert!(
        audit_rows_read(&unindexed) >= f64::from(HISTORY) * 0.9,
        "{unindexed}"
    );
    assert!(sorts(&unindexed), "{unindexed}");

    temps_schema::run_post_migration_indexes(db.as_ref())
        .await
        .expect("the post-migration indexes");
    db.execute_unprepared("ANALYZE audit_logs")
        .await
        .expect("fresh statistics");

    // The first page, and a later one: the rows returned and skipped, no sort.
    for (offset, most) in [(0, 20.0), (200, 220.0)] {
        let filter = AuditLogFilter {
            offset,
            ..no_filter()
        };
        let page = plan(db.as_ref(), &filter).await;
        assert!(reads_page_index_backward(&page), "offset {offset}: {page}");
        assert!(!sorts(&page), "offset {offset}: {page}");
        assert!(
            audit_rows_read(&page) <= most,
            "offset {offset} read {} audit rows: {page}",
            audit_rows_read(&page)
        );
    }

    // A time window (the console's default view) is a range of the index:
    // it starts at the window's end and never reads outside it.
    let window = AuditLogFilter {
        from: Some(newest() - Duration::minutes(50)),
        to: Some(newest() - Duration::minutes(40)),
        ..no_filter()
    };
    let windowed = plan(db.as_ref(), &window).await;
    assert!(reads_page_index_backward(&windowed), "{windowed}");
    assert!(!sorts(&windowed), "{windowed}");
    assert!(audit_rows_read(&windowed) <= 20.0, "{windowed}");

    // An operation filter has no index of its own: it walks the page index
    // and stops at a full page. One row in five is a login.
    let operation = plan(
        db.as_ref(),
        &AuditLogFilter {
            action: Some("LOGIN_SUCCESS"),
            ..no_filter()
        },
    )
    .await;
    assert!(reads_page_index_backward(&operation), "{operation}");
    assert!(
        audit_rows_read(&operation) <= 400.0,
        "the operation filter read {} audit rows: {operation}",
        audit_rows_read(&operation)
    );

    test.cleanup().await;
}

#[tokio::test]
async fn one_users_audit_reads_never_leave_that_users_events() {
    let Some((mut test, db)) = history().await else {
        return;
    };
    temps_schema::run_post_migration_indexes(db.as_ref())
        .await
        .expect("the post-migration indexes");
    db.execute_unprepared("ANALYZE audit_logs")
        .await
        .expect("fresh statistics");
    let user = |user_id: i32| AuditLogFilter {
        user_id: Some(user_id),
        ..no_filter()
    };

    // A busy user's page is the newest end of their own events.
    let busy = plan(db.as_ref(), &user(9001)).await;
    assert!(reads_backward(&busy, USER_INDEX), "{busy}");
    assert!(!sorts(&busy), "{busy}");
    assert!(audit_rows_read(&busy) <= 20.0, "{busy}");

    // The reads that used to walk the whole history looking for a page that
    // is not there: a user with fewer events left than a page, one with
    // none, and a filter none of the user's events pass. Each is bounded by
    // that user's events, whatever everyone else did.
    for (name, filter, most) in [
        (
            "the quiet user's last page",
            AuditLogFilter {
                offset: 40,
                ..user(9002)
            },
            QUIET_USER_EVENTS,
        ),
        (
            "the quiet user's recent activity",
            AuditLogFilter {
                limit: 100,
                ..user(9002)
            },
            QUIET_USER_EVENTS,
        ),
        ("a user without events", user(424_242), 0.0),
        (
            "failed logins of a user who has none",
            AuditLogFilter {
                action: Some("LOGIN_FAILURE"),
                limit: 100,
                ..user(9002)
            },
            QUIET_USER_EVENTS,
        ),
        (
            "the busy user's last login",
            AuditLogFilter {
                action: Some("LOGIN_SUCCESS"),
                limit: 1,
                ..user(9001)
            },
            // One of the busy user's newest handful of events is a login.
            40.0,
        ),
    ] {
        let read = plan(db.as_ref(), &filter).await;
        assert!(
            audit_rows_read(&read) <= most,
            "{name} read {} audit rows: {read}",
            audit_rows_read(&read)
        );
    }

    test.cleanup().await;
}

#[tokio::test]
async fn an_invalid_page_index_left_by_a_failed_build_is_replaced() {
    let Some((mut test, db)) = history().await else {
        return;
    };
    // What a concurrent build leaves behind when it fails midway: an index of
    // that name which PostgreSQL never reads. `IF NOT EXISTS` alone would
    // accept it as the finished index.
    db.execute_unprepared(
        "CREATE FUNCTION fail_page_index(integer) RETURNS integer \
         IMMUTABLE LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'intentional index build failure'; END $$; \
         CREATE TABLE invalid_page_index_fixture(id integer); \
         INSERT INTO invalid_page_index_fixture VALUES (1);",
    )
    .await
    .expect("the failing fixture");
    let failed = db
        .execute_unprepared(&format!(
            "CREATE INDEX CONCURRENTLY {PAGE_INDEX} \
             ON invalid_page_index_fixture (fail_page_index(id))"
        ))
        .await;
    assert!(failed.is_err());
    assert_eq!(index_is_valid(db.as_ref(), PAGE_INDEX).await, Some(false));

    // Meanwhile the page answers as it did before the index existed.
    let service = service(&db);
    let rows = audit_logs::Entity::find()
        .all(db.as_ref())
        .await
        .expect("every fixture row");
    assert_eq!(
        page(&service, no_filter()).await,
        expected(&rows, &no_filter())
    );

    temps_schema::run_post_migration_indexes(db.as_ref())
        .await
        .expect("the post-migration indexes");
    assert_eq!(index_is_valid(db.as_ref(), PAGE_INDEX).await, Some(true));
    let definition: String = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_get_indexdef(to_regclass($1)) AS definition",
            [PAGE_INDEX.into()],
        ))
        .await
        .expect("the index definition")
        .expect("one row")
        .try_get("", "definition")
        .expect("a definition");
    // PostgreSQL prints the table with its schema, which differs per test.
    assert!(
        definition.ends_with(".audit_logs USING btree (audit_date, id)"),
        "{definition}"
    );
    let rebuilt = plan(db.as_ref(), &no_filter()).await;
    assert!(reads_page_index_backward(&rebuilt), "{rebuilt}");
    assert_eq!(
        page(&service, no_filter()).await,
        expected(&rows, &no_filter())
    );

    test.cleanup().await;
}

#[tokio::test]
async fn the_page_index_is_not_built_without_the_per_user_index() {
    let Some((mut test, db)) = history().await else {
        return;
    };
    let service = service(&db);
    let rows = audit_logs::Entity::find()
        .all(db.as_ref())
        .await
        .expect("every fixture row");
    // Something that keeps the per-user index from being built: a relation
    // that already holds its name, which `IF NOT EXISTS` accepts as done.
    db.execute_unprepared(&format!("CREATE TABLE {USER_INDEX} (id integer)"))
        .await
        .expect("a relation in the way of the per-user index");

    let outcome = temps_schema::run_post_migration_indexes(db.as_ref()).await;

    // The page index alone is slower than no index for a user with nothing
    // recent, so it is left unbuilt and reported, for the caller to retry.
    let error = outcome.expect_err("the step reports the index it did not build");
    let report = format!("{error:?}");
    assert!(report.contains(PAGE_INDEX), "{report}");
    assert!(report.contains(USER_INDEX), "{report}");
    assert_eq!(index_is_valid(db.as_ref(), USER_INDEX).await, None);
    assert_eq!(index_is_valid(db.as_ref(), PAGE_INDEX).await, None);
    assert_eq!(
        page(&service, no_filter()).await,
        expected(&rows, &no_filter())
    );

    // Once the per-user index can be built, the next run builds both.
    db.execute_unprepared(&format!("DROP TABLE {USER_INDEX}"))
        .await
        .expect("the way cleared");
    temps_schema::run_post_migration_indexes(db.as_ref())
        .await
        .expect("the post-migration indexes");
    assert_eq!(index_is_valid(db.as_ref(), USER_INDEX).await, Some(true));
    assert_eq!(index_is_valid(db.as_ref(), PAGE_INDEX).await, Some(true));

    test.cleanup().await;
}
