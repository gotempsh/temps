// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP client for Anthropic's own Messages endpoints.
//!
//! Nothing here translates: the caller's request body and its
//! `anthropic-version` / `anthropic-beta` headers are forwarded as written,
//! and Anthropic's reply comes back byte for byte, so Anthropic's SDKs and
//! Claude Code work unchanged against the gateway. Every call goes through
//! the hardened provider client (no redirects, public addresses only).

use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{HeaderName, HeaderValue};

use crate::error::AiGatewayError;
use crate::providers::ProviderHttpClient;

/// Sent when the caller names no API version, as Anthropic's SDKs do.
pub(crate) const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// A non-streaming Messages call, or a token count. Anthropic's SDKs give a
/// non-streaming request ten minutes before they time it out themselves.
pub(crate) const MESSAGES_REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// A streamed reply, from the request until its last event. Long agent turns
/// stream for many minutes; an hour bounds one that never ends.
pub(crate) const MESSAGES_STREAM_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Reply headers passed back to the caller. `request-id` is what Anthropic
/// support asks for; the retry hints drive the SDKs' own retries. Rate-limit
/// and organization headers describe the operator's account and stay here.
pub(crate) const FORWARDED_REPLY_HEADERS: [&str; 4] = [
    "request-id",
    "retry-after",
    "retry-after-ms",
    "x-should-retry",
];

/// Headers of a provider reply passed back to the caller.
pub type ReplyHeaders = Vec<(HeaderName, HeaderValue)>;

/// The `anthropic-version` and `anthropic-beta` values a request is sent with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnthropicHeaders {
    /// `None` sends [`DEFAULT_ANTHROPIC_VERSION`].
    pub version: Option<String>,
    /// Comma-separated beta names; `None` sends no `anthropic-beta` header.
    pub beta: Option<String>,
}

#[derive(Clone)]
pub struct AnthropicNativeClient {
    /// Non-streaming calls.
    client: ProviderHttpClient,
    /// Streamed replies, which need a longer overall deadline.
    stream_client: ProviderHttpClient,
    /// Whether callers must re-check base URLs against the outbound policy
    /// before sending. Only the loopback test client turns this off.
    enforce_url_policy: bool,
}

impl Default for AnthropicNativeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicNativeClient {
    pub fn new() -> Self {
        Self {
            client: ProviderHttpClient::new(MESSAGES_REQUEST_TIMEOUT),
            stream_client: ProviderHttpClient::new(MESSAGES_STREAM_TIMEOUT),
            enforce_url_policy: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            client: ProviderHttpClient::unrestricted_for_tests(),
            stream_client: ProviderHttpClient::unrestricted_for_tests(),
            enforce_url_policy: false,
        }
    }

    /// Whether base URLs must pass the outbound policy before use.
    pub(crate) fn enforces_url_policy(&self) -> bool {
        self.enforce_url_policy
    }

    /// `base_url` is the provider root (`https://api.anthropic.com`), as the
    /// Chat Completions adapter takes it; `path` is below `/v1`.
    fn url(base_url: &str, path: &str) -> String {
        format!("{}/v1/{}", base_url.trim_end_matches('/'), path)
    }

    /// POST `body` unchanged and return the raw response, for callers that
    /// either stream it or read it with a bound.
    pub async fn post(
        &self,
        base_url: &str,
        api_key: &str,
        path: &str,
        body: Bytes,
        headers: &AnthropicHeaders,
        stream: bool,
    ) -> Result<reqwest::Response, AiGatewayError> {
        let client = if stream {
            &self.stream_client
        } else {
            &self.client
        };
        let mut request = client
            .post(&Self::url(base_url, path))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                "anthropic-version",
                headers
                    .version
                    .as_deref()
                    .unwrap_or(DEFAULT_ANTHROPIC_VERSION),
            )
            .body(body);
        if let Some(beta) = headers.beta.as_deref() {
            request = request.header("anthropic-beta", beta);
        }
        // Anthropic API keys go in `x-api-key`. An empty key is a gateway
        // in front of Anthropic that authenticates some other way.
        if !api_key.is_empty() {
            request = request.header("x-api-key", api_key);
        }
        Ok(request.send().await?)
    }
}

/// The reply headers in [`FORWARDED_REPLY_HEADERS`] that `response` carries.
pub fn forwarded_reply_headers(response: &reqwest::Response) -> ReplyHeaders {
    FORWARDED_REPLY_HEADERS
        .iter()
        .filter_map(|name| {
            let value = response.headers().get(*name)?;
            Some((HeaderName::from_static(name), value.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string, header, headers, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    #[tokio::test]
    async fn forwards_the_body_and_anthropic_headers_with_the_stored_key() {
        let server = MockServer::start().await;
        let body = r#"{"model":"claude-opus-5-5","max_tokens":16,"system":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}],"messages":[]}"#;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "stored-key"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(headers(
                "anthropic-beta",
                vec!["a-2026-01-01", "b-2026-02-02"],
            ))
            .and(header("content-type", "application/json"))
            .and(body_string(body))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("request-id", "req_test")
                    .insert_header("anthropic-organization-id", "org-operator")
                    .set_body_string("{}"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let response = AnthropicNativeClient::for_test()
            .post(
                &format!("{}/", server.uri()),
                "stored-key",
                "messages",
                Bytes::from_static(body.as_bytes()),
                &AnthropicHeaders {
                    version: None,
                    beta: Some("a-2026-01-01,b-2026-02-02".into()),
                },
                false,
            )
            .await
            .unwrap();

        let forwarded = forwarded_reply_headers(&response);
        assert_eq!(forwarded.len(), 1, "{forwarded:?}");
        assert_eq!(forwarded[0].0, "request-id");
        assert_eq!(forwarded[0].1, "req_test");
    }

    #[tokio::test]
    async fn an_empty_key_and_no_beta_send_neither_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages/count_tokens"))
            .and(header("anthropic-version", "2026-10-21"))
            .respond_with(|request: &Request| {
                let leaked = request.headers.contains_key("x-api-key")
                    || request.headers.contains_key("anthropic-beta")
                    || request.headers.contains_key("authorization");
                ResponseTemplate::new(if leaked { 500 } else { 200 })
            })
            .expect(1)
            .mount(&server)
            .await;

        let response = AnthropicNativeClient::for_test()
            .post(
                &server.uri(),
                "",
                "messages/count_tokens",
                Bytes::from_static(b"{}"),
                &AnthropicHeaders {
                    version: Some("2026-10-21".into()),
                    beta: None,
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
}
