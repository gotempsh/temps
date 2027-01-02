// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deliveries to destinations that accept a connection and then say nothing.
//!
//! Limits are short where a test can inject them. Where the production limits
//! apply, the test waits until the destination has gone silent and then moves
//! tokio's clock past the limit.

use super::tests::{episode_row, service_with_managed_sender, MockManagedNotificationSender};
use super::*;
use crate::smtp::test_server::{Behaviour, SmtpStub};
use sea_orm::{DatabaseBackend, MockDatabase};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration as StdDuration;

const SHORT: StdDuration = StdDuration::from_millis(500);
const LONG: StdDuration = StdDuration::from_secs(20);

fn encryption() -> Arc<temps_core::EncryptionService> {
    Arc::new(temps_core::EncryptionService::new_from_password(
        "notification-timeout-test",
    ))
}

fn empty_db() -> Arc<DatabaseConnection> {
    Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
}

fn alert() -> Notification {
    Notification::new("Alert", "Something broke")
}

fn email_provider(port: u16, recipients: &[&str], limits: SmtpLimits) -> EmailProvider {
    let mut provider: EmailProvider =
        serde_json::from_value(email_config(port, recipients)).unwrap();
    provider.initialize_mailer(empty_db(), limits).unwrap();
    provider
}

fn email_config(port: u16, recipients: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "smtp_host": "127.0.0.1",
        "smtp_port": port,
        "username": "mailer",
        "password": "hunter2",
        "from_address": "temps@example.com",
        "from_name": null,
        "to_addresses": recipients,
        "tls_mode": "None",
    })
}

fn email_row(id: i32, port: u16) -> notification_providers::Model {
    notification_providers::Model {
        id,
        name: format!("Mail {id}"),
        provider_type: "email".to_string(),
        config: encryption()
            .encrypt_string(&email_config(port, &["ops@example.com"]).to_string())
            .unwrap(),
        enabled: true,
        use_for_account_email: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn route_row() -> notification_routes::Model {
    notification_routes::Model {
        id: 1,
        name: "Everything".to_string(),
        enabled: true,
        min_severity: "debug".to_string(),
        max_severity: "emergency".to_string(),
        catch_all_provider_id: None,
        project_filter: false,
        sources: None,
        filtered_enabled: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn assignment(provider_id: i32) -> notification_route_providers::Model {
    notification_route_providers::Model {
        route_id: 1,
        provider_id,
        created_at: Utc::now(),
    }
}

/// The queries of one delivery: no earlier notification, the new row, the one
/// route and its providers, and no administrator role for each email provider.
fn one_delivery(db: MockDatabase, providers: &[notification_providers::Model]) -> MockDatabase {
    db.append_query_results([Vec::<notifications::Model>::new()])
        .append_query_results([vec![episode_row("{}")]])
        .append_query_results([vec![route_row()]])
        .append_query_results([providers
            .iter()
            .map(|p| assignment(p.id))
            .collect::<Vec<_>>()])
        .append_query_results([providers.to_vec()])
        .append_query_results(vec![Vec::<roles::Model>::new(); providers.len()])
}

/// Wait, on the real clock, for what a test expects to happen.
async fn eventually(what: &str, happened: impl Fn() -> bool) {
    for _ in 0..2_000 {
        if happened() {
            return;
        }
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }
    panic!("this never happened: {what}");
}

/// Let `by` pass at once.
async fn skip(by: StdDuration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

/// A server that accepts connections, reads them and answers nothing.
struct SilentServer {
    port: u16,
    connections: Arc<AtomicUsize>,
}

impl SilentServer {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                open.push(stream);
            }
        });
        Self { port, connections }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

fn timeout_of(error: &NotificationError) -> &DeliveryTimeout {
    match error {
        NotificationError::DeliveryTimeout(timeout) => timeout,
        other => panic!("expected a timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn a_stalled_smtp_server_fails_the_delivery_with_a_timeout() {
    let stub = SmtpStub::start(&[Behaviour::Silent]).await;
    let provider = email_provider(
        stub.port,
        &["a@example.com", "b@example.com"],
        SmtpLimits {
            open: SHORT,
            ..Default::default()
        },
    );
    for error in [
        provider.send(&alert()).await.unwrap_err(),
        provider.send_test(&alert()).await.unwrap_err(),
    ] {
        let timeout = timeout_of(&error);
        assert_eq!(timeout.limit, SHORT);
        assert!(!timeout.may_have_been_delivered);
        let message = error.to_string();
        assert!(message.contains("the message was not sent"), "{message}");
        for private in ["hunter2", "a@example.com", "b@example.com"] {
            assert!(!message.contains(private), "{message}");
        }
    }
    assert!(!provider.health_check().await.unwrap());
}

#[tokio::test]
async fn a_timeout_after_the_message_says_it_may_have_arrived() {
    let limits = SmtpLimits {
        message: SHORT,
        ..Default::default()
    };
    let stub = SmtpStub::start(&[Behaviour::StallAfterMessage]).await;
    let error = email_provider(stub.port, &["a@example.com", "b@example.com"], limits)
        .send(&alert())
        .await
        .unwrap_err();
    assert!(timeout_of(&error).may_have_been_delivered);
    assert!(
        error.to_string().contains("can deliver it twice"),
        "{error}"
    );

    // One recipient accepted and one stalled: delivered for an alert, which
    // must not be repeated to the first, and incomplete for a test.
    let served_then_stalled = || async {
        SmtpStub::start(&[Behaviour::CloseAfterMessage, Behaviour::StallAfterMessage]).await
    };
    let stub = served_then_stalled().await;
    email_provider(stub.port, &["a@example.com", "b@example.com"], limits)
        .send(&alert())
        .await
        .expect("the alert reached a recipient");
    let stub = served_then_stalled().await;
    let error = email_provider(stub.port, &["a@example.com", "b@example.com"], limits)
        .send_test(&alert())
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            NotificationError::EmailDelivery(EmailDeliveryError::PartialDelivery {
                accepted: 1,
                attempted: 2,
                failures,
                ..
            }) if failures.ends_with("1 timed out")
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_silent_webhook_times_out_without_naming_its_secrets() {
    let server = SilentServer::start().await;
    let provider = WebhookProvider {
        url: format!("http://127.0.0.1:{}/hooks/SECRETPATH?t=SECRET", server.port),
        method: "POST".to_string(),
        headers: [("Authorization".to_string(), "Bearer SECRET".to_string())].into(),
        timeout_secs: 1,
    };
    let client = reqwest::Client::builder().timeout(SHORT).build().unwrap();
    let error = provider
        .send_with_client(&client, &alert())
        .await
        .unwrap_err()
        .for_provider(9);
    assert!(timeout_of(&error).may_have_been_delivered);
    assert_eq!(
        error.to_string(),
        format!(
            "webhook notification provider 9 timed out after 1s while waiting for \
             http://127.0.0.1:{}; the destination may already have accepted the message, so \
             sending it again can deliver it twice",
            server.port
        )
    );
}

#[tokio::test]
async fn a_tls_handshake_that_stalls_was_certainly_not_delivered() {
    let server = SilentServer::start().await;
    let client = reqwest::Client::builder()
        .connect_timeout(SHORT)
        .timeout(LONG)
        .build()
        .unwrap();
    let slack = SlackProvider {
        webhook_url: format!("https://127.0.0.1:{}/services/SECRETPATH", server.port),
        channel: None,
    };
    let error =
        NotificationError::from(slack.send_with_client(&client, &alert()).await.unwrap_err());
    let timeout = timeout_of(&error);
    assert_eq!(timeout.provider_type, "slack");
    assert_eq!(timeout.activity, "connecting to");
    assert!(!timeout.may_have_been_delivered);
    assert!(!error.to_string().contains("SECRETPATH"), "{error}");
}

#[tokio::test]
async fn a_host_that_does_not_resolve_in_time_is_a_timeout() {
    let error = NotificationError::from(
        resolve_webhook_host(
            "hooks.example.com",
            443,
            "https://hooks.example.com",
            StdDuration::ZERO,
        )
        .await
        .unwrap_err(),
    );
    let timeout = timeout_of(&error);
    assert_eq!(timeout.activity, "resolving the host of");
    assert!(!timeout.may_have_been_delivered);
}

/// The name is resolved before the request starts, so the limit on the request
/// does not cover it.
#[tokio::test]
async fn a_provider_that_gives_up_soon_does_not_wait_longer_for_the_name() {
    let limits = HttpLimits {
        connect: StdDuration::ZERO,
        request: LONG,
    };
    let url = "https://hooks.example.com";
    let error = NotificationError::from(
        pinned_webhook_http_client(url, url, limits)
            .await
            .unwrap_err(),
    );
    let timeout = timeout_of(&error);
    assert_eq!(timeout.activity, "resolving the host of");
    assert_eq!(timeout.limit, StdDuration::ZERO);
    assert_eq!(HttpLimits::default().resolve(), RESOLVE_TIMEOUT);
}

/// A database whose server takes the connection and never answers.
async fn silent_db(server: &SilentServer) -> DatabaseConnection {
    let mut options = sea_orm::ConnectOptions::new(format!(
        "postgres://temps@127.0.0.1:{}/temps?sslmode=disable",
        server.port
    ));
    options.connect_lazy(true).acquire_timeout(LONG);
    sea_orm::Database::connect(options).await.unwrap()
}

/// A database that does not answer costs the administrators' copies, not the
/// whole delivery, whose own limit would say the message may have arrived.
#[tokio::test]
async fn a_database_that_does_not_answer_leaves_the_administrators_out() {
    let server = SilentServer::start().await;
    let db = silent_db(&server).await;
    let started = tokio::time::Instant::now();
    assert!(admin_addresses(&db, SHORT).await.is_empty());
    assert!(started.elapsed() < LONG / 2, "{:?}", started.elapsed());
    assert_eq!(server.connections(), 1, "the database was asked");
}

/// Every send can be over before the update that holds back repeats is, so a
/// database that does not answer must not keep the caller waiting for it.
#[tokio::test]
async fn a_database_that_does_not_answer_does_not_hold_up_an_accepted_notification() {
    let server = SilentServer::start().await;
    let db = silent_db(&server).await;
    let quick = CountingProvider::default();
    let providers: [&dyn NotificationProvider; 1] = [&quick];
    let alert = alert();
    let sending = send_to_all(
        &providers,
        &alert,
        hold_repeats_until(&db, 7, Utc::now(), || Some(Utc::now()), SHORT),
    );
    let accepted = tokio::time::timeout(LONG / 2, sending)
        .await
        .expect("the update has its own limit");
    assert_eq!(accepted.accepted, [0], "the acceptance still counts");
    assert_eq!(server.connections(), 1, "the database was asked");
}

/// The server confirmed the message. A caller whose time runs out while the
/// server ignores the QUIT would count it as not confirmed and send it again.
#[tokio::test]
async fn a_confirmed_email_does_not_wait_for_the_goodbye() {
    let stub = SmtpStub::start(&[Behaviour::StallOn("QUIT")]).await;
    let provider = email_provider(stub.port, &["ops@example.com"], SmtpLimits::default());
    let alert = alert();
    tokio::time::timeout(StdDuration::from_secs(4), provider.send(&alert))
        .await
        .expect("the goodbye is not waited for")
        .expect("the server confirmed the message");
    assert_eq!(stub.received(), ["ops@example.com"]);
}

/// A later address that cannot be written to says nothing about the earlier
/// recipient, who may have the message.
#[tokio::test]
async fn an_invalid_address_does_not_hide_a_possible_delivery() {
    let stub = SmtpStub::start(&[Behaviour::StallAfterMessage]).await;
    let provider = email_provider(
        stub.port,
        &[],
        SmtpLimits {
            message: SHORT,
            ..Default::default()
        },
    );
    let recipients = ["a@example.com".to_string(), "not an address".to_string()];
    let error = provider
        .send_to(&recipients, "Reset your password", "Use this link", None)
        .await
        .unwrap_err();
    assert!(timeout_of(&error).may_have_been_delivered);
}

#[test]
fn a_webhook_timeout_outside_the_accepted_range_is_clamped() {
    for (stored, used) in [(0, 1), (30, 30), (999_999, MAX_WEBHOOK_TIMEOUT_SECS)] {
        let provider = WebhookProvider {
            url: "https://hooks.example.com".to_string(),
            method: "POST".to_string(),
            headers: Default::default(),
            timeout_secs: stored,
        };
        assert_eq!(provider.limits().request, StdDuration::from_secs(used));
    }
}

#[tokio::test]
async fn cloudflare_recipients_share_one_deadline() {
    let server = SilentServer::start().await;
    let provider = CloudflareProvider {
        account_id: "account".to_string(),
        api_token: "hunter2".to_string(),
        from_address: "temps@example.com".to_string(),
        from_name: None,
        to_addresses: vec!["a@example.com".to_string(), "b@example.com".to_string()],
        api_base: Some(format!("http://127.0.0.1:{}", server.port)),
    };
    let error = provider
        .send_within(&alert(), HttpLimits::with_request(LONG), SHORT)
        .await
        .unwrap_err();
    assert!(
        timeout_of(&error).may_have_been_delivered,
        "{error}: the second recipient's certain failure must not hide the first one's doubt"
    );
    assert!(!error.to_string().contains("hunter2"), "{error}");
    assert_eq!(server.connections(), 1, "no time was left for the second");
}

/// With the production limits, from the stored row to the reported error.
#[tokio::test(start_paused = true)]
async fn a_timeout_names_the_stored_provider() {
    let stub = SmtpStub::start(&[Behaviour::Silent]).await;
    let service = NotificationService::new(empty_db(), encryption());
    let provider = service
        .load_provider(&email_row(7, stub.port))
        .await
        .unwrap();
    let error = provider.send(&alert()).await.unwrap_err();
    assert_eq!(timeout_of(&error).provider_id, Some(7));
    let message = error.to_string();
    assert!(
        message.starts_with("email notification provider 7 timed out"),
        "{message}"
    );
    assert!(!message.contains("hunter2"), "{message}");
}

#[tokio::test]
async fn a_stalled_provider_does_not_delay_the_others() {
    let stub = SmtpStub::start(&[Behaviour::Silent]).await;
    let db = one_delivery(
        MockDatabase::new(DatabaseBackend::Postgres),
        &[email_row(7, stub.port)],
    );
    let cloud = Arc::new(MockManagedNotificationSender::new(true, true));
    let service =
        service_with_managed_sender(Arc::new(db.into_connection()), encryption(), cloud.clone());

    let delivery = tokio::spawn(async move { service.deliver_notification(alert()).await });
    eventually("the second provider gets the alert", || {
        !cloud.requests.lock().unwrap().is_empty()
    })
    .await;
    eventually("the first provider is connected to", || {
        stub.connections() == 1
    })
    .await;
    assert!(!delivery.is_finished(), "the first provider still stalls");

    skip(StdDuration::from_secs(31)).await;
    let outcome = tokio::time::timeout(LONG, delivery)
        .await
        .expect("the stalled provider is given up")
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        NotificationOutcome::Delivered { destinations: 1 },
        "a timeout is a failed delivery"
    );
}

/// The server took the alert and never said so. Nobody confirmed it, so the
/// episode is not open and the next check sends it again: a second copy, not
/// an alert that is lost.
#[tokio::test]
async fn an_alert_that_timed_out_is_sent_again_even_if_it_arrived() {
    let stub = SmtpStub::start(&[Behaviour::StallAfterMessage]).await;
    let undelivered = r#"{"episode_undelivered_at":"2026-10-25T10:00:00Z"}"#;
    let mut db = MockDatabase::new(DatabaseBackend::Postgres);
    for latest in [vec![], vec![episode_row(undelivered)]] {
        db = one_delivery(
            db.append_query_results([latest]),
            &[email_row(7, stub.port)],
        )
        .append_query_results([vec![episode_row(undelivered)]]);
    }
    let service = Arc::new(NotificationService::new(
        Arc::new(db.into_connection()),
        encryption(),
    ));

    for copies in [1, 2] {
        let service = service.clone();
        let opening =
            tokio::spawn(async move { service.open_episode("reachability:4", alert()).await });
        eventually("the server takes the alert", || {
            stub.received().len() == copies
        })
        .await;
        skip(StdDuration::from_secs(61)).await;
        let opened = tokio::time::timeout(LONG, opening)
            .await
            .expect("the delivery ends")
            .unwrap()
            .unwrap();
        assert!(!opened, "nobody confirmed it, so it stays due");
    }
}

#[tokio::test]
async fn a_transactional_email_falls_back_when_a_provider_times_out() {
    let stalled = SmtpStub::start(&[Behaviour::StallAfterMessage]).await;
    let working = SmtpStub::start(&[Behaviour::Answer]).await;
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![email_row(7, stalled.port), email_row(8, working.port)]]);
    let service = NotificationService::new(Arc::new(db.into_connection()), encryption());
    let sending = tokio::spawn(async move {
        let message = EmailMessage {
            to: vec!["user@example.com".to_string()],
            from: None,
            subject: "Reset your password".to_string(),
            body: "Use this link".to_string(),
            html_body: None,
            reply_to: None,
        };
        service.send_transactional_email(message).await
    });
    eventually("the first provider takes the email", || {
        stalled.received().len() == 1
    })
    .await;
    skip(StdDuration::from_secs(61)).await;
    tokio::time::timeout(LONG, sending)
        .await
        .expect("the first provider is given up")
        .unwrap()
        .expect("the second provider delivers");
    assert_eq!(
        working.received(),
        ["user@example.com"],
        "possibly a second copy, but never none"
    );
}

#[tokio::test(start_paused = true)]
async fn a_route_test_waits_for_its_slowest_provider_only() {
    let stub = SmtpStub::start(&[Behaviour::Silent]).await;
    let providers = [email_row(7, stub.port), email_row(8, stub.port)];
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![route_row()]])
        .append_query_results([vec![assignment(7), assignment(8)]])
        // The route is not limited to some projects: neither the ones it shows
        // nor the ones it has stored.
        .append_query_results(vec![
            Vec::<temps_entities::notification_route_projects::Model>::new();
            2
        ])
        .append_query_results([providers.to_vec()])
        .append_query_results(vec![Vec::<roles::Model>::new(); 2]);
    let service = NotificationService::new(Arc::new(db.into_connection()), encryption());

    let started = tokio::time::Instant::now();
    let result = service.test_route(1).await.unwrap();
    assert!(
        started.elapsed() < StdDuration::from_secs(35),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(stub.connections(), 2);
    let ids: Vec<i32> = result.deliveries.iter().map(|d| d.provider_id).collect();
    assert_eq!(ids, [7, 8], "the results keep the route's order");
    for delivery in result.deliveries {
        assert!(matches!(delivery.status, RouteTestDeliveryStatus::Failed));
        let message = delivery.message.unwrap();
        let named = format!("email notification provider {}", delivery.provider_id);
        assert!(message.contains(&named), "{message}");
    }
}

/// More providers than may be sent to at once: the connections open together
/// stay under the limit, and every provider still gets its turn.
#[tokio::test(start_paused = true)]
async fn a_notification_opens_a_bounded_number_of_connections() {
    let server = CountingProvider::default();
    let count = MAX_CONCURRENT_DELIVERIES * 2 + 1;
    let sends: Vec<_> = (0..count).map(|_| server.clone()).collect();
    let accepted = send_to_all(
        &sends.iter().map(|p| p as _).collect::<Vec<_>>(),
        &alert(),
        async {},
    )
    .await;
    assert_eq!(accepted.accepted, (0..count).collect::<Vec<_>>());
    assert_eq!(
        server.most.load(Ordering::SeqCst),
        MAX_CONCURRENT_DELIVERIES
    );
}

/// Repeats are held back once one provider accepted the alert. Waiting for a
/// stalled one first would leave the short gap in place all that time.
#[tokio::test(start_paused = true)]
async fn an_acceptance_counts_while_another_provider_still_stalls() {
    let quick = CountingProvider::default();
    let accepted_first = AtomicUsize::new(0);
    let providers: [&dyn NotificationProvider; 3] = [&StalledProvider, &quick, &quick];
    let alert = alert();
    let sending = send_to_all(&providers, &alert, async {
        accepted_first.fetch_add(1, Ordering::SeqCst);
    });
    tokio::time::timeout(LONG, sending)
        .await
        .expect_err("one provider never answers");
    assert_eq!(accepted_first.load(Ordering::SeqCst), 1, "exactly once");
}

/// The update after the first acceptance writes to the database. The other sends
/// go on while it does, and it is finished even when they end first.
#[tokio::test(start_paused = true)]
async fn the_update_after_an_acceptance_does_not_hold_up_the_other_sends() {
    let server = CountingProvider::default();
    let updated = AtomicUsize::new(0);
    let providers: [&dyn NotificationProvider; 2] = [&server, &server];
    let alert = alert();
    let sending = send_to_all(&providers, &alert, async {
        while server.now.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(SHORT).await;
        }
        tokio::time::sleep(SHORT).await;
        updated.fetch_add(1, Ordering::SeqCst);
    });
    let accepted = tokio::time::timeout(LONG, sending)
        .await
        .expect("the second send goes on during the update");
    assert_eq!(accepted.accepted, [0, 1]);
    assert_eq!(updated.load(Ordering::SeqCst), 1);
}

/// Never answers.
struct StalledProvider;

#[async_trait]
impl NotificationProvider for StalledProvider {
    async fn initialize(&mut self, _db: Arc<DatabaseConnection>) -> Result<()> {
        Ok(())
    }

    async fn send(&self, _notification: &Notification) -> Result<()> {
        std::future::pending().await
    }

    async fn health_check(&self) -> Result<bool> {
        Ok(true)
    }
}

/// Counts how many sends are under way at the same time.
#[derive(Clone, Default)]
struct CountingProvider {
    now: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
}

#[async_trait]
impl NotificationProvider for CountingProvider {
    async fn initialize(&mut self, _db: Arc<DatabaseConnection>) -> Result<()> {
        Ok(())
    }

    async fn send(&self, _notification: &Notification) -> Result<()> {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(SHORT).await;
        self.now.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }

    async fn health_check(&self) -> Result<bool> {
        Ok(true)
    }
}
