// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Step 7: multi-node control: the node API routes and the periodic node
//! health check with failover.

use super::*;

/// Every minute, restore the replicas a failover took out of routing on
/// nodes that send heartbeats again, closing the under-replication alarm of
/// an environment whose replicas all came back.
fn spawn_replica_return(
    node_service: Arc<NodeService>,
    deployment_service: Arc<temps_deployments::DeploymentService>,
    alarm_service: Option<Arc<AlarmService>>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let restored = restore_recovered_replicas(
                &node_service,
                &deployment_service,
                alarm_service.as_ref(),
            )
            .await;
            if restored != Default::default() {
                tracing::info!(
                    reinstated = restored.reinstated,
                    dropped = restored.dropped,
                    redeployed = restored.redeployed,
                    "Reconciled the failed-over replicas of recovered node(s)"
                );
            }
        }
    });
}

/// Build the node registration and state routes and start the node health
/// check. Returns the routes for the public router.
pub(super) fn start_node_control(
    service_context: &temps_core::plugin::ServiceRegistrationContext,
    db: &Arc<DbConnection>,
) -> Router {
    // Multi-node: create NodeService, register node routes, and start health check
    let config_service_for_nodes = service_context.require_service::<temps_config::ConfigService>();
    let node_service = Arc::new(NodeService::new(db.clone()));
    let encryption_service_for_nodes =
        service_context.require_service::<temps_core::EncryptionService>();
    let node_telemetry = service_context
        .get_service::<dyn temps_core::telemetry::TelemetryReporter>()
        .unwrap_or_else(|| Arc::new(temps_core::telemetry::NoopTelemetryReporter));
    let node_app_state = Arc::new(NodeAppState {
        node_service: node_service.clone(),
        db: db.clone(),
        config_service: config_service_for_nodes,
        encryption_service: encryption_service_for_nodes,
        telemetry: node_telemetry,
        rate_limiter: Arc::new(temps_deployments::handlers::nodes::RegistrationRateLimiter::new()),
        plane_identity_rate_limiter: Arc::new(
            temps_deployments::handlers::nodes::RegistrationRateLimiter::new(),
        ),
        enrollment_token_service: Arc::new(temps_config::EnrollmentTokenService::new(db.clone())),
        alarm_service: service_context.get_service::<AlarmService>(),
        audit_service: service_context.require_service::<dyn temps_core::AuditLogger>(),
        metrics_store: service_context.get_service::<dyn temps_metrics::MetricsStore>(),
        service_address_follower: standalone_address_follower(service_context).map(|follower| {
            Arc::new(temps_deployments::handlers::nodes::StandaloneAddressQueue::new(follower))
        }),
    });
    let node_routes =
        temps_deployments::handlers::nodes::configure_routes().with_state(node_app_state);
    // ADR-055 §7: the node state stream, served to workers that advertise
    // `state_stream`. The heartbeat handler reads the same service from an
    // extension to record instance reports.
    let node_routes =
        match service_context.get_service::<temps_deployments::services::NodeStateService>() {
            Some(node_state) => node_routes
                .layer(axum::Extension(node_state.clone()))
                .merge(
                    temps_deployments::handlers::node_state::configure_routes().with_state(
                        Arc::new(temps_deployments::handlers::node_state::NodeStateAppState {
                            node_service: node_service.clone(),
                            node_state,
                            audit_service: service_context
                                .require_service::<dyn temps_core::AuditLogger>(),
                        }),
                    ),
                ),
            None => {
                debug!("Node state stream is not registered in this process; workers use /agent/*");
                node_routes
            }
        };

    // Where workers' PostgreSQL HA primary endpoints forward to, from the
    // table the providers plugin's role reconcilers keep.
    let node_routes = match service_context
        .get_service::<temps_network::primary_endpoint::PrimaryEndpointTable>()
    {
        Some(table) => node_routes.merge(
            temps_deployments::handlers::primary_endpoints::configure_routes().with_state(
                Arc::new(
                    temps_deployments::handlers::primary_endpoints::PrimaryEndpointsAppState {
                        node_service: node_service.clone(),
                        table,
                    },
                ),
            ),
        ),
        None => {
            warn!("No PostgreSQL HA primary endpoint table is registered; workers serve none");
            node_routes
        }
    };

    // Start periodic node health check with failover (every 60s)
    {
        let health_node_service = node_service.clone();
        let health_db = db.clone();
        let deployment_service_for_failover =
            service_context.get_service::<temps_deployments::DeploymentService>();
        let health_alarm_service = service_context.get_service::<AlarmService>();
        let health_config_service = service_context.get_service::<temps_config::ConfigService>();
        let health_external_services =
            service_context.get_service::<temps_providers::ExternalServiceManager>();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            // Node silence only counts from when this process started watching
            // heartbeats: while it was down it recorded none.
            let mut heartbeat_watch = HeartbeatWatch::start(chrono::Utc::now());
            let mut resource_watch = NodeResourceWatch::default();
            // Nodes failed over before this process started are reconciled
            // once (see `reconcile_failed_over_node_services`).
            let mut failed_over_services_reconciled = false;
            loop {
                interval.tick().await;
                let watching_since = heartbeat_watch.tick(chrono::Utc::now());
                // Sample the control plane's own host metrics so the synthetic
                // control-plane node shows live CPU/mem/disk (it has no agent
                // heartbeat). Always runs, independent of alert config.
                refresh_control_plane_metrics();
                // Failover grace period (`None` = automatic failover disabled).
                // If settings can't be read, keep the default rather than
                // failing over faster — or not at all — than the operator expects.
                let failover_after_secs = match &health_config_service {
                    Some(config_service) => match config_service.get_settings().await {
                        Ok(settings) => settings.multi_node.node_failover_after_secs,
                        Err(e) => {
                            tracing::error!(
                                "Node health check: failed to read failover settings, using default: {}",
                                e
                            );
                            temps_config::MultiNodeSettings::default().node_failover_after_secs
                        }
                    },
                    None => temps_config::MultiNodeSettings::default().node_failover_after_secs,
                };
                let offline_ids =
                    check_node_health(&health_node_service, health_db.as_ref(), watching_since)
                        .await;
                if !offline_ids.is_empty() {
                    tracing::info!(
                        "Node health check: marked {} node(s) as offline",
                        offline_ids.len()
                    );
                    // Alert operators that worker node(s) went down (best-effort).
                    if let Some(ref alarm_service) = health_alarm_service {
                        notify_nodes_offline(
                            &offline_ids,
                            &health_node_service,
                            alarm_service,
                            failover_after_secs,
                        )
                        .await;
                    }
                }

                // Fail over nodes that have stayed offline past the grace
                // period. Decoupled from the offline transition above on
                // purpose: a node that merely missed a heartbeat window keeps
                // its workloads, and only a sustained outage moves them.
                if let (Some(after_secs), Some(ref deployment_service)) =
                    (failover_after_secs, &deployment_service_for_failover)
                {
                    let failed_over = failover_due_nodes(
                        after_secs,
                        watching_since,
                        &health_node_service,
                        deployment_service,
                        health_external_services.as_deref(),
                        health_alarm_service.as_ref(),
                    )
                    .await;
                    if !failed_over.is_empty() {
                        tracing::info!(
                            "Node health check: failed over workloads from {} node(s)",
                            failed_over.len()
                        );
                    }
                }

                // Keep the managed services of lost and returning nodes in
                // step with their nodes (see `track_lost_node_services`).
                if let Some(ref external_services) = health_external_services {
                    track_lost_node_services(
                        health_db.as_ref(),
                        external_services,
                        health_alarm_service.as_ref(),
                        watching_since,
                        &mut failed_over_services_reconciled,
                    )
                    .await;
                }

                // Alert on node resource pressure (CPU/mem/disk) against the
                // operator-configurable thresholds in settings.multi_node.
                if let (Some(ref alarm_service), Some(ref config_service)) =
                    (&health_alarm_service, &health_config_service)
                {
                    check_node_resources(
                        health_db.as_ref(),
                        config_service,
                        alarm_service,
                        &mut resource_watch,
                    )
                    .await;
                    // The control plane isn't a `nodes` row, so it's excluded
                    // from the query above — alert on its own metrics separately.
                    check_control_plane_resources(
                        config_service,
                        alarm_service,
                        &mut resource_watch,
                    )
                    .await;
                }

                // Transition fully-drained nodes from "draining" to "drained".
                // Without this, a node whose containers have all migrated stays
                // stuck in "draining" forever (it never auto-completes), so the
                // operator can never safely remove it. (ADR-020 WS-5.1 / lifecycle-7)
                let drained_ids = check_drain_completion(&health_node_service).await;
                if !drained_ids.is_empty() {
                    tracing::info!(
                        "Node drain check: {} node(s) completed draining",
                        drained_ids.len()
                    );
                }
            }
        });
        debug!("Node health check scheduler with failover started (every 60s)");
    }

    // Close the offline and failover alarms whose outage is over and that the
    // recovering heartbeat did not close. Runs as long as the process, like
    // the health check above, but apart from it.
    if let Some(alarm_service) = service_context.get_service::<AlarmService>() {
        spawn_node_alarm_recovery(
            db.clone(),
            alarm_service,
            std::time::Duration::from_secs(60),
        );
        debug!("Node alarm recovery started (every 60s)");
    }

    // Restore the replicas a failover took out of routing on nodes that are
    // sending heartbeats again. Each replica is inspected on its node, so a
    // pass can take a while: its own task, like the superseded-container
    // cleanup below, so it never delays offline detection and failover, and
    // one loop awaiting each pass, so passes never overlap and none is
    // cancelled half way through a replica.
    if let Some(deployment_service) =
        service_context.get_service::<temps_deployments::DeploymentService>()
    {
        spawn_replica_return(
            node_service.clone(),
            deployment_service,
            service_context.get_service::<AlarmService>(),
        );
        debug!("Failed-over replica return started (every 60s)");
    }

    // Finish what cluster member removals left on nodes that were lost,
    // once they are back: the orphaned containers and the removals kept
    // for a retry. Its own task, never inline with the health check above:
    // each step can take its bounded tens of seconds, and offline detection
    // and failover must not wait on them.
    if let Some(external_services) =
        service_context.get_service::<temps_providers::ExternalServiceManager>()
    {
        spawn_member_removal_cleanup(external_services, std::time::Duration::from_secs(60));
        debug!("Cluster member removal cleanup started (every 60s)");
    }

    // Remove containers of superseded deployments that their deploy could
    // not remove because the node was down, now that it is back: Docker's
    // restart policy starts them again, and nothing else would remove them
    // before the next deploy. Its own task, so a slow teardown (stop grace,
    // lifecycle locks) never delays the health check's offline detection and
    // failover; one loop awaiting each pass, so passes never overlap, and a
    // pass is never cancelled half way through a claimed container.
    if let Some(workflow_service) =
        service_context.get_service::<temps_deployments::WorkflowExecutionService>()
    {
        spawn_abandoned_container_cleanup(workflow_service.clone());
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut cursor = 0;
            loop {
                interval.tick().await;
                let pass = workflow_service.remove_superseded_containers(cursor).await;
                cursor = pass.next_cursor;
                if pass.environments > 0 {
                    tracing::info!(
                        environments = pass.environments,
                        removed = pass.removed,
                        "Removed containers of superseded deployments left on nodes that are back"
                    );
                }
            }
        });
        debug!("Superseded container cleanup started (every 60s)");
    }

    node_routes
}

/// Remove the containers of failed and cancelled deployments that nothing
/// recorded (a restart of this server interrupts a deployment without its
/// cleanup), and stop the ones kept for their logs when Docker starts them
/// again. Its own task, one pass at a time, for the same reasons as the
/// superseded cleanup. The first pass waits until the deployments this start
/// marked cancelled have settled.
fn spawn_abandoned_container_cleanup(
    workflow_service: Arc<temps_deployments::WorkflowExecutionService>,
) {
    const FIRST_PASS_AFTER: std::time::Duration = std::time::Duration::from_secs(150);
    const EVERY: std::time::Duration = std::time::Duration::from_secs(300);
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + FIRST_PASS_AFTER, EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut state = temps_deployments::AbandonedCleanupState::default();
        loop {
            interval.tick().await;
            let pass = workflow_service
                .remove_abandoned_containers(&mut state)
                .await;
            if pass.removed > 0 || pass.stopped > 0 {
                tracing::info!(
                    removed = pass.removed,
                    stopped = pass.stopped,
                    "Cleaned up containers of failed and cancelled deployments"
                );
            }
        }
    });
    debug!("Abandoned container cleanup started (every 300s)");
}

/// The heartbeat's follower of standalone managed services' overlay
/// addresses, when the providers plugin runs in this process.
fn standalone_address_follower(
    service_context: &temps_core::plugin::ServiceRegistrationContext,
) -> Option<Arc<dyn temps_dns::ServiceAddressFollower>> {
    let Some(manager) = service_context.get_service::<temps_providers::ExternalServiceManager>()
    else {
        warn!(
            "The managed-service manager is not registered in this process; standalone services \
             on workers do not follow their containers' overlay addresses"
        );
        return None;
    };
    Some(Arc::new(
        temps_providers::services::StandaloneAddressFollower::new(
            manager,
            service_context.get_service::<AlarmService>(),
        ),
    ))
}

/// One health tick's lost-node work on managed services:
///
/// - put the services and cluster members a failover marked lost back to
///   running once their node sends heartbeats again. The replica return task
///   waits for this on each node (see `failed_over_replicas_on_recovered_nodes`):
///   its recovery redeploys read the running cluster members;
/// - mark the managed services of nodes failed over before this process
///   started, until that succeeds once (`reconciled`);
/// - mark the managed services of drained nodes that stopped sending
///   heartbeats: they are never failed over, so the failover pass never
///   reaches them. Silence counts from `watching_since` at the earliest.
async fn track_lost_node_services(
    db: &sea_orm::DatabaseConnection,
    external_services: &temps_providers::ExternalServiceManager,
    alarm_service: Option<&Arc<AlarmService>>,
    watching_since: chrono::DateTime<chrono::Utc>,
    reconciled: &mut bool,
) {
    let restored = restore_services_on_recovered_nodes(external_services).await;
    if restored > 0 {
        tracing::info!(
            "Node health check: restored {} managed service(s) or cluster member(s) of recovered \
             node(s)",
            restored
        );
    }
    if !*reconciled {
        *reconciled =
            reconcile_failed_over_node_services(db, external_services, alarm_service).await;
    }
    let incomplete =
        mark_services_on_silent_drained_nodes(db, external_services, alarm_service, watching_since)
            .await;
    if incomplete > 0 {
        tracing::warn!(
            "Node health check: {} silent drained node(s) not fully marked; retrying next tick",
            incomplete
        );
    }
}
