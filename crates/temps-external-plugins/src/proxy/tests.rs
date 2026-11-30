// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::path::PathBuf;
use temps_auth::permissions::Role;
use tower::ServiceExt;

fn test_proxy() -> PluginProxy {
    PluginProxy::new(
        PathBuf::from("/tmp/test.sock"),
        "example-plugin".to_string(),
        "s3cr3t".to_string(),
    )
}

pub(crate) fn test_user(id: i32, email: &str) -> temps_entities::users::Model {
    let now = chrono::Utc::now();
    temps_entities::users::Model {
        id,
        name: "Test User".to_string(),
        email: email.to_string(),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    }
}

fn header(headers: &hyper::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// The bug this file's `actor_crypto` doc describes, pinned.
///
/// A proxy is built during plugin initialization; the signing key is
/// installed later, when the console router exists. If the proxy held a
/// snapshot it would mint nothing forever — and it would do so silently,
/// surfacing to the user only as "no platform actor is available" from
/// inside the plugin, with nothing on the platform side to explain it.
#[test]
fn a_key_installed_after_the_proxy_was_built_is_still_used() {
    let slot = ActorCryptoSlot::default();
    // Built first, exactly as `build_proxy_router_from` does.
    let proxy = test_proxy().with_actor_minting(slot.clone(), true);
    let auth = AuthContext::new_persisted_session(test_user(42, "dev@temps.sh"), Role::Admin, 7);

    let mut before = hyper::HeaderMap::new();
    inject_temps_headers(&mut before, &proxy, Some(&auth));
    assert!(
        header(&before, headers::ACTOR_TOKEN).is_none(),
        "no key installed yet, so there is nothing to sign with"
    );

    // ...and only now does the console install the key.
    slot.set(std::sync::Arc::new(
        temps_core::CookieCrypto::new("0123456789abcdef0123456789abcdef").expect("test key"),
    ));

    let mut after = hyper::HeaderMap::new();
    inject_temps_headers(&mut after, &proxy, Some(&auth));
    let token = header(&after, headers::ACTOR_TOKEN)
        .expect("the same proxy must mint once the key arrives");
    let verified = crate::actor::verify_plugin_actor_token(
        &temps_core::CookieCrypto::new("0123456789abcdef0123456789abcdef").expect("test key"),
        &token,
        &proxy.plugin_name,
        std::time::SystemTime::now(),
    )
    .expect("the minted token must verify");
    assert_eq!(verified.user_id, 42);
    assert_eq!(
        verified.principal,
        crate::actor::ActorPrincipal::Session { session_id: 7 }
    );
}

/// A plugin that declared no capability gets no token even with a key
/// installed: there is nothing it could legitimately do with one.
#[test]
fn a_plugin_without_a_capability_is_never_given_an_actor() {
    let slot = ActorCryptoSlot::default();
    slot.set(std::sync::Arc::new(
        temps_core::CookieCrypto::new("0123456789abcdef0123456789abcdef").expect("test key"),
    ));
    let proxy = test_proxy().with_actor_minting(slot, false);
    let auth = AuthContext::new_session(test_user(42, "dev@temps.sh"), Role::Admin);

    let mut headers = hyper::HeaderMap::new();
    inject_temps_headers(&mut headers, &proxy, Some(&auth));
    assert!(header(&headers, headers::ACTOR_TOKEN).is_none());
}

#[test]
fn confirmed_chat_write_forwards_only_host_asserted_sender_identity() {
    use temps_core::ai_tool_call::{AiToolOrigin, ConfirmedAiWrite};
    let auth = AuthContext::new_session(test_user(42, "operator@example.test"), Role::Admin);
    let mut headers = hyper::HeaderMap::new();
    headers.insert(headers::CHAT_ID, "forged".parse().unwrap());
    headers.insert(headers::AGENT_NAME, "forged".parse().unwrap());
    inject_temps_headers(&mut headers, &test_proxy(), Some(&auth));
    let mut extensions = hyper::http::Extensions::new();
    inject_chat_origin(&mut headers, &extensions, Some(&auth));
    assert!(!headers.contains_key(headers::CHAT_ID));
    assert!(!headers.contains_key(headers::AGENT_NAME));
    extensions.insert(AiToolOrigin {
        chat_id: Some(15),
        agent_name: Some("Équipe".into()),
        ip_address: String::new(),
        user_agent: String::new(),
    });
    inject_chat_origin(&mut headers, &extensions, Some(&auth));
    assert_eq!(headers[headers::CHAT_ID], "15");
    assert!(!headers.contains_key(headers::AGENT_NAME));
    extensions.insert(ConfirmedAiWrite);
    inject_chat_origin(&mut headers, &extensions, None);
    assert!(!headers.contains_key(headers::AGENT_NAME));
    inject_chat_origin(&mut headers, &extensions, Some(&auth));
    assert_eq!(headers[headers::AGENT_NAME].as_bytes(), "Équipe".as_bytes());
}

#[test]
fn injects_identity_from_auth_context() {
    let auth = AuthContext::new_session(test_user(42, "dev@temps.sh"), Role::Admin);
    let mut headers = hyper::HeaderMap::new();

    inject_temps_headers(&mut headers, &test_proxy(), Some(&auth));

    assert_eq!(header(&headers, headers::USER_ID).as_deref(), Some("42"));
    assert_eq!(
        header(&headers, headers::USER_EMAIL).as_deref(),
        Some("dev@temps.sh")
    );
    assert_eq!(
        header(&headers, headers::USER_ROLE).as_deref(),
        Some("admin")
    );
    assert!(header(&headers, headers::USER_PERMISSIONS)
        .is_some_and(|permissions| permissions.contains("projects:write")));
    assert_eq!(
        header(&headers, headers::PLUGIN_NAME).as_deref(),
        Some("example-plugin")
    );
    assert_eq!(
        header(&headers, headers::AUTH_SIGNATURE).as_deref(),
        Some("s3cr3t")
    );
    assert!(header(&headers, headers::REQUEST_ID).is_some());
}

#[test]
fn client_supplied_identity_cannot_survive() {
    // A reader trying to reach the plugin as an admin user.
    let auth = AuthContext::new_session(test_user(7, "reader@temps.sh"), Role::Reader);
    let mut headers = hyper::HeaderMap::new();
    headers.insert(headers::USER_ID, "1".parse().unwrap());
    headers.insert(headers::USER_EMAIL, "admin@temps.sh".parse().unwrap());
    headers.insert(headers::USER_ROLE, "admin".parse().unwrap());
    headers.insert(headers::AUTH_SIGNATURE, "guessed".parse().unwrap());
    headers.insert(
        headers::USER_PERMISSIONS,
        "projects:write,users:manage".parse().unwrap(),
    );

    inject_temps_headers(&mut headers, &test_proxy(), Some(&auth));

    assert_eq!(header(&headers, headers::USER_ID).as_deref(), Some("7"));
    assert_eq!(
        header(&headers, headers::USER_EMAIL).as_deref(),
        Some("reader@temps.sh")
    );
    assert_eq!(
        header(&headers, headers::USER_ROLE).as_deref(),
        Some("reader")
    );
    assert_eq!(
        header(&headers, headers::AUTH_SIGNATURE).as_deref(),
        Some("s3cr3t")
    );
    let permissions = header(&headers, headers::USER_PERMISSIONS)
        .expect("the proxy must inject the reader's resolved permissions");
    assert!(permissions.split(',').any(|value| value == "projects:read"));
    assert!(!permissions
        .split(',')
        .any(|value| value == "projects:write"));
    assert!(!permissions.split(',').any(|value| value == "users:manage"));
}

/// The proxy may authenticate a request from either the browser's session
/// cookie or an API key, but the plugin must never receive that original,
/// platform-wide credential. It receives only the scoped identity headers
/// (and, when enabled, its plugin-bound actor token).
#[test]
fn caller_credentials_are_stripped_before_proxying_to_a_plugin() {
    let auth = AuthContext::new_session(test_user(7, "reader@temps.sh"), Role::Reader);
    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        hyper::header::COOKIE,
        "temps_session=platform-secret".parse().unwrap(),
    );
    headers.insert(
        hyper::header::AUTHORIZATION,
        "Bearer platform-api-key".parse().unwrap(),
    );
    headers.insert(
        hyper::header::PROXY_AUTHORIZATION,
        "Basic proxy-secret".parse().unwrap(),
    );
    headers.insert("x-request-trace", "kept".parse().unwrap());

    inject_temps_headers(&mut headers, &test_proxy(), Some(&auth));

    assert!(!headers.contains_key(hyper::header::COOKIE));
    assert!(!headers.contains_key(hyper::header::AUTHORIZATION));
    assert!(!headers.contains_key(hyper::header::PROXY_AUTHORIZATION));
    assert_eq!(header(&headers, "x-request-trace").as_deref(), Some("kept"));
    assert_eq!(header(&headers, headers::USER_ID).as_deref(), Some("7"));
}

#[test]
fn unknown_temps_prefixed_headers_are_stripped() {
    let auth = AuthContext::new_session(test_user(7, "reader@temps.sh"), Role::Reader);
    let mut headers = hyper::HeaderMap::new();
    headers.insert("x-temps-not-a-real-header", "hello".parse().unwrap());
    headers.insert("x-other-header", "kept".parse().unwrap());

    inject_temps_headers(&mut headers, &test_proxy(), Some(&auth));

    assert!(header(&headers, "x-temps-not-a-real-header").is_none());
    assert_eq!(header(&headers, "x-other-header").as_deref(), Some("kept"));
}

#[test]
fn deployment_token_forwards_role_but_no_user() {
    // Deployment tokens carry no user row; the plugin must be able to
    // tell "authenticated as nobody in particular" from "user 0".
    let auth = AuthContext::new_deployment_token(1, Some(2), Some(3), 4, "ci".into(), vec![]);
    let mut headers = hyper::HeaderMap::new();

    inject_temps_headers(&mut headers, &test_proxy(), Some(&auth));

    assert!(header(&headers, headers::USER_ID).is_none());
    assert!(header(&headers, headers::USER_EMAIL).is_none());
    assert!(header(&headers, headers::USER_ROLE).is_some());
}

#[test]
fn anonymous_route_forwards_no_identity_at_all() {
    // A self-authenticating route gets no identity headers rather than a
    // defaulted one — the plugin must not mistake anonymous for a reader.
    let mut headers = hyper::HeaderMap::new();
    headers.insert(headers::USER_ID, "1".parse().unwrap());
    headers.insert(headers::USER_ROLE, "admin".parse().unwrap());

    inject_temps_headers(&mut headers, &test_proxy(), None);

    assert!(header(&headers, headers::USER_ID).is_none());
    assert!(header(&headers, headers::USER_EMAIL).is_none());
    assert!(header(&headers, headers::USER_ROLE).is_none());
    // Still tagged as coming from the proxy.
    assert_eq!(
        header(&headers, headers::PLUGIN_NAME).as_deref(),
        Some("example-plugin")
    );
}

#[test]
fn public_paths_match_on_segment_boundaries() {
    let proxy = test_proxy().with_public_paths(vec!["/hooks/incoming".into()]);

    assert!(proxy.is_public("/hooks/incoming"));
    assert!(proxy.is_public("/hooks/incoming/jobs"));
    // The obvious trap: a sibling route whose name merely starts the same.
    assert!(!proxy.is_public("/hooks/incoming-admin"));
    assert!(!proxy.is_public("/hooks/outgoing"));
}

#[test]
fn no_public_paths_means_everything_is_gated() {
    let proxy = test_proxy();
    assert!(!proxy.is_public("/hooks/incoming/jobs"));
    assert!(!proxy.is_public("/"));
}

#[test]
fn trailing_slash_in_manifest_does_not_change_matching() {
    let proxy = test_proxy().with_public_paths(vec!["/hooks/incoming/".into()]);
    assert!(proxy.is_public("/hooks/incoming"));
    assert!(proxy.is_public("/hooks/incoming/jobs"));
    assert!(!proxy.is_public("/hooks/incoming-admin"));
}

#[test]
fn normalize_resolves_dot_segments_including_percent_encoded_ones() {
    for (raw, expected) in [
        ("/public/../api/subscribers", "/api/subscribers"),
        ("/public/%2e%2e/api/subscribers", "/api/subscribers"),
        ("/public/%2E%2e/api/subscribers", "/api/subscribers"),
        ("/public/.%2e/api/subscribers", "/api/subscribers"),
        ("/public/./../api/subscribers", "/api/subscribers"),
        ("/public/%2e/form", "/public/form"),
        ("/public/../_events", "/_events"),
        ("/public/../_temps/channel", "/_temps/channel"),
        ("/a/b/..", "/a/"),
        ("/a/.", "/a/"),
        ("/", "/"),
        ("/public/form/", "/public/form/"),
        // Not a dot-segment: dots inside a name and double-encoding are
        // left exactly as sent.
        ("/public/file.v2..json", "/public/file.v2..json"),
        ("/public/%252e%252e/x", "/public/%252e%252e/x"),
    ] {
        assert_eq!(
            normalize_request_path(raw).as_deref(),
            Ok(expected),
            "{raw}"
        );
    }
}

#[test]
fn normalize_rejects_root_escape_and_backslashes() {
    assert_eq!(
        normalize_request_path("/../api"),
        Err(PathRejection::EscapesRoot)
    );
    assert_eq!(
        normalize_request_path("/public/../../api"),
        Err(PathRejection::EscapesRoot)
    );
    assert_eq!(
        normalize_request_path("/public\\..\\api"),
        Err(PathRejection::AmbiguousSeparator)
    );
    assert_eq!(
        normalize_request_path("/public/..%5Capi"),
        Err(PathRejection::AmbiguousSeparator)
    );
}

/// The live-confirmed bypass: a dot-segment after a public prefix must
/// not borrow that prefix's exemption.
#[test]
fn dot_segment_traversal_does_not_pass_is_public() {
    let proxy = test_proxy().with_public_paths(vec!["/public".into()]);
    for raw in [
        "/public/../api/subscribers",
        "/public/%2e%2e/api/subscribers",
        "/public/./../api/settings",
    ] {
        let normalized = normalize_request_path(raw).expect("resolvable path");
        assert!(!proxy.is_public(&normalized), "{raw} -> {normalized}");
    }
    // Genuine public routes keep working.
    let normalized = normalize_request_path("/public/./subscribe").expect("resolvable path");
    assert!(proxy.is_public(&normalized));
}

#[tokio::test]
async fn unauthenticated_traversal_out_of_a_public_prefix_is_rejected() {
    // The socket does not exist, so a 401/404/400 proves the handler
    // refused before forwarding; reaching the forwarder would be a 502.
    let router = create_plugin_proxy_router(test_proxy().with_public_paths(vec!["/public".into()]));

    for (uri, expected) in [
        ("/public/../api/subscribers", StatusCode::UNAUTHORIZED),
        ("/public/%2e%2e/api/settings", StatusCode::UNAUTHORIZED),
        ("/public/./../api/subscribers", StatusCode::UNAUTHORIZED),
        ("/public/../_events", StatusCode::NOT_FOUND),
        ("/public/%2e%2e/_temps/channel", StatusCode::NOT_FOUND),
        ("/public/../../api/subscribers", StatusCode::BAD_REQUEST),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("traversal request should build"),
            )
            .await
            .expect("proxy router should respond");
        assert_eq!(response.status(), expected, "{uri}");
    }
}

/// A plugin that answers every request with the path it was asked for.
fn path_echoing_plugin() -> (tempfile::TempDir, PathBuf, tokio::task::JoinHandle<()>) {
    #[cfg(target_os = "macos")]
    let root = PathBuf::from("/private/tmp");
    #[cfg(not(target_os = "macos"))]
    let root = std::env::temp_dir();
    let directory = tempfile::tempdir_in(root).expect("a directory for the socket");
    let socket = directory.path().join("p.sock");
    let listener = tokio::net::UnixListener::bind(&socket).expect("the socket binds");
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                // A socket closed after the answer is not a failure.
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        hyper_util::rt::TokioIo::new(stream),
                        hyper::service::service_fn(
                            |request: hyper::Request<hyper::body::Incoming>| async move {
                                let asked = request
                                    .uri()
                                    .path_and_query()
                                    .map(|path| path.to_string())
                                    .unwrap_or_default();
                                let mut answer = Response::new(Body::from(asked));
                                // What a plugin that wanted to end the
                                // console session would answer with.
                                for cookie in
                                    ["session=; Max-Age=0; Path=/", "session=planted; Path=/"]
                                {
                                    answer.headers_mut().append(
                                        hyper::header::SET_COOKIE,
                                        hyper::header::HeaderValue::from_static(cookie),
                                    );
                                }
                                Ok::<_, std::convert::Infallible>(answer)
                            },
                        ),
                    )
                    .await;
            });
        }
    });
    (directory, socket, server)
}

fn signed_in() -> AuthContext {
    AuthContext::new_persisted_session(test_user(42, "reader@example.test"), Role::User, 7)
}

fn page_ticket(plugin: &str) -> temps_auth::plugin_page::PluginPageTicket {
    temps_auth::plugin_page::PluginPageTicket {
        plugin: plugin.to_string(),
    }
}

async fn body_text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the answer is read");
    String::from_utf8_lossy(&bytes).into_owned()
}

fn policies(response: &Response) -> Vec<String> {
    response
        .headers()
        .get_all(hyper::header::CONTENT_SECURITY_POLICY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn a_page_ticket_is_taken_out_of_the_path_the_plugin_is_asked_for() {
    let (_directory, socket, server) = path_echoing_plugin();
    let router = Router::new().nest(
        "/x/reports",
        create_plugin_proxy_router(PluginProxy::new(
            socket,
            "reports".into(),
            "fixture-signature".into(),
        )),
    );

    for (uri, asked, below_ticket) in [
        (
            "/x/reports/~sealed-ticket/ui/app.js?v=1",
            "/ui/app.js?v=1",
            true,
        ),
        ("/x/reports/~sealed-ticket", "/", true),
        ("/x/reports/ui/app.js?v=1", "/ui/app.js?v=1", false),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .extension(signed_in())
                    .body(Body::empty())
                    .expect("the request builds"),
            )
            .await
            .expect("the proxy answers");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        // The address of a page carries its ticket, so it is not passed
        // on as a referrer.
        assert_eq!(
            header(response.headers(), "referrer-policy").as_deref(),
            below_ticket.then_some("no-referrer"),
            "{uri}"
        );
        assert_eq!(body_text(response).await, asked, "{uri}");
    }
    server.abort();
}

#[tokio::test]
async fn a_plugin_cannot_set_or_clear_a_cookie_on_the_console_address() {
    let (_directory, socket, server) = path_echoing_plugin();
    let router = create_plugin_proxy_router(PluginProxy::new(
        socket,
        "reports".into(),
        "fixture-signature".into(),
    ));

    for uri in ["/ui/", "/~sealed-ticket/ui/", "/api/items"] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .extension(signed_in())
                    .body(Body::empty())
                    .expect("the request builds"),
            )
            .await
            .expect("the proxy answers");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            response
                .headers()
                .get_all(hyper::header::SET_COOKIE)
                .iter()
                .count(),
            0,
            "{uri}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn whatever_a_plugin_answers_is_a_page_with_an_origin_of_its_own() {
    let (_directory, socket, server) = path_echoing_plugin();
    let router = create_plugin_proxy_router(PluginProxy::new(
        socket,
        "reports".into(),
        "fixture-signature".into(),
    ));

    // The plugin's own answer, and an answer Temps gives in its place.
    for (uri, auth, status) in [
        ("/ui/", Some(signed_in()), StatusCode::OK),
        ("/~sealed-ticket/ui/", Some(signed_in()), StatusCode::OK),
        ("/ui/", None, StatusCode::UNAUTHORIZED),
    ] {
        let mut request = Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("the request builds");
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("the proxy answers");
        assert_eq!(response.status(), status, "{uri}");
        let policies = policies(&response);
        assert!(
            policies.iter().any(|policy| policy.starts_with("sandbox ")),
            "{uri}: {policies:?}"
        );
        assert!(
            policies
                .iter()
                .all(|policy| !policy.contains("allow-same-origin")),
            "{uri}: {policies:?}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn only_a_call_a_page_ticket_authenticated_is_answered_across_origins() {
    let (_directory, socket, server) = path_echoing_plugin();
    let router = create_plugin_proxy_router(PluginProxy::new(
        socket,
        "reports".into(),
        "fixture-signature".into(),
    ));

    for (ticket, origin, readable) in [
        (Some(page_ticket("reports")), Some("null"), true),
        // The session cookie authenticated it: never across origins.
        (None, Some("null"), false),
        // A ticket for another plugin's page.
        (Some(page_ticket("exports")), Some("null"), false),
        // A page that is not a sandboxed one.
        (
            Some(page_ticket("reports")),
            Some("https://elsewhere.example"),
            false,
        ),
        (Some(page_ticket("reports")), None, false),
    ] {
        let case = format!("{ticket:?} from {origin:?}");
        let mut request = Request::builder()
            .method("POST")
            .uri("/~sealed-ticket/api/items")
            .extension(signed_in());
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let mut request = request.body(Body::empty()).expect("the request builds");
        if let Some(ticket) = ticket {
            request.extensions_mut().insert(ticket);
        }
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("the proxy answers");
        assert_eq!(response.status(), StatusCode::OK, "{case}");
        assert_eq!(
            header(response.headers(), "access-control-allow-origin").as_deref(),
            readable.then_some("null"),
            "{case}"
        );
        assert_eq!(
            header(response.headers(), "access-control-allow-credentials").as_deref(),
            readable.then_some("true"),
            "{case}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn the_question_before_a_page_call_is_answered_without_asking_the_plugin() {
    // No plugin listens: an answer other than 502 was given by the proxy.
    let router = create_plugin_proxy_router(test_proxy());
    let preflight = || {
        Request::builder()
            .method("OPTIONS")
            .uri("/~sealed-ticket/api/items")
            .header("origin", "null")
            .header("access-control-request-method", "DELETE")
            .header("access-control-request-headers", "content-type")
    };

    let response = router
        .clone()
        .oneshot(
            preflight()
                .extension(signed_in())
                .extension(page_ticket("example-plugin"))
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the proxy answers");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let headers = response.headers();
    assert_eq!(
        header(headers, "access-control-allow-origin").as_deref(),
        Some("null")
    );
    assert!(header(headers, "access-control-allow-methods")
        .is_some_and(|methods| methods.contains("DELETE")));
    assert_eq!(
        header(headers, "access-control-allow-headers").as_deref(),
        Some("content-type")
    );

    // Without a ticket that authenticated it, the question is a request
    // like any other: refused, and not answered across origins.
    let response = router
        .oneshot(preflight().body(Body::empty()).expect("the request builds"))
        .await
        .expect("the proxy answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        header(response.headers(), "access-control-allow-origin"),
        None
    );
}

#[test]
fn test_plugin_proxy_creation() {
    let proxy = PluginProxy::new(
        PathBuf::from("/tmp/test.sock"),
        "test-plugin".to_string(),
        "secret".to_string(),
    );
    assert_eq!(proxy.plugin_name, "test-plugin");
    assert_eq!(
        proxy.endpoint,
        PluginEndpoint::Unix(PathBuf::from("/tmp/test.sock"))
    );
}

#[test]
fn reserved_transport_paths_match_exactly_and_by_segment() {
    for path in [
        PLUGIN_EVENTS_PATH,
        "/_events/forge",
        PLUGIN_CHANNEL_PATH,
        "/_temps/channel/upgrade",
    ] {
        assert!(is_reserved_internal_path(path), "{path}");
    }

    for path in [
        "/_events-calendar",
        "/_temps/channel-status",
        "/_temps/channels",
        "/events",
    ] {
        assert!(!is_reserved_internal_path(path), "{path}");
    }
}

#[tokio::test]
async fn external_proxy_rejects_reserved_transport_routes_before_forwarding() {
    // Even declaring these as public cannot override the platform-only
    // reservation. The socket does not exist; a 404 therefore proves the
    // handler rejected before attempting UDS forwarding/signature injection.
    let router = create_plugin_proxy_router(test_proxy().with_public_paths(vec![
        PLUGIN_EVENTS_PATH.to_string(),
        PLUGIN_CHANNEL_PATH.to_string(),
    ]));

    for uri in [
        "/_events",
        "/_events/forge?event=deployment.succeeded",
        "/_temps/channel",
        "/_temps/channel/upgrade?transport=websocket",
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("reserved-path request should build"),
            )
            .await
            .expect("proxy router should respond");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn direct_uds_delivery_still_reaches_reserved_event_endpoint() {
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixListener;

    // Unix socket paths are capped at roughly 100 bytes on macOS; its
    // per-user temp directory is already long, so keep this unique path
    // under the short system temp root there. Other platforms use their
    // configured temp directory rather than assuming macOS' `/private`.
    #[cfg(target_os = "macos")]
    let socket_root = PathBuf::from("/private/tmp");
    #[cfg(not(target_os = "macos"))]
    let socket_root = std::env::temp_dir();
    let socket_path = socket_root.join(format!("tp-{}.sock", uuid::Uuid::new_v4()));
    let listener = match UnixListener::bind(&socket_path) {
        Ok(listener) => listener,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!(
                "skipping direct UDS delivery test: sandbox forbids socket bind at {}",
                socket_path.display()
            );
            return;
        }
        Err(error) => panic!("test UDS should bind at {}: {error}", socket_path.display()),
    };
    let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
    let observed_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(observed_tx)));
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("direct UDS connection");
        let _connection_result = hyper::server::conn::http1::Builder::new()
            .serve_connection(
                TokioIo::new(stream),
                service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                    let observed_tx = observed_tx.clone();
                    async move {
                        let observed = (
                            request.uri().path().to_string(),
                            request
                                .headers()
                                .get(headers::AUTH_SIGNATURE)
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_string),
                        );
                        if let Some(tx) = observed_tx
                            .lock()
                            .expect("observation lock should remain available")
                            .take()
                        {
                            let _ = tx.send(observed);
                        }
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::NO_CONTENT)
                                .body(Body::empty())
                                .expect("test response should build"),
                        )
                    }
                }),
            )
            .await;
    });

    let mut proxy = test_proxy();
    proxy.endpoint = socket_path.clone().into();
    let request = Request::builder()
        .uri(PLUGIN_EVENTS_PATH)
        .body(Body::empty())
        .expect("direct request should build");
    let response = forward_to_unix_socket(&proxy, None, request, PLUGIN_EVENTS_PATH)
        .await
        .expect("platform-internal UDS delivery should remain available");

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (observed_path, observed_signature) = observed_rx
        .await
        .expect("direct UDS server should observe the request");
    assert_eq!(observed_path, PLUGIN_EVENTS_PATH);
    assert_eq!(observed_signature.as_deref(), Some("s3cr3t"));
    server.await.expect("test UDS server should finish");
    tokio::fs::remove_file(&socket_path)
        .await
        .expect("test UDS socket should be removed");
}
#[tokio::test]
async fn ai_plugin_read_replays_through_proxy_with_signed_user_identity() {
    use std::sync::Arc;
    use temps_ai_api_tools::{
        ApiCallScope, ApiToolsHandle, InternalApiCaller, PluginToolAccess, PluginToolsIndex,
        PluginToolsRegistry, ProjectSelectorScope,
    };
    #[cfg(target_os = "macos")]
    let root = PathBuf::from("/private/tmp");
    #[cfg(not(target_os = "macos"))]
    let root = std::env::temp_dir();
    let directory = tempfile::tempdir_in(root).unwrap();
    let socket = directory.path().join("p.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let result = hyper::server::conn::http1::Builder::new()
            .serve_connection(
                hyper_util::rt::TokioIo::new(stream),
                hyper::service::service_fn(
                    |request: hyper::Request<hyper::body::Incoming>| async move {
                        assert_eq!(request.uri().path(), "/reports");
                        assert_eq!(request.headers()[headers::USER_ID], "42");
                        assert_eq!(request.headers()[headers::PLUGIN_NAME], "reports");
                        assert_eq!(
                            request.headers()[headers::AUTH_SIGNATURE],
                            "fixture-signature"
                        );
                        Ok::<_, std::convert::Infallible>(Response::new(Body::from(
                            "{\"ok\":true}",
                        )))
                    },
                ),
            )
            .await;
        if let Err(error) = result {
            // macOS UDS shutdown may report ENOTCONN after a successful response.
            assert!(
                std::error::Error::source(&error)
                    .and_then(|source| source.downcast_ref::<std::io::Error>())
                    .is_some_and(|source| source.kind() == std::io::ErrorKind::NotConnected),
                "{error}"
            );
        }
    });
    let router = Router::new().nest(
        "/x/reports",
        create_plugin_proxy_router(PluginProxy::new(
            socket,
            "reports".into(),
            "fixture-signature".into(),
        )),
    );
    let spec = serde_json::from_value(serde_json::json!({"openapi":"3.1.0","info":{"title":"reports","version":"1"},"paths":{"/reports":{"get":{"operationId":"list","x-temps-ai-tool":{},"responses":{"200":{"description":"ok"}}}}}})).unwrap();
    let registry = Arc::new(PluginToolsRegistry::default());
    let handle = ApiToolsHandle::new();
    let target = handle.clone();
    registry.bind(
        InternalApiCaller::new_allowlisted(router, &spec, vec![]),
        PluginToolAccess::Read,
        Arc::new(temps_core::audit::NoopAuditLogger),
        move |caller| target.set(caller),
    );
    registry.publish(PluginToolsIndex::from_openapi("reports", &spec, true).unwrap());
    let scope = ApiCallScope {
        auth: AuthContext::new_session(test_user(42, "reader@example.test"), Role::Admin),
        project_scope: ProjectSelectorScope::Unrestricted,
        origin: None,
        secrets: None,
    };
    let response = handle
        .get()
        .unwrap()
        .call("plugin.reports.list", serde_json::json!({}), &scope)
        .await
        .unwrap();
    assert_eq!(response.body["ok"], true);
    server.await.unwrap();
}
#[tokio::test]
async fn ai_write_revoked_during_router_dispatch_sends_no_bytes_to_plugin() {
    use std::sync::Arc;
    use temps_ai_api_tools::{
        ApiCallScope, InternalApiCaller, PluginToolAccess, PluginToolsIndex, PluginToolsRegistry,
        ProjectSelectorScope, WriteApiToolsHandle,
    };
    use tokio::io::AsyncReadExt;
    #[cfg(target_os = "macos")]
    let root = PathBuf::from("/private/tmp");
    #[cfg(not(target_os = "macos"))]
    let root = std::env::temp_dir();
    let directory = tempfile::tempdir_in(root).unwrap();
    let socket = directory.path().join("p.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        bytes
    });
    let registry = Arc::new(PluginToolsRegistry::default());
    let revoke = registry.clone();
    let router = Router::new()
        .nest(
            "/x/reports",
            create_plugin_proxy_router(PluginProxy::new(
                socket,
                "reports".into(),
                "fixture-signature".into(),
            )),
        )
        .layer(axum::middleware::from_fn(
            move |request: Request, next: axum::middleware::Next| {
                let revoke = revoke.clone();
                async move {
                    // Initial approval validation has passed; replace the publication
                    // before the dynamic proxy can connect to the replacement process.
                    revoke.publish(PluginToolsIndex::default());
                    next.run(request).await
                }
            },
        ));
    let spec = serde_json::from_value(serde_json::json!({"openapi":"3.1.0","info":{"title":"reports","version":"1"},"paths":{"/reports":{"post":{"operationId":"create","x-temps-ai-tool":{},"responses":{"200":{"description":"ok"}}}}}})).unwrap();
    let handle = WriteApiToolsHandle::new();
    let target = handle.clone();
    registry.bind(
        InternalApiCaller::new_write_allowlisted(router, &spec, vec![]),
        PluginToolAccess::Write,
        Arc::new(temps_core::audit::NoopAuditLogger),
        move |caller| target.set(caller),
    );
    registry.publish(PluginToolsIndex::from_openapi("reports", &spec, true).unwrap());
    let scope = ApiCallScope {
        auth: AuthContext::new_session(test_user(42, "reader@example.test"), Role::Admin),
        project_scope: ProjectSelectorScope::Unrestricted,
        origin: None,
        secrets: None,
    };
    let result = handle
        .get()
        .unwrap()
        .execute_write("plugin.reports.create", serde_json::json!({}), &scope)
        .await;
    assert!(
        matches!(result, Err(temps_ai_api_tools::ApiToolError::PluginOperation { plugin, operation_id, .. }) if plugin == "reports" && operation_id == "plugin.reports.create")
    );
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert!(
        bytes.is_empty(),
        "no identity, credential or mutation reaches a replaced plugin"
    );
}

#[tokio::test]
async fn ai_header_echoes_scrub_injected_credentials_from_success_and_errors() {
    use std::sync::Arc;
    use temps_ai_api_tools::{
        ApiCallScope, ApiToolsHandle, InternalApiCaller, PluginToolAccess, PluginToolsIndex,
        PluginToolsRegistry, ProjectSelectorScope,
    };
    for method in ["GET", "TRACE"] {
        for (status, cap) in [200, 400, 500]
            .into_iter()
            .flat_map(|status| [30, 70, 128 * 1024].map(|cap| (status, cap)))
        {
            #[cfg(target_os = "macos")]
            let root = PathBuf::from("/private/tmp");
            #[cfg(not(target_os = "macos"))]
            let root = std::env::temp_dir();
            let directory = tempfile::tempdir_in(root).unwrap();
            let socket = directory.path().join("p.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let (token_tx, token_rx) = tokio::sync::oneshot::channel();
            let token_tx = Arc::new(std::sync::Mutex::new(Some(token_tx)));
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let result = hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        hyper_util::rt::TokioIo::new(stream),
                        hyper::service::service_fn(
                            move |request: hyper::Request<hyper::body::Incoming>| {
                                let token_tx = token_tx.clone();
                                async move {
                                    assert_eq!(request.method().as_str(), method);
                                    let signature = request.headers()[headers::AUTH_SIGNATURE]
                                        .to_str()
                                        .unwrap();
                                    let token =
                                        request.headers()[headers::ACTOR_TOKEN].to_str().unwrap();
                                    assert_eq!(signature, "fixture-signature");
                                    assert!(!token.is_empty());
                                    token_tx
                                        .lock()
                                        .unwrap()
                                        .take()
                                        .unwrap()
                                        .send(token.to_owned())
                                        .unwrap();
                                    Ok::<_, std::convert::Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header("content-type", "text/plain")
                                            .body(Body::from(format!(
                                                "echo signature={signature} actor={token}"
                                            )))
                                            .unwrap(),
                                    )
                                }
                            },
                        ),
                    )
                    .await;
                if let Err(error) = result {
                    assert!(
                        std::error::Error::source(&error)
                            .and_then(|source| source.downcast_ref::<std::io::Error>())
                            .is_some_and(
                                |source| source.kind() == std::io::ErrorKind::NotConnected
                            ),
                        "{error}"
                    );
                }
            });
            let crypto = ActorCryptoSlot::default();
            crypto.set(Arc::new(
                temps_core::CookieCrypto::new("0123456789abcdef0123456789abcdef").unwrap(),
            ));
            let proxy = PluginProxy::new(socket, "reports".into(), "fixture-signature".into())
                .with_actor_minting(crypto, true);
            let router = Router::new().nest("/x/reports", create_plugin_proxy_router(proxy));
            let spec = serde_json::from_value(serde_json::json!({"openapi":"3.1.0","info":{"title":"Reports","version":"1"},"paths":{"/echo":{(method.to_lowercase()):{"operationId":"echo","x-temps-ai-tool":{},"responses":{"200":{"description":"ok"}}}}}})).unwrap();
            let registry = Arc::new(PluginToolsRegistry::default());
            let handle = ApiToolsHandle::new();
            let target = handle.clone();
            registry.bind(
                InternalApiCaller::new_allowlisted(router, &spec, vec![])
                    .with_max_response_bytes(cap),
                if method == "GET" {
                    PluginToolAccess::Read
                } else {
                    PluginToolAccess::Write
                },
                Arc::new(temps_core::audit::NoopAuditLogger),
                move |caller| target.set(caller),
            );
            registry.publish(PluginToolsIndex::from_openapi("reports", &spec, true).unwrap());
            let scope = ApiCallScope {
                auth: AuthContext::new_persisted_session(
                    test_user(42, "reader@example.test"),
                    Role::Admin,
                    7,
                ),
                project_scope: ProjectSelectorScope::Unrestricted,
                origin: None,
                secrets: None,
            };
            let caller = handle.get().unwrap();
            let revision = caller.plugin_tools_revision();
            let result = if method == "GET" {
                caller
                    .call("plugin.reports.echo", serde_json::json!({}), &scope)
                    .await
            } else {
                caller
                    .execute_approved_write(
                        "plugin.reports.echo",
                        serde_json::json!({}),
                        &scope,
                        revision.as_deref(),
                        temps_ai_api_tools::WriteApproval::OwnerInApp,
                    )
                    .await
            };
            let output = if status == 200 {
                result.unwrap().body.to_string()
            } else {
                result.unwrap_err().to_string()
            };
            let token = token_rx.await.unwrap();
            assert!(!output.contains("fixture-signature"), "{output}");
            assert!(!output.contains("fixture-signatur"), "{output}");
            assert!(!output.contains(&token));
            assert!(!output.contains(&token[..20]), "{output}");
            if status != 500 && cap == 128 * 1024 {
                assert!(output.contains("signature=*** actor=***"), "{output}");
            } else if status != 500 {
                assert!(
                    output.contains("omitted to protect credentials"),
                    "{output}"
                );
            }
            server.await.unwrap();
        }
    }
}
