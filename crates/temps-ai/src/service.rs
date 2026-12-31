// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The object-safe [`AiService`] seam and its request/response types.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::streaming::{
    ChatMessage, ChatStreamDelta, ChatTurnRequest, ChatTurnResponse, ChatTurnStream, TokenStream,
    ToolExecutor, TurnServices,
};
use crate::{ProviderCapabilities, RefreshPolicy};

/// A single AI completion request. Construct with `..Default::default()` and set
/// only what you need:
///
/// ```ignore
/// let req = AiRequest { purpose: "alert.summary".into(), prompt, ..Default::default() };
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiRequest {
    /// Short tag for logging, usage attribution, and per-purpose budgets,
    /// e.g. `"alert.summary"` or `"deploy.build_diagnosis"`.
    pub purpose: String,
    /// Optional governance + usage scope (per-project budgets / allow-lists).
    pub project_id: Option<i32>,
    /// Optional explicit provider selection; `None` uses the instance default.
    pub provider: Option<String>,
    /// Optional system instruction.
    pub system: Option<String>,
    /// The user prompt.
    pub prompt: String,
    /// Override the configured default model for this call.
    pub model: Option<String>,
    /// Cap on response tokens (provider default when `None`).
    pub max_tokens: Option<u32>,
    /// Sampling temperature (provider default when `None`).
    pub temperature: Option<f32>,
    /// Provider-normalized reasoning depth. Callers must validate this value
    /// against [`ProviderCapabilities`] before dispatching it.
    pub thinking_level: Option<String>,
    /// When set, the provider is asked to return JSON matching this JSON Schema.
    /// Usually populated by [`crate::complete_typed`] from a Rust type rather than
    /// by hand.
    pub response_schema: Option<serde_json::Value>,
}

/// The result of a completion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiResponse {
    /// The assistant's text reply.
    pub text: String,
    /// Parsed JSON, when a schema was requested and the reply parsed as JSON.
    pub json: Option<serde_json::Value>,
    /// The model that actually served the request.
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct NativeSessionExportRequest {
    pub principal_id: i32,
    pub provider: String,
    pub session_id: String,
    pub harness_workspace: crate::HarnessWorkspace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeSessionExport {
    pub provider: String,
    pub session_id: String,
    pub format: String,
    pub json: String,
    pub truncated: bool,
}

/// One server-authorized operation against the managed process supervisor in
/// an already-running application sandbox.
#[derive(Debug, Clone)]
pub struct RuntimeProcessRequest {
    pub principal_id: i32,
    pub provider: String,
    pub harness_workspace: crate::HarnessWorkspace,
    pub operation: RuntimeProcessOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeProcessOperation {
    Start {
        idempotency_key: String,
        name: String,
        program: String,
        args: Vec<String>,
        directory: String,
        restart: bool,
    },
    Status {
        process_id: String,
    },
    Logs {
        process_id: String,
        after_sequence: Option<u64>,
        limit: Option<u16>,
    },
    Stop {
        process_id: String,
    },
    Restart {
        process_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeProcessSnapshot {
    pub id: String,
    pub name: String,
    pub status: String,
    pub detail: String,
    pub pid: Option<u32>,
    pub restart_count: u32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeProcessLogLine {
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub stream: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeProcessResponse {
    Process {
        process: RuntimeProcessSnapshot,
    },
    Logs {
        process_id: String,
        lines: Vec<RuntimeProcessLogLine>,
        next_sequence: Option<u64>,
        truncated: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialVerificationStage {
    SandboxUnavailable,
    SandboxStartup,
    SandboxStartupTimeout,
    RelayUnavailable,
    CapabilityStaging,
    HarnessExecution,
    HarnessTimeout,
    HarnessIncompatible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialVerificationDiagnostic {
    RuntimeUnavailable,
    ImageUnavailable,
    NetworkUnavailable,
    OperationFailed,
}

/// Why a provider refused or failed a request, classified from the gateway's
/// own error so a caller can tell the operator what to fix without quoting the
/// provider's reply (which can echo the prompt or, on a credential failure,
/// the key).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailureKind {
    /// The provider rejected the configured credentials (HTTP 401/403).
    Authentication,
    /// The model is unknown to the provider, or no configured key serves it.
    ModelNotFound,
    /// The model is excluded by the AI Gateway's allowed-models policy.
    ModelNotAllowed,
    /// The provider or the AI Gateway rate-limited the request.
    RateLimited,
    /// The AI Gateway budget for the scope is spent.
    BudgetExceeded,
    /// The provider did not answer in time.
    Timeout,
    /// The provider answered with a body that could not be read.
    MalformedResponse,
    /// The provider could not be reached (connection, DNS, or a blocked URL).
    Unreachable,
    /// The provider key or its configuration cannot serve this request.
    Misconfigured,
    /// The provider refused the request for another reason (other HTTP 4xx).
    Rejected,
    /// The provider failed (HTTP 5xx).
    ProviderError,
}

impl ProviderFailureKind {
    /// Stable snake_case identifier for API bodies and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::ModelNotFound => "model_not_found",
            Self::ModelNotAllowed => "model_not_allowed",
            Self::RateLimited => "rate_limited",
            Self::BudgetExceeded => "budget_exceeded",
            Self::Timeout => "timeout",
            Self::MalformedResponse => "malformed_response",
            Self::Unreachable => "unreachable",
            Self::Misconfigured => "misconfigured",
            Self::Rejected => "rejected",
            Self::ProviderError => "provider_error",
        }
    }
}

impl std::fmt::Display for ProviderFailureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why an AI call could not be completed. All variants are non-fatal — callers
/// fall back to non-AI behaviour.
#[derive(Debug, thiserror::Error)]
pub enum AiError {
    /// No provider key / usable model is configured. Check [`AiService::is_available`]
    /// first to avoid building a prompt that can't be served.
    #[error("AI is not configured (no provider key or usable model)")]
    NotAvailable,
    /// No model could be resolved for this request.
    #[error("no model configured for AI request '{purpose}'")]
    NoModel { purpose: String },
    /// The provider/gateway returned an error.
    #[error("AI provider error for '{purpose}': {reason}")]
    Provider { purpose: String, reason: String },
    /// The provider or the AI Gateway refused or failed the request for a
    /// classified reason. `reason` is for logs only: it can quote the
    /// provider's reply, so never show it to users.
    #[error("AI provider request '{purpose}' for model '{model}' failed ({kind}): {reason}")]
    ProviderFailed {
        purpose: String,
        model: String,
        kind: ProviderFailureKind,
        /// The provider's HTTP status, when it answered.
        status: Option<u16>,
        /// Seconds the gateway asked the caller to wait, when known.
        retry_after_secs: Option<u64>,
        reason: String,
    },
    /// The provider's reply stream ended before the provider said it was
    /// finished: the connection dropped, a transport error or timeout hit
    /// mid-reply, or the body closed without a terminal chunk (`finish_reason`
    /// or `[DONE]`). Text received so far is incomplete and must not be
    /// treated as a finished answer.
    #[error("AI provider stream for '{purpose}' ended before the reply was complete: {reason}")]
    StreamInterrupted { purpose: String, reason: String },
    /// Retained runtime diagnostic after exact turn-secret redaction at source.
    #[error("retained AI harness error for '{purpose}': {reason}")]
    RetainedHarnessDiagnostic { purpose: String, reason: String },
    /// A safe, structured failure from the isolated credential-verification
    /// harness. Neither field contains process output or credential material.
    #[error("credential verification for '{provider}' failed at {stage:?} ({diagnostic:?})")]
    CredentialVerification {
        provider: String,
        stage: CredentialVerificationStage,
        diagnostic: CredentialVerificationDiagnostic,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiRouteMetadata {
    pub provider: String,
    pub model: String,
}

/// The governed AI capability. Object-safe so it can be registered and resolved
/// as `Arc<dyn AiService>` through the plugin DI.
///
/// Implementations route through the AI gateway, inheriting provider-key
/// resolution, model routing, and per-scope rate/cost governance. They are
/// best-effort: never panic, and never block beyond the work itself (the caller
/// adds the timeout).
#[async_trait]
pub trait AiService: Send + Sync {
    /// Cheap gate: is a provider key + usable model actually configured? Lets a
    /// caller skip prompt construction when AI is unavailable.
    async fn is_available(&self) -> bool;

    /// Provider-aware availability for a resource pinned to an immutable route.
    async fn is_available_for(&self, _provider: Option<&str>) -> bool {
        self.is_available().await
    }

    /// Resolve the provider and model an internal completion would use without
    /// making a model request or exposing credential material.
    async fn route_metadata(
        &self,
        _provider: Option<&str>,
        _project_id: Option<i32>,
        _model: Option<&str>,
    ) -> Option<AiRouteMetadata> {
        None
    }

    /// Cheap gate for the multi-turn tool-calling workload specifically
    /// (debugging chat, propose-then-confirm write actions — anything that
    /// calls [`Self::chat`]/[`Self::chat_stream_turn`]). Defaults to
    /// [`Self::is_available`] for implementations where the two coincide.
    ///
    /// This is a distinct method — not just a reuse of `is_available` — for
    /// implementations that serve *some* workloads but not tool-calling
    /// (e.g. a subscription agent CLI: it can do plain completions, but has
    /// no external function-calling protocol to hand it). Those
    /// implementations override this to report `false` even while
    /// `is_available` reports `true`, so a readiness check gated on the
    /// right method never tells a caller "configured" for a workload the
    /// active provider can't actually serve.
    async fn chat_capable(&self) -> bool {
        self.is_available().await
    }

    /// Provider-aware readiness for a pinned conversation.
    async fn chat_capable_for(&self, _provider: Option<&str>) -> bool {
        self.chat_capable().await
    }

    /// Why `provider` is not chat-capable, when the adapter can say more
    /// than "not configured" -- e.g. a self-hosted key that does not declare
    /// streaming. `None` lets the caller use its generic setup message.
    async fn chat_unavailable_reason(&self, _provider: Option<&str>) -> Option<String> {
        None
    }

    /// Whether chat turns on `provider` for `model` (the conversation's
    /// saved model; `None` = the configured default) may carry function/tool
    /// schemas. Adapters that cannot call tools return `false`, so callers
    /// leave the tools out (and say so) rather than having the turn refused.
    async fn tool_calling_for(&self, _provider: Option<&str>, _model: Option<&str>) -> bool {
        true
    }

    /// The provider a new chat should default to when none is chosen, if the
    /// adapter can pick one that can actually serve chat. `None` lets the
    /// caller fall back to its own default.
    async fn default_chat_provider(&self) -> Option<String> {
        None
    }

    /// Return the normalized controls and realtime features for one provider.
    /// UI and conversation validation consume this contract, so adding an
    /// adapter never requires provider-id branches in either layer.
    async fn capabilities_for(
        &self,
        _provider: Option<&str>,
        _refresh: RefreshPolicy,
    ) -> Result<ProviderCapabilities, AiError> {
        Err(AiError::NotAvailable)
    }

    /// Return capabilities for the provider credential available to the Temps
    /// host. The snapshot preserves whether discovery was live, cached, stale,
    /// or only a bootstrap fallback.
    async fn capabilities_snapshot_for(
        &self,
        provider: Option<&str>,
        refresh: RefreshPolicy,
    ) -> Result<crate::ProviderCapabilitiesSnapshot, AiError> {
        let capabilities = self.capabilities_for(provider, refresh).await?;
        Ok(crate::ProviderCapabilitiesSnapshot {
            capabilities,
            model_source: match refresh {
                RefreshPolicy::Refresh => crate::ModelCatalogSource::Live,
                RefreshPolicy::Cached => crate::ModelCatalogSource::Cache,
            },
            models_refreshed_at: None,
        })
    }

    /// Return provider capabilities for the credential used by a user's
    /// persistent workspace. Implementations without a distinct workspace
    /// credential inherit the ordinary provider capability path.
    async fn capabilities_snapshot_for_principal(
        &self,
        provider: Option<&str>,
        _principal_id: i32,
        refresh: RefreshPolicy,
    ) -> Result<crate::ProviderCapabilitiesSnapshot, AiError> {
        self.capabilities_snapshot_for(provider, refresh).await
    }

    /// Verify a candidate credential with a real provider request before it
    /// replaces the saved credential. Implementations must not use cached
    /// capabilities or the currently persisted credential for this check.
    async fn verify_candidate_credential(
        &self,
        provider: &str,
        _auth_type: &str,
        _credential: &str,
        _principal_id: i32,
    ) -> Result<(), AiError> {
        Err(AiError::Provider {
            purpose: "provider.credentials.verify".to_string(),
            reason: format!("credential verification is unavailable for '{provider}'"),
        })
    }

    /// Verify a candidate against an explicitly selected model when supported.
    async fn verify_candidate_credential_with_model(
        &self,
        provider: &str,
        auth_type: &str,
        credential: &str,
        principal_id: i32,
        _model: Option<&str>,
    ) -> Result<(), AiError> {
        self.verify_candidate_credential(provider, auth_type, credential, principal_id)
            .await
    }

    async fn harness_preflight(
        &self,
        provider: &str,
        _principal_id: i32,
    ) -> Result<crate::HarnessCheckReport, AiError> {
        Err(AiError::Provider {
            purpose: "provider.harness.preflight".into(),
            reason: format!("harness preflight is unavailable for '{provider}'"),
        })
    }

    async fn run_saved_credential_smoke(
        &self,
        provider: &str,
        _auth_type: &str,
        _credential: &str,
        _principal_id: i32,
        _model: Option<&str>,
    ) -> Result<crate::HarnessCheckReport, AiError> {
        Err(AiError::Provider {
            purpose: "provider.harness.smoke".into(),
            reason: format!("harness smoke test is unavailable for '{provider}'"),
        })
    }

    /// Report whether the provider's harness CLI inside the caller's
    /// persistent workspace is behind the latest release. Reads are cached;
    /// `refresh` forces a new look inside the workspace.
    async fn workspace_harness_update_status(
        &self,
        provider: &str,
        _principal_id: i32,
        _refresh: bool,
    ) -> Result<crate::HarnessUpdateStatus, AiError> {
        Err(AiError::Provider {
            purpose: "provider.harness.update".into(),
            reason: format!("harness updates are unavailable for '{provider}'"),
        })
    }

    /// The last status read from the caller's workspace, stale or not, or
    /// `None` when it has never been read. Never looks inside the workspace,
    /// so a caller that only wants to show what is known does not create or
    /// wake one.
    async fn cached_workspace_harness_update_status(
        &self,
        provider: &str,
        _principal_id: i32,
    ) -> Result<Option<crate::HarnessUpdateStatus>, AiError> {
        Err(AiError::Provider {
            purpose: "provider.harness.update".into(),
            reason: format!("harness updates are unavailable for '{provider}'"),
        })
    }

    /// Update the provider's harness CLI inside the caller's persistent
    /// workspace to the latest release and return its new status. An
    /// [`Automatic`](crate::HarnessUpdateTrigger::Automatic) one is refused, right
    /// before the installer would start, while the server is private.
    async fn update_workspace_harness(
        &self,
        provider: &str,
        _principal_id: i32,
        _trigger: crate::HarnessUpdateTrigger,
    ) -> Result<crate::HarnessUpdateStatus, AiError> {
        Err(AiError::Provider {
            purpose: "provider.harness.update".into(),
            reason: format!("harness updates are unavailable for '{provider}'"),
        })
    }

    /// Principals who started a turn with `provider`'s harness within
    /// `within`, most recent first. Automatic CLI updates use it so they only
    /// reach workspaces that are in use; empty for a provider without a
    /// persistent workspace.
    async fn recent_workspace_principals(
        &self,
        _provider: &str,
        _within: std::time::Duration,
    ) -> Vec<i32> {
        Vec::new()
    }

    /// Invalidate account-scoped capability state after credentials change.
    async fn invalidate_capabilities_for(&self, _provider: Option<&str>) {}

    /// Export a provider-native session after the caller has resolved and
    /// authorized its persistent workspace. Implementations must sanitize and
    /// bound the payload; `None` means the selected provider has no native
    /// export contract.
    async fn export_native_session(
        &self,
        _request: NativeSessionExportRequest,
    ) -> Result<Option<NativeSessionExport>, AiError> {
        Ok(None)
    }

    /// Operate the runtime daemon's bounded process supervisor in a workspace
    /// that the caller has already authorized. Implementations must not create,
    /// wake, or replace a sandbox while serving this method.
    async fn runtime_process(
        &self,
        _request: RuntimeProcessRequest,
    ) -> Result<RuntimeProcessResponse, AiError> {
        Err(AiError::NotAvailable)
    }

    /// Low-level completion. Prefer the [`crate::complete_text`] /
    /// [`crate::complete_typed`] helpers for everyday use.
    async fn complete(&self, request: AiRequest) -> Result<AiResponse, AiError>;

    /// Stream a single-pass completion. Providers with native structured
    /// streaming override this method so `response_schema` is enforced by the
    /// provider. The default adapter keeps every [`AiService`] reusable: it
    /// translates the request into a tool-less chat stream and embeds the JSON
    /// Schema in the system instruction for providers (notably host CLIs) that
    /// cannot accept a native response-format argument.
    async fn complete_stream(&self, request: AiRequest) -> Result<TokenStream, AiError> {
        let mut system = request.system.unwrap_or_default();
        if let Some(schema) = request.response_schema {
            if !system.is_empty() {
                system.push_str("\n\n");
            }
            system.push_str(
                "Return only one JSON object matching this JSON Schema. Do not use Markdown fences:\n",
            );
            system.push_str(&schema.to_string());
        }

        let mut messages = Vec::with_capacity(2);
        if !system.is_empty() {
            messages.push(ChatMessage::system(system));
        }
        messages.push(ChatMessage::user(request.prompt));

        self.chat_stream(ChatTurnRequest {
            purpose: request.purpose,
            project_id: request.project_id,
            provider: request.provider,
            messages,
            model: request.model,
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            thinking_level: request.thinking_level,
            ..Default::default()
        })
        .await
    }

    /// Multi-turn streaming completion (ADR-023): replays the supplied history
    /// and streams the assistant reply token-by-token. The substrate for
    /// persistent debugging conversations. Best-effort like [`Self::complete`].
    async fn chat_stream(&self, request: ChatTurnRequest) -> Result<TokenStream, AiError>;

    /// Non-streaming multi-turn completion that supports tool calling. Returns
    /// either assistant text or a set of tool calls to execute and feed back
    /// (one step of an agentic loop). Default impl reports no tool support, so
    /// callers fall back to [`Self::chat_stream`]; the gateway implementation
    /// overrides it. Best-effort like [`Self::complete`].
    async fn chat(&self, _request: ChatTurnRequest) -> Result<ChatTurnResponse, AiError> {
        Err(AiError::NotAvailable)
    }

    /// Streaming agentic turn: streams assistant text deltas **and** tool calls
    /// from a single provider pass (see [`ChatStreamDelta`]). This is the seam an
    /// agentic chat loop should use — it gives token-by-token prose *and* live
    /// tool activity without a separate non-streaming gather call.
    ///
    /// The default implementation adapts the text-only [`Self::chat_stream`]: it
    /// streams prose but never surfaces tool calls (so a model would just answer
    /// in text). Providers that can stream tool-call deltas — like the gateway —
    /// override this to honour `request.tools`. Best-effort like [`Self::complete`].
    async fn chat_stream_turn(&self, request: ChatTurnRequest) -> Result<ChatTurnStream, AiError> {
        use futures::StreamExt;
        let stream = self.chat_stream(request).await?;
        Ok(Box::pin(stream.map(|item| item.map(ChatStreamDelta::Text))))
    }

    /// Provider-native tool harness entry point. Gateway implementations use
    /// their normal tool-call stream and leave execution to the caller; CLI
    /// implementations override this to expose `request.tools` through an
    /// ephemeral scoped bridge and invoke `executor` from that bridge.
    async fn chat_stream_turn_with_executor(
        &self,
        request: ChatTurnRequest,
        _executor: Option<ToolExecutor>,
    ) -> Result<ChatTurnStream, AiError> {
        self.chat_stream_turn(request).await
    }

    /// Provider-neutral turn entry point. Tools, user interactions, streaming,
    /// and cancellation use the same runtime contract for gateway and harness
    /// adapters. The executor-only method remains as a compatibility shim.
    async fn chat_stream_turn_with_services(
        &self,
        request: ChatTurnRequest,
        services: TurnServices,
    ) -> Result<ChatTurnStream, AiError> {
        self.chat_stream_turn_with_executor(request, services.tools)
            .await
    }
}
