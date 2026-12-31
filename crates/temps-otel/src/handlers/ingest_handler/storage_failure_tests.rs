// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an OTLP exporter is answered when its batch cannot be stored, through
//! the real ingest routes. Exporters send a batch again after a 503 and drop it
//! after a 500, so for logs the status and the archive have to agree: a batch
//! that comes again is not archived, one that does not is.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::Request;
use prost::Message;
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
use tower::ServiceExt;

use super::*;
use crate::error::StorageErrorKind;
use crate::ingest::auth::OtelAuthService;
use crate::ingest::rate_limit::RateLimiter;
use crate::services::otel_service::DEFAULT_MAX_CONCURRENT_INGEST_REQUESTS;
use crate::services::{self, OtelService};
use crate::storage::OtelStorage;
use crate::test_support::MockOtelStorage;

struct Silent;

#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for Silent {
    async fn send_email(
        &self,
        _message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn send_notification(
        &self,
        _notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(false)
    }
}

#[async_trait::async_trait]
impl temps_core::JobQueue for Silent {
    async fn send(&self, _job: temps_core::jobs::Job) -> Result<(), temps_core::jobs::QueueError> {
        Ok(())
    }
    fn subscribe(&self) -> Box<dyn temps_core::jobs::JobReceiver> {
        Box::new(Silent)
    }
}

#[async_trait::async_trait]
impl temps_core::jobs::JobReceiver for Silent {
    async fn recv(&mut self) -> Result<temps_core::jobs::Job, temps_core::jobs::QueueError> {
        std::future::pending().await
    }
}

/// The ingest routes over `storage`, with a database that knows one token of
/// project 1.
fn router(storage: &MockOtelStorage) -> axum::Router {
    let token: BTreeMap<&str, sea_orm::Value> = BTreeMap::from([
        ("token_id", 1_i32.into()),
        ("permissions", serde_json::json!(["events:write"]).into()),
        ("project_id", 1_i32.into()),
        ("environment_id", Option::<i32>::None.into()),
        ("deployment_id", Option::<i32>::None.into()),
        ("project_name", "example".into()),
    ]);
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[token]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let store: Arc<dyn OtelStorage> = Arc::new(storage.clone());
    let otel_service = Arc::new(OtelService::new(
        store.clone(),
        Arc::new(OtelAuthService::new(db.clone())),
        Arc::new(RateLimiter::new(1000, Duration::from_secs(60))),
        DEFAULT_MAX_CONCURRENT_INGEST_REQUESTS,
    ));
    let metric_alert_service = Arc::new(services::MetricAlertService::new(db.clone()));
    let alarms = Arc::new(temps_alarms::AlarmService::new(
        db.clone(),
        Arc::new(Silent),
        Arc::new(Silent),
    ));
    super::super::configure_ingest_routes().with_state(OtelAppState {
        metric_alert_evaluator: Arc::new(services::MetricAlertEvaluator::new(
            metric_alert_service.clone(),
            otel_service.clone(),
            alarms.clone(),
            alarms,
            db.clone(),
            None,
            None,
        )),
        otel_service,
        metric_alert_service,
        metrics_store: None,
        metrics_write_tx: None,
        facet_service: Arc::new(services::FacetService::new(
            db.clone(),
            None,
            Arc::default(),
        )),
        dashboard_service: Arc::new(services::MetricDashboardService::new(db.clone())),
        audit_service: Arc::new(temps_core::NoopAuditLogger),
        trace_hint_tx: None,
        cross_project_service: Arc::new(services::CrossProjectTraceService::new(
            db.clone(),
            store.clone(),
        )),
        operation_trends: Arc::new(services::OperationTrendService::new(db.clone(), store)),
        otel_relay_tx: None,
        project_access_checker: None,
        cloud_backfill_progress: Arc::new(services::CloudBackfillProgressService::new(db.clone())),
        telemetry_write_modes: Arc::new(services::TelemetryWriteModeService::new(db.clone())),
        cloud_link: None,
        bulk_activation: Arc::new(services::CloudBulkActivationService::new(db)),
        cloud_backfill_source: None,
        plan_signing_key: Arc::new([0; 32]),
    })
}

/// Send one `signal` and return the status and the body of the answer.
async fn send(storage: &MockOtelStorage, signal: &str) -> (StatusCode, String) {
    use proto::collector::{logs, metrics};
    use proto::metrics::v1::{metric, number_data_point, Gauge, Metric, NumberDataPoint};

    let now = 1_700_000_000_000_000_000;
    let body = match signal {
        "logs" => logs::v1::ExportLogsServiceRequest {
            resource_logs: vec![proto::logs::v1::ResourceLogs {
                scope_logs: vec![proto::logs::v1::ScopeLogs {
                    log_records: vec![proto::logs::v1::LogRecord {
                        time_unix_nano: now,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
        .encode_to_vec(),
        "metrics" => metrics::v1::ExportMetricsServiceRequest {
            resource_metrics: vec![proto::metrics::v1::ResourceMetrics {
                scope_metrics: vec![proto::metrics::v1::ScopeMetrics {
                    metrics: vec![Metric {
                        name: "example.gauge".into(),
                        data: Some(metric::Data::Gauge(Gauge {
                            data_points: vec![NumberDataPoint {
                                time_unix_nano: now,
                                value: Some(number_data_point::Value::AsDouble(1.0)),
                                ..Default::default()
                            }],
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
        .encode_to_vec(),
        _ => crate::test_support::build_sample_trace_tree().1,
    };
    let response = router(storage)
        .oneshot(
            Request::post(format!("/otel/v1/{signal}"))
                .header("authorization", "Bearer dt_example_token")
                .header("content-type", "application/x-protobuf")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

const CAUSE: &str = "synthetic cause: table example_table";

const KINDS: [StorageErrorKind; 11] = [
    StorageErrorKind::AdapterCapacity,
    StorageErrorKind::ClickHouseNetwork,
    StorageErrorKind::ClickHouseTimeout,
    StorageErrorKind::ClickHouseSchema,
    StorageErrorKind::ClickHouseSerialization,
    StorageErrorKind::ClickHouseOther,
    StorageErrorKind::PostgresConnAcquire,
    StorageErrorKind::PostgresTransactionAborted,
    StorageErrorKind::PostgresConn,
    StorageErrorKind::PostgresQuery,
    StorageErrorKind::Precondition,
];

#[tokio::test(start_paused = true)]
async fn a_log_batch_is_either_asked_for_again_or_archived() {
    use StorageErrorKind::*;
    for kind in KINDS {
        let storage = MockOtelStorage::new();
        *storage.fail_store_logs.lock().unwrap() = Some(CAUSE.into());
        *storage.fail_store_logs_kind.lock().unwrap() = Some(kind);
        let (status, body) = send(&storage, "logs").await;
        let (expected, archived) = match kind {
            ClickHouseNetwork | ClickHouseTimeout | ClickHouseOther => {
                (StatusCode::SERVICE_UNAVAILABLE, 0)
            }
            ClickHouseSchema | ClickHouseSerialization => (StatusCode::INTERNAL_SERVER_ERROR, 1),
            // A batch PostgreSQL lost is archived and acknowledged.
            AdapterCapacity
            | PostgresConnAcquire
            | PostgresTransactionAborted
            | PostgresConn
            | PostgresQuery
            | Precondition => (StatusCode::OK, 1),
        };
        assert_eq!(status, expected, "{kind:?}: {body}");
        assert_eq!(storage.stored_archived_logs().len(), archived, "{kind:?}");
        assert!(!body.contains("synthetic"), "{kind:?} leaked: {body}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_log_batch_refused_while_migrating_is_asked_for_again() {
    let storage = MockOtelStorage::new();
    storage.refuse_writes_while_migrating();
    let (status, _) = send(&storage, "logs").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(storage.stored_archived_logs().is_empty());
}

#[tokio::test(start_paused = true)]
async fn spans_and_metrics_are_asked_for_again_only_when_that_can_help() {
    for kind in KINDS {
        let storage = MockOtelStorage::new();
        for (message, stamped) in [
            (&storage.fail_store_spans, &storage.fail_store_spans_kind),
            (
                &storage.fail_store_metrics,
                &storage.fail_store_metrics_kind,
            ),
        ] {
            *message.lock().unwrap() = Some(CAUSE.into());
            *stamped.lock().unwrap() = Some(kind);
        }
        let expected = if kind.is_transient() {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        for signal in ["traces", "metrics"] {
            let (status, body) = send(&storage, signal).await;
            assert_eq!(status, expected, "{signal} {kind:?}: {body}");
            assert!(!body.contains("synthetic"), "{kind:?} leaked: {body}");
        }
    }
}
