// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Platform-side channel connector.
//!
//! After a plugin completes its handshake, Temps opens a WebSocket to the
//! plugin's `/_temps/channel` endpoint.  The connection is kept alive for the
//! plugin's lifetime and serves two purposes:
//!
//! 1. **Plugin → Platform requests** — the plugin asks for data (projects,
//!    environments, deployments) and the platform responds using its own
//!    database connection.  The plugin never sees the database.
//! 2. **Platform → Plugin events** — replaces the old `POST /_events`
//!    mechanism with a push over the already-open connection.
//!
//! Each plugin gets its own [`PluginChannel`] which tracks the WebSocket
//! sender half and the background reader task.

use std::sync::Arc;

use crate::api_read::{access_for, ApiAccess, ReadAuthority};
use crate::endpoint::PluginEndpoint;
use crate::grants::{PluginGrantService, PluginGrants, MAX_PROMPT_BYTES, MAX_SYSTEM_BYTES};
use futures::stream::StreamExt;
use futures::SinkExt;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};
use temps_auth::GrantedProjects;
use temps_plugin_protocol::channel::PluginHostPermission;
use temps_plugin_protocol::channel::*;
use temps_plugin_protocol::manifest::PluginCapability;
use temps_plugin_protocol::PluginEvent;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, warn};

static AI_CONCURRENCY: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(8)));

/// Outgoing messages queued for one plugin before back-pressure applies.
/// Responses wait for room (the reader stops taking new requests from a
/// plugin that does not drain its socket); events are dropped when full,
/// see [`PluginChannel::send_event`].
const OUTGOING_CHANNEL_CAPACITY: usize = 256;
/// How long a plugin has to accept the channel connection, and then to
/// answer its WebSocket upgrade. Attaching holds a lock shared by every
/// plugin, so neither wait may be open-ended.
const CHANNEL_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A live channel connection to a single plugin.
pub struct PluginChannel {
    /// Plugin name (for logging).
    plugin_name: String,
    /// Sender for outgoing messages (responses + events). Bounded by
    /// [`OUTGOING_CHANNEL_CAPACITY`] so a plugin that stops reading cannot
    /// grow the host's memory without limit.
    tx: mpsc::Sender<ChannelMessage>,
    /// Background task reading from the WebSocket.
    reader_task: JoinHandle<()>,
    /// Becomes `true` when the plugin's side of the channel is gone.
    closed: tokio::sync::watch::Receiver<bool>,
    grant_service: PluginGrantService,
    actor_id: String,
    host_permissions: Vec<PluginHostPermission>,
}

/// Most platform permissions one manifest can ask for. Far above the number
/// there are; entries beyond it are ignored.
pub(crate) const MAX_API_PERMISSION_REQUESTS: usize = 300;

/// What an approved manifest asks to be allowed, as one channel enforces it.
#[derive(Debug, Clone, Default)]
pub struct RequestedAccess {
    pub capabilities: Vec<PluginCapability>,
    pub host_permissions: Vec<PluginHostPermission>,
    pub api_permissions: Vec<temps_plugin_protocol::ApiPermissionRequest>,
}

impl RequestedAccess {
    pub fn of(manifest: &temps_plugin_protocol::PluginManifest) -> Self {
        Self {
            capabilities: manifest.capabilities.clone(),
            host_permissions: manifest.host_permissions.clone(),
            api_permissions: manifest
                .api_permissions
                .iter()
                .take(MAX_API_PERMISSION_REQUESTS)
                .cloned()
                .collect(),
        }
    }
}

impl PluginChannel {
    /// Open a WebSocket channel to a plugin, on its socket or service address.
    ///
    /// Returns `None` if the connection fails (the plugin may not support
    /// the channel yet — this is not fatal).
    #[allow(clippy::too_many_arguments)] // Explicit security dependencies stay visible at the process boundary.
    pub async fn connect(
        endpoint: &PluginEndpoint,
        plugin_name: String,
        db: Arc<DatabaseConnection>,
        host_api: Arc<HostApiSlot>,
        requested: RequestedAccess,
        declared_events: Vec<temps_plugin_protocol::watch::PublishedEvent>,
        watch_ready: Arc<tokio::sync::Notify>,
        binary_sha256: String,
        source_identity: String,
        defer_actor_commit: bool,
        ai_service: Arc<tokio::sync::RwLock<Option<Arc<dyn temps_ai::AiService>>>>,
        audit_service: Arc<tokio::sync::RwLock<Option<Arc<dyn temps_core::AuditLogger>>>>,
        auth_secret: &str,
    ) -> Option<Self> {
        let endpoint_text = endpoint.to_string();
        let grant_service = PluginGrantService::new(db.clone());
        let actor_result = if defer_actor_commit {
            grant_service
                .prepare_actor(&plugin_name, &source_identity)
                .await
        } else {
            grant_service
                .ensure_actor(&plugin_name, &binary_sha256, &source_identity)
                .await
        };
        let actor = match actor_result {
            Ok(grants) => grants.actor,
            Err(error) => {
                warn!(plugin = %plugin_name, error = %error, "Cannot bind durable plugin actor");
                return None;
            }
        };
        let bound_actor_id = actor.id;
        let channel_actor_id = bound_actor_id.clone();
        let channel_grants = grant_service.clone();
        let channel_permissions = requested.host_permissions.clone();

        // Connect to the plugin and upgrade to WebSocket. tokio-tungstenite
        // only dials TCP itself, so the handshake runs over the stream this
        // host opened, whichever kind it is.
        info!(
            plugin = %plugin_name,
            endpoint = %endpoint_text,
            "Opening platform channel to plugin"
        );

        let stream = match tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, endpoint.connect())
            .await
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the plugin did not accept the connection in time",
                ))
            }) {
            Ok(s) => {
                debug!(
                    plugin = %plugin_name,
                    "Connected to plugin for channel"
                );
                s
            }
            Err(e) => {
                warn!(
                    plugin = %plugin_name,
                    "Cannot connect to plugin for channel: {} ({})",
                    endpoint_text, e
                );
                return None;
            }
        };

        let uri = format!("ws://{}{}", endpoint.host_header(), PLUGIN_CHANNEL_PATH);
        let mut request = match uri.into_client_request() {
            Ok(request) => request,
            Err(error) => {
                warn!(plugin = %plugin_name, "Cannot build channel handshake: {error}");
                return None;
            }
        };
        let auth_header = match auth_secret.parse() {
            Ok(value) => value,
            Err(error) => {
                warn!(plugin = %plugin_name, "Cannot encode channel authentication: {error}");
                return None;
            }
        };
        request
            .headers_mut()
            .insert(temps_plugin_protocol::headers::AUTH_SIGNATURE, auth_header);
        // A service that accepts the connection and never answers the upgrade
        // would otherwise hold the attachment of every plugin behind it.
        let upgrade = tokio::time::timeout(
            CHANNEL_OPEN_TIMEOUT,
            tokio_tungstenite::client_async(request, stream),
        )
        .await;
        let Ok(upgrade) = upgrade else {
            warn!(
                plugin = %plugin_name,
                "The plugin did not answer the channel handshake within {} seconds",
                CHANNEL_OPEN_TIMEOUT.as_secs()
            );
            return None;
        };
        let ws_stream = match upgrade {
            Ok((ws, _resp)) => {
                debug!(
                    plugin = %plugin_name,
                    "WebSocket handshake succeeded for channel"
                );
                ws
            }
            Err(e) => {
                warn!(
                    plugin = %plugin_name,
                    "WebSocket handshake failed for channel: {} ({})",
                    endpoint_text, e
                );
                return None;
            }
        };

        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        // Outgoing message channel — lets the reader task and event pushes
        // share a single send path without locking.
        let (msg_tx, mut msg_rx) = mpsc::channel::<ChannelMessage>(OUTGOING_CHANNEL_CAPACITY);

        // Spawn writer task: forwards from mpsc channel to WebSocket.
        let writer_plugin_name = plugin_name.clone();
        tokio::spawn(async move {
            while let Some(msg) = msg_rx.recv().await {
                let json = match serde_json::to_string(&msg) {
                    Ok(j) => j,
                    Err(e) => {
                        error!(
                            plugin = %writer_plugin_name,
                            "Failed to serialize channel message: {}", e
                        );
                        continue;
                    }
                };
                if let Err(e) = ws_tx.send(Message::Text(json.into())).await {
                    debug!(
                        plugin = %writer_plugin_name,
                        "Channel WebSocket write error (plugin may have shut down): {}", e
                    );
                    break;
                }
            }
        });

        // Spawn reader task: reads requests from the plugin, dispatches
        // them, and sends responses through msg_tx.
        let reader_tx = msg_tx.clone();
        let reader_plugin_name = plugin_name.clone();
        let (closed_tx, closed) = tokio::sync::watch::channel(false);
        let reader_task = tokio::spawn(async move {
            while let Some(frame) = ws_rx.next().await {
                let text = match frame {
                    Ok(Message::Text(t)) => t,
                    Ok(Message::Close(_)) => {
                        debug!(plugin = %reader_plugin_name, "Plugin closed channel");
                        break;
                    }
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                    Ok(_) => continue,
                    Err(e) => {
                        debug!(
                            plugin = %reader_plugin_name,
                            "Channel read error: {}", e
                        );
                        break;
                    }
                };

                let msg: ChannelMessage = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(e) => {
                        // A plugin built against a newer Temps can name a call
                        // this build has no variant for, and the envelope then
                        // fails to deserialize as a whole. Answer it: leaving
                        // the plugin's request unreplied hangs its caller until
                        // the channel closes, which looks like a freeze rather
                        // than an incompatibility.
                        match peek_request_id(&text) {
                            Some(id) => {
                                warn!(
                                    plugin = %reader_plugin_name,
                                    "Unsupported channel request {}: {}", id, e
                                );
                                let _ = reader_tx
                                    .send(ChannelMessage::Response(ChannelResponse::err(
                                        id,
                                        ChannelErrorCode::MethodNotFound,
                                        format!(
                                            "This Temps build does not support that channel \
                                             call ({e}); rebuild the plugin against this version"
                                        ),
                                    )))
                                    .await;
                            }
                            None => warn!(
                                plugin = %reader_plugin_name,
                                "Invalid channel message from plugin: {}", e
                            ),
                        }
                        continue;
                    }
                };

                match msg {
                    ChannelMessage::Request(req) => {
                        let response = dispatch_request(
                            &reader_plugin_name,
                            &db,
                            &host_api,
                            &requested,
                            &declared_events,
                            &watch_ready,
                            &grant_service,
                            &bound_actor_id,
                            &binary_sha256,
                            &ai_service,
                            &audit_service,
                            &req,
                        )
                        .await;
                        let _ = reader_tx.send(ChannelMessage::Response(response)).await;
                    }
                    _ => {
                        warn!(
                            plugin = %reader_plugin_name,
                            "Unexpected message type from plugin (expected Request)"
                        );
                    }
                }
            }

            debug!(plugin = %reader_plugin_name, "Channel reader task exiting");
            let _ = closed_tx.send(true);
        });

        info!(
            plugin = %plugin_name,
            "Platform channel connected"
        );

        Some(Self {
            plugin_name,
            tx: msg_tx,
            reader_task,
            closed,
            grant_service: channel_grants,
            actor_id: channel_actor_id,
            host_permissions: channel_permissions,
        })
    }

    /// A signal that turns `true` once the plugin's side of the channel is
    /// gone: its process exited, or the container of its service stopped.
    pub(crate) fn closed(&self) -> tokio::sync::watch::Receiver<bool> {
        self.closed.clone()
    }

    /// Push a platform event to the plugin over the channel.
    ///
    /// Never blocks the caller: when the plugin has
    /// [`OUTGOING_CHANNEL_CAPACITY`] messages it has not read yet, the event is
    /// dropped and an error says so, rather than queueing without bound.
    pub fn send_event(&self, event: PluginEvent) -> Result<(), String> {
        self.tx
            .try_send(ChannelMessage::Event(ChannelEvent { event }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => format!(
                    "Channel full for plugin '{}' ({} unread messages); event dropped",
                    self.plugin_name, OUTGOING_CHANNEL_CAPACITY
                ),
                mpsc::error::TrySendError::Closed(_) => {
                    format!("Channel closed for plugin '{}'", self.plugin_name)
                }
            })
    }

    /// The actor this channel was opened for.
    pub(crate) fn actor_id(&self) -> &str {
        &self.actor_id
    }

    /// Whether the plugin may be sent an event of `project_id` right now.
    pub async fn can_receive_event(&self, project_id: Option<i32>) -> bool {
        self.grant_service
            .get(&self.plugin_name)
            .await
            .is_ok_and(|grants| {
                grants.actor.id == self.actor_id
                    && self
                        .host_permissions
                        .contains(&PluginHostPermission::EventsRead)
                    && grants.config.delivers_event_of(project_id)
            })
    }

    /// Check if the channel is still alive.
    pub fn is_alive(&self) -> bool {
        !self.reader_task.is_finished()
    }
}

impl Drop for PluginChannel {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

/// Recover just the correlation id from a request this build cannot parse.
///
/// Deliberately minimal: it must succeed on messages the strongly-typed
/// deserializer rejected, so it looks at nothing but `id`.
fn peek_request_id(text: &str) -> Option<u64> {
    #[derive(serde::Deserialize)]
    struct IdOnly {
        id: u64,
    }
    serde_json::from_str::<IdOnly>(text).ok().map(|p| p.id)
}

// ── Host API bridge ────────────────────────────────────────────────────

/// Runs an [`ApiCall`] against the platform's own HTTP router.
///
/// A trait rather than a concrete type because this crate must not know how
/// the console assembles its router — and cannot, since the router contains
/// this crate's own routes. The console builds the router, then hands an
/// implementation back through
/// [`crate::service::ExternalPluginsService::set_host_api`].
#[async_trait::async_trait]
pub trait HostApiBridge: Send + Sync {
    /// Dispatch `call` as `plugin`, resolving the acting user from the
    /// call's actor token.
    ///
    /// The answer names that user, so a change the plugin makes can be
    /// recorded against both of them.
    ///
    /// `access` is what the call may use, decided before it gets here.
    async fn call(
        &self,
        plugin: &str,
        call: ApiCall,
        access: ApiAccess,
    ) -> Result<DelegatedCall, ChannelError>;
}

/// What the platform answered to a delegated call, and whom it was made as.
#[derive(Debug)]
pub struct DelegatedCall {
    /// The response of the platform's own handler.
    pub result: ApiCallResult,
    /// The user whose actor token authorised the call.
    pub acting_user_id: i32,
    /// What a narrowed read used, when the call was one.
    pub read: Option<DelegatedRead>,
}

/// What a read made with granted platform permissions used.
#[derive(Debug, Clone)]
pub struct DelegatedRead {
    /// The permissions the handler's guards asked for and got.
    pub permissions: Vec<String>,
    /// The projects they let through.
    pub project_ids: Vec<i32>,
    /// Why the answer is withheld, when it is.
    pub refused: Option<ChannelError>,
}

/// Late-bound holder for the [`HostApiBridge`].
///
/// Channels are opened while plugins start, which is *before* the console
/// has finished assembling the router they will call into — the router
/// contains this crate's own routes, so it cannot exist first. The slot is
/// therefore shared at connect time and read on each call, so a plugin that
/// connected during startup still reaches the router once it exists.
pub type HostApiSlot = tokio::sync::RwLock<Option<Arc<dyn HostApiBridge>>>;

// ── Request dispatch ───────────────────────────────────────────────────

/// Route a plugin request to the handler that serves it.
///
/// The match is exhaustive over [`PlatformCallRequest`] with no catch-all
/// arm: adding a call to the protocol without handling it here is a compile
/// error, which is the point of the typed protocol. A method this build does
/// not know cannot reach here at all — it fails to deserialize, and the
/// reader loop answers `MethodNotFound`.
#[allow(clippy::too_many_arguments)] // Dispatcher receives each independently-auditable authority source explicitly.
pub(crate) async fn dispatch_request(
    plugin_name: &str,
    db: &DatabaseConnection,
    host_api: &HostApiSlot,
    requested: &RequestedAccess,
    declared_events: &[temps_plugin_protocol::watch::PublishedEvent],
    watch_ready: &tokio::sync::Notify,
    grants: &PluginGrantService,
    bound_actor_id: &str,
    digest: &str,
    ai_service: &tokio::sync::RwLock<Option<Arc<dyn temps_ai::AiService>>>,
    audit_service: &tokio::sync::RwLock<Option<Arc<dyn temps_core::AuditLogger>>>,
    req: &ChannelRequest,
) -> ChannelResponse {
    debug!(
        plugin = %plugin_name,
        method = %req.call.method_name(),
        id = req.id,
        "Dispatching channel request"
    );

    let current = match grants.get(plugin_name).await {
        Ok(value) => value,
        Err(error) => {
            return ChannelResponse::err(
                req.id,
                ChannelErrorCode::PermissionDenied,
                format!("Plugin actor authorization failed: {error}"),
            );
        }
    };
    if current.actor.id != bound_actor_id {
        return ChannelResponse::err(
            req.id,
            ChannelErrorCode::PermissionDenied,
            "This channel belongs to a replaced plugin actor",
        );
    }
    let effective = |permission| {
        requested.host_permissions.contains(&permission)
            && current.config.permissions.contains(&permission)
    };
    // How a read of the platform's API is made. Decided before the audit
    // entry, so a refused one is recorded as denied.
    let read_access = match &req.call {
        PlatformCallRequest::ApiCall(call) if !call.method.is_mutating() => Some(access_for(
            plugin_name,
            call,
            &ReadAuthority {
                config: &current.config,
                requested: &requested.api_permissions,
                api_read: effective(PluginHostPermission::ApiRead)
                    && requested.capabilities.contains(&PluginCapability::ApiRead),
            },
        )),
        _ => None,
    };
    let narrowed = matches!(read_access, Some(Ok(ApiAccess::Granted(_))));
    let required_permission = match &req.call {
        PlatformCallRequest::GetProject(_) | PlatformCallRequest::ListProjects(_) => {
            Some(PluginHostPermission::ProjectsRead)
        }
        PlatformCallRequest::GetEnvironment(_) | PlatformCallRequest::ListEnvironments(_) => {
            Some(PluginHostPermission::EnvironmentsRead)
        }
        PlatformCallRequest::GetDeployment(_)
        | PlatformCallRequest::GetLastDeployment(_)
        | PlatformCallRequest::ListDeployments(_) => Some(PluginHostPermission::DeploymentsRead),
        // The platform permissions the call turns out to need decide instead.
        PlatformCallRequest::ApiCall(_) if narrowed => None,
        PlatformCallRequest::ApiCall(call) => Some(if call.method.is_mutating() {
            PluginHostPermission::ApiWrite
        } else {
            PluginHostPermission::ApiRead
        }),
        PlatformCallRequest::GenerateAi(_) => Some(PluginHostPermission::AiGenerate),
        PlatformCallRequest::GetHostCapabilities(_) | PlatformCallRequest::PublishWatchEvent(_) => {
            None
        }
    };
    // A change must also fall inside what an administrator allowed the plugin
    // to change. Decided before the audit entry, so a call outside that scope
    // is recorded as denied and never reaches the router.
    let scope_denial = match &req.call {
        PlatformCallRequest::ApiCall(call)
            if call.method.is_mutating() && effective(PluginHostPermission::ApiWrite) =>
        {
            write_denial(plugin_name, db, &current.config, call).await
        }
        _ => None,
    };
    let read_refused = matches!(read_access, Some(Err(_)));
    let allowed =
        required_permission.is_none_or(effective) && scope_denial.is_none() && !read_refused;
    let Some(auditor) = audit_service.read().await.clone() else {
        return ChannelResponse::err(
            req.id,
            ChannelErrorCode::Internal,
            "Plugin host-operation audit service is unavailable",
        );
    };
    let audit = PluginHostOperationAudit {
        actor: PluginAuditActor {
            id: current.actor.id.clone(),
            name: plugin_name.to_string(),
            kind: "plugin",
        },
        operation: req.call.method_name().to_string(),
        request_id: req.id,
        permission: required_permission.map(|p| p.as_str().to_string()),
        outcome: if allowed { "allowed" } else { "denied" },
        api_read: ApiReadAudit::of(&req.call).map(|entry| ApiReadAudit {
            reason: match &read_access {
                Some(Err(error)) => error.reason,
                _ => None,
            },
            ..entry
        }),
    };
    if auditor.create_audit_log(&audit).await.is_err() {
        return ChannelResponse::err(
            req.id,
            ChannelErrorCode::Internal,
            "Plugin host operation was stopped because its security audit could not be recorded",
        );
    }
    let denied = |permission: PluginHostPermission| {
        ChannelError::denied(
            if requested.host_permissions.contains(&permission) {
                DenialReason::NotGranted
            } else {
                DenialReason::NotRequested
            },
            format!(
                "Plugin '{plugin_name}' lacks current '{}' permission",
                permission.as_str()
            ),
        )
    };
    // Set once a delegated call reached the platform's handler: the user it
    // was made as and the status the handler answered.
    let mut delegated: Option<(i32, u16)> = None;
    let mut api_read = ApiReadAudit::of(&req.call);
    let outcome = match &req.call {
        PlatformCallRequest::GetProject(_)
        | PlatformCallRequest::ListProjects(_)
        | PlatformCallRequest::GetEnvironment(_)
        | PlatformCallRequest::ListEnvironments(_)
        | PlatformCallRequest::GetDeployment(_)
        | PlatformCallRequest::GetLastDeployment(_)
        | PlatformCallRequest::ListDeployments(_) => match required_permission {
            Some(permission) if effective(permission) => {
                let reach = ReadReach {
                    plugin_name,
                    permission,
                    projects: current.config.projects_of(permission),
                };
                handle_project_data(db, &req.call, &reach).await
            }
            Some(permission) => Err(denied(permission)),
            None => Err(ChannelError::new(
                ChannelErrorCode::Internal,
                "This call names no permission, so it was not run",
            )),
        },
        PlatformCallRequest::ApiCall(call) => {
            let permission = if call.method.is_mutating() {
                PluginHostPermission::ApiWrite
            } else {
                PluginHostPermission::ApiRead
            };
            let served = match (scope_denial, read_access) {
                (Some(denial), _) | (None, Some(Err(denial))) => Err(denial),
                (None, Some(Ok(access @ ApiAccess::Granted(_)))) => {
                    call_host_api(plugin_name, host_api, call.clone(), access).await
                }
                (None, Some(Ok(ApiAccess::Caller)) | None) if effective(permission) => {
                    handle_api_call(plugin_name, host_api, &requested.capabilities, call.clone())
                        .await
                }
                (None, Some(Ok(ApiAccess::Caller)) | None) => Err(denied(permission)),
            };
            served.and_then(|answer| {
                delegated = Some((answer.acting_user_id, answer.result.status));
                if let Some(entry) = &mut api_read {
                    entry.acting_user_id = Some(answer.acting_user_id);
                }
                if let (Some(entry), Some(read)) = (&mut api_read, answer.read) {
                    entry.permissions = read.permissions;
                    entry.project_ids = read.project_ids;
                    if let Some(refused) = read.refused {
                        entry.reason = refused.reason;
                        return Err(refused);
                    }
                }
                Ok(PlatformCallResponse::ApiCall(answer.result))
            })
        }
        PlatformCallRequest::PublishWatchEvent(event) => {
            let valid = declared_events.iter().any(|decl| {
                decl.event_type == event.source
                    && decl.is_valid()
                    && decl.subject(&event.attributes, false).as_deref()
                        == Some(event.subject.as_str())
            });
            if valid {
                crate::watches::publish(watch_ready, db, plugin_name, bound_actor_id, digest, event)
                    .await
                    .map(PlatformCallResponse::PublishWatchEvent)
            } else {
                Err(ChannelError::new(
                    ChannelErrorCode::InvalidParams,
                    "Undeclared event, invalid attributes or incorrect watch subject",
                ))
            }
        }
        PlatformCallRequest::GetHostCapabilities(_) => {
            Ok(PlatformCallResponse::GetHostCapabilities(
                host_capabilities(&current, requested, ai_service).await,
            ))
        }
        PlatformCallRequest::GenerateAi(request) => {
            if effective(PluginHostPermission::AiGenerate) {
                handle_generate_ai(plugin_name, grants, &current, ai_service, request.clone()).await
            } else {
                Err(denied(PluginHostPermission::AiGenerate))
            }
        }
    };

    if allowed {
        let completion = PluginHostOperationAudit {
            actor: PluginAuditActor {
                id: current.actor.id.clone(),
                name: plugin_name.to_string(),
                kind: "plugin",
            },
            operation: req.call.method_name().to_string(),
            request_id: req.id,
            permission: required_permission.map(|permission| permission.as_str().to_string()),
            outcome: match &outcome {
                // The plugin is shown the status, and nothing was read.
                Ok(_) if narrowed && delegated.is_some_and(|(_, status)| status >= 500) => "failed",
                Ok(_) => "succeeded",
                // Reached the platform and was refused there.
                Err(error) if narrowed && error.reason.is_some() => "denied",
                Err(_) => "failed",
            },
            api_read,
        };
        if auditor.create_audit_log(&completion).await.is_err() {
            error!(plugin_actor_id = %current.actor.id, plugin = %plugin_name, request_id = req.id, "Plugin host operation outcome audit failed after execution");
        }
    }

    // A change is recorded once more, against the user it was made as. The
    // handler's own entry names that user but not the plugin, and the entries
    // above name the plugin but no user; this one ties the two together.
    if let (PlatformCallRequest::ApiCall(call), Some((acting_user_id, status))) =
        (&req.call, delegated)
    {
        if call.method.is_mutating() {
            let change = PluginChangeAudit {
                actor: PluginAuditActor {
                    id: current.actor.id.clone(),
                    name: plugin_name.to_string(),
                    kind: "plugin",
                },
                acting_user_id,
                method: call.method.as_str(),
                path: call.path.clone(),
                status,
                request_id: req.id,
            };
            if auditor.create_audit_log(&change).await.is_err() {
                error!(plugin_actor_id = %current.actor.id, plugin = %plugin_name, acting_user_id, method = call.method.as_str(), path = %call.path, status, request_id = req.id, "A change made through a plugin could not be recorded against its user");
            }
        }
    }

    match outcome {
        Ok(result) => ChannelResponse::ok(req.id, result),
        Err(err) => ChannelResponse {
            id: req.id,
            outcome: CallOutcome::Err(err),
        },
    }
}

/// What the plugin may do right now: what its manifest asks for and an
/// administrator granted.
async fn host_capabilities(
    current: &PluginGrants,
    requested: &RequestedAccess,
    ai_service: &tokio::sync::RwLock<Option<Arc<dyn temps_ai::AiService>>>,
) -> HostCapabilities {
    let ai = ai_service.read().await.clone();
    let configured = match ai {
        Some(service) => service.is_available().await,
        None => false,
    };
    let config = &current.config;
    HostCapabilities {
        actor: current.actor.clone(),
        permissions: config
            .permissions
            .iter()
            .copied()
            .filter(|permission| requested.host_permissions.contains(permission))
            .collect(),
        api_permissions: config
            .api_permissions
            .iter()
            .flatten()
            .filter(|scope| {
                requested
                    .api_permissions
                    .iter()
                    .any(|request| request.permission == scope.permission)
            })
            .map(|scope| ApiPermissionGrant {
                permission: scope.permission.clone(),
                project_ids: scope.project_ids.clone(),
            })
            .collect(),
        ai: PluginAiCapability {
            configured,
            reason: (!configured).then(|| "No host AI provider is configured".to_string()),
            setup_path: "/settings/ai-providers".into(),
            daily_call_limit: config.ai_daily_call_limit,
            max_output_tokens: config.ai_max_output_tokens,
            max_prompt_bytes: MAX_PROMPT_BYTES,
        },
    }
}

/// A change a plugin made, or tried to make, on behalf of a user.
///
/// Written after the platform's handler answered, so `status` is what that
/// handler decided: the entry says who asked (the user), through what (the
/// plugin) and whether it went through.
#[derive(serde::Serialize)]
struct PluginChangeAudit {
    actor: PluginAuditActor,
    acting_user_id: i32,
    method: &'static str,
    path: String,
    status: u16,
    request_id: u64,
}

impl PluginChangeAudit {
    fn made(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

impl temps_core::audit::AuditOperation for PluginChangeAudit {
    fn operation_type(&self) -> String {
        if self.made() {
            "EXTERNAL_PLUGIN_CHANGE_MADE"
        } else {
            "EXTERNAL_PLUGIN_CHANGE_REFUSED"
        }
        .to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.acting_user_id)
    }
    fn ip_address(&self) -> Option<String> {
        None
    }
    fn user_agent(&self) -> &str {
        "external-plugin-channel"
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

#[derive(serde::Serialize)]
struct PluginHostOperationAudit {
    actor: PluginAuditActor,
    operation: String,
    request_id: u64,
    permission: Option<String>,
    outcome: &'static str,
    /// What was read, when the call read the platform's API.
    #[serde(skip_serializing_if = "Option::is_none")]
    api_read: Option<ApiReadAudit>,
}

/// The part of an audit entry that says which API was read, as whom, and with
/// which permissions.
#[derive(serde::Serialize)]
struct ApiReadAudit {
    method: &'static str,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    acting_user_id: Option<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    permissions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    project_ids: Vec<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<DenialReason>,
}

impl ApiReadAudit {
    /// The entry for `call`, when it reads the API. Without the query, which
    /// may hold what somebody searched for, also when it was put in the path.
    fn of(call: &PlatformCallRequest) -> Option<Self> {
        match call {
            PlatformCallRequest::ApiCall(call) if !call.method.is_mutating() => Some(Self {
                method: call.method.as_str(),
                path: call
                    .path
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(512)
                    .collect(),
                acting_user_id: None,
                permissions: Vec::new(),
                project_ids: Vec::new(),
                reason: None,
            }),
            _ => None,
        }
    }
}

#[derive(serde::Serialize)]
struct PluginAuditActor {
    id: String,
    name: String,
    kind: &'static str,
}

impl temps_core::audit::AuditOperation for PluginHostOperationAudit {
    fn operation_type(&self) -> String {
        match self.outcome {
            "allowed" => "EXTERNAL_PLUGIN_HOST_OPERATION_ALLOWED",
            "denied" => "EXTERNAL_PLUGIN_HOST_OPERATION_DENIED",
            "succeeded" => "EXTERNAL_PLUGIN_HOST_OPERATION_SUCCEEDED",
            "failed" => "EXTERNAL_PLUGIN_HOST_OPERATION_FAILED",
            _ => "EXTERNAL_PLUGIN_HOST_OPERATION_FAILED",
        }
        .to_string()
    }
    fn user_id(&self) -> Option<i32> {
        None
    }
    fn ip_address(&self) -> Option<String> {
        None
    }
    fn user_agent(&self) -> &str {
        "external-plugin-channel"
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Why a changing call falls outside what the plugin may change, if it does.
///
/// A path a plugin cannot delegate at all is left to [`handle_api_call`],
/// which refuses it as it always did.
async fn write_denial(
    plugin_name: &str,
    db: &DatabaseConnection,
    config: &crate::grants::PluginGrantConfig,
    call: &ApiCall,
) -> Option<ChannelError> {
    use crate::scope::{WriteScope, WriteTarget};
    let target = WriteTarget::of_path(&call.path)?;
    let scope = WriteScope {
        areas: &config.write_areas,
        projects: config.write_project_ids.as_deref(),
    };
    let denied = |denial: crate::scope::WriteDenied| {
        ChannelError::new(ChannelErrorCode::PermissionDenied, denial.to_string())
    };
    if let Err(denial) = scope.allows_area(plugin_name, target) {
        return Some(denied(denial));
    }
    if !scope.limits_projects() {
        return None;
    }
    let project = match target_project(db, target, call).await {
        Ok(project) => project,
        Err(error) => {
            error!(plugin = %plugin_name, path = %call.path, %error, "Could not find the project a plugin call changes");
            return Some(ChannelError::new(
                ChannelErrorCode::Internal,
                format!(
                    "Temps could not check which project the call to {} changes, so plugin '{plugin_name}' was not allowed to make it; see the server log",
                    call.path
                ),
            ));
        }
    };
    scope.allows_project(plugin_name, project).err().map(denied)
}

/// The project a changing call belongs to.
async fn target_project(
    db: &DatabaseConnection,
    target: crate::scope::WriteTarget,
    call: &ApiCall,
) -> Result<crate::scope::TargetProject, sea_orm::DbErr> {
    use crate::scope::{PluginWriteArea, TargetProject, WriteTarget};
    use sea_orm::EntityTrait;
    let known =
        |project_id: Option<i32>| project_id.map_or(TargetProject::Unknown, TargetProject::Known);
    Ok(match target {
        WriteTarget::Record(PluginWriteArea::Projects, id) | WriteTarget::Within(_, id) => {
            TargetProject::Known(id)
        }
        WriteTarget::Record(PluginWriteArea::Environments, id) => known(
            temps_entities::environments::Entity::find_by_id(id)
                .one(db)
                .await?
                .map(|environment| environment.project_id),
        ),
        WriteTarget::Record(PluginWriteArea::Deployments, id) => known(
            temps_entities::deployments::Entity::find_by_id(id)
                .one(db)
                .await?
                .map(|deployment| deployment.project_id),
        ),
        WriteTarget::Collection(PluginWriteArea::Projects) => TargetProject::New,
        WriteTarget::Collection(_) => known(match &call.body {
            Some(CallBody::Json(body)) => body
                .decode::<crate::scope::NamedProject>()
                .ok()
                .and_then(|named| named.id()),
            _ => None,
        }),
    })
}

/// Serve an [`ApiCall`] through the platform's own router.
async fn handle_api_call(
    plugin_name: &str,
    host_api: &HostApiSlot,
    capabilities: &[PluginCapability],
    call: ApiCall,
) -> Result<DelegatedCall, ChannelError> {
    // Generic delegation is intentionally a narrow compatibility surface.
    // Privileged namespaces use dedicated brokers with their own limits.
    let allowed = crate::scope::WriteTarget::of_path(&call.path).is_some();
    if !allowed
        || call.path.contains("..")
        || call.path.contains('%')
        || call.path.contains('?')
        || call.path.contains('#')
    {
        return Err(ChannelError::new(
            ChannelErrorCode::PermissionDenied,
            format!(
                "Plugin '{plugin_name}' cannot delegate the protected API path '{}'",
                call.path
            ),
        ));
    }
    // Capability first: refuse before the request reaches the router, and
    // name what is missing. A plugin author debugging this alone cannot
    // guess "add api_write to your manifest" from a bare 403.
    let required = PluginCapability::for_method(call.method);
    if !capabilities.contains(&required) {
        return Err(ChannelError::new(
            ChannelErrorCode::PermissionDenied,
            format!(
                "Plugin '{plugin_name}' called {} {} but does not declare the '{}' capability; add it to the plugin manifest",
                call.method.as_str(),
                call.path,
                required.as_str()
            ),
        ));
    }

    call_host_api(plugin_name, host_api, call, ApiAccess::Caller).await
}

/// Hand a call to the platform's router.
async fn call_host_api(
    plugin_name: &str,
    host_api: &HostApiSlot,
    call: ApiCall,
    access: ApiAccess,
) -> Result<DelegatedCall, ChannelError> {
    // Say which capability is missing rather than a bare "unavailable": an
    // operator running an embedding build that never wired the bridge has no
    // other way to find out why every plugin API call fails.
    let Some(api) = host_api.read().await.clone() else {
        return Err(ChannelError::new(
            ChannelErrorCode::Internal,
            format!(
                "This Temps build did not wire the host API bridge, so plugin '{plugin_name}' \
                 cannot call the platform API over the channel"
            ),
        ));
    };
    api.call(plugin_name, call, access).await
}

async fn handle_generate_ai(
    plugin_name: &str,
    grant_service: &PluginGrantService,
    grants: &crate::grants::PluginGrants,
    ai_slot: &tokio::sync::RwLock<Option<Arc<dyn temps_ai::AiService>>>,
    request: GenerateAi,
) -> Result<PlatformCallResponse, ChannelError> {
    if request.prompt.len() > MAX_PROMPT_BYTES as usize
        || request
            .system
            .as_ref()
            .is_some_and(|s| s.len() > MAX_SYSTEM_BYTES)
        || request.purpose.is_empty()
        || request.purpose.len() > 64
        || !request
            .purpose
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(ChannelError::new(
            ChannelErrorCode::InvalidParams,
            "AI request exceeds the bounded input limits or has an invalid purpose",
        ));
    }
    if request
        .temperature
        .is_some_and(|value| !value.is_finite() || !(0.0..=2.0).contains(&value))
    {
        return Err(ChannelError::new(
            ChannelErrorCode::InvalidParams,
            "temperature must be finite and within 0..=2",
        ));
    }
    let max_tokens = request
        .max_tokens
        .unwrap_or(grants.config.ai_max_output_tokens);
    if max_tokens == 0 || max_tokens > grants.config.ai_max_output_tokens {
        return Err(ChannelError::new(
            ChannelErrorCode::InvalidParams,
            format!(
                "max_tokens must be within 1..={}",
                grants.config.ai_max_output_tokens
            ),
        ));
    }
    let Some(ai) = ai_slot.read().await.clone() else {
        return Err(ChannelError::new(
            ChannelErrorCode::Internal,
            "Host AI service is unavailable",
        ));
    };
    let permit = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        AI_CONCURRENCY.clone().acquire_owned(),
    )
    .await
    .map_err(|_| {
        ChannelError::new(
            ChannelErrorCode::Internal,
            "Host AI concurrency limit is busy",
        )
    })?
    .map_err(|_| {
        ChannelError::new(
            ChannelErrorCode::Internal,
            "Host AI concurrency limiter is closed",
        )
    })?;
    if !grant_service
        .consume_ai_call(grants, max_tokens)
        .await
        .map_err(|error| {
            ChannelError::new(
                ChannelErrorCode::Internal,
                format!("Cannot enforce plugin AI quota: {error}"),
            )
        })?
    {
        return Err(ChannelError::new(
            ChannelErrorCode::PermissionDenied,
            "Plugin AI daily call limit reached or permission was revoked",
        ));
    }
    info!(plugin_actor_id = %grants.actor.id, plugin = %plugin_name, purpose = %request.purpose, "Plugin AI operation allowed");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        ai.complete(temps_ai::AiRequest {
            purpose: format!("plugin.{}.{}", grants.actor.id, request.purpose),
            prompt: request.prompt,
            system: request.system,
            max_tokens: Some(max_tokens),
            temperature: request.temperature,
            ..Default::default()
        }),
    )
    .await;
    drop(permit);
    match result {
        Ok(Ok(response)) if response.text.len() <= 1_048_576 => {
            Ok(PlatformCallResponse::GenerateAi(GenerateAiResult {
                text: response.text,
                model: response.model,
            }))
        }
        Ok(Ok(_)) => Err(ChannelError::new(
            ChannelErrorCode::Internal,
            "Host AI response exceeded the 1 MiB channel limit",
        )),
        Ok(Err(_error)) => {
            warn!(plugin_actor_id = %grants.actor.id, plugin = %plugin_name, "Plugin AI operation failed; provider detail withheld");
            Err(ChannelError::new(
                ChannelErrorCode::Internal,
                "Host AI generation failed",
            ))
        }
        Err(_) => Err(ChannelError::new(
            ChannelErrorCode::Internal,
            "Host AI generation timed out",
        )),
    }
}

// ── Method handlers ────────────────────────────────────────────────────
//
// Each takes its own parameter struct and returns the response variant that
// belongs to it. Nothing parses JSON by hand any more: a missing or
// mistyped field is a deserialization failure on the envelope, reported
// once, instead of every handler re-implementing "missing required
// parameter".

/// The projects a host permission lets a plugin read.
struct ReadReach<'a> {
    plugin_name: &'a str,
    permission: PluginHostPermission,
    projects: GrantedProjects,
}

impl ReadReach<'_> {
    /// Refuse data of a project the permission is not granted for.
    fn admit(&self, project_id: i32) -> Result<(), ChannelError> {
        if self.projects.contains(project_id) {
            return Ok(());
        }
        Err(ChannelError::denied(
            DenialReason::NotGrantedForProject,
            format!(
                "Plugin '{}' may not read this: '{}' is not granted for the project it belongs to",
                self.plugin_name,
                self.permission.as_str()
            ),
        ))
    }
}

/// Serve a call that reads project data with a host permission, within the
/// projects that permission reaches.
async fn handle_project_data(
    db: &DatabaseConnection,
    call: &PlatformCallRequest,
    reach: &ReadReach<'_>,
) -> Result<PlatformCallResponse, ChannelError> {
    match call {
        PlatformCallRequest::GetProject(p) => {
            reach.admit(p.project_id)?;
            handle_get_project(db, p).await
        }
        PlatformCallRequest::ListProjects(p) => handle_list_projects(db, p, reach).await,
        PlatformCallRequest::GetEnvironment(p) => handle_get_environment(db, p, reach).await,
        PlatformCallRequest::ListEnvironments(p) => {
            reach.admit(p.project_id)?;
            handle_list_environments(db, p).await
        }
        PlatformCallRequest::GetDeployment(p) => handle_get_deployment(db, p, reach).await,
        PlatformCallRequest::GetLastDeployment(p) => {
            reach.admit(p.project_id)?;
            handle_get_last_deployment(db, p).await
        }
        PlatformCallRequest::ListDeployments(p) => {
            reach.admit(p.project_id)?;
            handle_list_deployments(db, p).await
        }
        PlatformCallRequest::ApiCall(_)
        | PlatformCallRequest::PublishWatchEvent(_)
        | PlatformCallRequest::GetHostCapabilities(_)
        | PlatformCallRequest::GenerateAi(_) => Err(ChannelError::new(
            ChannelErrorCode::Internal,
            "This call does not read project data",
        )),
    }
}

async fn handle_get_project(
    db: &DatabaseConnection,
    params: &GetProject,
) -> Result<PlatformCallResponse, ChannelError> {
    use temps_entities::projects;

    let project = projects::Entity::find_by_id(params.project_id)
        .filter(projects::Column::IsDeleted.eq(false))
        .one(db)
        .await
        .map_err(|e| db_error("project", e))?
        .ok_or_else(|| {
            ChannelError::new(
                ChannelErrorCode::NotFound,
                format!("Project {} not found", params.project_id),
            )
        })?;

    Ok(PlatformCallResponse::GetProject(project_to_info(&project)))
}

async fn handle_list_projects(
    db: &DatabaseConnection,
    _params: &ListProjects,
    reach: &ReadReach<'_>,
) -> Result<PlatformCallResponse, ChannelError> {
    use temps_entities::projects;

    let mut query = projects::Entity::find()
        .filter(projects::Column::IsDeleted.eq(false))
        .order_by_asc(projects::Column::Name);
    if let GrantedProjects::Only(only) = &reach.projects {
        query = query.filter(projects::Column::Id.is_in(only.iter().copied()));
    }
    let projects = query.all(db).await.map_err(|e| db_error("projects", e))?;

    Ok(PlatformCallResponse::ListProjects(
        projects.iter().map(project_to_info).collect(),
    ))
}

async fn handle_get_environment(
    db: &DatabaseConnection,
    params: &GetEnvironment,
    reach: &ReadReach<'_>,
) -> Result<PlatformCallResponse, ChannelError> {
    use temps_entities::environments;

    let env = environments::Entity::find_by_id(params.environment_id)
        .filter(environments::Column::DeletedAt.is_null())
        .one(db)
        .await
        .map_err(|e| db_error("environment", e))?
        .ok_or_else(|| {
            ChannelError::new(
                ChannelErrorCode::NotFound,
                format!("Environment {} not found", params.environment_id),
            )
        })?;

    reach.admit(env.project_id)?;
    Ok(PlatformCallResponse::GetEnvironment(environment_to_info(
        &env,
    )))
}

async fn handle_list_environments(
    db: &DatabaseConnection,
    params: &ListEnvironments,
) -> Result<PlatformCallResponse, ChannelError> {
    use temps_entities::environments;

    let envs = environments::Entity::find()
        .filter(environments::Column::ProjectId.eq(params.project_id))
        .filter(environments::Column::DeletedAt.is_null())
        .order_by_asc(environments::Column::Name)
        .all(db)
        .await
        .map_err(|e| db_error("environments", e))?;

    Ok(PlatformCallResponse::ListEnvironments(
        envs.iter().map(environment_to_info).collect(),
    ))
}

async fn handle_get_deployment(
    db: &DatabaseConnection,
    params: &GetDeployment,
    reach: &ReadReach<'_>,
) -> Result<PlatformCallResponse, ChannelError> {
    use temps_entities::deployments;

    let dep = deployments::Entity::find_by_id(params.deployment_id)
        .one(db)
        .await
        .map_err(|e| db_error("deployment", e))?
        .ok_or_else(|| {
            ChannelError::new(
                ChannelErrorCode::NotFound,
                format!("Deployment {} not found", params.deployment_id),
            )
        })?;

    reach.admit(dep.project_id)?;
    Ok(PlatformCallResponse::GetDeployment(deployment_to_info(
        &dep,
    )))
}

async fn handle_get_last_deployment(
    db: &DatabaseConnection,
    params: &GetLastDeployment,
) -> Result<PlatformCallResponse, ChannelError> {
    use temps_entities::deployments;

    let mut query = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(params.project_id))
        .order_by_desc(deployments::Column::CreatedAt);

    if let Some(env_id) = params.environment_id {
        query = query.filter(deployments::Column::EnvironmentId.eq(env_id));
    }

    let dep = query
        .one(db)
        .await
        .map_err(|e| db_error("deployment", e))?
        .ok_or_else(|| {
            ChannelError::new(
                ChannelErrorCode::NotFound,
                format!(
                    "No deployments found for project {}{}",
                    params.project_id,
                    params
                        .environment_id
                        .map(|e| format!(" environment {e}"))
                        .unwrap_or_default()
                ),
            )
        })?;

    Ok(PlatformCallResponse::GetLastDeployment(deployment_to_info(
        &dep,
    )))
}

async fn handle_list_deployments(
    db: &DatabaseConnection,
    params: &ListDeployments,
) -> Result<PlatformCallResponse, ChannelError> {
    use sea_orm::QuerySelect;
    use temps_entities::deployments;

    // Bounded regardless of what the plugin asks for: this runs against the
    // control-plane database, and an unbounded fetch on a busy project is a
    // memory spike on a small box.
    let limit = params.limit.unwrap_or(20).min(100);

    let mut query = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(params.project_id))
        .order_by_desc(deployments::Column::CreatedAt)
        .limit(limit);

    if let Some(env_id) = params.environment_id {
        query = query.filter(deployments::Column::EnvironmentId.eq(env_id));
    }

    let deps = query
        .all(db)
        .await
        .map_err(|e| db_error("deployments", e))?;

    Ok(PlatformCallResponse::ListDeployments(
        deps.iter().map(deployment_to_info).collect(),
    ))
}

/// Database failures are internal errors, and the plugin is told which
/// lookup failed so a plugin author can tell "no such project" from "the
/// control plane is unwell".
fn db_error(what: &str, e: sea_orm::DbErr) -> ChannelError {
    ChannelError::new(
        ChannelErrorCode::Internal,
        format!("Failed to read {what} from the control-plane database: {e}"),
    )
}

// ── Entity → DTO converters ────────────────────────────────────────────

fn format_dt(dt: &chrono::DateTime<chrono::Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn format_dt_opt(dt: &Option<chrono::DateTime<chrono::Utc>>) -> Option<String> {
    dt.as_ref().map(format_dt)
}

fn project_to_info(p: &temps_entities::projects::Model) -> ProjectInfo {
    ProjectInfo {
        id: p.id,
        name: p.name.clone(),
        slug: p.slug.clone(),
        repo_name: p.repo_name.clone(),
        repo_owner: p.repo_owner.clone(),
        main_branch: p.main_branch.clone(),
        preset: temps_presets::runtime_slug(p.preset, p.preset_config.as_ref()),
        source_type: format!("{:?}", p.source_type),
        created_at: format_dt(&p.created_at),
        updated_at: format_dt(&p.updated_at),
        last_deployment: format_dt_opt(&p.last_deployment),
        enable_preview_environments: p.enable_preview_environments,
    }
}

fn environment_to_info(e: &temps_entities::environments::Model) -> EnvironmentInfo {
    EnvironmentInfo {
        id: e.id,
        project_id: e.project_id,
        name: e.name.clone(),
        slug: e.slug.clone(),
        branch: e.branch.clone(),
        is_preview: e.is_preview,
        current_deployment_id: e.current_deployment_id,
        created_at: format_dt(&e.created_at),
        updated_at: format_dt(&e.updated_at),
    }
}

fn deployment_to_info(d: &temps_entities::deployments::Model) -> DeploymentInfo {
    DeploymentInfo {
        id: d.id,
        project_id: d.project_id,
        environment_id: d.environment_id,
        state: d.state.clone(),
        branch: d.branch_ref.clone(),
        tag: d.tag_ref.clone(),
        commit_sha: d.commit_sha.clone(),
        commit_message: d.commit_message.clone(),
        commit_author: d.commit_author.clone(),
        created_at: format_dt(&d.created_at),
        started_at: format_dt_opt(&d.started_at),
        finished_at: format_dt_opt(&d.finished_at),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use temps_ai::{AiError, AiRequest, AiResponse, AiService};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    #[test]
    fn test_format_dt() {
        let dt = chrono::DateTime::parse_from_rfc3339("2025-01-15T10:30:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(format_dt(&dt), "2025-01-15T10:30:00Z");
    }

    #[test]
    fn test_format_dt_opt_some() {
        let dt = chrono::DateTime::parse_from_rfc3339("2025-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            format_dt_opt(&Some(dt)),
            Some("2025-06-01T00:00:00Z".to_string())
        );
    }

    #[test]
    fn test_format_dt_opt_none() {
        assert_eq!(format_dt_opt(&None), None);
    }

    struct StubAi {
        response: Result<AiResponse, AiError>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl AiService for StubAi {
        async fn is_available(&self) -> bool {
            !matches!(self.response, Err(AiError::NotAvailable))
        }

        async fn complete(&self, _request: AiRequest) -> Result<AiResponse, AiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.response {
                Ok(response) => Ok(response.clone()),
                Err(AiError::NotAvailable) => Err(AiError::NotAvailable),
                Err(_) => Err(AiError::Provider {
                    purpose: "plugin.test".to_string(),
                    reason: "sensitive provider detail".to_string(),
                }),
            }
        }

        async fn chat_stream(
            &self,
            _request: temps_ai::ChatTurnRequest,
        ) -> Result<temps_ai::TokenStream, AiError> {
            Err(AiError::NotAvailable)
        }
    }

    async fn ai_test_grants(
        name: &str,
        daily_limit: u32,
    ) -> Option<(
        TestDatabase,
        PluginGrantService,
        crate::grants::PluginGrants,
    )> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable; skipping plugin AI broker test: {error}");
                return None;
            }
            Err(error) => panic!("failed to prepare plugin AI database: {error}"),
        };
        let service = PluginGrantService::new(database.connection_arc());
        service
            .ensure_actor(name, "sha256:test", &format!("repository:trusted/{name}"))
            .await
            .expect("create plugin actor");
        let grants = service
            .update(
                name,
                crate::grants::PluginGrantConfig {
                    permissions: vec![PluginHostPermission::AiGenerate],
                    ai_daily_call_limit: daily_limit,
                    ai_max_output_tokens: 128,
                    ..Default::default()
                },
            )
            .await
            .expect("grant plugin AI access");
        Some((database, service, grants))
    }

    fn ai_request() -> GenerateAi {
        GenerateAi {
            purpose: "summary".to_string(),
            prompt: "Summarize the deployment status".to_string(),
            system: None,
            max_tokens: Some(64),
            temperature: Some(0.2),
        }
    }

    #[tokio::test]
    async fn generate_ai_uses_host_service_and_returns_bounded_response() {
        let Some((_database, grant_service, grants)) = ai_test_grants("ai-success", 2).await else {
            return;
        };
        let ai = Arc::new(StubAi {
            response: Ok(AiResponse {
                text: "healthy".to_string(),
                json: None,
                model: "host-model".to_string(),
            }),
            calls: AtomicUsize::new(0),
        });
        let slot: tokio::sync::RwLock<Option<Arc<dyn AiService>>> =
            tokio::sync::RwLock::new(Some(ai.clone()));

        let response =
            handle_generate_ai("ai-success", &grant_service, &grants, &slot, ai_request())
                .await
                .expect("host AI generation succeeds");

        match response {
            PlatformCallResponse::GenerateAi(result) => {
                assert_eq!(result.text, "healthy");
                assert_eq!(result.model, "host-model");
            }
            other => panic!("unexpected response: {}", other.method_name()),
        }
        assert_eq!(ai.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn generate_ai_sanitizes_provider_failure() {
        let Some((_database, grant_service, grants)) = ai_test_grants("ai-failure", 2).await else {
            return;
        };
        let ai: Arc<dyn AiService> = Arc::new(StubAi {
            response: Err(AiError::Provider {
                purpose: "test".to_string(),
                reason: "sensitive provider detail".to_string(),
            }),
            calls: AtomicUsize::new(0),
        });
        let slot = tokio::sync::RwLock::new(Some(ai));

        let error = handle_generate_ai("ai-failure", &grant_service, &grants, &slot, ai_request())
            .await
            .expect_err("provider failure is returned");

        assert_eq!(error.code, ChannelErrorCode::Internal);
        assert_eq!(error.message, "Host AI generation failed");
        assert!(!error.message.contains("sensitive provider detail"));
    }

    #[tokio::test]
    async fn generate_ai_denies_unconfigured_and_exhausted_quota_without_provider_call() {
        let Some((_database, grant_service, grants)) = ai_test_grants("ai-quota", 0).await else {
            return;
        };
        let ai = Arc::new(StubAi {
            response: Ok(AiResponse {
                text: "must not run".to_string(),
                json: None,
                model: "host-model".to_string(),
            }),
            calls: AtomicUsize::new(0),
        });
        let configured: tokio::sync::RwLock<Option<Arc<dyn AiService>>> =
            tokio::sync::RwLock::new(Some(ai.clone()));
        let denied = handle_generate_ai(
            "ai-quota",
            &grant_service,
            &grants,
            &configured,
            ai_request(),
        )
        .await
        .expect_err("zero quota denies generation");
        assert_eq!(denied.code, ChannelErrorCode::PermissionDenied);
        assert_eq!(ai.calls.load(Ordering::SeqCst), 0);

        let missing: tokio::sync::RwLock<Option<Arc<dyn AiService>>> =
            tokio::sync::RwLock::new(None);
        let unavailable =
            handle_generate_ai("ai-quota", &grant_service, &grants, &missing, ai_request())
                .await
                .expect_err("missing host AI service fails");
        assert_eq!(unavailable.code, ChannelErrorCode::Internal);
        assert_eq!(unavailable.message, "Host AI service is unavailable");
    }

    fn change(method: HttpMethod, path: &str, body: Option<serde_json::Value>) -> ApiCall {
        ApiCall {
            method,
            path: path.to_string(),
            query: None,
            body: body.map(|value| CallBody::json(&value).expect("json body")),
            actor: ActorToken::new("unused: the scope is decided before the actor is"),
        }
    }

    fn scoped(
        areas: &[crate::scope::PluginWriteArea],
        projects: Option<Vec<i32>>,
    ) -> crate::grants::PluginGrantConfig {
        crate::grants::PluginGrantConfig {
            permissions: vec![PluginHostPermission::ApiWrite],
            write_areas: areas.to_vec(),
            write_project_ids: projects,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_must_fall_inside_the_areas_and_projects_an_administrator_allowed() {
        use crate::manager::services::tests::platform;
        use crate::scope::PluginWriteArea::{Deployments, Environments, Projects};
        let Some(platform) = platform("scoping what a plugin may change").await else {
            return;
        };
        let db = platform.db();
        let allowed = platform.service("allowed").await;
        let other = platform.service("other").await;
        let allowed_deployment = platform.deploy(allowed, 1).await;
        let other_deployment = platform.deploy(other, 1).await;
        let reason = |config: &crate::grants::PluginGrantConfig, call: ApiCall| {
            let db = db.clone();
            let config = config.clone();
            async move {
                write_denial("reports", db.as_ref(), &config, &call)
                    .await
                    .map(|denial| {
                        assert_eq!(denial.code, ChannelErrorCode::PermissionDenied);
                        denial.message
                    })
            }
        };

        // Write permission with no area chosen changes nothing.
        let nothing = scoped(&[], None);
        let denial = reason(&nothing, change(HttpMethod::Post, "/projects", None))
            .await
            .expect("no area was allowed");
        assert!(denial.contains("may not change projects"), "{denial}");
        assert!(denial.contains("Allowed: nothing"), "{denial}");

        // Only the chosen area may be changed, in any project.
        let deployments = scoped(&[Deployments], None);
        assert_eq!(
            reason(
                &deployments,
                change(
                    HttpMethod::Delete,
                    &format!("/deployments/{other_deployment}"),
                    None
                )
            )
            .await,
            None
        );
        let denial = reason(
            &deployments,
            change(
                HttpMethod::Patch,
                &format!("/environments/{}", allowed.environment_id),
                None,
            ),
        )
        .await
        .expect("environments were not allowed");
        assert!(denial.contains("may not change environments"), "{denial}");

        // Limited to one project: its records may change, others may not.
        let limited = scoped(
            &[Projects, Environments, Deployments],
            Some(vec![allowed.project_id]),
        );
        for path in [
            format!("/projects/{}", allowed.project_id),
            format!("/environments/{}", allowed.environment_id),
            format!("/deployments/{allowed_deployment}"),
        ] {
            assert_eq!(
                reason(&limited, change(HttpMethod::Put, &path, None)).await,
                None,
                "{path}"
            );
        }
        for path in [
            format!("/projects/{}", other.project_id),
            format!("/environments/{}", other.environment_id),
            format!("/deployments/{other_deployment}"),
        ] {
            let denial = reason(&limited, change(HttpMethod::Put, &path, None))
                .await
                .unwrap_or_else(|| panic!("{path} is outside the limit"));
            assert!(
                denial.contains(&format!("not project {}", other.project_id)),
                "{denial}"
            );
        }
        // A limited plugin cannot create a project, and a new environment or
        // deployment must name a project inside the limit.
        let denial = reason(&limited, change(HttpMethod::Post, "/projects", None))
            .await
            .expect("a new project is outside every limit");
        assert!(denial.contains("cannot create a project"), "{denial}");
        assert_eq!(
            reason(
                &limited,
                change(
                    HttpMethod::Post,
                    "/deployments",
                    Some(serde_json::json!({ "project_id": allowed.project_id }))
                )
            )
            .await,
            None
        );
        let denial = reason(
            &limited,
            change(
                HttpMethod::Post,
                "/deployments",
                Some(serde_json::json!({ "project_id": other.project_id })),
            ),
        )
        .await
        .expect("the named project is outside the limit");
        assert!(denial.contains("not project"), "{denial}");
        let denial = reason(&limited, change(HttpMethod::Post, "/environments", None))
            .await
            .expect("no project is named");
        assert!(denial.contains("does not say which project"), "{denial}");
        // A record that does not exist belongs to no allowed project.
        let denial = reason(
            &limited,
            change(HttpMethod::Delete, "/deployments/2147483600", None),
        )
        .await
        .expect("an unknown deployment is not inside the limit");
        assert!(denial.contains("does not say which project"), "{denial}");

        // The routes the platform really serves for a new environment and
        // for deploying an image are below their project: the area decides,
        // and the limit is checked against the project in the path.
        let environment_of = |project: i32| format!("/projects/{project}/environments");
        let deploy_to = |binding: crate::service_runtime::ServiceBinding| {
            format!(
                "/projects/{}/environments/{}/deploy/image",
                binding.project_id, binding.environment_id
            )
        };
        let denial = reason(
            &deployments,
            change(HttpMethod::Post, &environment_of(allowed.project_id), None),
        )
        .await
        .expect("environments were not allowed");
        assert!(denial.contains("may not change environments"), "{denial}");
        assert_eq!(
            reason(
                &deployments,
                change(HttpMethod::Post, &deploy_to(other), None)
            )
            .await,
            None
        );
        for path in [environment_of(allowed.project_id), deploy_to(allowed)] {
            assert_eq!(
                reason(&limited, change(HttpMethod::Post, &path, None)).await,
                None,
                "{path}"
            );
        }
        for path in [environment_of(other.project_id), deploy_to(other)] {
            let denial = reason(&limited, change(HttpMethod::Post, &path, None))
                .await
                .unwrap_or_else(|| panic!("{path} is outside the limit"));
            assert!(
                denial.contains(&format!("not project {}", other.project_id)),
                "{denial}"
            );
        }

        // A path a plugin cannot delegate at all is refused elsewhere, as before.
        assert_eq!(
            reason(&nothing, change(HttpMethod::Post, "/settings", None)).await,
            None
        );
    }

    /// A call to a route below a project reaches the platform; anything else
    /// below a project is still not delegated.
    #[tokio::test]
    async fn the_real_routes_for_environments_and_image_deployments_are_delegated() {
        let api = Arc::new(AnsweringApi {
            acting_user_id: 1,
            status: 201,
            calls: AtomicUsize::new(0),
        });
        let bridge: Arc<dyn HostApiBridge> = api.clone();
        let host_api: HostApiSlot = tokio::sync::RwLock::new(Some(bridge));
        let capabilities = [PluginCapability::ApiWrite];
        for path in [
            "/projects/7/environments",
            "/projects/7/environments/3/deploy/image",
        ] {
            let delegated = handle_api_call(
                "reports",
                &host_api,
                &capabilities,
                change(HttpMethod::Post, path, None),
            )
            .await
            .unwrap_or_else(|error| panic!("{path}: {}", error.message));
            assert_eq!(delegated.result.status, 201, "{path}");
        }
        assert_eq!(api.calls.load(Ordering::SeqCst), 2);
        for path in [
            "/projects/7/domains",
            "/projects/7/environments/3/settings",
            "/projects/7/environments/3/deploy/source",
        ] {
            let refused = handle_api_call(
                "reports",
                &host_api,
                &capabilities,
                change(HttpMethod::Post, path, None),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{path} is not delegated"));
            assert_eq!(refused.code, ChannelErrorCode::PermissionDenied, "{path}");
        }
        assert_eq!(api.calls.load(Ordering::SeqCst), 2);
    }

    /// Answers every delegated call as one user with one status, and counts
    /// the calls that reached it.
    struct AnsweringApi {
        acting_user_id: i32,
        status: u16,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl HostApiBridge for AnsweringApi {
        async fn call(
            &self,
            _plugin: &str,
            _call: ApiCall,
            access: ApiAccess,
        ) -> Result<DelegatedCall, ChannelError> {
            assert!(
                matches!(access, ApiAccess::Caller),
                "a plugin that asks for no platform permission is served as before"
            );
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(DelegatedCall {
                result: ApiCallResult {
                    status: self.status,
                    body: JsonBody::from_raw("{}"),
                },
                acting_user_id: self.acting_user_id,
                read: None,
            })
        }
    }

    /// Keeps what the dispatcher records: operation, user and the entry.
    #[derive(Default)]
    pub(crate) struct RecordedAudit {
        entries: std::sync::Mutex<Vec<(String, Option<i32>, serde_json::Value)>>,
    }

    impl RecordedAudit {
        pub(crate) fn of(&self, operation: &str) -> Vec<(Option<i32>, serde_json::Value)> {
            self.entries
                .lock()
                .expect("audit lock")
                .iter()
                .filter(|(recorded, _, _)| recorded == operation)
                .map(|(_, user, entry)| (*user, entry.clone()))
                .collect()
        }
    }

    #[async_trait]
    impl temps_core::AuditLogger for RecordedAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::audit::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let entry = serde_json::from_str(&operation.serialize()?).expect("audit entry is JSON");
            self.entries.lock().expect("audit lock").push((
                operation.operation_type(),
                operation.user_id(),
                entry,
            ));
            Ok(())
        }
    }

    /// The plugin `reports` as the channel reader sees it, so a call can be
    /// sent through the dispatcher the way the reader does.
    struct Reports {
        db: Arc<DatabaseConnection>,
        grants: PluginGrantService,
        actor_id: String,
        audit: Arc<RecordedAudit>,
    }

    impl Reports {
        async fn send(&self, api: Arc<AnsweringApi>, id: u64, call: ApiCall) -> ChannelResponse {
            let bridge: Arc<dyn HostApiBridge> = api;
            let host_api: HostApiSlot = tokio::sync::RwLock::new(Some(bridge));
            let auditor: Arc<dyn temps_core::AuditLogger> = self.audit.clone();
            let ai: tokio::sync::RwLock<Option<Arc<dyn AiService>>> =
                tokio::sync::RwLock::new(None);
            dispatch_request(
                "reports",
                self.db.as_ref(),
                &host_api,
                &RequestedAccess {
                    capabilities: vec![PluginCapability::ApiRead, PluginCapability::ApiWrite],
                    host_permissions: vec![
                        PluginHostPermission::ApiRead,
                        PluginHostPermission::ApiWrite,
                    ],
                    api_permissions: Vec::new(),
                },
                &[],
                &tokio::sync::Notify::new(),
                &self.grants,
                &self.actor_id,
                "sha256:test",
                &ai,
                &tokio::sync::RwLock::new(Some(auditor)),
                &ChannelRequest {
                    id,
                    call: PlatformCallRequest::ApiCall(call),
                },
            )
            .await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_made_through_a_plugin_is_recorded_with_the_plugin_and_the_user() {
        use crate::manager::services::tests::platform;
        let Some(platform) = platform("recording who changed what through a plugin").await else {
            return;
        };
        let db = platform.db();
        let grants = PluginGrantService::new(db.clone());
        let actor = grants
            .ensure_actor("reports", "sha256:test", "service:reports")
            .await
            .expect("create plugin actor")
            .actor
            .id;
        grants
            .update(
                "reports",
                crate::grants::PluginGrantConfig {
                    permissions: vec![
                        PluginHostPermission::ApiRead,
                        PluginHostPermission::ApiWrite,
                    ],
                    write_areas: vec![crate::scope::PluginWriteArea::Projects],
                    ..Default::default()
                },
            )
            .await
            .expect("allow the plugin to change projects");
        let audit = Arc::new(RecordedAudit::default());
        let reports = Reports {
            db: db.clone(),
            grants,
            actor_id: actor.clone(),
            audit: audit.clone(),
        };
        let api = |status| {
            Arc::new(AnsweringApi {
                acting_user_id: 7,
                status,
                calls: AtomicUsize::new(0),
            })
        };

        // A change the platform accepted names the plugin and the user.
        let accepted = api(200);
        let response = reports
            .send(
                accepted.clone(),
                41,
                change(HttpMethod::Patch, "/projects/3", None),
            )
            .await;
        assert!(matches!(response.outcome, CallOutcome::Ok(_)));
        assert_eq!(accepted.calls.load(Ordering::SeqCst), 1);
        let made = audit.of("EXTERNAL_PLUGIN_CHANGE_MADE");
        assert_eq!(made.len(), 1, "{made:?}");
        let (user, entry) = &made[0];
        assert_eq!(*user, Some(7), "the entry belongs to the acting user");
        assert_eq!(
            entry,
            &serde_json::json!({
                "actor": { "id": actor, "name": "reports", "kind": "plugin" },
                "acting_user_id": 7,
                "method": "PATCH",
                "path": "/projects/3",
                "status": 200,
                "request_id": 41,
            })
        );

        // A change the platform's own handler refused is recorded as refused,
        // against the same two.
        let refused = api(403);
        reports
            .send(refused, 42, change(HttpMethod::Delete, "/projects/3", None))
            .await;
        let refusals = audit.of("EXTERNAL_PLUGIN_CHANGE_REFUSED");
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert_eq!(refusals[0].0, Some(7));
        assert_eq!(refusals[0].1["actor"]["name"], "reports");
        assert_eq!(refusals[0].1["status"], 403);
        assert_eq!(refusals[0].1["method"], "DELETE");

        // Reading changes nothing, so it leaves no change entry.
        let read = api(200);
        reports
            .send(
                read.clone(),
                43,
                change(HttpMethod::Get, "/projects/3", None),
            )
            .await;
        assert_eq!(read.calls.load(Ordering::SeqCst), 1);

        // A change outside what the plugin may change never reaches the
        // platform, so no user made it: it is recorded as denied to the plugin.
        let outside = api(200);
        let response = reports
            .send(
                outside.clone(),
                44,
                change(HttpMethod::Delete, "/deployments/9", None),
            )
            .await;
        assert!(
            matches!(&response.outcome, CallOutcome::Err(error) if error.code == ChannelErrorCode::PermissionDenied)
        );
        assert_eq!(outside.calls.load(Ordering::SeqCst), 0);
        assert_eq!(audit.of("EXTERNAL_PLUGIN_HOST_OPERATION_DENIED").len(), 1);
        assert_eq!(audit.of("EXTERNAL_PLUGIN_CHANGE_MADE").len(), 1);
        assert_eq!(audit.of("EXTERNAL_PLUGIN_CHANGE_REFUSED").len(), 1);
    }

    /// A channel to `plugin_name` over `tx`, with no live socket behind it:
    /// `send_event` only touches the outgoing queue.
    fn channel_over(plugin_name: &str, tx: mpsc::Sender<ChannelMessage>) -> PluginChannel {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        PluginChannel {
            plugin_name: plugin_name.to_string(),
            tx,
            reader_task: tokio::spawn(async {}),
            grant_service: PluginGrantService::new(db),
            actor_id: "actor".to_string(),
            host_permissions: vec![PluginHostPermission::EventsRead],
            closed: tokio::sync::watch::channel(false).1,
        }
    }

    fn plugin_event(n: usize) -> PluginEvent {
        PluginEvent {
            id: n.to_string(),
            event_type: "deployment.succeeded".to_string(),
            timestamp: chrono::Utc::now(),
            project_id: Some(1),
            data: serde_json::json!({}),
        }
    }

    /// A plugin that stops reading gets 256 events queued, then each further
    /// event is refused at once with an error naming the plugin, instead of
    /// queueing without bound or blocking the publisher. Once the plugin
    /// reads one, there is room for one more.
    #[tokio::test]
    async fn an_event_for_a_full_channel_is_dropped_with_an_error_naming_the_plugin() {
        let (tx, mut rx) = mpsc::channel(OUTGOING_CHANNEL_CAPACITY);
        let channel = channel_over("slow-plugin", tx);
        for n in 0..256 {
            channel
                .send_event(plugin_event(n))
                .unwrap_or_else(|e| panic!("event {n} fits in the queue: {e}"));
        }

        let error = channel
            .send_event(plugin_event(256))
            .expect_err("the 257th unread event is dropped");
        assert_eq!(
            error,
            "Channel full for plugin 'slow-plugin' (256 unread messages); event dropped"
        );

        let Some(ChannelMessage::Event(first)) = rx.recv().await else {
            panic!("the oldest queued message is an event");
        };
        assert_eq!(first.event.id, "0", "queued events are kept, not replaced");
        channel
            .send_event(plugin_event(257))
            .expect("one read frees one slot");
    }

    /// When the plugin's writer is gone, an event is refused with an error
    /// naming the plugin rather than vanishing silently.
    #[tokio::test]
    async fn an_event_for_a_closed_channel_is_refused_with_an_error_naming_the_plugin() {
        let (tx, rx) = mpsc::channel(OUTGOING_CHANNEL_CAPACITY);
        let channel = channel_over("gone-plugin", tx);
        drop(rx);

        let error = channel
            .send_event(plugin_event(0))
            .expect_err("a closed channel takes no event");
        assert_eq!(error, "Channel closed for plugin 'gone-plugin'");
    }
}
