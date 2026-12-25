// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The distribution-API client behind [`ImageRegistry`] (ADR-140 D6).
//!
//! One scan is one [`Session`]: a client pinned to the addresses the registry
//! host resolved to, and whatever authorization the registry's challenge led
//! to. Only pull tokens outlive a scan, in the [`TokenCache`]; addresses are
//! resolved and checked again every time.
//!
//! Every read is capped and every request times out. No error carries text
//! the registry sent.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderMap, ACCEPT, CONTENT_TYPE, LINK, RETRY_AFTER, WWW_AUTHENTICATE};
use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use temps_core::url_validation::{resolve_and_validate_domain, validate_outbound_ip};
use url::Url;

use super::challenge::{self, Challenge};
use super::token_cache::{TokenCache, TokenKey};
use super::{ImageRegistry, RegistryAccess, RegistryError, ResolvedImage};
use crate::image_ref::{is_valid_digest, is_valid_tag, ImageRepository};
use crate::policy::Policy;

const USER_AGENT: &str = "temps-image-automation";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Manifest media types, most specific first: an index (multi-platform)
/// resolves to the index digest, which is what an engine pulls by.
const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// The media types a manifest answer may have: the ones asked for.
const MANIFEST_MEDIA_TYPES: [&str; 4] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];

const TAG_PAGE_SIZE: usize = 1000;
const MAX_TAGS: usize = 30_000;
/// A registry may serve fewer tags per page than asked (some cap a page at
/// 100), so the page budget is sized for that, not for `TAG_PAGE_SIZE`.
const MAX_TAG_PAGES: usize = 300;
const MAX_TAG_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_TOKEN_LENGTH: usize = 16 * 1024;

/// Where requests go. Production always derives `https://<registry host>`
/// and checks every address; tests point the client at a local mock server.
#[derive(Debug, Clone)]
enum Origin {
    Https,
    #[cfg(test)]
    Fixed(Url),
}

/// Reads registries over HTTPS.
#[derive(Debug, Clone)]
pub struct HttpImageRegistry {
    origin: Origin,
    tokens: Arc<TokenCache>,
}

impl HttpImageRegistry {
    pub fn new() -> Self {
        Self {
            origin: Origin::Https,
            tokens: Arc::default(),
        }
    }

    /// Send every request to `base` (a local mock registry) instead of the
    /// repository's own host, skipping the address checks.
    #[cfg(test)]
    pub(crate) fn for_test_server(base: &str) -> Self {
        Self {
            origin: Origin::Fixed(Url::parse(base).expect("valid mock registry URL")),
            tokens: Arc::default(),
        }
    }
}

impl Default for HttpImageRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ImageRegistry for HttpImageRegistry {
    async fn resolve(
        &self,
        repository: &ImageRepository,
        access: &RegistryAccess,
        policy: &Policy,
    ) -> Result<Option<ResolvedImage>, RegistryError> {
        let mut session = Session::open(&self.origin, &self.tokens, repository, access).await?;
        let tag = match policy.fixed_tag() {
            Some(tag) => tag.to_string(),
            None => {
                let tags = session.list_tags().await?;
                match policy.select(&tags) {
                    Some(tag) => tag.to_string(),
                    None => return Ok(None),
                }
            }
        };
        let digest = session.resolve_digest(&tag).await?;
        Ok(Some(ResolvedImage { tag, digest }))
    }
}

/// Whether `body` is an image manifest or an index of them: a JSON object of
/// schema version 2 that lists layers or manifests.
fn is_manifest(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Manifest {
        #[serde(rename = "schemaVersion")]
        schema_version: u32,
        manifests: Option<Vec<serde::de::IgnoredAny>>,
        layers: Option<Vec<serde::de::IgnoredAny>>,
    }
    serde_json::from_slice::<Manifest>(body).is_ok_and(|manifest| {
        manifest.schema_version == 2 && (manifest.manifests.is_some() || manifest.layers.is_some())
    })
}

enum Authorization {
    Anonymous,
    Basic,
    Bearer(String),
}

struct Session<'a> {
    origin: &'a Origin,
    repository: &'a ImageRepository,
    access: &'a RegistryAccess,
    /// Registry API host, for error messages.
    host: String,
    base: Url,
    client: reqwest::Client,
    authorization: Authorization,
    tokens: &'a TokenCache,
    token_key: TokenKey,
    /// `authorization` is a token an earlier scan was given.
    reused_token: bool,
}

impl<'a> Session<'a> {
    async fn open(
        origin: &'a Origin,
        tokens: &'a TokenCache,
        repository: &'a ImageRepository,
        access: &'a RegistryAccess,
    ) -> Result<Session<'a>, RegistryError> {
        let host = repository.api_host().to_string();
        let base = match origin {
            Origin::Https => Url::parse(&format!("https://{host}/")).map_err(|error| {
                RegistryError::HostNotAllowed {
                    host: host.clone(),
                    reason: error.to_string(),
                }
            })?,
            #[cfg(test)]
            Origin::Fixed(base) => base.clone(),
        };
        let client = build_client(origin, &base, access, &host).await?;
        let token_key = TokenKey::new(&host, &repository.repository, access.credentials.as_ref());
        let token = tokens.get(&token_key);
        let reused_token = token.is_some();
        let authorization = token.map_or(Authorization::Anonymous, Authorization::Bearer);
        Ok(Session {
            origin,
            repository,
            access,
            host,
            base,
            client,
            authorization,
            tokens,
            token_key,
            reused_token,
        })
    }

    /// The digest `tag` resolves to. Asks with `HEAD`, which registries
    /// answer from metadata and do not count as a pull; falls back to
    /// hashing the manifest when the digest header is missing.
    ///
    /// What is hashed has to be a manifest: a `200` with an empty body, or
    /// with the HTML of a login page or a proxy's error, has a hash too, and
    /// it would be deployed as an image nobody published.
    async fn resolve_digest(&mut self, tag: &str) -> Result<String, RegistryError> {
        const OPERATION: &str = "resolve the tag's digest";
        let path = format!("/v2/{}/manifests/{}", self.repository.repository, tag);

        let head = self
            .send(Method::HEAD, &path, MANIFEST_ACCEPT, OPERATION, tag)
            .await?;
        if let Some(digest) = head
            .headers()
            .get("docker-content-digest")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|digest| is_valid_digest(digest))
        {
            return Ok(digest.to_string());
        }

        let get = self
            .send(Method::GET, &path, MANIFEST_ACCEPT, OPERATION, tag)
            .await?;
        let invalid = |reason: &str| RegistryError::InvalidResponse {
            host: self.host.clone(),
            operation: OPERATION,
            reason: reason.to_string(),
        };
        let media_type = get
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(|value| value.trim().to_ascii_lowercase());
        if !media_type
            .as_deref()
            .is_some_and(|media_type| MANIFEST_MEDIA_TYPES.contains(&media_type))
        {
            return Err(invalid("the answer is not an image manifest"));
        }
        let stated = get
            .headers()
            .get("docker-content-digest")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_string());
        let body = self.read_capped(get, MAX_MANIFEST_BYTES, OPERATION).await?;
        if !is_manifest(&body) {
            return Err(invalid("the answer is not an image manifest"));
        }
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(&body)));
        // A digest the registry states for this body has to be this body's.
        if stated
            .as_deref()
            .is_some_and(|stated| stated.starts_with("sha256:") && stated != digest)
        {
            return Err(invalid(
                "the manifest does not have the digest the registry states for it",
            ));
        }
        Ok(digest)
    }

    /// Every tag of the repository that is a valid tag, following the
    /// registry's pagination up to a fixed number of tags and of pages.
    async fn list_tags(&mut self) -> Result<Vec<String>, RegistryError> {
        const OPERATION: &str = "list the repository's tags";
        #[derive(Deserialize)]
        struct TagList {
            tags: Option<Vec<String>>,
        }

        let mut path = format!(
            "/v2/{}/tags/list?n={TAG_PAGE_SIZE}",
            self.repository.repository
        );
        let mut tags = Vec::new();
        for _ in 0..MAX_TAG_PAGES {
            let response = self
                .send(Method::GET, &path, "application/json", OPERATION, "tags")
                .await?;
            let next = self.next_page(&path, response.headers(), OPERATION)?;
            let body = self
                .read_capped(response, MAX_TAG_PAGE_BYTES, OPERATION)
                .await?;
            let page: TagList =
                serde_json::from_slice(&body).map_err(|_| RegistryError::InvalidResponse {
                    host: self.host.clone(),
                    operation: OPERATION,
                    reason: "the tag list is not the expected JSON".to_string(),
                })?;
            tags.extend(
                page.tags
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|tag| is_valid_tag(tag)),
            );
            if tags.len() > MAX_TAGS {
                return Err(RegistryError::TooManyTags {
                    host: self.host.clone(),
                    repository: self.repository.repository.clone(),
                    limit: MAX_TAGS,
                });
            }
            match next {
                None => return Ok(tags),
                // The registry says there is more and names the page it just
                // served. What was read is not the whole list, and a policy
                // applied to part of it can select an older version than the
                // one deployed: the scan fails instead, as it does at the
                // page limit.
                Some(next) if next == path => {
                    return Err(RegistryError::InvalidResponse {
                        host: self.host.clone(),
                        operation: OPERATION,
                        reason: "the next-page link names the page it came with, so the tag \
                                 list cannot be read to its end"
                            .to_string(),
                    });
                }
                Some(next) => path = next,
            }
        }
        Err(RegistryError::InvalidResponse {
            host: self.host.clone(),
            operation: OPERATION,
            reason: format!("the tag list did not end within {MAX_TAG_PAGES} pages"),
        })
    }

    /// The path and query of the `rel="next"` link, if the response has one.
    /// A relative link is resolved against the page it came with (`page`,
    /// the path and query that was requested), as a link is. A link to
    /// another origin is an error rather than a request this session would
    /// send its authorization to. The path is resolved again by `send`,
    /// which holds the result to the same origin.
    fn next_page(
        &self,
        page: &str,
        headers: &HeaderMap,
        operation: &'static str,
    ) -> Result<Option<String>, RegistryError> {
        let invalid = |reason: &str| RegistryError::InvalidResponse {
            host: self.host.clone(),
            operation,
            reason: reason.to_string(),
        };
        for value in headers.get_all(LINK) {
            let Ok(value) = value.to_str() else {
                continue;
            };
            // A comma or a semicolon inside a quoted parameter
            // (`title="next, page"`) or inside the target separates nothing.
            for link in split_outside_quotes(value, ',') {
                let Some((target, parameters)) = link.split_once('>') else {
                    continue;
                };
                // RFC 8288: `rel` holds one or more relation types
                // separated by spaces (`rel="next last"`), and spaces may
                // surround the `=`. Missing one of these would end the list
                // early, and the highest version of a partial list can be an
                // older one.
                let is_next = split_outside_quotes(parameters, ';').any(|parameter| {
                    parameter.split_once('=').is_some_and(|(name, value)| {
                        name.trim().eq_ignore_ascii_case("rel")
                            && value
                                .trim()
                                .trim_matches('"')
                                .split_ascii_whitespace()
                                .any(|relation| relation.eq_ignore_ascii_case("next"))
                    })
                });
                if !is_next {
                    continue;
                }
                let target = target.trim().trim_start_matches('<');
                let url = self
                    .base
                    .join(page)
                    .and_then(|page| page.join(target))
                    .map_err(|_| invalid("the next-page link is not a URL"))?;
                // A path starting with `//` would resolve to another host
                // when it is joined again.
                if url.origin() != self.base.origin() || url.path().starts_with("//") {
                    return Err(invalid("the next-page link points at another host"));
                }
                return Ok(Some(match url.query() {
                    Some(query) => format!("{}?{}", url.path(), query),
                    None => url.path().to_string(),
                }));
            }
        }
        Ok(None)
    }

    /// Send one request, answering the registry's authentication challenge
    /// once, and map every non-success status to a typed error.
    async fn send(
        &mut self,
        method: Method,
        path: &str,
        accept: &'static str,
        operation: &'static str,
        reference: &str,
    ) -> Result<Response, RegistryError> {
        let invalid = |reason: &str| RegistryError::InvalidResponse {
            host: self.host.clone(),
            operation,
            reason: reason.to_string(),
        };
        let url = self
            .base
            .join(path)
            .map_err(|_| invalid("the request path is not a URL"))?;
        // The client is checked and pinned for this session's host only, and
        // carries its authorization. A path the registry supplied (a
        // next-page link) can be a reference that resolves elsewhere, such
        // as one starting with `//`, so every request is held to the origin
        // here, where it leaves, whatever was checked upstream.
        if url.origin() != self.base.origin() {
            return Err(invalid("a request would leave the registry's host"));
        }

        let mut challenged = false;
        loop {
            let mut request = self
                .client
                .request(method.clone(), url.clone())
                .header(ACCEPT, accept);
            request = match (&self.authorization, &self.access.credentials) {
                (Authorization::Bearer(token), _) => request.bearer_auth(token),
                (Authorization::Basic, Some(credentials)) => {
                    request.basic_auth(&credentials.username, Some(&credentials.password))
                }
                (Authorization::Basic, None) | (Authorization::Anonymous, _) => request,
            };
            let response = request
                .send()
                .await
                .map_err(|error| self.transport(operation, &error))?;

            if matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ) {
                // Also after a 403: the token may have been issued before
                // access was granted, and must not outlive the refusal.
                self.tokens.remove(&self.token_key);
            }
            if response.status() == StatusCode::FORBIDDEN && self.reused_token {
                // Reusing a token must not fail a scan that would have
                // passed without it: start over as a first scan does.
                self.reused_token = false;
                self.authorization = Authorization::Anonymous;
                continue;
            }
            if response.status() == StatusCode::UNAUTHORIZED && !challenged {
                challenged = true;
                self.reused_token = false;
                self.authorization = self.answer_challenge(response.headers()).await?;
                continue;
            }
            return self.checked(response, operation, reference);
        }
    }

    fn checked(
        &self,
        response: Response,
        operation: &'static str,
        reference: &str,
    ) -> Result<Response, RegistryError> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        Err(match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => self.unauthorized(),
            StatusCode::NOT_FOUND => RegistryError::NotFound {
                host: self.host.clone(),
                repository: self.repository.repository.clone(),
                reference: reference.to_string(),
            },
            StatusCode::TOO_MANY_REQUESTS => RegistryError::RateLimited {
                host: self.host.clone(),
                retry_after_seconds: retry_after_seconds(response.headers()),
            },
            other => RegistryError::UnexpectedStatus {
                host: self.host.clone(),
                operation,
                status: other.as_u16(),
            },
        })
    }

    /// Decide how to authenticate from a `401`'s challenge.
    async fn answer_challenge(&self, headers: &HeaderMap) -> Result<Authorization, RegistryError> {
        let challenges: Vec<Challenge> = headers
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(challenge::parse_all)
            .collect();

        if let Some((realm, service)) = challenges.iter().find_map(|challenge| match challenge {
            Challenge::Bearer { realm, service } => Some((realm, service)),
            Challenge::Basic => None,
        }) {
            let token = self.exchange_token(realm, service.as_deref()).await?;
            return Ok(Authorization::Bearer(token));
        }
        if challenges.contains(&Challenge::Basic) {
            // Already sent them, or have none to send: the registry said no.
            if self.access.credentials.is_none()
                || matches!(self.authorization, Authorization::Basic)
            {
                return Err(self.unauthorized());
            }
            return Ok(Authorization::Basic);
        }
        Err(RegistryError::InvalidChallenge {
            host: self.host.clone(),
            reason: "it names no Bearer realm and does not offer Basic".to_string(),
        })
    }

    /// Exchange the configured credentials (or nothing) for a pull token at
    /// the realm the registry named.
    async fn exchange_token(
        &self,
        realm: &str,
        service: Option<&str>,
    ) -> Result<String, RegistryError> {
        const OPERATION: &str = "obtain a registry token";
        let invalid = |reason: &str| RegistryError::InvalidChallenge {
            host: self.host.clone(),
            reason: reason.to_string(),
        };
        let realm = Url::parse(realm).map_err(|_| invalid("its token realm is not a URL"))?;
        let realm_host = realm
            .host_str()
            .ok_or_else(|| invalid("its token realm has no host"))?
            .to_ascii_lowercase();
        if !realm.username().is_empty() || realm.password().is_some() {
            return Err(invalid("its token realm embeds credentials"));
        }

        // Credentials go to the realm the registry named. The engine's pull
        // of the same image answers the same challenge with the same
        // credentials, so withholding them here would protect nothing and
        // would leave every registry whose token service has its own host
        // (a self-managed GitLab, Docker Hub) unreadable.
        let same_origin = realm.origin() == self.base.origin();
        let client = match self.origin {
            Origin::Https if !same_origin => {
                if realm.scheme() != "https" {
                    return Err(invalid("its token realm is not HTTPS"));
                }
                // Another host: its own address check and pin. It is
                // verified against the default trust store plus the CA
                // configured for the registry, since a private registry and
                // its token service share one. The skip-verification setting
                // is for the registry's own host only.
                let token_host_access = RegistryAccess {
                    credentials: None,
                    accept_invalid_certs: false,
                    ca_certificate_pem: self.access.ca_certificate_pem.clone(),
                };
                build_client(self.origin, &realm, &token_host_access, &realm_host).await?
            }
            _ => self.client.clone(),
        };

        let mut request = client.get(realm).query(&[(
            "scope",
            format!("repository:{}:pull", self.repository.repository),
        )]);
        if let Some(service) = service {
            request = request.query(&[("service", service)]);
        }
        if let Some(credentials) = &self.access.credentials {
            request = request.basic_auth(&credentials.username, Some(&credentials.password));
        }

        let response = request
            .send()
            .await
            .map_err(|error| self.transport(OPERATION, &error))?;
        let response = self.checked(response, OPERATION, "token")?;
        let body = self
            .read_capped(response, MAX_TOKEN_RESPONSE_BYTES, OPERATION)
            .await?;

        #[derive(Deserialize)]
        struct TokenResponse {
            token: Option<String>,
            access_token: Option<String>,
            expires_in: Option<u64>,
        }
        let unusable = |reason: &str| RegistryError::InvalidResponse {
            host: self.host.clone(),
            operation: OPERATION,
            reason: reason.to_string(),
        };
        let parsed: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| unusable("the token response is not the expected JSON"))?;
        let token = parsed
            .token
            .or(parsed.access_token)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| unusable("the token response holds no token"))?;
        // A token goes into a header: refuse anything that is not plain
        // visible ASCII rather than let it shape the request.
        if token.len() > MAX_TOKEN_LENGTH || !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
            return Err(unusable("the token is not a usable bearer token"));
        }
        self.tokens
            .put(self.token_key.clone(), &token, parsed.expires_in);
        Ok(token)
    }

    /// Read a body of at most `limit` bytes.
    async fn read_capped(
        &self,
        mut response: Response,
        limit: usize,
        operation: &'static str,
    ) -> Result<Vec<u8>, RegistryError> {
        let too_large = || RegistryError::ResponseTooLarge {
            host: self.host.clone(),
            operation,
            limit_bytes: limit,
        };
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.transport(operation, &error))?
        {
            if body.len().saturating_add(chunk.len()) > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Names the registry the way the image reference and the registry
    /// setting write it (`docker.io`), not the host its API answers on
    /// (`registry-1.docker.io`): the message tells the operator which host to
    /// configure credentials for, and only the first spelling is matched.
    fn unauthorized(&self) -> RegistryError {
        RegistryError::Unauthorized {
            host: self.repository.registry_host.clone(),
            repository: self.repository.repository.clone(),
        }
    }

    fn transport(&self, operation: &'static str, error: &reqwest::Error) -> RegistryError {
        RegistryError::Transport {
            host: self.host.clone(),
            operation,
            reason: transport_reason(error).to_string(),
        }
    }
}

/// A fixed description of a transport failure. `reqwest`'s own message can
/// quote the URL, which for a token request holds the realm the registry
/// chose.
fn transport_reason(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "the request timed out"
    } else if error.is_connect() {
        "the connection could not be established"
    } else if error.is_redirect() {
        "the registry redirected the request, which is not followed"
    } else if error.is_body() || error.is_decode() {
        "the response could not be read"
    } else {
        "the request failed"
    }
}

/// The parts of `value` between each `separator` that is outside a quoted
/// string (`"…"`, where a backslash escapes the next character) and outside
/// an `<…>` target: how the links of a `Link` header, and the parameters of
/// one link, are told apart (RFC 8288).
fn split_outside_quotes(value: &str, separator: char) -> impl Iterator<Item = &str> {
    let (mut quoted, mut escaped, mut target) = (false, false, false);
    value.split(move |character: char| {
        if escaped {
            escaped = false;
            return false;
        }
        match character {
            '\\' if quoted => escaped = true,
            '"' if !target => quoted = !quoted,
            '<' if !quoted => target = true,
            '>' if !quoted => target = false,
            _ => return character == separator && !quoted && !target,
        }
        false
    })
}

/// How many seconds from now `Retry-After` asks to wait: the header holds a
/// number of seconds or a date. A date in the past, or anything else, is no
/// answer; the caller's own wait applies then.
fn retry_after_seconds(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds);
    }
    let until = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    u64::try_from((until.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds())
        .ok()
        .filter(|seconds| *seconds > 0)
}

/// A client for `url`'s host. In production the host is resolved, every
/// address is checked against the outbound rules, and the client is pinned to
/// those addresses so a second resolution cannot move it. Redirects are never
/// followed: a redirect would leave the pinned host.
async fn build_client(
    origin: &Origin,
    url: &Url,
    access: &RegistryAccess,
    host: &str,
) -> Result<reqwest::Client, RegistryError> {
    let not_allowed = |reason: String| RegistryError::HostNotAllowed {
        host: host.to_string(),
        reason,
    };
    // A TLS option needs a client with its own TLS configuration. Every
    // other registry shares the process-wide one, so that a scan does not
    // read and parse the system's certificate store again.
    let own_tls = access.ca_certificate_pem.is_some() || access.accept_invalid_certs;
    let builder = if own_tls {
        reqwest::Client::builder()
    } else {
        temps_core::http_client::client_builder()
    };
    let mut builder = builder
        // A proxy would look the host up itself, and could reach an address
        // the checks below refuse.
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none());

    match origin {
        Origin::Https => {
            builder = builder.https_only(true);
            let port = url.port_or_known_default().unwrap_or(443);
            match url.host() {
                Some(url::Host::Domain(domain)) => {
                    let addresses = resolve_and_validate_domain(domain, port)
                        .await
                        .map_err(|error| not_allowed(error.to_string()))?;
                    builder = builder.resolve_to_addrs(domain, &addresses);
                }
                Some(url::Host::Ipv4(ip)) => validate_outbound_ip(IpAddr::V4(ip))
                    .map_err(|error| not_allowed(error.to_string()))?,
                Some(url::Host::Ipv6(ip)) => validate_outbound_ip(IpAddr::V6(ip))
                    .map_err(|error| not_allowed(error.to_string()))?,
                None => return Err(not_allowed("it has no host".to_string())),
            }
        }
        #[cfg(test)]
        Origin::Fixed(_) => {}
    }

    if let Some(pem) = &access.ca_certificate_pem {
        // An unparseable bundle yields no certificate rather than an error,
        // and a client built with none would fail later with a TLS message
        // that does not name the setting.
        let certificates = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
            .ok()
            .filter(|certificates| !certificates.is_empty())
            .ok_or_else(|| {
                not_allowed("its configured CA certificate is not valid PEM".to_string())
            })?;
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    if access.accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }

    builder
        .build()
        .map_err(|_| not_allowed("an HTTP client could not be built for it".to_string()))
}

#[cfg(test)]
mod tests;
