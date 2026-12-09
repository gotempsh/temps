// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sea_orm::{ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

use super::*;
use crate::services::group_workflow::tests::create_project;

async fn database(test: &str) -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping {test}: {error}");
            None
        }
        Err(error) => panic!("{test} database setup failed: {error}"),
    }
}

/// A connection to the test schema that counts the statements it runs.
async fn counting_connection(
    test_db: &TestDatabase,
) -> (Arc<DatabaseConnection>, Arc<AtomicUsize>) {
    let mut db = Database::connect(test_db.database_url.as_str())
        .await
        .expect("connect to the test schema");
    let statements = Arc::new(AtomicUsize::new(0));
    let counter = statements.clone();
    db.set_metric_callback(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (Arc::new(db), statements)
}

fn sdk_id(n: usize) -> String {
    format!("{n:032x}")
}

fn event(project_id: i32, kind: &str, n: usize) -> CreateErrorEventData {
    CreateErrorEventData {
        source: Some("sentry".to_string()),
        exception_type: Some(kind.to_string()),
        exception_value: Some(format!("{kind} in checkout")),
        raw_sentry_event: Some(serde_json::json!({ "event_id": sdk_id(n) })),
        project_id,
        ..Default::default()
    }
}

fn prepared(service: &ErrorIngestionService, data: CreateErrorEventData) -> PreparedEvent {
    let (fingerprint, previous_fingerprint) = service.generate_fingerprint_versions(&data);
    PreparedEvent {
        data,
        fingerprint,
        previous_fingerprint,
    }
}

fn batch(service: &ErrorIngestionService, events: Vec<CreateErrorEventData>) -> Vec<PreparedEvent> {
    events
        .into_iter()
        .map(|data| prepared(service, data))
        .collect()
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> i64 {
    db.query_one(Statement::from_string(
        DatabaseBackend::Postgres,
        sql.to_string(),
    ))
    .await
    .expect("query")
    .expect("a row")
    .try_get_by_index(0)
    .expect("an integer")
}

async fn total_count(db: &DatabaseConnection, group_id: i32) -> i64 {
    scalar(
        db,
        &format!("SELECT total_count::int8 FROM error_groups WHERE id = {group_id}"),
    )
    .await
}

fn stored(results: &BatchResults, index: usize) -> &IngestedError {
    results[index].as_ref().expect("stored")
}

const KINDS: [&str; 3] = ["TypeError", "RangeError", "SyntaxError"];

/// Storing a batch takes the same statements for 50 events as for 200:
/// nothing in it runs once per event when its groups are open.
#[tokio::test]
async fn a_batch_runs_as_many_statements_for_200_events_as_for_50() {
    let Some(test_db) = database("batch statement count test").await else {
        return;
    };
    let project_id = create_project(test_db.db.as_ref()).await;
    let (db, statements) = counting_connection(&test_db).await;
    let service = ErrorIngestionService::new(db.clone());
    // The groups exist and the chunk is warm (every hash partition of it
    // created) before anything is counted.
    let first = (0..3).map(|n| event(project_id, KINDS[n], n + 1)).collect();
    service
        .process_batch(batch(&service, first))
        .await
        .expect("seed the groups");
    let warm = (3..40)
        .map(|n| event(project_id, KINDS[n % 3], n + 1))
        .collect();
    service
        .process_batch(batch(&service, warm))
        .await
        .expect("warm the chunk");

    let mut next = 100;
    let mut measure = |size: usize| {
        let events: Vec<_> = (0..size)
            .map(|n| event(project_id, KINDS[n % 3], next + n))
            .collect();
        next += size;
        batch(&service, events)
    };
    let fifty = measure(50);
    let two_hundred = measure(200);

    statements.store(0, Ordering::SeqCst);
    let results = service.process_batch(fifty).await.expect("store 50");
    let for_fifty = statements.swap(0, Ordering::SeqCst);
    assert!(results
        .iter()
        .all(|result| result.as_ref().is_ok_and(|r| r.inserted)));

    let results = service.process_batch(two_hundred).await.expect("store 200");
    let for_two_hundred = statements.load(Ordering::SeqCst);
    assert!(results
        .iter()
        .all(|result| result.as_ref().is_ok_and(|r| r.inserted)));

    // 50 rows are inserted as 32 + 16 + 2, 200 as 64 * 3 + 8: the rest
    // is the same.
    assert_eq!(
        for_two_hundred,
        for_fifty + 1,
        "statements for 50 events: {for_fifty}, for 200: {for_two_hundred}"
    );
    assert!(for_fifty <= 15, "a batch ran {for_fifty} statements");
    let events = scalar(
        db.as_ref(),
        &format!("SELECT count(*) FROM error_events WHERE project_id = {project_id}"),
    )
    .await;
    assert_eq!(events, 290);
    let counted = scalar(
        db.as_ref(),
        &format!("SELECT sum(total_count)::int8 FROM error_groups WHERE project_id = {project_id}"),
    )
    .await;
    assert_eq!(counted, 290);
}

/// A batch recognises an event already stored and a repeat of one of its
/// own events, creates a new group once for all the events that need it,
/// and refuses a repeat whose scope differs from the first occurrence.
#[tokio::test]
async fn a_batch_deduplicates_and_creates_each_new_group_once() {
    let Some(test_db) = database("batch dedup test").await else {
        return;
    };
    let db = test_db.connection_arc();
    let project_id = create_project(db.as_ref()).await;
    let service = ErrorIngestionService::new(db.clone());
    let earlier = service
        .process_with_outcome(event(project_id, "TypeError", 1))
        .await
        .expect("store an event alone");

    let results = service
        .process_batch(batch(
            &service,
            vec![
                event(project_id, "TypeError", 1),  // stored before the batch
                event(project_id, "TypeError", 2),  // a new event of that group
                event(project_id, "RangeError", 3), // a new group
                event(project_id, "RangeError", 4), // joins it
                event(project_id, "RangeError", 3), // a repeat inside the batch
                CreateErrorEventData {
                    environment_id: Some(987_654),
                    ..event(project_id, "TypeError", 2) // another scope, same id
                },
            ],
        ))
        .await
        .expect("store the batch");

    let again = stored(&results, 0);
    assert!(!again.inserted);
    assert_eq!(again.group_id, earlier.group_id);
    assert!(stored(&results, 1).inserted);
    assert_eq!(stored(&results, 1).group_id, earlier.group_id);
    let created = stored(&results, 2);
    assert!(created.created && created.inserted);
    assert_eq!(stored(&results, 3).group_id, created.group_id);
    assert!(stored(&results, 3).inserted && !stored(&results, 3).created);
    assert!(!stored(&results, 4).inserted);
    assert_eq!(stored(&results, 4).group_id, created.group_id);
    assert!(matches!(results[5], Err(ErrorTrackingError::Validation(_))));

    assert_eq!(total_count(db.as_ref(), earlier.group_id).await, 2);
    assert_eq!(total_count(db.as_ref(), created.group_id).await, 2);
    let groups = scalar(
        db.as_ref(),
        &format!("SELECT count(*) FROM error_groups WHERE project_id = {project_id}"),
    )
    .await;
    assert_eq!(groups, 2);

    // Retried whole, the batch stores nothing more.
    let retried = service
        .process_batch(batch(
            &service,
            vec![
                event(project_id, "TypeError", 2),
                event(project_id, "RangeError", 4),
            ],
        ))
        .await
        .expect("retry the batch");
    assert!(retried
        .iter()
        .all(|r| r.as_ref().is_ok_and(|r| !r.inserted)));
    assert_eq!(total_count(db.as_ref(), created.group_id).await, 2);
}

/// Events are stored with ids in the batch's order.
#[tokio::test]
async fn a_batch_stores_its_events_in_order() {
    let Some(test_db) = database("batch order test").await else {
        return;
    };
    let db = test_db.connection_arc();
    let project_id = create_project(db.as_ref()).await;
    let service = ErrorIngestionService::new(db.clone());
    // The groups exist: a new group's first event is stored ahead of its
    // batch, alone.
    let first = (0..3).map(|n| event(project_id, KINDS[n], n + 1)).collect();
    service
        .process_batch(batch(&service, first))
        .await
        .expect("seed");

    let more = [12, 10, 11, 14, 13];
    let events = more
        .iter()
        .map(|n| event(project_id, KINDS[n % 3], *n))
        .collect();
    service
        .process_batch(batch(&service, events))
        .await
        .expect("store");
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT data #>> '{sentry,event_id}' AS sdk_id FROM error_events \
             WHERE project_id = $1 ORDER BY id DESC LIMIT 5",
            [project_id.into()],
        ))
        .await
        .expect("events");
    let mut last: Vec<String> = rows
        .into_iter()
        .map(|row| row.try_get("", "sdk_id").expect("sdk id"))
        .collect();
    last.reverse();
    assert_eq!(last, more.iter().map(|n| sdk_id(*n)).collect::<Vec<_>>());
}

/// A resolved group is reopened by the first event of the batch and the
/// rest are counted in the open group; a merged group's events are counted
/// in the group it was merged into.
#[tokio::test]
async fn a_batch_reopens_a_resolved_group_once_and_follows_a_merge() {
    let Some(test_db) = database("batch status test").await else {
        return;
    };
    let db = test_db.connection_arc();
    let project_id = create_project(db.as_ref()).await;
    let service = ErrorIngestionService::new(db.clone());
    let resolved = service
        .process_with_outcome(event(project_id, "TypeError", 1))
        .await
        .expect("store")
        .group_id;
    let merged = service
        .process_with_outcome(event(project_id, "RangeError", 2))
        .await
        .expect("store")
        .group_id;
    let survivor = service
        .process_with_outcome(event(project_id, "SyntaxError", 3))
        .await
        .expect("store")
        .group_id;
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_groups SET status = 'resolved' WHERE id = $1",
        [resolved.into()],
    ))
    .await
    .expect("resolve");
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_groups SET merged_into_group_id = $2 WHERE id = $1",
        [merged.into(), survivor.into()],
    ))
    .await
    .expect("merge");

    let results = service
        .process_batch(batch(
            &service,
            vec![
                event(project_id, "TypeError", 10),
                event(project_id, "RangeError", 11),
                event(project_id, "TypeError", 12),
                event(project_id, "TypeError", 13),
            ],
        ))
        .await
        .expect("store the batch");

    let reopening = stored(&results, 0);
    assert_eq!(
        (
            reopening.previous_status.as_str(),
            reopening.current_status.as_str()
        ),
        ("resolved", "unresolved")
    );
    for index in [2, 3] {
        let later = stored(&results, index);
        assert_eq!(
            (
                later.previous_status.as_str(),
                later.current_status.as_str()
            ),
            ("unresolved", "unresolved")
        );
    }
    assert_eq!(stored(&results, 1).group_id, survivor);
    assert_eq!(total_count(db.as_ref(), resolved).await, 4);
    assert_eq!(total_count(db.as_ref(), merged).await, 1);
    assert_eq!(total_count(db.as_ref(), survivor).await, 2);
}

#[test]
fn rows_are_inserted_in_a_few_fixed_statement_shapes() {
    let sizes = |rows: usize| {
        insert_chunks(rows)
            .map(|chunk| chunk.len())
            .collect::<Vec<_>>()
    };
    assert_eq!(sizes(0), Vec::<usize>::new());
    assert_eq!(sizes(1), [1]);
    assert_eq!(sizes(50), [32, 16, 2]);
    assert_eq!(sizes(200), [64, 64, 64, 8]);
    let mut shapes = std::collections::BTreeSet::new();
    for rows in 0..=500 {
        let chunks: Vec<_> = insert_chunks(rows).collect();
        // Contiguous, in order, covering every row once.
        assert_eq!(chunks.iter().map(|c| c.len()).sum::<usize>(), rows);
        assert!(chunks.windows(2).all(|w| w[0].end == w[1].start));
        shapes.extend(chunks.iter().map(|c| c.len()));
    }
    assert_eq!(
        shapes.into_iter().collect::<Vec<_>>(),
        [1, 2, 4, 8, 16, 32, 64]
    );
}

/// A batch that fails after a new group's first event was committed hands
/// that event back with the failure: the retry sees it as a duplicate and
/// never reports it as stored, so this is the only chance to finish it
/// (ownership, new-issue alerts, automatic issues).
#[tokio::test]
async fn a_failed_batch_returns_the_events_it_had_already_committed() {
    let Some(test_db) = database("batch failure after commit test").await else {
        return;
    };
    let db = test_db.connection_arc();
    let project_id = create_project(db.as_ref()).await;
    let service = ErrorIngestionService::new(db.clone());
    // The store refuses one event, so the batch fails once its first event
    // (a new group's, stored alone) is committed.
    let refused = sdk_id(99);
    db.execute_unprepared(&format!(
        "CREATE FUNCTION refuse_one_event() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           IF NEW.data #>> '{{sentry,event_id}}' = '{refused}' THEN \
             RAISE EXCEPTION 'refused for the test'; \
           END IF; \
           RETURN NEW; \
         END $$; \
         CREATE TRIGGER refuse_one_event BEFORE INSERT ON error_events \
         FOR EACH ROW EXECUTE FUNCTION refuse_one_event();"
    ))
    .await
    .expect("install the refusal");
    let events = || {
        batch(
            &service,
            vec![
                event(project_id, "TypeError", 1),
                event(project_id, "TypeError", 99),
            ],
        )
    };

    let Err(failure) = service.process_batch(events()).await else {
        panic!("the refused event fails the batch");
    };
    assert_eq!(failure.committed.len(), 1, "{failure:?}");
    let (index, first) = &failure.committed[0];
    assert_eq!(*index, 0);
    assert!(first.created && first.inserted);
    assert_eq!(
        scalar(
            db.as_ref(),
            &format!("SELECT count(*) FROM error_events WHERE project_id = {project_id}")
        )
        .await,
        1
    );

    // The retry stores the rest and reports the committed event as a
    // duplicate: it is not finished again.
    db.execute_unprepared("DROP TRIGGER refuse_one_event ON error_events")
        .await
        .expect("lift the refusal");
    let results = service.process_batch(events()).await.expect("retry");
    assert!(!stored(&results, 0).inserted);
    assert!(stored(&results, 1).inserted);
}

/// Two events share a new fingerprint but their old ones name different
/// groups: the first event's group takes both, as one at a time, where the
/// first registers the new fingerprint for its group.
#[tokio::test]
async fn a_new_fingerprint_shared_by_two_groups_goes_to_the_first_events_group() {
    let Some(test_db) = database("batch shared new fingerprint test").await else {
        return;
    };
    let db = test_db.connection_arc();
    let project_id = create_project(db.as_ref()).await;
    let service = ErrorIngestionService::new(db.clone());
    let with = |n: usize, fingerprint: &str, previous: Option<&str>| PreparedEvent {
        data: event(project_id, KINDS[n % 3], n),
        fingerprint: fingerprint.to_string(),
        previous_fingerprint: previous.map(str::to_string),
    };
    let seeded = service
        .process_batch(vec![with(1, "old-one", None), with(2, "old-two", None)])
        .await
        .expect("seed");
    let (first, second) = (stored(&seeded, 0).group_id, stored(&seeded, 1).group_id);
    assert_ne!(first, second);

    let results = service
        .process_batch(vec![
            with(3, "new", Some("old-one")),
            with(4, "new", Some("old-two")),
        ])
        .await
        .expect("store");
    assert_eq!(stored(&results, 0).group_id, first);
    assert_eq!(stored(&results, 1).group_id, first);
}

/// Two events with one SDK id: the first is stored, even when it joins an
/// existing group and the later one would create a new group.
#[tokio::test]
async fn the_first_event_with_an_sdk_id_wins_over_a_later_one_with_a_new_group() {
    let Some(test_db) = database("first sdk id wins test").await else {
        return;
    };
    let db = test_db.connection_arc();
    let project_id = create_project(db.as_ref()).await;
    let service = ErrorIngestionService::new(db.clone());
    let existing = service
        .process_with_outcome(event(project_id, "TypeError", 1))
        .await
        .expect("store an event alone");

    let results = service
        .process_batch(batch(
            &service,
            vec![
                event(project_id, "TypeError", 7),  // joins the existing group
                event(project_id, "RangeError", 7), // same id, a new fingerprint
            ],
        ))
        .await
        .expect("store the batch");

    let first = stored(&results, 0);
    assert!(first.inserted, "the first event is the one stored");
    assert_eq!(first.group_id, existing.group_id);
    let later = stored(&results, 1);
    assert!(!later.inserted, "the later event is its duplicate");
    assert_eq!(later.group_id, existing.group_id);
    assert_eq!(total_count(db.as_ref(), existing.group_id).await, 2);
    let groups = scalar(
        db.as_ref(),
        &format!("SELECT count(*) FROM error_groups WHERE project_id = {project_id}"),
    )
    .await;
    assert_eq!(groups, 1, "the later event's fingerprint created no group");
}
