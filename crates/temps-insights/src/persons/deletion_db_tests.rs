// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Person deletion against a real TimescaleDB: retries after a transient
//! replica failure, and compressed chunks over the decompression limit.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use super::db_tests::{create_event, create_project, create_visitor, test_db};
use super::deletion::{PersonDeletionService, ReplicaPurge};
use super::service::PersonKey;
use super::types::PersonDeletionStatus;
use crate::error::InsightsError;

/// A replica that fails its first `failures` purges, then records each one.
async fn make_sweep_due(db: &DatabaseConnection, deletion_id: i32) {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE analytics_person_deletions SET replica_sweep_after = now() - interval '1 second' \
         WHERE id = $1",
        [deletion_id.into()],
    ))
    .await
    .expect("make the sweep due");
}

#[tokio::test]
async fn the_replica_is_swept_again_once_the_proxy_cache_has_expired() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, env) = create_project(&db, "deletion-sweep").await;
    let laptop = create_visitor(&db, project_id, env, "laptop", Some("u-1"), None, 3).await;
    let replica = FlakyReplica::new(0);
    let deletions = PersonDeletionService::with_replica(
        db.clone(),
        Some(replica.clone() as Arc<dyn ReplicaPurge>),
    );
    let queued = deletions
        .request(project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert!(
        deletions
            .run_pass()
            .await
            .expect("pass")
            .expect("claimed")
            .completed
    );
    assert_eq!(replica.purged(), vec![laptop]);

    // Completed, with the final sweep scheduled after the proxy's id cache.
    let done = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed);
    let due = done.replica_sweep_after.expect("a sweep is scheduled");
    let completed = done.completed_at.expect("completed");
    let delay = chrono::Duration::from_std(super::deletion::REPLICA_SWEEP_DELAY).unwrap();
    assert!(
        due >= completed + delay - chrono::Duration::seconds(5),
        "{due} vs {completed}"
    );
    assert!(
        !deletions.run_sweep_once().await.expect("sweep"),
        "not due yet"
    );

    // Due: a failing sweep keeps its ids and is retried later.
    make_sweep_due(&db, queued.id).await;
    replica.failures.store(1, Ordering::SeqCst);
    assert!(deletions.run_sweep_once().await.expect("sweep"));
    let retried = deletions.get(project_id, queued.id).await.expect("status");
    assert!(retried.replica_sweep_after.expect("retry scheduled") > chrono::Utc::now());
    assert_eq!(
        replica.purged(),
        vec![laptop],
        "the failed sweep purged nothing"
    );

    // The retry purges the same visitor again, then the sweep is done.
    make_sweep_due(&db, queued.id).await;
    assert!(deletions.run_sweep_once().await.expect("sweep"));
    assert_eq!(replica.purged(), vec![laptop, laptop]);
    let swept = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(swept.replica_sweep_after, None);
    assert_eq!(
        count(
            &db,
            "SELECT COALESCE(SUM(cardinality(replica_sweep_visitors)), 0)::bigint AS n \
             FROM analytics_person_deletions WHERE project_id = $1",
            project_id
        )
        .await,
        0
    );
    assert!(
        !deletions.run_sweep_once().await.expect("sweep"),
        "nothing left"
    );
}

#[tokio::test]
async fn a_deletion_without_a_replica_schedules_no_sweep() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, env) = create_project(&db, "deletion-no-sweep").await;
    create_visitor(&db, project_id, env, "laptop", Some("u-1"), None, 3).await;
    let deletions = PersonDeletionService::with_replica(db.clone(), None);
    let queued = deletions
        .request(project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert!(
        deletions
            .run_pass()
            .await
            .expect("pass")
            .expect("claimed")
            .completed
    );
    let done = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(done.replica_sweep_after, None);
}

struct FlakyReplica {
    failures: AtomicUsize,
    purged: Mutex<Vec<i32>>,
    purged_sessions: Mutex<Vec<i32>>,
}

impl FlakyReplica {
    fn new(failures: usize) -> Arc<Self> {
        Arc::new(Self {
            failures: AtomicUsize::new(failures),
            purged: Mutex::new(Vec::new()),
            purged_sessions: Mutex::new(Vec::new()),
        })
    }

    fn purged_sessions(&self) -> Vec<i32> {
        let mut ids = self.purged_sessions.lock().unwrap().clone();
        ids.sort_unstable();
        ids
    }

    fn fail_once(&self, project_id: i32) -> Result<(), InsightsError> {
        let left = self.failures.load(Ordering::SeqCst);
        if left > 0 {
            self.failures.store(left - 1, Ordering::SeqCst);
            return Err(InsightsError::ClickHouse {
                project_id,
                operation: "delete ClickHouse events".into(),
                reason: "connection reset by peer".into(),
            });
        }
        Ok(())
    }

    fn purged(&self) -> Vec<i32> {
        let mut ids = self.purged.lock().unwrap().clone();
        ids.sort_unstable();
        ids
    }
}

#[async_trait]
impl ReplicaPurge for FlakyReplica {
    async fn purge_visitors(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<(), InsightsError> {
        self.fail_once(project_id)?;
        self.purged.lock().unwrap().extend_from_slice(visitor_ids);
        Ok(())
    }

    async fn purge_sessions(
        &self,
        project_id: i32,
        session_ids: &[i32],
    ) -> Result<(), InsightsError> {
        self.fail_once(project_id)?;
        self.purged_sessions
            .lock()
            .unwrap()
            .extend_from_slice(session_ids);
        Ok(())
    }
}

async fn count(db: &DatabaseConnection, sql: &str, project_id: i32) -> i64 {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        [project_id.into()],
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get::<i64>("", "n")
    .expect("n")
}

async fn make_due(db: &DatabaseConnection, deletion_id: i32) {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE analytics_person_deletions SET retry_after = now() - interval '1 second' WHERE id = $1",
        [deletion_id.into()],
    ))
    .await
    .expect("make due");
}

#[tokio::test]
async fn a_transient_replica_failure_backs_off_then_completes_the_job() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, env) = create_project(&db, "deletion-retry").await;
    let laptop = create_visitor(&db, project_id, env, "laptop", Some("u-1"), None, 3).await;
    let phone = create_visitor(&db, project_id, env, "phone", Some("u-1"), None, 3).await;
    for visitor in [laptop, phone] {
        create_event(
            &db,
            project_id,
            env,
            visitor,
            "page_view",
            None,
            "/",
            "Firefox",
            2,
        )
        .await;
    }
    let replica = FlakyReplica::new(1);
    let deletions = PersonDeletionService::with_replica(
        db.clone(),
        Some(replica.clone() as Arc<dyn ReplicaPurge>),
    );
    let queued = deletions
        .request(project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");

    // First pass: PostgreSQL commits, the replica purge fails.
    let first = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(!first.completed);
    let after_failure = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(after_failure.status, PersonDeletionStatus::Pending);
    assert_eq!(after_failure.attempts, 1);
    assert_eq!(after_failure.visitors_deleted, 2, "{after_failure:?}");
    assert_eq!(after_failure.replica_visitors_pending, 2);
    assert!(after_failure
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("connection reset")));
    let retry_after = after_failure.retry_after.expect("a backoff is set");
    assert!(retry_after > chrono::Utc::now() + chrono::Duration::seconds(20));
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM visitor WHERE project_id = $1",
            project_id
        )
        .await,
        0
    );

    // Backing off: an immediate pass does not take the job again.
    assert!(deletions.run_pass().await.expect("pass").is_none());

    // Once due, the owed purge runs and the job completes.
    make_due(&db, queued.id).await;
    let second = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(second.completed);
    let done = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(done.attempts, 2);
    assert_eq!(done.replica_visitors_pending, 0);
    assert_eq!(done.retry_after, None);
    assert_eq!(done.last_error, None);
    let mut expected = vec![laptop, phone];
    expected.sort_unstable();
    assert_eq!(replica.purged(), expected);
}

#[tokio::test]
async fn a_batch_over_the_decompression_limit_is_halved_and_completes() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let supported = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT COUNT(*)::bigint AS n FROM pg_settings \
             WHERE name = 'timescaledb.max_tuples_decompressed_per_dml_transaction'"
                .to_string(),
        ))
        .await
        .expect("settings")
        .expect("row")
        .try_get::<i64>("", "n")
        .expect("n");
    if supported == 0 {
        println!("TimescaleDB has no decompression limit setting, skipping");
        return;
    }
    let (project_id, env) = create_project(&db, "deletion-compressed").await;
    let mut visitors = Vec::new();
    for key in ["a", "b", "c", "d"] {
        let id = create_visitor(&db, project_id, env, key, Some("u-1"), None, 30).await;
        visitors.push(id);
        // Ten days old: inside a chunk old enough to compress.
        for _ in 0..3 {
            create_event(
                &db,
                project_id,
                env,
                id,
                "page_view",
                None,
                "/",
                "Firefox",
                240,
            )
            .await;
        }
    }
    db.execute_unprepared(
        "SELECT compress_chunk(c, if_not_compressed => true) \
         FROM show_chunks('events', older_than => now() - interval '7 days') c",
    )
    .await
    .expect("compress");

    let deletions = PersonDeletionService::new(db.clone(), None).with_decompression_limit(1);
    let queued = deletions
        .request(project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    let report = deletions.run_pass().await.expect("pass").expect("claimed");
    let done = deletions.get(project_id, queued.id).await.expect("status");
    assert!(report.completed, "{done:?}");
    assert!(report.batch_halvings >= 1, "{report:?}");
    assert_eq!(done.status, PersonDeletionStatus::Completed);
    assert_eq!(done.visitors_deleted, 4);
    assert_eq!(done.events_deleted, 12);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM events WHERE project_id = $1",
            project_id
        )
        .await,
        0
    );
}

async fn exec(db: &DatabaseConnection, sql: &str, values: Vec<sea_orm::Value>) {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        values,
    ))
    .await
    .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn scalar(db: &DatabaseConnection, sql: &str, values: Vec<sea_orm::Value>) -> i64 {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        values,
    ))
    .await
    .unwrap_or_else(|e| panic!("{sql}: {e}"))
    .expect("row")
    .try_get::<i64>("", "n")
    .expect("n")
}

async fn text(db: &DatabaseConnection, sql: &str, values: Vec<sea_orm::Value>) -> String {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        values,
    ))
    .await
    .unwrap_or_else(|e| panic!("{sql}: {e}"))
    .expect("row")
    .try_get::<String>("", "t")
    .expect("t")
}

/// Everything recorded about one visitor, outside `events`.
async fn seed_linked_rows(
    db: &DatabaseConnection,
    project_id: i32,
    visitor: i32,
    key: &str,
    group: i32,
) {
    let session = format!("sess-{key}");
    exec(
        db,
        "INSERT INTO request_sessions (session_id, started_at, last_accessed_at, ip_address, user_agent, data, visitor_id) \
         VALUES ($1, now() - interval '1 hour', now(), '203.0.113.7', 'Mozilla/5.0', '{}', $2)",
        vec![session.clone().into(), visitor.into()],
    )
    .await;
    // One request log linked by visitor, one only through the session.
    for (linked_visitor, path) in [(Some(visitor), "/by-visitor"), (None, "/by-session")] {
        exec(
            db,
            "INSERT INTO proxy_logs (timestamp, method, path, host, status_code, request_source, is_system_request, \
                                     routing_status, request_id, created_date, project_id, visitor_id, session_id, client_ip, user_agent) \
             VALUES (now() - interval '30 minutes', 'GET', $1, 'site.example', 200, 'proxy', false, 'routed', \
                     $2, current_date, $3, $4, (SELECT id FROM request_sessions WHERE session_id = $5), '203.0.113.7', 'Mozilla/5.0')",
            vec![
                path.into(),
                format!("req-{key}-{path}").into(),
                project_id.into(),
                linked_visitor.into(),
                session.clone().into(),
            ],
        )
        .await;
    }
    exec(
        db,
        "INSERT INTO performance_metrics (project_id, recorded_at, is_crawler, visitor_id, pathname, lcp) \
         VALUES ($1, now() - interval '20 minutes', false, $2, '/', 1200)",
        vec![project_id.into(), visitor.into()],
    )
    .await;
    exec(
        db,
        "INSERT INTO error_events (error_group_id, project_id, visitor_id, fingerprint_hash, timestamp, exception_type, \
                                   exception_value, data, source, created_at) \
         VALUES ($1, $2, $3, 'fp', now() - interval '10 minutes', 'TypeError', 'cannot read user', \
                 '{\"user\": {\"email\": \"someone@example.com\"}}'::jsonb, 'custom', now())",
        vec![group.into(), project_id.into(), visitor.into()],
    )
    .await;
}

#[tokio::test]
async fn deleting_a_person_clears_every_table_that_records_them() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-complete").await;
    let laptop = create_visitor(
        &db,
        p,
        env,
        "laptop",
        Some("u-1"),
        Some(serde_json::json!({"email": "Ana@Example.com", "customer_ref": "cus_1"})),
        3,
    )
    .await;
    let phone = create_visitor(&db, p, env, "phone", Some("u-1"), None, 3).await;
    let stranger = create_visitor(
        &db,
        p,
        env,
        "stranger",
        Some("u-2"),
        Some(serde_json::json!({"email": "bob@example.com", "customer_ref": "cus_2"})),
        3,
    )
    .await;
    let group = scalar(
        &db,
        "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, status, ignore_user_count, \
                                   ignore_forever, resolved_in_next_release, issue_type, project_id, created_at, updated_at) \
         VALUES ('TypeError', 'TypeError', now(), now(), 3, 'unresolved', 0, false, false, 'error', $1, now(), now()) \
         RETURNING id::bigint AS n",
        vec![p.into()],
    )
    .await as i32;
    for (visitor, key) in [(laptop, "laptop"), (phone, "phone"), (stranger, "stranger")] {
        create_event(&db, p, env, visitor, "page_view", None, "/", "Firefox", 1).await;
        seed_linked_rows(&db, p, visitor, key, group).await;
    }
    // Emails: one only to the person, one shared with the stranger, one
    // only to the stranger. The person opened the shared one.
    let email = |to: serde_json::Value| {
        let db = db.clone();
        async move {
            text(
                &db,
                "INSERT INTO emails (id, project_id, from_address, to_addresses, subject, status, created_at, \
                                     track_opens, track_clicks, open_count, click_count) \
                 VALUES (gen_random_uuid(), $1, 'hello@site.example', $2, 'Welcome', 'sent', now(), true, true, 0, 0) \
                 RETURNING id::text AS t",
                vec![p.into(), to.into()],
            )
            .await
        }
    };
    let only_person = email(serde_json::json!(["Ana <ana@example.com>"])).await;
    let shared = email(serde_json::json!(["ana@example.com", "bob@example.com"])).await;
    let only_stranger = email(serde_json::json!(["bob@example.com"])).await;
    for (email_id, recipient) in [
        (&only_person, "ana@example.com"),
        (&shared, "ANA@example.com"),
        (&shared, "bob@example.com"),
    ] {
        exec(
            &db,
            "INSERT INTO email_events (email_id, event_type, recipient, ip_address, user_agent, created_at) \
             VALUES ($1::uuid, 'opened', $2, '203.0.113.7', 'Mail', now())",
            vec![email_id.clone().into(), recipient.into()],
        )
        .await;
    }
    // Revenue: the person's payment, a renewal of their subscription that
    // carries no customer reference, and the stranger's payment.
    let integration = scalar(
        &db,
        "INSERT INTO revenue_integrations (project_id, provider, webhook_path_token, webhook_signing_secret_encrypted, \
                                           status, created_at, updated_at) \
         VALUES ($1, 'stripe', 'tok-deletion', 'enc', 'active', now(), now()) RETURNING id::bigint AS n",
        vec![p.into()],
    )
    .await as i32;
    for (event_id, customer, subscription) in [
        ("evt_1", Some("cus_1"), Some("sub_1")),
        ("evt_2", None, Some("sub_1")),
        ("evt_3", Some("cus_2"), Some("sub_2")),
    ] {
        exec(
            &db,
            "INSERT INTO revenue_events (project_id, integration_id, provider, provider_event_id, event_type, customer_ref, \
                                         subscription_ref, amount_minor, currency, occurred_at, payload, created_at, trace_id) \
             VALUES ($1, $2, 'stripe', $3, 'payment_succeeded', $4, $5, 1500, 'EUR', now(), \
                     '{\"customer_email\": \"someone@example.com\"}'::jsonb, now(), 'trace-1')",
            vec![
                p.into(),
                integration.into(),
                event_id.into(),
                customer.into(),
                subscription.into(),
            ],
        )
        .await;
    }
    // The provider's current state: the person's subscription and customer,
    // and the stranger's.
    for (subscription, customer) in [("sub_1", "cus_1"), ("sub_2", "cus_2")] {
        exec(
            &db,
            "INSERT INTO revenue_subscriptions_state (project_id, integration_id, provider, provider_subscription_id, \
                                                      customer_ref, status, mrr_minor, currency) \
             VALUES ($1, $2, 'stripe', $3, $4, 'active', 2500, 'eur')",
            vec![p.into(), integration.into(), subscription.into(), customer.into()],
        )
        .await;
        exec(
            &db,
            "INSERT INTO revenue_customers_state (project_id, integration_id, provider, provider_customer_ref) \
             VALUES ($1, $2, 'stripe', $3)",
            vec![p.into(), integration.into(), customer.into()],
        )
        .await;
    }
    // AI usage tagged with each user.
    for tags in [vec!["user:u-1", "env:prod"], vec!["user:u-2"]] {
        exec(
            &db,
            "INSERT INTO ai_usage_logs (timestamp, provider, model, input_tokens, output_tokens, cache_read_tokens, \
                                        cache_write_tokens, latency_ms, estimated_cost_microcents, status, is_streaming, \
                                        is_byok, tags, project_id) \
             VALUES (now(), 'anthropic', 'model', 10, 20, 0, 0, 100, 5, 200, false, false, $1, $2)",
            vec![
                tags.iter().map(|t| t.to_string()).collect::<Vec<_>>().into(),
                p.into(),
            ],
        )
        .await;
    }

    // Requested by one device: the whole person goes.
    let deletions = PersonDeletionService::new(db.clone(), None);
    let queued = deletions
        .request(p, &PersonKey::Visitor(phone), None)
        .await
        .expect("request");
    assert_eq!(queued.subject_kind, "user_id");
    assert_eq!(queued.visitors_requested, 2);
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(
        (
            done.visitors_deleted,
            done.events_deleted,
            done.error_events_deleted,
            done.request_logs_deleted,
            done.sessions_deleted,
            done.performance_metrics_deleted,
        ),
        (2, 2, 2, 4, 2, 2),
        "{done:?}"
    );
    assert_eq!(
        (
            done.emails_deleted,
            done.emails_redacted,
            done.revenue_events_anonymized,
            done.ai_usage_untagged
        ),
        (1, 1, 2, 1),
        "{done:?}"
    );

    let person = vec![laptop.into(), phone.into()];
    let left = |sql: &'static str| {
        let db = db.clone();
        let person = person.clone();
        async move { scalar(&db, sql, person).await }
    };
    assert_eq!(
        left("SELECT COUNT(*)::bigint AS n FROM visitor WHERE id IN ($1, $2)").await,
        0
    );
    assert_eq!(
        left("SELECT COUNT(*)::bigint AS n FROM events WHERE visitor_id IN ($1, $2)").await,
        0
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM error_events WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        1,
        "only the stranger's error event is left"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM request_sessions WHERE session_id IN ('sess-laptop', 'sess-phone')",
            vec![]
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM proxy_logs WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        2,
        "only the stranger's two request logs are left"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM performance_metrics WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        1
    );
    // Emails: the person's own is gone, the shared one no longer names
    // them or their open, the stranger's is untouched.
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM emails WHERE id = $1::uuid",
            vec![only_person.into()]
        )
        .await,
        0
    );
    assert_eq!(
        text(
            &db,
            "SELECT to_addresses::text AS t FROM emails WHERE id = $1::uuid",
            vec![shared.clone().into()]
        )
        .await,
        r#"["bob@example.com"]"#
    );
    assert_eq!(
        text(
            &db,
            "SELECT string_agg(recipient, ',') AS t FROM email_events WHERE email_id = $1::uuid",
            vec![shared.into()]
        )
        .await,
        "bob@example.com"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM emails WHERE id = $1::uuid",
            vec![only_stranger.into()]
        )
        .await,
        1
    );
    // Revenue: amounts kept, identifiers and payload gone, the stranger's
    // record untouched.
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM revenue_events WHERE project_id = $1 AND amount_minor = 1500",
            vec![p.into()]
        )
        .await,
        3
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM revenue_events WHERE provider_event_id IN ('evt_1', 'evt_2') \
               AND customer_ref IS NULL AND subscription_ref IS NULL AND trace_id IS NULL AND payload = '{}'::jsonb",
            vec![]
        )
        .await,
        2
    );
    assert_eq!(
        text(
            &db,
            "SELECT customer_ref AS t FROM revenue_events WHERE provider_event_id = 'evt_3'",
            vec![]
        )
        .await,
        "cus_2"
    );
    // Subscription and customer state: the person's rows are gone, the
    // stranger's are untouched.
    assert_eq!(
        text(
            &db,
            "SELECT string_agg(provider_subscription_id || '/' || coalesce(customer_ref, '-'), ',' ORDER BY id) AS t \
             FROM revenue_subscriptions_state WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        "sub_2/cus_2"
    );
    assert_eq!(
        text(
            &db,
            "SELECT string_agg(provider_customer_ref, ',' ORDER BY id) AS t \
             FROM revenue_customers_state WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        "cus_2"
    );
    // AI usage: the person's tag is gone, the cost and other tags stay.
    assert_eq!(
        text(
            &db,
            "SELECT string_agg(array_to_string(tags, '|'), ',' ORDER BY id) AS t FROM ai_usage_logs WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        "env:prod,user:u-2"
    );
}

#[tokio::test]
async fn the_replica_purge_covers_request_logs_linked_only_through_a_session() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-replica-sessions").await;
    let laptop = create_visitor(&db, p, env, "laptop", Some("u-1"), None, 3).await;
    let stranger = create_visitor(&db, p, env, "stranger", Some("u-2"), None, 3).await;
    let group = scalar(
        &db,
        "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, status, ignore_user_count, \
                                   ignore_forever, resolved_in_next_release, issue_type, project_id, created_at, updated_at) \
         VALUES ('TypeError', 'TypeError', now(), now(), 1, 'unresolved', 0, false, false, 'error', $1, now(), now()) \
         RETURNING id::bigint AS n",
        vec![p.into()],
    )
    .await as i32;
    for (visitor, key) in [(laptop, "rs-laptop"), (stranger, "rs-stranger")] {
        seed_linked_rows(&db, p, visitor, key, group).await;
    }
    let session = scalar(
        &db,
        "SELECT id::bigint AS n FROM request_sessions WHERE session_id = 'sess-rs-laptop'",
        vec![],
    )
    .await as i32;

    // The first purge fails after PostgreSQL committed and the sessions
    // are gone: their ids must survive on the job for the retry.
    let replica = FlakyReplica::new(1);
    let deletions = PersonDeletionService::with_replica(
        db.clone(),
        Some(replica.clone() as Arc<dyn ReplicaPurge>),
    );
    let queued = deletions
        .request(p, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    let first = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(!first.completed);
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM request_sessions WHERE id = $1",
            vec![session.into()],
        )
        .await,
        0
    );
    make_due(&db, queued.id).await;
    let second = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(second.completed);
    assert_eq!(replica.purged_sessions(), vec![session]);
    assert_eq!(replica.purged(), vec![laptop]);
    assert_eq!(
        scalar(
            &db,
            "SELECT cardinality(replica_sessions_pending)::bigint AS n \
             FROM analytics_person_deletions WHERE id = $1",
            vec![queued.id.into()],
        )
        .await,
        0
    );
}

/// What [`LeaseProbe`] does during the replica purge.
enum Probe {
    /// On the first visitor purge, expire the lease and resume the job the
    /// way another worker's claim does.
    TakeOver,
    /// Leave two seconds on the lease during the session purge, then record
    /// how much the lease has left when the visitor purge starts.
    MeasureRenewal,
}

/// A replica that interferes with the job's lease from inside a purge, as a
/// slow ClickHouse call racing another worker would.
struct LeaseProbe {
    db: Arc<DatabaseConnection>,
    deletion_id: Mutex<Option<i32>>,
    probe: Probe,
    taken_over: AtomicUsize,
    lease_left_secs: Mutex<Option<f64>>,
    purged: Mutex<Vec<i32>>,
}

impl LeaseProbe {
    fn new(db: Arc<DatabaseConnection>, probe: Probe) -> Arc<Self> {
        Arc::new(Self {
            db,
            deletion_id: Mutex::new(None),
            probe,
            taken_over: AtomicUsize::new(0),
            lease_left_secs: Mutex::new(None),
            purged: Mutex::new(Vec::new()),
        })
    }

    fn deletion_id(&self) -> i32 {
        self.deletion_id.lock().unwrap().expect("deletion id set")
    }
}

#[async_trait]
impl ReplicaPurge for LeaseProbe {
    async fn purge_visitors(
        &self,
        _project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<(), InsightsError> {
        let id = self.deletion_id();
        match self.probe {
            Probe::TakeOver => {
                if self.taken_over.fetch_add(1, Ordering::SeqCst) == 0 {
                    exec(
                        &self.db,
                        "UPDATE analytics_person_deletions \
                         SET attempts = attempts + 1, lease_until = now() + interval '600 seconds' \
                         WHERE id = $1 AND status = 'running'",
                        vec![id.into()],
                    )
                    .await;
                }
            }
            Probe::MeasureRenewal => {
                let left = self
                    .db
                    .query_one(Statement::from_sql_and_values(
                        DatabaseBackend::Postgres,
                        "SELECT extract(epoch FROM lease_until - now())::float8 AS s \
                         FROM analytics_person_deletions WHERE id = $1",
                        [id.into()],
                    ))
                    .await
                    .expect("lease")
                    .expect("row")
                    .try_get::<f64>("", "s")
                    .expect("s");
                *self.lease_left_secs.lock().unwrap() = Some(left);
            }
        }
        self.purged.lock().unwrap().extend_from_slice(visitor_ids);
        Ok(())
    }

    async fn purge_sessions(
        &self,
        _project_id: i32,
        _session_ids: &[i32],
    ) -> Result<(), InsightsError> {
        if matches!(self.probe, Probe::MeasureRenewal) {
            exec(
                &self.db,
                "UPDATE analytics_person_deletions SET lease_until = now() + interval '2 seconds' \
                 WHERE id = $1",
                vec![self.deletion_id().into()],
            )
            .await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_worker_whose_job_was_resumed_elsewhere_records_nothing() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, env) = create_project(&db, "deletion-lease-lost").await;
    let laptop = create_visitor(&db, project_id, env, "laptop", Some("u-1"), None, 3).await;
    create_event(
        &db,
        project_id,
        env,
        laptop,
        "page_view",
        None,
        "/",
        "Firefox",
        2,
    )
    .await;
    let probe = LeaseProbe::new(db.clone(), Probe::TakeOver);
    let deletions = PersonDeletionService::with_replica(
        db.clone(),
        Some(probe.clone() as Arc<dyn ReplicaPurge>),
    );
    let queued = deletions
        .request(project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    *probe.deletion_id.lock().unwrap() = Some(queued.id);

    // The purge outlives the lease and a second worker resumes the job: the
    // first must neither clear the owed purge nor write the job's status.
    let first = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(!first.completed);
    let resumed = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(resumed.status, PersonDeletionStatus::Running, "{resumed:?}");
    assert_eq!(resumed.attempts, 2, "the second worker's claim stands");
    assert_eq!(resumed.completed_at, None);
    assert_eq!(resumed.last_error, None);
    assert_eq!(
        resumed.replica_visitors_pending, 1,
        "the purge stays owed to the worker that holds the job"
    );

    // The worker holding the job finishes it once its own lease runs out.
    exec(
        &db,
        "UPDATE analytics_person_deletions SET lease_until = now() - interval '1 second' WHERE id = $1",
        vec![queued.id.into()],
    )
    .await;
    let second = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(second.completed);
    let done = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(done.replica_visitors_pending, 0);
    assert_eq!(done.visitors_deleted, 1);
}

#[tokio::test]
async fn the_lease_is_renewed_before_each_replica_purge() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-lease-renewal").await;
    let laptop = create_visitor(&db, p, env, "laptop", Some("u-1"), None, 3).await;
    let group = scalar(
        &db,
        "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, status, ignore_user_count, \
                                   ignore_forever, resolved_in_next_release, issue_type, project_id, created_at, updated_at) \
         VALUES ('TypeError', 'TypeError', now(), now(), 1, 'unresolved', 0, false, false, 'error', $1, now(), now()) \
         RETURNING id::bigint AS n",
        vec![p.into()],
    )
    .await as i32;
    seed_linked_rows(&db, p, laptop, "renew", group).await;
    let probe = LeaseProbe::new(db.clone(), Probe::MeasureRenewal);
    let deletions = PersonDeletionService::with_replica(
        db.clone(),
        Some(probe.clone() as Arc<dyn ReplicaPurge>),
    );
    let queued = deletions
        .request(p, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    *probe.deletion_id.lock().unwrap() = Some(queued.id);

    let pass = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(pass.completed);
    let left = probe
        .lease_left_secs
        .lock()
        .unwrap()
        .expect("visitor purge ran");
    assert!(
        left > 500.0,
        "the lease must be renewed before the visitor purge, but only {left}s were left"
    );
    assert_eq!(*probe.purged.lock().unwrap(), vec![laptop]);
}

#[test]
fn the_session_log_purge_binds_one_project_and_every_session() {
    assert_eq!(
        super::deletion::session_log_purge_sql(2),
        "ALTER TABLE proxy_logs DELETE WHERE project_id = ? AND session_id IN (?, ?)"
    );
}

/// An error group opened by an event of `visitor`, titled from its message.
async fn error_group(db: &DatabaseConnection, p: i32, visitor: i32, message: &str) -> i32 {
    scalar(
        db,
        "INSERT INTO error_groups (title, error_type, message_template, first_seen, last_seen, total_count, status, \
                                   ignore_user_count, ignore_forever, resolved_in_next_release, issue_type, project_id, \
                                   visitor_id, created_at, updated_at) \
         VALUES ('TypeError: ' || $3, 'TypeError', $3, now(), now(), 1, 'unresolved', 0, false, false, 'error', $1, \
                 $2, now(), now()) \
         RETURNING id::bigint AS n",
        vec![p.into(), visitor.into(), message.into()],
    )
    .await as i32
}

async fn error_event(
    db: &DatabaseConnection,
    p: i32,
    group: i32,
    visitor: i32,
    message: &str,
    minutes_ago: i32,
) {
    exec(
        db,
        "INSERT INTO error_events (error_group_id, project_id, visitor_id, fingerprint_hash, timestamp, exception_type, \
                                   exception_value, source, created_at) \
         VALUES ($1, $2, $3, 'fp', now() - make_interval(mins => $5), 'TypeError', $4, 'custom', now())",
        vec![group.into(), p.into(), visitor.into(), message.into(), minutes_ago.into()],
    )
    .await;
}

/// An in-app "new error" notification, as error alerts store it: metadata
/// is the compact JSON `serde_json::to_string` writes.
async fn error_notification(db: &DatabaseConnection, title: &str, project_slug: &str) {
    exec(
        db,
        "INSERT INTO notifications (notification_id, title, message, notification_type, priority, metadata, created_at, \
                                    batch_key, occurrence_count, next_allowed_at) \
         VALUES (gen_random_uuid()::text, $1, $1, 'error', 'high', \
                 '{\"trigger\":\"new_issue\",\"project\":' || to_json($2::text)::text || '}', now(), \
                 gen_random_uuid()::text, 1, now())",
        vec![title.into(), project_slug.into()],
    )
    .await;
}

/// An in-app notification with the given metadata (compact JSON).
async fn notification_with(db: &DatabaseConnection, title: &str, metadata: &str) {
    exec(
        db,
        "INSERT INTO notifications (notification_id, title, message, notification_type, priority, metadata, created_at, \
                                    batch_key, occurrence_count, next_allowed_at) \
         VALUES (gen_random_uuid()::text, $1, $1, 'error', 'high', $2, now(), gen_random_uuid()::text, 1, now())",
        vec![title.into(), metadata.into()],
    )
    .await;
}

/// The alarm an error alert fires, as `fire_alarm_silent` stores it.
async fn error_alarm(db: &DatabaseConnection, p: i32, group: i32, title: &str) {
    exec(
        db,
        "INSERT INTO alarms (project_id, alarm_type, severity, status, title, message, metadata, fired_at, \
                             created_at, updated_at) \
         VALUES ($1, 'error_tracking_threshold', 'warning', 'firing', $3, $3, \
                 json_build_object('trigger', 'new_issue', 'group_id', $2), now(), now(), now())",
        vec![p.into(), group.into(), title.into()],
    )
    .await;
}

/// Error alerts sent before the project's slug changed still repeat the
/// person's text: deletion finds their notifications by the group (its ID,
/// or the deep link of one written before the ID was recorded) and their
/// alarms by the project and group, not by the current slug.
#[tokio::test]
async fn deletion_finds_alerts_of_the_person_s_errors_after_a_slug_change() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-alert-slug").await;
    let ana = create_visitor(&db, p, env, "ana", Some("u-1"), None, 3).await;
    let bob = create_visitor(&db, p, env, "bob", Some("u-2"), None, 3).await;
    let anas = error_group(&db, p, ana, "export of visitor-ana failed").await;
    error_event(&db, p, anas, ana, "export of visitor-ana failed", 30).await;
    let bobs = error_group(&db, p, bob, "export of visitor-bob failed").await;
    error_event(&db, p, bobs, bob, "export of visitor-bob failed", 20).await;

    let title = "TypeError: export of visitor-ana failed";
    // Sent under the old slug: one recording the group, one older with only
    // its deep link.
    notification_with(
        &db,
        title,
        &format!(
            r#"{{"trigger":"new_issue","group_id":"{anas}","project":"deletion-alert-slug"}}"#
        ),
    )
    .await;
    notification_with(
        &db,
        title,
        &format!(
            r#"{{"project":"deletion-alert-slug","_action_url":"https://console.example/projects/deletion-alert-slug/errors/{anas}"}}"#
        ),
    )
    .await;
    // Bob's: another group, same project.
    notification_with(
        &db,
        "TypeError: export of visitor-bob failed",
        &format!(r#"{{"group_id":"{bobs}","project":"deletion-alert-slug"}}"#),
    )
    .await;
    error_alarm(&db, p, anas, title).await;
    error_alarm(&db, p, bobs, "TypeError: export of visitor-bob failed").await;
    exec(
        &db,
        "UPDATE projects SET slug = 'deletion-alert-slug-renamed' WHERE id = $1",
        vec![p.into()],
    )
    .await;

    let deletions = PersonDeletionService::new(db.clone(), None);
    let queued = deletions
        .request(p, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(
        (
            done.error_groups_redacted,
            done.notifications_deleted,
            done.alarms_deleted
        ),
        (1, 2, 1),
        "{done:?}"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM notifications WHERE title LIKE '%visitor-ana%'",
            vec![]
        )
        .await,
        0,
        "no notification names Ana"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM alarms WHERE project_id = $1 AND title LIKE '%visitor-ana%'",
            vec![p.into()]
        )
        .await,
        0,
        "no alarm names Ana"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT (SELECT COUNT(*) FROM notifications WHERE title LIKE '%visitor-bob%') \
                  + (SELECT COUNT(*) FROM alarms WHERE project_id = $1 AND title LIKE '%visitor-bob%') AS n",
            vec![p.into()]
        )
        .await,
        2,
        "Bob's notification and alarm stay"
    );
}

/// Two fingerprints can open two groups with the same title. Deleting the
/// person whose event titled one keeps the other group's alerts, which name
/// their own group.
#[tokio::test]
async fn deletion_keeps_the_alerts_of_another_group_with_the_same_title() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-same-title").await;
    let ana = create_visitor(&db, p, env, "ana", Some("u-1"), None, 3).await;
    let bob = create_visitor(&db, p, env, "bob", Some("u-2"), None, 3).await;
    let anas = error_group(&db, p, ana, "checkout failed").await;
    error_event(&db, p, anas, ana, "checkout failed", 30).await;
    let bobs = error_group(&db, p, bob, "checkout failed").await;
    error_event(&db, p, bobs, bob, "checkout failed", 20).await;
    let title = "TypeError: checkout failed";
    for group in [anas, bobs] {
        notification_with(
            &db,
            title,
            &format!(
                r#"{{"trigger":"new_issue","group_id":"{group}","project":"deletion-same-title"}}"#
            ),
        )
        .await;
    }
    // Older than group IDs in metadata: only the project identifies it.
    error_notification(&db, title, "deletion-same-title").await;

    let deletions = PersonDeletionService::new(db.clone(), None);
    let queued = deletions
        .request(p, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.notifications_deleted, 2, "{done:?}");
    assert_eq!(
        text(
            &db,
            "SELECT string_agg(metadata, ',') AS t FROM notifications WHERE title = $1",
            vec![title.into()]
        )
        .await,
        format!(r#"{{"trigger":"new_issue","group_id":"{bobs}","project":"deletion-same-title"}}"#),
        "Bob's group's alert stays"
    );
}

/// An error group takes its title and message from the event that opened
/// it, so a message naming the person stays behind after their error events
/// are deleted. Deletion re-titles such a group from its earliest remaining
/// event (or the bare error type), and deletes the in-app notifications that
/// repeated the old title in this project.
#[tokio::test]
async fn deleting_a_person_removes_their_text_from_error_groups_and_notifications() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-error-text").await;
    let (other_project, _) = create_project(&db, "deletion-error-text-other").await;
    let ana = create_visitor(&db, p, env, "ana", Some("u-1"), None, 3).await;
    let bob = create_visitor(&db, p, env, "bob", Some("u-2"), None, 3).await;

    // Opened by Ana, then hit by Bob too.
    let shared = error_group(&db, p, ana, "checkout failed for visitor-ana").await;
    error_event(&db, p, shared, ana, "checkout failed for visitor-ana", 30).await;
    error_event(&db, p, shared, bob, "checkout failed for visitor-bob", 20).await;
    exec(
        &db,
        "UPDATE error_groups SET embedding = array_fill(0.5::real, ARRAY[384])::vector WHERE id = $1",
        vec![shared.into()],
    )
    .await;
    // Opened by Ana, only Ana's events.
    let only_ana = error_group(&db, p, ana, "profile of visitor-ana is empty").await;
    error_event(&db, p, only_ana, ana, "profile of visitor-ana is empty", 25).await;
    // Opened by Bob: nothing of Ana's in it.
    let bobs = error_group(&db, p, bob, "cart of visitor-bob is stale").await;
    error_event(&db, p, bobs, bob, "cart of visitor-bob is stale", 15).await;

    error_notification(
        &db,
        "TypeError: checkout failed for visitor-ana",
        "deletion-error-text",
    )
    .await;
    error_notification(
        &db,
        "TypeError: profile of visitor-ana is empty",
        "deletion-error-text",
    )
    .await;
    error_notification(
        &db,
        "TypeError: cart of visitor-bob is stale",
        "deletion-error-text",
    )
    .await;
    // Same title in another project: not this deletion's to remove.
    error_notification(
        &db,
        "TypeError: checkout failed for visitor-ana",
        "deletion-error-text-other",
    )
    .await;
    let _ = other_project;

    let deletions = PersonDeletionService::new(db.clone(), None);
    let queued = deletions
        .request(p, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(
        (done.error_groups_redacted, done.notifications_deleted),
        (2, 2),
        "{done:?}"
    );

    let group_text = |id: i32| {
        let db = db.clone();
        async move {
            text(
                &db,
                "SELECT title || ' | ' || COALESCE(message_template, '<none>') || ' | ' || \
                        COALESCE(visitor_id::text, '<none>') || ' | ' || \
                        CASE WHEN embedding IS NULL THEN 'no embedding' ELSE 'embedding' END AS t \
                 FROM error_groups WHERE id = $1",
                vec![id.into()],
            )
            .await
        }
    };
    assert_eq!(
        group_text(shared).await,
        format!("TypeError: checkout failed for visitor-bob | checkout failed for visitor-bob | {bob} | no embedding"),
        "re-titled from the earliest remaining event, Bob's"
    );
    assert_eq!(
        group_text(only_ana).await,
        "TypeError | <none> | <none> | no embedding",
        "no event left: only the error type"
    );
    assert_eq!(
        group_text(bobs).await,
        format!("TypeError: cart of visitor-bob is stale | cart of visitor-bob is stale | {bob} | no embedding"),
        "a group Ana never opened is untouched"
    );
    let leftover = scalar(
        &db,
        "SELECT COUNT(*)::bigint AS n FROM error_groups WHERE project_id = $1 \
           AND (title LIKE '%visitor-ana%' OR message_template LIKE '%visitor-ana%')",
        vec![p.into()],
    )
    .await;
    assert_eq!(leftover, 0, "no error group of the project names Ana");
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM notifications WHERE title LIKE '%visitor-ana%' \
               AND metadata LIKE '%\"deletion-error-text\"%'",
            vec![]
        )
        .await,
        0,
        "the project's notifications naming Ana are gone"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM notifications WHERE title LIKE '%visitor-bob%' \
               OR metadata LIKE '%\"deletion-error-text-other\"%'",
            vec![]
        )
        .await,
        2,
        "Bob's notification and the other project's stay"
    );
}

/// Mail sent to `address`, and a billing customer `customer` with a
/// payment, a subscription and the provider's customer record.
async fn seed_mail_and_billing(db: &DatabaseConnection, p: i32, address: &str, customer: &str) {
    exec(
        db,
        "INSERT INTO emails (id, project_id, from_address, to_addresses, subject, status, created_at, \
                             track_opens, track_clicks, open_count, click_count) \
         VALUES (gen_random_uuid(), $1, 'hello@site.example', $2, 'Invoice', 'sent', now(), true, true, 0, 0)",
        vec![p.into(), serde_json::json!([address]).into()],
    )
    .await;
    // One active integration per project.
    let integration = scalar(
        db,
        "WITH made AS ( \
             INSERT INTO revenue_integrations (project_id, provider, webhook_path_token, \
                                               webhook_signing_secret_encrypted, status, created_at, updated_at) \
             SELECT $1, 'stripe', 'tok-' || $2, 'enc', 'active', now(), now() \
             WHERE NOT EXISTS (SELECT 1 FROM revenue_integrations WHERE project_id = $1) \
             RETURNING id \
         ) \
         SELECT id::bigint AS n FROM made \
         UNION ALL SELECT id::bigint FROM revenue_integrations WHERE project_id = $1 LIMIT 1",
        vec![p.into(), customer.into()],
    )
    .await as i32;
    exec(
        db,
        "INSERT INTO revenue_events (project_id, integration_id, provider, provider_event_id, event_type, customer_ref, \
                                     subscription_ref, amount_minor, currency, occurred_at, payload, created_at) \
         VALUES ($1, $2, 'stripe', 'evt-' || $3, 'payment_succeeded', $3, 'sub-' || $3, 1500, 'EUR', now(), \
                 '{}'::jsonb, now())",
        vec![p.into(), integration.into(), customer.into()],
    )
    .await;
    exec(
        db,
        "INSERT INTO revenue_subscriptions_state (project_id, integration_id, provider, provider_subscription_id, \
                                                  customer_ref, status, mrr_minor, currency) \
         VALUES ($1, $2, 'stripe', 'sub-' || $3, $3, 'active', 2500, 'eur')",
        vec![p.into(), integration.into(), customer.into()],
    )
    .await;
    exec(
        db,
        "INSERT INTO revenue_customers_state (project_id, integration_id, provider, provider_customer_ref) \
         VALUES ($1, $2, 'stripe', $3)",
        vec![p.into(), integration.into(), customer.into()],
    )
    .await;
}

/// (mails to `address`, payments, subscriptions and customers of `customer`).
async fn mail_and_billing_left(
    db: &DatabaseConnection,
    p: i32,
    address: &str,
    customer: &str,
) -> (i64, i64, i64, i64) {
    let of = |sql: &'static str, value: &str| {
        let value = value.to_string();
        async move { scalar(db, sql, vec![p.into(), value.into()]).await }
    };
    (
        of(
            "SELECT COUNT(*)::bigint AS n FROM emails WHERE project_id = $1 AND to_addresses ? $2",
            address,
        )
        .await,
        of(
            "SELECT COUNT(*)::bigint AS n FROM revenue_events WHERE project_id = $1 AND customer_ref = $2",
            customer,
        )
        .await,
        of(
            "SELECT COUNT(*)::bigint AS n FROM revenue_subscriptions_state WHERE project_id = $1 AND customer_ref = $2",
            customer,
        )
        .await,
        of(
            "SELECT COUNT(*)::bigint AS n FROM revenue_customers_state \
             WHERE project_id = $1 AND provider_customer_ref = $2",
            customer,
        )
        .await,
    )
}

async fn delete_person(
    db: &Arc<DatabaseConnection>,
    p: i32,
    user_id: &str,
) -> super::types::PersonDeletionResponse {
    let deletions = PersonDeletionService::new(db.clone(), None);
    let queued = deletions
        .request(p, &PersonKey::User(user_id.into()), None)
        .await
        .expect("request");
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    done
}

#[tokio::test]
async fn traits_the_browser_claimed_do_not_erase_anyone_s_mail_or_billing() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-browser-traits").await;
    // The browser identified the visitor with someone else's address and
    // billing customer; the backend never vouched for either.
    let laptop = create_visitor(
        &db,
        p,
        env,
        "laptop",
        Some("u-1"),
        Some(serde_json::json!({"email": "victim@example.com", "customer_ref": "cus_victim"})),
        3,
    )
    .await;
    exec(
        &db,
        "UPDATE visitor SET trait_sources = '{\"email\": \"browser\", \"customer_ref\": \"browser\"}'::jsonb \
         WHERE id = $1",
        vec![laptop.into()],
    )
    .await;
    seed_mail_and_billing(&db, p, "victim@example.com", "cus_victim").await;

    let done = delete_person(&db, p, "u-1").await;
    assert_eq!(done.visitors_deleted, 1);
    assert_eq!(
        (
            done.emails_deleted,
            done.emails_redacted,
            done.revenue_events_anonymized,
            done.emails_kept,
            done.customer_refs_kept,
        ),
        (0, 0, 0, 1, 1),
        "{done:?}"
    );
    assert_eq!(
        mail_and_billing_left(&db, p, "victim@example.com", "cus_victim").await,
        (1, 1, 1, 1)
    );
}

#[tokio::test]
async fn a_billing_customer_two_people_share_survives_deleting_one_of_them() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-shared-customer").await;
    // Two people of one company, both vouched for by the backend with the
    // company's billing customer.
    for (key, user, email) in [
        ("ana", "u-ana", "ana@company.example"),
        ("bob", "u-bob", "bob@company.example"),
    ] {
        create_visitor(
            &db,
            p,
            env,
            key,
            Some(user),
            Some(serde_json::json!({"email": email, "customer_ref": "cus_company"})),
            3,
        )
        .await;
    }
    seed_mail_and_billing(&db, p, "ana@company.example", "cus_company").await;
    seed_mail_and_billing(&db, p, "bob@company.example", "cus_bob_only").await;

    let done = delete_person(&db, p, "u-ana").await;
    assert_eq!(
        (
            done.emails_deleted,
            done.revenue_events_anonymized,
            done.emails_kept,
            done.customer_refs_kept,
        ),
        (1, 0, 0, 1),
        "{done:?}"
    );
    // Ana's own mail is gone; the company's billing stays for Bob.
    assert_eq!(
        mail_and_billing_left(&db, p, "ana@company.example", "cus_company").await,
        (0, 1, 1, 1)
    );
    assert_eq!(
        mail_and_billing_left(&db, p, "bob@company.example", "cus_bob_only").await,
        (1, 1, 1, 1)
    );
}

#[tokio::test]
async fn an_unlinked_device_does_not_carry_its_old_owner_s_traits_into_a_deletion() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-unlinked-device").await;
    // A shared tablet was identified as Ana by the backend, wrongly.
    let tablet = create_visitor(
        &db,
        p,
        env,
        "tablet",
        Some("u-ana"),
        Some(serde_json::json!({
            "email": "ana@example.com",
            "customer_ref": "cus_ana",
            "company": "Example",
            "utm_note": "kept"
        })),
        3,
    )
    .await;
    exec(
        &db,
        "UPDATE visitor SET trait_sources = '{\"email\": \"server\", \"company\": \"server\"}'::jsonb \
         WHERE id = $1",
        vec![tablet.into()],
    )
    .await;
    seed_mail_and_billing(&db, p, "ana@example.com", "cus_ana").await;

    // Unlinked from Ana, then identified as Bob, who is later deleted.
    let goals = Arc::new(temps_analytics_funnels::goals::AnalyticsGoalService::new(
        db.clone(),
    ));
    let persons = super::service::PersonService::new(db.clone(), goals);
    let unlinked = persons.unlink_visitor(p, tablet).await.expect("unlink");
    assert_eq!(unlinked.previous_user_id.as_deref(), Some("u-ana"));
    assert_eq!(
        unlinked.traits_cleared,
        vec!["company", "customer_ref", "email"],
        "the identity keys and every key identify recorded"
    );
    assert_eq!(
        text(
            &db,
            "SELECT custom_data::text || '|' || coalesce(trait_sources::text, '-') AS t FROM visitor WHERE id = $1",
            vec![tablet.into()]
        )
        .await,
        r#"{"utm_note": "kept"}|-"#
    );
    exec(
        &db,
        "UPDATE visitor SET user_id = 'u-bob', identity_source = 'server' WHERE id = $1",
        vec![tablet.into()],
    )
    .await;

    let done = delete_person(&db, p, "u-bob").await;
    assert_eq!(done.visitors_deleted, 1);
    assert_eq!(
        (done.emails_deleted, done.revenue_events_anonymized),
        (0, 0),
        "{done:?}"
    );
    assert_eq!(
        mail_and_billing_left(&db, p, "ana@example.com", "cus_ana").await,
        (1, 1, 1, 1),
        "Ana's mail and billing are not Bob's to erase"
    );
}

/// The backend vouched for the person's address and billing customer on
/// one device; a later device carries the same values as the browser set
/// them. Deleted one device per batch, the first batch leaves the values to
/// the later one, and the vouch must go with them: the mail and billing are
/// erased, not kept on the strength of the browser's claim alone.
#[tokio::test]
async fn a_vouch_on_an_earlier_batch_s_device_still_erases_mail_and_billing() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-vouch-across-batches").await;
    let traits = serde_json::json!({"email": "ada@example.com", "customer_ref": "cus_ada"});
    // Created first, so deleted in the first batch: the backend's word.
    let laptop = create_visitor(&db, p, env, "laptop", Some("u-1"), Some(traits.clone()), 3).await;
    // The same values, set by the browser.
    let phone = create_visitor(&db, p, env, "phone", Some("u-1"), Some(traits), 3).await;
    assert!(laptop < phone, "the laptop is deleted first");
    exec(
        &db,
        "UPDATE visitor SET trait_sources = '{\"email\": \"browser\", \"customer_ref\": \"browser\"}'::jsonb \
         WHERE id = $1",
        vec![phone.into()],
    )
    .await;
    seed_mail_and_billing(&db, p, "ada@example.com", "cus_ada").await;

    let deletions = PersonDeletionService::new(db.clone(), None).with_batch_visitors(1);
    let queued = deletions
        .request(p, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(done.visitors_deleted, 2);
    assert_eq!(
        (
            done.emails_deleted,
            done.revenue_events_anonymized,
            done.emails_kept,
            done.customer_refs_kept,
        ),
        (1, 1, 0, 0),
        "{done:?}"
    );
    assert_eq!(
        mail_and_billing_left(&db, p, "ada@example.com", "cus_ada").await,
        (0, 0, 0, 0)
    );
}

#[tokio::test]
async fn a_device_re_linked_after_the_request_is_skipped_not_erased() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-relinked-device").await;
    let phone = create_visitor(&db, p, env, "phone", Some("u-ana"), None, 3).await;
    let laptop = create_visitor(&db, p, env, "laptop", Some("u-ana"), None, 3).await;
    let tablet = create_visitor(&db, p, env, "tablet", Some("u-ana"), None, 3).await;
    for v in [phone, laptop, tablet] {
        create_event(&db, p, env, v, "page_view", None, "/", "Firefox", 2).await;
    }
    exec(
        &db,
        "INSERT INTO ai_usage_logs (timestamp, provider, model, input_tokens, output_tokens, cache_read_tokens, \
                                    cache_write_tokens, latency_ms, estimated_cost_microcents, status, is_streaming, \
                                    is_byok, tags, project_id) \
         VALUES (now(), 'anthropic', 'model', 10, 20, 0, 0, 100, 5, 200, false, false, ARRAY['user:u-bob'], $1)",
        vec![p.into()],
    )
    .await;

    let deletions = PersonDeletionService::new(db.clone(), None);
    let queued = deletions
        .request(p, &PersonKey::User("u-ana".into()), None)
        .await
        .expect("request");
    // Before the worker runs, the laptop turns out to be Bob's and the
    // tablet is unlinked: neither is Ana's any more.
    exec(
        &db,
        "UPDATE visitor SET user_id = 'u-bob' WHERE id = $1",
        vec![laptop.into()],
    )
    .await;
    exec(
        &db,
        "UPDATE visitor SET user_id = NULL WHERE id = $1",
        vec![tablet.into()],
    )
    .await;
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(
        (done.visitors_requested, done.visitors_deleted),
        (3, 1),
        "{done:?}"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) AS n FROM visitor WHERE project_id = $1 AND id = ANY($2)",
            vec![p.into(), vec![laptop, tablet].into()]
        )
        .await,
        2,
        "Bob's laptop and the unlinked tablet survive"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) AS n FROM events WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        2,
        "their events survive; only the phone's are gone"
    );
    assert_eq!(
        text(
            &db,
            "SELECT array_to_string(tags, '|') AS t FROM ai_usage_logs WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        "user:u-bob",
        "Bob's AI usage keeps his tag"
    );
}

/// A subscription id is the provider's, unique only within its integration:
/// two integrations of one project can both have a subscription "42" for
/// different customers.
#[tokio::test]
async fn another_integrations_subscription_with_the_same_id_is_kept() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-shared-subscription-id").await;
    create_visitor(
        &db,
        p,
        env,
        "laptop",
        Some("u-1"),
        Some(serde_json::json!({"customer_ref": "cus_ada"})),
        3,
    )
    .await;
    for (provider, customer) in [("stripe", "cus_ada"), ("lemonsqueezy", "cus_other")] {
        let integration = scalar(
            &db,
            "INSERT INTO revenue_integrations (project_id, provider, webhook_path_token, \
                                               webhook_signing_secret_encrypted, status, created_at, updated_at) \
             VALUES ($1, $2, 'tok-' || $2, 'enc', 'active', now(), now()) RETURNING id::bigint AS n",
            vec![p.into(), provider.into()],
        )
        .await as i32;
        // One event names the customer; a later one only the subscription.
        for (event, named) in [("created", Some(customer)), ("renewed", None)] {
            exec(
                &db,
                "INSERT INTO revenue_events (project_id, integration_id, provider, provider_event_id, event_type, \
                                             customer_ref, subscription_ref, amount_minor, currency, occurred_at, \
                                             payload, created_at) \
                 VALUES ($1, $2, $3, $4, 'payment_succeeded', $5, '42', 1500, 'EUR', now(), \
                         '{\"name\": \"x\"}'::jsonb, now())",
                vec![
                    p.into(),
                    integration.into(),
                    provider.into(),
                    event.into(),
                    named.map(str::to_string).into(),
                ],
            )
            .await;
        }
        exec(
            &db,
            "INSERT INTO revenue_subscriptions_state (project_id, integration_id, provider, \
                                                      provider_subscription_id, customer_ref, status, mrr_minor, \
                                                      currency) \
             VALUES ($1, $2, $3, '42', $4, 'active', 2500, 'eur')",
            vec![p.into(), integration.into(), provider.into(), customer.into()],
        )
        .await;
    }

    let deletions = PersonDeletionService::new(db.clone(), None);
    let queued = deletions
        .request(p, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    assert!(deletions.run_once().await.expect("run"));
    let done = deletions.get(p, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(done.revenue_events_anonymized, 2, "{done:?}");
    assert_eq!(
        text(
            &db,
            "SELECT string_agg(provider, ',') AS t FROM revenue_subscriptions_state WHERE project_id = $1",
            vec![p.into()]
        )
        .await,
        "lemonsqueezy"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM revenue_events \
             WHERE project_id = $1 AND provider = 'lemonsqueezy' AND subscription_ref = '42' \
               AND payload <> '{}'::jsonb",
            vec![p.into()]
        )
        .await,
        2,
        "the other customer's payments are untouched"
    );
}

/// Erasing a person deletes their own project's Speed samples and nothing
/// else. Another project's samples that point at the person's visitor row
/// or session (a session carries no project, so nothing in the schema stops
/// that link) or that share the person's visitor key survive, as does a
/// sample of another visitor of the same project.
#[tokio::test]
async fn erasing_a_person_keeps_speed_samples_of_other_projects_and_visitors() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (p, env) = create_project(&db, "deletion-speed-own").await;
    let (q, q_env) = create_project(&db, "deletion-speed-other").await;
    let laptop = create_visitor(&db, p, env, "shared-key", Some("u-1"), None, 3).await;
    let neighbour = create_visitor(&db, p, env, "neighbour", None, None, 3).await;
    // Same visitor key in the other project: a different person.
    let twin = create_visitor(&db, q, q_env, "shared-key", None, None, 3).await;
    exec(
        &db,
        "INSERT INTO request_sessions (session_id, started_at, last_accessed_at, data, visitor_id) \
         VALUES ('speed-sess', now() - interval '1 hour', now(), '{}', $1)",
        vec![laptop.into()],
    )
    .await;
    let sample = "INSERT INTO performance_metrics (project_id, recorded_at, is_crawler, visitor_id, session_id, pathname, lcp) \
         VALUES ($1, now() - interval '20 minutes', false, $2, \
                 (SELECT id FROM request_sessions WHERE session_id = $3), $4, 1200)";
    // The person's own sample, linked by visitor and session.
    exec(
        &db,
        sample,
        vec![
            p.into(),
            Some(laptop).into(),
            Some("speed-sess").into(),
            "/own".into(),
        ],
    )
    .await;
    // Another project's samples: one linked to the person's session, one to
    // the person's visitor row, one to its own visitor with the same key.
    exec(
        &db,
        sample,
        vec![
            q.into(),
            Option::<i32>::None.into(),
            Some("speed-sess").into(),
            "/q-session".into(),
        ],
    )
    .await;
    exec(
        &db,
        sample,
        vec![
            q.into(),
            Some(laptop).into(),
            Option::<&str>::None.into(),
            "/q-visitor".into(),
        ],
    )
    .await;
    exec(
        &db,
        sample,
        vec![
            q.into(),
            Some(twin).into(),
            Option::<&str>::None.into(),
            "/q-twin".into(),
        ],
    )
    .await;
    // Same project, a different visitor.
    exec(
        &db,
        sample,
        vec![
            p.into(),
            Some(neighbour).into(),
            Option::<&str>::None.into(),
            "/neighbour".into(),
        ],
    )
    .await;

    let done = delete_person(&db, p, "u-1").await;
    assert_eq!(done.performance_metrics_deleted, 1, "{done:?}");

    let left = |project: i32, path: &'static str| {
        let db = db.clone();
        async move {
            scalar(
                &db,
                "SELECT COUNT(*)::bigint AS n FROM performance_metrics WHERE project_id = $1 AND pathname = $2",
                vec![project.into(), path.into()],
            )
            .await
        }
    };
    assert_eq!(left(p, "/own").await, 0, "the person's sample is erased");
    assert_eq!(
        left(p, "/neighbour").await,
        1,
        "another visitor's sample survives"
    );
    assert_eq!(
        left(q, "/q-session").await,
        1,
        "another project's sample survives"
    );
    assert_eq!(
        left(q, "/q-visitor").await,
        1,
        "another project's sample survives"
    );
    assert_eq!(
        left(q, "/q-twin").await,
        1,
        "the same key in another project survives"
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM performance_metrics \
             WHERE project_id = $1 AND (session_id IS NOT NULL OR visitor_id = $2)",
            vec![q.into(), laptop.into()],
        )
        .await,
        0,
        "the survivors no longer point at the erased session or visitor"
    );
}
