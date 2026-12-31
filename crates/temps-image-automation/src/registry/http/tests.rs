// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use wiremock::matchers::{basic_auth, bearer_token, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::policy::PolicyKind;
use crate::registry::RegistryCredentials;

const DIGEST_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const MANIFEST: &str = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","size":2},"layers":[]}"#;

fn repository() -> ImageRepository {
    ImageRepository::parse("registry.example.com/org/app").expect("valid image")
}

fn follow(tag: &str) -> Policy {
    Policy::compile(PolicyKind::Tag, Some(tag), None, None).expect("valid policy")
}

fn semver(range: &str) -> Policy {
    Policy::compile(PolicyKind::Semver, None, Some(range), None).expect("valid policy")
}

fn with_credentials() -> RegistryAccess {
    RegistryAccess {
        credentials: Some(RegistryCredentials {
            username: "robot".to_string(),
            password: "s3cret-pass".to_string(),
        }),
        ..Default::default()
    }
}

async fn resolve(
    server: &MockServer,
    access: &RegistryAccess,
    policy: &Policy,
) -> Result<Option<ResolvedImage>, RegistryError> {
    HttpImageRegistry::for_test_server(&server.uri())
        .resolve(&repository(), access, policy)
        .await
}

fn bearer_challenge(server: &MockServer) -> ResponseTemplate {
    ResponseTemplate::new(401).insert_header(
        "www-authenticate",
        format!(
            r#"Bearer realm="{}/token",service="registry.example.com""#,
            server.uri()
        )
        .as_str(),
    )
}

#[tokio::test]
async fn an_open_registry_answers_head_with_the_digest() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .expect(1)
        .mount(&server)
        .await;

    let resolved = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect("resolves");

    assert_eq!(
        resolved,
        Some(ResolvedImage {
            tag: "latest".to_string(),
            digest: DIGEST_A.to_string(),
        })
    );
}

#[tokio::test]
async fn the_manifest_request_prefers_an_index() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .and(|request: &wiremock::Request| {
            request
                .headers
                .get("accept")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|accept| {
                    accept.starts_with("application/vnd.oci.image.index.v1+json")
                        && accept.contains("application/vnd.docker.distribution.manifest.v2+json")
                })
        })
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .mount(&server)
        .await;

    assert!(
        resolve(&server, &RegistryAccess::default(), &follow("latest"))
            .await
            .expect("the Accept header lists the index and manifest types")
            .is_some()
    );
}

#[tokio::test]
async fn a_missing_digest_header_falls_back_to_hashing_the_manifest() {
    let server = MockServer::start().await;
    let manifest = MANIFEST.as_bytes();
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", "garbage"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(manifest.to_vec(), OCI_MANIFEST))
        .expect(1)
        .mount(&server)
        .await;

    let resolved = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect("resolves")
        .expect("a tag");

    assert_eq!(
        resolved.digest,
        format!("sha256:{}", hex::encode(Sha256::digest(manifest)))
    );
}

#[tokio::test]
async fn an_anonymous_bearer_challenge_is_answered_with_a_pull_token() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .and(bearer_token("anon-token"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(bearer_challenge(&server))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .and(query_param("service", "registry.example.com"))
        .and(query_param("scope", "repository:org/app:pull"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"token": "anon-token"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let resolved = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect("resolves");

    assert_eq!(
        resolved.map(|image| image.digest),
        Some(DIGEST_A.to_string())
    );
}

#[tokio::test]
async fn credentials_go_to_the_token_endpoint_and_the_token_to_the_registry() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .and(bearer_token("robot-token"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(bearer_challenge(&server))
        .mount(&server)
        .await;
    // `access_token` is the OAuth2 spelling some registries use.
    Mock::given(method("GET"))
        .and(path("/token"))
        .and(basic_auth("robot", "s3cret-pass"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"access_token": "robot-token"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let resolved = resolve(&server, &with_credentials(), &follow("latest"))
        .await
        .expect("resolves");

    assert_eq!(
        resolved.map(|image| image.digest),
        Some(DIGEST_A.to_string())
    );
}

#[tokio::test]
async fn a_token_service_on_another_host_is_asked_with_the_credentials() {
    // A self-managed GitLab serves its registry and its token service on two
    // hosts, and so does Docker Hub.
    let registry = MockServer::start().await;
    let token_service = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .and(bearer_token("robot-token"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .expect(1)
        .mount(&registry)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(
            ResponseTemplate::new(401).insert_header(
                "www-authenticate",
                format!(
                    r#"Bearer realm="{}/jwt/auth",service="container_registry""#,
                    token_service.uri()
                )
                .as_str(),
            ),
        )
        .mount(&registry)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwt/auth"))
        .and(query_param("service", "container_registry"))
        .and(query_param("scope", "repository:org/app:pull"))
        .and(basic_auth("robot", "s3cret-pass"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"token": "robot-token"})),
        )
        .expect(1)
        .mount(&token_service)
        .await;

    let resolved = resolve(&registry, &with_credentials(), &follow("latest"))
        .await
        .expect("resolves");

    assert_eq!(
        resolved.map(|image| image.digest),
        Some(DIGEST_A.to_string())
    );
}

#[tokio::test]
async fn a_token_service_that_refuses_the_credentials_does_not_leak_them() {
    let registry = MockServer::start().await;
    let token_service = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(
            ResponseTemplate::new(401).insert_header(
                "www-authenticate",
                format!(
                    r#"Bearer realm="{}/token",service="x""#,
                    token_service.uri()
                )
                .as_str(),
            ),
        )
        .mount(&registry)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&token_service)
        .await;

    let error = resolve(&registry, &with_credentials(), &follow("latest"))
        .await
        .expect_err("the token service refused");

    assert!(
        matches!(error, RegistryError::Unauthorized { .. }),
        "{error:?}"
    );
    assert!(!error.to_string().contains("s3cret-pass"));
}

#[tokio::test]
async fn a_refusal_names_docker_hub_the_way_its_credentials_are_configured() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("www-authenticate", r#"Basic realm="Registry""#),
        )
        .mount(&server)
        .await;
    let hub = ImageRepository::parse("org/app").expect("valid image");
    assert_ne!(hub.api_host(), hub.registry_host);

    let error = HttpImageRegistry::for_test_server(&server.uri())
        .resolve(&hub, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect_err("no credentials to send");

    assert_eq!(
        error,
        RegistryError::Unauthorized {
            host: "docker.io".to_string(),
            repository: "org/app".to_string(),
        }
    );
}

#[tokio::test]
async fn a_basic_challenge_gets_the_credentials_once() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .and(basic_auth("robot", "s3cret-pass"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_B))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("www-authenticate", r#"Basic realm="Registry""#),
        )
        .mount(&server)
        .await;

    let resolved = resolve(&server, &with_credentials(), &follow("latest"))
        .await
        .expect("resolves");

    assert_eq!(
        resolved.map(|image| image.digest),
        Some(DIGEST_B.to_string())
    );
}

#[tokio::test]
async fn a_basic_challenge_without_credentials_is_unauthorized() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("www-authenticate", r#"Basic realm="Registry""#),
        )
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect_err("no credentials to send");

    assert_eq!(
        error,
        RegistryError::Unauthorized {
            host: "registry.example.com".to_string(),
            repository: "org/app".to_string(),
        }
    );
}

#[tokio::test]
async fn a_token_the_registry_still_refuses_is_unauthorized_not_a_loop() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(bearer_challenge(&server))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"token": "t"})))
        .expect(1)
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect_err("the token does not help");

    assert!(
        matches!(error, RegistryError::Unauthorized { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_missing_tag_names_the_tag() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &follow("v9"))
        .await
        .expect_err("no such tag");

    assert_eq!(
        error,
        RegistryError::NotFound {
            host: "registry.example.com".to_string(),
            repository: "org/app".to_string(),
            reference: "v9".to_string(),
        }
    );
}

#[tokio::test]
async fn a_rate_limit_carries_the_wait_the_registry_asked_for() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect_err("rate limited");

    assert_eq!(error.rate_limited_for(), Some(Some(120)));
}

#[tokio::test]
async fn a_redirect_is_reported_not_followed() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(ResponseTemplate::new(307).insert_header(
            "location",
            format!("{}/v2/org/app/manifests/latest", elsewhere.uri()).as_str(),
        ))
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .expect(0)
        .mount(&elsewhere)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect_err("redirects leave the checked host");

    assert!(
        matches!(error, RegistryError::UnexpectedStatus { status: 307, .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_list_policy_pages_through_tags_and_resolves_the_selected_one() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .and(query_param("last", "1.2.0"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"name": "org/app", "tags": ["1.10.0", "2.0.0"]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .and(query_param("n", "1000"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    r#"</v2/org/app/tags/list?last=1.2.0&n=2>; rel="next""#,
                )
                .set_body_json(
                    serde_json::json!({"name": "org/app", "tags": ["latest", "1.2.0", "../etc"]}),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/1.10.0"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_B))
        .expect(1)
        .mount(&server)
        .await;

    let resolved = resolve(&server, &RegistryAccess::default(), &semver("^1"))
        .await
        .expect("resolves");

    assert_eq!(
        resolved,
        Some(ResolvedImage {
            tag: "1.10.0".to_string(),
            digest: DIGEST_B.to_string(),
        })
    );
}

#[tokio::test]
async fn no_qualifying_tag_is_not_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"name": "org/app", "tags": null})),
        )
        .mount(&server)
        .await;

    let resolved = resolve(&server, &RegistryAccess::default(), &semver("*"))
        .await
        .expect("an empty repository reads fine");

    assert_eq!(resolved, None);
}

#[tokio::test]
async fn a_next_link_to_another_host_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    r#"<https://elsewhere.example/v2/org/app/tags/list?last=a>; rel="next""#,
                )
                .set_body_json(serde_json::json!({"tags": ["1.0.0"]})),
        )
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &semver("*"))
        .await
        .expect_err("pagination must stay on the registry");

    assert!(
        matches!(error, RegistryError::InvalidResponse { .. }),
        "{error:?}"
    );
}

/// `host:port` of a mock server, as it appears in a scheme-relative reference.
fn authority(server: &MockServer) -> String {
    server.address().to_string()
}

#[tokio::test]
async fn a_next_link_whose_path_names_another_host_is_refused() {
    // `<registry>//other-host/...` has the registry's origin, and its path
    // alone (`//other-host/...`) resolves to the other host when it is
    // joined again.
    let registry = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(
                        r#"<{}//{}/probe?x=1>; rel="next""#,
                        registry.uri(),
                        authority(&elsewhere)
                    )
                    .as_str(),
                )
                .set_body_json(serde_json::json!({"tags": ["1.0.0"]})),
        )
        .expect(1)
        .mount(&registry)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"tags": []})))
        .expect(0)
        .mount(&elsewhere)
        .await;

    let error = resolve(&registry, &with_credentials(), &semver("*"))
        .await
        .expect_err("pagination must stay on the registry");

    assert!(
        matches!(error, RegistryError::InvalidResponse { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_request_is_held_to_the_registry_where_it_leaves() {
    // Whatever produced the path, `send` is the last check before a request
    // carries this session's authorization somewhere.
    let registry = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&elsewhere)
        .await;
    let origin = Origin::Fixed(Url::parse(&registry.uri()).expect("mock registry URL"));
    let repository = repository();
    let access = with_credentials();
    let tokens = TokenCache::default();
    let mut session = Session::open(&origin, &tokens, &repository, &access)
        .await
        .expect("session");

    for path in [
        format!("//{}/probe", authority(&elsewhere)),
        format!("http://{}/probe", authority(&elsewhere)),
    ] {
        let error = session
            .send(Method::GET, &path, "application/json", "probe", "tags")
            .await
            .expect_err("the request must not leave the registry");
        assert!(
            matches!(error, RegistryError::InvalidResponse { .. }),
            "{path}: {error:?}"
        );
    }
}

#[tokio::test]
async fn a_registry_that_serves_small_pages_is_read_past_thirty_of_them() {
    // Some registries cap a page at 100 tags whatever is asked for.
    const PAGES: u32 = 45;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(move |request: &wiremock::Request| {
            let page = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "page")
                .and_then(|(_, value)| value.parse::<u32>().ok())
                .unwrap_or(0);
            let tags: Vec<String> = (0..100).map(|n| format!("1.{page}.{n}")).collect();
            let response =
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "tags": tags }));
            if page + 1 < PAGES {
                response.insert_header(
                    "link",
                    format!(r#"</v2/org/app/tags/list?page={}>; rel="next""#, page + 1).as_str(),
                )
            } else {
                response
            }
        })
        .expect(u64::from(PAGES))
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/1.44.99"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .mount(&server)
        .await;

    let resolved = resolve(&server, &RegistryAccess::default(), &semver("*"))
        .await
        .expect("4,500 tags in pages of 100 are within the limit");

    assert_eq!(resolved.map(|image| image.tag), Some("1.44.99".to_string()));
}

#[tokio::test]
async fn more_tags_than_the_limit_is_said_as_such() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(move |request: &wiremock::Request| {
            let page = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "page")
                .and_then(|(_, value)| value.parse::<u32>().ok())
                .unwrap_or(0);
            let tags: Vec<String> = (0..1000).map(|n| format!("1.{page}.{n}")).collect();
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(r#"</v2/org/app/tags/list?page={}>; rel="next""#, page + 1).as_str(),
                )
                .set_body_json(serde_json::json!({ "tags": tags }))
        })
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &semver("*"))
        .await
        .expect_err("bounded");

    assert_eq!(
        error,
        RegistryError::TooManyTags {
            host: "registry.example.com".to_string(),
            repository: "org/app".to_string(),
            limit: MAX_TAGS,
        }
    );
}

#[tokio::test]
async fn endless_pagination_stops_at_the_page_limit() {
    let server = MockServer::start().await;
    // Every page names a different "next", so only the page cap ends it.
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(move |request: &wiremock::Request| {
            let page = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "page")
                .and_then(|(_, value)| value.parse::<u32>().ok())
                .unwrap_or(0);
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(r#"</v2/org/app/tags/list?page={}>; rel="next""#, page + 1).as_str(),
                )
                .set_body_json(serde_json::json!({"tags": [format!("1.0.{page}")]}))
        })
        .expect(MAX_TAG_PAGES as u64)
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &semver("*"))
        .await
        .expect_err("bounded");

    // Thirty tags are nowhere near the tag limit, so the message must not
    // claim the repository has too many.
    match error {
        RegistryError::InvalidResponse { reason, .. } => {
            assert!(reason.contains("did not end within"), "{reason}")
        }
        other => panic!("expected the page limit, got {other:?}"),
    }
}

#[tokio::test]
async fn an_oversized_tag_page_is_refused_from_its_declared_length() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b' '; MAX_TAG_PAGE_BYTES + 1]))
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &semver("*"))
        .await
        .expect_err("capped");

    assert!(
        matches!(error, RegistryError::ResponseTooLarge { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_token_that_could_shape_a_header_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .respond_with(bearer_challenge(&server))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"token": "abc\r\nX-Injected: 1"})),
        )
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &follow("latest"))
        .await
        .expect_err("not a bearer token");

    assert!(
        matches!(error, RegistryError::InvalidResponse { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn an_unreachable_registry_is_a_transport_error_without_the_url() {
    // A port that was just released: nothing accepts on it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
    let uri = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("local address").port()
    );
    drop(listener);

    let error = HttpImageRegistry::for_test_server(&uri)
        .resolve(&repository(), &RegistryAccess::default(), &follow("latest"))
        .await
        .expect_err("nothing is listening");

    assert!(
        matches!(error, RegistryError::Transport { .. }),
        "{error:?}"
    );
    assert!(!error.to_string().contains("127.0.0.1"), "{error}");
}

/// Production mode: the host is resolved and checked before anything is
/// sent. A registry on a loopback or link-local address is the SSRF this
/// guard exists to stop.
#[tokio::test]
async fn production_refuses_internal_registry_hosts() {
    for image in [
        "localhost/app",
        "127.0.0.1:5000/app",
        "169.254.169.254/app",
        "10.0.0.5/app",
    ] {
        let repository = ImageRepository::parse(image).expect("parses");
        let error = HttpImageRegistry::new()
            .resolve(&repository, &RegistryAccess::default(), &follow("latest"))
            .await
            .expect_err("internal address");
        assert!(
            matches!(error, RegistryError::HostNotAllowed { .. }),
            "{image}: {error:?}"
        );
    }
}

#[tokio::test]
async fn an_invalid_ca_certificate_is_reported_before_any_request() {
    let server = MockServer::start().await;
    let access = RegistryAccess {
        ca_certificate_pem: Some("not a certificate".to_string()),
        ..Default::default()
    };

    let error = resolve(&server, &access, &follow("latest"))
        .await
        .expect_err("bad PEM");

    assert!(
        matches!(error, RegistryError::HostNotAllowed { .. }),
        "{error:?}"
    );
}

/// A proxy looks hosts up itself, so what it connects to was never checked.
/// The environment belongs to the whole process: another one runs a test
/// above, which talks to the registry and to its token service, with a proxy
/// that does not exist.
#[test]
fn a_proxy_of_the_environment_is_not_used() {
    let mut other = std::process::Command::new(std::env::current_exe().expect("test binary"));
    other.args([
        "--exact",
        "registry::http::tests::an_anonymous_bearer_challenge_is_answered_with_a_pull_token",
    ]);
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        other.env(name, "http://127.0.0.1:1");
    }
    for name in ["NO_PROXY", "no_proxy", "REQUEST_METHOD"] {
        other.env_remove(name);
    }
    let output = other.output().expect("run the test binary");
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
}

/// The manifest `GET` that follows a `HEAD` without a digest, answered with
/// `answer`.
async fn hashing(answer: ResponseTemplate) -> Result<Option<ResolvedImage>, RegistryError> {
    let server = MockServer::start().await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/manifests/latest"))
        .respond_with(answer)
        .mount(&server)
        .await;
    resolve(&server, &RegistryAccess::default(), &follow("latest")).await
}

/// A `200` is not yet an image. A proxy's login page, an empty body or JSON
/// that is no manifest all have a hash, and that hash would be recorded and
/// deployed as an image nobody published.
#[tokio::test]
async fn only_a_manifest_is_hashed_into_a_digest() {
    let not_a_manifest = [
        (
            "an empty body",
            ResponseTemplate::new(200).set_body_raw(Vec::new(), OCI_MANIFEST),
        ),
        (
            "an HTML page",
            ResponseTemplate::new(200)
                .set_body_raw(b"<html>Sign in</html>".to_vec(), "text/html; charset=utf-8"),
        ),
        (
            "an HTML page that claims to be a manifest",
            ResponseTemplate::new(200).set_body_raw(b"<html>Sign in</html>".to_vec(), OCI_MANIFEST),
        ),
        (
            "a manifest served as something else",
            ResponseTemplate::new(200)
                .set_body_raw(MANIFEST.as_bytes().to_vec(), "application/json"),
        ),
        (
            "JSON that is not a manifest",
            ResponseTemplate::new(200)
                .set_body_raw(br#"{"errors":[{"code":"UNKNOWN"}]}"#.to_vec(), OCI_MANIFEST),
        ),
        (
            "a manifest with no media type",
            ResponseTemplate::new(200).set_body_bytes(MANIFEST.as_bytes().to_vec()),
        ),
    ];
    for (what, answer) in not_a_manifest {
        match hashing(answer).await {
            Err(RegistryError::InvalidResponse { reason, .. }) => {
                assert!(reason.contains("not an image manifest"), "{what}: {reason}")
            }
            other => panic!("{what} must not resolve to a digest, got {other:?}"),
        }
    }

    let expected = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(MANIFEST.as_bytes()))
    );
    let resolved = hashing(
        ResponseTemplate::new(200)
            .insert_header("docker-content-digest", expected.as_str())
            .set_body_raw(
                MANIFEST.as_bytes().to_vec(),
                "Application/Vnd.OCI.Image.Manifest.v1+json; charset=utf-8",
            ),
    )
    .await
    .expect("a manifest resolves")
    .expect("a tag");
    assert_eq!(resolved.digest, expected);
}

/// The registry states one digest for the manifest and sends another body:
/// neither is recorded.
#[tokio::test]
async fn a_manifest_that_is_not_the_one_its_digest_header_names_is_refused() {
    let error = hashing(
        ResponseTemplate::new(200)
            .insert_header("docker-content-digest", DIGEST_A)
            .set_body_raw(MANIFEST.as_bytes().to_vec(), OCI_MANIFEST),
    )
    .await
    .expect_err("the body is not the manifest the header names");
    match error {
        RegistryError::InvalidResponse { reason, .. } => {
            assert!(reason.contains("does not have the digest"), "{reason}")
        }
        other => panic!("expected an invalid response, got {other:?}"),
    }
}

/// A registry that says "there is more" and names the page it just served
/// has not given the whole list. Selecting from what was read could pick an
/// older version than the newest, and deploy a downgrade.
#[tokio::test]
async fn a_next_link_to_the_page_it_came_with_fails_the_scan() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", r#"</v2/org/app/tags/list?n=1000>; rel="next""#)
                .set_body_json(serde_json::json!({"tags": ["1.0.0", "1.1.0"]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    // Would be asked for if the partial list were used.
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/1.1.0"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .expect(0)
        .mount(&server)
        .await;

    let error = resolve(&server, &RegistryAccess::default(), &semver("^1"))
        .await
        .expect_err("a list that cannot be read to its end selects nothing");
    match error {
        RegistryError::InvalidResponse { reason, .. } => {
            assert!(reason.contains("names the page it came with"), "{reason}")
        }
        other => panic!("expected an invalid response, got {other:?}"),
    }
}

/// RFC 8288 lets `rel` hold several relation types and puts optional spaces
/// around the `=`. A next link written either way is still the next page:
/// read as the end of the list, the highest version of the first page would
/// be deployed although a higher one is on the second.
#[tokio::test]
async fn a_next_link_among_other_relations_is_followed() {
    for link in [
        r#"</v2/org/app/tags/list?last=1.2.0&n=2>; rel="next last""#,
        r#"</v2/org/app/tags/list?last=1.2.0&n=2>; rel="last next""#,
        r#"</v2/org/app/tags/list?last=1.2.0&n=2>; type="application/json"; rel = next"#,
        r#"</v2/org/app/tags/list?last=1.2.0&n=2>; REL="Next""#,
        // A comma or a semicolon inside a quoted parameter separates nothing.
        r#"</v2/org/app/tags/list?last=1.2.0&n=2>; title="next, page"; rel="next""#,
        r#"</v2/org/app/tags/list?last=0&n=2>; title="a; b, c"; rel="prev", </v2/org/app/tags/list?last=1.2.0&n=2>; title="say \"next\", then"; rel="next""#,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/org/app/tags/list"))
            .and(query_param("last", "1.2.0"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"tags": ["2.0.0"]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/org/app/tags/list"))
            .and(query_param("n", "1000"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", link)
                    .set_body_json(serde_json::json!({"tags": ["1.2.0"]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .and(path("/v2/org/app/manifests/2.0.0"))
            .respond_with(
                ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_B),
            )
            .mount(&server)
            .await;

        let resolved = resolve(&server, &RegistryAccess::default(), &semver("*"))
            .await
            .unwrap_or_else(|error| panic!("{link}: {error}"))
            .expect("a tag");
        assert_eq!(resolved.tag, "2.0.0", "{link}");
    }
}

/// A relation that only contains the word is not the next page, and neither
/// is a link whose quoted title happens to read like one.
#[tokio::test]
async fn a_link_that_is_not_the_next_page_ends_the_list() {
    for link in [
        r#"</v2/org/app/tags/list?last=0&n=2>; rel="prev", </v2/other>; rel="next-archive"; title="rel=next""#,
        r#"</v2/other>; rel="prev"; title="more; rel=next""#,
        r#"</v2/other>; rel="prev"; title="more, </v2/other>; rel=next""#,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/org/app/tags/list"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", link)
                    .set_body_json(serde_json::json!({"tags": ["1.2.0"]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .and(path("/v2/org/app/manifests/1.2.0"))
            .respond_with(
                ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_B),
            )
            .mount(&server)
            .await;

        let resolved = resolve(&server, &RegistryAccess::default(), &semver("*"))
            .await
            .unwrap_or_else(|error| panic!("{link}: {error}"))
            .expect("a tag");
        assert_eq!(resolved.tag, "1.2.0", "{link}");
    }
}

/// A next link may be relative to the page that carries it.
#[tokio::test]
async fn a_relative_next_link_is_resolved_against_its_page() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .and(query_param("last", "1.2.0"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"tags": ["1.10.0"]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/org/app/tags/list"))
        .and(query_param("n", "1000"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", r#"<list?last=1.2.0&n=2>; rel="next""#)
                .set_body_json(serde_json::json!({"tags": ["1.2.0"]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/v2/org/app/manifests/1.10.0"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_B))
        .mount(&server)
        .await;

    let resolved = resolve(&server, &RegistryAccess::default(), &semver("^1"))
        .await
        .expect("the second page is found")
        .expect("a tag");
    assert_eq!(resolved.tag, "1.10.0");
}

/// Two scans of a repository exchange one token; one the registry stopped
/// accepting is replaced within the same scan.
#[tokio::test]
async fn a_token_is_reused_until_the_registry_refuses_it() {
    let server = MockServer::start().await;
    let accepted = Mock::given(method("HEAD"))
        .and(bearer_token("first"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .mount_as_scoped(&server)
        .await;
    let first_token = Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"token": "first", "expires_in": 300})),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(bearer_token("second"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_B))
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .respond_with(bearer_challenge(&server))
        .mount(&server)
        .await;

    let registry = HttpImageRegistry::for_test_server(&server.uri());
    let digest = || async {
        registry
            .resolve(&repository(), &with_credentials(), &follow("latest"))
            .await
            .expect("resolves")
            .expect("a tag")
            .digest
    };
    assert_eq!(digest().await, DIGEST_A);
    assert_eq!(digest().await, DIGEST_A);

    // The first token is revoked.
    drop(accepted);
    drop(first_token);
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"token": "second", "expires_in": 300})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(digest().await, DIGEST_B);
    assert_eq!(digest().await, DIGEST_B);
}

/// A registry may answer a token it no longer accepts with 403 as well. The
/// scan that reused it asks for another one, as it would have without the
/// cache, instead of failing.
#[tokio::test]
async fn a_reused_token_that_is_forbidden_is_replaced_in_the_same_scan() {
    let server = MockServer::start().await;
    let accepted = Mock::given(method("HEAD"))
        .and(bearer_token("token"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_A))
        .up_to_n_times(1)
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"token": "token", "expires_in": 300})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let registry = HttpImageRegistry::for_test_server(&server.uri());
    let digest = || async {
        registry
            .resolve(&repository(), &with_credentials(), &follow("latest"))
            .await
            .expect("resolves")
            .expect("a tag")
            .digest
    };
    Mock::given(method("HEAD"))
        .and(bearer_token("token"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .with_priority(6)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(bearer_token("token"))
        .respond_with(ResponseTemplate::new(200).insert_header("docker-content-digest", DIGEST_B))
        .with_priority(7)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .respond_with(bearer_challenge(&server))
        .with_priority(8)
        .mount(&server)
        .await;

    assert_eq!(digest().await, DIGEST_A);
    drop(accepted);
    assert_eq!(digest().await, DIGEST_B);
}

#[test]
fn retry_after_is_seconds_or_a_date() {
    let wait = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, value.parse().unwrap());
        retry_after_seconds(&headers)
    };
    assert_eq!(wait("120"), Some(120));

    let in_ten_minutes = chrono::Utc::now() + chrono::Duration::minutes(10);
    let seconds = wait(
        &in_ten_minutes
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string(),
    )
    .expect("a date");
    assert!((590..=600).contains(&seconds), "{seconds}");

    assert_eq!(wait("Wed, 21 Oct 2015 07:28:00 GMT"), None, "in the past");
    assert_eq!(wait("soon"), None);
}

/// A token issued before access was granted does not outlive the refusal:
/// the next scan asks for another one.
#[tokio::test]
async fn a_token_the_registry_forbids_is_not_kept() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"token": "early", "expires_in": 300})),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(bearer_token("early"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .respond_with(bearer_challenge(&server))
        .mount(&server)
        .await;

    let registry = HttpImageRegistry::for_test_server(&server.uri());
    for _ in 0..2 {
        let error = registry
            .resolve(&repository(), &with_credentials(), &follow("latest"))
            .await
            .expect_err("forbidden");
        assert!(
            matches!(error, RegistryError::Unauthorized { .. }),
            "{error:?}"
        );
    }
}
