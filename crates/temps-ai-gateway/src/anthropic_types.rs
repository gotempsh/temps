// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Wire types for the Anthropic-native endpoints (`/ai/v1/messages`,
//! `/ai/v1/messages/count_tokens`).
//!
//! The gateway forwards these requests and replies without translating them,
//! so each type names only the fields the gateway reads or documents; every
//! other field (`system`, `tools`, `thinking`, `cache_control`, server tools,
//! fields of betas yet to come) is carried through `extra` untouched.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

/// Request body of `POST /ai/v1/messages`, Anthropic's Messages API.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicMessagesRequest {
    /// Claude model to run, e.g. `claude-opus-5-5`. Must be served by an
    /// Anthropic provider key.
    pub model: String,
    /// Most tokens to generate.
    pub max_tokens: i64,
    /// Stream the reply as Anthropic's server-sent events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    /// `messages`, `system`, `tools`, `thinking`, `output_config`,
    /// `metadata` and every other Messages API field, forwarded unchanged.
    /// With the gateway's shared key, `file_id`, `container` and `thread`
    /// are refused: they name objects in the provider account. Send your own
    /// key in `X-Provider-Api-Key` to use them.
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub extra: Map<String, Value>,
}

/// Request body of `POST /ai/v1/messages/count_tokens`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicCountTokensRequest {
    /// Claude model whose tokenizer counts the request.
    pub model: String,
    /// `messages`, `system`, `tools`, `thinking` and the other fields of the
    /// Messages request being counted, forwarded unchanged.
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub extra: Map<String, Value>,
}

/// Token usage of a message, as Anthropic reports it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct AnthropicMessageUsage {
    /// Input tokens neither read from nor written to the prompt cache.
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    /// Input tokens written to the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<i64>,
    /// Input tokens read from the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<i64>,
    /// `server_tool_use`, `service_tier` and any other usage field.
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub extra: Map<String, Value>,
}

/// A message as returned by Anthropic.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicMessage {
    pub id: String,
    /// Always `message`
    pub r#type: String,
    /// Always `assistant`
    pub role: String,
    pub model: String,
    /// Text, `thinking`, `redacted_thinking`, `tool_use` and server tool
    /// result blocks, exactly as Anthropic returned them.
    #[schema(value_type = Vec<Object>)]
    pub content: Vec<Value>,
    /// `end_turn`, `max_tokens`, `tool_use`, `pause_turn`, `refusal`, …
    #[serde(default)]
    pub stop_reason: Option<String>,
    pub usage: AnthropicMessageUsage,
    /// `stop_sequence`, `stop_details`, `container` and every other field.
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub extra: Map<String, Value>,
}

/// One JSON payload of the Messages SSE stream (`message_start`,
/// `content_block_delta`, `message_delta`, `ping`, `error`, …).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicStreamEvent {
    pub r#type: String,
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub extra: Map<String, Value>,
}

/// Reply of `POST /ai/v1/messages/count_tokens`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicTokenCount {
    pub input_tokens: i64,
}

/// An error in Anthropic's shape, which Anthropic's SDKs read. Errors from
/// Anthropic are forwarded as they came; the gateway's own (limits, routing,
/// validation) use the same shape.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicErrorResponse {
    /// Always `error`
    pub r#type: String,
    pub error: AnthropicError,
}

/// A 401 or 403 from the Messages routes, which comes in either of two
/// shapes. Temps refusing the credential or its permission answers with RFC
/// 7807 Problem Details (`application/problem+json`). The model policy
/// refusing a model the request names, or Anthropic refusing a caller's own
/// key, answers in Anthropic's error shape (`application/json`).
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(untagged)]
pub enum AnthropicAccessError {
    Anthropic(AnthropicErrorResponse),
    Problem(temps_core::problemdetails::ProblemDetails),
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AnthropicError {
    /// `invalid_request_error`, `authentication_error`, `permission_error`,
    /// `not_found_error`, `request_too_large`, `rate_limit_error`,
    /// `api_error`, `timeout_error` or `overloaded_error`.
    pub r#type: String,
    pub message: String,
}
