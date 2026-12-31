// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The node operation that needs the deployment pipeline: draining a node
//! redeploys what ran on it. The rest of the node API lives in `temps-nodes`.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use temps_auth::{permission_guard, require_sensitive_action, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_core::SensitiveAction;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use temps_nodes::handlers::audit::NodeDrainAudit;
use temps_nodes::handlers::nodes::create_remote_deployer;
use temps_nodes::services::node_service::{
    stop_and_remove_owned_container, MAX_DESCRIBED_UNREMOVED,
};
use tracing::{error, info, warn};
use utoipa::{OpenApi, ToSchema};

use crate::handlers::types::AppState;
use crate::jobs::mark_deployment_complete::stop_graces;
use crate::services::MAX_REDEPLOY_PLAN_BATCH;

#[derive(Serialize, Deserialize, ToSchema)]
pub struct DrainNodeResponse {
    pub id: i32,
    pub name: String,
    pub status: String,
    pub affected_environments: usize,
    /// Replicas retired with no other node to run them, so their deployments run
    /// short of their configured count until this node is undrained.
    #[serde(default)]
    pub replica_shortfall: usize,
    /// What the operator should know about how workloads moved: a replacement
    /// that shares a node with another replica because the configured
    /// replicas cannot all run on separate eligible nodes (anti-affinity is a
    /// preference), or a redeploy whose image platforms could not be verified.
    #[serde(default)]
    pub warnings: Vec<String>,
    pub message: String,
}

#[derive(OpenApi)]
#[openapi(paths(admin_drain_node), components(schemas(DrainNodeResponse)))]
pub struct NodeOperationsApiDoc;

/// `POST .../drain` shares its path with the status and undrain routes in
/// `temps-nodes`; the merged router serves all three methods.
pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new().route("/internal/nodes/{node_id}/drain", post(admin_drain_node))
}

/// 409 for a drain refused before it changed anything, because at least one
/// workload that only runs on this node has nothing to be rebuilt from.
fn drain_refused_problem(node_name: &str, unmovable: &BoundedReport) -> Problem {
    let lines = unmovable.report();
    problemdetails::new(StatusCode::CONFLICT)
        .with_title("Node Cannot Be Drained")
        .with_detail(format!(
            "Node '{node_name}' was not drained and is unchanged: {} workload(s) running only on \
             it cannot be redeployed to another node: {}. Move or delete these workloads, then \
             drain again.",
            unmovable.count(),
            lines.join("; ")
        ))
        .with_value("node_name", node_name.to_string())
        .with_value("unmovable_count", unmovable.count())
        .with_value("unmovable_workloads", lines)
}

/// Failure descriptions with a fixed memory bound: every failure is counted,
/// the first [`MAX_DESCRIBED_UNREMOVED`] are described, and the report ends
/// with a line counting the rest.
#[derive(Debug, Default)]
struct BoundedReport {
    count: usize,
    lines: Vec<String>,
}

impl BoundedReport {
    fn push(&mut self, line: String) {
        self.count += 1;
        if self.lines.len() < MAX_DESCRIBED_UNREMOVED {
            self.lines.push(line);
        }
    }

    fn count(&self) -> usize {
        self.count
    }

    fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn report(&self) -> Vec<String> {
        let mut lines = self.lines.clone();
        let undescribed = self.count.saturating_sub(lines.len());
        if undescribed > 0 {
            lines.push(format!("and {undescribed} more not listed here"));
        }
        lines
    }
}

/// Write an audit record for a node operation. A failure is logged and never
/// fails the operation, which has already happened.
async fn record_audit(app_state: &AppState, audit: &dyn AuditOperation, node_id: i32) {
    if let Err(error) = app_state.audit_service.create_audit_log(audit).await {
        error!(node_id, %error, "node operation succeeded but its audit record failed");
    }
}

/// What to tell the operator when a drain leaves deployments short of replicas.
fn drain_shortfall_note(replica_shortfall: usize) -> String {
    if replica_shortfall == 0 {
        return String::new();
    }
    format!(
        " {replica_shortfall} replica(s) had no other node to run on: those deployments stay \
         short of their configured count until this node is undrained."
    )
}

/// Graceful stops run at once on the draining node.
const RETIRE_STOP_CONCURRENCY: usize = 8;

/// What retiring a drained node's containers did.
#[derive(Debug, Default, PartialEq, Eq)]
struct RetireOutcome {
    /// Containers taken out of routing.
    retired: usize,
    /// Of those, replicas with no other node to run on: their deployments run
    /// short until the node is undrained.
    shortfall: usize,
}

/// Retire the containers `deps` have on a draining node without dropping the
/// requests they serve: take them out of routing, wait for the proxy to confirm
/// it reloaded, then stop each with its environment's stop grace period and
/// remove it. Historical deployments (including failed ones whose container
/// still exists) are never redeployed, and a current deployment reaches this
/// only when another node has a confirmed running replica. Only a removal the
/// agent confirmed is recorded as `removed`; anything else stays `retired` so
/// cleanup still knows it may exist on this node.
async fn retire_on_drain(
    app_state: &AppState,
    node: &temps_entities::nodes::Model,
    deps: &[&crate::services::node_service::AffectedDeployment],
) -> RetireOutcome {
    let node_id = node.id;
    let mut outcome = RetireOutcome::default();

    // Out of routing first: a container stopped while the proxy still routes
    // to it fails the requests sent its way until the next reload.
    let mut to_stop: Vec<(usize, String)> = Vec::new();
    let mut retired_deps = Vec::new();
    for dep in deps {
        let containers = match app_state
            .node_service
            .list_containers_for_node_deployment(node_id, dep.deployment_id)
            .await
        {
            Ok(containers) => containers,
            Err(error) => {
                warn!(
                    node_id,
                    deployment_id = dep.deployment_id,
                    %error,
                    "Drain: could not list the containers to stop; retiring them, cleanup removes them"
                );
                Vec::new()
            }
        };
        match app_state
            .node_service
            .retire_containers_on_node(
                node_id,
                dep.deployment_id,
                &HashSet::new(),
                dep.retire_reason(),
            )
            .await
        {
            Ok(count) => {
                info!(
                    node_id,
                    deployment_id = dep.deployment_id,
                    project_id = dep.project_id,
                    environment_id = dep.environment_id,
                    is_current = dep.is_current,
                    retired = count,
                    remaining = dep
                        .total_active_containers
                        .saturating_sub(dep.containers_on_node),
                    "Drain: took containers out of routing without starting another deployment"
                );
                outcome.retired += count;
                if dep.retire_reason()
                    == crate::services::node_service::RetireReason::DrainShortfall
                {
                    outcome.shortfall += count;
                }
                let index = retired_deps.len();
                retired_deps.push(*dep);
                to_stop.extend(
                    containers
                        .into_iter()
                        .map(|container| (index, container.container_id)),
                );
            }
            Err(error) => error!(
                node_id,
                deployment_id = dep.deployment_id,
                "Drain: failed to retire containers, leaving them running: {}",
                error
            ),
        }
    }
    let Some(first) = retired_deps.first() else {
        return outcome;
    };

    // Every reload reads the whole table, so one confirmation covers them all.
    if !app_state
        .deployment_service
        .confirm_routes_reloaded(
            first.environment_id,
            first.deployment_id,
            crate::services::ROUTE_REMOVAL_CONFIRM_TIMEOUT,
        )
        .await
    {
        warn!(
            node_id,
            timeout_secs = crate::services::ROUTE_REMOVAL_CONFIRM_TIMEOUT.as_secs(),
            separate_proxy_timeout_secs = crate::services::PROXY_ROUTE_APPLY_TIMEOUT.as_secs(),
            "Drain: a proxy (this process's, or a separate proxy process named above) did not \
             confirm it stopped routing to the retired containers in time; stopping them with \
             their grace period anyway"
        );
    }

    let Some(deployer) = create_remote_deployer(
        node,
        &app_state.config_service,
        &app_state.encryption_service,
    )
    .await
    else {
        warn!(
            node_id,
            retired = outcome.retired,
            kept_for_undrain = outcome.shortfall,
            "Drain: no agent connection to stop the retired containers; they are out of routing \
             but may still be running on the node until it is removed"
        );
        return outcome;
    };
    let environment_ids: Vec<i32> = retired_deps.iter().map(|dep| dep.environment_id).collect();
    let by_environment = stop_graces(app_state.db.as_ref(), &environment_ids).await;
    let graces: Vec<std::time::Duration> = retired_deps
        .iter()
        .map(|dep| {
            by_environment
                .get(&dep.environment_id)
                .copied()
                .unwrap_or_else(|| {
                    std::time::Duration::from_secs(
                        temps_config::deployment_config::resolve_stop_timeout_seconds(None),
                    )
                })
        })
        .collect();
    let stops = to_stop.into_iter().map(|(index, container_id)| {
        let deployer = deployer.clone();
        let dep = retired_deps[index];
        let grace = graces[index];
        async move {
            match stop_and_remove_owned_container(
                deployer.as_ref(),
                &container_id,
                dep.project_id,
                grace,
            )
            .await
            {
                Ok(()) => Some((index, container_id)),
                Err(error) => {
                    warn!(
                        node_id,
                        container_id = %container_id,
                        "Drain: could not remove container on agent (retired; cleanup retries): {}",
                        error
                    );
                    None
                }
            }
        }
    });
    let removed: Vec<Option<(usize, String)>> = futures::stream::iter(stops)
        .buffer_unordered(RETIRE_STOP_CONCURRENCY)
        .collect()
        .await;
    let mut confirmed: Vec<HashSet<String>> = vec![HashSet::new(); retired_deps.len()];
    for (index, container_id) in removed.into_iter().flatten() {
        confirmed[index].insert(container_id);
    }
    for (dep, confirmed_removed) in retired_deps.iter().zip(&confirmed) {
        if let Err(error) = app_state
            .node_service
            .record_retired_containers_removed(node_id, dep.deployment_id, confirmed_removed)
            .await
        {
            warn!(
                node_id,
                deployment_id = dep.deployment_id,
                %error,
                "Drain: removed containers but could not record it; cleanup confirms them"
            );
        }
    }
    outcome
}

/// 500 for a drain whose redeploys could not all be queued after the
/// pre-check passed. States exactly what already happened, so the operator
/// does not have to guess whether to retry.
fn drain_incomplete_problem(
    node_id: i32,
    node_name: &str,
    failed_redeploys: &BoundedReport,
    retired_count: usize,
    redeployed_count: usize,
    undrained_status: Option<&str>,
) -> Problem {
    let node_state = match undrained_status {
        Some("active") => {
            "The node was set back to active; retry the drain once the cause is fixed.".to_string()
        }
        Some(status) => format!(
            "The drain was ended, but the node is now {status}; retry the drain once the node is \
             back and the cause is fixed."
        ),
        None => format!(
            "The node remains draining; undrain it (DELETE /internal/nodes/{node_id}/drain) and \
             retry once the cause is fixed."
        ),
    };
    problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
        .with_title("Node Drain Incomplete")
        .with_detail(format!(
            "Drain of node '{node_name}' did not complete: {} redeploy(s) could not be queued, so \
             those workloads are still on the node ({}). {redeployed_count} environment(s) were \
             redeployed and {retired_count} container(s) retired before the failure. {node_state}",
            failed_redeploys.count(),
            failed_redeploys.report().join("; ")
        ))
        .with_value("node_name", node_name.to_string())
        .with_value("failed_redeploys", failed_redeploys.report())
}

/// Drain a node: mark it as "draining" so no new replicas are scheduled on it,
/// and trigger redeployment of all affected environments so their containers
/// are rescheduled to healthy nodes.
#[utoipa::path(
    tag = "Nodes",
    post,
    path = "/internal/nodes/{node_id}/drain",
    params(
        ("node_id" = i32, Path, description = "Node ID")
    ),
    responses(
        (status = 200, description = "Node drain initiated", body = DrainNodeResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Node not found"),
        (status = 409, description = "Node already draining, or a workload only on this node cannot be redeployed elsewhere; the node is unchanged"),
        (status = 500, description = "Internal server error, or a redeploy could not be queued (the response says what already happened)")
    ),
    security(("bearer_auth" = []))
)]
async fn admin_drain_node(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    axum::Extension(metadata): axum::Extension<RequestMetadata>,
    Path(node_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    require_sensitive_action(
        app_state.sensitive_action_authorizer.as_ref(),
        &auth,
        SensitiveAction::DrainNode { node_id },
    )
    .await?;

    let node = app_state
        .node_service
        .get_by_id(node_id)
        .await
        .map_err(Problem::from)?;

    if node.status == "draining" {
        return Err(problemdetails::new(StatusCode::CONFLICT)
            .with_title("Node Already Draining")
            .with_detail(format!("Node '{}' is already in draining state", node.name)));
    }

    // Get detailed info about each deployment on this node
    let mut affected = app_state
        .node_service
        .affected_deployments(node_id)
        .await
        .map_err(Problem::from)?;

    // What each deployment needs, asking the nodes rather than trusting rows: a
    // worker that just died still has its replica's row. Refused before anything
    // changes when nothing else is serving and nowhere else can.
    app_state
        .deployment_service
        .plan_node_drain(&app_state.node_scheduler, node_id, &mut affected)
        .await
        .map_err(Problem::from)?;

    // Every workload that has to move must be rebuildable somewhere else.
    // Check them all before changing anything: a drain that cannot move a
    // workload would otherwise stay "draining" forever with the container
    // still on the node, after reporting success. Planned a batch at a time,
    // keeping only what failed, so memory does not grow with the workloads.
    let mut unmovable = BoundedReport::default();
    for dep in &affected {
        if let Some(crate::services::node_service::DrainDecision::Refuse { reason }) =
            &dep.drain_decision
        {
            warn!(
                node_id,
                deployment_id = dep.deployment_id,
                "Drain refused: {}",
                reason
            );
            unmovable.push(reason.clone());
        }
    }
    for batch in affected.chunks(MAX_REDEPLOY_PLAN_BATCH) {
        let plans = app_state
            .deployment_service
            .plan_drain_redeploys(batch)
            .await
            .map_err(Problem::from)?;
        for (deployment_id, plan) in plans {
            if let Err(e) = plan {
                warn!(
                    node_id,
                    deployment_id, "Drain refused: workload cannot be redeployed elsewhere: {}", e
                );
                unmovable.push(e.to_string());
            }
        }
    }
    if !unmovable.is_empty() {
        return Err(drain_refused_problem(&node.name, &unmovable));
    }

    // Mark the node as draining — scheduler will exclude it from new assignments
    app_state
        .node_service
        .mark_draining(node_id)
        .await
        .map_err(Problem::from)?;

    let mut retired_count = 0usize;
    let mut replica_shortfall = 0usize;
    let mut redeployed_count = 0usize;
    let mut redeployed_environments = HashSet::new();
    let mut failed_redeploys = BoundedReport::default();
    let mut to_retire = Vec::new();
    let mut warnings: Vec<String> = affected
        .iter()
        .flat_map(|dep| dep.drain_warnings())
        .take(MAX_DESCRIBED_UNREMOVED)
        .collect();
    // F-node-2: draining moves deployment containers, not managed services
    // or their cluster members; say which ones stay, so the operator moves
    // them before trying to remove the node.
    match app_state.node_service.hosted_services(node_id).await {
        Ok(hosted) => warnings.extend(drain_hosted_warning(&node.name, &hosted)),
        Err(error) => warn!(
            node_id,
            %error,
            "Could not read the managed services on a draining node"
        ),
    }

    for batch in affected.chunks(MAX_REDEPLOY_PLAN_BATCH) {
        // Planned again for this batch: the redeploys use these plans, and
        // holding every plan from the check above would grow with the node.
        // The node is already draining, so a failure here must not return
        // early: this batch's moves are reported as failed below, which sets
        // an active node back to active and says what already happened.
        let mut planning_error = None;
        let mut sources = match app_state
            .deployment_service
            .plan_drain_redeploys(batch)
            .await
        {
            Ok(sources) => sources,
            Err(e) => {
                error!(node_id, "Drain: could not plan a batch of redeploys: {}", e);
                planning_error = Some(e.to_string());
                HashMap::new()
            }
        };
        for dep in batch {
            if dep.is_current && dep.moves_on_drain() {
                if !redeployed_environments.insert((dep.project_id, dep.environment_id)) {
                    info!(
                        node_id,
                        project_id = dep.project_id,
                        environment_id = dep.environment_id,
                        deployment_id = dep.deployment_id,
                        "Drain: redeploy already queued for environment in this drain pass"
                    );
                    continue;
                }

                // Nothing else is confirmed serving, or a spare node keeps the
                // replica count: start the replacement before retiring anything.
                let source = match sources.remove(&dep.deployment_id) {
                    Some(Ok(source)) => source,
                    // Changed since the check above (e.g. its archive was
                    // deleted in between).
                    Some(Err(e)) => {
                        redeployed_environments.remove(&(dep.project_id, dep.environment_id));
                        failed_redeploys.push(e.to_string());
                        continue;
                    }
                    None => {
                        redeployed_environments.remove(&(dep.project_id, dep.environment_id));
                        failed_redeploys.push(match &planning_error {
                            Some(reason) => format!(
                                "deployment {} of project {} could not be planned: {reason}",
                                dep.deployment_id, dep.project_id
                            ),
                            None => format!(
                                "deployment {} of project {} was not planned",
                                dep.deployment_id, dep.project_id
                            ),
                        });
                        continue;
                    }
                };
                match app_state
                    .deployment_service
                    .redeploy_environment_from(
                        dep.project_id,
                        dep.environment_id,
                        dep.deployment_id,
                        source,
                    )
                    .await
                {
                    Ok(_) => {
                        redeployed_count += 1;
                        info!(
                            node_id,
                            project_id = dep.project_id,
                            environment_id = dep.environment_id,
                            deployment_id = dep.deployment_id,
                            "Drain: triggered a redeploy to replace this node's replicas"
                        );
                    }
                    Err(e) => {
                        redeployed_environments.remove(&(dep.project_id, dep.environment_id));
                        error!(
                            node_id,
                            project_id = dep.project_id,
                            environment_id = dep.environment_id,
                            deployment_id = dep.deployment_id,
                            "Drain: failed to trigger redeploy: {}",
                            e
                        );
                        failed_redeploys.push(e.to_string());
                    }
                }
            } else {
                to_retire.push(dep);
            }
        }
    }
    let retired = retire_on_drain(&app_state, &node, &to_retire).await;
    retired_count += retired.retired;
    replica_shortfall += retired.shortfall;

    let audit_drain = |outcome: &str| NodeDrainAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        node_id,
        node_name: node.name.clone(),
        outcome: outcome.to_string(),
        redeployed_environments: redeployed_count,
        retired_containers: retired_count,
        failed_redeploys: failed_redeploys.count(),
    };
    if !failed_redeploys.is_empty() {
        record_audit(&app_state, &audit_drain("incomplete"), node_id).await;
        // The pre-check passed, so this is a transient failure (queue,
        // database). Put an active node back so the drain can simply be
        // retried; leaving it "draining" would strand the workloads that never
        // moved. Any other prior status (e.g. offline) is not restored to
        // "active" here — the operator undrains it explicitly.
        let undrained_status = if node.status == "active" {
            match app_state.node_service.mark_active(node_id).await {
                // One that went offline during the drain is still offline.
                Ok(undrained) => Some(undrained.status),
                Err(e) => {
                    error!(
                        node_id,
                        "Drain: failed to reactivate node after a failed redeploy: {}", e
                    );
                    None
                }
            }
        } else {
            None
        };
        return Err(drain_incomplete_problem(
            node_id,
            &node.name,
            &failed_redeploys,
            retired_count,
            redeployed_count,
            undrained_status.as_deref(),
        ));
    }

    record_audit(&app_state, &audit_drain("draining"), node_id).await;
    info!(
        node_id,
        node_name = %node.name,
        affected_deployments = affected.len(),
        retired_count,
        redeployed_count,
        "Node drain initiated"
    );

    let affected_count = affected.len();

    Ok(Json(DrainNodeResponse {
        id: node_id,
        name: node.name,
        status: "draining".to_string(),
        affected_environments: affected_count,
        replica_shortfall,
        warnings,
        message: format!(
            "Node drain initiated. {} deployment(s) affected: {} container(s) retired, {} environment(s) redeployed.",
            affected_count, retired_count, redeployed_count
        ) + &drain_shortfall_note(replica_shortfall),
    }))
}

/// The drain warning for managed services and cluster members on the node,
/// which the drain leaves where they are (F-node-2).
fn drain_hosted_warning(
    node_name: &str,
    hosted: &[temps_nodes::services::hosted_services::NodeHostedService],
) -> Option<String> {
    temps_nodes::services::hosted_services::hosted_services_blocker(node_name, hosted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drain_warns_about_the_members_it_does_not_move() {
        assert_eq!(drain_hosted_warning("w2", &[]), None);
        let member = temps_nodes::services::hosted_services::NodeHostedService {
            node_id: 2,
            service_id: 12,
            service_name: "orders-db".to_string(),
            service_type: "postgres".to_string(),
            member: Some("orders-db-node-2".to_string()),
            member_role: Some("replica".to_string()),
        };
        let warning = drain_hosted_warning("w2", &[member]).expect("a warning");
        assert!(warning.contains("draining does not move"), "{warning}");
        assert!(warning.contains("orders-db-node-2"), "{warning}");
    }

    use crate::handlers::deployments::tests::create_test_app_state_for_http;
    use temps_nodes::handlers::wireguard_mesh::admin_test_support::{
        node_admin_state, send, settings_reader,
    };
    use temps_test_utils::TestDatabase;

    /// The node API as the plugin mounts it: the `temps-nodes` routes with
    /// their state, merged with the routes of this module. `None` when no test
    /// database is available. Keep the database alive as long as the router.
    async fn node_api() -> Option<(Router, TestDatabase)> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                println!("Test database not available, skipping: {error}");
                return None;
            }
        };
        let db = test_db.connection_arc();
        let router = temps_nodes::handlers::nodes::configure_admin_routes()
            .with_state(node_admin_state(db.clone()))
            .merge(configure_routes())
            .with_state(create_test_app_state_for_http(db, std::env::temp_dir()).await);
        Some((router, test_db))
    }

    #[tokio::test]
    async fn the_merged_drain_path_serves_status_drain_and_undrain() {
        const DRAIN: &str = "/internal/nodes/4/drain";
        let Some((app, _test_db)) = node_api().await else {
            return;
        };
        for method in ["GET", "POST", "DELETE"] {
            let (status, _, body) = send(app.clone(), method, DRAIN, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}: {body}");
        }
        let (status, _, _) = send(app, "PUT", DRAIN, None, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn draining_a_node_needs_settings_write() {
        let Some((app, _test_db)) = node_api().await else {
            return;
        };
        let (status, _, body) = send(
            app,
            "POST",
            "/internal/nodes/4/drain",
            None,
            Some(settings_reader()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    // ── Drain refusals for workloads that cannot move ───────────────────

    #[test]
    fn a_drain_with_an_unmovable_workload_is_refused_with_its_details() {
        let reason = "Invalid deployment state: Deployment 12 of project 3, environment 4 was \
                      built from uploaded source 'source-bundles/a.zip', which is no longer \
                      retained on this server. Upload the source again so it is built on an \
                      eligible node";
        let mut unmovable = BoundedReport::default();
        unmovable.push(reason.to_string());
        let problem = drain_refused_problem("worker-a", &unmovable);
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_string(&problem.body).unwrap();
        assert!(body.contains("was not drained and is unchanged"), "{body}");
        assert!(
            body.contains("Deployment 12 of project 3, environment 4"),
            "{body}"
        );
        // The reason and the advice are separate sentences.
        assert!(body.contains("eligible node. Move or delete"), "{body}");
        assert!(body.contains("drain again"), "{body}");
        assert_eq!(
            problem.body.get("unmovable_workloads"),
            Some(&serde_json::json!([reason]))
        );
    }

    /// However many workloads cannot move, the refusal counts them all but
    /// describes a bounded number.
    #[test]
    fn a_drain_refusal_stays_bounded() {
        let mut unmovable = BoundedReport::default();
        for id in 0..MAX_DESCRIBED_UNREMOVED + 25 {
            unmovable.push(format!("Deployment {id} cannot be rebuilt"));
        }
        let problem = drain_refused_problem("worker-a", &unmovable);
        assert_eq!(
            problem.body.get("unmovable_count"),
            Some(&serde_json::json!(MAX_DESCRIBED_UNREMOVED + 25))
        );
        let listed = problem
            .body
            .get("unmovable_workloads")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(listed.len(), MAX_DESCRIBED_UNREMOVED + 1);
        assert_eq!(
            listed.last(),
            Some(&serde_json::json!("and 25 more not listed here"))
        );
        let body = serde_json::to_string(&problem.body).unwrap();
        assert!(
            body.contains(&format!("{} workload(s)", MAX_DESCRIBED_UNREMOVED + 25)),
            "{body}"
        );
    }

    #[test]
    fn an_incomplete_drain_says_what_happened_and_how_to_retry() {
        let mut failed = BoundedReport::default();
        failed.push("Queue error: queue closed".to_string());
        let reactivated = drain_incomplete_problem(7, "worker-a", &failed, 2, 1, Some("active"));
        assert_eq!(reactivated.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let body = serde_json::to_string(&reactivated.body).unwrap();
        assert!(body.contains("1 redeploy(s) could not be queued"), "{body}");
        assert!(
            body.contains("1 environment(s) were redeployed and 2 container(s) retired"),
            "{body}"
        );
        assert!(body.contains("set back to active"), "{body}");
        assert!(!body.contains("Node drain initiated"), "{body}");

        let still_draining = drain_incomplete_problem(7, "worker-a", &failed, 0, 0, None);
        let body = serde_json::to_string(&still_draining.body).unwrap();
        assert!(body.contains("remains draining"), "{body}");
        // The undrain path names this node, not a placeholder.
        assert!(body.contains("DELETE /internal/nodes/7/drain"), "{body}");
        assert!(!body.contains("{node_id}"), "{body}");

        // It lost its heartbeat during the drain: not reported as active.
        let offline = drain_incomplete_problem(7, "worker-a", &failed, 0, 0, Some("offline"));
        let body = serde_json::to_string(&offline.body).unwrap();
        assert!(body.contains("the node is now offline"), "{body}");
        assert!(!body.contains("back to active"), "{body}");
    }
}
