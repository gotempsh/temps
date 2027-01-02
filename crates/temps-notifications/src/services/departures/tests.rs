// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::tests::{
    refused_smtp_port, service_with_managed_sender, smtp_test_provider,
    start_recording_smtp_server, start_smtp_server_allowing, user_with_email,
};
use sea_orm::MockDatabase;
use temps_core::security_events::CloudSecurityDestination;
use temps_test_utils::TestDatabase;

/// An email provider row sending through the fake server at `port` to
/// `recipient`, stored encrypted as the service stores it.
async fn store_email_provider(
    service: &NotificationService,
    db: &DatabaseConnection,
    name: &str,
    port: u16,
    recipient: &str,
) -> notification_providers::Model {
    let now = Utc::now();
    notification_providers::ActiveModel {
        name: Set(name.to_string()),
        provider_type: Set("email".to_string()),
        config: Set(stored_email_config(service, port, recipient)),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
}

fn stored_email_config(service: &NotificationService, port: u16, recipient: &str) -> String {
    stored_email_config_from(service, port, recipient, None)
}

fn stored_email_config_from(
    service: &NotificationService,
    port: u16,
    recipient: &str,
    from_name: Option<&str>,
) -> String {
    let config = serde_json::json!({
        "smtp_host": "127.0.0.1",
        "smtp_port": port,
        "username": null,
        "password": null,
        "from_address": "temps@example.com",
        "from_name": from_name,
        "to_addresses": [recipient],
        "tls_mode": "None",
        "starttls_required": false,
        "accept_invalid_certs": false,
    });
    service
        .encryption_service
        .encrypt_string(&config.to_string())
        .unwrap()
}

fn email_destination(password: &str, from_name: &str, to: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "smtp_host": "smtp.example.test",
        "smtp_port": 587,
        "username": "alerts",
        "password": password,
        "from_address": "temps@example.test",
        "from_name": from_name,
        "to_addresses": to,
        "tls_mode": "Starttls",
    })
}

/// Editing what does not decide where messages go (a rotated password,
/// a new sender name, another bot token) takes nothing away: the change's
/// own notification still reaches those destinations.
#[test]
fn an_edit_that_keeps_the_destination_takes_nothing_away() {
    let before = email_destination("old-secret", "Temps", &["ops@example.test"]);
    let rotated = email_destination("new-secret", "Temps alerts", &["OPS@example.test"]);
    assert_eq!(departed_destination("email", &before, Some(&rotated)), None);

    let telegram = serde_json::json!({"bot_token": "1:old", "chat_id": "-100"});
    let new_bot = serde_json::json!({"bot_token": "2:new", "chat_id": "-100"});
    assert_eq!(
        departed_destination(TELEGRAM_PROVIDER_TYPE, &telegram, Some(&new_bot)),
        None
    );

    let webhook = serde_json::json!({"url": "https://hooks.example.test/a", "headers": {"x": "1"}});
    let new_header =
        serde_json::json!({"url": "https://hooks.example.test/a", "headers": {"x": "2"}});
    assert_eq!(
        departed_destination("webhook", &webhook, Some(&new_header)),
        None
    );

    // The Slack webhook decides the channel; the stored one is not sent.
    let slack =
        serde_json::json!({"webhook_url": "https://hooks.example.test/s", "channel": "#ops"});
    let renamed =
        serde_json::json!({"webhook_url": "https://hooks.example.test/s", "channel": "#all"});
    assert_eq!(departed_destination("slack", &slack, Some(&renamed)), None);

    // A new display name on the same mailbox removes nobody.
    let named = email_destination("old-secret", "Temps", &["Ops <ops@example.test>"]);
    let renamed = email_destination("old-secret", "Temps", &["Team <OPS@example.test>"]);
    assert_eq!(departed_destination("email", &named, Some(&renamed)), None);
    assert_eq!(departed_destination("email", &before, Some(&renamed)), None);

    // Adding a recipient removes nobody.
    let added = email_destination(
        "old-secret",
        "Temps",
        &["ops@example.test", "new@example.test"],
    );
    assert_eq!(departed_destination("email", &before, Some(&added)), None);
}

/// A destination that is gone, or now somewhere else, is told with what
/// it had; when only some recipients were removed, only they are told.
#[test]
fn a_destination_moved_or_removed_is_told_with_what_it_had() {
    let before = email_destination("s", "Temps", &["ops@example.test", "lead@example.test"]);
    assert_eq!(
        departed_destination("email", &before, None),
        Some(before.clone())
    );

    let mut new_server = before.clone();
    new_server["smtp_host"] = serde_json::json!("mail.elsewhere.test");
    assert_eq!(
        departed_destination("email", &before, Some(&new_server)),
        Some(before.clone())
    );

    let fewer = email_destination("s", "Temps", &["ops@example.test", "new@example.test"]);
    let told = departed_destination("email", &before, Some(&fewer)).unwrap();
    assert_eq!(
        told["to_addresses"],
        serde_json::json!(["lead@example.test"])
    );
    assert_eq!(told["smtp_host"], before["smtp_host"]);

    let slack =
        serde_json::json!({"webhook_url": "https://hooks.example.test/s", "channel": "#ops"});
    let other_hook =
        serde_json::json!({"webhook_url": "https://hooks.example.test/t", "channel": "#ops"});
    assert_eq!(
        departed_destination("slack", &slack, Some(&other_hook)),
        Some(slack.clone())
    );

    // A type without known destination fields: any change counts.
    let unknown = serde_json::json!({"a": 1});
    assert_eq!(
        departed_destination("pager", &unknown, Some(&serde_json::json!({"a": 2}))),
        Some(unknown.clone())
    );
    assert_eq!(
        departed_destination("pager", &unknown, Some(&unknown)),
        None
    );
}

/// A notice for removed recipients goes to them alone: not to the
/// provider's other recipients, and not to the administrators every
/// ordinary email notification also reaches (which would need the
/// database this provider's mock refuses).
#[tokio::test]
async fn an_email_sent_only_to_some_recipients_reaches_only_them() {
    let (port, delivered) = start_recording_smtp_server().await;
    let provider = smtp_test_provider(port, &["kept@example.test", "gone@example.test"]).await;

    provider
        .send_only_to(
            &Notification::new("Notification channel changed or removed", "Notice"),
            vec!["gone@example.test".to_string()],
        )
        .await
        .unwrap();

    assert_eq!(*delivered.lock().unwrap(), vec!["gone@example.test"]);
}

/// A departed email provider as [`NotificationService::departed_since`]
/// returns it: SMTP on `port` of this machine, telling `to`.
fn departed_email(id: i32, port: u16, to: &[&str]) -> DepartedDestination {
    let now = Utc::now();
    DepartedDestination {
        provider: notification_providers::Model {
            id,
            name: format!("Removed {id}"),
            provider_type: "email".to_string(),
            config: String::new(),
            enabled: true,
            use_for_account_email: false,
            created_at: now,
            updated_at: now,
        },
        config: serde_json::json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": port,
            "username": null,
            "password": null,
            "from_address": "temps@example.test",
            "from_name": null,
            "to_addresses": to,
            "tls_mode": "None",
            "starttls_required": false,
            "accept_invalid_certs": false,
        }),
        gone: true,
        sending: tokio::sync::Mutex::new(()),
    }
}

/// A service whose database has one administrator, `lead@example.test`,
/// and answers nothing else.
fn service_with_one_administrator() -> NotificationService {
    service_with_administrators(&["lead@example.test"])
}

fn service_with_administrators(emails: &[&str]) -> NotificationService {
    let administrators: Vec<_> = emails.iter().map(|email| user_with_email(email)).collect();
    let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([administrators]);
    NotificationService::new(
        Arc::new(db.into_connection()),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "departed-listed-administrator-test",
        )),
    )
}

/// Temps Cloud whose sends wait until they are let through.
struct HeldCloud {
    sending: tokio::sync::Notify,
    let_through: tokio::sync::Notify,
    accepted: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ManagedNotificationSender for HeldCloud {
    fn notifications_enabled(&self) -> bool {
        true
    }

    fn notifications_available(&self) -> bool {
        true
    }

    fn pseudonymize_notification_id(
        &self,
        notification_id: &str,
    ) -> std::result::Result<String, CloudNotificationError> {
        Ok(notification_id.to_string())
    }

    async fn send_managed_notification(
        &self,
        _request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError> {
        self.sending.notify_one();
        self.let_through.notified().await;
        self.accepted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn account(&self) -> Option<String> {
        None
    }

    async fn send_managed_notification_to(
        &self,
        _account: &str,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError> {
        self.send_managed_notification(request).await
    }

    async fn send_managed_notification_once(
        &self,
        _notification_id: &str,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError> {
        self.send_managed_notification(request).await
    }
}

/// Temps Cloud loses its approval while another administrator switches
/// its notifications off. The switch waits until the approval's last
/// notice was attempted, as nothing can be sent there afterwards, and
/// then has nothing of its own to tell.
#[tokio::test]
async fn switching_cloud_off_waits_for_the_notice_of_its_removed_approval() {
    let cloud = Arc::new(HeldCloud {
        sending: tokio::sync::Notify::new(),
        let_through: tokio::sync::Notify::new(),
        accepted: std::sync::atomic::AtomicUsize::new(0),
    });
    let no_approvals = || {
        Vec::<(
            temps_entities::security_notification_destinations::Model,
            Option<notification_providers::Model>,
        )>::new()
    };
    let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([no_approvals(), no_approvals()]);
    let service = Arc::new(service_with_managed_sender(
        Arc::new(db.into_connection()),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "departed-cloud-test",
        )),
        cloud.clone(),
    ));
    service.tell_departed_in_background(
        service.lock_channel_changes().await,
        DestinationSnapshot {
            providers: Vec::new(),
            temps_cloud: true,
        },
        Notification::new("Notification channel changed or removed", "Notice"),
        "SECURITY_NOTIFICATION_SETTINGS_UPDATED",
    );
    let limit = std::time::Duration::from_secs(5);
    tokio::time::timeout(limit, cloud.sending.notified())
        .await
        .expect("Temps Cloud is told that its approval was removed");

    let leaving = service.tell_before_leaving(
        temps_core::security_events::CLOUD_FEATURES_OPERATION,
        "Ada",
        None,
    );
    tokio::pin!(leaving);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut leaving)
            .await
            .is_err(),
        "Temps Cloud was switched off before its last notice was sent"
    );

    cloud.let_through.notify_one();
    tokio::time::timeout(limit, leaving)
        .await
        .expect("the switch goes on once the notice was attempted");
    assert_eq!(cloud.accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// An administrator a removed email provider also lists is told once,
/// as an administrator; the provider's other recipients are told by its
/// own notice.
#[tokio::test]
async fn a_listed_administrator_is_told_once() {
    let service = service_with_one_administrator();
    let (port, delivered) = start_recording_smtp_server().await;
    let departures = Departures {
        destinations: vec![departed_email(
            1,
            port,
            &["Lead <LEAD@example.test>", "ops@example.test"],
        )],
        tell_administrators: true,
        temps_cloud: false,
    };
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    let told = service
        .tell_departed(departures, &notice, service.lock_channel_changes().await)
        .await;

    assert_eq!(told, 1);
    let mut recipients = delivered.lock().unwrap().clone();
    recipients.sort();
    assert_eq!(recipients, vec!["lead@example.test", "ops@example.test"]);
}

/// An administrator a removed provider lists, whose server cannot reach
/// them, is still told through another removed provider.
#[tokio::test]
async fn a_listed_administrator_whose_provider_fails_is_told_through_another() {
    let service = service_with_one_administrator();
    let (port, delivered) = start_recording_smtp_server().await;
    let departures = Departures {
        destinations: vec![
            departed_email(1, refused_smtp_port().await, &["Lead <lead@example.test>"]),
            departed_email(2, port, &[]),
        ],
        tell_administrators: true,
        temps_cloud: false,
    };
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    let told = service
        .tell_departed(departures, &notice, service.lock_channel_changes().await)
        .await;

    // Neither accepted a notice of its own (the first is down, the second
    // lists nobody but the administrators); the second carried theirs.
    assert_eq!(told, 1);
    assert_eq!(*delivered.lock().unwrap(), vec!["lead@example.test"]);
}

/// The last email provider is removed, and its server limits the
/// connections of one account, as Exchange Online does at three: there is
/// no other to tell anyone through, so everybody is told through it, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_limits_connections_still_tells_everybody_it_is_removed() {
    for allowed in [3, 2, 1] {
        let administrators: Vec<String> =
            (1..=5).map(|n| format!("admin{n}@example.test")).collect();
        let listed: Vec<String> = (1..=5).map(|n| format!("ops{n}@example.test")).collect();
        fn borrowed(emails: &[String]) -> Vec<&str> {
            emails.iter().map(String::as_str).collect()
        }
        let service = service_with_administrators(&borrowed(&administrators));
        let (port, delivered) = start_smtp_server_allowing(allowed).await;
        let departures = Departures {
            destinations: vec![departed_email(1, port, &borrowed(&listed))],
            tell_administrators: true,
            temps_cloud: false,
        };
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        assert_eq!(
            service
                .tell_departed(departures, &notice, service.lock_channel_changes().await)
                .await,
            1
        );

        let mut told = delivered.lock().unwrap().clone();
        told.sort();
        assert_eq!(
            told,
            [administrators, listed].concat(),
            "{allowed} connections allowed"
        );
    }
}

/// A removed Cloudflare provider writes one message per recipient too, so
/// one it never gets an answer for does not cost the others theirs.
#[tokio::test]
async fn a_removed_cloudflare_provider_tells_the_recipients_it_can_reach() {
    use wiremock::matchers::body_partial_json;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    for (recipient, delay) in [("stall", 60), ("zoe", 0)] {
        Mock::given(body_partial_json(
            serde_json::json!({"to": format!("{recipient}@example.test")}),
        ))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(delay)))
        .expect(1)
        .mount(&server)
        .await;
    }
    let mut removed = departed_email(1, 1, &[]);
    removed.provider.provider_type = "cloudflare".to_string();
    removed.config = serde_json::json!({
        "account_id": "account",
        "api_token": "token",
        "from_address": "temps@example.test",
        "to_addresses": ["stall@example.test", "zoe@example.test"],
        "api_base": server.uri(),
    });
    let departures = Departures {
        destinations: vec![removed],
        tell_administrators: true,
        temps_cloud: false,
    };
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    let service = service_with_one_administrator();
    let told = service
        .tell_departed_within(
            departures,
            &notice,
            service.lock_channel_changes().await,
            std::time::Duration::from_secs(5),
        )
        .await;

    assert_eq!(told, 1);
}

/// An administrator the first removed email provider cannot deliver to
/// is told through the next one; each administrator is told once.
#[tokio::test]
async fn an_administrator_one_removed_provider_cannot_reach_is_told_through_the_next() {
    let service = NotificationService::new(
        Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "departed-administrators-test",
        )),
    );
    let unreachable = departed_email(1, refused_smtp_port().await, &[]);
    let (port, delivered) = start_recording_smtp_server().await;
    let reachable = departed_email(2, port, &[]);
    let also_reachable = departed_email(3, port, &[]);
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    let told = service
        .tell_administrators_departed(
            &[&unreachable, &reachable, &also_reachable],
            vec![
                "admin@example.test".to_string(),
                "root@example.test".to_string(),
            ],
            &notice,
            SECURITY_DESTINATION_TIMEOUT,
        )
        .await;

    assert_eq!(told, std::collections::HashSet::from([2]));
    let mut recipients = delivered.lock().unwrap().clone();
    recipients.sort();
    assert_eq!(recipients, vec!["admin@example.test", "root@example.test"]);
}

/// While an email provider still reaches the administrators, they lose
/// nothing: one removed from another provider's recipients is not told,
/// the other removed recipients are.
#[tokio::test]
async fn an_administrator_an_email_provider_still_reaches_is_not_told() {
    let service = service_with_one_administrator();
    let (port, delivered) = start_recording_smtp_server().await;
    let mut narrowed = departed_email(1, port, &["Lead <LEAD@example.test>", "ops@example.test"]);
    narrowed.gone = false;
    let departures = Departures {
        destinations: vec![narrowed],
        tell_administrators: false,
        temps_cloud: false,
    };
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    let told = service
        .tell_departed(departures, &notice, service.lock_channel_changes().await)
        .await;

    assert_eq!(told, 1);
    assert_eq!(*delivered.lock().unwrap(), vec!["ops@example.test"]);
}

/// A port that accepts connections and never says anything.
async fn silent_smtp_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    port
}

/// A removed email provider whose server never answers is given up on
/// after its share of the time, and the administrators are told through
/// the next one.
#[tokio::test]
async fn a_removed_provider_that_never_answers_is_given_up_on() {
    let service = NotificationService::new(
        Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "departed-silent-carrier-test",
        )),
    );
    let silent = departed_email(1, silent_smtp_port().await, &[]);
    let (port, delivered) = start_recording_smtp_server().await;
    let reachable = departed_email(2, port, &[]);
    let notice = Notification::new("Notification channel changed or removed", "Notice");
    let started = std::time::Instant::now();

    let told = service
        .tell_administrators_departed(
            &[&silent, &reachable],
            vec![
                "admin@example.test".to_string(),
                "root@example.test".to_string(),
            ],
            &notice,
            std::time::Duration::from_secs(1),
        )
        .await;

    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(told, std::collections::HashSet::from([2]));
    let mut recipients = delivered.lock().unwrap().clone();
    recipients.sort();
    assert_eq!(recipients, vec!["admin@example.test", "root@example.test"]);
}

/// Destinations that never answer hold up only themselves: one queued
/// behind as many dead ones as can be sent to at once is still told.
#[tokio::test]
async fn dead_destinations_do_not_keep_a_healthy_one_from_being_told() {
    let service = NotificationService::new(
        Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
        Arc::new(temps_core::EncryptionService::new_from_password(
            "departed-dead-destinations-test",
        )),
    );
    let silent = silent_smtp_port().await;
    let (port, delivered) = start_recording_smtp_server().await;
    let mut destinations: Vec<DepartedDestination> = (1..=SECURITY_SEND_CONCURRENCY as i32)
        .map(|id| {
            let mut dead = departed_email(id, silent, &["dead@example.test"]);
            dead.gone = false;
            dead
        })
        .collect();
    let mut healthy = departed_email(99, port, &["ops@example.test"]);
    healthy.gone = false;
    destinations.push(healthy);
    let departures = Departures {
        destinations,
        tell_administrators: false,
        temps_cloud: false,
    };
    let notice = Notification::new("Notification channel changed or removed", "Notice");
    let started = std::time::Instant::now();

    let told = service
        .tell_departed_within(
            departures,
            &notice,
            service.lock_channel_changes().await,
            std::time::Duration::from_secs(2),
        )
        .await;

    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(told, 1);
    assert_eq!(*delivered.lock().unwrap(), vec!["ops@example.test"]);
}

/// An SMTP server that takes `delay` to accept each message and records
/// the most messages it was receiving at once.
async fn start_counting_smtp_server(
    delay: std::time::Duration,
) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let receiving = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let most_seen = most.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let receiving = receiving.clone();
            let most = most.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let _ = write.write_all(b"220 slow ESMTP\r\n").await;
                let mut in_data = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    let upper = line.to_ascii_uppercase();
                    let reply: &[u8] = if in_data {
                        if line == "." {
                            in_data = false;
                            tokio::time::sleep(delay).await;
                            receiving.fetch_sub(1, Ordering::SeqCst);
                            b"250 queued\r\n"
                        } else {
                            continue;
                        }
                    } else if upper.starts_with("MAIL FROM:") {
                        let now = receiving.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        b"250 ok\r\n"
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        b"354 go ahead\r\n"
                    } else if upper.starts_with("QUIT") {
                        let _ = write.write_all(b"221 bye\r\n").await;
                        break;
                    } else {
                        b"250 ok\r\n"
                    };
                    if write.write_all(reply).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, most_seen)
}

/// A recipient queued behind as many slow sends as run at once is still
/// reached, though the batch takes longer than the limit of one.
#[tokio::test]
async fn a_recipient_queued_behind_slow_sends_gets_its_own_time() {
    let (port, _) = start_counting_smtp_server(std::time::Duration::from_millis(600)).await;
    let email = smtp_test_provider(port, &[]).await;
    let recipients: Vec<String> = (0..=security_delivery::SECURITY_EMAIL_CONCURRENCY)
        .map(|index| format!("admin{index}@example.test"))
        .collect();
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    let reached = security_delivery::mail_each(
        &email,
        recipients.clone(),
        std::time::Duration::from_secs(1),
        &notice,
    )
    .await
    .accepted;

    assert_eq!(reached.len(), recipients.len(), "{reached:?}");
}

/// Telling many recipients keeps only a few sends in flight at once.
#[tokio::test]
async fn sends_to_many_recipients_are_bounded() {
    let (port, most_open) = start_counting_smtp_server(std::time::Duration::from_millis(50)).await;
    let email = smtp_test_provider(port, &[]).await;
    let recipients: Vec<String> = (0..12)
        .map(|index| format!("admin{index}@example.test"))
        .collect();
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    let reached = security_delivery::mail_each(
        &email,
        recipients.clone(),
        std::time::Duration::from_secs(30),
        &notice,
    )
    .await
    .accepted;

    assert_eq!(reached.len(), recipients.len());
    let most_open = most_open.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        most_open <= security_delivery::SECURITY_EMAIL_CONCURRENCY,
        "{most_open} messages were being sent at once"
    );
}

/// An administrator with `email`: every email provider also writes to
/// them.
async fn store_admin(db: &DatabaseConnection, email: &str) {
    store_user(db, email, RoleType::Admin.as_str(), None).await;
}

async fn store_user(
    db: &DatabaseConnection,
    email: &str,
    role: &str,
    deleted_at: Option<DateTime<Utc>>,
) {
    let now = Utc::now();
    let role = match roles::Entity::find()
        .filter(roles::Column::Name.eq(role))
        .one(db)
        .await
        .unwrap()
    {
        Some(role) => role,
        None => roles::ActiveModel {
            name: Set(role.to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap(),
    };
    let user = users::ActiveModel {
        name: Set("Admin".to_string()),
        email: Set(email.to_string()),
        email_verified: Set(true),
        must_change_password: Set(false),
        mfa_enabled: Set(false),
        deleted_at: Set(deleted_at),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    user_roles::ActiveModel {
        user_id: Set(user.id),
        role_id: Set(role.id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
}

/// A change is reported to the destinations approved after it. The ones
/// it took away (here a provider given a new address, then approvals
/// withdrawn) are told with the configuration they had; a
/// destination still reached as before is not told twice.
#[tokio::test]
async fn a_channel_change_tells_the_destinations_it_takes_away() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) => {
            let message = format!("{error:#}");
            if temps_test_utils::is_container_runtime_unavailable(&message) {
                eprintln!("Skipping Docker-dependent notification test: {message}");
                return;
            }
            panic!("Failed to set up notification test database: {message}");
        }
    };
    let db = test_db.connection_arc();
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "departed-destination-test",
    ));
    let service = NotificationService::new(db.clone(), encryption);
    let (port, delivered) = start_recording_smtp_server().await;
    store_admin(&db, "admin@example.test").await;
    // An administrator who is also a listed recipient of a removed
    // provider.
    store_admin(&db, "Kept@example.test").await;
    store_user(&db, "platform@example.test", "platform_admin", None).await;
    // Neither administers this instance.
    store_user(&db, "gone@example.test", "admin", Some(Utc::now())).await;
    store_user(&db, "user@example.test", "user", None).await;
    let moved = store_email_provider(&service, &db, "Moved", port, "old@example.test").await;
    let kept = store_email_provider(&service, &db, "Kept", port, "kept@example.test").await;
    // Never approved: it is not told of anything.
    store_email_provider(&service, &db, "Ordinary", port, "ordinary@example.test").await;
    for provider_id in [moved.id, kept.id] {
        temps_entities::security_notification_destinations::ActiveModel {
            provider_id: Set(Some(provider_id)),
            approved_by: Set(None),
            approved_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
    }
    let notice = Notification::new("Notification channel changed or removed", "Notice");

    // A provider edited without moving it (here a new sender name, as a
    // password rotation would be) is not told.
    let before = service.snapshot_destinations().await.unwrap();
    let mut rewritten: notification_providers::ActiveModel = kept.clone().into();
    rewritten.config = Set(stored_email_config_from(
        &service,
        port,
        "kept@example.test",
        Some("Temps alerts"),
    ));
    rewritten.update(db.as_ref()).await.unwrap();
    let departures = service.departed_since(before).await.unwrap();
    assert!(departures.provider_ids().is_empty(), "{departures:?}");
    assert_eq!(
        service
            .tell_departed(departures, &notice, service.lock_channel_changes().await)
            .await,
        0
    );
    assert!(delivered.lock().unwrap().is_empty());

    // A provider is given a new address.
    let before = service.snapshot_destinations().await.unwrap();
    let mut redirected: notification_providers::ActiveModel = moved.clone().into();
    redirected.config = Set(stored_email_config(&service, port, "new@example.test"));
    redirected.update(db.as_ref()).await.unwrap();
    let departures = service.departed_since(before).await.unwrap();
    let told = service
        .tell_departed(departures, &notice, service.lock_channel_changes().await)
        .await;

    assert_eq!(told, 1);
    assert_eq!(*delivered.lock().unwrap(), vec!["old@example.test"]);

    // Neither is approved any more.
    delivered.lock().unwrap().clear();
    let before = service.snapshot_destinations().await.unwrap();
    assert_eq!(before.provider_ids().len(), 2);
    temps_entities::security_notification_destinations::Entity::delete_many()
        .exec(db.as_ref())
        .await
        .unwrap();
    let departures = service.departed_since(before).await.unwrap();
    let told = service
        .tell_departed(departures, &notice, service.lock_channel_changes().await)
        .await;

    // No email provider reaches the administrators any more, so they
    // are told too, once; while one still did (the steps above) they
    // were not. The administrator the "Kept" provider lists is told as
    // an administrator, which leaves that provider nobody of its own;
    // "Moved", the first removed provider, carries the administrators'
    // notice besides its own.
    assert_eq!(told, 1);
    let mut recipients = delivered.lock().unwrap().clone();
    recipients.sort();
    assert_eq!(
        recipients,
        vec![
            "admin@example.test",
            "kept@example.test",
            "new@example.test",
            "platform@example.test"
        ]
    );
}
