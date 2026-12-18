// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Anthropic-native Messages endpoints: `/ai/v1/messages` and
//! `/ai/v1/messages/count_tokens`.
//!
//! The caller's request body is forwarded to Anthropic unchanged, so prompt
//! caching, extended thinking (including signed `thinking` blocks sent back
//! with tool results), beta features and server tools work as they do against
//! Anthropic directly. The gateway's model routing, catalog allowlist, BYOK,
//! limits and usage logging apply as on `/ai/v1/chat/completions`.
//! With the shared administrator key, a request may not use what that check
//! and that pricing cannot see: account state (files, containers, threads),
//! any model but the top-level one (fallbacks, the advisor tool), server
//! tools billed per use (web search, code execution), fast mode, US-only
//! inference or compaction.

use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use crate::error::AiGatewayError;
use crate::providers::anthropic::AnthropicUsage;
use crate::providers::anthropic_native::{
    forwarded_reply_headers, AnthropicHeaders, AnthropicNativeClient, ReplyHeaders,
};
use crate::providers::openai_native::{read_provider_reply, UpstreamReply};
use crate::services::gateway_service::{
    ByokOverride, CredentialType, GatewayService, ResolvedCredentials, ServedBy,
};
use crate::services::native_api_service::{validate_model_id, ByteStream};
use crate::types::UsageInfo;

/// Provider that serves the Anthropic-native endpoints.
const ANTHROPIC: &str = "anthropic";

/// Largest request body accepted, Anthropic's own limit for the Messages API.
/// Long agent conversations with images and documents get this large.
pub const MAX_MESSAGES_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Public paths, named in errors.
pub const MESSAGES_ENDPOINT: &str = "/api/ai/v1/messages";
pub const COUNT_TOKENS_ENDPOINT: &str = "/api/ai/v1/messages/count_tokens";

const MAX_VERSION_LEN: usize = 32;
const MAX_BETA_NAME_LEN: usize = 128;
const MAX_BETAS: usize = 32;

/// Fields that hold the caller's own data, never something Anthropic looks up
/// in the account or a model it runs: tool inputs, schemas and examples,
/// output schemas, request metadata.
const CALLER_DATA_FIELDS: [&str; 5] = [
    "input",
    "input_schema",
    "input_examples",
    "output_config",
    "metadata",
];

/// Fields that name an object stored in the provider account: an uploaded
/// file, a code-execution container, a server-side message thread.
const ACCOUNT_STATE_FIELDS: [&str; 3] = ["file_id", "container", "thread"];

/// Read and check the `anthropic-version` and `anthropic-beta` headers the
/// caller sent. Both are forwarded, so only plain version and beta names
/// pass: nothing that could split or extend the outgoing headers.
pub fn anthropic_headers(
    headers: &reqwest::header::HeaderMap,
) -> Result<AnthropicHeaders, AiGatewayError> {
    let version = match headers.get("anthropic-version") {
        None => None,
        Some(value) => {
            let version = value.to_str().map(str::trim).unwrap_or_default();
            if version.is_empty() || version.len() > MAX_VERSION_LEN || !is_name(version) {
                return Err(AiGatewayError::Validation {
                    message: format!(
                        "anthropic-version must be 1-{MAX_VERSION_LEN} letters, digits, '-', '_' \
                         or '.', such as 2023-06-01"
                    ),
                });
            }
            Some(version.to_string())
        }
    };

    let mut betas: Vec<&str> = Vec::new();
    for value in headers.get_all("anthropic-beta") {
        let Ok(value) = value.to_str() else {
            return Err(invalid_beta());
        };
        for name in value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if name.len() > MAX_BETA_NAME_LEN || !is_name(name) {
                return Err(invalid_beta());
            }
            if !betas.contains(&name) {
                betas.push(name);
            }
        }
    }
    if betas.len() > MAX_BETAS {
        return Err(AiGatewayError::Validation {
            message: format!(
                "anthropic-beta names {} betas; at most {MAX_BETAS} are accepted",
                betas.len()
            ),
        });
    }
    Ok(AnthropicHeaders {
        version,
        beta: (!betas.is_empty()).then(|| betas.join(",")),
    })
}

fn is_name(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn invalid_beta() -> AiGatewayError {
    AiGatewayError::Validation {
        message: format!(
            "anthropic-beta must be a comma-separated list of beta names, each 1-\
             {MAX_BETA_NAME_LEN} letters, digits, '-', '_' or '.'"
        ),
    }
}

/// The fields of a Messages request the gateway reads. Everything else is
/// forwarded without being read.
#[derive(Deserialize)]
struct RequestHead {
    model: String,
    #[serde(default)]
    stream: Option<bool>,
}

/// A Messages (or token count) request, as the caller wrote it.
#[derive(Debug, Clone)]
pub struct MessagesRequest {
    pub model: String,
    pub stream: bool,
    /// The body, forwarded byte for byte.
    pub body: Bytes,
    pub headers: AnthropicHeaders,
}

impl MessagesRequest {
    pub fn parse(body: Bytes, headers: AnthropicHeaders) -> Result<Self, AiGatewayError> {
        let head: RequestHead =
            serde_json::from_slice(&body).map_err(|error| AiGatewayError::Validation {
                message: format!("Invalid Messages request body: {error}"),
            })?;
        validate_model_id(&head.model)?;
        Ok(Self {
            model: head.model,
            stream: head.stream.unwrap_or(false),
            body,
            headers,
        })
    }
}

/// Most distinct models one request may name. More is refused rather than
/// read into memory.
pub const MAX_NAMED_MODELS: usize = 16;

/// Every model a request asks Anthropic to run, for the project's model
/// policy, whichever key pays for it.
#[derive(Debug, Default, PartialEq)]
pub struct NamedModels {
    /// The top-level model and every nested `model` ID (the advisor tool's,
    /// `fallbacks`' entries), each once.
    pub models: Vec<String>,
    /// Why the request may also run a model it does not name (`fallbacks`
    /// set to a mode, a `model` that is not an ID), if it may.
    pub unnamed: Option<&'static str>,
}

impl MessagesRequest {
    /// The models this request names, read without building the body.
    pub fn named_models(&self) -> Result<NamedModels, AiGatewayError> {
        let invalid = |error: serde_json::Error| AiGatewayError::Validation {
            message: format!("Invalid Messages request body: {error}"),
        };
        let mut named = NamedModels {
            models: vec![self.model.clone()],
            unnamed: None,
        };
        let mut overflow = false;
        let mut deserializer = serde_json::Deserializer::from_slice(&self.body);
        ModelNames {
            named: &mut named,
            overflow: &mut overflow,
            nested: false,
        }
        .deserialize(&mut deserializer)
        .and_then(|()| deserializer.end())
        .map_err(invalid)?;
        if overflow {
            return Err(AiGatewayError::Validation {
                message: format!("The request names more than {MAX_NAMED_MODELS} different models"),
            });
        }
        let view: FallbacksView = serde_json::from_slice(&self.body).map_err(invalid)?;
        if let Some(Fallbacks::Mode(_)) = view.fallbacks {
            named.unnamed =
                Some("'fallbacks' set to a mode lets Anthropic choose the fallback model");
        }
        Ok(named)
    }
}

#[derive(Deserialize)]
struct FallbacksView {
    #[serde(default)]
    fallbacks: Option<Fallbacks>,
}

/// `fallbacks` is a mode (`"default"`) or a list of named models.
#[derive(Deserialize)]
#[serde(untagged)]
enum Fallbacks {
    Mode(#[allow(dead_code, reason = "any mode names no model")] String),
    Named(#[allow(dead_code, reason = "its models are read by the walk")] IgnoredAny),
}

/// A nested `model` value: an ID, or something that names no model.
#[derive(Deserialize)]
#[serde(untagged)]
enum ModelValue {
    Id(String),
    Other(#[allow(dead_code, reason = "only that it is not an ID matters")] IgnoredAny),
}

/// Collects every nested `model` ID outside the caller's own data.
struct ModelNames<'a> {
    named: &'a mut NamedModels,
    overflow: &'a mut bool,
    nested: bool,
}

impl ModelNames<'_> {
    fn nested(&mut self) -> ModelNames<'_> {
        ModelNames {
            named: &mut *self.named,
            overflow: &mut *self.overflow,
            nested: true,
        }
    }

    fn add(&mut self, model: String) {
        if self.named.models.contains(&model) {
            return;
        }
        if self.named.models.len() >= MAX_NAMED_MODELS {
            *self.overflow = true;
            return;
        }
        self.named.models.push(model);
    }
}

impl<'de> DeserializeSeed<'de> for ModelNames<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ModelNames<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(self.nested())?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some(field) = map.next_key_seed(FieldName)? {
            match field {
                Field::CallerData => {
                    map.next_value::<IgnoredAny>()?;
                }
                // The top-level model is the request's own, already named.
                Field::Model if !self.nested => {
                    map.next_value::<IgnoredAny>()?;
                }
                Field::Model => match map.next_value::<Option<ModelValue>>()? {
                    Some(ModelValue::Id(model)) => self.add(model),
                    Some(ModelValue::Other(_)) => {
                        self.named.unnamed = Some("a 'model' that is not a model ID");
                    }
                    None => {}
                },
                Field::AccountState(_) | Field::Type | Field::Other => {
                    map.next_value_seed(self.nested())?;
                }
            }
        }
        Ok(())
    }
}

/// Result of `POST /ai/v1/messages`.
pub enum MessagesOutcome {
    /// A complete reply (success or provider error), forwarded as is.
    Reply {
        reply: UpstreamReply,
        headers: ReplyHeaders,
        /// The reply's `usage`, when it succeeded and had one, with the
        /// whole prompt (cache reads and writes included) as prompt tokens.
        usage: Option<UsageInfo>,
    },
    /// A successful streaming reply: Anthropic's server-sent events.
    Stream {
        stream: ByteStream,
        headers: ReplyHeaders,
    },
}

#[derive(Clone)]
pub struct AnthropicMessagesService {
    gateway_service: Arc<GatewayService>,
    client: AnthropicNativeClient,
}

impl AnthropicMessagesService {
    pub fn new(gateway_service: Arc<GatewayService>) -> Self {
        Self {
            gateway_service,
            client: AnthropicNativeClient::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(gateway_service: Arc<GatewayService>) -> Self {
        Self {
            gateway_service,
            client: AnthropicNativeClient::for_test(),
        }
    }

    /// Forward a Messages request to Anthropic.
    pub async fn create_message(
        &self,
        request: &MessagesRequest,
        byok: &ByokOverride,
    ) -> Result<(MessagesOutcome, ServedBy), AiGatewayError> {
        let credentials = self
            .gateway_service
            .resolve_credentials(&request.model, byok)
            .await?;
        check_credentials(&credentials, request, MESSAGES_ENDPOINT)?;
        let outcome = self.send_message(&credentials, request).await?;
        Ok((outcome, served_by(&credentials)))
    }

    /// Forward a token count to Anthropic. Counting is free, so there is no
    /// usage to record.
    pub async fn count_tokens(
        &self,
        request: &MessagesRequest,
        byok: &ByokOverride,
    ) -> Result<(UpstreamReply, ReplyHeaders, ServedBy), AiGatewayError> {
        let credentials = self
            .gateway_service
            .resolve_credentials(&request.model, byok)
            .await?;
        check_credentials(&credentials, request, COUNT_TOKENS_ENDPOINT)?;
        let response = self
            .client
            .post(
                &self.base_url(&credentials)?,
                &credentials.api_key,
                "messages/count_tokens",
                request.body.clone(),
                &request.headers,
                false,
            )
            .await
            .map_err(|error| credentials.caller_facing(error))?;
        let headers = forwarded_reply_headers(&response);
        let reply = read_provider_reply(response, ANTHROPIC, "messages/count_tokens").await?;
        Ok((reply, headers, served_by(&credentials)))
    }

    async fn send_message(
        &self,
        credentials: &ResolvedCredentials,
        request: &MessagesRequest,
    ) -> Result<MessagesOutcome, AiGatewayError> {
        let response = self
            .client
            .post(
                &self.base_url(credentials)?,
                &credentials.api_key,
                "messages",
                request.body.clone(),
                &request.headers,
                request.stream,
            )
            .await
            .map_err(|error| credentials.caller_facing(error))?;
        let headers = forwarded_reply_headers(&response);
        if !request.stream || !response.status().is_success() {
            let reply = read_provider_reply(response, ANTHROPIC, "messages").await?;
            let usage = if reply.is_success() {
                usage_of(&reply.body)
            } else {
                None
            };
            return Ok(MessagesOutcome::Reply {
                reply,
                headers,
                usage,
            });
        }
        let model = request.model.clone();
        let stream = response.bytes_stream().map(move |chunk| {
            chunk.map_err(|error| AiGatewayError::StreamError {
                model: model.clone(),
                reason: error.without_url().to_string(),
            })
        });
        Ok(MessagesOutcome::Stream {
            stream: Box::pin(stream),
            headers,
        })
    }

    fn base_url(&self, credentials: &ResolvedCredentials) -> Result<String, AiGatewayError> {
        // Re-check right before sending, as the other native endpoints do: a
        // hostname may resolve differently now than when the key was saved.
        if self.client.enforces_url_policy() {
            credentials.check_base_url()?;
        }
        match credentials.base_url.as_deref() {
            Some(base_url) => Ok(base_url.to_string()),
            None => self
                .gateway_service
                .default_base_url(ANTHROPIC)
                .map(str::to_string)
                .ok_or_else(|| AiGatewayError::ProviderNotConfigured {
                    provider: ANTHROPIC.into(),
                }),
        }
    }
}

fn served_by(credentials: &ResolvedCredentials) -> ServedBy {
    ServedBy {
        provider_id: credentials.provider_id,
        credential_type: credentials.credential_type,
        system_key_id: credentials.system_key_id,
    }
}

/// Only Anthropic serves the Messages API. With the shared administrator key,
/// a request may not name objects stored in the operator's Anthropic account.
fn check_credentials(
    credentials: &ResolvedCredentials,
    request: &MessagesRequest,
    endpoint: &str,
) -> Result<(), AiGatewayError> {
    if credentials.provider_id != ANTHROPIC {
        return Err(AiGatewayError::UnsupportedEndpoint {
            endpoint: endpoint.to_string(),
            family: "Anthropic",
            model: request.model.clone(),
            provider: credentials.provider_id.to_string(),
        });
    }
    if credentials.credential_type == CredentialType::System {
        // Counting runs no model and bills nothing, so only creating a
        // message is held to what the gateway can price. What it may name is
        // checked on both.
        if endpoint == MESSAGES_ENDPOINT {
            reject_unpriced_features(&request.body)?;
        }
        reject_shared_state(&request.body)?;
    }
    Ok(())
}

/// The top-level fields that change what a request costs or which models
/// it may run. Everything else in the body is skipped without being built.
#[derive(Deserialize)]
struct PricedView {
    #[serde(default)]
    fallbacks: Option<IgnoredAny>,
    #[serde(default)]
    speed: Option<String>,
    #[serde(default)]
    inference_geo: Option<String>,
    #[serde(default)]
    compaction: Option<IgnoredAny>,
    #[serde(default)]
    context_management: Option<ContextManagementView>,
}

#[derive(Deserialize)]
struct ContextManagementView {
    #[serde(default)]
    edits: Option<Vec<EditView>>,
}

#[derive(Deserialize)]
struct EditView {
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

/// Top-level features the gateway cannot price from the reply's top-level
/// `usage` at the model's rate: server-side fallbacks, which bill their
/// attempts under `usage.iterations`; compaction, on demand or as a context
/// edit, which bills its extra pass there too; fast mode and US-only
/// inference, which cost a multiple of the model's rate. With the shared
/// administrator key the operator pays for them and the project budget would
/// not see them, so they need the caller's own key. A `model` nested anywhere
/// else (a tool such as the advisor) is refused by [`reject_shared_state`].
fn reject_unpriced_features(body: &[u8]) -> Result<(), AiGatewayError> {
    let view: PricedView =
        serde_json::from_slice(body).map_err(|error| AiGatewayError::Validation {
            message: format!("Invalid Messages request body: {error}"),
        })?;
    let feature = if view.fallbacks.is_some() {
        Some("'fallbacks' runs models other than the requested one")
    } else if view
        .speed
        .as_deref()
        .is_some_and(|speed| speed != "standard")
    {
        Some("'speed' other than \"standard\" is priced above the model's rate")
    } else if view
        .inference_geo
        .as_deref()
        .is_some_and(|geo| geo != "global")
    {
        Some("'inference_geo' other than \"global\" is priced above the model's rate")
    } else if view.compaction.is_some()
        || view
            .context_management
            .and_then(|management| management.edits)
            .iter()
            .flatten()
            .filter_map(|edit| edit.kind.as_deref())
            .any(|kind| kind.starts_with("compact"))
    {
        Some("Compaction bills an extra model pass")
    } else {
        None
    };
    match feature {
        None => Ok(()),
        Some(feature) => Err(shared_key_refusal(feature)),
    }
}

fn shared_key_refusal(feature: &str) -> AiGatewayError {
    AiGatewayError::Validation {
        message: format!(
            "{feature}, which the gateway's shared key cannot check against the model catalog \
             or price. Send your own Anthropic key in X-Provider-Api-Key to use it."
        ),
    }
}

/// The `usage` of a successful non-streaming reply.
fn usage_of(body: &[u8]) -> Option<UsageInfo> {
    #[derive(Deserialize)]
    struct Reply {
        usage: Option<AnthropicUsage>,
    }
    serde_json::from_slice::<Reply>(body)
        .ok()
        .and_then(|reply| reply.usage)
        .map(|usage| usage.to_usage_info())
}

/// Requests the shared administrator key cannot scope to one caller, found
/// anywhere in the body outside the caller's own data:
///
/// - provider account state (a file, a container, a server-side thread). That
///   account belongs to every gateway caller, and the gateway cannot tell
///   whose an object is;
/// - a `model` other than the top-level one, wherever a tool or a future
///   feature names it (the advisor tool, in `tools` or added inside
///   `messages`). Only the top-level model is checked against the catalog
///   and priced;
/// - a server tool Anthropic bills a fee for on top of tokens (web search per
///   search, code execution per container hour), in `tools` or added inside
///   `messages`. The gateway prices tokens only, so the project budget would
///   not see the fee.
///
/// The body is walked without being built, so a large one costs no memory.
fn reject_shared_state(body: &[u8]) -> Result<(), AiGatewayError> {
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let found = Walk::ROOT
        .deserialize(&mut deserializer)
        .and_then(|found| deserializer.end().map(|()| found))
        .map_err(|error| AiGatewayError::Validation {
            message: format!("Invalid Messages request body: {error}"),
        })?;
    match found {
        None => Ok(()),
        Some(Found::AccountState(field)) => Err(AiGatewayError::Validation {
            message: format!(
                "'{field}' refers to state stored in the provider account, which the gateway's \
                 shared key cannot scope to you. Send your own Anthropic key in \
                 X-Provider-Api-Key to use it."
            ),
        }),
        Some(Found::NestedModel) => Err(shared_key_refusal(
            "A nested 'model' (such as the advisor tool's) runs a model other than the \
             requested one",
        )),
        Some(Found::FeeTool(tool)) => Err(shared_key_refusal(&format!(
            "The {tool} server tool is billed per use on top of tokens"
        ))),
    }
}

/// Server tools billed per use on top of tokens, by the prefix of their
/// versioned type (`web_search_20260318`). A result block in the history
/// (`web_search_tool_result`) is not a tool definition and has no fee.
const FEE_TOOL_PREFIXES: [(&str, &str); 2] = [
    ("web_search_", "web search"),
    ("code_execution_", "code execution"),
];

/// The fee-bearing server tool a `type` value defines, if any.
fn fee_tool(kind: &str) -> Option<&'static str> {
    FEE_TOOL_PREFIXES.iter().find_map(|(prefix, tool)| {
        kind.strip_prefix(prefix)
            .filter(|version| version.starts_with(|c: char| c.is_ascii_digit()))
            .map(|_| *tool)
    })
}

/// What the walk refuses.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Found {
    AccountState(&'static str),
    NestedModel,
    FeeTool(&'static str),
}

/// Walks a JSON value and answers the first field the shared key refuses.
/// `nested` is false only for the request object itself, whose `model` is
/// the one the gateway checked.
#[derive(Clone, Copy)]
struct Walk {
    nested: bool,
    /// The value being walked is that of a `type` key.
    type_value: bool,
}

impl Walk {
    const ROOT: Walk = Walk {
        nested: false,
        type_value: false,
    };
    const NESTED: Walk = Walk {
        nested: true,
        type_value: false,
    };
}

impl<'de> DeserializeSeed<'de> for Walk {
    type Value = Option<Found>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk {
    type Value = Option<Found>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        // Only a `type` value names a tool; any other string is data.
        Ok(self
            .type_value
            .then(|| fee_tool(value))
            .flatten()
            .map(Found::FeeTool))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(field) = seq.next_element_seed(Walk::NESTED)? {
            found = found.or(field);
        }
        Ok(found)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        // Every entry is read, even after a find: the document must be
        // consumed whole for the deserializer to accept it.
        let mut found = None;
        while let Some(field) = map.next_key_seed(FieldName)? {
            match field {
                Field::CallerData => {
                    map.next_value::<IgnoredAny>()?;
                }
                Field::AccountState(name) => {
                    if map.next_value::<Option<IgnoredAny>>()?.is_some() {
                        found = found.or(Some(Found::AccountState(name)));
                    }
                }
                Field::Model if self.nested => {
                    if map.next_value::<Option<IgnoredAny>>()?.is_some() {
                        found = found.or(Some(Found::NestedModel));
                    }
                }
                Field::Type => {
                    let inner = map.next_value_seed(Walk {
                        nested: true,
                        type_value: true,
                    })?;
                    found = found.or(inner);
                }
                Field::Model | Field::Other => {
                    let inner = map.next_value_seed(Walk::NESTED)?;
                    found = found.or(inner);
                }
            }
        }
        Ok(found)
    }
}

enum Field {
    CallerData,
    AccountState(&'static str),
    Model,
    Type,
    Other,
}

/// Classifies an object key without allocating it.
struct FieldName;

impl<'de> DeserializeSeed<'de> for FieldName {
    type Value = Field;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Field, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for FieldName {
    type Value = Field;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an object key")
    }

    fn visit_str<E: de::Error>(self, key: &str) -> Result<Field, E> {
        if CALLER_DATA_FIELDS.contains(&key) {
            return Ok(Field::CallerData);
        }
        match key {
            "model" => return Ok(Field::Model),
            "type" => return Ok(Field::Type),
            _ => {}
        }
        Ok(ACCOUNT_STATE_FIELDS
            .iter()
            .find(|name| **name == key)
            .map_or(Field::Other, |name| Field::AccountState(name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::ProviderKeyService;
    use reqwest::header::{HeaderMap, HeaderValue};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use wiremock::matchers::{body_string, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn named(body: &str) -> Result<NamedModels, AiGatewayError> {
        MessagesRequest::parse(Bytes::from(body.to_string()), AnthropicHeaders::default())
            .and_then(|request| request.named_models())
    }

    #[test]
    fn every_model_a_request_runs_is_named_whoever_pays() {
        let request = r#"{"model":"claude-opus-5-5","max_tokens":8,
            "fallbacks":[{"model":"claude-sonnet-5-5"},{"model":"claude-opus-5-5"}],
            "tools":[{"type":"advisor_20260301","name":"advisor","model":"claude-fable-5-2"}],
            "messages":[{"role":"user","content":[{"type":"text","text":"use \"model\":\"x\""}]}],
            "metadata":{"model":"caller-data"}}"#;
        assert_eq!(
            named(request).unwrap(),
            NamedModels {
                models: vec![
                    "claude-opus-5-5".to_string(),
                    "claude-sonnet-5-5".to_string(),
                    "claude-fable-5-2".to_string(),
                ],
                unnamed: None,
            }
        );
        // Models the request lets Anthropic pick are flagged, not named.
        let mode = named(r#"{"model":"claude-opus-5-5","fallbacks":"default","messages":[]}"#);
        assert!(mode.unwrap().unnamed.is_some());
        let odd =
            named(r#"{"model":"claude-opus-5-5","tools":[{"model":{"id":"x"}}],"messages":[]}"#);
        assert!(odd.unwrap().unnamed.is_some());
    }

    #[test]
    fn a_request_naming_too_many_models_is_refused() {
        let tools: Vec<String> = (0..MAX_NAMED_MODELS)
            .map(|i| format!(r#"{{"name":"t{i}","model":"m-{i}"}}"#))
            .collect();
        let body = format!(
            r#"{{"model":"claude-opus-5-5","tools":[{}],"messages":[]}}"#,
            tools.join(",")
        );
        assert!(matches!(
            named(&body),
            Err(AiGatewayError::Validation { .. })
        ));
    }

    fn service() -> AnthropicMessagesService {
        // No query is expected: these tests resolve BYOK credentials or
        // build them directly.
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let encryption = Arc::new(
            temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap(),
        );
        let keys = Arc::new(ProviderKeyService::new(db, encryption));
        AnthropicMessagesService::for_test(Arc::new(GatewayService::new(keys)))
    }

    fn credentials(credential_type: CredentialType, base_url: &str) -> ResolvedCredentials {
        ResolvedCredentials {
            provider_id: ANTHROPIC,
            api_key: "stored-anthropic-key".into(),
            base_url: Some(base_url.into()),
            credential_type,
            system_key_id: (credential_type == CredentialType::System).then_some(3),
            key_trust: None,
            self_hosted_capabilities: None,
        }
    }

    fn request(body: &str) -> MessagesRequest {
        MessagesRequest::parse(Bytes::from(body.to_string()), AnthropicHeaders::default()).unwrap()
    }

    fn message(error: AiGatewayError) -> String {
        match error {
            AiGatewayError::Validation { message } => message,
            other => panic!("expected a validation error, got {other:?}"),
        }
    }

    // --- Request parsing -------------------------------------------------

    #[test]
    fn the_model_and_stream_flag_are_read_and_the_body_kept_byte_for_byte() {
        let body = r#"{"stream":true,"model":"claude-opus-5-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
        let parsed = request(body);
        assert_eq!(parsed.model, "claude-opus-5-5");
        assert!(parsed.stream);
        assert_eq!(parsed.body, body.as_bytes());

        assert!(!request(r#"{"model":"claude-opus-5-5","stream":null}"#).stream);
        assert!(!request(r#"{"model":"claude-opus-5-5"}"#).stream);
    }

    #[test]
    fn malformed_bodies_are_validation_errors_that_say_why() {
        for (body, expected) in [
            (r#"{"max_tokens":8}"#, "missing field `model`"),
            (r#"{"model":7}"#, "invalid type"),
            (
                r#"{"model":"claude-opus-5-5","stream":"yes"}"#,
                "invalid type",
            ),
            ("not json", "Invalid Messages request body"),
            (r#"{"model":"  "}"#, "model must be a nonempty name"),
        ] {
            let error = MessagesRequest::parse(Bytes::from(body), AnthropicHeaders::default())
                .expect_err(body);
            let message = message(error);
            assert!(message.contains(expected), "{body}: {message}");
        }
    }

    // --- Forwarded headers -----------------------------------------------

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn version_and_betas_are_forwarded_and_betas_merged_across_header_lines() {
        let parsed = anthropic_headers(&headers(&[
            ("anthropic-version", " 2023-06-01 "),
            (
                "anthropic-beta",
                "files-api-2025-04-14, context-1m-2025-08-07",
            ),
            (
                "anthropic-beta",
                "files-api-2025-04-14,,interleaved-thinking-2025-05-14",
            ),
        ]))
        .unwrap();
        assert_eq!(parsed.version.as_deref(), Some("2023-06-01"));
        assert_eq!(
            parsed.beta.as_deref(),
            Some("files-api-2025-04-14,context-1m-2025-08-07,interleaved-thinking-2025-05-14")
        );

        assert_eq!(
            anthropic_headers(&HeaderMap::new()).unwrap(),
            AnthropicHeaders::default()
        );
        assert_eq!(
            anthropic_headers(&headers(&[("anthropic-beta", " , ")]))
                .unwrap()
                .beta,
            None
        );
    }

    #[test]
    fn header_values_that_are_not_plain_names_are_refused() {
        for pairs in [
            &[("anthropic-version", "")][..],
            &[("anthropic-version", "2023-06-01; x=1")],
            &[("anthropic-version", &"9".repeat(MAX_VERSION_LEN + 1))],
            &[("anthropic-beta", "a b")],
            &[("anthropic-beta", "beta/../other")],
            &[("anthropic-beta", &"b".repeat(MAX_BETA_NAME_LEN + 1))],
        ] {
            let error = anthropic_headers(&headers(pairs)).expect_err(&format!("{pairs:?}"));
            let message = message(error);
            assert!(message.starts_with("anthropic-"), "{message}");
        }
        let many = (0..=MAX_BETAS)
            .map(|i| format!("beta-{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let message =
            message(anthropic_headers(&headers(&[("anthropic-beta", &many)])).unwrap_err());
        assert!(message.contains("at most 32"), "{message}");
    }

    // --- Provider and shared-account checks ------------------------------

    #[tokio::test]
    async fn a_model_another_provider_serves_is_refused_and_named() {
        let byok = ByokOverride {
            api_key: Some("caller-key".into()),
            ..Default::default()
        };
        let error = service()
            .create_message(&request(r#"{"model":"gpt-4o"}"#), &byok)
            .await
            .err()
            .expect("an OpenAI model is refused");
        match &error {
            AiGatewayError::UnsupportedEndpoint {
                endpoint,
                family,
                model,
                provider,
            } => {
                assert_eq!(endpoint, MESSAGES_ENDPOINT);
                assert_eq!(*family, "Anthropic");
                assert_eq!(model, "gpt-4o");
                assert_eq!(provider, "openai");
            }
            other => panic!("unexpected error {other:?}"),
        }
        assert!(error
            .to_string()
            .starts_with("/api/ai/v1/messages is only available for Anthropic models"));
    }

    #[test]
    fn the_shared_key_refuses_account_state_and_a_callers_key_does_not() {
        for (body, field) in [
            (
                r#"{"model":"claude-opus-5-5","messages":[{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_other_tenant"}}]}]}"#,
                "file_id",
            ),
            (
                r#"{"model":"claude-opus-5-5","container":"container_other_tenant","messages":[]}"#,
                "container",
            ),
            (
                r#"{"model":"claude-opus-5-5","container":{"id":"container_x","skills":[]},"messages":[]}"#,
                "container",
            ),
            (
                r#"{"model":"claude-opus-5-5","thread":{"id":"thread_x"},"messages":[]}"#,
                "thread",
            ),
            (
                r#"{"model":"claude-opus-5-5","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"image","source":{"type":"file","file_id":"file_x"}}]}]}]}"#,
                "file_id",
            ),
        ] {
            let request = request(body);
            let shared = check_credentials(
                &credentials(CredentialType::System, "https://api.anthropic.com"),
                &request,
                MESSAGES_ENDPOINT,
            )
            .expect_err(body);
            let message = message(shared);
            assert!(
                message.starts_with(&format!("'{field}' refers to state")),
                "{message}"
            );
            check_credentials(
                &credentials(CredentialType::Byok, "https://api.anthropic.com"),
                &request,
                MESSAGES_ENDPOINT,
            )
            .expect("a caller's own key may use their own account's state");
        }
    }

    #[test]
    fn the_shared_key_refuses_features_it_cannot_check_or_price() {
        for (body, feature) in [
            (
                r#"{"model":"claude-haiku-5-5","fallbacks":[{"model":"claude-opus-5-5"}],"messages":[]}"#,
                "'fallbacks' runs models",
            ),
            (
                r#"{"model":"claude-haiku-5-5","fallbacks":"default","messages":[]}"#,
                "'fallbacks' runs models",
            ),
            (
                r#"{"model":"claude-haiku-5-5","tools":[{"name":"open","input_schema":{}},{"type":"advisor_20260301","name":"advisor","model":"claude-opus-5-5"}],"messages":[]}"#,
                "A nested 'model'",
            ),
            (
                // The advisor added mid-conversation rather than in `tools`.
                r#"{"model":"claude-haiku-5-5","tools":[],"messages":[{"role":"user","content":"hi"},{"role":"system","content":[{"type":"tool_addition","tool":{"type":"tool_definition","definition":{"type":"advisor_20260301","name":"advisor","model":"claude-opus-5-5"}}}]}]}"#,
                "A nested 'model'",
            ),
            (
                r#"{"model":"claude-opus-5-5","tools":[{"type":"web_search_20260318","name":"web_search","max_uses":3}],"messages":[]}"#,
                "The web search server tool is billed per use",
            ),
            (
                r#"{"model":"claude-opus-5-5","messages":[{"role":"system","content":[{"type":"tool_addition","tool":{"type":"tool_definition","definition":{"type":"code_execution_20250825","name":"code_execution"}}}]}]}"#,
                "The code execution server tool is billed per use",
            ),
            (
                r#"{"model":"claude-opus-5-5","inference_geo":"us","messages":[]}"#,
                "'inference_geo' other than \"global\"",
            ),
            (
                r#"{"model":"claude-opus-5-5","compaction":{"type":"summarize"},"messages":[]}"#,
                "Compaction bills an extra model pass",
            ),
            (
                r#"{"model":"claude-opus-5-5","speed":"fast","messages":[]}"#,
                "'speed' other than \"standard\"",
            ),
            (
                r#"{"model":"claude-opus-5-5","context_management":{"edits":[{"type":"clear_tool_uses_20250919"},{"type":"compact_20260112"}]},"messages":[]}"#,
                "Compaction bills an extra model pass",
            ),
        ] {
            let request = request(body);
            let shared = check_credentials(
                &credentials(CredentialType::System, "https://api.anthropic.com"),
                &request,
                MESSAGES_ENDPOINT,
            )
            .expect_err(body);
            let message = message(shared);
            assert!(message.starts_with(feature), "{message}");
            assert!(
                message.ends_with("Send your own Anthropic key in X-Provider-Api-Key to use it."),
                "{message}"
            );
            check_credentials(
                &credentials(CredentialType::Byok, "https://api.anthropic.com"),
                &request,
                MESSAGES_ENDPOINT,
            )
            .expect("a caller's own key pays for these features itself");
        }
    }

    #[test]
    fn counting_tokens_takes_what_only_creating_a_message_would_bill() {
        // Anthropic counts a request with on-demand compaction or fast mode
        // without running either; account state stays refused.
        let credentials = credentials(CredentialType::System, "https://api.anthropic.com");
        for body in [
            r#"{"model":"claude-opus-5-5","compaction":{"type":"summarize"},"messages":[]}"#,
            r#"{"model":"claude-opus-5-5","speed":"fast","inference_geo":"us","messages":[]}"#,
        ] {
            check_credentials(&credentials, &request(body), COUNT_TOKENS_ENDPOINT).expect(body);
            check_credentials(&credentials, &request(body), MESSAGES_ENDPOINT).expect_err(body);
        }
        let state =
            request(r#"{"model":"claude-opus-5-5","container":"container_x","messages":[]}"#);
        check_credentials(&credentials, &state, COUNT_TOKENS_ENDPOINT).expect_err("account state");
    }

    #[test]
    fn priced_features_at_their_defaults_pass_on_the_shared_key() {
        // Standard speed, global inference, null fallbacks, tools without a
        // model (a tool's own data may name one) and edits that only clear
        // context bill nothing beyond the reply's top-level usage.
        let body = r#"{
            "model":"claude-opus-5-5","speed":"standard","fallbacks":null,
            "inference_geo":"global","compaction":null,
            "tools":[{"name":"open","input_schema":{"properties":{"model":{"type":"string"}}},
                      "input_examples":[{"model":"a value the caller's tool takes"}]},{"name":"m","model":null}],
            "context_management":{"edits":[{"type":"clear_tool_uses_20250919"},{"type":"clear_thinking_20251015"}]},
            "messages":[{"role":"user","content":[{"type":"tool_use","id":"t","name":"open","input":{"model":"x","speed":"fast"}}]}]
        }"#;
        check_credentials(
            &credentials(CredentialType::System, "https://api.anthropic.com"),
            &request(body),
            MESSAGES_ENDPOINT,
        )
        .unwrap();
    }

    #[test]
    fn caller_data_and_stateless_features_pass_on_the_shared_key() {
        // A tool's input and schema, an output schema and metadata are the
        // caller's data even when they name fields like `file_id`. Caching,
        // signed thinking blocks and a null container are stateless.
        let body = r#"{
            "model":"claude-opus-5-5","max_tokens":64,"container":null,
            "metadata":{"user_id":"u","file_id":"mine"},
            "system":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "thinking":{"type":"adaptive"},
            "output_config":{"effort":"high","format":{"type":"json_schema","schema":{"properties":{"file_id":{"type":"string"}}}}},
            "tools":[{"name":"open","input_schema":{"type":"object","properties":{"file_id":{"type":"string"},"container":{"type":"string"}}}},
                     {"type":"web_fetch_20260318","name":"web_fetch","max_uses":3}],
            "messages":[
              {"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}]},
              {"role":"assistant","content":[
                {"type":"thinking","thinking":"","signature":"EqQBCkYIBxgCKkA="},
                {"type":"tool_use","id":"toolu_1","name":"open","input":{"file_id":"f","container":"c","thread":"t"}}]},
              {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"},
                {"type":"text","text":"web_search_20260318"}]},
              {"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[]}]}
            ]}"#;
        check_credentials(
            &credentials(CredentialType::System, "https://api.anthropic.com"),
            &request(body),
            MESSAGES_ENDPOINT,
        )
        .unwrap();
    }

    #[test]
    fn fee_tools_are_recognised_by_their_versioned_type_only() {
        assert_eq!(fee_tool("web_search_20250305"), Some("web search"));
        assert_eq!(fee_tool("code_execution_20250825"), Some("code execution"));
        assert_eq!(fee_tool("web_search_tool_result"), None);
        assert_eq!(fee_tool("code_execution_tool_result"), None);
        assert_eq!(fee_tool("web_fetch_20260318"), None);
        assert_eq!(fee_tool("web_search_"), None);
    }

    #[test]
    fn a_null_count_in_the_usage_reads_as_zero() {
        let usage = usage_of(
            br#"{"usage":{"input_tokens":12,"output_tokens":5,"cache_read_input_tokens":null,"cache_creation_input_tokens":null}}"#,
        )
        .expect("a null cache count keeps the rest of the usage");
        assert_eq!(usage.prompt_tokens, 12);
        assert_eq!(usage.completion_tokens, 5);
    }

    #[test]
    fn the_walk_rejects_what_the_parser_would_not_accept() {
        let message = message(reject_shared_state(br#"{"model":"m"} trailing"#).unwrap_err());
        assert!(message.contains("trailing characters"), "{message}");
    }

    // --- Forwarding -------------------------------------------------------

    #[tokio::test]
    async fn a_reply_is_forwarded_as_is_with_its_usage_and_request_id() {
        let server = MockServer::start().await;
        let body = r#"{"model":"claude-opus-5-5","max_tokens":8,"system":[{"type":"text","text":"x","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"hi"}]}"#;
        let reply = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"thinking","thinking":"","signature":"sig"},{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":12,"cache_creation_input_tokens":300,"cache_read_input_tokens":4000,"output_tokens":20}}"#;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "stored-anthropic-key"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(header("anthropic-beta", "context-1m-2025-08-07"))
            .and(body_string(body))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("request-id", "req_1")
                    .set_body_string(reply),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut request = request(body);
        request.headers.beta = Some("context-1m-2025-08-07".into());
        let outcome = service()
            .send_message(
                &credentials(CredentialType::System, &server.uri()),
                &request,
            )
            .await
            .unwrap();
        let MessagesOutcome::Reply {
            reply: forwarded,
            headers,
            usage,
        } = outcome
        else {
            panic!("a non-streaming request gets a reply");
        };
        assert_eq!(forwarded.status, 200);
        assert_eq!(forwarded.body, reply.as_bytes());
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].1, "req_1");
        let usage = usage.expect("usage is read");
        assert_eq!(usage.prompt_tokens, 12 + 300 + 4000);
        assert_eq!(usage.completion_tokens, 20);
        let details = usage.prompt_tokens_details.unwrap();
        assert_eq!(details.cached_tokens, 4000);
        assert_eq!(details.cache_write_tokens, 300);
    }

    #[tokio::test]
    async fn a_provider_error_is_forwarded_with_its_retry_hints_and_no_usage() {
        let server = MockServer::start().await;
        let error =
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(529)
                    .insert_header("retry-after", "7")
                    .insert_header("x-should-retry", "true")
                    .insert_header("anthropic-ratelimit-requests-limit", "4000")
                    .set_body_string(error),
            )
            .mount(&server)
            .await;

        // A streaming request that fails is a reply too, not a stream.
        let request = request(r#"{"model":"claude-opus-5-5","stream":true}"#);
        let outcome = service()
            .send_message(&credentials(CredentialType::Byok, &server.uri()), &request)
            .await
            .unwrap();
        let MessagesOutcome::Reply {
            reply,
            headers,
            usage,
        } = outcome
        else {
            panic!("a failed request is a reply");
        };
        assert_eq!(reply.status, 529);
        assert_eq!(reply.body, error.as_bytes());
        assert!(usage.is_none());
        let names: Vec<_> = headers.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["retry-after", "x-should-retry"]);
    }

    #[tokio::test]
    async fn a_stream_is_passed_through_unchanged() {
        let server = MockServer::start().await;
        let events = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hm\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n",
        );
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .insert_header("request-id", "req_s")
                    .set_body_string(events),
            )
            .mount(&server)
            .await;

        let request = request(r#"{"model":"claude-opus-5-5","stream":true}"#);
        let outcome = service()
            .send_message(
                &credentials(CredentialType::System, &server.uri()),
                &request,
            )
            .await
            .unwrap();
        let MessagesOutcome::Stream {
            mut stream,
            headers,
        } = outcome
        else {
            panic!("a successful streaming request is a stream");
        };
        assert_eq!(headers[0].1, "req_s");
        let mut received = Vec::new();
        while let Some(chunk) = stream.next().await {
            received.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(received, events.as_bytes());
    }

    #[tokio::test]
    async fn token_counts_go_to_the_count_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages/count_tokens"))
            .and(header("x-api-key", "caller-key"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"input_tokens":42}"#))
            .expect(1)
            .mount(&server)
            .await;
        // BYOK with a loopback URL is refused by the outbound policy, so the
        // credentials are built here and the call made the way count_tokens
        // makes it.
        let mut credentials = credentials(CredentialType::Byok, &server.uri());
        credentials.api_key = "caller-key".into();
        let request = request(r#"{"model":"claude-opus-5-5","messages":[]}"#);
        check_credentials(&credentials, &request, COUNT_TOKENS_ENDPOINT).unwrap();
        let service = service();
        let response = service
            .client
            .post(
                &service.base_url(&credentials).unwrap(),
                &credentials.api_key,
                "messages/count_tokens",
                request.body.clone(),
                &request.headers,
                false,
            )
            .await
            .unwrap();
        let reply = read_provider_reply(response, ANTHROPIC, "messages/count_tokens")
            .await
            .unwrap();
        assert_eq!(reply.body, r#"{"input_tokens":42}"#.as_bytes());
    }

    #[test]
    fn no_base_url_means_anthropic_itself() {
        let mut credentials = credentials(CredentialType::System, "unused");
        credentials.base_url = None;
        assert_eq!(
            service().base_url(&credentials).unwrap(),
            "https://api.anthropic.com"
        );
    }
}
