// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Redirects of a clone URL that stay on the server it names.
//!
//! The `git` CLI either follows redirects anywhere, which would let a checked
//! clone URL lead to an internal address, or follows none. The second breaks
//! ordinary URLs: GitLab redirects one without `.git`, and Git hosts redirect
//! a repository that was renamed. So the CLI follows none, and the redirects
//! that stay on the same server are resolved here first. (libgit2 makes the
//! same distinction itself.)

use reqwest::header::LOCATION;
use reqwest::Url;
use std::time::Duration;

const MAX_REDIRECTS: usize = 5;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const REFS_PATH: &str = "/info/refs";

/// The URL to clone instead of `url` once redirects within its own server are
/// followed, or `url` itself when there are none, one leads elsewhere, or the
/// server does not answer: `git` then reports the failure.
///
/// `credentials` (HTTP Basic) go only to that same server.
pub(super) async fn resolve_same_server_redirects(
    url: &str,
    credentials: Option<(&str, &str)>,
) -> String {
    let Ok(original) = Url::parse(url) else {
        return url.to_string();
    };
    if !matches!(original.scheme(), "https" | "http") {
        return url.to_string();
    }
    match follow(&original, credentials).await {
        Ok(Some(resolved)) => resolved.to_string(),
        Ok(None) => url.to_string(),
        Err(error) => {
            tracing::debug!(
                host = ?original.host_str(),
                error = %error.without_url(),
                "could not look up the redirects of a clone URL; cloning it as given"
            );
            url.to_string()
        }
    }
}

async fn follow(
    original: &Url,
    credentials: Option<(&str, &str)>,
) -> Result<Option<Url>, reqwest::Error> {
    let client = temps_core::http_client::client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROBE_TIMEOUT)
        .user_agent("git/temps")
        .build()?;
    let mut probe = refs_url(original);
    for hop in 0..=MAX_REDIRECTS {
        let mut request = client.get(probe.clone());
        if let Some((username, token)) = credentials {
            request = request.basic_auth(username, Some(token));
        }
        let response = request.send().await?;
        if !response.status().is_redirection() {
            let resolved = (hop > 0).then(|| repository_url(&probe)).flatten();
            return Ok(resolved);
        }
        let next = response
            .headers()
            .get(LOCATION)
            .and_then(|location| location.to_str().ok())
            .and_then(|location| probe.join(location).ok());
        match next {
            Some(next) if is_same_server(original, &next) => probe = next,
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// What `git` requests first from the repository at `url`.
fn refs_url(url: &Url) -> Url {
    let mut probe = url.clone();
    probe.set_path(&format!("{}{REFS_PATH}", url.path().trim_end_matches('/')));
    probe.set_query(Some("service=git-upload-pack"));
    probe.set_fragment(None);
    probe
}

/// The repository whose refs `probe` lists, or `None` for any other address
/// (a sign-in page).
fn repository_url(probe: &Url) -> Option<Url> {
    let path = probe.path().strip_suffix(REFS_PATH)?;
    let mut repository = probe.clone();
    repository.set_path(path);
    repository.set_query(None);
    repository.set_fragment(None);
    Some(repository)
}

/// Whether `next` is on the server `original` names, and carries no
/// credentials of its own. Another port is another server.
fn is_same_server(original: &Url, next: &Url) -> bool {
    next.scheme() == original.scheme()
        && next.host_str() == original.host_str()
        && next.port_or_known_default() == original.port_or_known_default()
        && (next.username().is_empty() || next.username() == original.username())
        && next
            .password()
            .is_none_or(|password| original.password() == Some(password))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFS_QUERY: &str = "service=git-upload-pack";

    async fn redirect(server: &mut mockito::ServerGuard, from: &str, to: &str) -> mockito::Mock {
        server
            .mock("GET", format!("{from}/info/refs?{REFS_QUERY}").as_str())
            .with_status(301)
            .with_header("location", to)
            .create_async()
            .await
    }

    async fn refs(server: &mut mockito::ServerGuard, path: &str) -> mockito::Mock {
        server
            .mock("GET", format!("{path}/info/refs?{REFS_QUERY}").as_str())
            .with_status(200)
            .create_async()
            .await
    }

    #[tokio::test]
    async fn a_url_without_a_redirect_is_kept_as_given() {
        let mut server = mockito::Server::new_async().await;
        let _refs = refs(&mut server, "/acme/app.git").await;
        for path in ["/acme/app.git", "/acme/missing.git"] {
            let url = format!("{}{path}", server.url());
            assert_eq!(resolve_same_server_redirects(&url, None).await, url);
        }
    }

    #[tokio::test]
    async fn redirects_on_the_same_server_are_followed() {
        let mut server = mockito::Server::new_async().await;
        let absolute = format!("{}/new/app.git/info/refs?{REFS_QUERY}", server.url());
        let _missing_suffix = redirect(
            &mut server,
            "/old/app",
            &format!("/old/app.git/info/refs?{REFS_QUERY}"),
        )
        .await;
        let _renamed = redirect(&mut server, "/old/app.git", &absolute).await;
        let _refs = refs(&mut server, "/new/app.git").await;

        for path in ["/old/app", "/old/app/"] {
            assert_eq!(
                resolve_same_server_redirects(&format!("{}{path}", server.url()), None).await,
                format!("{}/new/app.git", server.url())
            );
        }
    }

    #[tokio::test]
    async fn a_redirect_to_another_server_is_neither_followed_nor_sent_credentials() {
        let mut origin = mockito::Server::new_async().await;
        let mut internal = mockito::Server::new_async().await;
        let forbidden = internal
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        // The same host on another port, and another name for that host.
        for target in [
            internal.url(),
            internal.url().replace("127.0.0.1", "localhost"),
        ] {
            let location = format!("{target}/acme/app.git/info/refs?{REFS_QUERY}");
            let _redirect = redirect(&mut origin, "/acme/app", &location).await;
            let url = format!("{}/acme/app", origin.url());
            assert_eq!(
                resolve_same_server_redirects(&url, Some(("user", "token"))).await,
                url
            );
        }
        forbidden.assert_async().await;
    }

    #[tokio::test]
    async fn credentials_are_sent_to_the_server_itself() {
        let mut server = mockito::Server::new_async().await;
        let refs = server
            .mock("GET", mockito::Matcher::Any)
            .match_header("authorization", "Basic dXNlcjp0b2tlbg==")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let url = format!("{}/acme/app.git", server.url());
        resolve_same_server_redirects(&url, Some(("user", "token"))).await;
        refs.assert_async().await;
    }

    #[tokio::test]
    async fn a_redirect_to_a_sign_in_page_or_a_loop_changes_nothing() {
        let mut server = mockito::Server::new_async().await;
        let _sign_in = redirect(&mut server, "/private/app", "/users/sign_in").await;
        let _page = server
            .mock("GET", "/users/sign_in")
            .with_status(200)
            .create_async()
            .await;
        let _loop = redirect(
            &mut server,
            "/loop/app",
            &format!("/loop/app/info/refs?{REFS_QUERY}"),
        )
        .await;
        for path in ["/private/app", "/loop/app"] {
            let url = format!("{}{path}", server.url());
            assert_eq!(resolve_same_server_redirects(&url, None).await, url);
        }
    }

    #[tokio::test]
    async fn an_address_that_is_not_http_or_does_not_answer_is_kept() {
        for url in [
            "/srv/git/app.git",
            "file:///srv/git/app.git",
            "git://127.0.0.1/app.git",
            "http://127.0.0.1:1/app.git",
        ] {
            assert_eq!(resolve_same_server_redirects(url, None).await, url);
        }
    }

    #[test]
    fn a_downgrade_to_http_or_added_credentials_are_another_server() {
        let original = Url::parse("https://git.example.com/acme/app").expect("valid");
        for next in [
            "http://git.example.com/acme/app.git",
            "https://git.example.com:8443/acme/app.git",
            "https://git.example.org/acme/app.git",
            "https://user:secret@git.example.com/acme/app.git",
        ] {
            let next = Url::parse(next).expect("valid");
            assert!(!is_same_server(&original, &next), "{next}");
        }
        let same = Url::parse("https://git.example.com:443/acme/app.git").expect("valid");
        assert!(is_same_server(&original, &same));
    }
}
