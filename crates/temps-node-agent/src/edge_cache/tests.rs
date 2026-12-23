// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;

use axum::extract::State;
use axum::routing::get;

use super::*;

const HOUR: Duration = Duration::from_secs(3600);

fn lifetime(fresh: Duration, revalidate: Duration, error: Duration) -> Lifetime {
    Lifetime {
        fresh,
        stale_while_revalidate: revalidate,
        stale_if_error: error,
        age: Duration::ZERO,
    }
}

fn fresh() -> Lifetime {
    lifetime(HOUR, Duration::ZERO, Duration::ZERO)
}

fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    headers
}

fn key(host: &str, deployment: i32, path: &str) -> CacheKey {
    CacheKey::new(
        Scheme::Https,
        host,
        Some(deployment),
        path,
        EncodingClass::BROWSER,
    )
}

async fn body_of(response: Response) -> Bytes {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body")
}

fn cacheable(body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );
    response
}

#[tokio::test]
async fn a_stored_response_is_served_with_its_age_and_marked_a_hit() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 7, "/a.js");
    cache
        .store(
            key.clone(),
            headers(&[("content-type", "text/javascript"), ("etag", "\"v1\"")]),
            Bytes::from_static(b"console.log(1)"),
            fresh(),
        )
        .await;

    let found = cache.find(&key).await.expect("stored");
    assert_eq!(found.freshness, Freshness::Fresh);
    let response = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CACHE_STATUS_HEADER], "HIT");
    assert_eq!(response.headers()[header::AGE], "0");
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "14");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/javascript");
    assert_eq!(body_of(response).await, "console.log(1)");
}

/// A deployment going live is the purge: its host gets a new deployment id,
/// and nothing stored for the old one answers for the new.
#[tokio::test]
async fn nothing_stored_for_one_deployment_answers_for_another() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    cache
        .store(
            key("app.example.test", 7, "/"),
            HeaderMap::new(),
            Bytes::from_static(b"old"),
            fresh(),
        )
        .await;

    assert!(cache.find(&key("app.example.test", 7, "/")).await.is_some());
    assert!(cache.find(&key("app.example.test", 8, "/")).await.is_none());
    assert!(cache
        .find(&key("other.example.test", 7, "/"))
        .await
        .is_none());
    assert!(cache
        .find(&key("app.example.test", 7, "/?page=2"))
        .await
        .is_none());
}

/// A compressed copy is only ever found by a request that accepts it.
#[tokio::test]
async fn each_encoding_class_has_its_own_copy() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    cache
        .store(
            key("app.example.test", 1, "/a.js"),
            headers(&[("content-encoding", "br")]),
            Bytes::from_static(b"compressed"),
            fresh(),
        )
        .await;

    let plain = CacheKey::new(
        Scheme::Https,
        "app.example.test",
        Some(1),
        "/a.js",
        EncodingClass::IDENTITY,
    );
    assert!(cache.find(&plain).await.is_none());
}

#[tokio::test]
async fn a_matching_if_none_match_gets_304_without_a_body() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 7, "/a.js");
    cache
        .store(
            key.clone(),
            headers(&[
                ("content-type", "text/javascript"),
                ("etag", "\"v1\""),
                ("cache-control", "public, max-age=600"),
            ]),
            Bytes::from_static(b"console.log(1)"),
            fresh(),
        )
        .await;
    let found = cache.find(&key).await.expect("stored");

    let response = found
        .response
        .respond(&headers(&[("if-none-match", "W/\"v1\"")]), CacheStatus::Hit);
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
    assert!(!response.headers().contains_key(header::CONTENT_TYPE));
    assert_eq!(response.headers()[header::ETAG], "\"v1\"");
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "public, max-age=600"
    );
    assert!(body_of(response).await.is_empty());

    let other = found
        .response
        .respond(&headers(&[("if-none-match", "\"v2\"")]), CacheStatus::Hit);
    assert_eq!(other.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_response_moves_from_fresh_to_stale_to_error_only_to_gone() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let store = |path: &'static str, lifetime: Lifetime| {
        let cache = Arc::clone(&cache);
        async move {
            let key = key("app.example.test", 1, path);
            cache
                .store(
                    key.clone(),
                    HeaderMap::new(),
                    Bytes::from_static(b"x"),
                    lifetime,
                )
                .await;
            cache.find(&key).await.map(|found| found.freshness)
        }
    };

    assert_eq!(
        store("/fresh", lifetime(HOUR, HOUR, HOUR)).await,
        Some(Freshness::Fresh)
    );
    assert_eq!(
        store("/stale", lifetime(Duration::ZERO, HOUR, HOUR)).await,
        Some(Freshness::StaleWhileRevalidate)
    );
    assert_eq!(
        store("/error", lifetime(Duration::ZERO, Duration::ZERO, HOUR)).await,
        Some(Freshness::StaleIfError)
    );
    assert_eq!(
        store(
            "/gone",
            lifetime(Duration::ZERO, Duration::ZERO, Duration::ZERO)
        )
        .await,
        None
    );
}

#[tokio::test]
async fn a_body_over_the_object_limit_is_not_stored_and_is_counted() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/big.bin");
    cache
        .store(
            key.clone(),
            HeaderMap::new(),
            Bytes::from(vec![0u8; MAX_OBJECT_BYTES + 1]),
            fresh(),
        )
        .await;

    assert!(cache.find(&key).await.is_none());
    let stats = cache.stats();
    assert_eq!(stats.too_large, 1);
    assert_eq!(stats.stored, 0);
}

/// The memory bound: what does not fit is evicted, not kept.
#[tokio::test]
async fn stored_bytes_never_exceed_the_capacity() {
    let capacity = 64 * 1024;
    let (cache, _jobs) = EdgeCache::new(capacity);
    for index in 0..64 {
        cache
            .store(
                key("app.example.test", 1, &format!("/chunk-{index}.js")),
                HeaderMap::new(),
                Bytes::from(vec![b'a'; 8 * 1024]),
                fresh(),
            )
            .await;
    }
    cache.settle().await;

    let stats = cache.stats();
    assert_eq!(stats.stored, 64);
    assert_eq!(stats.capacity_bytes, capacity);
    assert!(stats.bytes <= capacity, "{} bytes held", stats.bytes);
    assert!(stats.entries < 64, "{} entries held", stats.entries);
}

#[tokio::test]
async fn a_cacheable_response_is_stored_once_the_client_has_received_it() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/a.css");

    let response = cache.observe(key.clone(), EncodingClass::BROWSER, cacheable("body{}"));
    assert_eq!(response.headers()[CACHE_STATUS_HEADER], "MISS");
    // Not stored before the body has gone out.
    assert!(cache.find(&key).await.is_none());
    assert_eq!(body_of(response).await, "body{}");

    let found = cache.find(&key).await.expect("stored after the body ended");
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(served.headers()[CACHE_STATUS_HEADER], "HIT");
    assert_eq!(body_of(served).await, "body{}");
    assert_eq!(cache.stats().stored, 1);
}

#[tokio::test]
async fn a_response_the_app_did_not_mark_for_a_shared_cache_passes_through_unstored() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    for (index, cache_control) in ["private, max-age=600", "no-store", "max-age=600"]
        .into_iter()
        .enumerate()
    {
        let key = key("app.example.test", 1, &format!("/page-{index}"));
        let mut response = Response::new(Body::from("personal"));
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        let response = cache.observe(key.clone(), EncodingClass::BROWSER, response);
        assert_eq!(body_of(response).await, "personal");
        assert!(cache.find(&key).await.is_none(), "{cache_control}");
    }
    // No `Cache-Control` at all, and one that sets a cookie.
    let bare = key("app.example.test", 1, "/bare");
    let response = cache.observe(
        bare.clone(),
        EncodingClass::BROWSER,
        Response::new(Body::from("x")),
    );
    body_of(response).await;
    assert!(cache.find(&bare).await.is_none());

    let cookie = key("app.example.test", 1, "/cookie");
    let mut response = cacheable("x");
    response
        .headers_mut()
        .insert(header::SET_COOKIE, HeaderValue::from_static("sid=1"));
    body_of(cache.observe(cookie.clone(), EncodingClass::BROWSER, response)).await;
    assert!(cache.find(&cookie).await.is_none());

    let stats = cache.stats();
    assert_eq!(stats.not_stored, 5);
    assert_eq!(stats.stored, 0);
}

/// A cacheable response in two chunks that declares `length` bytes.
fn declaring(length: usize) -> Response {
    let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from_static(b"half")),
        Ok(Bytes::from_static(b"rest")),
    ];
    let mut response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    response
}

/// An HTTP/1.1 server stops reading a body once it has sent the length the
/// response declared, so the end of the stream is never asked for.
#[tokio::test]
async fn a_response_that_declares_its_length_is_stored_with_its_last_byte() {
    use http_body_util::BodyExt;

    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/declared.js");
    let response = cache.observe(key.clone(), EncodingClass::BROWSER, declaring(8));
    let mut body = response.into_body();

    let first = body.frame().await.expect("first chunk").expect("readable");
    assert_eq!(first.into_data().expect("data"), "half");
    assert!(cache.find(&key).await.is_none());
    let second = body.frame().await.expect("second chunk").expect("readable");
    assert_eq!(second.into_data().expect("data"), "rest");
    drop(body);

    let found = cache.find(&key).await.expect("stored with the last byte");
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(body_of(served).await, "halfrest");
    assert_eq!(cache.stats().stored, 1);
}

#[tokio::test]
async fn a_body_shorter_than_it_declared_is_never_stored() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/cut.js");
    let response = cache.observe(key.clone(), EncodingClass::BROWSER, declaring(20));

    assert_eq!(body_of(response).await, "halfrest");
    assert!(cache.find(&key).await.is_none());
    assert_eq!(cache.stats().stored, 0);
}

#[tokio::test]
async fn a_body_that_breaks_midway_is_passed_on_broken_and_never_stored() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/broken.js");
    let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from_static(b"half")),
        Err(std::io::Error::other("backend went away")),
    ];
    let mut response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );

    let response = cache.observe(key.clone(), EncodingClass::BROWSER, response);
    assert!(axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .is_err());
    assert!(cache.find(&key).await.is_none());
    assert_eq!(cache.stats().stored, 0);
}

#[tokio::test]
async fn a_streamed_body_past_the_limit_reaches_the_client_whole_and_is_not_stored() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/video.bin");
    let chunk = Bytes::from(vec![7u8; 1024 * 1024]);
    let count = MAX_OBJECT_BYTES / chunk.len() + 2;
    let chunks: Vec<Result<Bytes, std::io::Error>> =
        (0..count).map(|_| Ok(chunk.clone())).collect();
    // No Content-Length: the size is only known as it streams.
    let mut response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );

    let response = cache.observe(key.clone(), EncodingClass::BROWSER, response);
    assert_eq!(body_of(response).await.len(), count * chunk.len());
    assert!(cache.find(&key).await.is_none());
    assert_eq!(cache.stats().too_large, 1);
}

#[tokio::test]
async fn a_declared_length_over_the_limit_is_never_copied() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/declared.bin");
    let mut response = cacheable("short, whatever it declares");
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(MAX_OBJECT_BYTES + 1),
    );
    body_of(cache.observe(key.clone(), EncodingClass::BROWSER, response)).await;
    assert!(cache.find(&key).await.is_none());
    assert_eq!(cache.stats().too_large, 1);
}

async fn stale_entry(cache: &EdgeCache, path: &str) -> Arc<StoredResponse> {
    let key = key("app.example.test", 1, path);
    cache
        .store(
            key.clone(),
            HeaderMap::new(),
            Bytes::from_static(b"old"),
            lifetime(Duration::ZERO, HOUR, HOUR),
        )
        .await;
    cache.find(&key).await.expect("stored").response
}

fn job(path: &str, backends: Vec<String>) -> FillJob {
    FillJob::new(
        Scheme::Https,
        "app.example.test",
        Some(1),
        path,
        EncodingClass::BROWSER,
        backends,
    )
}

/// A stale entry under load asks for one refresh, not one per request.
#[tokio::test]
async fn a_stale_entry_is_queued_for_refresh_once() {
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let stale = stale_entry(&cache, "/a.js").await;

    assert!(cache.request_refresh(job("/a.js", Vec::new()), &stale));
    assert!(!cache.request_refresh(job("/a.js", Vec::new()), &stale));
    assert!(!cache.request_refresh(job("/a.js", Vec::new()), &stale));

    assert_eq!(jobs.recv().await.expect("one job").path_and_query, "/a.js");
    assert!(jobs.try_recv().is_err());
    assert_eq!(cache.stats().refresh_dropped, 0);
}

/// Saturation: a refresh that does not fit the queue is dropped and
/// counted, and the entry can ask again later.
#[tokio::test]
async fn a_full_refresh_queue_drops_and_counts_the_refresh() {
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    for index in 0..REFRESH_QUEUE {
        let path = format!("/{index}.js");
        let stale = stale_entry(&cache, &path).await;
        assert!(cache.request_refresh(job(&path, Vec::new()), &stale));
    }
    let overflow = stale_entry(&cache, "/overflow.js").await;

    assert!(!cache.request_refresh(job("/overflow.js", Vec::new()), &overflow));
    assert_eq!(cache.stats().refresh_dropped, 1);

    // Once there is room it is queued: the drop did not leave it marked.
    jobs.recv().await.expect("drain one");
    assert!(cache.request_refresh(job("/overflow.js", Vec::new()), &overflow));
    assert_eq!(cache.stats().refresh_dropped, 1);
}

/// What the test backend saw, and what it answers.
#[derive(Clone)]
struct Backend {
    requests: Arc<AtomicUsize>,
    seen: Arc<parking_lot::Mutex<Vec<HeaderMap>>>,
}

async fn start_backend() -> (SocketAddr, Backend) {
    let backend = Backend {
        requests: Arc::new(AtomicUsize::new(0)),
        seen: Arc::new(parking_lot::Mutex::new(Vec::new())),
    };
    let record = |State(backend): State<Backend>, headers: HeaderMap| {
        backend.requests.fetch_add(1, Ordering::SeqCst);
        backend.seen.lock().push(headers);
    };
    let app = axum::Router::new()
        .route(
            "/asset.js",
            get(
                move |state: State<Backend>, request_headers: HeaderMap| async move {
                    record(state, request_headers);
                    (
                        [
                            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
                            (header::CONTENT_TYPE, "text/javascript"),
                        ],
                        "export default 1",
                    )
                },
            ),
        )
        .route(
            "/account",
            get(
                move |state: State<Backend>, request_headers: HeaderMap| async move {
                    record(state, request_headers);
                    ([(header::CACHE_CONTROL, "private, no-store")], "personal")
                },
            ),
        )
        .route(
            "/big.bin",
            get(
                move |state: State<Backend>, request_headers: HeaderMap| async move {
                    record(state, request_headers);
                    (
                        [(header::CACHE_CONTROL, "public, max-age=600")],
                        vec![0u8; MAX_OBJECT_BYTES + 1],
                    )
                },
            ),
        )
        .route(
            "/down",
            get(
                move |state: State<Backend>, request_headers: HeaderMap| async move {
                    record(state, request_headers);
                    StatusCode::BAD_GATEWAY
                },
            ),
        )
        .route(
            "/failing",
            get(
                move |state: State<Backend>, request_headers: HeaderMap| async move {
                    record(state, request_headers);
                    StatusCode::INTERNAL_SERVER_ERROR
                },
            ),
        )
        .with_state(backend.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test backend");
    let address = listener.local_addr().expect("test backend address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve test backend");
    });
    (address, backend)
}

/// A port nothing listens on.
async fn closed_port() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    listener.local_addr().expect("address")
}

#[tokio::test]
async fn a_fill_stores_what_the_app_marks_cacheable_and_asks_as_the_host() {
    let (address, backend) = start_backend().await;
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let client = temps_core::http_client::client();

    let outcome = cache
        .fill(&client, &job("/asset.js", vec![address.to_string()]))
        .await;

    assert_eq!(outcome, FillOutcome::Stored);
    let found = cache
        .find(&key("app.example.test", 1, "/asset.js"))
        .await
        .expect("stored");
    assert_eq!(found.freshness, Freshness::Fresh);
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(body_of(served).await, "export default 1");

    let seen = backend.seen.lock();
    assert_eq!(seen[0][header::HOST], "app.example.test");
    assert_eq!(seen[0]["x-forwarded-host"], "app.example.test");
    assert_eq!(seen[0]["x-forwarded-proto"], "https");
    assert_eq!(seen[0]["x-temps-deployment-id"], "1");
    // The same encodings every browser request of the class is sent with.
    assert_eq!(seen[0][header::ACCEPT_ENCODING], "gzip, br");
}

#[tokio::test]
async fn a_fill_does_not_store_what_the_app_keeps_private_or_what_is_too_large() {
    let (address, _backend) = start_backend().await;
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let client = temps_core::http_client::client();
    let backends = vec![address.to_string()];

    assert_eq!(
        cache
            .fill(&client, &job("/account", backends.clone()))
            .await,
        FillOutcome::NotStored(NotStored::Forbidden)
    );
    assert_eq!(
        cache
            .fill(&client, &job("/big.bin", backends.clone()))
            .await,
        FillOutcome::TooLarge
    );
    assert_eq!(
        cache.fill(&client, &job("/missing", backends)).await,
        FillOutcome::NotStored(NotStored::Status)
    );
    assert_eq!(cache.stats().stored, 0);
    assert!(cache
        .find(&key("app.example.test", 1, "/account"))
        .await
        .is_none());
}

#[tokio::test]
async fn a_fill_moves_to_the_next_backend_and_reports_when_none_answers() {
    let (address, backend) = start_backend().await;
    let dead = closed_port().await;
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let client = temps_core::http_client::client();

    let outcome = cache
        .fill(
            &client,
            &job("/asset.js", vec![dead.to_string(), address.to_string()]),
        )
        .await;
    assert_eq!(outcome, FillOutcome::Stored);
    assert_eq!(backend.requests.load(Ordering::SeqCst), 1);

    assert_eq!(
        cache
            .fill(&client, &job("/asset.js", vec![dead.to_string()]))
            .await,
        FillOutcome::Unreachable
    );
    // A gateway error from the only backend is not an answer either.
    assert_eq!(
        cache
            .fill(&client, &job("/down", vec![address.to_string()]))
            .await,
        FillOutcome::Unreachable
    );
    assert_eq!(
        cache.fill(&client, &job("/asset.js", Vec::new())).await,
        FillOutcome::Unreachable
    );
}

#[tokio::test]
async fn the_refresh_worker_replaces_a_stale_entry_and_stops_when_told() {
    let (address, _backend) = start_backend().await;
    let (cache, jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let stop = Arc::new(tokio::sync::Notify::new());
    let worker = tokio::spawn(run_refresh_worker(
        Arc::clone(&cache),
        temps_core::http_client::client(),
        jobs,
        Arc::clone(&stop),
    ));
    let stale = stale_entry(&cache, "/asset.js").await;
    let key = key("app.example.test", 1, "/asset.js");

    assert!(cache.request_refresh(job("/asset.js", vec![address.to_string()]), &stale));
    let refreshed = async {
        loop {
            if let Some(found) = cache.find(&key).await {
                if found.freshness == Freshness::Fresh {
                    return found;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let found = tokio::time::timeout(Duration::from_secs(10), refreshed)
        .await
        .expect("refreshed in time");
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(body_of(served).await, "export default 1");

    stop.notify_one();
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("worker stopped")
        .expect("worker did not panic");
}

/// A refresh that fails leaves the stale copy in place and lets a later
/// request ask again.
#[tokio::test]
async fn a_failed_refresh_keeps_the_stale_copy_and_can_be_asked_again() {
    let dead = closed_port().await;
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let stale = stale_entry(&cache, "/a.js").await;

    assert!(cache.request_refresh(job("/a.js", vec![dead.to_string()]), &stale));
    let queued = jobs.recv().await.expect("queued");
    assert_eq!(
        cache
            .fill(&temps_core::http_client::client(), &queued)
            .await,
        FillOutcome::Unreachable
    );

    let found = cache
        .find(&key("app.example.test", 1, "/a.js"))
        .await
        .expect("still stored");
    assert_eq!(found.freshness, Freshness::StaleWhileRevalidate);
    assert!(cache.request_refresh(job("/a.js", vec![dead.to_string()]), &stale));
}

/// The app answered the refresh, with something for one visitor only: the
/// copy it once offered every visitor is gone, not served for the rest of
/// its stale window.
#[tokio::test]
async fn a_refresh_the_app_answers_with_something_uncacheable_retires_the_stale_copy() {
    let (address, _backend) = start_backend().await;
    let client = temps_core::http_client::client();
    // `private` now, gone (404), and grown past the object limit.
    for path in ["/account", "/missing", "/big.bin"] {
        let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let stale = stale_entry(&cache, path).await;
        assert!(cache.request_refresh(job(path, vec![address.to_string()]), &stale));
        let queued = jobs.recv().await.expect("queued");

        let outcome = cache.fill(&client, &queued).await;

        assert!(
            matches!(outcome, FillOutcome::NotStored(_) | FillOutcome::TooLarge),
            "{path}: {outcome:?}"
        );
        assert!(
            cache
                .find(&key("app.example.test", 1, path))
                .await
                .is_none(),
            "{path}: the stale copy is still served"
        );
    }
}

/// An app that fails is not an app that answered: the stale copy stays for
/// its stale windows, on `500` as on a gateway error.
#[tokio::test]
async fn a_refresh_the_app_fails_keeps_the_stale_copy() {
    let (address, backend) = start_backend().await;
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    for path in ["/failing", "/down"] {
        let stale = stale_entry(&cache, path).await;
        assert!(cache.request_refresh(job(path, vec![address.to_string()]), &stale));
        let queued = jobs.recv().await.expect("queued");

        assert_eq!(
            cache
                .fill(&temps_core::http_client::client(), &queued)
                .await,
            FillOutcome::Unreachable,
            "{path}"
        );
        let found = cache
            .find(&key("app.example.test", 1, path))
            .await
            .expect("still stored");
        assert_eq!(found.freshness, Freshness::StaleWhileRevalidate, "{path}");
    }
    assert_eq!(backend.requests.load(Ordering::SeqCst), 2);
}

/// A refresh that retires its entry leaves alone what another request
/// stored under the same key in the meantime.
#[tokio::test]
async fn retiring_a_stale_copy_leaves_a_newer_one() {
    let (address, _backend) = start_backend().await;
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let stale = stale_entry(&cache, "/account").await;
    assert!(cache.request_refresh(job("/account", vec![address.to_string()]), &stale));
    let queued = jobs.recv().await.expect("queued");
    let key = key("app.example.test", 1, "/account");
    cache
        .store(
            key.clone(),
            HeaderMap::new(),
            Bytes::from_static(b"newer"),
            fresh(),
        )
        .await;

    assert_eq!(
        cache
            .fill(&temps_core::http_client::client(), &queued)
            .await,
        FillOutcome::NotStored(NotStored::Forbidden)
    );

    let found = cache.find(&key).await.expect("the newer copy stays");
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(body_of(served).await, "newer");
}

/// The same on the request path: a request that found a copy only good for
/// a failing backend asked the app, and the app's answer decides.
#[tokio::test]
async fn an_answer_on_the_request_path_retires_the_copy_it_does_not_replace() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let answer = |status: StatusCode, cache_control: &'static str| {
        let mut response = Response::new(Body::from("now"));
        *response.status_mut() = status;
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        response
    };
    let cases = [
        // (path, the app's answer, whether the old copy is still there)
        ("/private", answer(StatusCode::OK, "private"), false),
        (
            "/gone",
            answer(StatusCode::NOT_FOUND, "public, max-age=600"),
            false,
        ),
        // "Unchanged" keeps it.
        (
            "/same",
            answer(StatusCode::NOT_MODIFIED, "public, max-age=600"),
            true,
        ),
    ];
    for (path, response, kept) in cases {
        let stale = stale_entry(&cache, path).await;
        let key = key("app.example.test", 1, path);
        let response = cache
            .observe_replacing(key.clone(), EncodingClass::BROWSER, response, Some(&stale))
            .await;
        body_of(response).await;
        assert_eq!(cache.find(&key).await.is_some(), kept, "{path}");
    }

    // A cacheable answer replaces the copy once its body has gone out.
    let stale = stale_entry(&cache, "/public").await;
    let key = key("app.example.test", 1, "/public");
    let response = cache
        .observe_replacing(
            key.clone(),
            EncodingClass::BROWSER,
            cacheable("now"),
            Some(&stale),
        )
        .await;
    assert!(cache.find(&key).await.is_some(), "kept until replaced");
    body_of(response).await;
    let found = cache.find(&key).await.expect("replaced");
    assert_eq!(found.freshness, Freshness::Fresh);
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(body_of(served).await, "now");
}

/// A response that already spent time in a cache of the app's keeps that
/// age here: it is fresh only for what is left, and a hit says how old it
/// really is, so nothing further down keeps it longer than the app allowed.
#[tokio::test]
async fn the_age_a_response_arrived_with_is_kept() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let aged_key = key("app.example.test", 1, "/aged.js");
    let mut response = Response::new(Body::from("aged"));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    response
        .headers_mut()
        .insert(header::AGE, HeaderValue::from_static("45"));
    let arrived = Instant::now();
    body_of(cache.observe(aged_key.clone(), EncodingClass::BROWSER, response)).await;

    let found = cache.find(&aged_key).await.expect("stored");
    assert_eq!(found.freshness, Freshness::Fresh);
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    let age: u64 = served.headers()[header::AGE]
        .to_str()
        .expect("readable")
        .parse()
        .expect("a number");
    // Never less than it arrived with, and no more than that plus the time
    // this test has taken, however long that was.
    let most = 45 + arrived.elapsed().as_secs();
    assert!((45..=most).contains(&age), "Age: {age}, at most {most}");

    // The same response, one second from the end of its lifetime, and one
    // second past it with nothing but the stale-if-error window left.
    let aged = |seconds: u64| Lifetime {
        fresh: Duration::from_secs(60),
        stale_while_revalidate: Duration::ZERO,
        stale_if_error: HOUR,
        age: Duration::from_secs(seconds),
    };
    for (path, arrived_at, expected) in [
        ("/young", 0, Freshness::Fresh),
        ("/old", 61, Freshness::StaleIfError),
    ] {
        let key = key("app.example.test", 1, path);
        cache
            .store(
                key.clone(),
                HeaderMap::new(),
                Bytes::from_static(b"x"),
                aged(arrived_at),
            )
            .await;
        assert_eq!(
            cache.find(&key).await.map(|found| found.freshness),
            Some(expected),
            "{path}"
        );
    }
}

/// The app is told the scheme and may answer differently for each, so each
/// listener has its own copies and a fill asks with its job's scheme.
#[tokio::test]
async fn each_scheme_has_its_own_copy() {
    let (address, backend) = start_backend().await;
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key_for = |scheme: Scheme| {
        CacheKey::new(
            scheme,
            "app.example.test",
            Some(1),
            "/asset.js",
            EncodingClass::BROWSER,
        )
    };
    let job = FillJob::new(
        Scheme::Http,
        "app.example.test",
        Some(1),
        "/asset.js",
        EncodingClass::BROWSER,
        vec![address.to_string()],
    );

    assert_eq!(
        cache.fill(&temps_core::http_client::client(), &job).await,
        FillOutcome::Stored
    );

    assert_eq!(backend.seen.lock()[0]["x-forwarded-proto"], "http");
    assert!(cache.find(&key_for(Scheme::Http)).await.is_some());
    assert!(
        cache.find(&key_for(Scheme::Https)).await.is_none(),
        "what the app said over http answered an https request"
    );
    assert_eq!(Scheme::of_listener("https"), Scheme::Https);
    assert_eq!(Scheme::of_listener("http"), Scheme::Http);
}

/// A cacheable response of `length` bytes that declares its length and has
/// not been read yet.
fn unread(length: usize) -> Response {
    let mut response = Response::new(Body::from(vec![1u8; length]));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    response
}

/// Saturation: copies in flight share one budget. A response that does not
/// fit reaches its client whole, uncopied and counted, and the budget comes
/// back when a copy is stored or its response is dropped unread.
#[tokio::test]
async fn copies_in_flight_share_a_budget() {
    let (cache, _jobs) = EdgeCache::with_copy_budget(DEFAULT_MEMORY_BYTES, 1000);
    let path = |name: &str| key("app.example.test", 1, name);

    // Two unread responses hold 600 + 300 of the 1000 bytes.
    let first = cache.observe(path("/first"), EncodingClass::BROWSER, unread(600));
    let second = cache.observe(path("/second"), EncodingClass::BROWSER, unread(300));
    assert_eq!(cache.copying.load(Ordering::SeqCst), 900);

    // A third of 200 does not fit: passed on whole, not copied, counted.
    let third = cache.observe(path("/third"), EncodingClass::BROWSER, unread(200));
    assert_eq!(third.headers()[CACHE_STATUS_HEADER], "MISS");
    assert_eq!(body_of(third).await.len(), 200);
    assert!(cache.find(&path("/third")).await.is_none());
    assert_eq!(cache.stats().copies_skipped, 1);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 900);

    // Stored: its bytes now count against the stored bodies, not the budget.
    assert_eq!(body_of(first).await.len(), 600);
    assert!(cache.find(&path("/first")).await.is_some());
    assert_eq!(cache.copying.load(Ordering::SeqCst), 300);

    // A client that goes away gives its share back too.
    drop(second);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 0);
    assert!(cache.find(&path("/second")).await.is_none());

    // With room again, the response that was skipped is copied.
    let again = cache.observe(path("/third"), EncodingClass::BROWSER, unread(200));
    body_of(again).await;
    assert!(cache.find(&path("/third")).await.is_some());
    assert_eq!(cache.stats().copies_skipped, 1);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 0);
}

/// A body that does not declare its length reserves as it arrives, and
/// stops being copied, not being delivered, when the budget runs out.
#[tokio::test]
async fn a_streamed_body_stops_being_copied_when_the_budget_runs_out() {
    let (cache, _jobs) = EdgeCache::with_copy_budget(DEFAULT_MEMORY_BYTES, 1000);
    let key = key("app.example.test", 1, "/stream.js");
    let chunks: Vec<Result<Bytes, std::io::Error>> =
        (0..5).map(|_| Ok(Bytes::from(vec![2u8; 300]))).collect();
    let mut response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );

    let response = cache.observe(key.clone(), EncodingClass::BROWSER, response);
    assert_eq!(body_of(response).await.len(), 1500);

    assert!(cache.find(&key).await.is_none());
    let stats = cache.stats();
    assert_eq!(stats.copies_skipped, 1);
    assert_eq!(stats.too_large, 0);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 0);
}

/// RFC 9111 §4.2.3: a response's time here starts when it is received, not
/// when the last byte of its body is. A body that takes a while must not
/// make the response look younger than it is.
#[tokio::test]
async fn the_time_a_body_takes_counts_towards_its_age() {
    const BODY_TAKES: Duration = Duration::from_millis(150);
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/slow.js");
    let slow = futures::stream::once(async {
        tokio::time::sleep(BODY_TAKES).await;
        Ok::<_, std::io::Error>(Bytes::from_static(b"slow"))
    });
    let mut response = Response::new(Body::from_stream(slow));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );

    body_of(cache.observe(key.clone(), EncodingClass::BROWSER, response)).await;

    let found = cache.find(&key).await.expect("stored");
    assert!(
        found.response.age() >= BODY_TAKES,
        "the age started when the body ended: {:?}",
        found.response.age()
    );
}

/// RFC 9111 §4.2.3: the time the app took to answer is added to the age it
/// reports. An answer that says `Age: 45` and took 20 seconds to come is
/// 65 seconds old, which decides both whether it is worth storing and the
/// `Age` a hit carries.
#[tokio::test]
async fn the_time_the_app_took_to_answer_counts_towards_the_age() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let asked = Instant::now()
        .checked_sub(Duration::from_secs(20))
        .expect("the clock has run for 20 s");
    let answer = |cache_control: &'static str| {
        let mut response = Response::new(Body::from("slow to come"));
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        response
            .headers_mut()
            .insert(header::AGE, HeaderValue::from_static("45"));
        response.extensions_mut().insert(Requested(asked));
        response
    };

    // 45 + 20 is past a lifetime of 60: nothing left to serve.
    let expired = key("app.example.test", 1, "/expired.js");
    body_of(cache.observe(
        expired.clone(),
        EncodingClass::BROWSER,
        answer("public, max-age=60"),
    ))
    .await;
    assert!(
        cache.find(&expired).await.is_none(),
        "stored as if it were 45 seconds old"
    );
    assert_eq!(cache.stats().not_stored, 1);

    let kept = key("app.example.test", 1, "/kept.js");
    body_of(cache.observe(
        kept.clone(),
        EncodingClass::BROWSER,
        answer("public, max-age=600"),
    ))
    .await;
    let found = cache.find(&kept).await.expect("stored");
    assert!(found.response.age() >= Duration::from_secs(65));
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    let age: u64 = served.headers()[header::AGE]
        .to_str()
        .expect("readable")
        .parse()
        .expect("a number");
    assert!(age >= 65, "Age: {age}");
}

/// Two requests for one key may be answered in one order and finish their
/// bodies in the other. The answer that arrived later is the app's latest
/// word, whichever body ends last.
#[tokio::test]
async fn of_two_answers_the_later_one_is_kept_whichever_body_ends_first() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let key = key("app.example.test", 1, "/page");

    // Answered first, its client slow to read.
    let first = cache.observe(key.clone(), EncodingClass::BROWSER, cacheable("v1"));
    tokio::time::sleep(Duration::from_millis(5)).await;
    let second = cache.observe(key.clone(), EncodingClass::BROWSER, cacheable("v2"));
    assert_eq!(body_of(second).await, "v2");
    assert_eq!(body_of(first).await, "v1");

    let found = cache.find(&key).await.expect("stored");
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(
        body_of(served).await,
        "v2",
        "the earlier answer replaced the later one"
    );
    assert_eq!(cache.stats().stored, 1);

    // In order, each replaces the one before.
    let third = cache.observe(key.clone(), EncodingClass::BROWSER, cacheable("v3"));
    body_of(third).await;
    let found = cache.find(&key).await.expect("stored");
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(body_of(served).await, "v3");
}

/// A copy given up for want of budget no longer collects, but the answer
/// is still the app's: when its body outgrows the object limit, the copy it
/// was asked in place of goes, as it does for a copy that was collecting.
#[tokio::test]
async fn a_copy_given_up_for_want_of_budget_still_notices_a_body_past_the_limit() {
    // Room for sixteen bytes of copy: the first chunk already does not fit.
    let (cache, _jobs) = EdgeCache::with_copy_budget(DEFAULT_MEMORY_BYTES, 16);
    let stale = stale_entry(&cache, "/grown.bin").await;
    let key = key("app.example.test", 1, "/grown.bin");
    let chunk = Bytes::from(vec![7u8; 1024 * 1024]);
    let count = MAX_OBJECT_BYTES / chunk.len() + 1;
    let chunks: Vec<Result<Bytes, std::io::Error>> =
        (0..count).map(|_| Ok(chunk.clone())).collect();
    let mut response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=600"),
    );

    let response = cache
        .observe_replacing(key.clone(), EncodingClass::BROWSER, response, Some(&stale))
        .await;
    assert_eq!(body_of(response).await.len(), count * chunk.len());

    assert!(
        cache.find(&key).await.is_none(),
        "the copy the app replaced with something too large is still served"
    );
    let stats = cache.stats();
    assert_eq!(stats.copies_skipped, 1);
    assert_eq!(stats.too_large, 1);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 0);
}

/// A refresh waiting in the queue must not be what keeps an evicted body in
/// memory: 256 of them could hold far more than the cache may. It holds no
/// body, and when its entry is gone it fetches nothing.
#[tokio::test]
async fn a_queued_refresh_does_not_keep_an_evicted_body() {
    let (address, backend) = start_backend().await;
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let stale = stale_entry(&cache, "/asset.js").await;
    assert!(cache.request_refresh(job("/asset.js", vec![address.to_string()]), &stale));
    let queued = jobs.recv().await.expect("queued");
    assert_eq!(cache.stats().held_bytes, 3);

    // Evicted, and no request holds it any more.
    cache
        .retire(&key("app.example.test", 1, "/asset.js"), &stale)
        .await;
    drop(stale);
    cache.settle().await;

    assert_eq!(
        cache.stats().held_bytes,
        0,
        "the queued refresh kept the body in memory"
    );
    assert_eq!(
        cache
            .fill(&temps_core::http_client::client(), &queued)
            .await,
        FillOutcome::Superseded
    );
    assert_eq!(backend.requests.load(Ordering::SeqCst), 0);
    assert!(cache
        .find(&key("app.example.test", 1, "/asset.js"))
        .await
        .is_none());
}

/// A refresh stores its answer only in place of the entry it refreshed. A
/// request that asked the app meanwhile had the later word: what it
/// retired stays gone, and what it stored is not overwritten with an
/// answer fetched earlier.
#[tokio::test]
async fn a_refresh_does_not_undo_what_a_request_did_meanwhile() {
    let (address, backend) = start_backend().await;
    let client = temps_core::http_client::client();
    let key = key("app.example.test", 1, "/asset.js");

    // Retired by a request (which still holds the entry it found).
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let stale = stale_entry(&cache, "/asset.js").await;
    assert!(cache.request_refresh(job("/asset.js", vec![address.to_string()]), &stale));
    let queued = jobs.recv().await.expect("queued");
    cache.retire(&key, &stale).await;
    assert_eq!(cache.fill(&client, &queued).await, FillOutcome::Superseded);
    assert!(
        cache.find(&key).await.is_none(),
        "the refresh brought back what the request retired"
    );
    assert_eq!(backend.requests.load(Ordering::SeqCst), 1);
    assert_eq!(cache.stats().stored, 1, "only the stale entry itself");

    // Replaced by a request.
    let (cache, mut jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let stale = stale_entry(&cache, "/asset.js").await;
    assert!(cache.request_refresh(job("/asset.js", vec![address.to_string()]), &stale));
    let queued = jobs.recv().await.expect("queued");
    cache
        .store(
            key.clone(),
            HeaderMap::new(),
            Bytes::from_static(b"newer"),
            fresh(),
        )
        .await;
    assert_eq!(cache.fill(&client, &queued).await, FillOutcome::Superseded);
    let found = cache.find(&key).await.expect("the newer copy stays");
    let served = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
    assert_eq!(body_of(served).await, "newer");
}

/// "Too large" may only show while the body streams. The app answered, so
/// the copy it was asked in place of goes then; a body that breaks is the
/// app failing, and leaves the copy for its stale window.
#[tokio::test]
async fn a_streamed_answer_that_outgrows_the_limit_retires_the_copy_it_replaces() {
    let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
    let streamed = |chunks: Vec<Result<Bytes, std::io::Error>>| {
        // No Content-Length: nothing in the headers says how large it is.
        let mut response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=600"),
        );
        response
    };
    let chunk = Bytes::from(vec![7u8; 1024 * 1024]);

    let stale = stale_entry(&cache, "/grown.bin").await;
    let grown = key("app.example.test", 1, "/grown.bin");
    let count = MAX_OBJECT_BYTES / chunk.len() + 1;
    let response = cache
        .observe_replacing(
            grown.clone(),
            EncodingClass::BROWSER,
            streamed((0..count).map(|_| Ok(chunk.clone())).collect()),
            Some(&stale),
        )
        .await;
    assert!(cache.find(&grown).await.is_some(), "kept until it is known");
    assert_eq!(body_of(response).await.len(), count * chunk.len());
    assert!(
        cache.find(&grown).await.is_none(),
        "the copy the app replaced with something too large is still served"
    );
    assert_eq!(cache.stats().too_large, 1);

    let stale = stale_entry(&cache, "/broken.bin").await;
    let broken = key("app.example.test", 1, "/broken.bin");
    let response = cache
        .observe_replacing(
            broken.clone(),
            EncodingClass::BROWSER,
            streamed(vec![
                Ok(chunk.clone()),
                Err(std::io::Error::other("the backend went away")),
            ]),
            Some(&stale),
        )
        .await;
    assert!(axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .is_err());
    assert!(
        cache.find(&broken).await.is_some(),
        "a failure keeps the copy"
    );
}

/// The copy budget is charged for what a copy allocates, not for what has
/// arrived: a buffer that grows by doubling holds more than it has
/// received. What is stored afterwards is exactly as large as the body.
#[tokio::test]
async fn a_copy_is_charged_for_what_it_allocates() {
    let streamed = || {
        let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from(vec![3u8; 600])),
            Ok(Bytes::from_static(b"!")),
        ];
        let mut response = Response::new(Body::from_stream(futures::stream::iter(chunks)));
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=600"),
        );
        response
    };
    let key = key("app.example.test", 1, "/stream.js");

    // Room for the doubled buffer: both chunks are copied, and the budget
    // says 1200 while 601 bytes have arrived.
    let (cache, _jobs) = EdgeCache::with_copy_budget(DEFAULT_MEMORY_BYTES, 2000);
    let response = cache.observe(key.clone(), EncodingClass::BROWSER, streamed());
    let mut body = response.into_body().into_data_stream();
    assert_eq!(body.next().await.expect("first").expect("ok").len(), 600);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 600);
    assert_eq!(body.next().await.expect("second").expect("ok").len(), 1);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 1200);
    assert!(body.next().await.is_none());
    assert_eq!(cache.copying.load(Ordering::SeqCst), 0);
    let found = cache.find(&key).await.expect("stored");
    assert_eq!(found.response.body.len(), 601);
    assert_eq!(cache.stats().held_bytes, 601);

    // No room for it: the second chunk would make the buffer 1200 bytes in
    // a budget of 1000, so the copy stops and the body goes on.
    let (cache, _jobs) = EdgeCache::with_copy_budget(DEFAULT_MEMORY_BYTES, 1000);
    let response = cache.observe(key.clone(), EncodingClass::BROWSER, streamed());
    assert_eq!(body_of(response).await.len(), 601);
    assert!(cache.find(&key).await.is_none());
    assert_eq!(cache.stats().copies_skipped, 1);
    assert_eq!(cache.copying.load(Ordering::SeqCst), 0);
}

/// Saturation: a hit hands its client the stored body itself, so an entry
/// that stops being stored while a slow client still reads it stays in
/// memory. Those bodies have their own limit; while they are at it nothing
/// new is stored, and the room comes back when the responses end.
#[tokio::test]
async fn bodies_still_being_sent_after_they_were_stored_are_bounded() {
    // Room for 2000 bytes stored and 1000 more still being sent.
    let (cache, _jobs) = EdgeCache::with_budgets(2000, COPY_BUDGET_BYTES, 1000);
    let path = |name: &str| key("app.example.test", 1, name);
    let store = |name: &'static str, length: usize| {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .store(
                    path(name),
                    HeaderMap::new(),
                    Bytes::from(vec![5u8; length]),
                    fresh(),
                )
                .await;
        }
    };
    // A client that was answered from an entry and has not read it yet,
    // while the entry stops being stored.
    let slow_reader = |name: &'static str| {
        let cache = Arc::clone(&cache);
        async move {
            let found = cache.find(&path(name)).await.expect("stored");
            let response = found.response.respond(&HeaderMap::new(), CacheStatus::Hit);
            cache.retire(&path(name), &found.response).await;
            response
        }
    };

    store("/a", 1500).await;
    let reading_a = slow_reader("/a").await;
    store("/b", 1000).await;
    let reading_b = slow_reader("/b").await;
    cache.settle().await;
    assert_eq!(cache.stats().held_bytes, 2500, "both are still being sent");

    // 2500 held and 1000 more is over the 3000 there is room for.
    store("/c", 1000).await;
    assert!(cache.find(&path("/c")).await.is_none());
    let stats = cache.stats();
    assert_eq!(stats.stores_skipped, 1);
    assert_eq!(stats.held_bytes, 2500);

    // The clients still get every byte they were promised.
    assert_eq!(body_of(reading_a).await.len(), 1500);
    assert_eq!(cache.stats().held_bytes, 1000);

    // With the first response over, there is room again.
    store("/c", 1000).await;
    assert!(cache.find(&path("/c")).await.is_some());
    assert_eq!(cache.stats().stores_skipped, 1);
    assert_eq!(body_of(reading_b).await.len(), 1000);
    cache.settle().await;
    assert_eq!(cache.stats().held_bytes, 1000, "only what is stored");
}

/// The same limit on a fill: its outcome says so.
#[tokio::test]
async fn a_fill_with_no_room_for_its_body_says_so() {
    let (address, _backend) = start_backend().await;
    // `/asset.js` is 16 bytes; there is room for 8.
    let (cache, _jobs) = EdgeCache::with_budgets(4, COPY_BUDGET_BYTES, 4);
    assert_eq!(
        cache
            .fill(
                &temps_core::http_client::client(),
                &job("/asset.js", vec![address.to_string()])
            )
            .await,
        FillOutcome::NoRoom
    );
    assert_eq!(cache.stats().stores_skipped, 1);
    assert_eq!(cache.stats().held_bytes, 0);
}

mod prewarm {
    use super::*;
    use crate::edge_cache::prewarm::{pass, PassReport, PrewarmConfig, Warmed};
    use crate::route_store::{PublicIngressSnapshot, RouteBackend, RouteEntry, RouteStore};
    use temps_core::worker_ingress::{PrewarmAsset, PrewarmManifest};

    fn route(host: &str, deployment_id: i32, backend: SocketAddr) -> RouteEntry {
        RouteEntry {
            host: host.to_string(),
            backends: vec![RouteBackend {
                address: backend.to_string(),
                container_id: None,
                container_name: None,
            }],
            deployment_id: Some(deployment_id),
            project_id: Some(1),
            environment_id: Some(1),
            gate: None,
            shield: None,
            allowed_callers: Vec::new(),
            allowed_sandboxes: Vec::new(),
        }
    }

    /// A control plane that serves manifests, counting the requests and
    /// checking the node's token.
    async fn start_control_plane(
        manifests: Vec<PrewarmManifest>,
        failing: bool,
    ) -> (String, Arc<AtomicUsize>) {
        start_changing_control_plane(Arc::new(parking_lot::Mutex::new(manifests)), failing).await
    }

    /// The same, with manifests that can be added while it runs: the
    /// deployments it calls live. Any other deployment is a 404.
    async fn start_changing_control_plane(
        manifests: Arc<parking_lot::Mutex<Vec<PrewarmManifest>>>,
        failing: bool,
    ) -> (String, Arc<AtomicUsize>) {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = axum::Router::new().route(
            "/api/internal/nodes/{node_id}/ingress/prewarm/{deployment_id}",
            get(
                move |axum::extract::Path((node_id, deployment_id)): axum::extract::Path<(
                    i32,
                    i32,
                )>,
                      headers: HeaderMap| {
                    let manifests = manifests.lock().clone();
                    let counter = Arc::clone(&counter);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        if failing {
                            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                        }
                        if node_id != 5 || headers[header::AUTHORIZATION] != "Bearer node-token" {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        match manifests
                            .iter()
                            .find(|manifest| manifest.deployment_id == deployment_id)
                        {
                            Some(manifest) => axum::Json(manifest.clone()).into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test control plane");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve test control plane");
        });
        (format!("http://{address}"), requests)
    }

    use axum::response::IntoResponse;

    fn config(control_plane_url: String) -> PrewarmConfig {
        PrewarmConfig {
            control_plane_url,
            client: temps_core::http_client::client(),
            node_id: 5,
            node_token: "node-token".to_string(),
        }
    }

    fn store_with(
        dir: &tempfile::TempDir,
        routes: Vec<RouteEntry>,
        edge_cache: bool,
    ) -> Arc<RouteStore> {
        let store = Arc::new(RouteStore::new(dir.path().join("routes.json")));
        store.apply_public_snapshot(PublicIngressSnapshot {
            enabled: true,
            routes,
            edge_cache,
            ..PublicIngressSnapshot::default()
        });
        store
    }

    fn manifest(deployment_id: i32, paths: &[&str]) -> PrewarmManifest {
        PrewarmManifest {
            deployment_id,
            assets: paths
                .iter()
                .map(|path| PrewarmAsset {
                    path: (*path).to_string(),
                    size_bytes: 16,
                })
                .collect(),
            truncated: false,
        }
    }

    /// The premise of pre-warming: the first visitor after a deploy finds
    /// the deployment's assets already stored, and a second pass fetches
    /// nothing again.
    #[tokio::test]
    async fn a_new_deployment_is_warmed_once_before_anyone_asks() {
        let (backend_address, backend) = start_backend().await;
        let (control_plane, manifest_requests) = start_control_plane(
            vec![
                manifest(41, &["/asset.js", "/account", "/missing.js"]),
                // Live, with no assets recorded.
                manifest(42, &[]),
            ],
            false,
        )
        .await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![
                route("app.example.test", 41, backend_address),
                route("www.example.test", 41, backend_address),
            ],
            true,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let client = temps_core::http_client::client();
        let config = config(control_plane);
        let mut warmed = Warmed::default();

        let report = pass(&cache, &store, &client, &config, &mut warmed).await;

        assert_eq!(
            report,
            PassReport {
                hosts_warmed: 2,
                hosts_waiting: 0,
                // `/asset.js` for each host; `/account` is private and
                // `/missing.js` is a 404.
                stored: 2,
                failed: 4,
            }
        );
        // One manifest for the deployment, however many hosts share it.
        assert_eq!(manifest_requests.load(Ordering::SeqCst), 1);
        for host in ["app.example.test", "www.example.test"] {
            let found = cache
                .find(&CacheKey::new(
                    Scheme::Https,
                    host,
                    Some(41),
                    "/asset.js",
                    EncodingClass::BROWSER,
                ))
                .await;
            assert!(found.is_some(), "{host} was not warmed");
        }
        let stats = cache.stats();
        assert_eq!(stats.prewarmed, 2);
        assert_eq!(stats.prewarm_failed, 4);

        let requests_after_first = backend.requests.load(Ordering::SeqCst);
        let again = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(again, PassReport::default());
        assert_eq!(
            backend.requests.load(Ordering::SeqCst),
            requests_after_first
        );
        assert_eq!(manifest_requests.load(Ordering::SeqCst), 1);

        // The next deployment of the same host is warmed in turn.
        store.apply_public_snapshot(PublicIngressSnapshot {
            enabled: true,
            routes: vec![route("app.example.test", 42, backend_address)],
            edge_cache: true,
            ..PublicIngressSnapshot::default()
        });
        let next = pass(&cache, &store, &client, &config, &mut warmed).await;
        // Nothing recorded for 42: nothing to fetch, and not asked again.
        assert_eq!(next.hosts_warmed, 1);
        assert_eq!(next.stored, 0);
        assert_eq!(manifest_requests.load(Ordering::SeqCst), 2);
        let settled = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(settled, PassReport::default());
    }

    #[tokio::test]
    async fn a_manifest_that_cannot_be_fetched_is_tried_again_on_the_next_pass() {
        let (backend_address, backend) = start_backend().await;
        let (control_plane, manifest_requests) = start_control_plane(Vec::new(), true).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![route("app.example.test", 41, backend_address)],
            true,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let client = temps_core::http_client::client();
        let config = config(control_plane);
        let mut warmed = Warmed::default();

        for attempt in 1..=2 {
            let report = pass(&cache, &store, &client, &config, &mut warmed).await;
            assert_eq!(
                report,
                PassReport {
                    hosts_warmed: 0,
                    hosts_waiting: 1,
                    stored: 0,
                    failed: 0,
                }
            );
            assert_eq!(manifest_requests.load(Ordering::SeqCst), attempt);
        }
        assert_eq!(backend.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_control_plane_that_does_not_answer_is_asked_once_per_pass() {
        let (backend_address, backend) = start_backend().await;
        let (control_plane, manifest_requests) = start_control_plane(Vec::new(), true).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![
                route("app.example.test", 41, backend_address),
                route("other.example.test", 42, backend_address),
                route("third.example.test", 43, backend_address),
            ],
            true,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let mut warmed = Warmed::default();

        let report = pass(
            &cache,
            &store,
            &temps_core::http_client::client(),
            &config(control_plane),
            &mut warmed,
        )
        .await;

        assert_eq!(
            report,
            PassReport {
                hosts_warmed: 0,
                hosts_waiting: 3,
                stored: 0,
                failed: 0,
            }
        );
        assert_eq!(manifest_requests.load(Ordering::SeqCst), 1);
        assert_eq!(backend.requests.load(Ordering::SeqCst), 0);
    }

    /// The route snapshot and the control plane's "is it live" are read at
    /// different moments. A deployment the control plane does not call live
    /// yet is not written off as warmed: the next pass asks again, and it
    /// is warmed once it is live.
    #[tokio::test]
    async fn a_deployment_that_is_not_live_yet_is_asked_about_again() {
        let (backend_address, backend) = start_backend().await;
        let live = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (control_plane, manifest_requests) =
            start_changing_control_plane(Arc::clone(&live), false).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![route("app.example.test", 41, backend_address)],
            true,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let client = temps_core::http_client::client();
        let config = config(control_plane);
        let mut warmed = Warmed::default();

        let report = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(
            report,
            PassReport {
                hosts_warmed: 0,
                hosts_waiting: 1,
                stored: 0,
                failed: 0,
            }
        );
        assert_eq!(backend.requests.load(Ordering::SeqCst), 0);

        live.lock().push(manifest(41, &["/asset.js"]));
        let report = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(
            report,
            PassReport {
                hosts_warmed: 1,
                hosts_waiting: 0,
                stored: 1,
                failed: 0,
            }
        );
        assert_eq!(manifest_requests.load(Ordering::SeqCst), 2);
        assert!(cache
            .find(&key("app.example.test", 41, "/asset.js"))
            .await
            .is_some());
    }

    /// A route to a deployment that never is live is asked about a few
    /// times and then left to fill on demand, not asked about for ever.
    #[tokio::test]
    async fn a_deployment_that_never_is_live_stops_being_asked_about() {
        use crate::edge_cache::prewarm::RETRY_PASSES;
        let (backend_address, backend) = start_backend().await;
        let (control_plane, manifest_requests) = start_control_plane(Vec::new(), false).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![
                route("app.example.test", 41, backend_address),
                route("www.example.test", 41, backend_address),
            ],
            true,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let client = temps_core::http_client::client();
        let config = config(control_plane);
        let mut warmed = Warmed::default();

        for attempt in 1..RETRY_PASSES {
            let report = pass(&cache, &store, &client, &config, &mut warmed).await;
            assert_eq!(report.hosts_waiting, 2, "pass {attempt}");
            assert_eq!(report.hosts_warmed, 0, "pass {attempt}");
        }
        let last = pass(&cache, &store, &client, &config, &mut warmed).await;
        // Given up on, and not counted as warmed.
        assert_eq!(last.hosts_waiting, 0);
        assert_eq!(last.hosts_warmed, 0);
        let settled = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(settled, PassReport::default());

        // One request per pass for the deployment, whichever host asks.
        assert_eq!(
            manifest_requests.load(Ordering::SeqCst),
            usize::from(RETRY_PASSES)
        );
        assert_eq!(backend.requests.load(Ordering::SeqCst), 0);
    }

    /// A deployment given up on as not live is not recorded as warmed: when
    /// the routes move away and back to it before a pass runs (a rollback),
    /// and it is live by then, it is warmed.
    #[tokio::test]
    async fn a_deployment_given_up_on_as_not_live_is_warmed_when_the_routes_return_to_it() {
        use crate::edge_cache::prewarm::RETRY_PASSES;
        let (backend_address, _backend) = start_backend().await;
        let live = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (control_plane, manifest_requests) =
            start_changing_control_plane(Arc::clone(&live), false).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![route("app.example.test", 41, backend_address)],
            true,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let client = temps_core::http_client::client();
        let config = config(control_plane);
        let mut warmed = Warmed::default();
        for _ in 0..RETRY_PASSES {
            pass(&cache, &store, &client, &config, &mut warmed).await;
        }
        // Given up on: the same routes ask nothing more.
        let asked = manifest_requests.load(Ordering::SeqCst);
        assert_eq!(asked, usize::from(RETRY_PASSES));
        assert_eq!(
            pass(&cache, &store, &client, &config, &mut warmed).await,
            PassReport::default()
        );
        assert_eq!(manifest_requests.load(Ordering::SeqCst), asked);

        // Away to 42 and back to 41 with no pass in between; 41 is live now.
        let snapshot = |deployment_id| PublicIngressSnapshot {
            enabled: true,
            routes: vec![route("app.example.test", deployment_id, backend_address)],
            edge_cache: true,
            ..PublicIngressSnapshot::default()
        };
        store.apply_public_snapshot(snapshot(42));
        store.apply_public_snapshot(snapshot(41));
        live.lock().push(manifest(41, &["/asset.js"]));

        let report = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(report.hosts_warmed, 1);
        assert_eq!(report.stored, 1);
        assert_eq!(manifest_requests.load(Ordering::SeqCst), asked + 1);
        assert!(cache
            .find(&key("app.example.test", 41, "/asset.js"))
            .await
            .is_some());
    }

    /// A cache with room for 2000 bytes stored and 1000 more still being
    /// sent, with 2990 of them held by two clients that were answered from
    /// entries no longer stored and have not read them: nothing fits until
    /// they do. The responses are returned unread.
    async fn cache_held_by_slow_clients() -> (Arc<EdgeCache>, Vec<Response>) {
        let (cache, _jobs) = EdgeCache::with_budgets(2000, COPY_BUDGET_BYTES, 1000);
        let mut reading = Vec::new();
        for (path, length) in [("/held-a", 1500), ("/held-b", 1490)] {
            let key = key("other.example.test", 1, path);
            cache
                .store(
                    key.clone(),
                    HeaderMap::new(),
                    Bytes::from(vec![5u8; length]),
                    fresh(),
                )
                .await;
            let found = cache.find(&key).await.expect("stored");
            reading.push(found.response.respond(&HeaderMap::new(), CacheStatus::Hit));
            cache.retire(&key, &found.response).await;
        }
        cache.settle().await;
        assert_eq!(cache.stats().held_bytes, 2990);
        (cache, reading)
    }

    /// An asset the cache had no room for is not written off with the
    /// host: when the clients holding the memory are done, the next pass
    /// fetches it, and only it. What the app keeps private is not asked
    /// for again, and neither is the manifest.
    #[tokio::test]
    async fn an_asset_the_cache_had_no_room_for_is_fetched_again() {
        let (backend_address, backend) = start_backend().await;
        let (control_plane, manifest_requests) =
            start_control_plane(vec![manifest(41, &["/asset.js", "/account"])], false).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![route("app.example.test", 41, backend_address)],
            true,
        );
        let (cache, reading) = cache_held_by_slow_clients().await;
        let client = temps_core::http_client::client();
        let config = config(control_plane);
        let mut warmed = Warmed::default();

        let report = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(
            report,
            PassReport {
                hosts_warmed: 0,
                hosts_waiting: 1,
                stored: 0,
                // `/account` is private; `/asset.js` is neither yet.
                failed: 1,
            }
        );
        assert_eq!(backend.requests.load(Ordering::SeqCst), 2);
        assert_eq!(cache.stats().prewarm_failed, 1);

        // The slow clients finish.
        drop(reading);
        let report = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(
            report,
            PassReport {
                hosts_warmed: 1,
                hosts_waiting: 0,
                stored: 1,
                failed: 0,
            }
        );
        assert_eq!(
            backend.requests.load(Ordering::SeqCst),
            3,
            "only the asset that found no room"
        );
        assert_eq!(manifest_requests.load(Ordering::SeqCst), 1);
        assert!(cache
            .find(&key("app.example.test", 41, "/asset.js"))
            .await
            .is_some());
        let stats = cache.stats();
        assert_eq!((stats.prewarmed, stats.prewarm_failed), (1, 1));

        let settled = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(settled, PassReport::default());
    }

    /// A cache that stays full is not asked to take the asset for ever.
    #[tokio::test]
    async fn an_asset_that_never_finds_room_is_left_to_fill_on_demand() {
        use crate::edge_cache::prewarm::RETRY_PASSES;
        let (backend_address, backend) = start_backend().await;
        let (control_plane, _manifest_requests) =
            start_control_plane(vec![manifest(41, &["/asset.js"])], false).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![route("app.example.test", 41, backend_address)],
            true,
        );
        let (cache, _reading) = cache_held_by_slow_clients().await;
        let client = temps_core::http_client::client();
        let config = config(control_plane);
        let mut warmed = Warmed::default();

        for attempt in 1..RETRY_PASSES {
            let report = pass(&cache, &store, &client, &config, &mut warmed).await;
            assert_eq!(report.hosts_waiting, 1, "pass {attempt}");
            assert_eq!(report.failed, 0, "pass {attempt}");
        }
        let last = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(
            last,
            PassReport {
                hosts_warmed: 1,
                hosts_waiting: 0,
                stored: 0,
                failed: 1,
            }
        );
        assert_eq!(cache.stats().prewarm_failed, 1);
        let settled = pass(&cache, &store, &client, &config, &mut warmed).await;
        assert_eq!(settled, PassReport::default());
        assert_eq!(
            backend.requests.load(Ordering::SeqCst),
            usize::from(RETRY_PASSES)
        );
    }

    /// Off unless the control plane turns it on: a worker that is not an
    /// edge asks for nothing and fetches nothing.
    #[tokio::test]
    async fn nothing_is_warmed_while_the_cache_is_off() {
        let (backend_address, backend) = start_backend().await;
        let (control_plane, manifest_requests) =
            start_control_plane(vec![manifest(41, &["/asset.js"])], false).await;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![route("app.example.test", 41, backend_address)],
            false,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let mut warmed = Warmed::default();

        let report = pass(
            &cache,
            &store,
            &temps_core::http_client::client(),
            &config(control_plane),
            &mut warmed,
        )
        .await;

        assert_eq!(report, PassReport::default());
        assert_eq!(manifest_requests.load(Ordering::SeqCst), 0);
        assert_eq!(backend.requests.load(Ordering::SeqCst), 0);
    }

    /// A manifest answered for another deployment is refused, not warmed
    /// under the wrong key.
    #[tokio::test]
    async fn a_manifest_for_another_deployment_is_refused() {
        let (backend_address, backend) = start_backend().await;
        let app =
            axum::Router::new().fallback(|| async { axum::Json(manifest(999, &["/asset.js"])) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = store_with(
            &dir,
            vec![route("app.example.test", 41, backend_address)],
            true,
        );
        let (cache, _jobs) = EdgeCache::new(DEFAULT_MEMORY_BYTES);
        let mut warmed = Warmed::default();

        let report = pass(
            &cache,
            &store,
            &temps_core::http_client::client(),
            &config(format!("http://{address}")),
            &mut warmed,
        )
        .await;

        assert_eq!(report.hosts_warmed, 0);
        assert_eq!(report.hosts_waiting, 1);
        assert_eq!(backend.requests.load(Ordering::SeqCst), 0);
    }
}
