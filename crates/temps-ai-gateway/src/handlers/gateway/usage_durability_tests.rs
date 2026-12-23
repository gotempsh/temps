// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A usage row the database refuses is kept until it is written, on every
//! route that answers from an operator key, and across a restart.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Extension;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use temps_authz::AuthContext;
use temps_entities::ai_usage_logs;
use temps_entities::deployment_tokens::DeploymentTokenPermission;
use temps_test_utils::TestDatabase;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::handlers::types::{test_app_state_with_usage, AiGatewayAppState};
use crate::services::budget_reservation::SpendLedger;
use crate::services::usage_replay::{KeptRow, UsageEntry, UsageRecord, WaitingUsage};
use crate::services::usage_service::{AiRequestContext, UsageService};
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
    let ledger = Arc::new(SpendLedger::default());
    let usage =
        UsageService::new(db.connection_arc()).with_unwritten_usage_journal(journal.clone());
    assert_eq!(usage.resume_unwritten(&ledger), 1);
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
