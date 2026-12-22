// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the callers of a repository webhook's create, find and delete rely
//! on, for every provider: a creation is sent once and says whether it may
//! have happened, and no error quotes a reply that can carry a secret.

use super::bitbucket_provider::BitbucketProvider;
use super::git_provider::{
    AuthMethod, GitProviderError, GitProviderService, WebhookConfig, WebhookDeletion,
};
use super::gitea_provider::GiteaProvider;
use super::github_provider::GitHubProvider;
use super::gitlab_webhook::{GitLabWebhookClient, WebhookAuthMethod};
use futures::future::join_all;
use mockito::{Matcher, Server};

const SECRET: &str = "synthetic-webhook-secret";
const TOKEN: &str = "synthetic-access-token";

struct Case {
    name: &'static str,
    hooks_path: &'static str,
    service: Box<dyn GitProviderService>,
}

fn cases(url: &str) -> Vec<Case> {
    let token = || AuthMethod::PersonalAccessToken {
        token: TOKEN.to_string(),
    };
    vec![
        Case {
            name: "github",
            hooks_path: "/repos/example/app/hooks",
            service: Box::new(GitHubProvider::new(Some(url.to_string()), token())),
        },
        Case {
            name: "gitea",
            hooks_path: "/api/v1/repos/example/app/hooks",
            service: Box::new(GiteaProvider::new(url.to_string(), token())),
        },
        Case {
            name: "bitbucket",
            hooks_path: "/repositories/example/app/hooks",
            service: Box::new(BitbucketProvider::with_api_base(token(), url.to_string())),
        },
    ]
}

fn gitlab(url: &str) -> GitLabWebhookClient {
    GitLabWebhookClient::new(url.to_string(), TOKEN.to_string(), WebhookAuthMethod::Pat)
}

const GITLAB_HOOKS: &str = "/api/v4/projects/example%2Fapp/hooks";

fn config() -> WebhookConfig {
    WebhookConfig {
        url: format!("https://temps.example.test/events/{SECRET}"),
        secret: Some(SECRET.to_string()),
        events: vec!["push".to_string()],
    }
}

/// A reply that echoes the request back.
const ECHO: &str = r#"{"message":"rejected https://temps.example.test/events/synthetic-webhook-secret for synthetic-access-token"}"#;

fn assert_no_secret(name: &str, error: &str) {
    assert!(!error.contains(SECRET), "{name}: {error}");
    assert!(!error.contains(TOKEN), "{name}: {error}");
}

#[tokio::test]
async fn a_creation_is_sent_once_and_says_whether_it_may_have_happened() {
    for (status, may_exist) in [(422, false), (404, false), (500, true), (503, true)] {
        let mut server = Server::new_async().await;
        for case in cases(&server.url()) {
            let name = format!("{} {status}", case.name);
            let creation = server
                .mock("POST", case.hooks_path)
                .with_status(status)
                .with_body(ECHO)
                .expect(1)
                .create_async()
                .await;

            let error = case
                .service
                .create_webhook(TOKEN, "example", "app", config())
                .await
                .expect_err("the provider did not accept it");

            assert_eq!(error.webhook_may_exist(), may_exist, "{name}: {error:?}");
            assert_no_secret(&name, &error.to_string());
            creation.assert_async().await;
        }

        let creation = server
            .mock("POST", GITLAB_HOOKS)
            .with_status(status)
            .with_body(ECHO)
            .expect(1)
            .create_async()
            .await;
        let error = gitlab(&server.url())
            .install_webhook("example", "app", &config().url, SECRET)
            .await
            .expect_err("GitLab did not accept it");
        assert_eq!(error.webhook_may_exist(), may_exist, "gitlab {status}");
        assert_no_secret("gitlab", &error.without_reply());
        creation.assert_async().await;
    }
}

/// An answer that cannot be read leaves the outcome open.
#[tokio::test]
async fn an_unreadable_answer_may_have_created_the_webhook() {
    let mut server = Server::new_async().await;
    for case in cases(&server.url()) {
        server
            .mock("POST", case.hooks_path)
            .with_status(201)
            .with_body("not json")
            .create_async()
            .await;
        let error = case
            .service
            .create_webhook(TOKEN, "example", "app", config())
            .await
            .expect_err("no ID was received");
        assert!(error.webhook_may_exist(), "{}: {error:?}", case.name);
    }
    server
        .mock("POST", GITLAB_HOOKS)
        .with_status(201)
        .with_body("not json")
        .create_async()
        .await;
    let error = gitlab(&server.url())
        .install_webhook("example", "app", &config().url, SECRET)
        .await
        .expect_err("no ID was received");
    assert!(error.webhook_may_exist(), "gitlab: {error:?}");
}

/// A connection that ends before any answer leaves the outcome open too.
#[tokio::test]
async fn a_creation_nobody_answers_may_have_created_the_webhook() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(AtomicUsize::new(0));
    let received = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            if matches!(connection.read(&mut [0; 4096]).await, Ok(read) if read > 0) {
                received.fetch_add(1, Ordering::SeqCst);
            }
        }
    });

    for (sent_before, case) in cases(&url).into_iter().enumerate() {
        let error = case
            .service
            .create_webhook(TOKEN, "example", "app", config())
            .await
            .expect_err("nobody answered");
        assert!(error.webhook_may_exist(), "{}: {error:?}", case.name);
        assert_no_secret(case.name, &error.to_string());
        assert_eq!(
            requests.load(Ordering::SeqCst),
            sent_before + 1,
            "{} sends it once",
            case.name
        );
    }
    let error = gitlab(&url)
        .install_webhook("example", "app", &config().url, SECRET)
        .await
        .expect_err("nobody answered");
    assert!(error.webhook_may_exist(), "gitlab: {error:?}");
    assert_no_secret("gitlab", &error.without_reply());
    assert_eq!(requests.load(Ordering::SeqCst), 4, "gitlab sends it once");
}

#[tokio::test]
async fn a_webhook_is_found_by_its_url_on_any_page_and_no_other_is() {
    let marker = "registration=0123";
    let page = |hooks: &[(i64, &str)], name: &str, number: &str| {
        let hooks: Vec<_> = hooks
            .iter()
            .map(|(id, registration)| {
                let url = format!("https://temps.example.test/events?registration={registration}");
                match name {
                    "bitbucket" => serde_json::json!({ "uuid": id.to_string(), "url": url }),
                    "gitlab" => serde_json::json!({ "id": id, "url": url }),
                    _ => serde_json::json!({ "id": id, "config": { "url": url } }),
                }
            })
            .collect();
        match name {
            // Names the page after it, and is asked for none after the last.
            "bitbucket" if number == "1" => {
                serde_json::json!({ "values": hooks, "next": "https://example.test?page=2" })
                    .to_string()
            }
            "bitbucket" => serde_json::json!({ "values": hooks }).to_string(),
            _ => serde_json::Value::Array(hooks).to_string(),
        }
    };
    let mut server = Server::new_async().await;
    for (path, name) in [
        ("/repos/example/app/hooks", "github"),
        ("/api/v1/repos/example/app/hooks", "gitea"),
        ("/repositories/example/app/hooks", "bitbucket"),
        (GITLAB_HOOKS, "gitlab"),
    ] {
        for (number, hooks) in [
            ("1", &[(1, "9999"), (2, "0122")][..]),
            ("2", &[(3, "0123")][..]),
            ("3", &[][..]),
        ] {
            if (name, number) == ("bitbucket", "3") {
                continue;
            }
            server
                .mock("GET", path)
                .match_query(Matcher::UrlEncoded("page".into(), number.into()))
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(page(hooks, name, number))
                .create_async()
                .await;
        }
    }

    for case in cases(&server.url()) {
        let found = case
            .service
            .find_webhooks(TOKEN, "example", "app", marker)
            .await
            .unwrap();
        assert_eq!(found, ["3"], "{}", case.name);
    }
    let found = gitlab(&server.url())
        .find_webhooks("example", "app", marker)
        .await
        .unwrap();
    assert_eq!(found, [3]);
}

/// A list that cannot be read must not read as "no such webhook".
#[tokio::test]
async fn a_failed_lookup_is_an_error_that_quotes_no_reply() {
    for status in [403, 404, 503] {
        let mut server = Server::new_async().await;
        for path in [
            "/repos/example/app/hooks",
            "/api/v1/repos/example/app/hooks",
            "/repositories/example/app/hooks",
            GITLAB_HOOKS,
        ] {
            server
                .mock("GET", path)
                .match_query(Matcher::Any)
                .with_status(status)
                .with_body(ECHO)
                .create_async()
                .await;
        }
        // Together: a 503 is retried for a few seconds.
        join_all(cases(&server.url()).into_iter().map(|case| async move {
            let error = case
                .service
                .find_webhooks(TOKEN, "example", "app", "marker")
                .await
                .expect_err("the list could not be read");
            assert_no_secret(case.name, &error.to_string());
        }))
        .await;
        let error = gitlab(&server.url())
            .find_webhooks("example", "app", "marker")
            .await
            .expect_err("the list could not be read");
        assert_no_secret("gitlab", &error.without_reply());
    }
}

#[tokio::test]
async fn a_deletion_says_what_was_not_found_and_a_refusal_quotes_no_reply() {
    let mut server = Server::new_async().await;
    for (id, status) in [
        ("6", 204),
        ("7", 404),
        ("8", 400),
        ("9", 403),
        ("10", 429),
        ("11", 503),
    ] {
        for path in [
            "/repos/example/app/hooks",
            "/api/v1/repos/example/app/hooks",
            "/repositories/example/app/hooks",
            GITLAB_HOOKS,
        ] {
            server
                .mock("DELETE", format!("{path}/{id}").as_str())
                .with_status(status)
                .with_body(ECHO)
                .create_async()
                .await;
        }
    }
    for case in cases(&server.url()) {
        for (id, expected) in [
            ("6", WebhookDeletion::Deleted),
            ("7", WebhookDeletion::NotFound),
        ] {
            let deletion = case
                .service
                .delete_webhook(TOKEN, "example", "app", id)
                .await
                .unwrap_or_else(|error| panic!("{}: {error}", case.name));
            assert_eq!(deletion, expected, "{}", case.name);
        }
    }
    // Together: 429 and 503 are retried for a few seconds.
    let services = cases(&server.url());
    join_all(services.iter().flat_map(|case| {
        ["8", "9", "10", "11"].map(|id| async move {
            let error: GitProviderError = case
                .service
                .delete_webhook(TOKEN, "example", "app", id)
                .await
                .expect_err("the provider refused");
            assert_no_secret(case.name, &error.to_string());
        })
    }))
    .await;
    let client = gitlab(&server.url());
    for (id, expected) in [
        (6, WebhookDeletion::Deleted),
        (7, WebhookDeletion::NotFound),
    ] {
        let deletion = client.delete_webhook("example", "app", id).await.unwrap();
        assert_eq!(deletion, expected);
    }
    for id in [8, 9, 10, 11] {
        let error = client
            .delete_webhook("example", "app", id)
            .await
            .expect_err("GitLab refused");
        assert_no_secret("gitlab", &error.without_reply());
    }
}
