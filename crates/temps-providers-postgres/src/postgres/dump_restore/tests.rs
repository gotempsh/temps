// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::externalsvc::LoginRulesNotRecorded;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bollard::Docker;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

// ── A store that misbehaves on request ──────────────────────────────────

/// How much of an object the store sends at a time.
const STORE_CHUNK: usize = 64 * 1024;

struct Store {
    object: Bytes,
    /// Left out when empty.
    etag: String,
    /// The ETag from the second request on.
    replaced_by: Option<String>,
    /// Answer a request for a replaced object as if it asked for any.
    ignores_conditions: bool,
    /// How many bytes each response sends before its connection breaks; one
    /// without an entry is sent whole.
    breaks: VecDeque<usize>,
    /// Never answer.
    stalls: bool,
    /// Leave out the headers a store or a proxy may: the length of the whole
    /// object, and the ETag in the answer to `If-Match`.
    terse: bool,
    /// The `Range` and `If-Match` of every request.
    requests: Vec<(Option<String>, Option<String>)>,
}

type SharedStore = Arc<Mutex<Store>>;

async fn serve_object(State(store): State<SharedStore>, headers: HeaderMap) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .map(|value| value.to_str().expect("ascii header").to_string())
    };
    let stalls = store.lock().expect("store").stalls;
    if stalls {
        return std::future::pending().await;
    }
    let mut store = store.lock().expect("store");
    let (range, if_match) = (header("range"), header("if-match"));
    store.requests.push((range.clone(), if_match.clone()));
    let etag = store.etag.clone();
    let conditional = if_match.is_some();
    if let Some(replacement) = store.replaced_by.take() {
        store.etag = replacement;
    }
    if !store.ignores_conditions && if_match.is_some_and(|wanted| wanted != etag) {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    let size = store.object.len();
    let from: usize = range.as_deref().map_or(0, |range| {
        let from = range.strip_prefix("bytes=").expect("a byte range");
        from.trim_end_matches('-').parse().expect("an open range")
    });
    if range.is_some() && from >= size {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    let rest = store.object.slice(from..);
    let length = rest.len();
    let broken = store.breaks.pop_front();
    let sent = rest.slice(..broken.unwrap_or(length).min(length));
    let chunks: Vec<std::io::Result<Bytes>> = sent
        .chunks(STORE_CHUNK)
        .map(|chunk| Ok(sent.slice_ref(chunk)))
        .collect();
    let end = futures::stream::once(async move {
        broken?;
        // Breaking at once would also discard what is still on its way.
        tokio::time::sleep(Duration::from_millis(500)).await;
        Some(Err(std::io::Error::other("the store went away")))
    })
    .filter_map(std::future::ready);
    let body = futures::stream::iter(chunks).chain(end);
    let mut response = Response::builder();
    if range.is_some() || !store.terse {
        response = response.header("content-length", length);
    }
    if !etag.is_empty() && !(conditional && store.terse) {
        response = response.header("etag", etag);
    }
    if range.is_some() {
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header("content-range", format!("bytes {from}-{}/{size}", size - 1));
    }
    response
        .body(axum::body::Body::from_stream(body))
        .expect("response")
}

/// A store holding `object` under every key, changed by `setup`.
async fn store_with(
    object: &[u8],
    setup: impl FnOnce(&mut Store),
) -> (aws_sdk_s3::Client, SharedStore) {
    let mut store = Store {
        object: Bytes::copy_from_slice(object),
        etag: "\"v1\"".to_string(),
        replaced_by: None,
        ignores_conditions: false,
        breaks: VecDeque::new(),
        stalls: false,
        terse: false,
        requests: Vec::new(),
    };
    setup(&mut store);
    let store = Arc::new(Mutex::new(store));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the store");
    let address = listener.local_addr().expect("store address");
    let app = axum::Router::new()
        .route("/{bucket}/{*key}", axum::routing::get(serve_object))
        .with_state(store.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve the store") });
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new("us-east-1"))
        .force_path_style(true)
        .endpoint_url(format!("http://{address}"))
        .credentials_provider(aws_sdk_s3::config::Credentials::new(
            "test", "test", None, None, "test",
        ))
        .build();
    (aws_sdk_s3::Client::from_conf(config), store)
}

fn requests(store: &SharedStore) -> Vec<(Option<String>, Option<String>)> {
    store.lock().expect("store").requests.clone()
}

/// Never cancelled unless told to; counts how often writes were allowed.
#[derive(Default)]
struct Gate {
    cancelled: AtomicBool,
    entered: AtomicUsize,
    /// What was recorded of the project login rules.
    login_rules: Mutex<Vec<LoginRules>>,
    /// Refuse to record anything.
    records_nothing: bool,
}

#[async_trait::async_trait]
impl RestoreGate for Gate {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    async fn begin_target_writes(&self) -> std::result::Result<(), RestoreCancelled> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn record_login_rules(
        &self,
        state: LoginRules,
    ) -> std::result::Result<(), LoginRulesNotRecorded> {
        if self.records_nothing {
            return Err(LoginRulesNotRecorded {
                target: "orders".to_string(),
                reason: "the database is away".to_string(),
            });
        }
        self.login_rules.lock().expect("rules").push(state);
        Ok(())
    }
}

const UNKNOWN: KnownSize = KnownSize::Recorded(None);

fn gzip(text: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(text).expect("compress");
    encoder.finish().expect("compress")
}

/// A gzip file larger than what is checked before the restore starts.
fn large_gzip() -> Vec<u8> {
    let noise: Vec<u8> = (0..HEAD_LIMIT + 2 * 1024 * 1024)
        .map(|_| rand::random())
        .collect();
    gzip(&noise)
}

/// Read all of a backup, as a restore does.
async fn read_all(client: &aws_sdk_s3::Client) -> Result<Vec<u8>, DumpReadError> {
    let (mut object, head) = open_dump(client, "backups", "db.sql.gz", UNKNOWN, None).await?;
    let mut read = head.chunks.concat();
    while let Some(chunk) = object.next().await? {
        read.extend_from_slice(&chunk);
    }
    Ok(read)
}

// ── Reading the backup ──────────────────────────────────────────────────

#[tokio::test]
async fn a_backup_is_requested_once() {
    let object = large_gzip();
    let (client, store) = store_with(&object, |_| {}).await;

    assert!(read_all(&client).await.expect("read") == object);
    assert_eq!(requests(&store), [(None, None)]);
}

#[tokio::test]
async fn a_dropped_download_continues_with_the_next_byte() {
    let object = large_gzip();
    // In the part checked first, and after it.
    let (client, store) = store_with(&object, |store| {
        store.breaks = VecDeque::from([1_000_000, 4_000_000]);
    })
    .await;

    assert!(read_all(&client).await.expect("read") == object);

    let requests = requests(&store);
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(requests[0], (None, None));
    for (range, if_match) in &requests[1..] {
        assert_ne!(range.as_deref(), Some("bytes=0-"));
        assert!(range.is_some(), "the whole object was requested again");
        assert_eq!(if_match.as_deref(), Some("\"v1\""));
    }
}

#[tokio::test]
async fn a_backup_replaced_while_it_is_read_is_not_continued() {
    let object = large_gzip();
    for ignores_conditions in [false, true] {
        let (client, store) = store_with(&object, |store| {
            store.breaks = VecDeque::from([5_000_000]);
            store.replaced_by = Some("\"v2\"".to_string());
            store.ignores_conditions = ignores_conditions;
        })
        .await;

        let read = read_all(&client).await.map(|read| read.len());
        let error = read.expect_err("another object");

        assert!(
            matches!(error, DumpReadError::Changed { offset, .. } if offset > 0),
            "{error}"
        );
        assert_eq!(requests(&store).len(), 2, "it was retried");
    }
}

/// Any S3-compatible store will do, also behind a proxy.
#[tokio::test]
async fn a_backup_is_read_whole_from_a_store_that_leaves_headers_out() {
    let object = large_gzip();
    let (client, store) = store_with(&object, |store| {
        store.terse = true;
        store.breaks = VecDeque::from([5_000_000]);
    })
    .await;

    let checked = KnownSize::Checked(object.len() as u64);
    let (mut backup, head) = open_dump(&client, "backups", "db.sql.gz", checked, None)
        .await
        .expect("open");
    let mut read = head.chunks.concat();
    while let Some(chunk) = backup.next().await.expect("read") {
        read.extend_from_slice(&chunk);
    }
    assert!(read == object);
    assert_eq!(requests(&store).len(), 2);

    // Nobody knows its size: it ends where the response does.
    assert!(read_all(&client).await.expect("read") == object);
}

/// Without an ETag nothing tells whether the rest is of the same backup.
#[tokio::test]
async fn a_download_without_an_etag_is_read_but_not_continued() {
    let object = large_gzip();
    let (client, store) = store_with(&object, |store| store.etag.clear()).await;
    assert!(read_all(&client).await.expect("read") == object);

    store.lock().expect("store").breaks = VecDeque::from([5_000_000]);
    let read = read_all(&client).await.map(|read| read.len());
    let error = read.expect_err("no identity");
    assert!(error.to_string().contains("no ETag"), "{error}");
    assert_eq!(requests(&store).len(), 2, "it was continued");
}

/// The checked backup is still the same one when the store does not repeat its
/// ETag, so a download that drops once the restore started is continued.
#[tokio::test]
async fn a_checked_backup_is_continued_although_its_etag_is_not_repeated() {
    let object = large_gzip();
    let (client, store) = store_with(&object, |store| store.terse = true).await;
    let (size, etag) = check_dump(&client, "backups", "db.sql.gz", None)
        .await
        .expect("a whole backup");
    store.lock().expect("store").breaks = VecDeque::from([5_000_000]);

    let (mut backup, head) = open_dump(&client, "backups", "db.sql.gz", size, etag.as_deref())
        .await
        .expect("open");
    let mut read = head.chunks.concat();
    while let Some(chunk) = backup.next().await.expect("continued") {
        read.extend_from_slice(&chunk);
    }

    assert!(read == object);
    let requests = requests(&store);
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(requests[2].1.as_deref(), Some("\"v1\""));
}

#[tokio::test]
async fn more_bytes_than_were_checked_are_not_ignored() {
    // The rest comes in a chunk of its own, after all that was checked.
    let object = large_gzip();
    let checked = KnownSize::Checked((object.len() / STORE_CHUNK * STORE_CHUNK) as u64);
    let (client, _store) = store_with(&object, |store| store.terse = true).await;

    let (mut backup, _head) = open_dump(&client, "backups", "db.sql.gz", checked, None)
        .await
        .expect("open");
    let error = loop {
        match backup.next().await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the rest was ignored"),
            Err(error) => break error,
        }
    };
    assert!(error.to_string().contains("more than"), "{error}");
}

/// Some backups of 4 GiB or more were recorded with another size, and a proxy may
/// leave out the real one. Nothing but the archive then says where it ends.
#[tokio::test]
async fn a_wrongly_recorded_size_is_only_a_hint_without_a_content_length() {
    let whole = large_gzip();
    let cut = &whole[..whole.len() - 100_000];
    let half = i64::try_from(whole.len() / 2).ok();
    let double = i64::try_from(whole.len() * 2).ok();
    let exact = i64::try_from(whole.len()).ok();
    for recorded in [half, double, exact] {
        for in_place in [true, false] {
            let gate = Gate::default();
            let terse = |store: &mut Store| store.terse = true;
            let (error, _) = refused(&whole, recorded, in_place, &gate, terse).await;
            assert_eq!(
                gate.entered.load(Ordering::SeqCst),
                1,
                "{recorded:?}: {error}"
            );
        }

        // One that was cut is still found before anything is changed.
        let gate = Gate::default();
        let (error, _) = refused(cut, recorded, true, &gate, |store| store.terse = true).await;
        let message = error.to_string();
        assert!(message.contains("not a complete gzip file"), "{message}");
        assert!(message.contains("No data was changed"), "{message}");
        assert_eq!(gate.entered.load(Ordering::SeqCst), 0);
    }

    // The size a store does send must still be the recorded one.
    let gate = Gate::default();
    let (error, _) = refused(&whole, half, true, &gate, |_| {}).await;
    assert!(error.to_string().contains("was recorded with"), "{error}");
}

/// The connection breaks where the backup should end, so nothing says that it
/// does.
#[tokio::test]
async fn an_error_after_the_known_size_is_not_the_end() {
    let object = large_gzip();
    let (client, store) = store_with(&object, |store| {
        store.terse = true;
        store.breaks = VecDeque::from([object.len()]);
    })
    .await;
    let size = KnownSize::Checked(object.len() as u64);
    let (mut backup, _head) = open_dump(&client, "backups", "db.sql.gz", size, None)
        .await
        .expect("open");
    let error = loop {
        match backup.next().await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("it was taken for the end"),
            Err(error) => break error,
        }
    };
    assert!(matches!(error, DumpReadError::Read { .. }), "{error}");
    assert_eq!(requests(&store).len(), 1);

    // A size that was only recorded does not say either: the store is asked.
    store.lock().expect("store").breaks = VecDeque::from([object.len()]);
    let recorded = i64::try_from(object.len()).ok();
    let checked = check_dump(&client, "backups", "db.sql.gz", recorded).await;
    let error = checked.expect_err("no end");
    assert!(matches!(error, DumpReadError::Request { .. }), "{error}");
    assert_eq!(requests(&store).len(), 3);
}

#[test]
fn a_size_recorded_in_32_bits_is_recognised() {
    const GIB: u64 = 1 << 30;
    for (actual, recorded, same) in [
        (GIB, 1 << 30, true),
        (5 * GIB, 5 << 30, true),
        (5 * GIB, 1 << 30, true),
        (5 * GIB, 2 << 30, false),
        (GIB, 5 << 30, false),
        (GIB - 1, 1 << 30, false),
    ] {
        assert_eq!(
            is_recorded_size(actual, recorded),
            same,
            "{actual} {recorded}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_download_outlasts_half_an_hour_without_its_store() {
    let started = tokio::time::Instant::now();
    let store_is_back = || async {
        if started.elapsed() >= Duration::from_secs(30 * 60) {
            Ok(())
        } else {
            Err("the store is away")
        }
    };
    resume_retries()
        .retry_if(store_is_back, |_| true)
        .await
        .expect("continued");
}

/// Docker that stays silent about the replay is no proof that it ended.
#[tokio::test(start_paused = true)]
async fn an_unknown_end_of_the_replay_is_not_waited_for_forever() {
    let docker = Docker::connect_with_http("http://127.0.0.1:1", 5, bollard::API_DEFAULT_VERSION)
        .expect("a client");
    let service = PostgresService::new("orders".to_string(), Arc::new(docker));
    let started = tokio::time::Instant::now();
    let end = service
        .replay_exit_code("exec", REPLAY_UNKNOWN_TIMEOUT)
        .await;
    assert_eq!(end, None);
    assert!(started.elapsed() > REPLAY_UNKNOWN_TIMEOUT);
}

// ── Before the target is touched ────────────────────────────────────────

/// Restore `object` through a Docker client that reaches nothing, so
/// anything but a refusal fails differently.
async fn refused(
    object: &[u8],
    recorded_size: Option<i64>,
    in_place: bool,
    gate: &Gate,
    setup: impl FnOnce(&mut Store),
) -> (EngineError, SharedStore) {
    let (client, store) = store_with(object, setup).await;
    let docker = Docker::connect_with_http("http://127.0.0.1:1", 5, bollard::API_DEFAULT_VERSION)
        .expect("a client");
    let target = DumpTarget {
        container: "orders-db",
        username: "postgres",
        password: "test-password",
        in_place,
        unknown_timeout: REPLAY_UNKNOWN_TIMEOUT,
    };
    let error = PostgresService::new("orders".to_string(), Arc::new(docker))
        .restore_dump(
            &client,
            "backups",
            "db.sql.gz",
            recorded_size,
            &target,
            gate,
        )
        .await
        .expect_err("nothing to restore into");
    (error, store)
}

#[tokio::test]
async fn an_unusable_backup_is_refused_before_the_target_is_touched() {
    let whole = gzip(b"SELECT 1;\n");
    let size = i64::try_from(whole.len()).expect("size");
    let cut = &whole[..whole.len() - 1];
    let mut large_garbage = large_gzip();
    large_garbage[..64].fill(0);
    for (object, recorded, reason) in [
        (whole.as_slice(), Some(size + 1), "was recorded with"),
        (b"SELECT 1;\n", None, "not a complete gzip file"),
        (&large_garbage, None, "not a complete gzip file"),
        // Small enough to be checked whole.
        (cut, None, "not a complete gzip file"),
        (b"", None, "not a complete gzip file"),
    ] {
        for in_place in [false, true] {
            let gate = Gate::default();
            let (error, _) = refused(object, recorded, in_place, &gate, |_| {}).await;
            let message = error.to_string();
            assert!(message.contains(reason), "{message}");
            assert!(message.contains("No data was changed"), "{message}");
            assert!(message.contains("s3://backups/db.sql.gz"), "{message}");
            assert_eq!(gate.entered.load(Ordering::SeqCst), 0, "{message}");
        }
    }

    // 0 is how an unknown size is recorded.
    for recorded in [None, Some(0), Some(size)] {
        let gate = Gate::default();
        refused(&whole, recorded, true, &gate, |_| {}).await;
        assert_eq!(gate.entered.load(Ordering::SeqCst), 1, "{recorded:?}");
    }
}

/// In place, damage anywhere is found while the current databases are still
/// there; a new service has nothing to lose, and is not read twice.
#[tokio::test]
async fn only_a_restore_in_place_checks_the_whole_backup_first() {
    let whole = large_gzip();
    let mut damaged = whole.clone();
    let near_end = damaged.len() - 100_000;
    damaged[near_end] ^= 0xff;
    let cut = &whole[..whole.len() - 100_000];
    for object in [&damaged[..], cut] {
        for (in_place, entered) in [(true, 0), (false, 1)] {
            let gate = Gate::default();
            let (error, store) = refused(object, None, in_place, &gate, |_| {}).await;
            let message = error.to_string();
            assert_eq!(gate.entered.load(Ordering::SeqCst), entered, "{message}");
            assert_eq!(requests(&store).len(), 1, "{message}");
            if in_place {
                assert!(message.contains("not a complete gzip file"), "{message}");
                assert!(message.contains("No data was changed"), "{message}");
            }
        }
    }
}

#[tokio::test]
async fn a_backup_replaced_after_its_check_is_refused_before_the_target_is_touched() {
    let whole = large_gzip();
    for ignores_conditions in [false, true] {
        let gate = Gate::default();
        let (error, store) = refused(&whole, None, true, &gate, |store| {
            store.replaced_by = Some("\"v2\"".to_string());
            store.ignores_conditions = ignores_conditions;
        })
        .await;
        let message = error.to_string();
        assert!(message.contains("replaced meanwhile"), "{message}");
        assert!(message.contains("No data was changed"), "{message}");
        assert_eq!(gate.entered.load(Ordering::SeqCst), 0);
        assert_eq!(
            requests(&store),
            [(None, None), (None, Some("\"v1\"".to_string()))]
        );
    }

    // Nothing but its size tells it apart without an ETag: good enough here.
    let gate = Gate::default();
    let (_, store) = refused(&whole, None, true, &gate, |store| store.etag.clear()).await;
    assert_eq!(gate.entered.load(Ordering::SeqCst), 1);
    assert_eq!(requests(&store).len(), 2);
}

#[tokio::test]
async fn a_restore_cancelled_while_the_store_stalls_ends_without_writing() {
    // Before its first answer, and while the rest of the backup is checked.
    for breaks in [None, Some([5_000_000, 0, 0, 0, 0, 0, 0, 0])] {
        let gate = Arc::new(Gate::default());
        let cancel = gate.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            cancel.cancelled.store(true, Ordering::SeqCst);
        });

        let object = large_gzip();
        let restore = refused(&object, None, true, &gate, |store| match breaks {
            Some(breaks) => store.breaks = breaks.into(),
            None => store.stalls = true,
        });
        let (error, _) = tokio::time::timeout(Duration::from_secs(10), restore)
            .await
            .expect("a cancelled restore ends");

        assert!(matches!(error, EngineError::RestoreCancelled(_)), "{error}");
        assert_eq!(gate.entered.load(Ordering::SeqCst), 0);
    }
}

const PROJECT_ROLE: &str = "temps_project_0123456789abcdef0123456789abcdef";

#[test]
fn project_logins_are_recognised_as_pg_dumpall_writes_them() {
    for line in [
        format!("CREATE ROLE {PROJECT_ROLE};"),
        format!("CREATE ROLE \"{PROJECT_ROLE}\";"),
        format!("ALTER ROLE {PROJECT_ROLE} WITH NOSUPERUSER INHERIT LOGIN PASSWORD 'x';"),
        format!("ALTER ROLE {PROJECT_ROLE}"),
    ] {
        let start = &line.as_bytes()[..line.len().min(LINE_PREFIX_BYTES)];
        assert!(names_project_login(start), "{line}");
    }
    for line in [
        "CREATE ROLE temps_project_login_guard;".to_string(),
        format!("CREATE ROLE {PROJECT_ROLE}0;"),
        format!("CREATE ROLE {};", PROJECT_ROLE.to_uppercase()),
        format!("DROP ROLE IF EXISTS {PROJECT_ROLE};"),
        format!(" CREATE ROLE {PROJECT_ROLE};"),
        "CREATE ROLE temps_project_é;".to_string(),
    ] {
        assert!(!names_project_login(line.as_bytes()), "{line}");
    }
}

/// The scan sees the same text however it is cut into writes, and reads roles
/// only where `pg_dumpall` writes them: before the first database.
#[tokio::test]
async fn the_start_of_a_dump_tells_its_kind_and_its_project_logins() {
    let header = "--\n-- PostgreSQL database cluster dump\n--\n\n";
    let login = format!("CREATE ROLE {PROJECT_ROLE};\n");
    for (text, cluster, logins) in [
        (format!("{header}{login}\\connect template1\n"), true, true),
        (format!("{header}\\connect template1\n{login}"), true, false),
        // No line end, and no database.
        (format!("{header}{}", login.trim_end()), true, true),
        (format!("{header}SELECT 1;\n"), true, false),
        ("CREATE TABLE t (n int);\n".to_string(), false, false),
    ] {
        let (client, _) = store_with(&gzip(text.as_bytes()), |_| {}).await;
        let (_, head) = open_dump(&client, "backups", "db.sql.gz", UNKNOWN, None)
            .await
            .expect("a dump");
        assert_eq!(
            (head.cluster, head.project_logins),
            (cluster, logins),
            "{text}"
        );

        for size in [1, 7, 100] {
            let mut scan = HeadScan::default();
            for part in text.as_bytes().chunks(size) {
                scan.write_all(part).expect("scan");
            }
            scan.end_globals();
            assert_eq!(scan.project_logins, logins, "{size}: {text}");
        }
    }

    // More roles than are read before the restore: it cannot say there is none.
    let mut endless = header.as_bytes().to_vec();
    for _ in 0..100_000 {
        endless.extend(format!("-- {}\n", uuid::Uuid::new_v4()).as_bytes());
    }
    for _ in 0..HEAD_LIMIT / 100 {
        endless.extend(format!("-- {:?}\n", rand::random::<[u128; 8]>()).as_bytes());
    }
    let (client, _) = store_with(&gzip(&endless), |_| {}).await;
    let (object, head) = open_dump(&client, "backups", "db.sql.gz", UNKNOWN, None)
        .await
        .expect("a dump");
    assert!(object.size.is_some_and(|size| object.read < size));
    assert!(head.cluster && head.project_logins);
}

// ── The script, with stand-ins for the PostgreSQL tools ─────────────────

/// Run the script for `format` on `input` where `psql` and `pg_restore` are
/// `tool`, a shell script that finds a scratch file at `$OUT`. Returns the
/// exit code, stderr and what the tool stored.
fn replay(format: DumpFormat, tool: &str, input: &[u8]) -> (Option<i32>, String, String) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("dir");
    for name in ["psql", "pg_restore"] {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{tool}\n")).expect("tool");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
    }
    let out = dir.path().join("out");
    let mut child = std::process::Command::new("sh")
        .args(["-c", &format.replay_script()])
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("OUT", &out)
        .env("TEMPS_RESTORE_FILTER", "{ print }")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run sh");
    // Fails when the tool stops early, as it does for the real restore.
    let _ = child.stdin.take().expect("stdin").write_all(input);
    let output = child.wait_with_output().expect("wait");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        std::fs::read_to_string(&out).unwrap_or_default(),
    )
}

const FORMATS: [DumpFormat; 3] = [DumpFormat::Cluster, DumpFormat::Plain, DumpFormat::Custom];

/// More than the pipes hold, so every stage really streams.
fn long_dump() -> String {
    (0..200_000)
        .map(|line| format!("SELECT {line};\n"))
        .collect()
}

#[test]
fn a_replay_succeeds_only_with_the_whole_dump() {
    let text = long_dump();
    let dump = gzip(text.as_bytes());
    for format in FORMATS {
        let (code, stderr, stored) = replay(format, "cat > \"$OUT\"", &dump);
        assert_eq!(code, Some(0), "{format:?}: {stderr}");
        assert!(stored == text, "{format:?}");

        // The tool is content with what it got, as `psql` is.
        for cut in [dump.len() - 1, dump.len() / 2, 5, 0] {
            let (code, stderr, stored) = replay(format, "cat > \"$OUT\"", &dump[..cut]);
            assert_eq!(code, Some(70), "{format:?} cut at {cut}: {stderr}");
            assert!(
                stderr.contains("damaged or did not arrive whole"),
                "{stderr}"
            );
            // A statement cut in half must not run as another one.
            assert_eq!(
                stored.ends_with("\ntemps: the backup ended before its end\n"),
                format != DumpFormat::Custom,
                "{format:?} cut at {cut}"
            );
        }

        let mut damaged = dump.clone();
        let middle = damaged.len() / 2;
        damaged[middle..middle + 16].fill(0xff);
        let (code, stderr, _) = replay(format, "cat > \"$OUT\"", &damaged);
        assert_eq!(code, Some(70), "{format:?}: {stderr}");
    }
}

#[test]
fn a_tool_that_fails_keeps_its_exit_code() {
    let dump = gzip(long_dump().as_bytes());
    for format in FORMATS {
        for tool in [
            "echo 'ERROR: no' >&2; exit 3",
            "cat >/dev/null; echo 'ERROR: no' >&2; exit 3",
        ] {
            let (code, stderr, _) = replay(format, tool, &dump);
            assert_eq!(code, Some(3), "{format:?} {tool}: {stderr}");
            assert!(stderr.contains("ERROR: no"), "{stderr}");
            assert!(!stderr.contains("damaged"), "{format:?} {tool}: {stderr}");
        }
    }
}

/// `pg_restore` stops reading at the last entry it needs.
#[test]
fn a_tool_that_leaves_the_end_of_an_archive_unread_succeeds() {
    let dump = gzip(long_dump().as_bytes());
    let (code, stderr, _) = replay(DumpFormat::Custom, "head -c 100 >/dev/null", &dump);
    assert_eq!(code, Some(0), "{stderr}");
}

#[cfg(feature = "docker-tests")]
mod docker;
