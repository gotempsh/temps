// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::pin::Pin;
use std::time::Duration;
use tokio_stream::Stream;

use crate::error::AiGatewayError;
use crate::providers::openai_responses::{self, ReasoningContextCache, ResponsesStreamTranslator};
use crate::providers::{
    with_bearer, AiProvider, ProviderCapability, ProviderHttpClient, ProviderInfo,
};
use crate::types::{
    ChatCompletionRequest, ChatCompletionResponse, EmbeddingRequest, EmbeddingResponse, ModelInfo,
};

const MAX_RESPONSES_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESPONSES_SSE_EVENT_BYTES: usize = 1024 * 1024;

/// A provider adapter for any OpenAI API-compatible service.
/// OpenAI, xAI, OpenRouter, and any compatible endpoint reuse this
/// implementation — only the `ProviderInfo` and model list differ.
pub struct OpenAiCompatProvider {
    info: ProviderInfo,
    models: Vec<ModelInfo>,
    client: ProviderHttpClient,
    reasoning_cache: ReasoningContextCache,
}

impl OpenAiCompatProvider {
    pub fn new(info: ProviderInfo, models: Vec<ModelInfo>) -> Self {
        let client = ProviderHttpClient::new(Duration::from_secs(300));

        Self {
            info,
            models,
            client,
            reasoning_cache: openai_responses::new_reasoning_context_cache(),
        }
    }

    fn resolve_base_url(&self, base_url: Option<&str>) -> String {
        base_url
            .unwrap_or(self.info.default_base_url)
            .trim_end_matches('/')
            .to_string()
    }

    fn uses_responses_api(&self, model: &str) -> bool {
        crate::services::provider_capabilities::uses_openai_responses_api(self.info.id, model)
    }

    fn reasoning_cache_namespace(&self, api_key: &str, base_url: Option<&str>) -> String {
        let mut digest = Sha256::new();
        digest.update(self.info.id.as_bytes());
        digest.update([0]);
        digest.update(self.resolve_base_url(base_url).as_bytes());
        digest.update([0]);
        digest.update(api_key.as_bytes());
        hex::encode(digest.finalize())
    }

    async fn responses_completion(
        &self,
        api_key: &str,
        base_url: Option<&str>,
        request: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, AiGatewayError> {
        let url = format!("{}/responses", self.resolve_base_url(base_url));
        let mut req = request.clone();
        req.stream = false;
        sanitize_openai_request(&mut req);
        let cache_namespace = self.reasoning_cache_namespace(api_key, base_url);
        let body =
            openai_responses::build_request(&req, &self.reasoning_cache, &cache_namespace, false)
                .await?;
        let response = with_bearer(self.client.post(&url), api_key)
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = read_limited_responses_body(response, &request.model)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|_| "Failed to read bounded response body".to_string());
            return Err(AiGatewayError::UpstreamError {
                model: request.model.clone(),
                status: status.as_u16(),
                message: body,
            });
        }
        let response_body = read_limited_responses_body(response, &request.model).await?;
        let payload =
            serde_json::from_slice::<serde_json::Value>(&response_body).map_err(|error| {
                AiGatewayError::UpstreamMalformedResponse {
                    provider: self.info.id.to_string(),
                    reason: format!("Failed to parse Responses result: {error}"),
                }
            })?;
        openai_responses::translate_response(payload, &self.reasoning_cache, &cache_namespace).await
    }

    async fn responses_completion_stream(
        &self,
        api_key: &str,
        base_url: Option<&str>,
        request: &ChatCompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes, AiGatewayError>> + Send>>, AiGatewayError>
    {
        let url = format!("{}/responses", self.resolve_base_url(base_url));
        let mut req = request.clone();
        req.stream = true;
        sanitize_openai_request(&mut req);
        let cache_namespace = self.reasoning_cache_namespace(api_key, base_url);
        let body =
            openai_responses::build_request(&req, &self.reasoning_cache, &cache_namespace, true)
                .await?;
        let response = with_bearer(self.client.post(&url), api_key)
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = read_limited_responses_body(response, &request.model)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|_| "Failed to read bounded response body".to_string());
            return Err(AiGatewayError::UpstreamError {
                model: request.model.clone(),
                status: status.as_u16(),
                message: body,
            });
        }

        let mut upstream = response.bytes_stream();
        let cache = self.reasoning_cache.clone();
        let cache_namespace_for_stream = cache_namespace;
        let model = request.model.clone();
        let translated = async_stream::try_stream! {
            let mut buffer = Vec::new();
            let mut translator = ResponsesStreamTranslator::default();
            let mut terminal = false;
            while let Some(chunk) = upstream.next().await {
                let chunk = chunk.map_err(|error| AiGatewayError::StreamError {
                    model: model.clone(),
                    reason: error.to_string(),
                })?;
                buffer.extend_from_slice(&chunk);
                if buffer.len() > MAX_RESPONSES_SSE_EVENT_BYTES {
                    Err(AiGatewayError::StreamError {
                        model: model.clone(),
                        reason: "OpenAI Responses SSE event exceeds byte limit".to_string(),
                    })?;
                }
                while let Some(raw_event) = take_sse_event(&mut buffer) {
                    let Some(event) = parse_responses_sse_event(&raw_event)? else {
                        continue;
                    };
                    let translated_event = translator.translate(&event)?;
                    if let Some((call_mappings, reasoning)) = translated_event.reasoning_context {
                        for (gateway_call_id, upstream_call_id) in call_mappings {
                            cache
                                .insert(
                                    openai_responses::reasoning_cache_key(
                                        &cache_namespace_for_stream,
                                        &gateway_call_id,
                                    ),
                                    std::sync::Arc::new(openai_responses::ReasoningContext {
                                        upstream_call_id,
                                        items: reasoning.clone(),
                                    }),
                                )
                                .await;
                        }
                    }
                    terminal |= translated_event.terminal;
                    for frame in translated_event.frames {
                        yield frame;
                    }
                }
            }
            if !buffer.is_empty() {
                if let Some(event) = parse_responses_sse_event(&buffer)? {
                    let translated_event = translator.translate(&event)?;
                    if let Some((call_mappings, reasoning)) = translated_event.reasoning_context {
                        for (gateway_call_id, upstream_call_id) in call_mappings {
                            cache
                                .insert(
                                    openai_responses::reasoning_cache_key(
                                        &cache_namespace_for_stream,
                                        &gateway_call_id,
                                    ),
                                    std::sync::Arc::new(openai_responses::ReasoningContext {
                                        upstream_call_id,
                                        items: reasoning.clone(),
                                    }),
                                )
                                .await;
                        }
                    }
                    terminal |= translated_event.terminal;
                    for frame in translated_event.frames {
                        yield frame;
                    }
                }
            }
            if !terminal {
                Err(AiGatewayError::StreamError {
                    model,
                    reason: "OpenAI Responses stream ended before a terminal event".to_string(),
                })?;
            }
        };
        Ok(Box::pin(translated))
    }

    pub fn openai() -> Self {
        Self::new(
            ProviderInfo {
                id: "openai",
                display_name: "OpenAI",
                default_base_url: "https://api.openai.com/v1",
                capabilities: &[
                    ProviderCapability::ChatCompletion,
                    ProviderCapability::ChatCompletionStreaming,
                    ProviderCapability::Embeddings,
                    ProviderCapability::ToolUse,
                    ProviderCapability::Vision,
                    ProviderCapability::JsonMode,
                ],
            },
            vec![
                // Bootstrap fallback only: a key's live catalog (discovered
                // from /models) replaces this list once it is refreshed.
                model("gpt-6.2-sol", "openai"),
                model("gpt-6.2-astra", "openai"),
                model("gpt-6.1-sol", "openai"),
                model("gpt-6.1-terra", "openai"),
                model("gpt-6-luna", "openai"),
                model("gpt-6-astra", "openai"),
                model("gpt-5.6-sol", "openai"),
                model("gpt-5.6-terra", "openai"),
                model("gpt-5.6-luna", "openai"),
                model("gpt-5.4", "openai"),
                model("gpt-5.4-mini", "openai"),
                model("gpt-5.4-pro", "openai"),
                // Embeddings
                model("text-embedding-3-small", "openai"),
                model("text-embedding-3-large", "openai"),
            ],
        )
    }

    pub fn xai() -> Self {
        Self::new(
            ProviderInfo {
                id: "xai",
                display_name: "xAI",
                default_base_url: "https://api.x.ai/v1",
                capabilities: &[
                    ProviderCapability::ChatCompletion,
                    ProviderCapability::ChatCompletionStreaming,
                    ProviderCapability::ToolUse,
                ],
            },
            vec![
                model("grok-4.7", "xai"),
                model("grok-4.6", "xai"),
                model("grok-4.5", "xai"),
                model("grok-4.3", "xai"),
                model("grok-build-0.1", "xai"),
            ],
        )
    }

    /// OpenRouter aggregates many upstream vendors behind one OpenAI-compatible
    /// endpoint. Model ids are always `vendor/model` (e.g. "openai/gpt-4o"),
    /// which is what `route_model_to_provider` uses to route here. The list
    /// below is only a bootstrap fallback shown before a key's live catalog
    /// has been discovered — OpenRouter's actual catalog has hundreds of
    /// models and changes continuously.
    pub fn openrouter() -> Self {
        Self::new(
            ProviderInfo {
                id: "openrouter",
                display_name: "OpenRouter",
                default_base_url: "https://openrouter.ai/api/v1",
                capabilities: &[
                    ProviderCapability::ChatCompletion,
                    ProviderCapability::ChatCompletionStreaming,
                    ProviderCapability::ToolUse,
                    ProviderCapability::Vision,
                    ProviderCapability::JsonMode,
                ],
            },
            vec![
                model("anthropic/claude-sonnet-5.5", "anthropic"),
                model("anthropic/claude-opus-5.5", "anthropic"),
                model("anthropic/claude-haiku-5.5", "anthropic"),
                model("openai/gpt-6.2-sol", "openai"),
                model("openai/gpt-6-luna", "openai"),
                model("google/gemini-4-hydrogen", "google"),
                model("x-ai/grok-4.7", "x-ai"),
                model("deepseek/deepseek-v4-pro", "deepseek"),
                model("deepseek/deepseek-v4.1-flash", "deepseek"),
                model("meta-llama/llama-3.3-70b-instruct", "meta-llama"),
            ],
        )
    }
}

impl OpenAiCompatProvider {
    /// A self-hosted OpenAI-compatible server (MLX, vLLM, llama.cpp,
    /// LM Studio, Ollama's OpenAI API). There is no default endpoint -- the
    /// key's base URL is required -- and no static model list: models come
    /// only from the server's own `/models` listing.
    pub fn openai_compatible() -> Self {
        Self::new(
            ProviderInfo {
                id: crate::self_hosted::OPENAI_COMPATIBLE,
                display_name: "OpenAI-compatible",
                default_base_url: "",
                capabilities: &[
                    ProviderCapability::ChatCompletion,
                    ProviderCapability::ChatCompletionStreaming,
                    ProviderCapability::Embeddings,
                    ProviderCapability::ToolUse,
                ],
            },
            Vec::new(),
        )
    }
}

fn model(id: &str, owned_by: &str) -> ModelInfo {
    ModelInfo {
        id: id.to_string(),
        object: "model".to_string(),
        owned_by: owned_by.to_string(),
    }
}

#[async_trait]
impl AiProvider for OpenAiCompatProvider {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    fn supports_model(&self, model: &str) -> bool {
        // A self-hosted server serves whatever it lists; routing to it is
        // decided by the configured catalog, never by the name.
        if crate::self_hosted::is_self_hosted(self.info.id) {
            return !model.is_empty();
        }
        let model_lower = model.to_lowercase();
        self.models
            .iter()
            .any(|m| model_lower.starts_with(m.id.to_lowercase().split('-').next().unwrap_or("")))
            || crate::providers::route_model_to_provider(model)
                .map(|p| p == self.info.id)
                .unwrap_or(false)
    }

    fn available_models(&self) -> Vec<ModelInfo> {
        self.models.clone()
    }

    async fn chat_completion(
        &self,
        api_key: &str,
        base_url: Option<&str>,
        request: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, AiGatewayError> {
        if self.uses_responses_api(&request.model) {
            return self.responses_completion(api_key, base_url, request).await;
        }
        let url = format!("{}/chat/completions", self.resolve_base_url(base_url));

        // For OpenAI-compatible providers, pass the request as-is (minus stream flag)
        let mut req = request.clone();
        req.stream = false;

        // Sanitize request for OpenAI model compatibility
        if self.info.id == "openai" {
            sanitize_openai_request(&mut req);
        }
        if super::prompt_cache::uses_explicit_prompt_cache(self.info.id, &req.model) {
            super::prompt_cache::mark_cache_breakpoints(&mut req.messages);
        }

        let response = with_bearer(self.client.post(&url), api_key)
            .json(&req)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read response body".to_string());
            return Err(AiGatewayError::UpstreamError {
                model: request.model.clone(),
                status: status.as_u16(),
                message: body,
            });
        }

        let completion: ChatCompletionResponse = response
            .json()
            .await
            .map_err(|e| crate::error::response_body_error(self.info.id, "response", e))?;

        Ok(completion)
    }

    async fn chat_completion_stream(
        &self,
        api_key: &str,
        base_url: Option<&str>,
        request: &ChatCompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes, AiGatewayError>> + Send>>, AiGatewayError>
    {
        if self.uses_responses_api(&request.model) {
            return self
                .responses_completion_stream(api_key, base_url, request)
                .await;
        }
        let url = format!("{}/chat/completions", self.resolve_base_url(base_url));

        let mut req = request.clone();
        req.stream = true;

        if self.info.id == "openai" {
            sanitize_openai_request(&mut req);
        }
        if super::prompt_cache::uses_explicit_prompt_cache(self.info.id, &req.model) {
            super::prompt_cache::mark_cache_breakpoints(&mut req.messages);
        }

        request_stream_usage(&mut req);

        let response = with_bearer(self.client.post(&url), api_key)
            .json(&req)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read response body".to_string());
            return Err(AiGatewayError::UpstreamError {
                model: request.model.clone(),
                status: status.as_u16(),
                message: body,
            });
        }

        // Stream bytes directly from upstream — already in OpenAI SSE format
        let stream = response.bytes_stream();
        let model = request.model.clone();

        let mapped = tokio_stream::StreamExt::map(stream, move |result| {
            result.map_err(|e| AiGatewayError::StreamError {
                model: model.clone(),
                reason: e.to_string(),
            })
        });

        Ok(Box::pin(mapped))
    }

    async fn embeddings(
        &self,
        api_key: &str,
        base_url: Option<&str>,
        request: &EmbeddingRequest,
    ) -> Result<EmbeddingResponse, AiGatewayError> {
        if !self
            .info
            .capabilities
            .contains(&ProviderCapability::Embeddings)
        {
            return Err(AiGatewayError::ModelNotFound {
                model: request.model.clone(),
            });
        }

        let url = format!("{}/embeddings", self.resolve_base_url(base_url));

        let response = with_bearer(self.client.post(&url), api_key)
            .json(request)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read response body".to_string());
            return Err(AiGatewayError::UpstreamError {
                model: request.model.clone(),
                status: status.as_u16(),
                message: body,
            });
        }

        let embedding: EmbeddingResponse = response.json().await.map_err(|e| {
            crate::error::response_body_error(self.info.id, "embedding response", e)
        })?;

        Ok(embedding)
    }
}

/// Returns true if the model only accepts OpenAI's default sampling settings.
///
/// GPT-5 and later models use the same reasoning controls as the o-series and
/// reject custom `temperature` values (including the low temperature used by
/// structured-output requests).
fn uses_default_sampling(model: &str) -> bool {
    let m = model.to_lowercase();
    if m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") {
        return true;
    }
    m.strip_prefix("gpt-")
        .and_then(|rest| rest.split(['.', '-']).next())
        .and_then(|major| major.parse::<u16>().ok())
        .is_some_and(|major| major >= 5)
}

/// Ask for token counts in the final chunk, whatever the caller asked for:
/// they are what the request is accounted with. Other stream options are kept.
fn request_stream_usage(req: &mut ChatCompletionRequest) {
    let options = req
        .extra
        .get_or_insert_with(Default::default)
        .entry("stream_options")
        .or_insert_with(|| serde_json::json!({}));
    if !options.is_object() {
        *options = serde_json::json!({});
    }
    options["include_usage"] = serde_json::Value::Bool(true);
}

/// Sanitize a chat completion request for OpenAI API compatibility.
///
/// - All OpenAI models: rewrite `max_tokens` → `max_completion_tokens`
/// - Reasoning models (GPT-5, o1, o3, o4-mini, etc.): strip unsupported
///   parameters (`temperature`, `top_p`, `frequency_penalty`, `presence_penalty`)
fn sanitize_openai_request(req: &mut ChatCompletionRequest) {
    // Rewrite max_tokens → max_completion_tokens for all OpenAI models
    if let Some(value) = req.max_tokens.take() {
        let extra = req.extra.get_or_insert_with(Default::default);
        extra
            .entry("max_completion_tokens")
            .or_insert_with(|| serde_json::json!(value));
    }

    // O-series models reject sampling parameters
    if uses_default_sampling(&req.model) {
        req.temperature = None;
        req.top_p = None;
        req.frequency_penalty = None;
        req.presence_penalty = None;
    }
}

async fn read_limited_responses_body(
    response: reqwest::Response,
    model: &str,
) -> Result<Vec<u8>, AiGatewayError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSES_BODY_BYTES as u64)
    {
        return Err(AiGatewayError::StreamError {
            model: model.to_string(),
            reason: "OpenAI Responses body exceeds byte limit".to_string(),
        });
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| AiGatewayError::StreamError {
            model: model.to_string(),
            reason: error.to_string(),
        })?;
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSES_BODY_BYTES {
            return Err(AiGatewayError::StreamError {
                model: model.to_string(),
                reason: "OpenAI Responses body exceeds byte limit".to_string(),
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn take_sse_event(buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
    let crlf_boundary = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| (index, 4));
    let lf_boundary = buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|index| (index, 2));
    let boundary = match (crlf_boundary, lf_boundary) {
        (Some(crlf), Some(lf)) => Some(if crlf.0 <= lf.0 { crlf } else { lf }),
        (Some(boundary), None) | (None, Some(boundary)) => Some(boundary),
        (None, None) => None,
    }?;
    let event = buffer[..boundary.0].to_vec();
    buffer.drain(..boundary.0 + boundary.1);
    Some(event)
}

fn parse_responses_sse_event(raw: &[u8]) -> Result<Option<serde_json::Value>, AiGatewayError> {
    if raw.len() > MAX_RESPONSES_SSE_EVENT_BYTES {
        return Err(AiGatewayError::TranslationError {
            provider: "openai".to_string(),
            reason: "Responses stream event exceeds byte limit".to_string(),
        });
    }
    let text = std::str::from_utf8(raw).map_err(|error| AiGatewayError::TranslationError {
        provider: "openai".to_string(),
        reason: format!("Responses stream contained invalid UTF-8: {error}"),
    })?;
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() || data == "[DONE]" {
        return Ok(None);
    }
    serde_json::from_str(&data)
        .map(Some)
        .map_err(|error| AiGatewayError::TranslationError {
            provider: "openai".to_string(),
            reason: format!("Failed to parse Responses stream event: {error}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_openai_provider_info() {
        let provider = OpenAiCompatProvider::openai();
        assert_eq!(provider.info().id, "openai");
        assert_eq!(
            provider.info().default_base_url,
            "https://api.openai.com/v1"
        );
        assert!(provider
            .info()
            .capabilities
            .contains(&ProviderCapability::ChatCompletion));
        assert!(provider
            .info()
            .capabilities
            .contains(&ProviderCapability::Embeddings));
    }

    #[test]
    fn test_xai_provider_info() {
        let provider = OpenAiCompatProvider::xai();
        assert_eq!(provider.info().id, "xai");
        assert!(!provider
            .info()
            .capabilities
            .contains(&ProviderCapability::Embeddings));
    }

    #[test]
    fn test_openai_supports_model() {
        let provider = OpenAiCompatProvider::openai();
        assert!(provider.supports_model("gpt-4o"));
        assert!(provider.supports_model("gpt-4o-mini"));
        assert!(!provider.supports_model("claude-sonnet-4-6"));
    }

    #[test]
    fn test_xai_supports_model() {
        let provider = OpenAiCompatProvider::xai();
        assert!(provider.supports_model("grok-3"));
        assert!(!provider.supports_model("gpt-4o"));
    }

    #[test]
    fn self_hosted_provider_accepts_arbitrary_model_ids_and_has_no_defaults() {
        let provider = OpenAiCompatProvider::openai_compatible();
        assert_eq!(provider.info().id, "openai_compatible");
        assert_eq!(provider.info().default_base_url, "");
        assert!(provider.available_models().is_empty());
        assert!(provider.supports_model("mlx-community/Some-Model-4bit"));
        assert!(provider.supports_model("llama3.2:3b"));
        assert!(!provider.supports_model(""));
    }

    #[test]
    fn test_openrouter_provider_info() {
        let provider = OpenAiCompatProvider::openrouter();
        assert_eq!(provider.info().id, "openrouter");
        assert_eq!(
            provider.info().default_base_url,
            "https://openrouter.ai/api/v1"
        );
        assert!(!provider
            .info()
            .capabilities
            .contains(&ProviderCapability::Embeddings));
    }

    #[test]
    fn test_openrouter_supports_model() {
        let provider = OpenAiCompatProvider::openrouter();
        assert!(provider.supports_model("openai/gpt-4o"));
        assert!(provider.supports_model("meta-llama/llama-3.3-70b-instruct"));
        assert!(!provider.supports_model("gpt-4o"));
    }

    #[test]
    fn test_resolve_base_url() {
        let provider = OpenAiCompatProvider::openai();
        assert_eq!(provider.resolve_base_url(None), "https://api.openai.com/v1");
        assert_eq!(
            provider.resolve_base_url(Some("https://custom.endpoint.com/v1/")),
            "https://custom.endpoint.com/v1"
        );
    }

    #[test]
    fn test_available_models() {
        let provider = OpenAiCompatProvider::openai();
        let models = provider.available_models();
        assert!(!models.is_empty());
        assert!(models.iter().any(|m| m.id == "gpt-6.2-sol"));
        assert!(models.iter().any(|m| m.id == "gpt-6.2-astra"));
        // Shut-down models are no longer offered to a key before discovery.
        assert!(!models.iter().any(|m| m.id == "gpt-4o"));
        assert!(models.iter().all(|m| m.owned_by == "openai"));
    }

    fn test_request(model: &str) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: model.to_string(),
            messages: vec![],
            stream: false,
            temperature: None,
            max_tokens: None,
            top_p: None,
            stop: None,
            n: None,
            tools: None,
            tool_choice: None,
            response_format: None,
            frequency_penalty: None,
            presence_penalty: None,
            seed: None,
            user: None,
            extra: None,
        }
    }

    #[test]
    fn test_sanitize_rewrites_max_tokens() {
        let mut req = test_request("gpt-5-nano");
        req.max_tokens = Some(500);

        sanitize_openai_request(&mut req);

        assert!(req.max_tokens.is_none());
        let extra = req.extra.as_ref().unwrap();
        assert_eq!(
            extra.get("max_completion_tokens").unwrap(),
            &serde_json::json!(500)
        );

        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("max_completion_tokens"));
        assert!(!json.contains("\"max_tokens\""));
    }

    #[test]
    fn test_sanitize_noop_when_no_max_tokens() {
        let mut req = test_request("gpt-5-nano");

        sanitize_openai_request(&mut req);

        assert!(req.max_tokens.is_none());
        assert!(req.extra.is_none());
    }

    /// A caller cannot turn off the token counts its request is accounted with.
    #[test]
    fn stream_usage_is_always_requested() {
        for (sent, expected) in [
            (None, serde_json::json!({"include_usage": true})),
            (
                Some(serde_json::json!({"include_usage": false, "include_obfuscation": false})),
                serde_json::json!({"include_usage": true, "include_obfuscation": false}),
            ),
            (
                Some(serde_json::Value::Null),
                serde_json::json!({"include_usage": true}),
            ),
            (
                Some(serde_json::json!("off")),
                serde_json::json!({"include_usage": true}),
            ),
        ] {
            let mut body = serde_json::json!({
                "model": "gpt-4o",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            });
            if let Some(sent) = sent {
                body["stream_options"] = sent;
            }
            let mut req: ChatCompletionRequest = serde_json::from_value(body).unwrap();
            request_stream_usage(&mut req);
            let forwarded = serde_json::to_value(&req).unwrap();
            assert_eq!(forwarded["stream_options"], expected);
        }
    }

    #[test]
    fn test_sanitize_preserves_existing_max_completion_tokens() {
        let mut extra = serde_json::Map::new();
        extra.insert("max_completion_tokens".to_string(), serde_json::json!(1000));

        let mut req = test_request("gpt-5-nano");
        req.max_tokens = Some(500);
        req.extra = Some(extra);

        sanitize_openai_request(&mut req);

        assert!(req.max_tokens.is_none());
        assert_eq!(
            req.extra
                .as_ref()
                .unwrap()
                .get("max_completion_tokens")
                .unwrap(),
            &serde_json::json!(1000)
        );
    }

    #[test]
    fn test_sanitize_strips_sampling_params_for_o_series() {
        let mut req = test_request("o3");
        req.temperature = Some(0.7);
        req.top_p = Some(0.9);
        req.frequency_penalty = Some(0.5);
        req.presence_penalty = Some(0.3);
        req.max_tokens = Some(500);

        sanitize_openai_request(&mut req);

        assert!(req.temperature.is_none());
        assert!(req.top_p.is_none());
        assert!(req.frequency_penalty.is_none());
        assert!(req.presence_penalty.is_none());
        assert!(req.max_tokens.is_none());
        assert_eq!(
            req.extra
                .as_ref()
                .unwrap()
                .get("max_completion_tokens")
                .unwrap(),
            &serde_json::json!(500)
        );
    }

    #[test]
    fn test_sanitize_preserves_luna_reasoning_for_responses_api() {
        let mut req = test_request("gpt-5.6-luna");
        req.tools = Some(vec![serde_json::json!({
            "type": "function",
            "function": {
                "name": "lookup",
                "parameters": {"type": "object"}
            }
        })]);
        req.extra = Some(serde_json::Map::from_iter([(
            "reasoning_effort".to_string(),
            serde_json::json!("medium"),
        )]));

        sanitize_openai_request(&mut req);

        assert_eq!(
            req.extra
                .as_ref()
                .and_then(|extra| extra.get("reasoning_effort")),
            Some(&serde_json::json!("medium"))
        );
    }

    #[test]
    fn responses_sse_parser_handles_fragmented_crlf_frames() {
        let mut buffer = b"event: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\r\n".to_vec();
        assert!(take_sse_event(&mut buffer).is_none());
        buffer.extend_from_slice(b"\r\n");
        let raw = take_sse_event(&mut buffer).expect("complete SSE event");
        let event = parse_responses_sse_event(&raw)
            .expect("valid event")
            .expect("JSON data event");
        assert_eq!(event["delta"], "Hi");
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_sanitize_strips_sampling_params_for_o4_mini() {
        let mut req = test_request("o4-mini");
        req.temperature = Some(0.5);
        req.top_p = Some(0.8);

        sanitize_openai_request(&mut req);

        assert!(req.temperature.is_none());
        assert!(req.top_p.is_none());
    }

    #[test]
    fn test_sanitize_strips_sampling_params_for_gpt5() {
        let mut req = test_request("gpt-5-nano");
        req.temperature = Some(0.7);
        req.top_p = Some(0.9);
        req.frequency_penalty = Some(0.5);
        req.presence_penalty = Some(0.3);

        sanitize_openai_request(&mut req);

        assert!(req.temperature.is_none());
        assert!(req.top_p.is_none());
        assert!(req.frequency_penalty.is_none());
        assert!(req.presence_penalty.is_none());
    }

    #[test]
    fn test_uses_default_sampling() {
        assert!(uses_default_sampling("o3"));
        assert!(uses_default_sampling("o3-pro"));
        assert!(uses_default_sampling("o3-mini"));
        assert!(uses_default_sampling("o4-mini"));
        assert!(uses_default_sampling("o1-preview"));
        assert!(uses_default_sampling("gpt-5-nano"));
        assert!(uses_default_sampling("gpt-5.6"));
        assert!(uses_default_sampling("gpt-6.2-sol"));
        assert!(uses_default_sampling("gpt-6-luna"));
        assert!(!uses_default_sampling("gpt-4o"));
        assert!(!uses_default_sampling("gpt-4.1"));
        assert!(!uses_default_sampling("grok-3"));
    }

    // -------------------------------------------------------------------------
    // OpenRouter — integration tests against a local mock HTTP server
    // (wiremock). OpenRouter has no dedicated test double, but its API is a
    // plain OpenAI-compatible endpoint, so a generic mock exercises the real
    // request/response wire format: auth header, path, JSON shape, SSE
    // framing, and upstream error propagation.
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn test_openrouter_chat_completion_via_mock_server() {
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("authorization", "Bearer test-openrouter-key"))
            .and(body_partial_json(serde_json::json!({
                "model": "openai/gpt-4o-mini",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "gen-mock-1",
                "object": "chat.completion",
                "created": 1_700_000_000i64,
                "model": "openai/gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "mock reply" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 },
            })))
            .expect(1)
            .mount(&server)
            .await;

        let provider = OpenAiCompatProvider::openrouter();
        let request = test_request("openai/gpt-4o-mini");

        let response = provider
            .chat_completion("test-openrouter-key", Some(&server.uri()), &request)
            .await
            .expect("mock server call should succeed");

        assert_eq!(response.model, "openai/gpt-4o-mini");
        assert_eq!(
            response.choices[0]
                .message
                .content
                .as_ref()
                .and_then(|content| content.as_text()),
            Some("mock reply")
        );
        assert_eq!(response.usage.as_ref().unwrap().total_tokens, 7);
    }

    #[tokio::test]
    async fn test_openrouter_chat_completion_stream_via_mock_server() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let sse_body = concat!(
            "data: {\"id\":\"gen-mock-1\",\"object\":\"chat.completion.chunk\",",
            "\"created\":1700000000,\"model\":\"openai/gpt-4o-mini\",\"choices\":",
            "[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"mock\"},",
            "\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"gen-mock-1\",\"object\":\"chat.completion.chunk\",",
            "\"created\":1700000000,\"model\":\"openai/gpt-4o-mini\",\"choices\":",
            "[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_raw(sse_body, "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = OpenAiCompatProvider::openrouter();
        let request = test_request("openai/gpt-4o-mini");

        let mut stream = provider
            .chat_completion_stream("test-openrouter-key", Some(&server.uri()), &request)
            .await
            .expect("mock stream call should succeed");

        let mut collected = Vec::new();
        while let Some(chunk) = stream.next().await {
            collected.extend_from_slice(&chunk.expect("stream chunk should not error"));
        }
        let text = String::from_utf8(collected).expect("stream body should be valid UTF-8");

        assert!(text.contains("mock"));
        assert!(text.contains("[DONE]"));
    }

    #[tokio::test]
    async fn test_openrouter_chat_completion_upstream_error_via_mock_server() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_json(serde_json::json!({
                "error": { "message": "Rate limit exceeded", "type": "rate_limit_error" },
            })))
            .expect(1)
            .mount(&server)
            .await;

        let provider = OpenAiCompatProvider::openrouter();
        let request = test_request("openai/gpt-4o-mini");

        let error = provider
            .chat_completion("test-openrouter-key", Some(&server.uri()), &request)
            .await
            .expect_err("mock server 429 should surface as an error");

        match error {
            AiGatewayError::UpstreamError {
                status, message, ..
            } => {
                assert_eq!(status, 429);
                assert!(message.contains("Rate limit"));
            }
            other => panic!("expected UpstreamError, got {other:?}"),
        }
    }
}
