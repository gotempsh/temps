// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sentry logs with ClickHouse turned on, through the real route, against a
//! real ClickHouse and a real TimescaleDB.

use super::*;
use crate::services::release_service::clickhouse_tests::clickhouse;
use std::io::Read;
use temps_otel::storage::clickhouse::ClickHouseOtelStorage;
use temps_otel::storage::timescaledb::{S3LogArchiver, TimescaleDbStorage};

type Uploads = Arc<std::sync::Mutex<Vec<(String, String)>>>;

/// An S3 endpoint that takes every upload: the archiver, and the path and text
/// of what it was given.
async fn archive() -> (Arc<S3LogArchiver>, Uploads) {
    let uploads = Uploads::default();
    let kept = uploads.clone();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
        let kept = kept.clone();
        async move {
            let mut text = String::new();
            flate2::read::GzDecoder::new(&body[..])
                .read_to_string(&mut text)
                .unwrap();
            kept.lock().unwrap().push((uri.path().to_string(), text));
            StatusCode::OK
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let archiver = S3LogArchiver::new(
        "us-east-1",
        Some(&endpoint),
        "test-access-key",
        "test-secret-key",
        "logs".to_string(),
        "archive".to_string(),
    )
    .await
    .unwrap();
    (Arc::new(archiver), uploads)
}

/// The first start after an upgrade serves requests before the migration has
/// created `log_events`. Reading a project's quota must not need that table: an
/// SDK drops an envelope that is refused, so a refusal there would lose logs
/// that the archive keeps.
#[tokio::test]
#[serial_test::serial]
async fn logs_sent_before_their_table_exists_are_archived() {
    let Some((config, _container)) = clickhouse().await else {
        return;
    };
    let Some(ctx) = conformance_test_context().await else {
        return;
    };
    let client = config.client();
    client
        .query("DROP TABLE log_events SYNC")
        .execute()
        .await
        .unwrap();
    let (archiver, uploads) = archive().await;
    let storage = ClickHouseOtelStorage::new(
        config,
        Arc::new(TimescaleDbStorage::with_config(
            ctx._db.connection_arc(),
            Some(archiver),
            Some(1 << 30),
            None,
        )),
        Arc::new(temps_core::FixedRetentionResolver),
        None,
    );
    let _hold = storage.hold_writes_until_migrated();
    let mut state = (*ctx.app_state).clone();
    state.otel_service = Arc::new(temps_otel::OtelService::new(
        Arc::new(storage),
        Arc::new(temps_otel::ingest::auth::OtelAuthService::new(
            ctx._db.connection_arc(),
        )),
        Arc::new(temps_otel::ingest::rate_limit::RateLimiter::new(
            1000,
            std::time::Duration::from_secs(60),
        )),
        8,
    ));
    let service = state.otel_service.clone();
    let server = TestServer::new(configure_routes().with_state(Arc::new(state)));

    let response = server
        .post(&format!(
            "/{}/envelope/?sentry_key={}",
            ctx.project_id, ctx.dsn_key
        ))
        .bytes(synthetic_log_envelope())
        .await;

    // Not stored, and said so; kept in the archive, and counted as missing.
    assert_eq!(response.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.header("x-temps-sentry-logs-stored"), "0");
    let uploads = uploads.lock().unwrap().clone();
    assert_eq!(uploads.len(), 1, "one batch, one object");
    let (path, text) = &uploads[0];
    assert!(
        path.contains(&format!("/project_{}/", ctx.project_id)),
        "{path}"
    );
    assert!(text.contains("Synthetic native log"), "{text}");
    let stats = service.pipeline_stats();
    assert_eq!((stats.logs_dropped, stats.logs_stored_s3), (1, 1));
}
