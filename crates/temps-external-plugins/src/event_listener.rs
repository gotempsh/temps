// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Plugin event listener — subscribes to the job queue and delivers
//! platform events to external plugins over their Unix domain sockets.
//!
//! This mirrors the [`WebhookEventListener`] pattern from `temps-webhooks`:
//! subscribe to the broadcast `JobQueue`, map `Job` variants to `PluginEvent`
//! structs, and POST them to each plugin's `/_events` endpoint.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use hyper::Request;
use hyper_util::rt::TokioIo;
use temps_core::{Job, JobQueue};
use temps_plugin_protocol::{PluginEvent, PluginManifest, PLUGIN_EVENTS_PATH};
use tokio::sync::{watch, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::endpoint::PluginEndpoint;
use crate::manager::ExternalPluginManager;

/// How long a plugin has to answer an event sent to it over HTTP.
const EVENT_DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Why an event sent over HTTP did not reach a plugin.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EventDeliveryError {
    #[error("Plugin at {endpoint} did not answer event {event_type} within {deadline_ms} ms")]
    TimedOut {
        endpoint: String,
        event_type: String,
        deadline_ms: u128,
    },
    #[error("Event {event_type} was not delivered to the plugin at {endpoint}: {reason}")]
    NotDelivered {
        endpoint: String,
        event_type: String,
        reason: String,
    },
}

/// A plugin an event is for, and the actor that was granted it.
///
/// The actor is what the grant was checked against. A plugin removed while
/// the event waits, with another added under its name, is a different actor
/// and gets nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventTarget {
    pub(crate) plugin: String,
    pub(crate) actor: String,
}

/// Listener that subscribes to the platform job queue and delivers events
/// to external plugins that declared event subscriptions in their manifest.
pub struct PluginEventListener {
    manager: Arc<ExternalPluginManager>,
    queue: Arc<dyn JobQueue>,
    /// Cancellation signal: send `true` to stop the listener loop immediately.
    stop_tx: watch::Sender<bool>,
    task_handle: Arc<RwLock<Option<JoinHandle<()>>>>,
}

impl PluginEventListener {
    /// Create a new plugin event listener.
    pub fn new(manager: Arc<ExternalPluginManager>, queue: Arc<dyn JobQueue>) -> Self {
        let (stop_tx, _) = watch::channel(false);
        Self {
            manager,
            queue,
            stop_tx,
            task_handle: Arc::new(RwLock::new(None)),
        }
    }

    /// Start listening to events from the queue.
    pub async fn start(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // If already running (stop_tx has active receivers from a previous start), skip.
        if self.task_handle.read().await.is_some() {
            return Ok(());
        }

        info!("Starting plugin event listener");

        let mut receiver = self.queue.subscribe();
        let manager = self.manager.clone();
        let mut stop_rx = self.stop_tx.subscribe();

        let handle = tokio::spawn(async move {
            info!("Plugin event listener task started");
            let mut event_count: u64 = 0;
            loop {
                tokio::select! {
                    result = receiver.recv() => {
                        match result {
                            Ok(job) => {
                                if let Some(plugin_event) = Self::job_to_plugin_event(&job) {
                                    event_count += 1;
                                    debug!(
                                        event_id = %plugin_event.id,
                                        event_type = %plugin_event.event_type,
                                        "Delivering plugin event #{}", event_count
                                    );
                                    Self::deliver_to_plugins(&manager, &plugin_event).await;
                                }
                            }
                            Err(e) => {
                                error!("Failed to receive job from queue: {}", e);
                                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                            }
                        }
                    }
                    _ = stop_rx.changed() => {
                        // stop_tx sent a signal — exit the loop immediately.
                        break;
                    }
                }
            }
            info!(
                "Plugin event listener stopped after processing {} events",
                event_count
            );
        });

        *self.task_handle.write().await = Some(handle);
        info!("Plugin event listener started successfully");
        Ok(())
    }

    /// Stop the event listener.
    ///
    /// Signals the background task via a watch channel and awaits its
    /// completion. This returns immediately (no longer blocked waiting
    /// for the next job from the broadcast queue).
    pub async fn stop(&self) {
        // Signal the loop to break out of the select!
        let _ = self.stop_tx.send(true);

        if let Some(handle) = self.task_handle.write().await.take() {
            let _ = handle.await;
        }

        info!("Stopped plugin event listener");
    }

    /// Check if the listener is running.
    pub async fn is_running(&self) -> bool {
        self.task_handle.read().await.is_some()
    }

    /// Map a `Job` to a `PluginEvent`, returning `None` for jobs that
    /// don't correspond to plugin-deliverable events.
    fn job_to_plugin_event(job: &Job) -> Option<PluginEvent> {
        let now = chrono::Utc::now();
        let id = uuid::Uuid::new_v4().to_string();

        match job {
            Job::DeploymentCreated(e) => Some(PluginEvent {
                id,
                event_type: "deployment.created".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "deployment_id": e.deployment_id,
                    "project_id": e.project_id,
                    "environment_id": e.environment_id,
                    "environment_name": e.environment_name,
                    "commit_sha": e.commit_sha,
                    "branch": e.branch,
                }),
            }),
            Job::DeploymentSucceeded(e) => Some(PluginEvent {
                id,
                event_type: "deployment.succeeded".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "deployment_id": e.deployment_id,
                    "project_id": e.project_id,
                    "environment_id": e.environment_id,
                    "environment_name": e.environment_name,
                    "commit_sha": e.commit_sha,
                    "url": e.url,
                }),
            }),
            Job::DeploymentFailed(e) => Some(PluginEvent {
                id,
                event_type: "deployment.failed".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "deployment_id": e.deployment_id,
                    "project_id": e.project_id,
                    "environment_id": e.environment_id,
                    "environment_name": e.environment_name,
                    "error_message": e.error_message,
                }),
            }),
            Job::DeploymentCancelled(e) => Some(PluginEvent {
                id,
                event_type: "deployment.cancelled".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "deployment_id": e.deployment_id,
                    "project_id": e.project_id,
                    "environment_id": e.environment_id,
                    "environment_name": e.environment_name,
                }),
            }),
            Job::DeploymentReady(e) => Some(PluginEvent {
                id,
                event_type: "deployment.ready".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "deployment_id": e.deployment_id,
                    "project_id": e.project_id,
                    "environment_id": e.environment_id,
                    "environment_name": e.environment_name,
                    "url": e.url,
                }),
            }),
            Job::ProjectCreated(e) => Some(PluginEvent {
                id,
                event_type: "project.created".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "project_id": e.project_id,
                    "project_name": e.project_name,
                }),
            }),
            Job::ProjectDeleted(e) => Some(PluginEvent {
                id,
                event_type: "project.deleted".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "project_id": e.project_id,
                    "project_name": e.project_name,
                }),
            }),
            Job::DomainCreated(e) => Some(PluginEvent {
                id,
                event_type: "domain.created".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "domain_id": e.domain_id,
                    "project_id": e.project_id,
                    "domain_name": e.domain_name,
                }),
            }),
            Job::DomainProvisioned(e) => Some(PluginEvent {
                id,
                event_type: "domain.provisioned".to_string(),
                timestamp: now,
                project_id: Some(e.project_id),
                data: serde_json::json!({
                    "domain_id": e.domain_id,
                    "project_id": e.project_id,
                    "domain_name": e.domain_name,
                }),
            }),
            _ => None,
        }
    }

    /// Deliver an event to all plugins that subscribe to its event type.
    ///
    /// Prefers the WebSocket channel for delivery (lower latency, already
    /// connected).  Falls back to `POST /_events` over HTTP if the channel
    /// is unavailable or dead.
    pub(crate) async fn deliver_to_plugins(
        manager: &Arc<ExternalPluginManager>,
        event: &PluginEvent,
    ) {
        let targets = Self::resolve_targets(manager, event).await;

        if targets.is_empty() {
            debug!(
                event_type = %event.event_type,
                "No plugins subscribed to this event type"
            );
            return;
        }

        for target in &targets {
            Self::deliver_to_target(manager, target, event).await;
        }
    }

    /// Deliver `event` to one plugin it was listed for, if it is still
    /// granted it. Returns whether the plugin took it.
    ///
    /// The grant is read again here, not only when the plugins were listed:
    /// the event may have waited behind slower plugins for as long as their
    /// deliveries took, and a grant taken away meanwhile applies to it, by
    /// either way in.
    pub(crate) async fn deliver_to_target(
        manager: &Arc<ExternalPluginManager>,
        target: &EventTarget,
        event: &PluginEvent,
    ) -> bool {
        if manager
            .event_recipient(&target.plugin, event)
            .await
            .as_deref()
            != Some(target.actor.as_str())
        {
            debug!(
                plugin = %target.plugin,
                event_type = %event.event_type,
                event_id = %event.id,
                "Event not delivered: the plugin is no longer granted it"
            );
            return false;
        }
        // Try the WebSocket channel first (faster, already connected)
        if manager
            .send_event_via_channel(&target.plugin, &target.actor, event)
            .await
        {
            debug!(
                plugin = %target.plugin,
                event_type = %event.event_type,
                event_id = %event.id,
                "Event delivered to plugin via channel"
            );
            return true;
        }
        Self::deliver_over_http(manager, target, event).await
    }

    /// Deliver `event` to a plugin with `POST /_events`, when its channel
    /// did not take it. Returns whether the plugin answered.
    ///
    /// Where to send it and the secret that signs it are read now, together,
    /// not when the event's subscribers were listed: a plugin that was
    /// disabled or removed while earlier subscribers were served gets
    /// nothing, and an update approved meanwhile cannot have its secret sent
    /// to the build it replaced. Nor does a plugin added meanwhile under the
    /// name of a removed one get an event the removed one was allowed.
    ///
    /// The plugin has [`EVENT_DELIVERY_TIMEOUT`] to answer. The events of
    /// every plugin are sent from one task, one after another, so a plugin
    /// that takes the connection and never answers would otherwise hold up
    /// the events of all the others, and the listener's shutdown with them.
    pub(crate) async fn deliver_over_http(
        manager: &Arc<ExternalPluginManager>,
        target: &EventTarget,
        event: &PluginEvent,
    ) -> bool {
        let plugin = target.plugin.as_str();
        let Some((endpoint, auth_secret)) = manager.event_address_for(plugin, &target.actor).await
        else {
            debug!(
                plugin = %plugin,
                event_type = %event.event_type,
                event_id = %event.id,
                "Event not delivered: the plugin it was for is no longer attached"
            );
            return false;
        };
        match Self::deliver_event_within(&endpoint, &auth_secret, event, EVENT_DELIVERY_TIMEOUT)
            .await
        {
            Ok(()) => {
                debug!(
                    plugin = %plugin,
                    event_type = %event.event_type,
                    event_id = %event.id,
                    "Event delivered to plugin via HTTP fallback"
                );
                true
            }
            Err(e) => {
                warn!(
                    plugin = %plugin,
                    event_type = %event.event_type,
                    event_id = %event.id,
                    "Failed to deliver event to plugin: {}", e
                );
                false
            }
        }
    }

    /// The running plugins that subscribe to an event's type and are granted
    /// events, each with the actor that was granted. Where each one answers
    /// is read when the event is sent to it, not here.
    pub(crate) async fn resolve_targets(
        manager: &Arc<ExternalPluginManager>,
        event: &PluginEvent,
    ) -> Vec<EventTarget> {
        let event_type = event.event_type.as_str();
        let manifests = manager.manifests().await;
        let mut targets = Vec::new();

        for manifest in manifests {
            if Self::manifest_subscribes_to(&manifest, event_type) {
                // A plugin whose service stopped for being idle is started
                // for the event instead of missing it. That can take as long
                // as the service takes to start, so it happens off this loop;
                // other plugins get the event without waiting for it.
                if !manager.is_running(&manifest.name).await {
                    if manager
                        .stopped_service_takes_event(&manifest.name, event.project_id)
                        .await
                    {
                        // A bounded number wait; see
                        // `MAX_EVENTS_WAITING_FOR_START`.
                        match manager.event_wait_slot() {
                            Some(slot) => {
                                let delivery = Self::deliver_after_start(
                                    manager.clone(),
                                    manifest.name.clone(),
                                    event.clone(),
                                );
                                tokio::spawn(async move {
                                    let _slot = slot;
                                    delivery.await;
                                });
                            }
                            None => warn!(
                                plugin = %manifest.name,
                                event_type = %event_type,
                                event_id = %event.id,
                                "Event dropped: too many events already wait for plugins to be started"
                            ),
                        }
                    }
                    continue;
                }
                let Some(actor) = manager.event_recipient(&manifest.name, event).await else {
                    warn!(plugin = %manifest.name, event_type = %event_type, "Plugin event delivery denied by current host grant");
                    continue;
                };
                targets.push(EventTarget {
                    plugin: manifest.name.clone(),
                    actor,
                });
            }
        }

        targets
    }

    /// Start a plugin whose service is stopped for being idle, then deliver
    /// `event` to it. Returns whether the event was delivered.
    ///
    /// An event that cannot be delivered is dropped with a warning naming the
    /// plugin and the reason. A start that just failed is not repeated for
    /// every event of a burst: the manager refuses again at once for a short
    /// while, so these tasks end quickly instead of piling up.
    pub(crate) async fn deliver_after_start(
        manager: Arc<ExternalPluginManager>,
        plugin: String,
        event: PluginEvent,
    ) -> bool {
        // Read again just before starting it: the grant may have changed
        // since the event was matched, and a service is not started for an
        // event it would not be given. Another event of the same burst may
        // have started it already: it is then delivered to like any running
        // plugin, whose grant is read again below. Stopped is read first,
        // because attaching a plugin lists it as running before it stops
        // listing it as stopped.
        if !manager
            .stopped_service_takes_event(&plugin, event.project_id)
            .await
            && !manager.is_running(&plugin).await
        {
            debug!(
                plugin = %plugin,
                event_type = %event.event_type,
                event_id = %event.id,
                "Event dropped: the plugin is no longer granted it, so it is not started for it"
            );
            return false;
        }
        if let Err(reason) = manager.revive_service(&plugin).await {
            warn!(
                plugin = %plugin,
                event_type = %event.event_type,
                event_id = %event.id,
                reason = %reason,
                "Event dropped: the plugin's service could not be started for it"
            );
            return false;
        }
        let Some(actor) = manager.event_recipient(&plugin, &event).await else {
            warn!(plugin = %plugin, event_type = %event.event_type, "Plugin event delivery denied by current host grant");
            return false;
        };
        let delivered = manager
            .send_event_via_channel(&plugin, &actor, &event)
            .await;
        if delivered {
            debug!(
                plugin = %plugin,
                event_type = %event.event_type,
                event_id = %event.id,
                "Event delivered to a plugin that was started for it"
            );
        } else {
            warn!(
                plugin = %plugin,
                event_type = %event.event_type,
                event_id = %event.id,
                "Event dropped: the plugin stopped again before it could be delivered"
            );
        }
        delivered
    }

    /// Check whether a plugin manifest subscribes to a given event type.
    ///
    /// Supports exact match (e.g., "deployment.succeeded") and wildcard
    /// prefixes (e.g., "deployment.*" matches all deployment events).
    pub(crate) fn manifest_subscribes_to(manifest: &PluginManifest, event_type: &str) -> bool {
        for subscribed in &manifest.events {
            if subscribed == event_type {
                return true;
            }
            // Support wildcard: "deployment.*" matches "deployment.created", etc.
            if let Some(prefix) = subscribed.strip_suffix(".*") {
                if let Some(event_prefix) = event_type.split('.').next() {
                    if prefix == event_prefix {
                        return true;
                    }
                }
            }
            // Support "*" to match all events
            if subscribed == "*" {
                return true;
            }
        }
        false
    }

    /// POST a `PluginEvent` to a plugin's `/_events` endpoint, giving up
    /// when it has not answered within `deadline`.
    async fn deliver_event_within(
        endpoint: &PluginEndpoint,
        auth_secret: &str,
        event: &PluginEvent,
        deadline: Duration,
    ) -> Result<(), EventDeliveryError> {
        match tokio::time::timeout(deadline, Self::deliver_event(endpoint, auth_secret, event))
            .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => Err(EventDeliveryError::NotDelivered {
                endpoint: endpoint.to_string(),
                event_type: event.event_type.clone(),
                reason,
            }),
            Err(_) => Err(EventDeliveryError::TimedOut {
                endpoint: endpoint.to_string(),
                event_type: event.event_type.clone(),
                deadline_ms: deadline.as_millis(),
            }),
        }
    }

    /// POST a `PluginEvent` to a plugin's `/_events` endpoint.
    async fn deliver_event(
        endpoint: &PluginEndpoint,
        auth_secret: &str,
        event: &PluginEvent,
    ) -> Result<(), String> {
        let body =
            serde_json::to_vec(event).map_err(|e| format!("Failed to serialize event: {}", e))?;

        let stream = endpoint
            .connect()
            .await
            .map_err(|e| format!("Cannot connect to plugin {}: {}", endpoint, e))?;

        let io = TokioIo::new(stream);

        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| format!("HTTP handshake failed: {}", e))?;

        tokio::spawn(async move {
            if let Err(e) = conn.await {
                debug!("Plugin event delivery connection closed: {}", e);
            }
        });

        let request = Request::builder()
            .method(hyper::Method::POST)
            .uri(PLUGIN_EVENTS_PATH)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .header(hyper::header::HOST, endpoint.host_header())
            .header(temps_plugin_protocol::headers::AUTH_SIGNATURE, auth_secret)
            .header("x-temps-request-id", uuid::Uuid::new_v4().to_string())
            .body(Body::from(body))
            .map_err(|e| format!("Failed to build request: {}", e))?;

        let response = sender
            .send_request(request)
            .await
            .map_err(|e| format!("Failed to send event: {}", e))?;

        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "Plugin returned HTTP {} for event {}",
                status, event.event_type
            ));
        }

        Ok(())
    }
}

impl Drop for PluginEventListener {
    fn drop(&mut self) {
        // Signal stop so the task exits its select! loop
        let _ = self.stop_tx.send(true);
        match self.task_handle.try_write() {
            Ok(mut guard) => {
                if let Some(handle) = guard.take() {
                    handle.abort();
                }
            }
            Err(_) => {
                // Lock is held — task will be cleaned up when Arc is dropped.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_plugin_protocol::PluginManifest;

    #[tokio::test]
    async fn a_plugin_that_never_answers_an_event_is_given_up_on() {
        // A service that takes the connection and then says nothing, as one
        // does whose event handling is stuck.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let endpoint = PluginEndpoint::Tcp(address.to_string());
        let event = PluginEvent {
            id: "event-1".to_string(),
            event_type: "deployment.succeeded".to_string(),
            timestamp: chrono::Utc::now(),
            project_id: Some(1),
            data: serde_json::json!({}),
        };

        let started = std::time::Instant::now();
        let error = PluginEventListener::deliver_event_within(
            &endpoint,
            "secret",
            &event,
            Duration::from_millis(200),
        )
        .await
        .expect_err("a silent plugin is not waited for");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(
            matches!(
                &error,
                EventDeliveryError::TimedOut { event_type, deadline_ms: 200, .. }
                    if event_type == "deployment.succeeded"
            ),
            "{error}"
        );
        silent.abort();
    }

    #[test]
    fn test_manifest_subscribes_to_exact_match() {
        let manifest = PluginManifest::builder("test", "1.0.0")
            .event("deployment.succeeded")
            .event("project.created")
            .build();

        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "deployment.succeeded"
        ));
        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "project.created"
        ));
        assert!(!PluginEventListener::manifest_subscribes_to(
            &manifest,
            "deployment.failed"
        ));
        assert!(!PluginEventListener::manifest_subscribes_to(
            &manifest,
            "domain.created"
        ));
    }

    #[test]
    fn test_manifest_subscribes_to_wildcard() {
        let manifest = PluginManifest::builder("test", "1.0.0")
            .event("deployment.*")
            .build();

        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "deployment.created"
        ));
        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "deployment.succeeded"
        ));
        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "deployment.failed"
        ));
        assert!(!PluginEventListener::manifest_subscribes_to(
            &manifest,
            "project.created"
        ));
    }

    #[test]
    fn test_manifest_subscribes_to_star_all() {
        let manifest = PluginManifest::builder("test", "1.0.0").event("*").build();

        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "deployment.created"
        ));
        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "project.deleted"
        ));
        assert!(PluginEventListener::manifest_subscribes_to(
            &manifest,
            "domain.provisioned"
        ));
    }

    #[test]
    fn test_manifest_no_events_matches_nothing() {
        let manifest = PluginManifest::builder("test", "1.0.0").build();

        assert!(!PluginEventListener::manifest_subscribes_to(
            &manifest,
            "deployment.created"
        ));
    }

    #[test]
    fn test_job_to_plugin_event_deployment_created() {
        let job = Job::DeploymentCreated(temps_core::DeploymentCreatedJob {
            deployment_id: 42,
            project_id: 7,
            environment_id: 1,
            environment_name: "production".to_string(),
            commit_sha: Some("abc123".to_string()),
            branch: Some("main".to_string()),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "deployment.created");
        assert_eq!(event.project_id, Some(7));
        assert_eq!(event.data["deployment_id"], 42);
        assert_eq!(event.data["environment_name"], "production");
        assert_eq!(event.data["commit_sha"], "abc123");
        assert_eq!(event.data["branch"], "main");
    }

    #[test]
    fn test_job_to_plugin_event_deployment_succeeded() {
        let job = Job::DeploymentSucceeded(temps_core::DeploymentSucceededJob {
            deployment_id: 42,
            project_id: 7,
            environment_id: 1,
            environment_name: "production".to_string(),
            commit_sha: Some("abc123".to_string()),
            url: Some("https://app.example.com".to_string()),
            health_check_path: None,
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "deployment.succeeded");
        assert_eq!(event.data["url"], "https://app.example.com");
    }

    #[test]
    fn test_job_to_plugin_event_deployment_failed() {
        let job = Job::DeploymentFailed(temps_core::DeploymentFailedJob {
            deployment_id: 42,
            project_id: 7,
            environment_id: 1,
            environment_name: "staging".to_string(),
            error_message: Some("OOM killed".to_string()),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "deployment.failed");
        assert_eq!(event.data["error_message"], "OOM killed");
    }

    #[test]
    fn test_job_to_plugin_event_project_created() {
        let job = Job::ProjectCreated(temps_core::ProjectCreatedJob {
            project_id: 10,
            project_name: "my-app".to_string(),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "project.created");
        assert_eq!(event.project_id, Some(10));
        assert_eq!(event.data["project_name"], "my-app");
    }

    #[test]
    fn test_job_to_plugin_event_project_deleted() {
        let job = Job::ProjectDeleted(temps_core::ProjectDeletedJob {
            project_id: 10,
            project_name: "my-app".to_string(),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "project.deleted");
    }

    #[test]
    fn test_job_to_plugin_event_domain_created() {
        let job = Job::DomainCreated(temps_core::DomainCreatedJob {
            domain_id: 5,
            project_id: 7,
            domain_name: "example.com".to_string(),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "domain.created");
        assert_eq!(event.data["domain_name"], "example.com");
    }

    #[test]
    fn test_job_to_plugin_event_domain_provisioned() {
        let job = Job::DomainProvisioned(temps_core::DomainProvisionedJob {
            domain_id: 5,
            project_id: 7,
            domain_name: "example.com".to_string(),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "domain.provisioned");
    }

    #[test]
    fn test_job_to_plugin_event_unrelated_job_returns_none() {
        let job = Job::RenewCertificate(temps_core::RenewCertificateJob {
            domain: "example.com".to_string(),
        });

        assert!(PluginEventListener::job_to_plugin_event(&job).is_none());
    }

    #[test]
    fn test_job_to_plugin_event_deployment_cancelled() {
        let job = Job::DeploymentCancelled(temps_core::DeploymentCancelledJob {
            deployment_id: 42,
            project_id: 7,
            environment_id: 1,
            environment_name: "staging".to_string(),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "deployment.cancelled");
    }

    #[test]
    fn test_job_to_plugin_event_deployment_ready() {
        let job = Job::DeploymentReady(temps_core::DeploymentReadyJob {
            deployment_id: 42,
            project_id: 7,
            environment_id: 1,
            environment_name: "production".to_string(),
            url: Some("https://app.example.com".to_string()),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        assert_eq!(event.event_type, "deployment.ready");
        assert_eq!(event.data["url"], "https://app.example.com");
    }

    #[test]
    fn test_plugin_event_has_uuid_id() {
        let job = Job::ProjectCreated(temps_core::ProjectCreatedJob {
            project_id: 1,
            project_name: "test".to_string(),
        });

        let event = PluginEventListener::job_to_plugin_event(&job).unwrap();
        // UUID format: 8-4-4-4-12 hex chars
        assert_eq!(event.id.len(), 36);
        assert!(event.id.contains('-'));
    }
}
