// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use std::collections::HashMap;

use super::*;

/// `Basic` of `me:right`.
const RIGHT: &str = "Basic bWU6cmlnaHQ=";

fn is_right(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .is_some_and(|value| value == RIGHT)
}

/// Serves `build(address)` and returns the address.
async fn registry(build: impl FnOnce(String) -> Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let router = build(address.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}

/// A registry that answers `/v2/` with `challenge` until the account is right.
fn challenging(challenge: String) -> Router {
    Router::new()
        .route(
            "/v2/",
            get(move |headers: HeaderMap| async move {
                if is_right(&headers) {
                    StatusCode::OK.into_response()
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        [("www-authenticate", challenge.clone())],
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/token",
            get(
                |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| async move {
                    if query.get("service").map(String::as_str) != Some("a, b") {
                        return StatusCode::BAD_REQUEST;
                    }
                    if is_right(&headers) {
                        StatusCode::OK
                    } else {
                        StatusCode::UNAUTHORIZED
                    }
                },
            ),
        )
}

async fn check_at(registry: &str, password: &str) -> CheckResult {
    RegistryLoginChecker::unguarded()
        .check(LoginToCheck {
            registry,
            plain_http: true,
            username: "me",
            password,
        })
        .await
}

#[tokio::test]
async fn a_basic_registry_accepts_or_refuses_the_account() {
    let address = registry(|_| challenging("Basic realm=\"x\"".to_string())).await;
    assert_eq!(check_at(&address, "right").await, CheckResult::working());
    let wrong = check_at(&address, "hunter2").await;
    assert_eq!(wrong.status, CheckStatus::Rejected);
    assert!(!wrong.detail.unwrap().contains("hunter2"));
}

#[tokio::test]
async fn a_token_registry_is_asked_at_its_token_endpoint() {
    let address = registry(|address| {
        challenging(format!(
            "Bearer realm=\"http://{address}/token\",service=\"a, b\""
        ))
    })
    .await;
    assert_eq!(check_at(&address, "right").await, CheckResult::working());
    assert_eq!(
        check_at(&address, "wrong").await.status,
        CheckStatus::Rejected
    );
}

/// An outage is not a refusal: nobody is told that their login broke.
#[tokio::test]
async fn an_outage_says_nothing_about_the_account() {
    let address = registry(|_| {
        Router::new().route("/v2/", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
    })
    .await;
    let down = check_at(&address, "right").await;
    assert_eq!(down.status, CheckStatus::Unreachable);
    assert!(down.detail.unwrap().contains("503"));

    // A firewall that turns this server away never saw the account.
    let wall =
        registry(|_| Router::new().route("/v2/", get(|| async { StatusCode::FORBIDDEN }))).await;
    assert_eq!(
        check_at(&wall, "right").await.status,
        CheckStatus::Unreachable
    );

    let closed = check_at("127.0.0.1:1", "right").await;
    assert_eq!(closed.status, CheckStatus::Unreachable);
}

/// A redirect must not carry the password to another address.
#[tokio::test]
async fn a_redirect_is_not_followed() {
    let address = registry(|address| {
        Router::new()
            .route(
                "/v2/",
                get(move || async move {
                    axum::response::Redirect::temporary(&format!("http://{address}/elsewhere"))
                }),
            )
            .route("/elsewhere", get(|| async { StatusCode::OK }))
    })
    .await;
    assert_eq!(
        check_at(&address, "right").await.status,
        CheckStatus::Unreachable
    );
}

#[tokio::test]
async fn a_private_address_is_not_contacted() {
    let checker = RegistryLoginChecker::new().unwrap();
    for registry in ["127.0.0.1:5000", "169.254.169.254", "localhost:5000"] {
        let result = checker
            .check(LoginToCheck {
                registry,
                plain_http: true,
                username: "me",
                password: "right",
            })
            .await;
        assert_eq!(result.status, CheckStatus::Blocked, "{registry}");
    }
}

#[test]
fn the_password_never_leaves_https_for_http() {
    let login = LoginToCheck {
        registry: "registry.example.com",
        plain_http: false,
        username: "me",
        password: "right",
    };
    let base = api_url(&login).unwrap();
    assert!(token_url(&base, "http://auth.example.com/token", None, &login).is_none());
    assert!(token_url(&base, "ftp://auth.example.com/token", None, &login).is_none());
    let url = token_url(
        &base,
        "https://auth.example.com/token?x=1",
        Some("s"),
        &login,
    )
    .unwrap();
    assert_eq!(url.query(), Some("x=1&service=s&account=me"));
}

#[test]
fn docker_hub_is_asked_at_its_api() {
    let login = LoginToCheck {
        registry: DOCKER_HUB,
        plain_http: false,
        username: "me",
        password: "right",
    };
    assert_eq!(
        api_url(&login).unwrap().as_str(),
        "https://registry-1.docker.io/v2/"
    );
}

#[test]
fn challenges_are_read_whatever_their_order() {
    assert_eq!(
        Challenge::parse("bearer service=\"s\", realm=\"https://a/t\""),
        Some(Challenge::Bearer {
            realm: "https://a/t".to_string(),
            service: Some("s".to_string())
        })
    );
    assert_eq!(Challenge::parse("Bearer service=\"s\""), None);
    assert_eq!(Challenge::parse("Negotiate"), None);
}

/// A proxy looks hosts up itself, so what it connects to was never checked.
/// The environment belongs to the whole process: another one runs the test
/// above with a proxy that does not exist.
#[test]
fn a_proxy_of_the_environment_is_not_used() {
    let mut other = std::process::Command::new(std::env::current_exe().unwrap());
    other.args([
        "--exact",
        "check::tests::a_basic_registry_accepts_or_refuses_the_account",
    ]);
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        other.env(name, "http://127.0.0.1:1");
    }
    for name in ["NO_PROXY", "no_proxy", "REQUEST_METHOD"] {
        other.env_remove(name);
    }
    let output = other.output().unwrap();
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
}

#[tokio::test]
async fn a_name_server_that_never_answers_ends_the_check() {
    let silent = std::future::pending::<Result<(), UrlValidationError>>();
    assert!(matches!(
        in_time(Duration::from_millis(10), silent).await,
        Err(UrlValidationError::DnsResolutionFailed(_))
    ));
    let found = std::future::ready(Ok::<_, UrlValidationError>(()));
    assert!(in_time(Duration::from_secs(5), found).await.is_ok());
}
