// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Emails sent through providers that answer as scripted, over the real client
//! of each.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use sea_orm::ConnectionTrait;
use temps_entities::email_domain_fallbacks;
use temps_test_utils::TestDatabase;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::DeliveryAttemptOutcome::{Accepted, Refused, Skipped, Unclear};
use super::*;
use crate::providers::{EmailProviderType, SesCredentials};
use crate::services::email_service::tests::{insert_test_project, setup_test_env};
use crate::services::{CreateProviderRequest, ProviderCredentials};

/// How the stand-in answers one email.
#[derive(Debug, Clone, Copy)]
enum Answer {
    Accept,
    /// Refuse it with this HTTP status.
    Status(u16),
    /// The same, once [`Ses::let_go`] is called.
    Held(u16),
    /// Read it and cut the connection.
    HangUp,
    /// Accept it in words nobody can read.
    Garbled,
    /// Accept it and cut the connection halfway through the answer.
    CutShort,
}

/// Names the recipient, as providers do.
const REFUSAL: &str = r#"{"message":"not today, recipient@example.net"}"#;

/// A stand-in for the SES API that accepts every email once its script ran
/// out.
#[derive(Clone)]
struct Ses {
    endpoint: String,
    emails: Arc<AtomicUsize>,
    script: Arc<Mutex<VecDeque<Answer>>>,
    held: Arc<tokio::sync::Notify>,
}

impl Ses {
    async fn answering(script: impl IntoIterator<Item = Answer>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ses = Self {
            endpoint: format!("http://{}", listener.local_addr().unwrap()),
            emails: Arc::default(),
            script: Arc::new(Mutex::new(script.into_iter().collect())),
            held: Arc::default(),
        };
        let server = ses.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server = server.clone();
                tokio::spawn(async move { server.answer(stream).await });
            }
        });
        ses
    }

    async fn answer(&self, mut stream: tokio::net::TcpStream) {
        let mut request = Vec::new();
        let head = loop {
            let mut chunk = [0_u8; 16 * 1024];
            let Ok(read @ 1..) = stream.read(&mut chunk).await else {
                return;
            };
            request.extend_from_slice(&chunk[..read]);
            let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |value| value.trim().parse().unwrap());
            if request.len() >= end + 4 + length {
                break head;
            }
        };
        let mut answer = Answer::Accept;
        if head.starts_with("post /v2/email/outbound-emails") {
            self.emails.fetch_add(1, Ordering::SeqCst);
            answer = self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Answer::Accept);
        }
        let (status, body) = match answer {
            Answer::Accept => (200, r#"{"MessageId":"ses-1"}"#),
            Answer::Status(status) => (status, REFUSAL),
            Answer::Held(status) => {
                self.held.notified().await;
                (status, REFUSAL)
            }
            Answer::HangUp => return,
            Answer::Garbled => (200, "{not json"),
            Answer::CutShort => (200, r#"{"MessageId":"#),
        };
        let error = if status == 429 {
            "TooManyRequestsException"
        } else {
            "MessageRejected"
        };
        let missing = usize::from(matches!(answer, Answer::CutShort)) * 20;
        let response = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
             x-amzn-errortype: {error}\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len() + missing
        );
        let _ = stream.write_all(response.as_bytes()).await;
    }

    fn emails(&self) -> usize {
        self.emails.load(Ordering::SeqCst)
    }

    /// Wait until it holds an email back.
    async fn is_asked(&self) {
        let asked = async {
            while self.emails() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), asked)
            .await
            .expect("it is never asked");
    }

    fn let_go(&self) {
        self.held.notify_one();
    }

    fn then(&self, answer: Answer) {
        self.script.lock().unwrap().push_back(answer);
    }
}

/// A domain with its own provider and fallbacks, each answering as scripted.
struct Sender {
    db: TestDatabase,
    service: EmailService,
    domain: email_domains::Model,
    /// The providers, the domain's own first.
    providers: Vec<(Ses, i32)>,
}

impl Sender {
    /// `None` when no container runtime is available.
    async fn new(scripts: &[&[Answer]]) -> Option<Self> {
        let (db, service, provider_service, _) = setup_test_env().await?;
        let mut providers = Vec::new();
        for (index, script) in scripts.iter().enumerate() {
            let ses = Ses::answering(script.iter().copied()).await;
            let created = provider_service
                .create(CreateProviderRequest {
                    name: format!("Provider {index}"),
                    provider_type: EmailProviderType::Ses,
                    region: "eu-west-1".to_string(),
                    credentials: ProviderCredentials::Ses(SesCredentials {
                        access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                        secret_access_key: "secret".to_string(),
                        endpoint_url: Some(ses.endpoint.clone()),
                    }),
                })
                .await
                .unwrap();
            providers.push((ses, created.id));
        }
        let domain = email_domains::ActiveModel {
            provider_id: Set(providers[0].1),
            domain: Set("example.test".to_string()),
            status: Set("verified".to_string()),
            ..Default::default()
        }
        .insert(db.db.as_ref())
        .await
        .unwrap();
        for (position, (_, provider_id)) in (0..).zip(&providers[1..]) {
            email_domain_fallbacks::ActiveModel {
                domain_id: Set(domain.id),
                provider_id: Set(*provider_id),
                position: Set(position),
                status: Set("verified".to_string()),
                dns_records: Set(serde_json::json!([])),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .unwrap();
        }
        Some(Self {
            db,
            service,
            domain,
            providers,
        })
    }

    fn request(&self) -> SendEmailRequest {
        SendEmailRequest {
            from: "sender@example.test".to_string(),
            from_name: None,
            to: vec!["recipient@example.net".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "Receipt".to_string(),
            html: None,
            text: Some("body".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            tags: None,
            track_opens: false,
            track_clicks: false,
        }
    }

    async fn send(&self) -> emails::Model {
        let sent = self.service.send(self.request()).await.unwrap();
        self.service.get(sent.id).await.unwrap()
    }

    /// How many emails each provider was handed.
    fn handed(&self) -> Vec<usize> {
        self.providers.iter().map(|(ses, _)| ses.emails()).collect()
    }

    /// Provider and outcome of each attempt at `email`.
    fn attempts(&self, email: &emails::Model) -> Vec<(usize, DeliveryAttemptOutcome)> {
        recorded_attempts(email)
            .into_iter()
            .map(|attempt| {
                let index = self
                    .providers
                    .iter()
                    .position(|(_, id)| *id == attempt.provider_id);
                (index.unwrap(), attempt.outcome)
            })
            .collect()
    }

    async fn run(&self, sql: &str) {
        self.db.db.execute_unprepared(sql).await.unwrap();
    }
}

#[tokio::test]
async fn the_next_provider_sends_what_the_first_refused() {
    let Some(sender) = Sender::new(&[&[Answer::Status(400)], &[], &[]]).await else {
        return;
    };
    let email = sender.send().await;
    assert_eq!(email.status, "sent");
    assert_eq!(email.provider_id, Some(sender.providers[1].1));
    assert_eq!(
        (email.error_message.as_deref(), email.attempt_count),
        (None, Some(2))
    );
    assert_eq!(sender.handed(), [1, 1, 0]);
    assert_eq!(sender.attempts(&email), [(0, Refused), (1, Accepted)]);
    let first = &recorded_attempts(&email)[0];
    assert_eq!(first.provider_name, "Provider 0");
    assert!(first.error.as_ref().unwrap().contains("not today"));

    // The first is asked again for the next email.
    let email = sender.send().await;
    assert_eq!(email.provider_id, Some(sender.providers[0].1));
    assert_eq!(sender.attempts(&email), [(0, Accepted)]);
}

#[tokio::test]
async fn an_email_the_first_provider_may_have_sent_is_never_sent_by_another() {
    for (answer, status) in [
        (Answer::HangUp, "delivery_unknown"),
        (Answer::CutShort, "delivery_unknown"),
        (Answer::Garbled, "captured"),
        (Answer::Status(500), "captured"),
        (Answer::Status(503), "captured"),
        (Answer::Status(504), "captured"),
    ] {
        let Some(sender) = Sender::new(&[&[answer], &[]]).await else {
            return;
        };
        let email = sender.send().await;
        assert_eq!(email.status, status, "{answer:?}");
        // Nor by the same one again, which would accept it now.
        assert_eq!(sender.handed(), [1, 0], "{answer:?}");
        assert_eq!(sender.attempts(&email), [(0, Unclear)], "{answer:?}");
        if status != "captured" {
            continue;
        }

        // Not later either, when the first refuses it.
        sender.providers[0].0.then(Answer::Status(400));
        sender.service.resend(email.id).await.unwrap();
        let email = sender.service.get(email.id).await.unwrap();
        assert_eq!(email.status, "captured");
        assert_eq!(sender.handed()[1], 0);
        assert_eq!(sender.attempts(&email), [(0, Unclear), (0, Refused)]);
        sender.service.resend(email.id).await.unwrap();
        let email = sender.service.get(email.id).await.unwrap();
        assert_eq!(email.status, "sent");
        assert_eq!(email.provider_id, Some(sender.providers[0].1));
        assert_eq!(sender.handed()[1], 0);
    }
}

/// Sending too fast is a clear refusal, and the same provider may take it a
/// moment later.
#[tokio::test]
async fn a_provider_that_is_too_busy_is_asked_again() {
    let Some(sender) = Sender::new(&[&[Answer::Status(429)], &[]]).await else {
        return;
    };
    let email = sender.send().await;
    assert_eq!(email.status, "sent");
    assert_eq!(sender.handed(), [2, 0]);
    assert_eq!(sender.attempts(&email), [(0, Accepted)]);
}

#[tokio::test]
async fn a_fallback_that_may_have_sent_an_email_is_the_only_one_to_send_it_again() {
    let scripts: [&[Answer]; 2] = [&[Answer::Status(400)], &[Answer::Status(500)]];
    let Some(sender) = Sender::new(&scripts).await else {
        return;
    };
    let email = sender.send().await;
    assert_eq!(email.status, "captured");
    assert_eq!(sender.attempts(&email), [(0, Refused), (1, Unclear)]);
    let first = sender.handed()[0];

    sender.service.resend(email.id).await.unwrap();
    let email = sender.service.get(email.id).await.unwrap();
    assert_eq!(email.status, "sent");
    assert_eq!(email.provider_id, Some(sender.providers[1].1));
    assert_eq!(sender.handed()[0], first);
}

/// Temps knows that they refused it, although it could not save that at first.
#[tokio::test]
async fn refusals_that_were_hard_to_save_leave_the_email_to_every_provider() {
    let refusing = [Answer::Status(400), Answer::Status(400)];
    let Some(sender) = Sender::new(&[&refusing, &refusing]).await else {
        return;
    };
    let email = sender.send().await;
    assert_eq!(email.status, "captured");
    sender
        .run(&format!(
            "CREATE SEQUENCE saves; \
             CREATE FUNCTION lose_outcomes() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 IF nextval('saves') <= {OUTCOME_WRITE_ATTEMPTS} THEN RAISE 'lost'; END IF; \
                 RETURN NEW; END $$; \
             CREATE TRIGGER lose_outcomes BEFORE UPDATE ON emails FOR EACH ROW \
                 WHEN (NEW.status = 'captured') EXECUTE FUNCTION lose_outcomes()"
        ))
        .await;
    let error = sender.service.resend(email.id).await.unwrap_err();
    assert!(
        matches!(error, EmailError::DeliveryRejectionNotRecorded { .. }),
        "{error:?}"
    );
    let email = sender.service.get(email.id).await.unwrap();
    assert_eq!(email.status, "captured");
    let refused = [(0, Refused), (1, Refused), (0, Refused), (1, Refused)];
    assert_eq!(sender.attempts(&email), refused);

    sender
        .run(&format!(
            "UPDATE email_providers SET is_active = false WHERE id = {}",
            sender.providers[1].1
        ))
        .await;
    sender.service.resend(email.id).await.unwrap();
    let email = sender.service.get(email.id).await.unwrap();
    assert_eq!(email.status, "sent");
    assert_eq!(sender.handed(), [3, 2]);
}

#[tokio::test]
async fn nobody_sends_what_a_removed_provider_may_have_sent() {
    let scripts: [&[Answer]; 2] = [&[Answer::Status(400)], &[Answer::Status(500)]];
    let Some(sender) = Sender::new(&scripts).await else {
        return;
    };
    let email = sender.send().await;
    let handed = sender.handed();
    sender.run("DELETE FROM email_domain_fallbacks").await;

    sender.service.resend(email.id).await.unwrap();
    let email = sender.service.get(email.id).await.unwrap();
    assert_eq!(email.status, "captured");
    let reason = email.error_message.unwrap();
    assert!(reason.contains("'Provider 1' may have sent"), "{reason}");
    assert_eq!(sender.handed(), handed);
}

#[tokio::test]
async fn a_provider_that_cannot_send_is_skipped() {
    let Some(sender) = Sender::new(&[&[], &[], &[]]).await else {
        return;
    };
    let (own, first) = (sender.providers[0].1, sender.providers[1].1);
    sender
        .run(&format!(
            "UPDATE email_providers SET is_active = false WHERE id = {own}; \
             UPDATE email_domain_fallbacks SET status = 'pending' WHERE provider_id = {first}"
        ))
        .await;
    let email = sender.send().await;
    assert_eq!(email.status, "sent");
    assert_eq!(sender.handed(), [0, 0, 1]);
    assert_eq!(
        sender.attempts(&email),
        [(0, Skipped), (1, Skipped), (2, Accepted)]
    );
    assert_eq!(email.attempt_count, Some(1));

    // Nor is the domain verified at its own provider, or anywhere.
    sender
        .run(
            "UPDATE email_providers SET is_active = true; \
             UPDATE email_domains SET status = 'pending'; \
             UPDATE email_domain_fallbacks SET status = 'failed'",
        )
        .await;
    let email = sender.send().await;
    assert_eq!(email.status, "captured");
    let reason = email.error_message.clone().unwrap();
    assert!(
        reason.contains("Provider 0: Domain 'example.test' not verified"),
        "{reason}"
    );
    assert!(reason.contains("Provider 2"), "{reason}");
    assert_eq!(
        sender.attempts(&email),
        [(0, Skipped), (1, Skipped), (2, Skipped)]
    );
}

/// A provider can take a while to refuse. What an administrator changes in the
/// meantime counts for the providers after it.
#[tokio::test]
async fn a_fallback_changed_while_another_answers_is_not_used_as_it_was() {
    for (change, outcome) in [
        (
            "DELETE FROM email_domain_fallbacks WHERE provider_id = $",
            None,
        ),
        (
            "UPDATE email_providers SET is_active = false WHERE id = $",
            Some(Skipped),
        ),
        (
            "UPDATE email_domain_fallbacks SET status = 'pending' WHERE provider_id = $",
            Some(Skipped),
        ),
    ] {
        let scripts: [&[Answer]; 3] = [&[Answer::Status(400)], &[Answer::Held(400)], &[]];
        let Some(sender) = Sender::new(&scripts).await else {
            return;
        };
        let change = change.replace('$', &sender.providers[2].1.to_string());
        let (email, ()) = tokio::join!(sender.send(), async {
            sender.providers[1].0.is_asked().await;
            sender.run(&change).await;
            sender.providers[1].0.let_go();
        });
        assert_eq!(email.status, "captured", "{change}");
        assert_eq!(sender.handed(), [1, 1, 0], "{change}");
        let mut attempts = vec![(0, Refused), (1, Refused)];
        attempts.extend(outcome.map(|outcome| (2, outcome)));
        assert_eq!(sender.attempts(&email), attempts, "{change}");
    }
}

#[tokio::test]
async fn fallbacks_that_cannot_be_read_are_reported() {
    let Some(sender) = Sender::new(&[&[Answer::Status(400)], &[]]).await else {
        return;
    };
    sender
        .run("ALTER TABLE email_domain_fallbacks RENAME TO unreadable")
        .await;
    let email = sender.send().await;
    assert_eq!(email.status, "captured");
    let reason = email.error_message.unwrap();
    assert!(reason.contains("Provider 0: "), "{reason}");
    assert!(reason.contains("Temps could not read them"), "{reason}");

    // With nobody asked, the send fails instead of looking like a capture of a
    // domain that cannot send.
    sender
        .run("UPDATE email_domains SET status = 'pending'")
        .await;
    let sent = sender.service.send(sender.request()).await;
    assert!(matches!(sent, Err(EmailError::Database(_))), "{sent:?}");
    assert_eq!(sender.handed(), [1, 0]);
}

/// A new email instead of this one is what the caller must not send.
#[tokio::test]
async fn a_captured_email_says_whether_it_may_have_been_sent() {
    let refusal: &[Answer] = &[Answer::Status(400)];
    for (second, may_have_been_sent) in [(refusal, false), (&[Answer::Status(503)], true)] {
        let Some(sender) = Sender::new(&[refusal, second]).await else {
            return;
        };
        let sent = sender.service.send(sender.request()).await.unwrap();
        assert_eq!(sent.status, "captured");
        assert_eq!(sent.may_have_been_sent, may_have_been_sent);
    }
}

/// A provider names the address it refuses, and an email sent without history
/// keeps no recipient.
#[tokio::test]
async fn an_email_without_history_keeps_no_answer_that_names_its_recipient() {
    let refusal: &[Answer] = &[Answer::Status(400)];
    for (second, status) in [
        (&[][..], "sent"),
        (refusal, "captured"),
        (&[Answer::Status(500)], "captured"),
        (&[Answer::HangUp], "delivery_unknown"),
    ] {
        let Some(sender) = Sender::new(&[refusal, second]).await else {
            return;
        };
        let sent = sender
            .service
            .send_without_history(sender.request())
            .await
            .unwrap();
        let email = sender.service.get(sent.id).await.unwrap();
        assert_eq!(email.status, status);
        let stored = format!("{email:?}");
        assert!(!stored.contains("recipient@"), "{stored}");
        let refused = &recorded_attempts(&email)[0];
        assert_eq!(refused.outcome, Refused);
        let reason = refused.error.as_ref().unwrap();
        assert!(reason.contains("it refused the email"), "{reason}");

        // Any other email keeps what was answered.
        let ordinary = recorded_attempts(&sender.send().await);
        assert_eq!(ordinary[0].outcome, Accepted);
    }
}

#[tokio::test]
async fn a_domain_without_fallbacks_sends_as_before() {
    let Some(sender) = Sender::new(&[&[Answer::Status(400)]]).await else {
        return;
    };
    let email = sender.send().await;
    assert_eq!(email.status, "captured");
    let reason = email.error_message.unwrap();
    assert!(
        reason.starts_with("Send failed: Provider 'ses' send rejected"),
        "{reason}"
    );

    sender
        .run("UPDATE email_domains SET status = 'pending'")
        .await;
    let email = sender.send().await;
    assert_eq!(
        email.error_message.as_deref(),
        Some("Domain 'example.test' not verified (status: pending)")
    );
    assert_eq!(email.delivery_attempts, None);
    assert_eq!(sender.handed(), [1]);
}

#[tokio::test]
async fn an_email_every_provider_refuses_says_what_each_answered() {
    let refusal: &[Answer] = &[Answer::Status(400)];
    let Some(sender) = Sender::new(&[refusal, refusal]).await else {
        return;
    };
    let email = sender.send().await;
    assert_eq!(email.status, "captured");
    let reason = email.error_message.clone().unwrap();
    assert!(reason.contains("Provider 0: "), "{reason}");
    assert!(reason.contains("Provider 1: "), "{reason}");

    // Nobody has it, so a resend tries all of them from the start.
    sender.service.resend(email.id).await.unwrap();
    let email = sender.service.get(email.id).await.unwrap();
    assert_eq!(email.status, "sent");
    assert_eq!(
        sender.attempts(&email),
        [(0, Refused), (1, Refused), (0, Accepted)]
    );
    assert_eq!(sender.handed(), [2, 1]);
}

#[tokio::test]
async fn a_project_email_falls_back_once_and_its_key_replays_the_result() {
    let Some(sender) = Sender::new(&[&[Answer::Status(400)], &[]]).await else {
        return;
    };
    let project = insert_test_project(&sender.db, "email-fallback").await;
    sender
        .run(&format!(
            "INSERT INTO email_domain_projects (domain_id, project_id) VALUES ({}, {project})",
            sender.domain.id
        ))
        .await;
    for _ in 0..2 {
        let sent = sender
            .service
            .send_for_project(sender.request(), project, "receipt-1".to_string())
            .await
            .unwrap();
        assert_eq!(sent.status, "sent");
        let email = sender.service.get(sent.id).await.unwrap();
        assert_eq!(sender.attempts(&email), [(0, Refused), (1, Accepted)]);
    }
    assert_eq!(sender.handed(), [1, 1]);
}

/// An attempt that lost the email while its first provider answered must not go
/// on to the next, and one that read the email before another attempt at it
/// must not choose a provider from what it read.
#[tokio::test]
async fn an_attempt_that_lost_the_email_asks_no_further_provider() {
    let Some(sender) = Sender::new(&[&[]]).await else {
        return;
    };
    let project = insert_test_project(&sender.db, "email-fallback-fence").await;
    let id = Uuid::new_v4();
    sender
        .run(&format!(
            "INSERT INTO emails (id, project_id, from_address, to_addresses, subject, status) \
             VALUES ('{id}', {project}, 'sender@example.test', '[]', 's', 'queued'); \
             INSERT INTO email_idempotency_keys \
             (project_id, idempotency_key, payload_hash, email_id, lease_expires_at) \
             VALUES ({project}, 'k', 'h', '{id}', now())"
        ))
        .await;
    let email = sender.service.get(id).await.unwrap();
    let claim = |fence, attempts| {
        let (service, email) = (&sender.service, &email);
        async move {
            match service
                .claim_project_email_delivery(email, fence, attempts)
                .await
                .unwrap()
            {
                DeliveryClaim::Acquired(token) => Some(token),
                DeliveryClaim::Return(_) => None,
            }
        }
    };
    let first = claim(None, serde_json::json!([1])).await.unwrap();
    let second = claim(Some(first), serde_json::json!([1, 2])).await.unwrap();
    assert_eq!(claim(Some(first), serde_json::json!([3])).await, None);
    let stored = sender.service.get(id).await.unwrap();
    assert_eq!(stored.delivery_attempts, Some(serde_json::json!([1, 2])));

    sender.run("UPDATE emails SET status = 'captured'").await;
    assert_eq!(claim(Some(second), serde_json::json!([3])).await, None);
    assert_eq!(claim(None, serde_json::json!([3])).await, None);
}

#[test]
fn the_attempts_kept_are_bounded_and_keep_who_may_have_sent_it() {
    let route = |provider_id| Route {
        provider_id,
        name: format!("Provider {provider_id}"),
        provider_type: "ses".to_string(),
        via: Err(None),
    };
    let mut attempts = Attempts {
        all: Vec::new(),
        now: 0,
        fallbacks_unread: false,
    };
    attempts.add(&route(7), Unclear, Some(&"é".repeat(MAX_ERROR_CHARS * 2)));
    for _ in 0..MAX_RECORDED * 2 {
        attempts.add(&route(1), Refused, None);
    }
    assert_eq!(attempts.all.len(), MAX_RECORDED);
    assert_eq!(attempts.may_have_sent(), Some(7));
    let kept = attempts.all[0].error.as_ref().unwrap();
    assert_eq!(kept.chars().count(), MAX_ERROR_CHARS + 1);
    assert_eq!(attempts.made_now().len(), MAX_RECORDED);
}

#[test]
fn only_an_error_that_proves_it_counts_as_not_sent() {
    let failed = |may_have_accepted| EmailError::SendFailed {
        provider: "ses".to_string(),
        retryable: false,
        may_have_accepted,
        message: "no".to_string(),
    };
    assert!(surely_not_sent(&failed(false)));
    assert!(surely_not_sent(&EmailError::AwsSes(
        "no subject".to_string()
    )));
    assert!(!surely_not_sent(&failed(true)));
    assert!(!surely_not_sent(&EmailError::ProviderError(
        "?".to_string()
    )));
    assert!(!surely_not_sent(&EmailError::Database(
        sea_orm::DbErr::Custom("?".to_string())
    )));
}
