// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A usage row the database refuses is kept until it is written, on every
//! route that answers from an operator key, and across a restart.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Extension;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, TransactionTrait,
};
use temps_authz::AuthContext;
use temps_entities::ai_usage_logs;
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_test_utils::TestDatabase;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::handlers::types::{test_app_state_with_usage, AiGatewayAppState};
use crate::services::usage_recording::record_usage;
use crate::services::usage_replay::{KeptRow, UsageEntry, UsageRecord, WaitingUsage};
use crate::services::usage_service::{usage_row_insert, AiRequestContext, UsageService};
use crate::services::{NewProviderKey, TrustRequest};

const PROJECT: i32 = 7;

const CHAT_REPLY: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}"#;
const EMBEDDINGS_REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.25,0.5]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":4,"total_tokens":4}}"#;
const RESPONSES_REPLY: &str = r#"{"id":"resp_1","object":"response","created_at":1700000000,"model":"gpt-4o-mini","status":"completed","output":[],"usage":{"input_tokens":9,"output_tokens":2,"total_tokens":11}}"#;

async fn database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no container runtime for the PostgreSQL test database: {error:#}");
            None
        }
        Err(error) => panic!("test database setup failed: {error:#}"),
    }
}

/// Make the database refuse every new usage row, as if it were failing.
async fn refuse_usage_rows(db: &TestDatabase) {
    db.connection_arc()
        .execute_unprepared(
            "ALTER TABLE ai_usage_logs ADD CONSTRAINT refuse_usage_rows CHECK (false) NOT VALID",
        )
        .await
        .unwrap();
}

async fn accept_usage_rows(db: &TestDatabase) {
    db.connection_arc()
        .execute_unprepared("ALTER TABLE ai_usage_logs DROP CONSTRAINT refuse_usage_rows")
        .await
        .unwrap();
}

async fn usage_rows(db: &TestDatabase) -> Vec<ai_usage_logs::Model> {
    ai_usage_logs::Entity::find()
        .filter(ai_usage_logs::Column::ProjectId.eq(PROJECT))
        .all(db.connection_arc().as_ref())
        .await
        .unwrap()
}

/// Wait until `done` holds, failing the test after twenty seconds.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..2_000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never happened");
}

async fn until_written(db: &TestDatabase) -> Vec<ai_usage_logs::Model> {
    for _ in 0..2_000 {
        let rows = usage_rows(db).await;
        if !rows.is_empty() {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the kept usage row was never written");
}

/// A gateway whose operator OpenAI key points at `openai`.
async fn gateway(db: &TestDatabase, openai: &MockServer) -> (Arc<AiGatewayAppState>, UsageService) {
    let usage = UsageService::new(db.connection_arc());
    let state = test_app_state_with_usage(
        db.connection_arc(),
        Arc::new(temps_core::NoopAuditLogger),
        usage.clone(),
    );
    state
        .provider_key_service
        .create(NewProviderKey {
            provider: "openai",
            display_name: "Shared OpenAI key",
            api_key: "operator-key",
            base_url: Some(&openai.uri()),
            default_model: None,
            // The mock listens on loopback; trust it for this key only.
            trust: Some(TrustRequest { set_by: None }),
            capabilities: None,
        })
        .await
        .unwrap();
    (state, usage)
}

async fn post(state: Arc<AiGatewayAppState>, uri: &str, body: &str) -> StatusCode {
    let router = super::configure_gateway_routes()
        .merge(crate::handlers::configure_native_routes())
        .with_state(state)
        .layer(Extension(AuthContext::new_deployment_token(
            PROJECT,
            None,
            None,
            11,
            "app token".to_string(),
            vec![DeploymentTokenPermission::AiGatewayExecute],
        )));
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    // Read the reply to its end, as a client does.
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    status
}

/// Answer `upstream_path` with `reply`, send `body` to `uri` while the
/// database refuses usage rows, and check the row is kept, then written
/// exactly once, under its write id, when the database is back.
async fn keeps_the_row_until_it_is_written(
    uri: &str,
    body: &str,
    upstream_path: &str,
    reply: &str,
) {
    let Some(db) = database().await else {
        return;
    };
    let openai = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(upstream_path))
        .respond_with(ResponseTemplate::new(200).set_body_raw(reply, "application/json"))
        .mount(&openai)
        .await;
    let (state, usage) = gateway(&db, &openai).await;
    refuse_usage_rows(&db).await;

    assert_eq!(post(state, uri, body).await, StatusCode::OK);
    until("the refused usage row being kept", || {
        usage.waiting_rows() == 1
    })
    .await;
    assert!(usage_rows(&db).await.is_empty());

    accept_usage_rows(&db).await;
    let rows = until_written(&db).await;
    until("the written row leaving the queue", || {
        usage.waiting_rows() == 0
    })
    .await;
    // A later pass must not write it again.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let rows_after = usage_rows(&db).await;
    assert_eq!(rows_after.len(), 1, "written once: {rows_after:?}");
    assert_eq!(rows[0].status, 200);
    assert!(rows[0].write_id.is_some(), "kept rows carry a write id");
}

#[tokio::test]
async fn chat_completions_keep_a_refused_usage_row_until_it_is_written() {
    keeps_the_row_until_it_is_written(
        "/ai/v1/chat/completions",
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#,
        "/chat/completions",
        CHAT_REPLY,
    )
    .await;
}

#[tokio::test]
async fn embeddings_keep_a_refused_usage_row_until_it_is_written() {
    keeps_the_row_until_it_is_written(
        "/ai/v1/embeddings",
        r#"{"model":"text-embedding-3-small","input":"hi"}"#,
        "/embeddings",
        EMBEDDINGS_REPLY,
    )
    .await;
}

#[tokio::test]
async fn responses_keep_a_refused_usage_row_until_it_is_written() {
    keeps_the_row_until_it_is_written(
        "/ai/v1/responses",
        r#"{"model":"gpt-4o-mini","input":"hi","store":false}"#,
        "/responses",
        RESPONSES_REPLY,
    )
    .await;
}

fn kept_row(cost_microcents: i64) -> KeptRow {
    KeptRow {
        record: UsageRecord::now(UsageEntry {
            user_id: None,
            provider: "openai".to_string(),
            model: "gpt-4o-mini".to_string(),
            input_tokens: 12,
            output_tokens: 3,
            latency_ms: 40,
            status: 200,
            is_streaming: false,
            is_byok: false,
            cache: Default::default(),
            ai_context: AiRequestContext {
                project_id: Some(PROJECT),
                ..Default::default()
            },
        }),
        cost_microcents,
        counted: true,
    }
}

#[tokio::test]
async fn rows_kept_before_a_restart_are_counted_again_and_written_once() {
    let Some(db) = database().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("unwritten-usage.jsonl");
    // The process that could not write the row journals it, then stops.
    let kept = kept_row(5_000);
    let write_id = kept.record.write_id.clone();
    let before_restart = WaitingUsage::with_journal(journal.clone());
    before_restart.push(kept, None);
    before_restart.flush_journal();
    drop(before_restart);

    refuse_usage_rows(&db).await;
    let usage =
        UsageService::new(db.connection_arc()).with_unwritten_usage_journal(journal.clone());
    let ledger = usage.spend_ledger();
    assert_eq!(usage.resume_unwritten(), 1);
    // Until it is written, the row's cost counts and its project's paid
    // requests wait, as before the restart.
    assert_eq!(ledger.awaiting_rows_of(PROJECT), 1);
    assert_eq!(ledger.unrecorded_of(PROJECT), 5_000);

    accept_usage_rows(&db).await;
    let rows = until_written(&db).await;
    until("the resumed row leaving the queue", || {
        usage.waiting_rows() == 0
    })
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].write_id.as_deref(), Some(write_id.as_str()));
    assert_eq!(ledger.awaiting_rows_of(PROJECT), 0);
    assert_eq!(ledger.unrecorded_of(PROJECT), 0);
    until("the journal being removed once nothing waits", || {
        !journal.exists()
    })
    .await;
}

/// The first write's reply is lost while its insert is still running, so a
/// retry finds no row yet. It must not add a second row, then or once the
/// first write lands.
#[tokio::test]
async fn a_retry_racing_the_first_write_of_a_row_counts_it_once() {
    let Some(db) = database().await else {
        return;
    };
    let conn = db.connection_arc();
    let usage = UsageService::new(conn.clone());
    let record = kept_row(5_000).record;
    let first_write = conn.begin().await.unwrap();
    let row = ai_usage_logs::ActiveModel {
        timestamp: Set(record.at),
        provider: Set("openai".to_string()),
        model: Set("gpt-4o-mini".to_string()),
        estimated_cost_microcents: Set(4_321),
        project_id: Set(Some(PROJECT)),
        write_id: Set(Some(record.write_id.clone())),
        ..Default::default()
    };
    let inserted = first_write
        .query_one(usage_row_insert(&row, record.at, &record.write_id))
        .await
        .unwrap();
    assert!(inserted.is_some());

    let refused = usage.write_record(&record, true).await.unwrap_err();
    assert!(refused.to_string().contains("still running"), "{refused}");
    // Another row is not held up by it.
    usage.write_record(&kept_row(0).record, true).await.unwrap();
    first_write.commit().await.unwrap();

    let cost = usage.write_record(&record, true).await.unwrap();
    assert_eq!(cost, 4_321, "what the row that was written records");
    assert_eq!(usage_rows(&db).await.len(), 2);
}

/// A retry whose earlier write commits after the retry looked for its row, and
/// before it locked it, finds the row under the lock.
#[tokio::test]
async fn a_row_written_while_its_retry_was_under_way_is_not_written_again() {
    let Some(db) = database().await else {
        return;
    };
    let conn = db.connection_arc();
    let usage = UsageService::new(conn.clone());
    let record = kept_row(0).record;
    usage.write_record(&record, false).await.unwrap();
    let row = ai_usage_logs::ActiveModel {
        timestamp: Set(record.at),
        provider: Set("openai".to_string()),
        model: Set("gpt-4o-mini".to_string()),
        write_id: Set(Some(record.write_id.clone())),
        ..Default::default()
    };
    let inserted = conn
        .query_one(usage_row_insert(&row, record.at, &record.write_id))
        .await
        .unwrap();
    assert!(inserted.is_none());
    assert_eq!(usage_rows(&db).await.len(), 1);
}

/// A row refused over another's id (a sequence behind its table after a
/// restore) was not written, and must not be taken for written.
#[tokio::test]
async fn a_conflict_with_another_row_is_not_a_written_row() {
    let Some(db) = database().await else {
        return;
    };
    let usage = UsageService::new(db.connection_arc());
    usage
        .write_record(&kept_row(0).record, false)
        .await
        .unwrap();
    db.connection_arc()
        .execute_unprepared(
            "SELECT setval(pg_get_serial_sequence('ai_usage_logs', 'id'), \
             (SELECT max(id) FROM ai_usage_logs), false)",
        )
        .await
        .unwrap();
    let second = kept_row(0).record;
    assert!(usage.write_record(&second, false).await.is_err());
    assert_eq!(usage_rows(&db).await.len(), 1);
    usage.write_record(&second, true).await.unwrap();
    assert_eq!(usage_rows(&db).await.len(), 2);
}

/// An unlisted model of a self-hosted provider costs nothing, also when its
/// row cannot be written and the request names its key rather than its
/// provider.
#[tokio::test]
async fn usage_that_cannot_be_written_is_priced_as_its_provider() {
    let Some(db) = database().await else {
        return;
    };
    let key = temps_entities::ai_provider_keys::ActiveModel {
        provider: Set("openai_compatible".to_string()),
        display_name: Set("Self-hosted".to_string()),
        api_key_encrypted: Set("unused".to_string()),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(db.connection_arc().as_ref())
    .await
    .unwrap();
    refuse_usage_rows(&db).await;
    let usage = UsageService::new(db.connection_arc());
    let mut entry = kept_row(0).record.entry;
    entry.provider = format!("gateway_key:{}", key.id);
    entry.model = "house-model".to_string();
    record_usage(&usage, None, entry).await;
    assert_eq!(usage.waiting_rows(), 1);
    assert_eq!(usage.spend_ledger().unrecorded_of(PROJECT), 0);
}

/// A row whose content the database can never store is given up on at once:
/// it neither waits nor pauses its project, and its cost still counts.
#[tokio::test]
async fn a_row_the_database_can_never_store_is_given_up_on_at_once() {
    let Some(db) = database().await else {
        return;
    };
    let usage = UsageService::new(db.connection_arc());
    let mut entry = kept_row(0).record.entry;
    entry.model = "m".repeat(200);
    record_usage(&usage, None, entry.clone()).await;
    let ledger = usage.spend_ledger();
    assert_eq!(usage.waiting_rows(), 0);
    assert_eq!(ledger.awaiting_rows_of(PROJECT), 0);
    let counted = ledger.unrecorded_of(PROJECT);
    assert!(counted > 0, "the cost is counted");
    let status = usage.unwritten_usage();
    assert_eq!(
        (status.given_up_requests, status.given_up_cost_microcents),
        (1, counted)
    );

    // One kept by an earlier release goes the same way when it is replayed.
    usage.keep_unwritten(UsageRecord::now(entry), 50, None);
    until("the unwritable row leaving the queue", || {
        usage.waiting_rows() == 0
    })
    .await;
    assert_eq!(usage.unwritten_usage().given_up_requests, 2);
    assert!(usage_rows(&db).await.is_empty());
}

/// A request on the operator's key that held no budget (none was set, or a
/// signed-in user made it) counts all the same while its row waits; one made
/// with the caller's own key costs the operator nothing.
#[tokio::test(start_paused = true)]
async fn usage_waiting_to_be_written_counts_without_a_reservation() {
    // Every query fails.
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let usage = UsageService::new(db);
    let ledger = usage.spend_ledger();
    let mut byok = kept_row(0).record.entry;
    byok.is_byok = true;
    record_usage(&usage, None, byok).await;
    assert_eq!(usage.waiting_rows(), 1);
    assert_eq!(ledger.awaiting_rows_of(PROJECT), 0);
    assert_eq!(ledger.unrecorded_of(PROJECT), 0);

    record_usage(&usage, None, kept_row(0).record.entry).await;
    assert_eq!(usage.waiting_rows(), 2);
    assert_eq!(ledger.awaiting_rows_of(PROJECT), 1);
    assert!(ledger.unrecorded_of(PROJECT) > 0);
}
