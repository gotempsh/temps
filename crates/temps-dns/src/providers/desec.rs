// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! deSEC DNS provider implementation.
//!
//! deSEC's API manages record sets (RRsets), rather than individual DNS
//! records. Writes below preserve the other values in an RRset, and an
//! in-process keyed lock serializes local read-modify-write sequences. The
//! RRset is read again right before every write and every delete, also
//! after a throttled attempt. deSEC exposes no conditional write or delete,
//! so a writer in another process can still change the RRset between that
//! read and the write: a small window stays, in which the value it added is
//! overwritten or deleted with the rest.

use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::warn;
use url::Url;

use super::credentials::DeSecCredentials;
use super::traits::{
    decode_txt_presentation, dns_names_equal, encode_txt_presentation, truncate_error_body,
    DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord, DnsRecordContent,
    DnsRecordRequest, DnsRecordType, DnsZone,
};
use crate::errors::DnsError;
use crate::services::managed_records::{KeyedLockLease, ManagedDnsRecordService};

const DESEC_API_BASE: &str = "https://desec.io/api/v1";
const MAX_PAGES: usize = 100;
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_LISTING_BYTES: usize = 32 * 1024 * 1024;
const MAX_LISTING_ITEMS: usize = 25_000;
const DEFAULT_TTL: u32 = 3600;
/// Per-request timeout for the deSEC API.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_RETRY_ATTEMPTS: u32 = 3;
/// Longest one provider operation waits out deSEC throttling, all of its
/// requests together. Callers bound an operation themselves (a DNS-01 step
/// allows 30 seconds), so this stays well under that: it covers deSEC's
/// per-second limits, and a longer wait is the caller's to schedule.
const MAX_THROTTLE_WAIT: Duration = Duration::from_secs(5);

tokio::task_local! {
    /// How long the provider operation running in this task has waited out
    /// deSEC throttling so far.
    static THROTTLE_WAITED: std::cell::Cell<Duration>;
}

#[derive(Debug, Deserialize)]
struct DeSecDomain {
    name: String,
    #[serde(default)]
    minimum_ttl: Option<u32>,
    #[serde(default)]
    status: Option<DeSecDomainStatus>,
}

/// What deSEC found when it last checked how the domain is delegated.
#[derive(Debug, Default, Deserialize)]
struct DeSecDomainStatus {
    /// `correctly_delegated`, `multi_provider`, `other_provider`,
    /// `not_delegated` or `error`; `None` before the first check.
    #[serde(default)]
    nameserver_status: Option<String>,
    #[serde(default)]
    nameservers: Vec<String>,
}

impl DeSecDomain {
    /// The zone as callers see it. It is `active` only when deSEC found the
    /// parent zone delegating to it; any other finding is passed on in
    /// deSEC's words, and a domain it has not checked is `unknown`.
    fn into_zone(self) -> DnsZone {
        let status = self.status.unwrap_or_default();
        DnsZone {
            id: self.name.clone(),
            name: self.name,
            status: match status.nameserver_status.as_deref() {
                Some("correctly_delegated") => "active".to_string(),
                Some(other) => other.to_string(),
                None => "unknown".to_string(),
            },
            nameservers: status
                .nameservers
                .iter()
                .map(|nameserver| nameserver.trim_end_matches('.').to_string())
                .collect(),
            metadata: self
                .minimum_ttl
                .map(|ttl| HashMap::from([("minimum_ttl".to_string(), ttl.to_string())]))
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DeSecRrset {
    domain: String,
    subname: String,
    #[serde(rename = "type")]
    record_type: String,
    records: Vec<String>,
    ttl: u32,
}

#[derive(Debug, Serialize)]
struct DeSecRrsetWrite<'a> {
    subname: &'a str,
    #[serde(rename = "type")]
    record_type: &'a str,
    records: &'a [String],
    ttl: u32,
}

#[derive(Debug)]
enum RrsetWriteOutcome {
    Written,
    /// deSEC refused to create the RRset and wrote nothing; the text is its
    /// reason. It answers `400 Bad Request` both for an RRset it finds
    /// invalid and for one that another writer created since it was last
    /// read; only a second read tells the two apart.
    CreateRefused(String),
    /// deSEC throttled the write, applied nothing, and the wait it asked for
    /// is over. The write was built from a read that is stale by now.
    Throttled,
}

/// What a read-modify-write does with the RRset it was shown.
enum RrsetChange<T> {
    /// Nothing to write.
    Keep(T),
    /// Replace the RRset's values and TTL; no values deletes the RRset.
    Write {
        records: Vec<String>,
        ttl: u32,
        done: T,
    },
}

/// Provider for deSEC's DNS API.
pub struct DeSecProvider {
    client: Client,
    credentials: DeSecCredentials,
    base_url: Url,
    /// Longest one operation waits out deSEC throttling, all of its requests
    /// together.
    throttle_allowance: Duration,
}

impl std::fmt::Debug for DeSecProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeSecProvider")
            .field("credentials", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl DeSecProvider {
    pub fn new(credentials: DeSecCredentials) -> Result<Self, DnsError> {
        Self::with_base_url(credentials, DESEC_API_BASE)
    }

    fn with_base_url(credentials: DeSecCredentials, base_url: &str) -> Result<Self, DnsError> {
        let mut base_url = Url::parse(base_url).map_err(|error| {
            DnsError::Validation(format!("Invalid deSEC API base URL: {error}"))
        })?;
        if base_url.scheme() != "https"
            && !base_url
                .host_str()
                .is_some_and(|host| host == "127.0.0.1" || host == "localhost")
        {
            return Err(DnsError::Validation(
                "deSEC API base URL must use HTTPS except for localhost tests".to_string(),
            ));
        }
        base_url.set_query(None);
        base_url.set_fragment(None);

        let client = temps_core::http_client::client_builder()
            .timeout(REQUEST_TIMEOUT)
            // A redirect would carry the API token to wherever it points.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                DnsError::ApiError(format!("Failed to create deSEC HTTP client: {error}"))
            })?;

        Ok(Self {
            client,
            credentials,
            base_url,
            throttle_allowance: MAX_THROTTLE_WAIT,
        })
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url, DnsError> {
        let mut url = self.base_url.clone();
        {
            let mut path = url.path_segments_mut().map_err(|_| {
                DnsError::ApiError("deSEC API base URL cannot accept path segments".to_string())
            })?;
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
            path.push("");
        }
        Ok(url)
    }

    fn rrsets_endpoint(&self, domain: &str) -> Result<Url, DnsError> {
        self.endpoint(&["domains", domain.trim_end_matches('.'), "rrsets"])
    }

    fn rrset_endpoint(
        &self,
        domain: &str,
        subname: &str,
        record_type: &str,
    ) -> Result<Url, DnsError> {
        // deSEC reserves `@` for the apex in the item endpoint; the empty
        // subname cannot be represented there because URL normalization eats
        // the double slash.
        let subname = if subname.is_empty() { "@" } else { subname };
        self.endpoint(&[
            "domains",
            domain.trim_end_matches('.'),
            "rrsets",
            subname,
            record_type,
        ])
    }

    fn auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Token {}", self.credentials.api_token),
            )
            .header(reqwest::header::ACCEPT, "application/json")
    }

    /// Runs one provider operation with a single allowance for waiting out
    /// deSEC throttling, shared by every request it makes.
    async fn operation<T>(future: impl std::future::Future<Output = T>) -> T {
        if THROTTLE_WAITED.try_with(|_| ()).is_ok() {
            // Part of an operation that already has its allowance.
            return future.await;
        }
        THROTTLE_WAITED
            .scope(std::cell::Cell::new(Duration::ZERO), future)
            .await
    }

    /// How long to wait before a throttled request is sent again: what deSEC
    /// asks for in `Retry-After`, or without one this client's backoff for
    /// the attempt that was throttled (counted from 0).
    fn throttle_delay(response: &reqwest::Response, attempt: u32) -> Duration {
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(Self::parse_retry_after)
            .unwrap_or_else(|| {
                temps_core::retry::RetryConfig::new(REQUEST_RETRY_ATTEMPTS)
                    .with_base_delay(Duration::from_millis(250))
                    .with_max_delay(Duration::from_secs(2))
                    .compute_delay(attempt)
            })
    }

    /// Waits out the throttled response of `attempt` (counted from 0), if
    /// another attempt follows and the wait deSEC asks for fits what is left
    /// of the operation's allowance. After the last attempt there is nothing
    /// to wait for, and a longer wait is refused at once: the caller has a
    /// deadline of its own and learns the delay instead.
    async fn wait_out_throttle(
        &self,
        response: &reqwest::Response,
        context: &str,
        attempt: u32,
    ) -> Result<(), DnsError> {
        let delay = Self::throttle_delay(response, attempt);
        if attempt + 1 >= REQUEST_RETRY_ATTEMPTS {
            return Err(DnsError::RateLimitedFor {
                retry_after: delay,
                message: format!(
                    "deSEC rate limited the {context} on each of {REQUEST_RETRY_ATTEMPTS} attempts and asks to retry after {} seconds; nothing was sent again",
                    delay.as_secs_f64().ceil()
                ),
            });
        }
        let waited = THROTTLE_WAITED
            .try_with(std::cell::Cell::get)
            .unwrap_or_default();
        if delay > self.throttle_allowance.saturating_sub(waited) {
            // The delay travels as data too: a caller with more time than
            // this operation (a DNS-01 step) waits it out and comes back.
            return Err(DnsError::RateLimitedFor {
                retry_after: delay,
                message: format!(
                    "deSEC rate limited the {context} and asks to retry after {} seconds, longer than the {} seconds one operation waits; nothing was sent again, retry after that delay",
                    delay.as_secs_f64().ceil(),
                    self.throttle_allowance.as_secs_f64()
                ),
            });
        }
        warn!(
            context,
            attempt = attempt + 1,
            retry_after_ms = delay.as_millis() as u64,
            "deSEC rate limited the request; retrying"
        );
        tokio::time::sleep(delay).await;
        // Outside an operation there is nothing to add up.
        let _ = THROTTLE_WAITED.try_with(|total| total.set(waited + delay));
        Ok(())
    }

    /// Sends one request, once.
    async fn send_once(
        &self,
        method: reqwest::Method,
        url: Url,
        body: Option<&[u8]>,
    ) -> Result<reqwest::Response, DnsError> {
        let mut request = self.client.request(method, url);
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_vec());
        }
        // The transport error keeps its type: callers tell a connection that
        // was never made (nothing sent, safe to repeat) from a lost response
        // by it. It names the URL, never a header.
        self.auth(request).send().await.map_err(DnsError::Request)
    }

    /// Sends a read and repeats it while deSEC throttles it, within the
    /// operation's allowance and a bounded number of attempts. Other errors
    /// are returned immediately.
    async fn send_read(&self, url: Url, context: &str) -> Result<reqwest::Response, DnsError> {
        for attempt in 0..REQUEST_RETRY_ATTEMPTS {
            let response = self
                .send_once(reqwest::Method::GET, url.clone(), None)
                .await?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(response);
            }
            self.wait_out_throttle(&response, context, attempt).await?;
        }
        Err(DnsError::RateLimited(format!(
            "deSEC {context} remained rate limited after {REQUEST_RETRY_ATTEMPTS} attempts"
        )))
    }

    /// Sends a write once; `attempt` counts the caller's tries from 0. deSEC
    /// applies nothing of a write it throttles, but by the time the wait is
    /// over the RRset may have changed, so the write is never sent again as
    /// it was: `None` tells the caller to read the RRset again and build the
    /// write anew.
    async fn send_write(
        &self,
        method: reqwest::Method,
        url: Url,
        body: Option<&[u8]>,
        context: &str,
        attempt: u32,
    ) -> Result<Option<reqwest::Response>, DnsError> {
        let response = self.send_once(method, url, body).await?;
        if response.status() != StatusCode::TOO_MANY_REQUESTS {
            return Ok(Some(response));
        }
        self.wait_out_throttle(&response, context, attempt).await?;
        Ok(None)
    }

    fn parse_retry_after(value: &str) -> Option<Duration> {
        if let Ok(seconds) = value.parse::<u64>() {
            return Some(Duration::from_secs(seconds));
        }
        let retry_at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
        retry_at
            .with_timezone(&chrono::Utc)
            .signed_duration_since(chrono::Utc::now())
            .to_std()
            .ok()
    }

    fn status_error(context: &str, status: StatusCode, body: &str) -> DnsError {
        let details = format!(
            "deSEC {context} returned HTTP {status}: {}",
            truncate_error_body(body)
        );
        match status {
            StatusCode::NOT_FOUND => DnsError::RecordNotFound(context.to_string()),
            StatusCode::UNAUTHORIZED => DnsError::InvalidCredentials(details),
            StatusCode::FORBIDDEN => DnsError::PermissionDenied(details),
            StatusCode::TOO_MANY_REQUESTS => DnsError::RateLimited(details),
            _ => DnsError::ApiError(details),
        }
    }

    /// Why deSEC refused a write. Its `403` is the token's policy for this
    /// record set, not for the zone: the same token may write others, so the
    /// message names the one it may not.
    fn write_status_error(
        context: &str,
        domain: &str,
        subname: &str,
        record_type: &str,
        status: StatusCode,
        body: &str,
    ) -> DnsError {
        if status != StatusCode::FORBIDDEN {
            return Self::status_error(context, status, body);
        }
        DnsError::PermissionDenied(format!(
            "the deSEC token may not write {record_type} records at {} (zone {}); allow that record set in the token's policies at deSEC, which limit writes per name and type (deSEC answered HTTP {status} to {context}: {})",
            Self::fqdn(subname, domain),
            domain.trim_end_matches('.'),
            truncate_error_body(body)
        ))
    }

    async fn read_body_bounded(
        &self,
        mut response: reqwest::Response,
        context: &str,
    ) -> Result<Vec<u8>, DnsError> {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            DnsError::ApiError(format!("Failed to read deSEC {context} response: {error}"))
        })? {
            if body.len().saturating_add(chunk.len()) > MAX_PAGE_BYTES {
                return Err(DnsError::ApiError(format!(
                    "deSEC {context} response exceeded the {MAX_PAGE_BYTES}-byte safety limit"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn read_json<T: DeserializeOwned>(&self, url: Url, context: &str) -> Result<T, DnsError> {
        let response = self.send_read(url, context).await?;
        let status = response.status();
        let body = self.read_body_bounded(response, context).await?;
        let text = String::from_utf8_lossy(&body);
        if !status.is_success() {
            return Err(Self::status_error(context, status, &text));
        }
        serde_json::from_slice(&body).map_err(|error| {
            DnsError::ApiError(format!(
                "Failed to parse deSEC {context} response: {error}; body: {}",
                truncate_error_body(&text)
            ))
        })
    }

    async fn list_all<T: DeserializeOwned>(
        &self,
        mut url: Url,
        context: &str,
    ) -> Result<Vec<T>, DnsError> {
        let base_path = self.base_url.path().trim_end_matches('/');
        // deSEC requires `cursor=` to explicitly enter pagination mode when
        // an account or zone has more than the first response page.
        url.query_pairs_mut().append_pair("cursor", "");
        let mut seen_urls = HashSet::new();
        let mut values = Vec::new();
        let mut total_bytes = 0usize;
        for page in 1..=MAX_PAGES {
            if !seen_urls.insert(url.as_str().to_string()) {
                return Err(DnsError::ApiError(format!(
                    "deSEC {context} pagination repeated a URL on page {page}"
                )));
            }
            let response = self
                .send_read(url.clone(), &format!("{context} page {page}"))
                .await?;
            let status = response.status();
            let next = response
                .headers()
                .get(reqwest::header::LINK)
                .and_then(|value| value.to_str().ok())
                .and_then(next_link)
                .map(|href| Url::parse(href).or_else(|_| url.join(href)))
                .transpose()
                .map_err(|error| {
                    DnsError::ApiError(format!("Invalid deSEC {context} pagination link: {error}"))
                })?;
            let body = self.read_body_bounded(response, context).await?;
            total_bytes = total_bytes.saturating_add(body.len());
            if total_bytes > MAX_LISTING_BYTES {
                return Err(DnsError::ApiError(format!(
                    "deSEC {context} exceeded the {MAX_LISTING_BYTES}-byte listing limit; refusing a partial result"
                )));
            }
            if !status.is_success() {
                let body = String::from_utf8_lossy(&body);
                return Err(Self::status_error(
                    &format!("{context} page {page}"),
                    status,
                    &body,
                ));
            }
            let items = serde_json::from_slice::<Vec<T>>(&body).map_err(|error| {
                DnsError::ApiError(format!(
                    "Failed to parse deSEC {context} page {page}: {error}"
                ))
            })?;
            values.extend(items);
            if values.len() > MAX_LISTING_ITEMS {
                return Err(DnsError::ApiError(format!(
                    "deSEC {context} exceeded the {MAX_LISTING_ITEMS}-item listing limit; refusing a partial result"
                )));
            }

            match next {
                Some(next) => {
                    if next.origin() != url.origin() || !next.path().starts_with(base_path) {
                        return Err(DnsError::ApiError(format!(
                            "deSEC {context} page {page} returned a pagination link outside its API origin"
                        )));
                    }
                    url = next;
                }
                None => return Ok(values),
            }
        }
        Err(DnsError::ApiError(format!(
            "deSEC {context} exceeded {MAX_PAGES} pages; refusing a partial result"
        )))
    }

    async fn get_rrset(
        &self,
        domain: &str,
        subname: &str,
        record_type: &str,
    ) -> Result<Option<DeSecRrset>, DnsError> {
        let url = self.rrset_endpoint(domain, subname, record_type)?;
        let context = format!("lookup of {record_type} RRset '{subname}' in zone {domain}");
        let response = self.send_read(url, &context).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        let body = self
            .read_body_bounded(
                response,
                &format!("{record_type} RRset '{subname}' in zone {domain}"),
            )
            .await?;
        if !status.is_success() {
            let body_text = String::from_utf8_lossy(&body);
            return Err(Self::status_error(&context, status, &body_text));
        }
        serde_json::from_slice::<DeSecRrset>(&body)
            .map(Some)
            .map_err(|error| {
                DnsError::ApiError(format!(
                "Failed to parse deSEC {record_type} RRset '{subname}' in zone {domain}: {error}"
            ))
            })
    }

    /// Why a write failed, read off its response.
    async fn write_error(
        &self,
        response: reqwest::Response,
        context: &str,
    ) -> (StatusCode, String) {
        let status = response.status();
        let body = self
            .read_body_bounded(response, context)
            .await
            .map(|body| String::from_utf8_lossy(&body).into_owned())
            .unwrap_or_else(|_| "response body exceeded the safety limit".to_string());
        (status, body)
    }

    async fn write_rrset(
        &self,
        domain: &str,
        subname: &str,
        record_type: &str,
        records: &[String],
        ttl: u32,
        exists: bool,
        attempt: u32,
    ) -> Result<RrsetWriteOutcome, DnsError> {
        let request = DeSecRrsetWrite {
            subname,
            record_type,
            records,
            ttl,
        };
        let url = if exists {
            self.rrset_endpoint(domain, subname, record_type)?
        } else {
            self.rrsets_endpoint(domain)?
        };
        let method = if exists {
            reqwest::Method::PATCH
        } else {
            reqwest::Method::POST
        };
        let operation = if exists { "update" } else { "create" };
        let context = format!("{operation} {record_type} RRset '{subname}' in zone {domain}");
        let body = serde_json::to_vec(&request).map_err(DnsError::Serialization)?;
        let Some(response) = self
            .send_write(method, url, Some(&body), &context, attempt)
            .await?
        else {
            return Ok(RrsetWriteOutcome::Throttled);
        };
        if response.status().is_success() {
            return Ok(RrsetWriteOutcome::Written);
        }
        let (status, body) = self.write_error(response, &context).await;
        if !exists && matches!(status, StatusCode::BAD_REQUEST | StatusCode::CONFLICT) {
            return Ok(RrsetWriteOutcome::CreateRefused(format!(
                "deSEC refused to {context} with HTTP {status}: {}",
                truncate_error_body(&body)
            )));
        }
        Err(Self::write_status_error(
            &context,
            domain,
            subname,
            record_type,
            status,
            &body,
        ))
    }

    async fn delete_rrset(
        &self,
        domain: &str,
        subname: &str,
        record_type: &str,
        attempt: u32,
    ) -> Result<RrsetWriteOutcome, DnsError> {
        let context = format!("delete {record_type} RRset '{subname}' in zone {domain}");
        let url = self.rrset_endpoint(domain, subname, record_type)?;
        let Some(response) = self
            .send_write(reqwest::Method::DELETE, url, None, &context, attempt)
            .await?
        else {
            return Ok(RrsetWriteOutcome::Throttled);
        };
        if response.status().is_success() {
            return Ok(RrsetWriteOutcome::Written);
        }
        let (status, body) = self.write_error(response, &context).await;
        Err(Self::write_status_error(
            &context,
            domain,
            subname,
            record_type,
            status,
            &body,
        ))
    }

    /// One read-modify-write of an RRset, under its in-process lock. `plan`
    /// is shown the RRset as deSEC holds it and says what to write. The read
    /// is repeated right before every write attempt, so a write that deSEC
    /// throttled, or a create it refused because the RRset appeared, is
    /// never sent again from a stale read. deSEC has no conditional write:
    /// a writer outside this process can still change the RRset between
    /// that read and the write.
    async fn change_rrset<T>(
        &self,
        zone: &str,
        subname: &str,
        record_type: &str,
        mut plan: impl FnMut(Option<&DeSecRrset>) -> Result<RrsetChange<T>, DnsError>,
    ) -> Result<T, DnsError> {
        let _lock = self.lock_rrset(zone, subname, record_type).await;
        let mut refused_create = None;
        for attempt in 0..REQUEST_RETRY_ATTEMPTS {
            let existing = self.get_rrset(zone, subname, record_type).await?;
            if let (None, Some(reason)) = (&existing, refused_create.take()) {
                // Refused, and still no RRset: deSEC refused the request
                // itself, so nothing was written and nothing about the
                // outcome is uncertain.
                return Err(DnsError::Validation(reason));
            }
            let (records, ttl, done) = match plan(existing.as_ref())? {
                RrsetChange::Keep(done) => return Ok(done),
                RrsetChange::Write { records, ttl, done } => (records, ttl, done),
            };
            let outcome = if records.is_empty() {
                self.delete_rrset(zone, subname, record_type, attempt)
                    .await?
            } else {
                self.write_rrset(
                    zone,
                    subname,
                    record_type,
                    &records,
                    ttl,
                    existing.is_some(),
                    attempt,
                )
                .await?
            };
            match outcome {
                RrsetWriteOutcome::Written => return Ok(done),
                RrsetWriteOutcome::Throttled => {}
                RrsetWriteOutcome::CreateRefused(reason) => refused_create = Some(reason),
            }
        }
        // Only a create deSEC refused on the last attempt ends here. One more
        // read tells an RRset that appeared since from a request deSEC finds
        // invalid, which keeps its own error whatever was throttled before it.
        if let Some(reason) = refused_create {
            if self.get_rrset(zone, subname, record_type).await?.is_none() {
                return Err(DnsError::Validation(reason));
            }
        }
        Err(DnsError::RateLimited(format!(
            "deSEC throttled writes to the {record_type} RRset '{subname}' in zone {zone} and the RRset kept changing; nothing was written in {REQUEST_RETRY_ATTEMPTS} attempts"
        )))
    }

    async fn resolve_zone(&self, domain: &str) -> Result<DeSecDomain, DnsError> {
        let mut url = self.endpoint(&["domains"])?;
        url.query_pairs_mut()
            .append_pair("owns_qname", domain.trim_end_matches('.'));
        let zones: Vec<DeSecDomain> = self
            .read_json(url, &format!("zone lookup for {domain}"))
            .await?;
        match zones.len() {
            0 => Err(DnsError::ZoneNotFound(domain.to_string())),
            1 => zones
                .into_iter()
                .next()
                .ok_or_else(|| DnsError::ZoneNotFound(domain.to_string())),
            count => Err(DnsError::ApiError(format!(
                "deSEC returned {count} responsible zones for DNS name {domain}"
            ))),
        }
    }

    /// The zone a record operation acts on, which must be `domain` itself.
    /// deSEC answers a lookup with the zone responsible for a name, so once
    /// a child zone is deleted its parent answers for it. Record names are
    /// relative to the zone the caller named: written into the parent they
    /// would land outside what the provider was set up to manage.
    async fn resolve_record_zone(&self, domain: &str) -> Result<DeSecDomain, DnsError> {
        let zone = self.resolve_zone(domain).await?;
        if !dns_names_equal(&zone.name, domain.trim()) {
            return Err(DnsError::ZoneNotFound(format!(
                "{domain} (deSEC has no zone of that name; its parent zone {} answers for it, and its records are not touched in place of it)",
                zone.name
            )));
        }
        Ok(zone)
    }

    fn to_subname(name: &str, zone: &str) -> Result<String, DnsError> {
        let trimmed = name.trim();
        let is_absolute = trimmed.ends_with('.');
        let name = trimmed.trim_end_matches('.');
        if name.is_empty() || name == "@" {
            return Ok(String::new());
        }
        let zone = zone.trim_end_matches('.');
        if dns_names_equal(name, zone) {
            return Ok(String::new());
        }
        let suffix = format!(".{zone}");
        // `split_at_checked` refuses a split inside a multi-byte character,
        // which a non-ASCII name can put exactly where the suffix would start.
        if let Some((subname, tail)) = name
            .len()
            .checked_sub(suffix.len())
            .filter(|split| *split > 0)
            .and_then(|split| name.split_at_checked(split))
        {
            if tail.eq_ignore_ascii_case(&suffix) {
                return Ok(subname.to_string());
            }
        }
        if is_absolute {
            return Err(DnsError::Validation(format!(
                "Absolute DNS record name {name}. is not within deSEC zone {zone}"
            )));
        }
        // Relative multi-label names such as `_acme-challenge.api` are valid
        // subnames; only a trailing root dot makes a non-zone match absolute.
        Ok(name.to_string())
    }

    async fn lock_rrset(&self, zone: &str, subname: &str, record_type: &str) -> KeyedLockLease {
        let key = format!("{record_type}|{subname}");
        ManagedDnsRecordService::lock_record(zone, &key).await
    }

    fn display_name(subname: &str) -> String {
        if subname.is_empty() {
            "@".to_string()
        } else {
            subname.to_string()
        }
    }

    fn effective_ttl(
        minimum_ttl: Option<u32>,
        requested_ttl: Option<u32>,
        existing_ttl: Option<u32>,
        fallback_ttl: u32,
    ) -> u32 {
        let minimum_ttl = minimum_ttl.unwrap_or(fallback_ttl);
        requested_ttl
            .map(|requested| requested.max(minimum_ttl))
            .or(existing_ttl)
            .unwrap_or(minimum_ttl)
    }

    /// TTL for a write to an RRset that holds other values: the one it has.
    /// The TTL belongs to the whole RRset, so the requested one would change
    /// every other value there. It is raised only to a zone minimum that has
    /// grown past it, which deSEC would otherwise refuse.
    fn kept_ttl(zone: &DeSecDomain, rrset: &DeSecRrset) -> u32 {
        zone.minimum_ttl
            .map_or(rrset.ttl, |minimum| rrset.ttl.max(minimum))
    }

    /// TTL for an RRset this write creates, or whose only value it replaces:
    /// the requested one, raised to the zone minimum.
    fn requested_ttl(zone: &DeSecDomain, requested: Option<u32>, existing: Option<u32>) -> u32 {
        let minimum_ttl = zone.minimum_ttl.unwrap_or(DEFAULT_TTL);
        if let Some(requested_ttl) = requested.filter(|ttl| *ttl < minimum_ttl) {
            warn!(
                zone = %zone.name,
                requested_ttl,
                minimum_ttl,
                "deSEC zone minimum TTL exceeds the requested DNS record TTL; using the zone minimum"
            );
        }
        Self::effective_ttl(zone.minimum_ttl, requested, existing, DEFAULT_TTL)
    }

    fn fqdn(subname: &str, zone: &str) -> String {
        if subname.is_empty() {
            zone.trim_end_matches('.').to_string()
        } else {
            format!("{}.{}", subname, zone.trim_end_matches('.'))
        }
    }

    fn record_id(subname: &str, record_type: &str, value: &str) -> String {
        format!(
            "{}|{}|{}",
            subname,
            record_type,
            hex::encode(value.as_bytes())
        )
    }

    fn canonical_value(record_type: &str, value: &str) -> String {
        let record_type = match record_type.to_ascii_uppercase().as_str() {
            "A" => DnsRecordType::A,
            "AAAA" => DnsRecordType::AAAA,
            "CNAME" => DnsRecordType::CNAME,
            "TXT" => DnsRecordType::TXT,
            "MX" => DnsRecordType::MX,
            "NS" => DnsRecordType::NS,
            "SRV" => DnsRecordType::SRV,
            "CAA" => DnsRecordType::CAA,
            "PTR" => DnsRecordType::PTR,
            _ => return value.to_string(),
        };
        Self::parse_content(record_type, value)
            .map(|content| Self::format_content(&content.canonical()))
            .unwrap_or_else(|| value.to_string())
    }

    fn parse_record_id(record_id: &str) -> Result<(String, String, String), DnsError> {
        let (name, rest) = record_id
            .split_once('|')
            .ok_or_else(|| DnsError::Validation(format!("Invalid deSEC record ID {record_id}")))?;
        let (record_type, encoded) = rest
            .split_once('|')
            .ok_or_else(|| DnsError::Validation(format!("Invalid deSEC record ID {record_id}")))?;
        let bytes = hex::decode(encoded).map_err(|error| {
            DnsError::Validation(format!("Invalid deSEC record ID {record_id}: {error}"))
        })?;
        let value = String::from_utf8(bytes).map_err(|error| {
            DnsError::Validation(format!("Invalid deSEC record ID {record_id}: {error}"))
        })?;
        Ok((name.to_string(), record_type.to_string(), value))
    }

    fn parse_content(record_type: DnsRecordType, raw: &str) -> Option<DnsRecordContent> {
        let fields: Vec<&str> = raw.split_whitespace().collect();
        match record_type {
            DnsRecordType::A => Some(DnsRecordContent::A {
                address: raw.to_string(),
            }),
            DnsRecordType::AAAA => Some(DnsRecordContent::AAAA {
                address: raw.to_string(),
            }),
            DnsRecordType::CNAME => Some(DnsRecordContent::CNAME {
                target: raw.trim_end_matches('.').to_string(),
            }),
            DnsRecordType::TXT => Some(DnsRecordContent::TXT {
                content: decode_txt_presentation(raw),
            }),
            DnsRecordType::MX => Some(DnsRecordContent::MX {
                priority: fields.first()?.parse().ok()?,
                target: fields.get(1)?.trim_end_matches('.').to_string(),
            }),
            DnsRecordType::NS => Some(DnsRecordContent::NS {
                nameserver: raw.trim_end_matches('.').to_string(),
            }),
            DnsRecordType::SRV => Some(DnsRecordContent::SRV {
                priority: fields.first()?.parse().ok()?,
                weight: fields.get(1)?.parse().ok()?,
                port: fields.get(2)?.parse().ok()?,
                target: fields.get(3)?.trim_end_matches('.').to_string(),
            }),
            DnsRecordType::CAA => {
                let (flags, rest) = raw.split_once(char::is_whitespace)?;
                let (tag, value) = rest.trim().split_once(char::is_whitespace)?;
                let value = value.trim();
                Some(DnsRecordContent::CAA {
                    flags: flags.parse().ok()?,
                    tag: tag.to_string(),
                    value: value
                        .strip_prefix('"')?
                        .strip_suffix('"')?
                        .replace("\\\"", "\"")
                        .replace("\\\\", "\\"),
                })
            }
            DnsRecordType::PTR => Some(DnsRecordContent::PTR {
                target: raw.trim_end_matches('.').to_string(),
            }),
        }
    }

    fn format_content(content: &DnsRecordContent) -> String {
        match content {
            DnsRecordContent::A { address } | DnsRecordContent::AAAA { address } => address.clone(),
            DnsRecordContent::CNAME { target }
            | DnsRecordContent::NS { nameserver: target }
            | DnsRecordContent::PTR { target } => {
                format!("{}.", target.trim_end_matches('.'))
            }
            DnsRecordContent::TXT { content } => encode_txt_presentation(content),
            DnsRecordContent::MX { priority, target } => {
                format!("{priority} {}.", target.trim_end_matches('.'))
            }
            DnsRecordContent::SRV {
                priority,
                weight,
                port,
                target,
            } => {
                format!(
                    "{priority} {weight} {port} {}.",
                    target.trim_end_matches('.')
                )
            }
            DnsRecordContent::CAA { flags, tag, value } => {
                format!(
                    "{flags} {tag} \"{}\"",
                    value.replace('\\', "\\\\").replace('"', "\\\"")
                )
            }
        }
    }

    fn convert_rrset(rrset: &DeSecRrset) -> Vec<DnsRecord> {
        let record_type = match rrset.record_type.to_ascii_uppercase().as_str() {
            "A" => DnsRecordType::A,
            "AAAA" => DnsRecordType::AAAA,
            "CNAME" => DnsRecordType::CNAME,
            "TXT" => DnsRecordType::TXT,
            "MX" => DnsRecordType::MX,
            "NS" => DnsRecordType::NS,
            "SRV" => DnsRecordType::SRV,
            "CAA" => DnsRecordType::CAA,
            "PTR" => DnsRecordType::PTR,
            _ => return Vec::new(),
        };
        let name = Self::display_name(&rrset.subname);
        let fqdn = Self::fqdn(&rrset.subname, &rrset.domain);
        rrset
            .records
            .iter()
            .filter_map(|raw| {
                let content = Self::parse_content(record_type, raw)?;
                Some(DnsRecord {
                    id: Some(Self::record_id(
                        &rrset.subname,
                        &rrset.record_type,
                        &Self::canonical_value(&rrset.record_type, raw),
                    )),
                    zone: rrset.domain.clone(),
                    name: name.clone(),
                    fqdn: fqdn.clone(),
                    content,
                    ttl: rrset.ttl,
                    proxied: false,
                    metadata: HashMap::new(),
                })
            })
            .collect()
    }

    async fn remove_value(
        &self,
        domain: &str,
        subname: &str,
        record_type: &str,
        value: &str,
    ) -> Result<(), DnsError> {
        let canonical_value = Self::canonical_value(record_type, value);
        self.change_rrset(domain, subname, record_type, |existing| {
            let Some(rrset) = existing else {
                return Ok(RrsetChange::Keep(()));
            };
            let kept: Vec<String> = rrset
                .records
                .iter()
                .filter(|record| Self::canonical_value(record_type, record) != canonical_value)
                .cloned()
                .collect();
            if kept.len() == rrset.records.len() {
                return Err(DnsError::RecordNotFound(format!(
                    "{record_type} value at {}.{}",
                    subname, domain
                )));
            }
            Ok(RrsetChange::Write {
                records: kept,
                ttl: rrset.ttl,
                done: (),
            })
        })
        .await
    }

    /// The values of an RRset as an error message shows them: the first few,
    /// then how many more there are.
    fn describe_values(records: &[String]) -> String {
        const SHOWN: usize = 5;
        let mut described = records
            .iter()
            .take(SHOWN)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if records.len() > SHOWN {
            described.push_str(&format!(" and {} more", records.len() - SHOWN));
        }
        described
    }

    /// Whether `subname` is a name of Temps' ownership registry, where the
    /// TXT marker that says who manages a record lives. A registry name holds
    /// one marker: a second one next to it would make two installs each read
    /// the record as theirs.
    fn is_ownership_registry_name(subname: &str) -> bool {
        crate::ownership::parse_registry_record_name(&subname.to_ascii_lowercase()).is_some()
    }

    /// Adds one value to the (subname, type) RRset. A TXT value is added next
    /// to the values already there, which belong to whoever published them
    /// (ACME challenges of several orders share a name this way), except at
    /// an ownership registry name, where a marker is created only if there
    /// is none. Any other type is created only where the name has no value
    /// of that type yet: a second address or target would split the name's
    /// traffic.
    /// Adding a value the RRset already holds is a conflict, never a silent
    /// success: the returned ID would let a later delete remove a value temps
    /// did not create.
    async fn create_record_in_zone(
        &self,
        zone: &DeSecDomain,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        let subname = Self::to_subname(&request.name, &zone.name)?;
        let type_name = request
            .content
            .record_type()
            .to_string()
            .to_ascii_uppercase();
        let value = Self::format_content(&request.content);
        let canonical_value = Self::canonical_value(&type_name, &value);
        let holds_value = |records: &[String]| {
            records
                .iter()
                .any(|record| Self::canonical_value(&type_name, record) == canonical_value)
        };
        let already_present = || {
            DnsError::RecordConflict {
            domain: zone.name.clone(),
            name: Self::display_name(&subname),
            record_type: type_name.clone(),
            reason: "deSEC already holds this exact value at this name and type, and a create never claims a value it did not add".to_string(),
        }
        };
        let ownership_marker = type_name == "TXT" && Self::is_ownership_registry_name(&subname);
        // What stops this value from joining the ones the RRset holds.
        let conflict_with = |records: &[String]| {
            if holds_value(records) {
                return Some(already_present());
            }
            if ownership_marker && !records.is_empty() {
                // Also when it appeared between this create's read and its
                // write: deSEC then refuses the create, and the next read
                // finds the marker that won.
                return Some(DnsError::RecordConflict {
                    domain: zone.name.clone(),
                    name: Self::display_name(&subname),
                    record_type: type_name.clone(),
                    reason: "another ownership marker is already at this name, and a marker is created only where there is none: the record it covers is managed by whoever wrote that marker".to_string(),
                });
            }
            (type_name != "TXT" && !records.is_empty()).then(|| DnsError::RecordConflict {
                domain: zone.name.clone(),
                name: Self::display_name(&subname),
                record_type: type_name.clone(),
                reason: format!(
                    "deSEC already holds another value at this name and type ({}), and only TXT values share a name: a create never adds a second {type_name} value",
                    Self::describe_values(records)
                ),
            })
        };
        let ttl = self
            .change_rrset(&zone.name, &subname, &type_name, |existing| {
                let held = existing.map_or(&[][..], |rrset| rrset.records.as_slice());
                if let Some(conflict) = conflict_with(held) {
                    return Err(conflict);
                }
                let mut records = held.to_vec();
                records.push(value.clone());
                let ttl = match existing {
                    Some(rrset) => Self::kept_ttl(zone, rrset),
                    None => Self::requested_ttl(zone, request.ttl, None),
                };
                Ok(RrsetChange::Write {
                    records,
                    ttl,
                    done: ttl,
                })
            })
            .await?;
        Ok(DnsRecord {
            id: Some(Self::record_id(&subname, &type_name, &canonical_value)),
            zone: zone.name.clone(),
            name: Self::display_name(&subname),
            fqdn: Self::fqdn(&subname, &zone.name),
            content: request.content,
            ttl,
            proxied: false,
            metadata: HashMap::new(),
        })
    }

    /// The kind of policy a TXT value declares with its leading `v=` tag
    /// (`spf1`, `dkim1`, `dmarc1`, ...), lowercased. A name holds one policy
    /// of a kind: a second SPF or DMARC record makes receivers ignore both.
    fn txt_policy_kind(content: &str) -> Option<String> {
        let content = content.trim_start();
        let tagged = content
            .get(..2)
            .filter(|prefix| prefix.eq_ignore_ascii_case("v="))
            .and_then(|_| content.get(2..))?;
        let kind: String = tagged
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != ';')
            .collect();
        (!kind.is_empty()).then(|| kind.to_ascii_lowercase())
    }

    /// Whether `subname` is a DKIM selector (`<selector>._domainkey`, also
    /// under further labels). A selector publishes one key: verifiers that
    /// find two TXT records there fail the signature. The key record's `v=`
    /// tag is optional, so its kind cannot be read off its content.
    fn is_dkim_selector(subname: &str) -> bool {
        subname
            .split('.')
            .skip(1)
            .any(|label| label.eq_ignore_ascii_case("_domainkey"))
    }

    /// Sets a value by name and type, with no record ID to say which value
    /// it replaces. It therefore never drops a value it was not told to
    /// replace: see [`DnsProvider::set_record`] below for the rules.
    async fn set_record_in_zone(
        &self,
        zone: &DeSecDomain,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        let subname = Self::to_subname(&request.name, &zone.name)?;
        let record_type = request.content.record_type();
        let type_name = record_type.to_string().to_ascii_uppercase();
        let value = Self::format_content(&request.content);
        let canonical_value = Self::canonical_value(&type_name, &value);
        let policy_kind = match &request.content {
            DnsRecordContent::TXT { content } => Self::txt_policy_kind(content),
            _ => None,
        };
        let conflict = |reason: String| DnsError::RecordConflict {
            domain: zone.name.clone(),
            name: Self::display_name(&subname),
            record_type: type_name.clone(),
            reason,
        };
        // The single address or CNAME the name held when this set first read
        // it (`Some(None)`: it held none, or several). The caller decided to
        // replace that one; a different one found after a throttled or
        // refused write is someone else's and was never the caller's to drop.
        let mut first_read: Option<Option<String>> = None;
        let ttl = self
            .change_rrset(&zone.name, &subname, &type_name, |existing| {
                let routing_value = existing
                    .filter(|rrset| {
                        rrset.records.len() == 1
                            && matches!(
                                record_type,
                                DnsRecordType::A | DnsRecordType::AAAA | DnsRecordType::CNAME
                            )
                    })
                    .map(|rrset| Self::canonical_value(&type_name, &rrset.records[0]));
                let first_read = first_read.get_or_insert_with(|| routing_value.clone());
                let Some(rrset) = existing.filter(|rrset| !rrset.records.is_empty()) else {
                    let ttl = Self::requested_ttl(zone, request.ttl, None);
                    return Ok(RrsetChange::Write {
                        records: vec![value.clone()],
                        ttl,
                        done: ttl,
                    });
                };
                // The one address or CNAME of a name is the caller's to
                // change: managed records own exactly one per name and set
                // it here after their own ownership check.
                let sole_routing_value = rrset.records.len() == 1
                    && matches!(
                        record_type,
                        DnsRecordType::A | DnsRecordType::AAAA | DnsRecordType::CNAME
                    );
                if rrset
                    .records
                    .iter()
                    .any(|record| Self::canonical_value(&type_name, record) == canonical_value)
                {
                    // Already set. Only the TTL of a sole routing value is
                    // still the caller's to change; any other TTL belongs to
                    // values that are not.
                    let ttl = if sole_routing_value {
                        Self::requested_ttl(zone, request.ttl, Some(rrset.ttl))
                    } else {
                        rrset.ttl
                    };
                    if ttl == rrset.ttl {
                        return Ok(RrsetChange::Keep(ttl));
                    }
                    return Ok(RrsetChange::Write {
                        records: rrset.records.clone(),
                        ttl,
                        done: ttl,
                    });
                }
                if record_type == DnsRecordType::TXT {
                    if Self::is_ownership_registry_name(&subname) {
                        return Err(conflict(
                            "another ownership marker is already at this name; a marker is rewritten only by its record ID and never joined by a second one".to_string(),
                        ));
                    }
                    if Self::is_dkim_selector(&subname) {
                        return Err(conflict(format!(
                            "the DKIM selector already has a different TXT record ({}) and can hold only one key, whatever version tag either carries; it is replaced only by its record ID, so change or remove it at deSEC first",
                            Self::describe_values(&rrset.records)
                        )));
                    }
                    let same_kind = policy_kind.as_ref().and_then(|kind| {
                        rrset.records.iter().find(|record| {
                            Self::txt_policy_kind(&decode_txt_presentation(record)).as_ref()
                                == Some(kind)
                        })
                    });
                    if let Some(other) = same_kind {
                        return Err(conflict(format!(
                            "the name already has a different policy of the same kind ({other}) and can hold only one; it is replaced only by its record ID, so change or remove it at deSEC first"
                        )));
                    }
                    let mut records = rrset.records.clone();
                    records.push(value.clone());
                    let ttl = Self::kept_ttl(zone, rrset);
                    return Ok(RrsetChange::Write {
                        records,
                        ttl,
                        done: ttl,
                    });
                }
                if sole_routing_value {
                    if *first_read != routing_value {
                        return Err(conflict(format!(
                            "the value changed while this write waited for deSEC: the name held {} when it was read and holds {} now, which another writer set and this write does not replace",
                            first_read.as_deref().unwrap_or("no single value"),
                            Self::describe_values(&rrset.records)
                        )));
                    }
                    let ttl = Self::requested_ttl(zone, request.ttl, Some(rrset.ttl));
                    return Ok(RrsetChange::Write {
                        records: vec![value.clone()],
                        ttl,
                        done: ttl,
                    });
                }
                Err(conflict(format!(
                    "deSEC holds other values at this name and type ({}); a set without a record ID neither replaces nor joins them, so update the one to change by its ID or remove them at deSEC first",
                    Self::describe_values(&rrset.records)
                )))
            })
            .await?;
        Ok(DnsRecord {
            id: Some(Self::record_id(&subname, &type_name, &canonical_value)),
            zone: zone.name.clone(),
            name: Self::display_name(&subname),
            fqdn: Self::fqdn(&subname, &zone.name),
            content: request.content,
            ttl,
            proxied: false,
            metadata: HashMap::new(),
        })
    }
}

fn next_link(link_header: &str) -> Option<&str> {
    link_header.split(',').find_map(|link| {
        let (target, params) = link.split_once(';')?;
        if !params.contains("rel=\"next\"") && !params.contains("rel=next") {
            return None;
        }
        target.trim().strip_prefix('<')?.strip_suffix('>')
    })
}

#[async_trait]
impl DnsProvider for DeSecProvider {
    fn provider_type(&self) -> DnsProviderType {
        DnsProviderType::DeSec
    }

    fn capabilities(&self) -> DnsProviderCapabilities {
        DnsProviderCapabilities {
            a_record: true,
            aaaa_record: true,
            cname_record: true,
            txt_record: true,
            mx_record: true,
            ns_record: true,
            srv_record: true,
            caa_record: true,
            wildcard: true,
            ..Default::default()
        }
    }

    async fn test_connection(&self) -> Result<bool, DnsError> {
        Self::operation(async {
            // A rejected token is an error of its own: `Ok(false)` would be
            // reported as an unreachable provider. A 403 from deSEC is about
            // the token too, and "permission denied" would be answered with
            // a 403 of ours, which reads as the caller's access to Temps.
            match self.list_zones().await {
                Ok(_) => Ok(true),
                Err(DnsError::PermissionDenied(message)) => {
                    Err(DnsError::InvalidCredentials(message))
                }
                Err(error) => Err(error),
            }
        })
        .await
    }

    async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
        Self::operation(async {
            let url = self.endpoint(&["domains"])?;
            let domains: Vec<DeSecDomain> = self.list_all(url, "domain listing").await?;
            Ok(domains.into_iter().map(DeSecDomain::into_zone).collect())
        })
        .await
    }

    async fn get_zone(&self, domain: &str) -> Result<Option<DnsZone>, DnsError> {
        Self::operation(async {
            match self.resolve_zone(domain).await {
                Ok(zone) => Ok(Some(zone.into_zone())),
                Err(DnsError::ZoneNotFound(_)) => Ok(None),
                Err(error) => Err(error),
            }
        })
        .await
    }

    /// Shows that the zone is visible to the token, nothing more: every deSEC
    /// token reads every zone of its account, and token policies limit
    /// writes only, per record set. deSEC has no request that evaluates a
    /// policy without writing, so none is sent and write access stays
    /// unconfirmed until the first record change.
    async fn check_zone_access(&self, domain: &str) -> Result<(), DnsError> {
        Self::operation(async { self.resolve_zone(domain).await.map(|_| ()) }).await
    }

    fn zone_access_check_confirms_writes(&self) -> bool {
        false
    }

    async fn list_records(&self, domain: &str) -> Result<Vec<DnsRecord>, DnsError> {
        Self::operation(async {
            let zone = self.resolve_record_zone(domain).await?;
            let url = self.rrsets_endpoint(&zone.name)?;
            let rrsets: Vec<DeSecRrset> = self
                .list_all(url, &format!("RRset listing for zone {}", zone.name))
                .await?;
            Ok(rrsets.iter().flat_map(Self::convert_rrset).collect())
        })
        .await
    }

    async fn get_record(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Option<DnsRecord>, DnsError> {
        Self::operation(async {
            Ok(self
                .get_records(domain, name, record_type)
                .await?
                .into_iter()
                .next())
        })
        .await
    }

    async fn get_records(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Vec<DnsRecord>, DnsError> {
        Self::operation(async {
            let zone = self.resolve_record_zone(domain).await?;
            let subname = Self::to_subname(name, &zone.name)?;
            let type_name = record_type.to_string().to_ascii_uppercase();
            Ok(self
                .get_rrset(&zone.name, &subname, &type_name)
                .await?
                .map(|rrset| Self::convert_rrset(&rrset))
                .unwrap_or_default())
        })
        .await
    }

    async fn create_record(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        Self::operation(async {
            let zone = self.resolve_record_zone(domain).await?;
            self.create_record_in_zone(&zone, request).await
        })
        .await
    }

    async fn update_record(
        &self,
        domain: &str,
        record_id: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        Self::operation(async {
            let zone = self.resolve_record_zone(domain).await?;
            let (old_subname, old_type, old_value) = Self::parse_record_id(record_id)?;
            let new_subname = Self::to_subname(&request.name, &zone.name)?;
            let new_type = request
                .content
                .record_type()
                .to_string()
                .to_ascii_uppercase();
            let new_value = Self::format_content(&request.content);
            if old_subname != new_subname || old_type != new_type {
                // A destination that already holds the value is a conflict, so
                // the value rolled back below is always the one added here.
                let new_record = self.create_record_in_zone(&zone, request).await?;
                if let Err(remove_error) = self
                    .remove_value(&zone.name, &old_subname, &old_type, &old_value)
                    .await
                {
                    if let Err(rollback_error) = self
                        .remove_value(&zone.name, &new_subname, &new_type, &new_value)
                        .await
                    {
                        return Err(DnsError::ApiError(format!(
                            "Failed to remove old {old_type} value from '{old_subname}' in zone {}: {remove_error}; rollback of newly added {new_type} value at '{new_subname}' also failed: {rollback_error}",
                            zone.name
                        )));
                    }
                    return Err(remove_error);
                }
                return Ok(new_record);
            }
            let old_canonical = Self::canonical_value(&old_type, &old_value);
            let new_canonical = Self::canonical_value(&old_type, &new_value);
            let ttl = self
                .change_rrset(&zone.name, &old_subname, &old_type, |existing| {
                    let rrset = existing.ok_or_else(|| {
                        DnsError::RecordNotFound(format!(
                            "{old_type} RRset '{old_subname}' in zone {}",
                            zone.name
                        ))
                    })?;
                    let mut records = rrset.records.clone();
                    let old_index = records
                        .iter()
                        .position(|value| Self::canonical_value(&old_type, value) == old_canonical)
                        .ok_or_else(|| {
                            DnsError::RecordNotFound(format!(
                                "{old_type} record '{old_value}' at {old_subname}.{}",
                                zone.name
                            ))
                        })?;
                    // Taking over a value another record of the set already
                    // holds would hand back that record's ID, and with it the
                    // right to delete it.
                    if new_canonical != old_canonical
                        && records
                            .iter()
                            .any(|value| Self::canonical_value(&old_type, value) == new_canonical)
                    {
                        return Err(DnsError::RecordConflict {
                            domain: zone.name.clone(),
                            name: Self::display_name(&old_subname),
                            record_type: old_type.clone(),
                            reason: "another value in this deSEC record set already holds the requested content".to_string(),
                        });
                    }
                    records[old_index] = new_value.clone();
                    let ttl = if records.len() == 1 {
                        Self::requested_ttl(&zone, request.ttl, Some(rrset.ttl))
                    } else {
                        Self::kept_ttl(&zone, rrset)
                    };
                    Ok(RrsetChange::Write {
                        records,
                        ttl,
                        done: ttl,
                    })
                })
                .await?;
            Ok(DnsRecord {
                id: Some(Self::record_id(&old_subname, &old_type, &new_canonical)),
                zone: zone.name.clone(),
                name: Self::display_name(&old_subname),
                fqdn: Self::fqdn(&old_subname, &zone.name),
                content: request.content,
                ttl,
                proxied: false,
                metadata: HashMap::new(),
            })
        })
        .await
    }

    /// Sets a value by name and type. The trait's default updates whichever
    /// value `get_record` returns first, which in an RRset of several is
    /// someone else's as likely as not. Without a record ID this one never
    /// drops a value it was not told to replace:
    ///
    /// - the exact value is already there: success, nothing is written;
    /// - TXT: the value is added next to the ones there, unless one of them
    ///   is a different policy of the same kind (a second `v=spf1`), or the
    ///   name holds one record by its nature (a DKIM selector, an ownership
    ///   registry name) and has a different one, which is a conflict;
    /// - A, AAAA, CNAME: a single existing value is replaced, several are a
    ///   conflict;
    /// - any other type with other values there: a conflict naming them.
    ///
    /// A caller that means to replace a value passes its ID to
    /// `update_record`.
    async fn set_record(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        Self::operation(async {
            let zone = self.resolve_record_zone(domain).await?;
            self.set_record_in_zone(&zone, request).await
        })
        .await
    }

    async fn delete_record(&self, domain: &str, record_id: &str) -> Result<(), DnsError> {
        Self::operation(async {
            let zone = self.resolve_record_zone(domain).await?;
            let (subname, record_type, value) = Self::parse_record_id(record_id)?;
            self.remove_value(&zone.name, &subname, &record_type, &value)
                .await
        })
        .await
    }
}

#[cfg(test)]
mod tests;
