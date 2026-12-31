// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, RequiredService, ServiceRegistrationContext,
    TempsPlugin,
};
use temps_core::{Job, JobQueue, JobReceiver};
use temps_monitoring::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::providers::sentry::SentryProvider;
use crate::sentry::{DSNService, SentryIngestionService};
use crate::services::{ErrorAlertService, ErrorTrackingService, SourceMapService};

/// Error Tracking Plugin for capturing and managing application errors
pub struct ErrorTrackingPlugin;

/// Holds the spool digester between service registration, where the spool
/// opens, and initialisation, where every service its writer needs exists.
struct SpoolDigesterSlot {
    digester: std::sync::Mutex<Option<crate::services::ingest_spool::SpoolDigester>>,
    settings: temps_config::ErrorIngestSettings,
}

/// Holds the forwarding worker's queue between service registration and
/// initialisation, where the encryption service it decrypts targets with is
/// available.
struct ForwardWorkerSlot {
    #[allow(
        clippy::type_complexity,
        reason = "a one-off slot for the worker's two handles"
    )]
    worker: std::sync::Mutex<
        Option<(
            tokio::sync::mpsc::Receiver<crate::sentry::forwarding::ForwardJob>,
            Arc<std::sync::atomic::AtomicUsize>,
        )>,
    >,
}

impl ErrorTrackingPlugin {
    pub fn new() -> Self {
        Self
    }

    /// Process project lifecycle jobs (create default alert rules) and
    /// pushes (resolve the groups a commit message closes).
    async fn process_jobs(
        mut receiver: Box<dyn JobReceiver>,
        alert_service: Arc<ErrorAlertService>,
        tracking: Arc<ErrorTrackingService>,
    ) {
        loop {
            match receiver.recv().await {
                Ok(Job::GitPushEvent(push)) => {
                    Self::resolve_from_push(&tracking, &push).await;
                }
                Ok(job) => {
                    if let Job::ProjectCreated(job) = job {
                        tracing::info!(
                            "Creating default error alert rules for project {} ({})",
                            job.project_id,
                            job.project_name
                        );
                        match alert_service.create_default_rules(job.project_id).await {
                            Ok(rules) => {
                                tracing::info!(
                                    "Created {} default alert rule(s) for project {}",
                                    rules.len(),
                                    job.project_id
                                );
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Failed to create default alert rules for project {}: {}",
                                    job.project_id,
                                    e
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Error receiving job in error tracking plugin: {:?}", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// Resolve the groups a push's commit messages close ("Fixes SLUG-12").
    /// A failure is logged; the push itself is unaffected.
    async fn resolve_from_push(
        tracking: &ErrorTrackingService,
        push: &temps_core::jobs::GitPushEventJob,
    ) {
        match tracking
            .workflow
            .resolve_from_commits(
                push.project_id,
                push.branch.as_deref(),
                &push.commit,
                &push.commits,
            )
            .await
        {
            Ok(resolved) => {
                for group in resolved {
                    tracing::info!(
                        project_id = push.project_id,
                        group_id = group.group_id,
                        short_id = %group.short_id,
                        commit = %group.commit,
                        release = %group.release,
                        "error group resolved by a commit message"
                    );
                }
            }
            Err(error) => {
                tracing::error!(
                    project_id = push.project_id,
                    commit = %push.commit,
                    commits = push.commits.len(),
                    "failed to resolve error groups named by pushed commits: {error}"
                );
            }
        }
    }

    /// Resolve inactive issues of the projects that turned auto-resolve on,
    /// every [`AUTO_RESOLVE_INTERVAL`]. A failed pass is logged and retried
    /// on the next tick.
    ///
    /// [`AUTO_RESOLVE_INTERVAL`]: crate::services::group_workflow::auto_resolve::AUTO_RESOLVE_INTERVAL
    async fn auto_resolve_loop(tracking: Arc<ErrorTrackingService>) {
        let mut interval = tokio::time::interval(
            crate::services::group_workflow::auto_resolve::AUTO_RESOLVE_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick fires at once; let the server finish starting.
        interval.tick().await;
        loop {
            interval.tick().await;
            match tracking.workflow.run_auto_resolve().await {
                Ok(run) if !run.resolved.is_empty() => tracing::info!(
                    projects = run.projects,
                    resolved = run.resolved.len(),
                    "auto-resolved inactive error groups"
                ),
                Ok(_) => {}
                Err(error) => {
                    tracing::error!("auto-resolve pass over error groups failed: {error}")
                }
            }
        }
    }

    /// Record the environments of the events the earlier release stored while
    /// an upgrade to the one that records them was under way. Ends for good
    /// once no such server can be left.
    async fn reconcile_environments(tracking: Arc<ErrorTrackingService>) {
        use crate::services::group_environments::{RECONCILE_DELAY, RECONCILE_INTERVAL};

        tokio::time::sleep(RECONCILE_DELAY).await;
        loop {
            match tracking.workflow.reconcile_environments().await {
                Ok(None) => return,
                Ok(Some(0)) => {}
                Ok(Some(added)) => tracing::info!(
                    added,
                    "recorded the environments of errors stored during the upgrade"
                ),
                Err(error) => tracing::error!(
                    "recording the environments of errors stored during the upgrade failed: {error}"
                ),
            }
            tokio::time::sleep(RECONCILE_INTERVAL).await;
        }
    }

    /// Periodically clean up old alert fire records
    async fn cleanup_loop(
        alert_service: Arc<ErrorAlertService>,
        tracking: Arc<ErrorTrackingService>,
    ) {
        let retention_days = crate::services::error_alert_service::ALERT_FIRE_RETENTION_DAYS;
        let mut ticks = 0_u32;
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(15)).await;
            if tracking.cleanup_source_keys().await.is_err() {
                tracing::warn!(
                    error_class = "source_key_cleanup",
                    "Error ingest identity cleanup failed"
                );
            }
            if tracking.client_outcomes.cleanup().await.is_err() {
                tracing::warn!(
                    error_class = "client_outcome_cleanup",
                    "Client outcome retention cleanup failed"
                );
            }
            tracking.refresh_inbound_filters().await;
            ticks += 1;
            if ticks == 1440 {
                alert_service.cleanup_old_fires(retention_days).await;
                ticks = 0;
            }
        }
    }
}

impl ErrorTrackingPlugin {
    /// Forwarding to another tracker: ingest hands envelopes over without
    /// waiting; the worker starts at initialisation.
    fn register_forwarding(context: &ServiceRegistrationContext) -> Result<(), PluginError> {
        let (forwarder, forward_queue, forward_inflight) =
            crate::sentry::forwarding::EnvelopeForwarder::new();
        context.register_service(Arc::new(forwarder));
        let transport =
            crate::sentry::forwarding::ReqwestForwardTransport::new().map_err(|error| {
                PluginError::PluginRegistrationFailed {
                    plugin_name: "error-tracking".to_string(),
                    error,
                }
            })?;
        context.register_service(Arc::new(transport));
        context.register_service(Arc::new(ForwardWorkerSlot {
            worker: std::sync::Mutex::new(Some((forward_queue, forward_inflight))),
        }));
        // Shared by the ingest routes, which count their refusals in them,
        // and the ingest status route, which reports the counts.
        context.register_service(Arc::new(
            crate::sentry::rate_limiter::IngestRateLimiter::new(),
        ));
        context.register_service(Arc::new(crate::sentry::parse_budget::ParseBudget::default()));
        Ok(())
    }

    /// Open the error spool under the data directory with the caps of the
    /// `error_ingest` settings, and register it and its digester.
    async fn open_error_spool(context: &ServiceRegistrationContext) -> Result<(), PluginError> {
        let config_service = context.require_service::<temps_config::ConfigService>();
        let ingest_settings = match config_service.get_settings().await {
            Ok(settings) => settings.error_ingest,
            Err(error) => {
                tracing::warn!(%error, "Could not read the error_ingest settings; the error spool uses its default caps");
                temps_config::ErrorIngestSettings::default()
            }
        };
        let spool_dir = config_service.data_dir().join("error-spool");
        let (error_spool, spool_digester) = crate::services::ingest_spool::ErrorSpool::open(
            &spool_dir,
            crate::services::ingest_spool::SpoolLimits::from(&ingest_settings),
        )
        .map_err(|error| PluginError::PluginRegistrationFailed {
            plugin_name: "error-tracking".to_string(),
            error: error.to_string(),
        })?;
        context.register_service(Arc::new(error_spool));
        context.register_service(Arc::new(SpoolDigesterSlot {
            digester: std::sync::Mutex::new(Some(spool_digester)),
            settings: ingest_settings.clamped(),
        }));
        Ok(())
    }
}

impl Default for ErrorTrackingPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for ErrorTrackingPlugin {
    fn name(&self) -> &'static str {
        "error-tracking"
    }

    fn required_services(&self) -> Vec<RequiredService> {
        vec![
            RequiredService::of::<temps_otel::OtelService>(),
            RequiredService::of::<temps_analytics_session_replay::services::SessionReplayService>(),
            RequiredService::of::<temps_monitoring::cron_monitors::CronMonitorService>(),
            RequiredService::of::<temps_config::ConfigService>(),
        ]
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<sea_orm::DatabaseConnection>();

            // Register source map service
            let source_map_service = Arc::new(SourceMapService::new(db.clone()));
            context.register_service(source_map_service.clone());

            // Register alert service
            let alert_service = Arc::new(ErrorAlertService::new(db.clone()));
            context.register_service(alert_service.clone());

            // Register core error tracking service (with source map support)
            let error_tracking_service = Arc::new(ErrorTrackingService::new(db.clone()));
            error_tracking_service.set_source_map_service(source_map_service);
            // Inbound filters apply from the first event after boot. A failed
            // load is retried by the cleanup loop's refresh every 15 seconds;
            // until then events are stored, never dropped by mistake.
            error_tracking_service.refresh_inbound_filters().await;

            // AlarmService isn't registered yet at this point (Monitoring
            // registers after Error Tracking) — wired in via
            // `initialize_plugin_services`, then read from this slot inside
            // the notification callback below.
            let alarm_service_slot: Arc<OnceLock<Arc<AlarmService>>> = Arc::new(OnceLock::new());
            context.register_service(alarm_service_slot.clone());

            // Wire up notification callback if NotificationService is available
            if let Some(notification_service) =
                context.get_service::<temps_notifications::services::NotificationService>()
            {
                tracing::info!("Error tracking: notification callback wired successfully");
                error_tracking_service.set_assignment_mailer(notification_service.clone());
                let ns = notification_service.clone();
                let notif_db = db.clone();
                let alarm_slot = alarm_service_slot.clone();
                error_tracking_service.set_notification_callback(Arc::new(move |alert| {
                    let ns = ns.clone();
                    let db = notif_db.clone();
                    let alarm_slot = alarm_slot.clone();
                    Box::pin(async move {
                        // Persist an alarm row (no separate notification —
                        // the richer, deep-linked one below is the actual
                        // delivery) so the error threshold shows up in
                        // /monitoring/alarms and can be silenced like any
                        // other alert. Known limitation: with no error-group
                        // scope column on `alarms`, different error groups in
                        // the same project/environment share one cooldown
                        // bucket, same as the disk-space monitor.
                        if let Some(alarm_service) = alarm_slot.get() {
                            let severity = match alert.priority.as_str() {
                                "Critical" => AlarmSeverity::Critical,
                                "Low" => AlarmSeverity::Info,
                                _ => AlarmSeverity::Warning,
                            };
                            let request = FireAlarmRequest {
                                project_id: Some(alert.project_id),
                                environment_id: alert.environment_id,
                                deployment_id: None,
                                container_id: None,
                                service_id: None,
                                alarm_type: AlarmType::ErrorTrackingThreshold,
                                severity,
                                title: alert.group_title.clone(),
                                message: alert.message.clone(),
                                metadata: Some(serde_json::json!({
                                    "trigger": alert.trigger_type,
                                    "rule": alert.rule_name,
                                    "error_type": alert.error_type,
                                    "occurrences": alert.total_count,
                                    "first_seen": alert.first_seen,
                                    "last_seen": alert.last_seen,
                                    "group_id": alert.group_id,
                                    "short_id": alert.short_id(),
                                })),
                            };
                            if let Err(e) = alarm_service.fire_alarm_silent(request).await {
                                tracing::error!("Failed to persist error tracking alarm: {}", e);
                            }
                        }

                        // Deep link to the error group detail page, through
                        // the instance's configured external URL.
                        let base_url = if alert.project_slug.is_some() {
                            use sea_orm::EntityTrait;
                            temps_entities::settings::Entity::find_by_id(1)
                                .one(db.as_ref())
                                .await
                                .ok()
                                .flatten()
                                .map(|r| temps_config::AppSettings::from_json(r.data))
                                .and_then(|s| s.external_url)
                        } else {
                            None
                        };
                        let notification = alert_notification(&alert, base_url.as_deref());

                        crate::services::alert_delivery::deliver_alert(&ns, notification).await
                    })
                }));
            } else {
                tracing::warn!("Error tracking: NotificationService not found — alert notifications will be disabled");
            }

            // Wire up autopilot callback if JobQueue is available
            if let Some(queue) = context.get_service::<dyn JobQueue>() {
                tracing::info!("Error tracking: autopilot callback wired successfully");
                error_tracking_service.set_job_queue(queue.clone());
                let q = queue.clone();
                error_tracking_service.set_autopilot_callback(Arc::new(move |alert| {
                    let q = q.clone();
                    Box::pin(async move {
                        if let Err(e) = q
                            .send(Job::AutopilotTrigger(
                                temps_core::jobs::AutopilotTriggerJob {
                                    project_id: alert.project_id,
                                    trigger_type: alert.trigger_type.clone(),
                                    trigger_source_id: Some(alert.group_id),
                                    trigger_source_type: Some("error_group".to_string()),
                                    error_group_id: Some(alert.group_id),
                                },
                            ))
                            .await
                        {
                            tracing::error!("Failed to send autopilot trigger: {}", e);
                        }
                    })
                }));
            } else {
                tracing::warn!(
                    "Error tracking: JobQueue not found — autopilot triggers will be disabled"
                );
            }

            context.register_service(error_tracking_service.clone());

            // Durable error ingest: the spool opens (and finds what a
            // previous run left to replay) before any route can append to
            // it; its digester starts once every service is registered.
            Self::open_error_spool(context).await?;

            // Register Sentry-specific services
            let dsn_service = Arc::new(DSNService::new(db.clone()));
            context.register_service(dsn_service.clone());

            let sentry_ingestion_service = Arc::new(SentryIngestionService::new(
                error_tracking_service.clone(),
                dsn_service.clone(),
            ));
            context.register_service(sentry_ingestion_service);

            let sentry_provider = Arc::new(SentryProvider::new(dsn_service.clone()));
            context.register_service(sentry_provider);

            Self::register_forwarding(context)?;

            // A project deletion (or any other route-table-affecting change)
            // does not touch `project_dsns` at all — `active_dsn_query`'s
            // `projects` join is what stops a deleted project's DSN from
            // resolving, and that only takes effect on the next *uncached*
            // lookup. `Job::RouteTableUpdated` is the same in-process signal
            // the route table itself reloads on and fires on project
            // deletion, so subscribing here closes the window immediately
            // instead of waiting out `RESOLVE_CACHE_TTL`. Mirrors
            // `AnalyticsIngestKeyService`'s identical subscription in
            // `temps-analytics/src/plugin.rs` (ADR-040 §2).
            //
            // `require_service`, not `get_service`: unlike the
            // autopilot-trigger callback above (a genuinely optional
            // resilience feature), this subscriber's absence is not a
            // real degrade case. `ErrorTrackingPlugin` is registered in
            // exactly one place in the workspace —
            // `start_console_api` in
            // `crates/temps-cli/src/commands/serve/console.rs` — where
            // `QueuePlugin` is registered unconditionally two steps
            // earlier on the same `PluginManager`, for both
            // `--role=all` and `--role=console`. The standalone `temps
            // proxy` process never registers `ErrorTrackingPlugin` at
            // all. So there is no real topology in which this code runs
            // without a `JobQueue` already present; a missing one here
            // means the plugin registration order invariant itself
            // broke, which should fail loudly at boot instead of
            // silently regressing DSN cache invalidation to
            // `RESOLVE_CACHE_TTL` for everyone.
            let queue_service = context.require_service::<dyn JobQueue>();
            let route_table_receiver = queue_service.subscribe();
            let dsn_service_for_invalidation = dsn_service.clone();
            tokio::spawn(async move {
                let mut job_receiver = route_table_receiver;
                loop {
                    match job_receiver.recv().await {
                        Ok(Job::RouteTableUpdated(_)) => {
                            dsn_service_for_invalidation.invalidate_all_cached_scopes();
                        }
                        Ok(_) => {}
                        Err(temps_core::QueueError::ChannelClosed) => {
                            tracing::warn!(
                                "error-tracking: DSN cache invalidation subscriber stopping, queue channel closed"
                            );
                            break;
                        }
                        Err(e) => {
                            // Broadcast receiver lagged: a RouteTableUpdated
                            // may have been missed. Invalidate defensively —
                            // the next resolve simply re-reads current state,
                            // which is always correct regardless of how many
                            // updates were dropped.
                            tracing::warn!(
                                "error-tracking: DSN cache invalidation subscriber lagged ({}); invalidating defensively",
                                e
                            );
                            dsn_service_for_invalidation.invalidate_all_cached_scopes();
                        }
                    }
                }
            });

            // Start job listener for project lifecycle events (auto-create default alert rules)
            if let Some(queue_service) = context.get_service::<dyn JobQueue>() {
                let job_receiver = queue_service.subscribe();
                let alert_service_for_jobs = alert_service.clone();
                let tracking_for_jobs = error_tracking_service.clone();
                tokio::spawn(async move {
                    tracing::debug!("Starting error tracking job listener");
                    Self::process_jobs(job_receiver, alert_service_for_jobs, tracking_for_jobs)
                        .await;
                });

                // Start periodic cleanup of old alert fire records
                let alert_service_for_cleanup = alert_service.clone();
                let tracking_for_cleanup = error_tracking_service.clone();
                tokio::spawn(async move {
                    Self::cleanup_loop(alert_service_for_cleanup, tracking_for_cleanup).await;
                });

                tokio::spawn(Self::reconcile_environments(error_tracking_service.clone()));

                let tracking_for_auto_resolve = error_tracking_service.clone();
                tokio::spawn(async move {
                    Self::auto_resolve_loop(tracking_for_auto_resolve).await;
                });
            }

            tracing::debug!(
                "Error tracking plugin services registered successfully (including Sentry)"
            );
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // The digester writes spooled error events through Postgres,
            // enriching them with geolocation when the geo plugin is present.
            let tracking = context.require_service::<ErrorTrackingService>();
            let slot = context.require_service::<SpoolDigesterSlot>();
            let digester = slot.digester.lock().ok().and_then(|mut slot| slot.take());
            if let Some(digester) = digester {
                let settings = &slot.settings;
                let writer = Arc::new(
                    crate::services::ingest_spool::PostgresErrorEventWriter::new(
                        tracking.clone(),
                        context.require_service::<sea_orm::DatabaseConnection>(),
                        context.get_service::<temps_geo::IpAddressService>(),
                        context
                            .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
                            .unwrap_or_else(|| {
                                Arc::new(temps_core::telemetry::NoopTelemetryReporter)
                            }),
                        settings.concurrency as usize,
                    ),
                );
                tokio::spawn(digester.with_writer(writer).run());
                tracing::debug!("Error event spool digester started");
            }
            let forward_slot = context.require_service::<ForwardWorkerSlot>();
            let forward_worker = forward_slot
                .worker
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some((queue, inflight)) = forward_worker {
                let worker = crate::sentry::forwarding::ForwardWorker::new(
                    queue,
                    inflight,
                    context.require_service::<temps_core::EncryptionService>(),
                    context.require_service::<crate::sentry::forwarding::ReqwestForwardTransport>(),
                );
                tokio::spawn(worker.run());
                tracing::debug!("Envelope forwarding worker started");
            }
            if let Some(alarm_service) = context.get_service::<AlarmService>() {
                let alarm_service_slot = context.require_service::<OnceLock<Arc<AlarmService>>>();
                let _ = alarm_service_slot.set(alarm_service);
                tracing::debug!("AlarmService wired into error tracking notification callback");
            } else {
                tracing::warn!(
                    "AlarmService not available - error tracking alarms will not be persisted"
                );
            }
            // Assignment emails (ADR 111, D1.6) go only to users who can
            // open the project; registered by the teams plugin.
            match context.get_service::<dyn temps_core::ProjectAccessChecker>() {
                Some(checker) => context
                    .require_service::<ErrorTrackingService>()
                    .set_project_access_checker(checker),
                None => tracing::debug!(
                    "Project access checker not available - every assignee can access every \
                     project, so every assignee is mailed"
                ),
            }
            // Release health (ADR 111, D3): the session flusher always runs;
            // crash-free rates are published as project metrics, for metric
            // alert rules, when the OTel metrics store is present.
            let sink = context.get_service::<dyn temps_core::ProjectMetricsSink>();
            if sink.is_none() {
                tracing::warn!(
                    "Project metrics sink not available - crash-free rates will not be \
                     published for metric alert rules"
                );
            }
            context
                .require_service::<ErrorTrackingService>()
                .release_health
                .start(sink);
            // Attachments (ADR 111, D4) live in the project's blob storage.
            // Without it they are dropped at ingest, and the usage endpoint
            // says Blob storage is what is missing.
            let attachments = context
                .require_service::<ErrorTrackingService>()
                .attachments
                .clone();
            match context.get_service::<dyn temps_core::PayloadBlobStore>() {
                Some(store) => {
                    attachments.set_store(store);
                    attachments.set_spool(
                        context
                            .require_service::<crate::services::ingest_spool::ErrorSpool>()
                            .as_ref()
                            .clone(),
                    );
                    attachments.start();
                    tracing::debug!("Attachment uploader and sweeper started");
                }
                None => tracing::info!(
                    "Blob storage not available - attachments sent by SDKs will be dropped"
                ),
            }
            // Issues, suspect commits and ownership (ADR 111, D5) reach the
            // project's repository through the git plugin. Without it the
            // status endpoint says no git provider integration is installed.
            let source_control = context
                .require_service::<ErrorTrackingService>()
                .source_control
                .clone();
            match context.get_service::<dyn temps_core::ProjectSourceControl>() {
                Some(repositories) => source_control.set_source_control(repositories),
                None => tracing::info!(
                    "Git provider integration not available - issues cannot be opened from errors"
                ),
            }
            // Issues alert rules ask for are opened by one worker, which
            // answers that no integration is installed when there is none.
            if let Some(worker) = context
                .require_service::<ErrorTrackingService>()
                .take_issue_automation_worker()
            {
                tokio::spawn(worker.run());
                tracing::debug!("Issue automation worker started");
            }
            if let Err(error) = source_control.ownership.reload().await {
                tracing::warn!(%error, "Ownership rules could not be loaded at startup; they load when the first new group arrives");
            }
            // Performance issues (ADR 111, D2) read stored traces. Without
            // the OTel plugin there are no traces, so the scanner does not
            // start and the status endpoint says why.
            match context.get_service::<dyn temps_otel::OtelStorage>() {
                Some(storage) => {
                    let scanner = crate::services::performance::PerformanceScanner::new(
                        context.require_service::<sea_orm::DatabaseConnection>(),
                        storage,
                        context.require_service::<ErrorTrackingService>(),
                    );
                    tokio::spawn(scanner.run());
                    tracing::debug!("Performance issue scanner started");
                }
                None => tracing::warn!(
                    "OTel storage not available - performance issues will not be detected"
                ),
            }
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let error_tracking_service = context.require_service::<ErrorTrackingService>();
        let alert_service = context.require_service::<ErrorAlertService>();
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
        let config_service = context.require_service::<temps_config::ConfigService>();
        let dsn_service = context.require_service::<DSNService>();
        let source_map_service = context.require_service::<SourceMapService>();

        let project_access_checker = context.get_service::<dyn temps_core::ProjectAccessChecker>();

        // Admin: error tracking dashboard + alert rules
        let error_tracking_state = Arc::new(crate::handlers::types::AppState {
            error_tracking_service: error_tracking_service.clone(),
            alert_service: alert_service.clone(),
            audit_service: audit_service.clone(),
            project_access_checker: project_access_checker.clone(),
        });
        let error_tracking_routes =
            crate::handlers::handler::configure_routes().with_state(error_tracking_state.clone());
        let alert_rules_routes =
            crate::handlers::alert_rules_handler::configure_alert_rules_routes()
                .with_state(error_tracking_state);
        let release_routes = crate::handlers::release_handler::routes().with_state(Arc::new(
            crate::handlers::release_handler::ReleaseState {
                releases: Arc::new(crate::services::release_service::ReleaseService::new(
                    context.require_service::<sea_orm::DatabaseConnection>(),
                    context.require_service::<temps_otel::OtelService>(),
                )),
                project_access_checker: project_access_checker.clone(),
            },
        ));

        // Admin: DSN management
        let forwarding = Arc::new(crate::sentry::forwarding::DsnForwardingService::new(
            context.require_service::<sea_orm::DatabaseConnection>(),
            context.require_service::<temps_core::EncryptionService>(),
            dsn_service.clone(),
            context.require_service::<crate::sentry::forwarding::EnvelopeForwarder>(),
            context.require_service::<crate::sentry::forwarding::ReqwestForwardTransport>(),
            context.require_service::<temps_analytics::cookieless::CookielessIdentity>(),
        ));
        let dsn_state = Arc::new(crate::sentry::dsn_handlers::DSNAppState {
            forwarding,
            dsn_service: dsn_service.clone(),
            audit_service: audit_service.clone(),
            config_service: config_service.clone(),
            project_access_checker: project_access_checker.clone(),
        });
        let dsn_routes = crate::sentry::dsn_handlers::configure_dsn_routes().with_state(dsn_state);

        // Admin: source map management
        let source_map_state = Arc::new(crate::handlers::source_map_handlers::SourceMapAppState {
            source_map_service: source_map_service.clone(),
            audit_service: audit_service.clone(),
            project_access_checker: project_access_checker.clone(),
        });
        let source_map_routes = crate::handlers::source_map_handlers::configure_source_map_routes()
            .with_state(source_map_state);
        let proguard_mapping_routes = crate::handlers::proguard_mapping_handler::routes()
            .with_state(Arc::new(
                crate::handlers::proguard_mapping_handler::ProguardMappingState {
                    source_map_service: source_map_service.clone(),
                    audit_service: audit_service.clone(),
                    project_access_checker: project_access_checker.clone(),
                },
            ));

        let ingest_status_routes = crate::handlers::ingest_status_handler::routes().with_state(
            Arc::new(crate::handlers::ingest_status_handler::IngestStatusState {
                error_spool: context
                    .require_service::<crate::services::ingest_spool::ErrorSpool>()
                    .as_ref()
                    .clone(),
                rate_limiter: context
                    .require_service::<crate::sentry::rate_limiter::IngestRateLimiter>()
                    .as_ref()
                    .clone(),
                parse_budget: context
                    .require_service::<crate::sentry::parse_budget::ParseBudget>()
                    .as_ref()
                    .clone(),
                forwarder: context
                    .require_service::<crate::sentry::forwarding::EnvelopeForwarder>(),
                started_at: context
                    .require_service::<crate::sentry::forwarding::EnvelopeForwarder>()
                    .started_at(),
                project_access_checker,
            }),
        );

        let routes = error_tracking_routes
            .merge(ingest_status_routes)
            .merge(release_routes)
            .merge(alert_rules_routes)
            .merge(dsn_routes)
            .merge(source_map_routes)
            .merge(proguard_mapping_routes);

        Some(PluginRoutes::new(routes))
    }

    fn configure_public_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let error_tracking_service = context.require_service::<ErrorTrackingService>();
        let audit_service = context.require_service::<dyn temps_core::AuditLogger>();
        let sentry_provider = context.require_service::<SentryProvider>();
        let source_map_service = context.require_service::<SourceMapService>();

        // Public: Sentry/OTLP ingestion (called by apps with DSN tokens)
        let telemetry = context
            .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
            .unwrap_or_else(|| Arc::new(temps_core::telemetry::NoopTelemetryReporter));

        let route_table = context.require_service::<temps_routes::CachedPeerTable>();
        let tunnel_dsn_service = context.require_service::<DSNService>();

        let sentry_state = Arc::new(crate::sentry::handlers::AppState {
            sentry_provider: sentry_provider.clone(),
            // Routes are built after all service registration, including OTel.
            session_replay_service: context
                .require_service::<temps_analytics_session_replay::services::SessionReplayService>(
            ),
            otel_service: context.require_service::<temps_otel::OtelService>(),
            cron_monitor_service: context
                .require_service::<temps_monitoring::cron_monitors::CronMonitorService>(),
            error_tracking_service: error_tracking_service.clone(),
            audit_service: audit_service.clone(),
            error_spool: context
                .require_service::<crate::services::ingest_spool::ErrorSpool>()
                .as_ref()
                .clone(),
            telemetry,
            route_table,
            dsn_service: tunnel_dsn_service,
            rate_limiter: context
                .require_service::<crate::sentry::rate_limiter::IngestRateLimiter>()
                .as_ref()
                .clone(),
            cookieless_identity: context
                .require_service::<temps_analytics::cookieless::CookielessIdentity>(),
            forwarder: context.require_service::<crate::sentry::forwarding::EnvelopeForwarder>(),
            parse_budget: context
                .require_service::<crate::sentry::parse_budget::ParseBudget>()
                .as_ref()
                .clone(),
        });
        let sentry_routes = crate::sentry::handlers::configure_routes().with_state(sentry_state);

        // Public route with project-scoped build-token auth for sentry-cli uploads.
        let sentry_compat_state = Arc::new(
            crate::handlers::sentry_compat_handlers::SentryCompatAppState {
                source_map_service: source_map_service.clone(),
                audit_service: audit_service.clone(),
            },
        );
        let sentry_compat_routes =
            crate::handlers::sentry_compat_handlers::configure_sentry_compat_routes()
                .with_state(sentry_compat_state);

        let routes = sentry_routes.merge(sentry_compat_routes);
        Some(PluginRoutes::new(routes))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        // Get base error tracking schema
        let mut schema = <crate::handlers::handler::ErrorTrackingApiDoc as OpenApiTrait>::openapi();

        schema
            .merge(<crate::handlers::feedback_handler::FeedbackApiDoc as OpenApiTrait>::openapi());
        schema.merge(
            <crate::handlers::attachment_handler::AttachmentApiDoc as OpenApiTrait>::openapi(),
        );
        schema.merge(
            <crate::handlers::source_control_handler::SourceControlApiDoc as OpenApiTrait>::openapi(
            ),
        );
        schema.merge(<crate::handlers::release_handler::ReleaseApiDoc as OpenApiTrait>::openapi());
        schema.merge(
            <crate::handlers::release_health_handler::ReleaseHealthApiDoc as OpenApiTrait>::openapi(
            ),
        );
        schema.merge(
            <crate::handlers::group_workflow_handler::GroupWorkflowApiDoc as OpenApiTrait>::openapi(
            ),
        );
        schema.merge(
            <crate::handlers::inbound_filter_handler::InboundFilterApiDoc as OpenApiTrait>::openapi(
            ),
        );
        schema.merge(
            <crate::handlers::auto_resolve_handler::AutoResolveApiDoc as OpenApiTrait>::openapi(),
        );
        schema.merge(
            <crate::handlers::event_lookup_handler::EventLookupApiDoc as OpenApiTrait>::openapi(),
        );
        schema
            .merge(<crate::handlers::assignee_handler::AssigneeApiDoc as OpenApiTrait>::openapi());
        schema
            .merge(<crate::handlers::activity_handler::ActivityApiDoc as OpenApiTrait>::openapi());
        schema.merge(
            <crate::handlers::saved_search_handler::SavedSearchApiDoc as OpenApiTrait>::openapi(),
        );
        schema.merge(
            <crate::handlers::performance_handler::PerformanceApiDoc as OpenApiTrait>::openapi(),
        );
        schema.merge(
            <crate::handlers::issue_template_handler::IssueTemplateApiDoc as OpenApiTrait>::openapi(
            ),
        );
        schema.merge(
            <crate::handlers::client_outcome_handler::ClientOutcomeApiDoc as OpenApiTrait>::openapi(
            ),
        );
        schema.merge(
            <crate::handlers::ingest_status_handler::IngestStatusApiDoc as OpenApiTrait>::openapi(),
        );
        schema.merge(
            <crate::handlers::proguard_mapping_handler::ProguardMappingApiDoc as OpenApiTrait>::openapi(),
        );

        // Merge alert rules routes schema
        let alert_rules_schema =
            <crate::handlers::alert_rules_handler::AlertRulesApiDoc as OpenApiTrait>::openapi();
        schema.paths.paths.extend(alert_rules_schema.paths.paths);
        if let Some(components) = &alert_rules_schema.components {
            if let Some(base_components) = &mut schema.components {
                base_components.schemas.extend(components.schemas.clone());
            }
        }

        // Merge Sentry ingestion routes schema
        let sentry_schema = <crate::sentry::handlers::ApiDoc as OpenApiTrait>::openapi();
        schema.paths.paths.extend(sentry_schema.paths.paths);
        if let Some(components) = &sentry_schema.components {
            if let Some(base_components) = &mut schema.components {
                base_components.schemas.extend(components.schemas.clone());
            }
        }

        // Merge DSN management routes schema
        let dsn_schema = <crate::sentry::dsn_handlers::DSNApiDoc as OpenApiTrait>::openapi();
        schema.paths.paths.extend(dsn_schema.paths.paths);
        if let Some(components) = &dsn_schema.components {
            if let Some(base_components) = &mut schema.components {
                base_components.schemas.extend(components.schemas.clone());
            }
        }

        // Merge source map routes schema
        let source_map_schema =
            <crate::handlers::source_map_handlers::SourceMapApiDoc as OpenApiTrait>::openapi();
        schema.paths.paths.extend(source_map_schema.paths.paths);
        if let Some(components) = &source_map_schema.components {
            if let Some(base_components) = &mut schema.components {
                base_components.schemas.extend(components.schemas.clone());
            }
        }

        // Merge sentry-cli compatibility routes schema
        let sentry_compat_schema =
            <crate::handlers::sentry_compat_handlers::SentryCompatApiDoc as OpenApiTrait>::openapi(
            );
        schema.paths.paths.extend(sentry_compat_schema.paths.paths);
        if let Some(components) = &sentry_compat_schema.components {
            if let Some(base_components) = &mut schema.components {
                base_components.schemas.extend(components.schemas.clone());
            }
        }
        let proguard_schema =
            <crate::handlers::sentry_compat_handlers::proguard::ProguardUploadApiDoc as OpenApiTrait>::openapi();
        schema.paths.paths.extend(proguard_schema.paths.paths);
        if let Some(components) = &proguard_schema.components {
            if let Some(base_components) = &mut schema.components {
                base_components.schemas.extend(components.schemas.clone());
            }
        }

        Some(schema)
    }
}

/// The in-app and channel notification of an error alert. Its title is the
/// group's, so it records the group's ID (`group_id`): a person deletion
/// that re-titles the group finds the notification by it, whatever the
/// project's slug has become since (ADR-126 D3).
fn alert_notification(
    alert: &crate::services::error_alert_service::AlertNotification,
    base_url: Option<&str>,
) -> temps_notifications::types::Notification {
    use temps_notifications::types::{Notification, NotificationPriority};
    let priority = match alert.priority.as_str() {
        "Low" => NotificationPriority::Low,
        "Normal" => NotificationPriority::Normal,
        "Critical" => NotificationPriority::Critical,
        _ => NotificationPriority::High,
    };

    // A clean subject: "ReferenceError: foo is not defined"
    let mut notification = Notification::new(alert.group_title.clone(), alert.message.clone())
        .with_priority(priority)
        .with_metadata("trigger", alert.trigger_type.clone())
        .with_metadata("rule", alert.rule_name.clone())
        .with_metadata("error_type", alert.error_type.clone())
        .with_metadata("occurrences", alert.total_count.to_string())
        .with_metadata("first_seen", alert.first_seen.clone())
        .with_metadata("last_seen", alert.last_seen.clone())
        .with_metadata("group_id", alert.group_id.to_string())
        .with_project(alert.project_id, alert.environment_id)
        .with_source(temps_core::notifications::NotificationSource::ErrorTracking);

    // Identify the project by slug, matching the alarm notifications and the
    // console URLs. Enrichment has no slug when the project row can't be
    // loaded; its name fallback (`Project <id>`) still beats no project at all.
    if let Some(project) = alert.project_slug.as_ref().or(alert.project_name.as_ref()) {
        notification = notification.with_metadata("project", project.clone());
    }
    if let Some(ref env) = alert.environment_name {
        notification = notification.with_metadata("environment", env.clone());
    }
    if let Some(short_id) = alert.short_id() {
        notification = notification.with_metadata("issue", short_id);
    }

    // `_`-prefixed keys are reserved channel payloads, rendered as a CTA
    // button in emails instead of a plain detail row.
    if let (Some(slug), Some(base_url)) = (alert.project_slug.as_ref(), base_url) {
        let url = format!(
            "{}/projects/{}/errors/{}",
            base_url.trim_end_matches('/'),
            slug,
            alert.group_id
        );
        notification = notification
            .with_metadata("_action_url", url)
            .with_metadata("_action_label", "View error details");
    }
    notification
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(slug: Option<&str>) -> crate::services::error_alert_service::AlertNotification {
        crate::services::error_alert_service::AlertNotification {
            rule_id: 3,
            fired_at: chrono::Utc::now(),
            rule_name: "new errors".into(),
            trigger_type: "new_issue".into(),
            group_title: "TypeError: checkout failed".into(),
            group_id: 42,
            project_id: 7,
            environment_id: None,
            priority: "High".into(),
            message: "A new error".into(),
            project_name: Some("Shop".into()),
            project_slug: slug.map(str::to_string),
            environment_name: None,
            error_type: "TypeError".into(),
            total_count: 1,
            first_seen: "2026-01-01T00:00:00Z".into(),
            last_seen: "2026-01-01T00:00:00Z".into(),
            open_issue: false,
            short_id_number: Some(12),
        }
    }

    /// A person deletion finds the notification of a group it re-titles by
    /// the group's ID, not by the project slug, which can change afterwards.
    #[test]
    fn an_alert_notification_records_its_error_group() {
        let n = alert_notification(&alert(Some("shop")), Some("https://console.example/"));
        assert_eq!(n.title, "TypeError: checkout failed");
        assert_eq!(n.metadata.get("group_id").map(String::as_str), Some("42"));
        assert_eq!(n.metadata.get("project").map(String::as_str), Some("shop"));
        assert_eq!(
            n.metadata.get("issue"),
            alert(Some("shop")).short_id().as_ref()
        );
        assert!(n.metadata.contains_key("issue"));
        assert_eq!(
            n.metadata.get("_action_url").map(String::as_str),
            Some("https://console.example/projects/shop/errors/42")
        );

        let unlinked = alert_notification(&alert(None), Some("https://console.example"));
        assert_eq!(
            unlinked.metadata.get("group_id").map(String::as_str),
            Some("42")
        );
        assert_eq!(
            unlinked.metadata.get("project").map(String::as_str),
            Some("Shop")
        );
        assert!(!unlinked.metadata.contains_key("_action_url"));
    }

    #[test]
    fn an_alert_notification_carries_its_project_and_source_for_routing() {
        let mut scoped = alert(Some("shop"));
        scoped.environment_id = Some(9);
        let n = alert_notification(&scoped, None);
        assert_eq!(n.project_id, Some(7));
        assert_eq!(n.environment_id, Some(9));
        assert_eq!(
            n.source,
            Some(temps_core::notifications::NotificationSource::ErrorTracking)
        );
    }

    #[tokio::test]
    async fn test_error_tracking_plugin_name() {
        let plugin = ErrorTrackingPlugin::new();
        assert_eq!(plugin.name(), "error-tracking");
    }

    #[tokio::test]
    async fn test_error_tracking_plugin_default() {
        let plugin = ErrorTrackingPlugin;
        assert_eq!(plugin.name(), "error-tracking");
    }

    #[test]
    fn the_published_schema_documents_the_triage_and_filter_routes() {
        let schema = ErrorTrackingPlugin::new()
            .openapi_schema()
            .expect("the plugin publishes a schema");
        for path in [
            "/projects/{project_id}/error-groups/bulk",
            "/projects/{project_id}/error-inbound-filters",
            "/projects/{project_id}/error-inbound-filters/{filter_id}",
            "/projects/{project_id}/error-auto-resolve",
            "/projects/{project_id}/errors/events/by-sentry-id/{event_id}",
            "/projects/{project_id}/performance-issues/thresholds",
            "/projects/{project_id}/dsns/{dsn_id}/forwarding",
            "/projects/{project_id}/error-issue-template",
            "/0/projects/{org_slug}/{project_slug}/files/difs/assemble/",
            "/0/projects/{org_slug}/{project_slug}/files/dsyms/",
        ] {
            assert!(
                schema.paths.paths.contains_key(path),
                "{path} is routed but missing from the OpenAPI schema"
            );
        }
    }

    /// Minimal `JobQueue` backed by a real `tokio::sync::broadcast` channel
    /// (unlike a `todo!()`-subscribe stub) so the DSN cache-invalidation
    /// subscriber spawned in `register_services` can actually call
    /// `.subscribe()` and receive jobs.
    struct BroadcastMockQueue {
        sender: tokio::sync::broadcast::Sender<Job>,
    }

    impl BroadcastMockQueue {
        fn new() -> Self {
            let (sender, _receiver) = tokio::sync::broadcast::channel(16);
            Self { sender }
        }
    }

    struct BroadcastMockReceiver(tokio::sync::broadcast::Receiver<Job>);

    #[async_trait::async_trait]
    impl JobReceiver for BroadcastMockReceiver {
        async fn recv(&mut self) -> Result<Job, temps_core::QueueError> {
            self.0
                .recv()
                .await
                .map_err(|e| temps_core::QueueError::ReceiveError(e.to_string()))
        }
    }

    #[async_trait::async_trait]
    impl JobQueue for BroadcastMockQueue {
        async fn send(&self, job: Job) -> Result<(), temps_core::QueueError> {
            // No active receivers is not an error for a broadcast queue --
            // matches `BroadcastQueueService::send` in `temps-queue`.
            let _ = self.sender.send(job);
            Ok(())
        }

        fn subscribe(&self) -> Box<dyn JobReceiver> {
            Box::new(BroadcastMockReceiver(self.sender.subscribe()))
        }
    }

    fn mock_db() -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection())
    }

    /// A configuration whose data directory (where the error spool opens)
    /// is a fresh temporary directory, never the operator's.
    fn config_service(data_dir: &std::path::Path) -> Arc<temps_config::ConfigService> {
        let server = temps_config::ServerConfig {
            address: "127.0.0.1:3000".to_string(),
            database_url: "postgres://localhost/test".to_string(),
            tls_address: None,
            console_address: "127.0.0.1:3001".to_string(),
            console_admin_address: None,
            console_ingress_address: None,
            admin_allowed_ips: Vec::new(),
            admin_allowed_hosts: Vec::new(),
            admin_trust_forwarded_for: false,
            data_dir: data_dir.to_path_buf(),
            auth_secret: "test-auth-secret".to_string(),
            encryption_key: "test-encryption-key".to_string(),
            api_base_url: "/api".to_string(),
            postgres_max_connections: Some(1),
            postgres_min_connections: Some(0),
            postgres_connect_timeout_secs: Some(1),
            postgres_acquire_timeout_secs: Some(1),
            postgres_idle_timeout_secs: Some(1),
            postgres_max_lifetime_secs: Some(1),
            clickhouse_url: None,
            clickhouse_database: None,
            clickhouse_user: None,
            clickhouse_password: None,
            docker_extra_networks: Vec::new(),
        };
        Arc::new(temps_config::ConfigService::new(
            Arc::new(server),
            mock_db(),
        ))
    }

    /// Pins the positive half of the invariant this plugin now depends on:
    /// when `QueuePlugin` has already registered a `JobQueue` (as it always
    /// does before `ErrorTrackingPlugin` in
    /// `crates/temps-cli/src/commands/serve/console.rs::start_console_api`),
    /// registration succeeds and the DSN cache-invalidation subscriber wires
    /// up without falling back to any degrade path.
    #[tokio::test]
    async fn test_register_services_succeeds_with_job_queue_present() {
        let context = ServiceRegistrationContext::new();
        context.register_service(mock_db());
        let data_dir = tempfile::tempdir().unwrap();
        context.register_service(config_service(data_dir.path()));
        let queue: Arc<dyn JobQueue> = Arc::new(BroadcastMockQueue::new());
        context.register_service(queue);

        let plugin = ErrorTrackingPlugin::new();
        let result = plugin.register_services(&context).await;

        assert!(
            result.is_ok(),
            "registration must succeed when JobQueue is present: {:?}",
            result.err()
        );
        // The error spool opened under the data directory.
        assert!(data_dir.path().join("error-spool").is_dir());
    }

    /// Pins the other half: if the plugin registration order invariant
    /// this code now depends on is ever broken (`ErrorTrackingPlugin`
    /// registered without `QueuePlugin` first), boot must fail loudly with
    /// a clear "service not registered" panic rather than silently
    /// degrading DSN cache invalidation to `RESOLVE_CACHE_TTL`. See the
    /// comment above the `require_service::<dyn JobQueue>()` call in
    /// `register_services` for why no real deployment topology should ever
    /// hit this.
    #[tokio::test]
    #[should_panic(expected = "is required but not registered")]
    async fn test_register_services_panics_without_job_queue() {
        let context = ServiceRegistrationContext::new();
        context.register_service(mock_db());
        let data_dir = tempfile::tempdir().unwrap();
        context.register_service(config_service(data_dir.path()));
        // Deliberately no JobQueue registered.

        let plugin = ErrorTrackingPlugin::new();
        let _ = plugin.register_services(&context).await;
    }
}
