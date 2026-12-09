// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::sync::Mutex as StdMutex;

const TARGET: &str = "https://0123456789abcdef0123456789abcdef@errors.example.com/42";

fn encryption() -> Arc<temps_core::EncryptionService> {
    Arc::new(
        temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect("encryption"),
    )
}

/// Records sends instead of making them; answers with `status`.
#[derive(Default)]
struct RecordingTransport {
    sent: StdMutex<Vec<(String, String, Vec<u8>)>>,
    status: u16,
    refuse_target: Option<String>,
}

#[async_trait::async_trait]
impl ForwardTransport for RecordingTransport {
    async fn check_target(&self, _target: &ForwardTarget) -> Result<(), String> {
        match &self.refuse_target {
            Some(reason) => Err(reason.clone()),
            None => Ok(()),
        }
    }

    async fn send(&self, url: &Url, auth: &str, body: Bytes) -> Result<u16, String> {
        self.sent
            .lock()
            .expect("lock")
            .push((url.to_string(), auth.to_string(), body.to_vec()));
        Ok(self.status)
    }
}

#[test]
fn a_dsn_parses_into_its_envelope_endpoint_and_masks_its_key() {
    let target = parse_forward_dsn(TARGET).expect("valid");
    assert_eq!(
        target.envelope_url.as_str(),
        "https://errors.example.com/api/42/envelope/"
    );
    assert_eq!(target.public_key, "0123456789abcdef0123456789abcdef");
    assert_eq!(target.masked(), "https://***@errors.example.com/42");
    assert!(!target.masked().contains("0123456789abcdef"));

    let prefixed =
        parse_forward_dsn("https://abc123:legacysecret@errors.example.com:8443/tracker/7")
            .expect("a path prefix, a port and a legacy secret");
    assert_eq!(
        prefixed.envelope_url.as_str(),
        "https://errors.example.com:8443/tracker/api/7/envelope/"
    );
    assert_eq!(
        prefixed.dsn, "https://abc123@errors.example.com:8443/tracker/7",
        "the secret is not kept"
    );
}

#[test]
fn private_and_malformed_targets_are_refused() {
    for (dsn, expected) in [
        ("https://key@127.0.0.1/1", "BlockedHost"),
        ("https://key@localhost:9000/1", "BlockedHost"),
        ("http://key@10.0.0.5/1", "BlockedHost"),
        ("http://key@169.254.169.254/1", "BlockedHost"),
        ("https://key@[::1]/1", "BlockedHost"),
        ("ftp://key@errors.example.com/1", "Scheme"),
        ("https://errors.example.com/1", "MissingKey"),
        ("https://key@errors.example.com/project", "MissingProject"),
        ("not a dsn", "NotAUrl"),
    ] {
        let error = parse_forward_dsn(dsn).expect_err(dsn);
        assert!(
            format!("{error:?}").starts_with(expected),
            "{dsn}: {error:?}"
        );
    }
    let long = format!("https://key@{}.example.com/1", "a".repeat(600));
    assert_eq!(
        parse_forward_dsn(&long),
        Err(ForwardDsnError::TooLong {
            max: MAX_FORWARD_DSN_CHARS
        })
    );
}

#[test]
fn the_header_dsn_is_rewritten_and_the_items_are_kept_byte_for_byte() {
    let items = "\n{\"type\":\"event\",\"length\":11}\n{\"a\":\"b\"}\n\n";
    let envelope = format!(
        "{{\"event_id\":\"9ec79c33ec9942ab8353589fcb2e04dc\",\"dsn\":\"https://own@temps.example.com/1\"}}{items}"
    );
    let rewritten = rewrite_envelope_dsn(envelope.as_bytes(), "https://k@errors.example.com/42")
        .expect("rewrite");
    let text = std::str::from_utf8(&rewritten).expect("utf-8");
    let (header, rest) = text.split_once('\n').expect("a header line");
    let header: serde_json::Value = serde_json::from_str(header).expect("json header");
    assert_eq!(header["dsn"], "https://k@errors.example.com/42");
    assert_eq!(header["event_id"], "9ec79c33ec9942ab8353589fcb2e04dc");
    assert_eq!(format!("\n{rest}"), items);

    let headerless = rewrite_envelope_dsn(b"{}", "https://k@errors.example.com/42")
        .expect("a header-only envelope");
    assert_eq!(
        &headerless[..],
        br#"{"dsn":"https://k@errors.example.com/42"}"#
    );
    assert!(rewrite_envelope_dsn(b"[1]\n{}", "x").is_err());
}

#[test]
fn a_forwarded_envelope_is_recognised() {
    let mut headers = HeaderMap::new();
    assert!(!was_forwarded(&headers));
    headers.insert(FORWARDED_HEADER, http::HeaderValue::from_static("1"));
    assert!(was_forwarded(&headers));
}

#[test]
fn over_the_byte_budget_or_queue_an_envelope_is_dropped_and_counted() {
    let (forwarder, _rx, inflight) = EnvelopeForwarder::with_limits(100, 2);
    let target: Arc<str> = Arc::from("ciphertext");
    let body = |n: usize| Bytes::from(vec![b'x'; n]);
    assert_eq!(
        forwarder.offer(1, target.clone(), body(60)),
        ForwardOffer::Queued
    );
    assert_eq!(
        forwarder.offer(1, target.clone(), body(60)),
        ForwardOffer::Dropped,
        "60 more bytes do not fit the 100-byte budget"
    );
    assert_eq!(
        forwarder.offer(1, target.clone(), body(30)),
        ForwardOffer::Queued
    );
    assert_eq!(inflight.load(Ordering::Acquire), 90);
    // The queue holds two: a third that fits the budget is still dropped,
    // and its bytes are released.
    assert_eq!(
        forwarder.offer(2, target.clone(), body(5)),
        ForwardOffer::Dropped
    );
    assert_eq!(forwarder.inflight_bytes(), 90);
    assert_eq!(forwarder.status(1).dropped, 1);
    assert_eq!(forwarder.status(2).dropped, 1);
    assert_eq!(
        forwarder.status(3),
        ForwardStatus::empty(forwarder.started_at)
    );
}

#[test]
fn reset_starts_one_dsn_over_and_totals_add_up_the_rest() {
    let (forwarder, _rx, _inflight) = EnvelopeForwarder::with_limits(100, 1);
    let target: Arc<str> = Arc::from("ciphertext");
    let body = |n: usize| Bytes::from(vec![b'x'; n]);
    forwarder.offer(1, target.clone(), body(10));
    // The queue holds one: these two are dropped and counted.
    forwarder.offer(1, target.clone(), body(10));
    forwarder.offer(2, target.clone(), body(10));
    let totals = forwarder.totals();
    assert_eq!(totals.dsns, 2);
    assert_eq!(totals.dropped, 2);
    assert_eq!(totals.inflight_bytes, 10);
    assert_eq!(totals.budget_bytes, 100);

    forwarder.reset(1, false);
    assert_eq!(
        forwarder.status(1),
        ForwardStatus::empty(forwarder.started_at),
        "a DSN that stopped forwarding has no counters of its own"
    );
    assert_eq!(forwarder.status(2).dropped, 1, "another DSN is untouched");
    let totals = forwarder.totals();
    assert_eq!((totals.dsns, totals.dropped), (1, 1));
    forwarder.reset(3, false);
    assert_eq!(
        forwarder.totals().dsns,
        1,
        "stopping an unknown DSN is a no-op"
    );
}

#[test]
fn counters_say_when_they_began() {
    let (forwarder, _rx, _inflight) = EnvelopeForwarder::with_limits(100, 1);
    let target: Arc<str> = Arc::from("ciphertext");
    assert_eq!(
        forwarder.status(1).since,
        forwarder.started_at,
        "before any traffic, counting began with the server"
    );
    forwarder.offer(1, target.clone(), Bytes::from_static(b"x"));
    assert_eq!(
        forwarder.status(1).since,
        forwarder.started_at,
        "the first envelope does not move the start"
    );

    let before = Utc::now();
    forwarder.reset(1, true);
    let status = forwarder.status(1);
    assert!(status.since >= before, "a new target counts from now");
    assert!(status.since >= forwarder.started_at);
    assert_eq!((status.forwarded, status.dropped), (0, 0));
    assert_eq!(
        forwarder.totals().dsns,
        1,
        "a new target is a forwarding DSN"
    );

    forwarder.offer(1, target, Bytes::from_static(b"y"));
    assert_eq!(
        forwarder.status(1).since,
        status.since,
        "traffic after the change keeps the new start"
    );
}

#[tokio::test]
async fn the_worker_sends_with_the_target_dsn_and_records_the_outcome() {
    let encryption = encryption();
    let ciphertext: Arc<str> = Arc::from(encryption.encrypt_string(TARGET).expect("encrypt"));
    let (forwarder, rx, inflight) = EnvelopeForwarder::with_limits(1024, 8);
    let transport = Arc::new(RecordingTransport {
        status: 200,
        ..Default::default()
    });
    let mut worker = ForwardWorker::new(rx, inflight, encryption.clone(), transport.clone());

    let envelope = Bytes::from_static(b"{\"dsn\":\"https://own@temps.example.com/1\"}\n{}\n");
    assert_eq!(
        forwarder.offer(7, ciphertext.clone(), envelope.clone()),
        ForwardOffer::Queued
    );
    assert_eq!(worker.drain().await, 1);
    let sent = transport.sent.lock().expect("lock").clone();
    assert_eq!(sent.len(), 1);
    let (url, auth, body) = &sent[0];
    assert_eq!(url, "https://errors.example.com/api/42/envelope/");
    assert!(
        auth.contains("sentry_key=0123456789abcdef0123456789abcdef"),
        "{auth}"
    );
    assert!(
        std::str::from_utf8(body).expect("utf-8").starts_with(
            "{\"dsn\":\"https://0123456789abcdef0123456789abcdef@errors.example.com/42\"}"
        ),
        "{body:?}"
    );
    let status = forwarder.status(7);
    assert_eq!(status.forwarded, 1);
    assert!(status.last_success_at.is_some());
    assert_eq!(forwarder.inflight_bytes(), 0, "the bytes are released");

    // A refusal by the target is recorded, not retried.
    let refusing = Arc::new(RecordingTransport {
        status: 429,
        ..Default::default()
    });
    let (forwarder, rx, inflight) = EnvelopeForwarder::with_limits(1024, 8);
    let mut worker = ForwardWorker::new(rx, inflight, encryption, refusing);
    forwarder.offer(7, ciphertext, envelope);
    worker.drain().await;
    let status = forwarder.status(7);
    assert_eq!(status.failed, 1);
    assert_eq!(status.forwarded, 0);
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("HTTP 429")),
        "{status:?}"
    );
    assert_eq!(forwarder.inflight_bytes(), 0);
}

mod settings {
    use super::*;
    use crate::sentry::DSNService;
    use sea_orm::EntityTrait;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    #[tokio::test]
    async fn the_target_is_stored_encrypted_shown_masked_and_validated() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping DSN forwarding test: {error}");
                return;
            }
            Err(error) => panic!("DSN forwarding test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project_id = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let dsn_service = Arc::new(DSNService::new(db.clone()));
        let dsn = dsn_service
            .create_project_dsn(project_id, None, None, None, "https://temps.example.com")
            .await
            .expect("dsn");
        let (forwarder, _rx, _inflight) = EnvelopeForwarder::new();
        let forwarder = Arc::new(forwarder);
        let cookieless = Arc::new(temps_analytics::cookieless::CookielessIdentity::new(
            db.clone(),
            encryption(),
        ));
        let service = |transport: RecordingTransport| {
            DsnForwardingService::new(
                db.clone(),
                encryption(),
                dsn_service.clone(),
                forwarder.clone(),
                Arc::new(transport),
                cookieless.clone(),
            )
        };
        let accepting = service(RecordingTransport::default());

        let off = accepting.get(project_id, dsn.id).await.expect("read");
        assert_eq!(off.target, None);
        assert!(
            off.replay_forwarded,
            "a project with cookies forwards replays"
        );

        let saved = accepting
            .set(project_id, dsn.id, Some(TARGET))
            .await
            .expect("save");
        assert_eq!(
            saved.target.as_deref(),
            Some("https://***@errors.example.com/42")
        );
        assert_eq!(saved.host.as_deref(), Some("errors.example.com"));

        // At rest it is ciphertext, and ingest's cached row carries it.
        let row = temps_entities::project_dsns::Entity::find_by_id(dsn.id)
            .one(db.as_ref())
            .await
            .expect("load")
            .expect("exists");
        let stored = row.forward_dsn_encrypted.clone().expect("stored");
        assert!(!stored.contains("0123456789abcdef"), "{stored}");
        assert_eq!(
            encryption().decrypt_string(&stored).expect("decrypt"),
            TARGET
        );
        let cached = dsn_service
            .get_project_by_public_key(&dsn.public_key)
            .await
            .expect("lookup")
            .expect("active");
        assert_eq!(cached.forward_dsn_encrypted, Some(stored));
        assert!(
            !serde_json::to_string(&cached)
                .expect("json")
                .contains("forward_dsn"),
            "the column is never serialized"
        );

        let private = accepting
            .set(project_id, dsn.id, Some("https://key@192.168.1.10/3"))
            .await
            .expect_err("a private address");
        assert!(
            matches!(private, DsnForwardingError::InvalidTarget { .. }),
            "{private:?}"
        );
        let unresolvable = service(RecordingTransport {
            refuse_target: Some("errors.example.com resolves to 10.0.0.1".into()),
            ..Default::default()
        })
        .set(project_id, dsn.id, Some(TARGET))
        .await
        .expect_err("a domain that resolves to a private address");
        assert!(
            matches!(unresolvable, DsnForwardingError::UnreachableTarget { .. }),
            "{unresolvable:?}"
        );
        let own = format!("https://{}@temps.example.com/{project_id}", dsn.public_key);
        let looped = accepting
            .set(project_id, dsn.id, Some(&own))
            .await
            .expect_err("itself");
        assert!(
            matches!(looped, DsnForwardingError::SelfTarget { .. }),
            "{looped:?}"
        );
        let missing = accepting
            .set(project_id + 1000, dsn.id, Some(TARGET))
            .await
            .expect_err("another project's DSN");
        assert!(
            matches!(missing, DsnForwardingError::DsnNotFound { .. }),
            "{missing:?}"
        );

        // The counters belong to the target: saving the same one again
        // keeps them, a different one starts them over, and so does clearing.
        let counted = |forwarder: &EnvelopeForwarder| {
            forwarder.offer(dsn.id, Arc::from("ciphertext"), Bytes::from_static(b"x"));
        };
        counted(&forwarder);
        accepting
            .set(project_id, dsn.id, Some(TARGET))
            .await
            .expect("same target");
        assert!(
            forwarder.stats.load().contains_key(&dsn.id),
            "the same target keeps its counters"
        );
        let changed_at = Utc::now();
        let moved = accepting
            .set(
                project_id,
                dsn.id,
                Some("https://fedcba9876543210fedcba9876543210@other.example.com/7"),
            )
            .await
            .expect("another target");
        assert_eq!(
            moved.status,
            ForwardStatus::empty(moved.status.since),
            "a new target starts its counters over"
        );
        assert!(
            moved.status.since >= changed_at,
            "and counts from the change"
        );
        counted(&forwarder);

        let cleared = accepting
            .set(project_id, dsn.id, None)
            .await
            .expect("clear");
        assert!(
            !forwarder.stats.load().contains_key(&dsn.id),
            "clearing the target starts its counters over"
        );
        assert_eq!(cleared.target, None);

        // A cookieless project keeps no replay, so it forwards none. A
        // second service reads the mode without the first one's cache.
        sea_orm::ConnectionTrait::execute_unprepared(
            db.as_ref(),
            &format!(
                "UPDATE projects SET analytics_identity_mode = 'cookieless' WHERE id = {project_id}"
            ),
        )
        .await
        .expect("cookieless");
        let cookieless_service = DsnForwardingService::new(
            db.clone(),
            encryption(),
            dsn_service.clone(),
            forwarder.clone(),
            Arc::new(RecordingTransport::default()),
            Arc::new(temps_analytics::cookieless::CookielessIdentity::new(
                db.clone(),
                encryption(),
            )),
        );
        assert!(
            !cookieless_service
                .get(project_id, dsn.id)
                .await
                .expect("read")
                .replay_forwarded
        );
        let cached = dsn_service
            .get_project_by_public_key(&dsn.public_key)
            .await
            .expect("lookup")
            .expect("active");
        assert_eq!(
            cached.forward_dsn_encrypted, None,
            "the cache was refreshed"
        );
    }
}

#[test]
fn replay_items_are_removed_and_the_rest_kept_byte_for_byte() {
    let recording = "{\"segment_id\":0}\n[{\"type\":4}]";
    let body = format!(
        "{{\"event_id\":\"9ec79c33ec9942ab8353589fcb2e04dc\"}}\n\
         {{\"type\":\"event\"}}\n{{\"message\":\"boom\"}}\n\
         {{\"type\":\"replay_event\"}}\n{{\"replay_id\":\"r\"}}\n\
         {{\"type\":\"replay_recording\",\"length\":{}}}\n{recording}\n\
         {{\"type\":\"attachment\",\"length\":3}}\nabc\n",
        recording.len()
    );
    let stripped = without_item_types(body.as_bytes(), REPLAY_ITEM_TYPES)
        .expect("readable")
        .expect("replay removed");
    assert_eq!(
        std::str::from_utf8(&stripped).unwrap(),
        "{\"event_id\":\"9ec79c33ec9942ab8353589fcb2e04dc\"}\n\
         {\"type\":\"event\"}\n{\"message\":\"boom\"}\n\
         {\"type\":\"attachment\",\"length\":3}\nabc\n"
    );
}

#[test]
fn an_envelope_without_replay_is_left_alone_and_a_broken_one_is_refused() {
    let plain = "{}\n{\"type\":\"event\"}\n{\"message\":\"boom\"}\n";
    assert_eq!(
        without_item_types(plain.as_bytes(), REPLAY_ITEM_TYPES).expect("readable"),
        None
    );
    let truncated = "{}\n{\"type\":\"replay_recording\",\"length\":99}\nshort";
    assert!(without_item_types(truncated.as_bytes(), REPLAY_ITEM_TYPES).is_err());
    let garbled = "{}\nnot json\npayload\n";
    assert!(without_item_types(garbled.as_bytes(), REPLAY_ITEM_TYPES).is_err());
}
