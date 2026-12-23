// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Checks on the clone URL a git provider returns, run before Temps clones it.
//!
//! When Temps clones a connected repository it asks the provider's API for the
//! repository and clones from the `clone_url` in the reply. For github.com or
//! gitlab.com that value is trustworthy; for a self-hosted GitLab, Gitea or
//! GitHub Enterprise it is whatever that server chooses to return. Both clone
//! backends would follow it anywhere: libgit2 and the `git` CLI accept
//! `file://` URLs and bare local paths, and nothing stopped an internal
//! address. A user who connects a provider they control could therefore make
//! the Temps host clone its own files or reach internal services.
//!
//! [`validate_provider_clone_url`] holds a provider-returned URL to the rules
//! every other outbound Git URL already follows:
//!
//! - it must be an absolute `https://` URL. `http://` is accepted only when it
//!   points at the provider's own configured `http://` address (same host and
//!   port), so a plain-HTTP self-hosted provider an operator already set up
//!   keeps working without widening what any other provider may reach;
//! - it must not embed credentials;
//! - its host must not be loopback, private, link-local or a cloud metadata
//!   endpoint, unless the operator has trusted that private network -- the same
//!   policy `validate_external_url` applies to webhooks, importers and monitors;
//! - a hostname is resolved, and refused if any address it resolves to is
//!   blocked, so a DNS record pointing at `127.0.0.1` cannot walk past a check
//!   that only looks at IP literals.
//!
//! The clone backends resolve the host again when they connect, so a record
//! that changes between this check and the clone is not covered here; the
//! check closes the file-path and fixed-internal-address cases, which need no
//! timing at all.

use std::net::IpAddr;

use reqwest::Url;
use temps_core::url_validation::{resolve_and_validate_domain, validate_external_url};

use super::GitProviderManagerError;
use crate::services::git_provider_manager_trait::{
    CloneUrlValidationError, GitProviderManagerError as TraitError,
};

/// Check the parts of a provider-returned clone URL that need no network
/// access, returning the parsed URL or the reason it was refused.
///
/// `provider_base_url` is the provider's configured web address (`None` for
/// the hosted github.com / gitlab.com providers); it is only consulted to
/// decide whether an `http://` clone URL points back at that same server.
pub(super) fn check_clone_url_shape(
    clone_url: &str,
    provider_base_url: Option<&str>,
) -> Result<Url, CloneUrlValidationError> {
    // WHATWG URL parsing normalizes these characters, while Git's HTTP
    // transport may interpret the original authority differently.
    if clone_url
        .chars()
        .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
    {
        return Err(CloneUrlValidationError::AmbiguousSyntax);
    }

    // A bare path (`/srv/repos/x.git`) or an SCP-style address
    // (`git@host:owner/repo`) has no scheme; libgit2 and `git` would read the
    // first as a local repository.
    if !clone_url.contains("://") {
        return Err(CloneUrlValidationError::NotAbsolute);
    }

    let parsed = Url::parse(clone_url)?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CloneUrlValidationError::EmbeddedCredentials);
    }

    match parsed.scheme() {
        "https" => {}
        "http" if is_same_http_server(&parsed, provider_base_url) => {}
        "http" => return Err(CloneUrlValidationError::HttpOutsideProvider),
        other => {
            return Err(CloneUrlValidationError::UnsupportedScheme {
                scheme: other.to_string(),
            })
        }
    }

    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(CloneUrlValidationError::MissingHost);
    }

    // IP literals, `localhost` and the operator's trusted private networks.
    validate_external_url(clone_url)?;

    Ok(parsed)
}

/// Whether `clone` is a plain-HTTP URL on exactly the server the provider was
/// configured with over plain HTTP.
fn is_same_http_server(clone: &Url, provider_base_url: Option<&str>) -> bool {
    let Some(base) = provider_base_url.and_then(|value| Url::parse(value).ok()) else {
        return false;
    };
    base.scheme() == "http"
        && clone.scheme() == "http"
        && base.host_str().is_some()
        && base.host_str() == clone.host_str()
        && base.port_or_known_default() == clone.port_or_known_default()
}

/// Check a provider-returned clone URL, resolving its host when it is a name.
/// Returns the reason it was refused. See the module documentation.
async fn check_provider_clone_url(
    clone_url: &str,
    provider_base_url: Option<&str>,
) -> Result<(), CloneUrlValidationError> {
    check_provider_clone_url_with_resolver(clone_url, provider_base_url, |host, port| async move {
        resolve_and_validate_domain(&host, port).await
    })
    .await
}

async fn check_provider_clone_url_with_resolver<F, Fut>(
    clone_url: &str,
    provider_base_url: Option<&str>,
    resolve: F,
) -> Result<(), CloneUrlValidationError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<
        Output = Result<Vec<std::net::SocketAddr>, temps_core::url_validation::UrlValidationError>,
    >,
{
    let parsed = check_clone_url_shape(clone_url, provider_base_url)?;

    // `check_clone_url_shape` guarantees a host. Literals were fully checked
    // there; only a name needs resolving.
    let host = parsed.host_str().unwrap_or_default();
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if bare.parse::<IpAddr>().is_err() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            resolve(bare.to_string(), port),
        )
        .await
        .map_err(CloneUrlValidationError::DnsTimeout)??;
    }

    Ok(())
}

/// Refuse a provider-returned clone URL before a deployment clones it.
pub(super) async fn validate_provider_clone_url(
    connection_id: i32,
    repository: &str,
    clone_url: &str,
    provider_base_url: Option<&str>,
) -> Result<(), TraitError> {
    check_provider_clone_url(clone_url, provider_base_url)
        .await
        .map_err(|source| TraitError::UnsafeCloneUrl {
            connection_id,
            repository: repository.to_string(),
            // Rejected input may be unparseable or contain query/path secrets;
            // never retain it in Display or Debug output.
            url: "[redacted provider URL]".to_string(),
            source,
        })
}

/// Refuse a provider-returned clone URL before Temps clones it to commit
/// files. These clones carry the connection's access token in the URL, so an
/// unchecked URL would also hand that token to whatever host it names.
pub(super) async fn validate_provider_push_url(
    connection_id: i32,
    repository: &str,
    clone_url: &str,
    provider_base_url: Option<&str>,
) -> Result<(), GitProviderManagerError> {
    check_provider_clone_url(clone_url, provider_base_url)
        .await
        .map_err(|source| GitProviderManagerError::UnsafeCloneUrl {
            connection_id,
            repository: repository.to_string(),
            // Rejected input may be unparseable or contain query/path secrets;
            // never retain it in Display or Debug output.
            url: "[redacted provider URL]".to_string(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hostname_resolution_rejects_internal_destinations() {
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resolved = called.clone();
        let result = check_provider_clone_url_with_resolver(
            "https://example.com/owner/repository.git",
            None,
            move |host, port| async move {
                assert_eq!(host, "example.com");
                assert_eq!(port, 443);
                resolved.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(temps_core::url_validation::UrlValidationError::DomainResolvesToBlockedIp)
            },
        )
        .await;
        assert!(called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(
            result,
            Err(CloneUrlValidationError::AddressPolicy(
                temps_core::url_validation::UrlValidationError::DomainResolvesToBlockedIp
            ))
        ));
    }

    #[tokio::test]
    async fn stalled_dns_validation_returns_a_typed_timeout() {
        use std::error::Error;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            check_provider_clone_url_with_resolver(
                "https://example.com/owner/repository.git",
                None,
                |_, _| std::future::pending(),
            ),
        )
        .await
        .expect("DNS validation must enforce its own deadline");
        let error = result.unwrap_err();
        assert!(matches!(error, CloneUrlValidationError::DnsTimeout(_)));
        assert!(error.source().is_some());
    }

    #[tokio::test]
    async fn rejected_urls_never_leak_secrets_in_either_error_type() {
        for url in [
            "https://user:synthetic-secret@example.com:invalid/repository.git",
            "https://user:synthetic-secret@[invalid/repository.git",
            "https://example.com:invalid/repository.git?token=synthetic-secret",
            r"https://8.8.8.8\@user:synthetic-secret@127.0.0.1/repository.git",
        ] {
            let error = validate_provider_clone_url(7, "owner/repository", url, None)
                .await
                .unwrap_err();
            assert!(
                !error.to_string().contains("synthetic-secret"),
                "credential in clone error"
            );
            assert!(
                !format!("{error:?}").contains("synthetic-secret"),
                "credential in clone debug output"
            );
            let error = validate_provider_push_url(7, "owner/repository", url, None)
                .await
                .unwrap_err();
            assert!(
                !error.to_string().contains("synthetic-secret"),
                "credential in push error"
            );
            assert!(
                !format!("{error:?}").contains("synthetic-secret"),
                "credential in push debug output"
            );
        }
    }

    #[test]
    fn refuses_parser_ambiguous_raw_urls() {
        for url in [
            "https://8.8.8.8\\@127.0.0.1/repository.git",
            "http://8.8.8.8\\@127.0.0.1/repository.git",
            " https://8.8.8.8/repository.git",
            "https://8.8.8.8/repo\t.git",
            "https://8.8.8.8/repo\n.git",
            "https://8.8.8.8/repo\r.git",
            "https://8.8.8.8/repo\0.git",
        ] {
            assert!(
                check_clone_url_shape(url, Some("http://8.8.8.8")).is_err(),
                "ambiguous URL accepted: {url:?}"
            );
        }
    }

    #[tokio::test]
    async fn public_validation_errors_preserve_typed_source_chains() {
        use std::error::Error;
        fn assert_chain(error: &(dyn Error + 'static), parse_error: bool) {
            let source = error
                .source()
                .expect("public error must retain its validation cause");
            let validation = source
                .downcast_ref::<CloneUrlValidationError>()
                .expect("cause must remain a typed clone URL validation error");
            if parse_error {
                assert!(matches!(validation, CloneUrlValidationError::Parse(_)));
                assert!(source
                    .source()
                    .unwrap()
                    .downcast_ref::<url::ParseError>()
                    .is_some());
            } else {
                assert!(matches!(
                    validation,
                    CloneUrlValidationError::AddressPolicy(_)
                ));
                assert!(source
                    .source()
                    .unwrap()
                    .downcast_ref::<temps_core::url_validation::UrlValidationError>()
                    .is_some());
            }
        }
        for (url, parse_error) in [
            ("https://[invalid/repository.git", true),
            ("https://127.0.0.1/repository.git", false),
        ] {
            let clone_error = validate_provider_clone_url(7, "owner/repository", url, None)
                .await
                .unwrap_err();
            assert_chain(&clone_error, parse_error);
            let push_error = validate_provider_push_url(7, "owner/repository", url, None)
                .await
                .unwrap_err();
            assert_chain(&push_error, parse_error);
        }
    }

    #[test]
    fn validation_retains_underlying_error_sources() {
        use std::error::Error;
        let parse = check_clone_url_shape("https://[invalid/repository", None).unwrap_err();
        assert!(matches!(parse, CloneUrlValidationError::Parse(_)));
        assert!(parse.source().is_some());
        let address = check_clone_url_shape("https://127.0.0.1/repository", None).unwrap_err();
        assert!(matches!(address, CloneUrlValidationError::AddressPolicy(_)));
        assert!(address.source().is_some());
    }

    const GITLAB_BASE: Option<&str> = Some("https://gitlab.example.com");

    #[test]
    fn accepts_a_public_https_clone_url() {
        let parsed =
            check_clone_url_shape("https://gitlab.example.com/acme/app.git", GITLAB_BASE).unwrap();
        assert_eq!(parsed.host_str(), Some("gitlab.example.com"));

        assert!(check_clone_url_shape("https://github.com/acme/app.git", None).is_ok());
    }

    #[test]
    fn refuses_local_paths_and_file_urls() {
        for url in [
            "file:///etc/passwd",
            "file:///srv/temps/repos/other-team.git",
            "/srv/temps/repos/other-team.git",
            "../../other-team.git",
            "C:\\repos\\other.git",
        ] {
            let error = check_clone_url_shape(url, GITLAB_BASE).unwrap_err();
            assert!(
                matches!(
                    error,
                    CloneUrlValidationError::NotAbsolute
                        | CloneUrlValidationError::UnsupportedScheme { .. }
                        | CloneUrlValidationError::AmbiguousSyntax
                ),
                "{url}: unexpected error {error}"
            );
        }
    }

    #[test]
    fn refuses_non_https_transports() {
        for url in [
            "ssh://git@gitlab.example.com/acme/app.git",
            "git://gitlab.example.com/acme/app.git",
            "git@gitlab.example.com:acme/app.git",
            "ext::sh -c touch% /tmp/pwned",
            "ftp://gitlab.example.com/acme/app.git",
        ] {
            assert!(
                check_clone_url_shape(url, GITLAB_BASE).is_err(),
                "{url} should be refused"
            );
        }
    }

    #[test]
    fn refuses_internal_addresses() {
        for url in [
            "https://127.0.0.1/acme/app.git",
            "https://localhost/acme/app.git",
            "https://10.0.0.5/acme/app.git",
            "https://192.168.1.10/acme/app.git",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/acme/app.git",
            "https://[fd00:ec2::254]/acme/app.git",
        ] {
            assert!(
                check_clone_url_shape(url, GITLAB_BASE).is_err(),
                "{url} should be refused"
            );
        }
    }

    #[test]
    fn refuses_embedded_credentials() {
        for url in [
            "https://user:secret@gitlab.example.com/acme/app.git",
            "https://token@gitlab.example.com/acme/app.git",
        ] {
            let reason = check_clone_url_shape(url, GITLAB_BASE)
                .unwrap_err()
                .to_string();
            assert!(reason.contains("credentials"), "{url}: {reason}");
        }
    }

    #[test]
    fn accepts_http_only_for_the_providers_own_http_address() {
        let http_base = Some("http://git.example.com");

        assert!(check_clone_url_shape("http://git.example.com/acme/app.git", http_base).is_ok());
        assert!(
            check_clone_url_shape("http://git.example.com:80/acme/app.git", http_base).is_ok(),
            "the explicit default port is the same server"
        );

        // A different host, a different port, or a provider configured over
        // HTTPS does not unlock plain HTTP.
        for (url, base) in [
            ("http://other.example.com/acme/app.git", http_base),
            ("http://git.example.com:8080/acme/app.git", http_base),
            ("http://gitlab.example.com/acme/app.git", GITLAB_BASE),
            ("http://github.com/acme/app.git", None),
        ] {
            let reason = check_clone_url_shape(url, base).unwrap_err().to_string();
            assert!(reason.contains("http://"), "{url}: {reason}");
        }
    }

    #[test]
    fn http_on_the_providers_own_address_is_still_held_to_the_address_rules() {
        // Matching the configured base URL does not exempt an internal address:
        // the operator has to trust that network, as for every other outbound
        // destination.
        let base = Some("http://127.0.0.1:8929");
        assert!(check_clone_url_shape("http://127.0.0.1:8929/acme/app.git", base).is_err());
    }

    #[tokio::test]
    async fn validate_reports_connection_repository_and_redacted_url() {
        let error = validate_provider_clone_url(
            7,
            "acme/app",
            "https://user:secret@127.0.0.1/acme/app.git",
            GITLAB_BASE,
        )
        .await
        .unwrap_err();

        match &error {
            TraitError::UnsafeCloneUrl {
                connection_id,
                repository,
                url,
                source,
            } => {
                assert_eq!(*connection_id, 7);
                assert_eq!(repository, "acme/app");
                assert!(!url.contains("secret"), "password leaked: {url}");
                assert!(matches!(
                    source,
                    CloneUrlValidationError::EmbeddedCredentials
                ));
            }
            other => panic!("expected UnsafeCloneUrl, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains("connection 7"), "{message}");
        assert!(message.contains("acme/app"), "{message}");
        assert!(!message.contains("secret"), "password leaked: {message}");
    }

    #[tokio::test]
    async fn validate_refuses_a_file_url_without_touching_the_network() {
        let error = validate_provider_clone_url(3, "acme/app", "file:///etc/passwd", GITLAB_BASE)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            TraitError::UnsafeCloneUrl {
                connection_id: 3,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn validate_accepts_a_public_ip_literal_without_dns() {
        // An IP literal needs no lookup, so this runs offline.
        assert!(
            validate_provider_clone_url(1, "acme/app", "https://8.8.8.8/acme/app.git", None)
                .await
                .is_ok()
        );
    }
}
