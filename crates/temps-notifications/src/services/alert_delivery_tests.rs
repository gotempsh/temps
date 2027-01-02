// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An alert its sender keeps sending until it is received: each attempt
//! repeats nothing that was accepted, and says what came of it.

use super::*;
use temps_test_utils::TestDatabase;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Alerts {
    _database: TestDatabase,
    db: Arc<DatabaseConnection>,
    service: NotificationService,
}

impl Alerts {
    /// `None` when no container runtime is available.
    async fn new() -> Option<Self> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) => {
                let message = format!("{error:#}");
                if temps_test_utils::is_container_runtime_unavailable(&message) {
                    eprintln!("Skipping Docker-dependent notification test: {message}");
                    return None;
                }
                panic!("Failed to set up notification test database: {message}");
            }
        };
        let db = database.connection_arc();
        Some(Self {
            service: NotificationService::new(db.clone(), encryption()),
            _database: database,
            db,
        })
    }

    /// Add a routed provider that sends to `server`, and return its id.
    async fn destination(&self, name: &str, server: &MockServer) -> i32 {
        let config = serde_json::json!({
            "account_id": "0123456789abcdef",
            "api_token": "token",
            "from_address": "alerts@example.com",
            "to_addresses": ["ops@example.com"],
        });
        let provider = self
            .service
            .add_provider(
                name.to_string(),
                "cloudflare".to_string(),
                config.clone(),
                true,
            )
            .await
            .expect("the provider is added");
        let mut config = config;
        config["api_base"] = server.uri().into();
        notification_providers::ActiveModel {
            id: Set(provider.id),
            config: Set(encryption().encrypt_string(&config.to_string()).unwrap()),
            ..Default::default()
        }
        .update(self.db.as_ref())
        .await
        .expect("the provider is pointed at the test server");
        provider.id
    }

    async fn attempt(
        &self,
        id: &str,
        counted: bool,
        only: Option<&[String]>,
        excluded: &[&str],
    ) -> AlertOutcome {
        self.service
            .deliver_alert(AlertDelivery {
                notification: NotificationData {
                    id: id.to_string(),
                    title: "Cron monitor is failing".to_string(),
                    message: "Latest run: error".to_string(),
                    severity: Some("warning".to_string()),
                    ..Default::default()
                },
                excluded_provider_kinds: excluded,
                only_destinations: only,
                cloud_account: None,
                counted,
            })
            .await
            .expect("the attempt has an outcome")
    }

    /// The occurrences counted on each recorded notification.
    async fn recorded(&self) -> Vec<i32> {
        let rows = notifications::Entity::find()
            .order_by_asc(notifications::Column::Id)
            .all(self.db.as_ref())
            .await
            .expect("read the notifications");
        rows.into_iter().map(|row| row.occurrence_count).collect()
    }
}

fn encryption() -> Arc<temps_core::EncryptionService> {
    Arc::new(temps_core::EncryptionService::new_from_password(
        "alert-delivery-test",
    ))
}

async fn answering(status: u16) -> MockServer {
    let server = MockServer::start().await;
    answer(&server, status).await;
    server
}

async fn answer(server: &MockServer, status: u16) {
    server.reset().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

async fn received(server: &MockServer) -> usize {
    server.received_requests().await.unwrap_or_default().len()
}

#[tokio::test]
async fn an_alert_is_sent_again_until_it_is_accepted_and_not_after() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let server = answering(503).await;
    let id = alerts.destination("Mail", &server).await;
    let AlertOutcome::Undelivered { reason, for_good } =
        alerts.attempt("one", false, None, &[]).await
    else {
        panic!("the destination refused it");
    };
    assert!(!for_good, "it is only busy");
    assert!(reason.contains("cloudflare"), "{reason}");
    assert!(!reason.contains("127.0.0.1"), "{reason}");

    // Not throttled by its own refused attempt.
    answer(&server, 200).await;
    assert_eq!(
        alerts.attempt("one", false, None, &[]).await,
        AlertOutcome::Delivered {
            destinations: vec![format!("provider:{id}")]
        }
    );
    assert_eq!(received(&server).await, 1);

    // Its sender stopped before it could record that, and asks again.
    assert!(matches!(
        alerts.attempt("one", false, None, &[]).await,
        AlertOutcome::Delivered { .. }
    ));
    assert_eq!(received(&server).await, 1, "sent once");
    assert_eq!(alerts.recorded().await, [1], "one occurrence");
}

#[tokio::test]
async fn an_alert_held_back_says_until_when_and_is_counted_once() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let server = answering(200).await;
    alerts.destination("Mail", &server).await;
    alerts.attempt("one", false, None, &[]).await;
    for counted in [false, true] {
        let AlertOutcome::Throttled { until, accepted } =
            alerts.attempt("two", counted, None, &[]).await
        else {
            panic!("it repeats the first alert");
        };
        assert!(until > Utc::now());
        assert!(accepted, "the first one was delivered");
    }
    assert_eq!(received(&server).await, 1);
    assert_eq!(alerts.recorded().await, [2], "two occurrences");
}

#[tokio::test]
async fn an_alert_is_refused_for_good_only_when_no_destination_may_still_take_it() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let (rejecting, busy) = (answering(401).await, answering(503).await);
    let rejecting_id = alerts.destination("Expired token", &rejecting).await;
    alerts.destination("Busy", &busy).await;
    let for_good = |outcome| match outcome {
        AlertOutcome::Undelivered { for_good, .. } => for_good,
        other => panic!("nobody takes it: {other:?}"),
    };
    assert!(!for_good(alerts.attempt("one", false, None, &[]).await));

    answer(&busy, 404).await;
    assert!(for_good(alerts.attempt("one", false, None, &[]).await));

    // Settings that cannot be read are no different.
    alerts
        .db
        .execute_unprepared(&format!(
            "UPDATE notification_providers SET config = 'unreadable' WHERE id = {rejecting_id}"
        ))
        .await
        .unwrap();
    assert!(for_good(alerts.attempt("one", false, None, &[]).await));
    answer(&busy, 503).await;
    assert!(!for_good(alerts.attempt("one", false, None, &[]).await));
}

#[tokio::test]
async fn alerts_to_different_destinations_do_not_hold_each_other_back() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let (first, second) = (answering(200).await, answering(200).await);
    let first_id = alerts.destination("First", &first).await;
    let second_id = alerts.destination("Second", &second).await;
    let only =
        |ids: &[i32]| -> Vec<String> { ids.iter().map(|id| format!("provider:{id}")).collect() };
    // Two recoveries with one title, for who heard of each alarm.
    for (id, to) in [("one", first_id), ("two", second_id)] {
        let outcome = alerts.attempt(id, false, Some(&only(&[to])), &[]).await;
        assert!(matches!(outcome, AlertOutcome::Delivered { .. }), "{to}");
    }
    assert_eq!((received(&first).await, received(&second).await), (1, 1));

    let both = only(&[first_id, second_id]);
    let reversed = only(&[second_id, first_id]);
    alerts.attempt("three", false, Some(&both), &[]).await;
    let repeat = alerts.attempt("four", false, Some(&reversed), &[]).await;
    assert!(
        matches!(repeat, AlertOutcome::Throttled { .. }),
        "{repeat:?}"
    );
}

#[tokio::test]
async fn an_alert_goes_only_to_the_destinations_named() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let (first, second) = (answering(200).await, answering(200).await);
    alerts.destination("First", &first).await;
    let id = alerts.destination("Second", &second).await;
    let only = vec![format!("provider:{id}")];
    assert_eq!(
        alerts.attempt("one", false, Some(&only), &[]).await,
        AlertOutcome::Delivered {
            destinations: only.clone()
        }
    );
    assert_eq!((received(&first).await, received(&second).await), (0, 1));
}

#[tokio::test]
async fn an_alert_with_no_enabled_destination_says_so() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let server = answering(200).await;
    let id = alerts.destination("Mail", &server).await;
    let only = vec![format!("provider:{id}")];
    assert_eq!(
        alerts.attempt("one", false, None, &["cloudflare"]).await,
        AlertOutcome::NoDestination
    );
    notification_providers::ActiveModel {
        id: Set(id),
        enabled: Set(false),
        ..Default::default()
    }
    .update(alerts.db.as_ref())
    .await
    .expect("the provider is disabled");
    assert_eq!(
        alerts.attempt("one", false, Some(&only), &[]).await,
        AlertOutcome::NoDestination
    );
    assert_eq!(received(&server).await, 0);
}

#[tokio::test]
async fn a_recovery_does_not_follow_a_provider_to_another_project() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let (kept, moved) = (answering(200).await, answering(200).await);
    let kept_id = alerts.destination("Kept", &kept).await;
    let moved_id = alerts.destination("Moved", &moved).await;
    let mut projects = Vec::new();
    for slug in ["app", "other"] {
        let project = temps_entities::projects::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set(slug.to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        projects.push(project.insert(alerts.db.as_ref()).await.unwrap().id);
    }
    // Both got the page. Then one was given to another project, and the other
    // one only takes critical notifications.
    alerts
        .db
        .execute_unprepared(&format!(
            "UPDATE notification_routes SET min_severity = 'critical', max_severity = 'critical' \
                 WHERE id IN (SELECT route_id FROM notification_route_providers \
                     WHERE provider_id = {kept_id}); \
             UPDATE notification_routes SET project_filter = true, enabled = false, \
                 filtered_enabled = true \
                 WHERE id IN (SELECT route_id FROM notification_route_providers \
                     WHERE provider_id = {moved_id}); \
             INSERT INTO notification_route_projects (route_id, project_id, created_at) \
                 SELECT route_id, {}, now() FROM notification_route_providers \
                 WHERE provider_id = {moved_id}",
            projects[1]
        ))
        .await
        .unwrap();
    let only = [
        format!("provider:{kept_id}"),
        format!("provider:{moved_id}"),
    ];
    let outcome = alerts
        .service
        .deliver_alert(AlertDelivery {
            notification: NotificationData {
                id: "one".to_string(),
                title: "Resolved: Down".to_string(),
                severity: Some("warning".to_string()),
                project_id: Some(projects[0]),
                ..Default::default()
            },
            excluded_provider_kinds: &[],
            only_destinations: Some(&only),
            cloud_account: None,
            counted: false,
        })
        .await
        .unwrap();
    assert_eq!(
        outcome,
        AlertOutcome::Delivered {
            destinations: vec![only[0].clone()]
        }
    );
    assert_eq!((received(&kept).await, received(&moved).await), (1, 0));
}

#[tokio::test]
async fn an_alert_goes_to_temps_cloud_only_while_its_account_is_linked() {
    let Some(mut alerts) = Alerts::new().await else {
        return;
    };
    let cloud = Arc::new(tests::MockManagedNotificationSender::new(true, true));
    alerts.service =
        tests::service_with_managed_sender(alerts.db.clone(), encryption(), cloud.clone());
    let account = alerts.service.cloud_account().expect("it is linked");
    let attempt = |id: &'static str, account: Option<String>| {
        let service = &alerts.service;
        async move {
            let alert = AlertDelivery {
                notification: NotificationData {
                    id: id.to_string(),
                    title: id.to_string(),
                    ..Default::default()
                },
                excluded_provider_kinds: &[],
                only_destinations: None,
                cloud_account: account.as_deref(),
                counted: false,
            };
            service.deliver_alert(alert).await.unwrap()
        }
    };
    let to_cloud = AlertOutcome::Delivered {
        destinations: vec![CLOUD_DESTINATION.to_string()],
    };
    assert_eq!(attempt("one", Some(account.clone())).await, to_cloud);
    assert_eq!(attempt("two", None).await, AlertOutcome::NoDestination);
    cloud.link_again();
    assert_eq!(
        attempt("three", Some(account)).await,
        AlertOutcome::NoDestination
    );
    let linked = alerts.service.cloud_account();
    assert_eq!(attempt("four", linked).await, to_cloud);
    assert_eq!(cloud.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn an_alert_held_back_is_not_counted_again_when_it_goes_out() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let server = answering(200).await;
    alerts.destination("Mail", &server).await;
    alerts.attempt("one", false, None, &[]).await;
    alerts.attempt("two", false, None, &[]).await;
    alerts
        .db
        .execute_unprepared(
            "UPDATE notifications SET next_allowed_at = now() - interval '1 minute'",
        )
        .await
        .unwrap();
    assert!(matches!(
        alerts.attempt("two", true, None, &[]).await,
        AlertOutcome::Delivered { .. }
    ));
    let requests = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&requests[1].body).into_owned();
    assert!(body.contains("occurred 2 times"), "{body}");
}

/// Two that were held back by the same notification come due together.
#[tokio::test]
async fn of_alerts_due_together_that_repeat_each_other_one_is_sent() {
    let Some(alerts) = Alerts::new().await else {
        return;
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(300)))
        .mount(&server)
        .await;
    alerts.destination("Mail", &server).await;
    let outcomes = tokio::join!(
        alerts.attempt("one", true, None, &[]),
        alerts.attempt("two", true, None, &[]),
        alerts.attempt("three", true, None, &[]),
    );
    let outcomes = [outcomes.0, outcomes.1, outcomes.2];
    let sent = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, AlertOutcome::Delivered { .. }))
        .count();
    let held_back = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, AlertOutcome::Throttled { .. }))
        .count();
    assert_eq!((sent, held_back), (1, 2), "{outcomes:?}");
    assert_eq!(received(&server).await, 1);
}
