// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A check's alerts through the real notification service and database:
//! what a run writes when no route takes its alert, and what the next run
//! does once a route does. A replaced sender cannot show this, because the
//! throttle window an alert spends is a row the notification service writes.

use super::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use temps_entities::notifications;

/// Answers every check with the status it holds.
struct Answering(AtomicU16);

#[async_trait]
impl HttpCheckTransport for Answering {
    async fn execute(
        &self,
        _: temps_credential_checks::HttpCheckRequest,
    ) -> Result<
        temps_credential_checks::HttpCheckResponse,
        temps_credential_checks::VerificationError,
    > {
        Ok(temps_credential_checks::HttpCheckResponse {
            status: self.0.load(Ordering::SeqCst),
            headers: Default::default(),
            body: b"{}".to_vec(),
        })
    }
}

/// A plaintext SMTP server on a local port that accepts every message and
/// counts them.
async fn start_counting_smtp_server(accepted: Arc<AtomicUsize>) -> u16 {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let port = listener.local_addr().expect("local address").port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let accepted = accepted.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let _ = write.write_all(b"220 local ESMTP\r\n").await;
                let mut in_data = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply: &[u8] = if in_data {
                        if line != "." {
                            continue;
                        }
                        in_data = false;
                        accepted.fetch_add(1, Ordering::SeqCst);
                        b"250 queued\r\n"
                    } else {
                        let upper = line.to_ascii_uppercase();
                        if upper.starts_with("DATA") {
                            in_data = true;
                            b"354 go ahead\r\n"
                        } else if upper.starts_with("QUIT") {
                            let _ = write.write_all(b"221 bye\r\n").await;
                            break;
                        } else {
                            b"250 ok\r\n"
                        }
                    };
                    if write.write_all(reply).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// Runs check `id` once, as the scheduler does after claiming it, and
/// returns the fingerprint the run stored.
async fn run_once(
    service: &HttpChecksService,
    db: &DatabaseConnection,
    id: i32,
    lease: &str,
) -> String {
    http_checks::Entity::update_many()
        .col_expr(
            http_checks::Column::LeaseToken,
            Expr::value(Some(lease.to_string())),
        )
        .filter(http_checks::Column::Id.eq(id))
        .exec(db)
        .await
        .expect("claim the check");
    let claimed = http_checks::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("read the check")
        .expect("the check exists");
    service.execute(claimed).await.expect("run the check");
    http_checks::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("read the check")
        .expect("the check exists")
        .last_notified_fingerprint
}

/// With a route for errors only, a check fails (delivered) and recovers. Its
/// recovery is a warning, which no route takes: that run must not spend the
/// recovery's throttle window, or the recovery stays unsent for a day after
/// the operator adds a route for warnings. The next run delivers it.
#[tokio::test]
async fn a_recovery_no_route_takes_is_delivered_once_a_route_does() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping the HTTP check alert delivery test: {error}");
            return;
        }
        Err(error) => panic!("failed to start the HTTP check alert delivery database: {error}"),
    };
    let db = test_db.connection_arc();
    let now = Utc::now();
    let project_id = projects::ActiveModel {
        name: Set("checks".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        slug: Set(format!("checks-{}", uuid::Uuid::new_v4())),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert project")
    .id;

    // The real notification service, with one destination that accepts mail
    // on a local port and a route that sends it errors only.
    let encryption = Arc::new(EncryptionService::new_from_password(
        "test-only-not-a-live-credential",
    ));
    let delivered = Arc::new(AtomicUsize::new(0));
    let smtp_port = start_counting_smtp_server(delivered.clone()).await;
    let notifier = Arc::new(temps_notifications::NotificationService::new(
        db.clone(),
        encryption.clone(),
    ));
    let provider = notifier
        .add_provider(
            "Operations".to_string(),
            "email".to_string(),
            serde_json::json!({
                "smtp_host": "127.0.0.1",
                "smtp_port": smtp_port,
                "from_address": "temps@example.com",
                "from_name": null,
                "to_addresses": ["operations@example.com"],
                "tls_mode": "None",
                "starttls_required": false,
                "accept_invalid_certs": false,
            }),
            true,
        )
        .await
        .expect("add the destination");
    let routing = temps_notifications::NotificationRoutingService::new(db.clone());
    let route = routing
        .list(1, 20)
        .await
        .expect("list routes")
        .items
        .into_iter()
        .find(|route| route.provider_ids == vec![provider.id])
        .expect("the destination's route");
    let route_severities =
        |minimum: &str, maximum: &str| temps_notifications::UpdateNotificationRoute {
            min_severity: Some(minimum.to_string()),
            max_severity: Some(maximum.to_string()),
            ..Default::default()
        };
    routing
        .update(route.id, route_severities("error", "error"))
        .await
        .expect("narrow the route to errors");

    let answer = Arc::new(Answering(AtomicU16::new(401)));
    let mut service =
        HttpChecksService::new(db.clone(), encryption, notifier).expect("the HTTP checks service");
    service.transport = answer.clone();
    let mut spec = temps_credential_checks::provider_presets().remove(0).spec;
    spec.credential_header = None;
    let check_id = service
        .save(
            project_id,
            None,
            SaveHttpCheck {
                name: "Issuer".into(),
                env_var_id: None,
                secret_id: None,
                credential: None,
                kind: CheckKind::Http,
                spec: Some(spec),
                local: None,
                interval_seconds: Some(300),
                enabled: Some(true),
            },
        )
        .await
        .expect("create the check")
        .id;
    let recorded = || async {
        notifications::Entity::find()
            .count(db.as_ref())
            .await
            .expect("count recorded notifications")
    };

    // The failure is an error: the route takes it.
    let failed = run_once(&service, db.as_ref(), check_id, "run-1").await;
    assert_eq!(failed, "authentication_rejected");
    assert_eq!(
        delivered.load(Ordering::SeqCst),
        1,
        "the failure is delivered"
    );
    assert_eq!(recorded().await, 1);

    // The recovery is a warning: no route takes it. It stays pending, and
    // nothing is recorded for it, so no throttle window is spent.
    answer.0.store(200, Ordering::SeqCst);
    let pending = run_once(&service, db.as_ref(), check_id, "run-2").await;
    assert_eq!(pending, RECOVERY_PENDING_FINGERPRINT);
    assert_eq!(
        delivered.load(Ordering::SeqCst),
        1,
        "nobody takes the recovery"
    );
    assert_eq!(
        recorded().await,
        1,
        "a recovery that reaches nobody must not record a send"
    );

    // The operator adds warnings to the route. The next run, minutes later,
    // delivers the recovery that was waiting.
    routing
        .update(route.id, route_severities("warning", "error"))
        .await
        .expect("widen the route to warnings");
    let cleared = run_once(&service, db.as_ref(), check_id, "run-3").await;
    assert_eq!(
        delivered.load(Ordering::SeqCst),
        2,
        "the pending recovery is delivered on the next run"
    );
    assert_eq!(cleared, "", "a delivered recovery is no longer pending");
    assert_eq!(recorded().await, 2);
}
