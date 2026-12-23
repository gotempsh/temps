// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asking a registry whether a login still works, the way `docker login`
//! does: `GET /v2/`, then the token endpoint the registry points at.
//!
//! The registry's address comes from a person, so the request goes through
//! the shared outbound rules: public addresses, or the operator's trusted
//! private networks. Image pulls are the container engine's and are not
//! affected by what this refuses.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderMap, WWW_AUTHENTICATE};
use reqwest::StatusCode;
use temps_core::url_validation::{
    resolve_and_validate_domain, validate_external_url, UrlValidationError,
};
use url::{Host, Url};

use crate::address::DOCKER_HUB;

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// What is known about a login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Unchecked,
    Working,
    /// The registry said no to this account.
    Rejected,
    /// The registry did not give an answer about the account.
    Unreachable,
    /// This server may not connect to that address itself.
    Blocked,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchecked => "unchecked",
            Self::Working => "working",
            Self::Rejected => "rejected",
            Self::Unreachable => "unreachable",
            Self::Blocked => "blocked",
        }
    }

    pub fn from_stored(value: &str) -> Self {
        match value {
            "working" => Self::Working,
            "rejected" => Self::Rejected,
            "unreachable" => Self::Unreachable,
            "blocked" => Self::Blocked,
            _ => Self::Unchecked,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub status: CheckStatus,
    /// Why, in words of ours: never what the registry answered.
    pub detail: Option<String>,
}

impl CheckResult {
    pub(crate) fn working() -> Self {
        Self {
            status: CheckStatus::Working,
            detail: None,
        }
    }

    pub(crate) fn because(status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: Some(detail.into()),
        }
    }
}

/// The account to try. No `Debug`: it holds the password.
pub struct LoginToCheck<'a> {
    pub registry: &'a str,
    pub plain_http: bool,
    pub username: &'a str,
    pub password: &'a str,
}

#[async_trait]
pub trait LoginChecker: Send + Sync {
    async fn check(&self, login: LoginToCheck<'_>) -> CheckResult;
}

/// A lookup has no limit of its own, and one name server that never answers
/// would hold up the check of every other login.
async fn in_time<T>(
    limit: Duration,
    lookup: impl Future<Output = Result<T, UrlValidationError>>,
) -> Result<(), UrlValidationError> {
    match tokio::time::timeout(limit, lookup).await {
        Ok(found) => found.map(|_| ()),
        Err(_) => Err(UrlValidationError::DnsResolutionFailed(
            "the name server did not answer in time".to_string(),
        )),
    }
}

/// Checks every address of a lookup and hands exactly those to the
/// connection, so what was allowed is what gets dialled.
struct OutboundResolver;

impl reqwest::dns::Resolve for OutboundResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addresses = resolve_and_validate_domain(&host, 0).await?;
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub struct RegistryLoginChecker {
    client: reqwest::Client,
    /// Off only in tests, whose registry listens on loopback.
    guarded: bool,
}

impl RegistryLoginChecker {
    pub fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: Self::client_builder()
                .dns_resolver(Arc::new(OutboundResolver))
                .build()?,
            guarded: true,
        })
    }

    #[cfg(test)]
    fn unguarded() -> Self {
        Self {
            client: Self::client_builder().build().unwrap(),
            guarded: false,
        }
    }

    fn client_builder() -> reqwest::ClientBuilder {
        temps_core::http_client::client_builder()
            // A proxy would look the host up itself, and could reach an
            // address the check below refuses.
            .no_proxy()
            .timeout(CHECK_TIMEOUT)
            .connect_timeout(Duration::from_secs(5))
            // The password goes where the registry's token endpoint is, and
            // nowhere a redirect may point.
            .redirect(reqwest::redirect::Policy::none())
    }

    /// Whether this server may connect to `url`. The resolver enforces the
    /// same rule again for names; this gives the reason in words.
    async fn allowed(&self, url: &Url) -> Result<(), CheckResult> {
        if !self.guarded {
            return Ok(());
        }
        let host = url.host_str().unwrap_or_default().to_string();
        let verdict = match validate_external_url(url.as_str()) {
            Ok(_) => match url.host() {
                Some(Host::Domain(domain)) => {
                    let port = url.port_or_known_default().unwrap_or(443);
                    in_time(CHECK_TIMEOUT, resolve_and_validate_domain(domain, port)).await
                }
                _ => Ok(()),
            },
            Err(error) => Err(error),
        };
        verdict.map_err(|error| match error {
            UrlValidationError::DnsResolutionFailed(_) => CheckResult::because(
                CheckStatus::Unreachable,
                format!("{host} does not resolve from this server"),
            ),
            _ => CheckResult::because(
                CheckStatus::Blocked,
                format!(
                    "{host} has a private address, which this server does not connect to by \
                     itself. Images are still pulled with this login. To have it checked, add \
                     the address to the trusted private networks"
                ),
            ),
        })
    }

    async fn get(
        &self,
        url: &Url,
        account: Option<(&str, &str)>,
    ) -> Result<(StatusCode, HeaderMap), CheckResult> {
        let request = self.client.get(url.clone());
        let request = match account {
            Some((username, password)) => request.basic_auth(username, Some(password)),
            None => request,
        };
        let host = url.host_str().unwrap_or_default();
        match request.send().await {
            Ok(response) => Ok((response.status(), response.headers().clone())),
            Err(error) => Err(CheckResult::because(
                CheckStatus::Unreachable,
                if error.is_timeout() {
                    format!("{host} did not answer in time")
                } else {
                    format!("Could not connect to {host} from this server")
                },
            )),
        }
    }

    async fn ask(&self, login: &LoginToCheck<'_>) -> Result<CheckResult, CheckResult> {
        let account = Some((login.username, login.password));
        let base = api_url(login).ok_or_else(|| {
            CheckResult::because(
                CheckStatus::Unreachable,
                format!("{} is not an address that can be asked", login.registry),
            )
        })?;
        self.allowed(&base).await?;

        let (status, headers) = self.get(&base, None).await?;
        let challenge = headers
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(Challenge::parse);
        let answer = match (status, challenge) {
            // Open to everyone, or Basic: the account is judged right here.
            (StatusCode::OK, _) | (StatusCode::UNAUTHORIZED, Some(Challenge::Basic)) => {
                self.get(&base, account).await?.0
            }
            (StatusCode::UNAUTHORIZED, Some(Challenge::Bearer { realm, service })) => {
                let token =
                    token_url(&base, &realm, service.as_deref(), login).ok_or_else(|| {
                        CheckResult::because(
                            CheckStatus::Unreachable,
                            format!(
                                "{} sends logins to an address that is not HTTPS, so the password \
                             was not sent",
                                login.registry
                            ),
                        )
                    })?;
                self.allowed(&token).await?;
                self.get(&token, account).await?.0
            }
            // Nothing was said about the account, which was not even sent.
            (other, _) => {
                return Err(CheckResult::because(
                    CheckStatus::Unreachable,
                    format!(
                        "{} answered HTTP {} without asking for a login",
                        login.registry,
                        other.as_u16()
                    ),
                ))
            }
        };
        Ok(verdict(login.registry, answer))
    }
}

#[async_trait]
impl LoginChecker for RegistryLoginChecker {
    async fn check(&self, login: LoginToCheck<'_>) -> CheckResult {
        self.ask(&login).await.unwrap_or_else(|failed| failed)
    }
}

fn verdict(registry: &str, answer: StatusCode) -> CheckResult {
    match answer {
        StatusCode::OK => CheckResult::working(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => CheckResult::because(
            CheckStatus::Rejected,
            format!("{registry} refused this username and password"),
        ),
        other => CheckResult::because(
            CheckStatus::Unreachable,
            format!("{registry} answered HTTP {}", other.as_u16()),
        ),
    }
}

fn api_url(login: &LoginToCheck<'_>) -> Option<Url> {
    let host = if login.registry == DOCKER_HUB {
        "registry-1.docker.io"
    } else {
        login.registry
    };
    let scheme = if login.plain_http { "http" } else { "https" };
    Url::parse(&format!("{scheme}://{host}/v2/")).ok()
}

/// Where to ask for a token. A registry reached over HTTPS cannot send the
/// password over HTTP.
fn token_url(
    base: &Url,
    realm: &str,
    service: Option<&str>,
    login: &LoginToCheck<'_>,
) -> Option<Url> {
    let mut url = Url::parse(realm).ok()?;
    let secure = url.scheme() == "https" || (url.scheme() == "http" && base.scheme() == "http");
    if !secure || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if let Some(service) = service {
        url.query_pairs_mut().append_pair("service", service);
    }
    url.query_pairs_mut().append_pair("account", login.username);
    Some(url)
}

#[derive(Debug, PartialEq, Eq)]
enum Challenge {
    Basic,
    Bearer {
        realm: String,
        service: Option<String>,
    },
}

impl Challenge {
    fn parse(header: &str) -> Option<Self> {
        let (scheme, parameters) = header.trim().split_once(' ').unwrap_or((header.trim(), ""));
        if scheme.eq_ignore_ascii_case("basic") {
            return Some(Self::Basic);
        }
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        Some(Self::Bearer {
            realm: quoted_parameter(parameters, "realm")?,
            service: quoted_parameter(parameters, "service"),
        })
    }
}

/// The value of `name="value"` in a challenge. Values may hold commas.
fn quoted_parameter(parameters: &str, name: &str) -> Option<String> {
    let mut rest = parameters;
    loop {
        let (key, after) = rest.split_once("=\"")?;
        let (value, after) = after.split_once('"')?;
        let key = key.trim_start_matches([',', ' ']);
        if key.eq_ignore_ascii_case(name) {
            return Some(value.to_string());
        }
        rest = after;
    }
}

#[cfg(test)]
mod tests;
