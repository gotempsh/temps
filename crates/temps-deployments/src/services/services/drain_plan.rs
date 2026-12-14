// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a node drain does with each deployment on the node, decided before anything
//! changes.
//!
//! Container rows can't answer this: a worker that died a second ago still has its
//! rows, and still looks healthy, so retiring this node's replica on their word can
//! retire the last working one. So the other replicas are actually asked, along with
//! every node a replacement could go to.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures::StreamExt;
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder};
use temps_deployer::ContainerStatus;
use temps_entities::{deployment_containers, deployment_jobs, deployments, environments, projects};
use tracing::warn;

use super::{DeploymentError, DeploymentService};
use crate::jobs::DeployImageSource;
use crate::services::node_scheduler::{
    is_dedicated_node, NodeAssignment, NodeScheduler, ReplicaPlacementRequest,
    CONTROL_PLANE_NODE_ID,
};
use crate::services::node_service::NodeError;
use crate::services::node_service::{AffectedDeployment, DrainDecision};
use crate::services::placement_settings::{
    outgoing_replica_nodes, recorded_image_platforms, PlacementSettings,
};

/// How long a node gets to answer. A drain is an operator waiting on a request, and
/// a node this slow isn't one to move work to anyway.
const DRAIN_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Nodes or replicas asked at once. With the timeout above, this bounds how long a
/// drain can spend on nodes that don't answer.
const DRAIN_PROBE_CONCURRENCY: usize = 8;

/// What's known about one of the node's current deployments.
#[derive(Debug, Clone, Copy)]
struct DrainFacts {
    /// Replicas on other nodes that answered as running just now.
    confirmed_elsewhere: usize,
    /// A reachable node other than this one can run it.
    can_place_elsewhere: bool,
    /// The scheduler places every replica of the deployment on those nodes, with
    /// its anti-affinity setting: what the redeploy will ask for. Anti-affinity is
    /// a preference, so replicas share a node when there are too few, but a node
    /// excluded for a lasting reason (architecture, role, a socket grant) still
    /// refuses a spread that cannot be met.
    replicas_fit_elsewhere: bool,
    /// In that placement, anti-affinity is on and two replicas land on the
    /// same node: the redeploy will stack them, which the drain warns about.
    replicas_share_node: bool,
}

fn decide(facts: DrainFacts, dep: &AffectedDeployment) -> DrainDecision {
    // Every replica fits: redeploy. Without a node for each replica,
    // anti-affinity is a preference, so replicas share a node rather than the
    // deployment running short.
    if facts.can_place_elsewhere && facts.replicas_fit_elsewhere {
        return DrainDecision::Redeploy {
            shares_node: facts.replicas_share_node,
        };
    }
    // The redeploy is the only way to keep it up when nothing else is serving,
    // even if the scheduler may not spread all of it.
    if facts.confirmed_elsewhere == 0 && facts.can_place_elsewhere {
        return DrainDecision::Redeploy { shares_node: false };
    }
    if facts.confirmed_elsewhere > 0 {
        return DrainDecision::Retire {
            restore_after_undrain: true,
        };
    }
    DrainDecision::Refuse {
        reason: format!(
            "deployment {} of project {} (environment {}) has no replica confirmed running on \
             another node, and no reachable node it can move to; add a target node or bring one \
             back",
            dep.deployment_id, dep.project_id, dep.environment_id
        ),
    }
}

/// Nodes that answered just now, other than the one draining.
#[derive(Debug, Default)]
struct ReachableNodes {
    ids: HashSet<i32>,
    /// Those that only run environments naming them by ID.
    dedicated: HashSet<i32>,
}

/// Reachable nodes this environment could run on, other than the one draining.
/// `target_nodes` names the control plane as [`CONTROL_PLANE_NODE_ID`]; without
/// targets the control plane is a candidate when it runs workloads at all, and a
/// dedicated node isn't one. The scheduler is asked about these by ID, which would
/// admit a dedicated node the real, unpinned redeploy can't use.
fn candidate_nodes(
    target_nodes: Option<&[i32]>,
    nodes: &ReachableNodes,
    draining_node_id: i32,
    local_workloads_enabled: bool,
) -> Vec<i32> {
    let reachable = &nodes.ids;
    let is_candidate = |id: &i32| *id != draining_node_id && reachable.contains(id);
    let mut candidates: Vec<i32> = match target_nodes.filter(|ids| !ids.is_empty()) {
        Some(targets) => targets
            .iter()
            .copied()
            .filter(|id| {
                is_candidate(id) || *id == CONTROL_PLANE_NODE_ID && local_workloads_enabled
            })
            .collect(),
        None => {
            let mut all: Vec<i32> = reachable
                .iter()
                .copied()
                .filter(|id| is_candidate(id) && !nodes.dedicated.contains(id))
                .collect();
            if local_workloads_enabled {
                all.push(CONTROL_PLANE_NODE_ID);
            }
            all
        }
    };
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

impl DeploymentService {
    /// Decide what draining `node_id` does with each deployment in `affected`.
    /// Reads only: nothing changes until the caller acts on the decisions.
    /// Deployments an environment no longer serves get no decision, and are retired.
    pub async fn plan_node_drain(
        &self,
        scheduler: &NodeScheduler,
        node_id: i32,
        affected: &mut [AffectedDeployment],
    ) -> Result<(), DeploymentError> {
        let current_ids: Vec<i32> = affected
            .iter()
            .filter(|dep| dep.is_current)
            .map(|dep| dep.deployment_id)
            .collect();
        if current_ids.is_empty() {
            return Ok(());
        }

        let reachable = self.reachable_nodes(scheduler, node_id).await?;

        let replicas = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeploymentId.is_in(current_ids.clone()))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .filter(
                Condition::any()
                    .add(deployment_containers::Column::NodeId.ne(node_id))
                    .add(deployment_containers::Column::NodeId.is_null()),
            )
            .all(self.db.as_ref())
            .await?;
        // Under anti-affinity the redeploy keeps its replicas off the nodes of
        // the deployment it replaces, the one being drained here. This node is
        // left out, as it is of the candidates.
        let mut outgoing: HashMap<i32, Vec<&deployment_containers::Model>> = HashMap::new();
        for replica in &replicas {
            outgoing
                .entry(replica.deployment_id)
                .or_default()
                .push(replica);
        }
        let outgoing_nodes: HashMap<i32, Vec<i32>> = outgoing
            .into_iter()
            .map(|(deployment_id, containers)| (deployment_id, outgoing_replica_nodes(containers)))
            .collect();
        let confirmed = self.confirm_running(replicas, &reachable.ids).await;

        let environment_ids: Vec<i32> = affected
            .iter()
            .filter(|dep| dep.is_current)
            .map(|dep| dep.environment_id)
            .collect();
        let environments: HashMap<i32, environments::Model> = environments::Entity::find()
            .filter(environments::Column::Id.is_in(environment_ids))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|environment| (environment.id, environment))
            .collect();
        let projects: HashMap<i32, projects::Model> = projects::Entity::find()
            .filter(
                projects::Column::Id.is_in(
                    environments
                        .values()
                        .map(|environment| environment.project_id)
                        .collect::<HashSet<_>>(),
                ),
            )
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|project| (project.id, project))
            .collect();
        let rules: HashMap<i32, PlacementRules> = environments
            .values()
            .map(|environment| {
                let project = projects.get(&environment.project_id);
                let slug = project
                    .map(|project| project.slug.as_str())
                    .filter(|slug| scheduler.docker_socket_grant().declares(slug));
                let rules = PlacementRules::resolve(
                    environment.deployment_config.as_ref(),
                    project.and_then(|project| project.deployment_config.as_ref()),
                    slug,
                );
                (environment.id, rules)
            })
            .collect();
        // Every replica count is checked before the scheduler is asked
        // anything, so a count above the limit stops the drain even for a
        // deployment with nowhere else to go, whose placement pass would
        // otherwise never ask for its full count.
        check_replica_limits(affected, &rules, node_id)?;
        let platforms = self
            .deployed_image_platforms(&current_ids, &projects)
            .await?;

        // Environments mostly share their placement rules, and each scheduling
        // pass reads the node list.
        let mut placeable: HashMap<PlacementQuestion, Placed> = HashMap::new();
        for dep in affected.iter_mut().filter(|dep| dep.is_current) {
            let rules = rules.get(&dep.environment_id).cloned().unwrap_or_default();
            let image_platforms = platforms.get(&dep.deployment_id).cloned().flatten();
            let replacement = Replacement {
                rules: &rules,
                image_platforms: image_platforms.as_deref(),
                outgoing_nodes: outgoing_nodes
                    .get(&dep.deployment_id)
                    .map_or(&[], Vec::as_slice),
            };
            let confirmed_elsewhere = confirmed.get(&dep.deployment_id).copied().unwrap_or(0);
            let decision = assess_replacement(
                scheduler,
                &reachable,
                node_id,
                replacement,
                confirmed_elsewhere,
                dep,
                &mut placeable,
            )
            .await?;
            let environment = environments.get(&dep.environment_id);
            let project = environment.and_then(|environment| projects.get(&environment.project_id));
            dep.image_platforms_unknown = platforms_unknown_for(
                &decision,
                image_platforms.as_deref(),
                &project.map_or_else(
                    || dep.project_id.to_string(),
                    |project| project.slug.clone(),
                ),
                &environment.map_or_else(
                    || dep.environment_id.to_string(),
                    |environment| environment.slug.clone(),
                ),
            );
            dep.drain_decision = Some(decision);
        }
        Ok(())
    }

    /// The platforms (os/arch) of each deployment's image, by deployment id;
    /// `None` when they can't be known.
    ///
    /// A drain's redeploy builds the image again, and its platforms are only
    /// known once that build finishes. This assumes the rebuild targets the
    /// platforms the deployed image has, as it does unless the build settings
    /// or the builders changed since: the redeploy builds the same source with
    /// the same settings.
    ///
    /// They come from what the build recorded (one tag per platform, as a
    /// worker or multi-platform build does), else from the image in the
    /// control plane's store, which is where the deploy reads a single
    /// control-plane build's platform. A registry image is not guessed at: the
    /// deploy reads the registry's index for it, with credentials the drain
    /// doesn't hold, and the control plane's copy holds only its own
    /// architecture.
    async fn deployed_image_platforms(
        &self,
        deployment_ids: &[i32],
        projects: &HashMap<i32, projects::Model>,
    ) -> Result<HashMap<i32, Option<Vec<String>>>, DeploymentError> {
        let deployments = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(deployment_ids.to_vec()))
            .all(self.db.as_ref())
            .await?;
        // Ascending, so a deployment's last build wins.
        let mut builds: HashMap<i32, serde_json::Value> = HashMap::new();
        for job in deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.is_in(deployment_ids.to_vec()))
            .filter(deployment_jobs::Column::JobType.eq("BuildImageJob"))
            .filter(deployment_jobs::Column::Outputs.is_not_null())
            .order_by_asc(deployment_jobs::Column::Id)
            .all(self.db.as_ref())
            .await?
        {
            if let Some(outputs) = job.outputs {
                builds.insert(job.deployment_id, outputs);
            }
        }
        let lookups = deployments.into_iter().map(|deployment| {
            let lookup = platform_lookup(
                builds.get(&deployment.id),
                deployment.image_name.as_deref(),
                deployment.metadata.as_ref(),
                projects
                    .get(&deployment.project_id)
                    .map(|project| project.source_type),
            );
            async move {
                let platforms = match lookup {
                    PlatformLookup::Recorded(platforms) => Some(platforms),
                    PlatformLookup::InspectLocal(image) => {
                        self.local_image_platforms(deployment.id, &image).await
                    }
                    PlatformLookup::Unknown => None,
                };
                (deployment.id, platforms)
            }
        });
        Ok(futures::stream::iter(lookups)
            .buffer_unordered(DRAIN_PROBE_CONCURRENCY)
            .collect()
            .await)
    }

    /// The platforms of `image` in the control plane's store, as the deploy
    /// reads them. `None` when it isn't there, or doesn't say.
    async fn local_image_platforms(&self, deployment_id: i32, image: &str) -> Option<Vec<String>> {
        let answer = tokio::time::timeout(
            DRAIN_PROBE_TIMEOUT,
            self.image_builder.image_platforms(image),
        )
        .await;
        match answer {
            Ok(Ok(mut platforms)) if !platforms.is_empty() => {
                platforms.sort_unstable();
                Some(platforms)
            }
            Ok(Ok(_)) => {
                warn!(
                    deployment_id,
                    image, "Drain: the deployed image lists no platforms"
                );
                None
            }
            Ok(Err(error)) => {
                warn!(
                    deployment_id,
                    image, "Drain: could not read the platforms of the deployed image: {}", error
                );
                None
            }
            Err(_) => {
                warn!(
                    deployment_id,
                    image, "Drain: timed out reading the platforms of the deployed image"
                );
                None
            }
        }
    }

    /// Worker nodes marked active that answer right now, other than `node_id`. The
    /// mark alone isn't enough: a worker that just died still carries it.
    async fn reachable_nodes(
        &self,
        scheduler: &NodeScheduler,
        node_id: i32,
    ) -> Result<ReachableNodes, DeploymentError> {
        let active = scheduler
            .node_service()
            .list_active(scheduler.heartbeat_threshold_secs())
            .await
            .map_err(|error| {
                DeploymentError::Other(format!(
                    "Could not list active nodes to plan the drain of node {node_id}: {error}"
                ))
            })?;
        let dedicated: HashSet<i32> = active
            .iter()
            .filter(|node| is_dedicated_node(node))
            .map(|node| node.id)
            .collect();
        let probes = active
            .into_iter()
            .map(|node| node.id)
            .filter(|id| *id != node_id)
            .map(|id| async move {
                let deployer = self.deployer_for_node(Some(id)).await.ok()?;
                let answer =
                    tokio::time::timeout(DRAIN_PROBE_TIMEOUT, deployer.list_containers()).await;
                matches!(answer, Ok(Ok(_))).then_some(id)
            });
        let ids = futures::stream::iter(probes)
            .buffer_unordered(DRAIN_PROBE_CONCURRENCY)
            .filter_map(|id| async move { id })
            .collect()
            .await;
        Ok(ReachableNodes { ids, dedicated })
    }

    /// How many of `replicas` each deployment has running, asking their nodes.
    /// Whatever doesn't answer isn't confirmed.
    async fn confirm_running(
        &self,
        replicas: Vec<deployment_containers::Model>,
        reachable: &HashSet<i32>,
    ) -> HashMap<i32, usize> {
        let probes = replicas
            .into_iter()
            .filter(|replica| replica.node_id.is_none_or(|id| reachable.contains(&id)))
            .map(|replica| async move {
                let deployer = self.deployer_for_node(replica.node_id).await.ok()?;
                let answer = tokio::time::timeout(
                    DRAIN_PROBE_TIMEOUT,
                    deployer.get_container_info(&replica.container_id),
                )
                .await;
                match answer {
                    Ok(Ok(info)) if info.status == ContainerStatus::Running => {
                        Some(replica.deployment_id)
                    }
                    Ok(Ok(_)) => None,
                    Ok(Err(error)) => {
                        warn!(
                            deployment_id = replica.deployment_id,
                            container_id = %replica.container_id,
                            "Drain: could not confirm a replica is running: {}",
                            error
                        );
                        None
                    }
                    Err(_) => {
                        warn!(
                            deployment_id = replica.deployment_id,
                            container_id = %replica.container_id,
                            "Drain: timed out confirming a replica is running"
                        );
                        None
                    }
                }
            });
        let running: Vec<Option<i32>> = futures::stream::iter(probes)
            .buffer_unordered(DRAIN_PROBE_CONCURRENCY)
            .collect()
            .await;
        let mut counts = HashMap::new();
        for deployment_id in running.into_iter().flatten() {
            *counts.entry(deployment_id).or_insert(0) += 1;
        }
        counts
    }
}

/// What a drain knows about one deployment's replacement, to place it as the
/// redeploy will.
struct Replacement<'a> {
    rules: &'a PlacementRules,
    /// The platforms of the deployed image (see
    /// [`DeploymentService::deployed_image_platforms`]); `None` when they can't
    /// be known, and nodes aren't filtered by platform.
    image_platforms: Option<&'a [String]>,
    /// Nodes running the deployment's other replicas, which the redeploy keeps
    /// its replicas off under anti-affinity when it can.
    outgoing_nodes: &'a [i32],
}

/// What draining `node_id` does with `dep`: asks the scheduler where its
/// replacement can go, with the node pool, labels, replica count,
/// anti-affinity, exclusions and image platforms the redeploy will use, among
/// the nodes that answered.
async fn assess_replacement(
    scheduler: &NodeScheduler,
    reachable: &ReachableNodes,
    node_id: i32,
    replacement: Replacement<'_>,
    confirmed_elsewhere: usize,
    dep: &AffectedDeployment,
    known: &mut HashMap<PlacementQuestion, Placed>,
) -> Result<DrainDecision, DeploymentError> {
    let rules = replacement.rules;
    let candidates = candidate_nodes(
        rules.target_nodes.as_deref(),
        reachable,
        node_id,
        scheduler.local_workloads_enabled(),
    );
    let image_platforms = replacement.image_platforms.unwrap_or_default();
    let one = |nodes: Vec<i32>| PlacementAsk {
        candidates: nodes,
        labels: rules.target_labels.as_ref(),
        host_access_slug: rules.host_access_slug.as_deref(),
        replicas: 1,
        anti_affinity: false,
        exclude_node_ids: &[],
        image_platforms,
    };
    let placement_failed = |error: NodeError| {
        DeploymentError::Other(format!(
            "Could not ask the scheduler where deployment {} of project {} (environment {}) can \
             run while planning the drain of node {node_id}; nothing was changed: {error}",
            dep.deployment_id, dep.project_id, dep.environment_id
        ))
    };
    let can_place_elsewhere = can_place(scheduler, one(candidates.clone()), known)
        .await
        .map_err(placement_failed)?
        .placed_all;
    // What the redeploy will ask for: the configured replica count, not the
    // replicas running now. Only asked when there is somewhere to go at all.
    let full = if can_place_elsewhere {
        can_place(
            scheduler,
            PlacementAsk {
                // Checked against the limit by `check_replica_limits`.
                replicas: rules.replicas,
                anti_affinity: rules.anti_affinity,
                // The deploy only excludes them under anti-affinity.
                exclude_node_ids: if rules.anti_affinity {
                    replacement.outgoing_nodes
                } else {
                    &[]
                },
                ..one(candidates)
            },
            known,
        )
        .await
        .map_err(placement_failed)?
    } else {
        Placed::default()
    };
    let facts = DrainFacts {
        confirmed_elsewhere,
        can_place_elsewhere,
        replicas_fit_elsewhere: full.placed_all,
        replicas_share_node: rules.anti_affinity && full.shares_node,
    };
    Ok(decide(facts, dep))
}

/// The `<project>/<environment>` the drain warns about, when it decided to
/// redeploy without the image's platforms. Only a redeploy needs the warning:
/// the platforms can only take nodes away, so without them the check errs
/// towards a redeploy, and a retire or a refusal stands either way.
fn platforms_unknown_for(
    decision: &DrainDecision,
    image_platforms: Option<&[String]>,
    project: &str,
    environment: &str,
) -> Option<String> {
    (image_platforms.is_none() && matches!(decision, DrainDecision::Redeploy { .. }))
        .then(|| format!("{project}/{environment}"))
}

/// Where the platforms of a deployment's image can be read from.
#[derive(Debug, PartialEq, Eq)]
enum PlatformLookup {
    /// The build recorded one tag per platform.
    Recorded(Vec<String>),
    /// A single image in the control plane's store, to inspect.
    InspectLocal(String),
    /// Nothing says, without guessing.
    Unknown,
}

fn platform_lookup(
    build_outputs: Option<&serde_json::Value>,
    image_name: Option<&str>,
    metadata: Option<&deployments::DeploymentMetadata>,
    project_source_type: Option<temps_entities::source_type::SourceType>,
) -> PlatformLookup {
    let recorded = build_outputs
        .and_then(|outputs| outputs.get("image_tags_by_platform"))
        .and_then(|tags| serde_json::from_value::<HashMap<String, String>>(tags.clone()).ok())
        .map(|tags| recorded_image_platforms(&tags))
        .unwrap_or_default();
    if !recorded.is_empty() {
        return PlatformLookup::Recorded(recorded);
    }
    let (Some(image), Some(source_type)) = (
        image_name.filter(|image| !image.is_empty()),
        project_source_type,
    ) else {
        return PlatformLookup::Unknown;
    };
    match DeployImageSource::for_existing_deployment(source_type, metadata, image) {
        DeployImageSource::ControlPlaneLocal => PlatformLookup::InspectLocal(image.to_string()),
        DeployImageSource::Registry => PlatformLookup::Unknown,
    }
}

/// What makes one scheduling pass differ from another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PlacementQuestion {
    candidates: Vec<i32>,
    labels: Option<String>,
    host_access_slug: Option<String>,
    replicas: u32,
    anti_affinity: bool,
    exclude_node_ids: Vec<i32>,
    image_platforms: Vec<String>,
}

/// One scheduling pass to ask about.
struct PlacementAsk<'a> {
    candidates: Vec<i32>,
    labels: Option<&'a serde_json::Value>,
    host_access_slug: Option<&'a str>,
    replicas: u32,
    anti_affinity: bool,
    exclude_node_ids: &'a [i32],
    /// Empty when unknown: nodes aren't filtered by platform.
    image_platforms: &'a [String],
}

/// Where a replacement for this environment's replica may go, resolved with
/// the deploy workflow's own [`PlacementSettings`], so a drain can't approve a
/// node the replacement can't use.
#[derive(Clone, Debug, PartialEq)]
struct PlacementRules {
    target_nodes: Option<Vec<i32>>,
    target_labels: Option<serde_json::Value>,
    anti_affinity: bool,
    /// Replicas the redeploy starts: the environment's setting, then the
    /// project's. The replicas running now can differ when the setting
    /// changed without a redeploy.
    replicas: u32,
    /// Only set for a project this control plane declares for host Docker access,
    /// the one case where its identity changes the answer. Leaving it off for the
    /// rest lets environments with the same rules share a scheduling pass.
    host_access_slug: Option<String>,
}

impl Default for PlacementRules {
    fn default() -> Self {
        Self::resolve(None, None, None)
    }
}

impl PlacementRules {
    fn resolve(
        environment: Option<&temps_entities::deployment_config::DeploymentConfig>,
        project: Option<&temps_entities::deployment_config::DeploymentConfig>,
        host_access_slug: Option<&str>,
    ) -> Self {
        let settings = PlacementSettings::resolve(environment, project);
        Self {
            target_nodes: settings.target_nodes,
            target_labels: settings.target_labels,
            anti_affinity: settings.anti_affinity,
            // Below one, the redeploy is refused before it places anything;
            // asking for one keeps the drain's answer about where it could go.
            replicas: settings
                .replicas
                .map_or(1, |replicas| u32::try_from(replicas.max(1)).unwrap_or(1)),
            host_access_slug: host_access_slug.map(str::to_string),
        }
    }
}

/// The replica count to ask the scheduler for, refused above
/// `MAX_REPLICAS` as the deploy is: a row saved before the limit was checked
/// on save can hold any count, and the scheduler allocates one assignment per
/// replica. A planning error, not a refusal, so a bad setting stops the drain
/// rather than retiring a replica.
fn replacement_replicas(
    configured: u32,
    dep: &AffectedDeployment,
    node_id: i32,
) -> Result<u32, DeploymentError> {
    let max = temps_entities::deployment_config::MAX_REPLICAS.unsigned_abs();
    if configured > max {
        return Err(DeploymentError::InvalidInput(format!(
            "environment {} of project {} is set to {configured} replicas, above the maximum of \
             {max}, so the drain of node {node_id} cannot plan where deployment {} goes; lower \
             it in the environment settings and drain again",
            dep.environment_id, dep.project_id, dep.deployment_id
        )));
    }
    Ok(configured)
}

/// Refuse the drain if any current deployment's environment asks for more
/// replicas than the limit ([`replacement_replicas`]), whatever the placement
/// would answer: the count comes from the deploy's own [`PlacementSettings`],
/// and is checked before the scheduler is asked anything.
fn check_replica_limits(
    affected: &[AffectedDeployment],
    rules: &HashMap<i32, PlacementRules>,
    node_id: i32,
) -> Result<(), DeploymentError> {
    for dep in affected.iter().filter(|dep| dep.is_current) {
        let configured = rules.get(&dep.environment_id).map_or_else(
            || PlacementRules::default().replicas,
            |rules| rules.replicas,
        );
        replacement_replicas(configured, dep, node_id)?;
    }
    Ok(())
}

/// What one scheduling pass answered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Placed {
    /// Every replica asked for got a node.
    placed_all: bool,
    /// Two of them got the same node.
    shares_node: bool,
}

impl Placed {
    fn of(assignments: &[NodeAssignment], replicas: u32) -> Self {
        let nodes: HashSet<Option<i32>> = assignments
            .iter()
            .map(|assignment| match assignment {
                NodeAssignment::Local => None,
                NodeAssignment::Remote { node_id, .. } => Some(*node_id),
            })
            .collect();
        Self {
            placed_all: assignments.len() >= replicas as usize,
            shares_node: nodes.len() < assignments.len(),
        }
    }
}

/// Whether the scheduler would place `ask.replicas` replicas on these nodes under
/// these labels and platforms. A refusal is an answer; any other failure (the
/// node list could not be read) is returned, so the drain stops before it
/// changes anything rather than retiring a replica on a guess. Failures are not
/// cached.
async fn can_place(
    scheduler: &NodeScheduler,
    ask: PlacementAsk<'_>,
    known: &mut HashMap<PlacementQuestion, Placed>,
) -> Result<Placed, NodeError> {
    // Empty target ids mean "no constraint" to the scheduler, not "nowhere".
    if ask.candidates.is_empty() {
        return Ok(Placed::default());
    }
    let key = PlacementQuestion {
        candidates: ask.candidates.clone(),
        labels: ask.labels.map(|labels| labels.to_string()),
        host_access_slug: ask.host_access_slug.map(str::to_string),
        replicas: ask.replicas,
        anti_affinity: ask.anti_affinity,
        exclude_node_ids: ask.exclude_node_ids.to_vec(),
        image_platforms: ask.image_platforms.to_vec(),
    };
    if let Some(answer) = known.get(&key) {
        return Ok(*answer);
    }
    let answer = scheduler
        .schedule_placement(ReplicaPlacementRequest {
            replica_count: ask.replicas,
            labels: ask.labels,
            target_node_ids: Some(&ask.candidates),
            anti_affinity: ask.anti_affinity,
            exclude_node_ids: ask.exclude_node_ids,
            image_platforms: ask.image_platforms,
            project_slug: ask.host_access_slug,
            exclude_control_plane: false,
        })
        .await;
    let answer = match answer {
        Ok(outcome) => Placed::of(&outcome.assignments, ask.replicas),
        Err(error) if is_placement_refusal(&error) => Placed::default(),
        Err(error) => return Err(error),
    };
    known.insert(key, answer);
    Ok(answer)
}

/// Whether the scheduler answered "these replicas cannot go there", as opposed
/// to failing to work it out.
fn is_placement_refusal(error: &NodeError) -> bool {
    matches!(
        error,
        NodeError::NoCompatibleNode { .. }
            | NodeError::InsufficientCompatibleNodes { .. }
            | NodeError::PlacementConstraintsUnsatisfied { .. }
            | NodeError::DedicatedNodesNotPinned { .. }
            | NodeError::InsufficientDiskSpace { .. }
            | NodeError::LocalWorkloadsDisabled { .. }
            | NodeError::DockerSocketNotSchedulable { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_entities::deployment_config::DeploymentConfig;

    /// A project pinned to the node being drained has nowhere else to go, even
    /// though other nodes are up, unless its environment says otherwise.
    #[test]
    fn an_environment_with_no_rules_of_its_own_follows_its_project() {
        let project = DeploymentConfig {
            target_nodes: Some(vec![4]),
            target_labels: Some(serde_json::json!({"gpu": "true"})),
            anti_affinity: false,
            ..Default::default()
        };
        let rules = PlacementRules::resolve(None, Some(&project), None);
        assert_eq!(rules.target_nodes, Some(vec![4]));
        assert_eq!(
            rules.target_labels,
            Some(serde_json::json!({"gpu": "true"}))
        );
        assert!(!rules.anti_affinity);
    }

    #[test]
    fn an_environments_own_rules_win_and_an_empty_one_inherits() {
        let project = DeploymentConfig {
            target_nodes: Some(vec![4]),
            anti_affinity: false,
            ..Default::default()
        };
        let own = DeploymentConfig {
            target_nodes: Some(vec![5]),
            ..Default::default()
        };
        let rules = PlacementRules::resolve(Some(&own), Some(&project), None);
        assert_eq!(rules.target_nodes, Some(vec![5]));
        assert!(rules.anti_affinity, "the environment's setting applies");

        let cleared = DeploymentConfig {
            target_nodes: Some(vec![]),
            ..Default::default()
        };
        let rules = PlacementRules::resolve(Some(&cleared), Some(&project), None);
        assert_eq!(rules.target_nodes, Some(vec![4]));
    }

    /// The placement is asked for the replicas the redeploy will start, from
    /// the environment then the project as the deploy workflow resolves them,
    /// not the replicas running now: those can differ after the setting
    /// changed without a redeploy.
    #[test]
    fn the_replacement_is_placed_with_the_configured_replica_count() {
        let project = DeploymentConfig {
            replicas: 3,
            ..Default::default()
        };
        let own = DeploymentConfig {
            replicas: 2,
            ..Default::default()
        };
        assert_eq!(
            PlacementRules::resolve(Some(&own), Some(&project), None).replicas,
            2
        );
        assert_eq!(
            PlacementRules::resolve(None, Some(&project), None).replicas,
            3
        );
        assert_eq!(PlacementRules::resolve(None, None, None).replicas, 1);
        let zero = DeploymentConfig {
            replicas: 0,
            ..Default::default()
        };
        assert_eq!(PlacementRules::resolve(Some(&zero), None, None).replicas, 1);
    }

    /// A count saved before the limit existed stops the drain with an error
    /// naming the environment, before the scheduler is asked to allocate it.
    #[test]
    fn a_replica_count_above_the_limit_stops_the_plan() {
        let max = temps_entities::deployment_config::MAX_REPLICAS.unsigned_abs();
        assert_eq!(
            replacement_replicas(max, &dep(), 1).expect("at the limit"),
            max
        );
        let resolved = PlacementRules::resolve(
            Some(&DeploymentConfig {
                replicas: i32::MAX,
                ..Default::default()
            }),
            None,
            None,
        )
        .replicas;
        let error = replacement_replicas(resolved, &dep(), 1).expect_err("above the limit");
        let message = error.to_string();
        assert!(
            matches!(error, DeploymentError::InvalidInput(_)),
            "{message}"
        );
        assert!(message.contains("environment 2 of project 1"), "{message}");
        assert!(message.contains("node 1"), "{message}");
    }

    /// The limit is checked for every current deployment before any
    /// placement, so one with nowhere else to go (whose placement pass would
    /// not ask for its full count) still stops the drain instead of being
    /// retired. A deployment the environment no longer serves is not checked.
    #[test]
    fn every_current_deployment_has_its_replica_count_checked_before_placement() {
        let over = PlacementRules::resolve(
            Some(&DeploymentConfig {
                replicas: i32::MAX,
                ..Default::default()
            }),
            None,
            None,
        );
        let rules = HashMap::from([(2, over)]);
        let error = check_replica_limits(&[dep()], &rules, 1).expect_err("above the limit");
        assert!(matches!(error, DeploymentError::InvalidInput(_)), "{error}");
        assert!(
            error.to_string().contains("environment 2 of project 1"),
            "{error}"
        );

        let mut superseded = dep();
        superseded.is_current = false;
        check_replica_limits(&[superseded], &rules, 1).expect("not current, not planned");
        check_replica_limits(&[dep()], &HashMap::new(), 1).expect("no rules: one replica");
    }

    /// A scheduler refusal is an answer the drain decides on; a failure to read
    /// the nodes is not, and stops the drain before anything changes.
    #[test]
    fn only_a_refusal_counts_as_nowhere_to_go() {
        assert!(is_placement_refusal(&NodeError::NoCompatibleNode {
            image_platforms: "linux/arm64".to_string(),
            local_platform: "linux/amd64".to_string(),
        }));
        assert!(is_placement_refusal(&NodeError::LocalWorkloadsDisabled {
            requested_replicas: 2,
        }));
        assert!(!is_placement_refusal(&NodeError::Database(
            sea_orm::DbErr::Custom("connection reset".to_string())
        )));
    }

    #[test]
    fn no_settings_anywhere_spreads_replicas_without_constraints() {
        let rules = PlacementRules::default();
        assert_eq!(rules.target_nodes, None);
        assert_eq!(rules.target_labels, None);
        assert!(rules.anti_affinity);
    }

    fn dep() -> AffectedDeployment {
        AffectedDeployment {
            project_id: 1,
            environment_id: 2,
            deployment_id: 3,
            is_current: true,
            containers_on_node: 1,
            total_active_containers: 2,
            drain_decision: None,
            image_platforms_unknown: None,
        }
    }

    fn facts(confirmed: usize, place: bool, spare: bool) -> DrainFacts {
        DrainFacts {
            confirmed_elsewhere: confirmed,
            can_place_elsewhere: place,
            replicas_fit_elsewhere: place,
            replicas_share_node: place && !spare,
        }
    }

    fn remote(node_id: i32) -> NodeAssignment {
        NodeAssignment::Remote {
            node_id,
            node_name: format!("node-{node_id}"),
            address: String::new(),
            private_address: String::new(),
            platform: None,
        }
    }

    /// Whether replicas share a node comes from where the scheduler put every
    /// one of them, not from whether one node is free: two replicas moving
    /// to one spare node still share it.
    #[test]
    fn sharing_is_read_from_the_whole_placement() {
        assert_eq!(
            Placed::of(&[remote(2), remote(3)], 2),
            Placed {
                placed_all: true,
                shares_node: false
            }
        );
        assert_eq!(
            Placed::of(&[remote(2), remote(2), NodeAssignment::Local], 3),
            Placed {
                placed_all: true,
                shares_node: true
            }
        );
        assert_eq!(
            Placed::of(&[NodeAssignment::Local, NodeAssignment::Local], 2),
            Placed {
                placed_all: true,
                shares_node: true
            }
        );
        assert_eq!(
            Placed::of(&[remote(2)], 2),
            Placed {
                placed_all: false,
                shares_node: false
            }
        );
    }

    /// The reported outage: the row for the other replica is there, but its worker
    /// just died, and nowhere else can run it. Retiring would take the app down.
    #[test]
    fn nothing_confirmed_and_nowhere_to_go_is_refused_not_retired() {
        let decision = decide(facts(0, false, false), &dep());
        let DrainDecision::Refuse { reason } = decision else {
            panic!("expected a refusal, got {decision:?}");
        };
        assert!(reason.contains("deployment 3"), "{reason}");
        assert!(reason.contains("project 1"), "{reason}");
    }

    #[test]
    fn nothing_confirmed_with_somewhere_to_go_starts_a_replacement_first() {
        assert_eq!(
            decide(facts(0, true, false), &dep()),
            DrainDecision::Redeploy { shares_node: true }
        );
        assert_eq!(
            decide(facts(0, true, true), &dep()),
            DrainDecision::Redeploy { shares_node: false }
        );
        let lasting_exclusion = DrainFacts {
            replicas_fit_elsewhere: false,
            ..facts(0, true, false)
        };
        assert_eq!(
            decide(lasting_exclusion, &dep()),
            DrainDecision::Redeploy { shares_node: false },
            "with nothing else serving, the redeploy is the only way to keep it up"
        );
    }

    #[test]
    fn a_confirmed_replica_with_a_spare_node_keeps_the_replica_count() {
        assert_eq!(
            decide(facts(1, true, true), &dep()),
            DrainDecision::Redeploy { shares_node: false }
        );
    }

    /// Every other eligible node already hosts one. Anti-affinity is a
    /// preference, as placement treats it: the replacement shares a node and the
    /// deployment keeps its replica count, rather than running short.
    #[test]
    fn a_confirmed_replica_with_no_spare_node_shares_a_node_instead_of_running_short() {
        assert_eq!(
            decide(facts(1, true, false), &dep()),
            DrainDecision::Redeploy { shares_node: true }
        );
    }

    /// The scheduler won't place every replica (a node is excluded for a
    /// lasting reason, so the spread can't be met), even with a spare node, or
    /// no other node can run it at all: the confirmed replica keeps serving and
    /// this one is restored on undrain, rather than a redeploy that fails.
    #[test]
    fn a_confirmed_replica_that_cannot_be_replaced_retires_and_restores_on_undrain() {
        let refused_spread = DrainFacts {
            replicas_fit_elsewhere: false,
            ..facts(1, true, false)
        };
        let refused_with_a_spare = DrainFacts {
            replicas_fit_elsewhere: false,
            ..facts(1, true, true)
        };
        for facts in [refused_spread, refused_with_a_spare, facts(1, false, false)] {
            assert_eq!(
                decide(facts, &dep()),
                DrainDecision::Retire {
                    restore_after_undrain: true
                }
            );
        }
    }

    fn reachable(ids: &[i32]) -> ReachableNodes {
        ReachableNodes {
            ids: ids.iter().copied().collect(),
            dedicated: HashSet::new(),
        }
    }

    /// An unpinned redeploy can't use a dedicated node, so it can't count as
    /// somewhere to go, unless the environment names it.
    #[test]
    fn a_dedicated_node_is_a_candidate_only_when_targeted() {
        let nodes = ReachableNodes {
            ids: [2, 3].into(),
            dedicated: [3].into(),
        };
        assert_eq!(candidate_nodes(None, &nodes, 1, false), vec![2]);
        assert_eq!(candidate_nodes(Some(&[3]), &nodes, 1, false), vec![3]);
    }

    #[test]
    fn candidates_honour_targets_and_leave_out_the_draining_and_unreachable_nodes() {
        let reachable = reachable(&[2, 3]);
        assert_eq!(
            candidate_nodes(Some(&[1, 2, 4]), &reachable, 1, false),
            vec![2]
        );
        assert_eq!(
            candidate_nodes(Some(&[1]), &reachable, 1, false),
            Vec::<i32>::new()
        );
        assert_eq!(candidate_nodes(None, &reachable, 1, false), vec![2, 3]);
    }

    #[test]
    fn the_control_plane_is_a_candidate_only_when_it_runs_workloads() {
        let reachable = reachable(&[2]);
        assert_eq!(
            candidate_nodes(None, &reachable, 1, true),
            vec![CONTROL_PLANE_NODE_ID, 2]
        );
        assert_eq!(
            candidate_nodes(Some(&[CONTROL_PLANE_NODE_ID]), &reachable, 1, true),
            vec![CONTROL_PLANE_NODE_ID]
        );
        assert_eq!(
            candidate_nodes(Some(&[CONTROL_PLANE_NODE_ID]), &reachable, 1, false),
            Vec::<i32>::new()
        );
    }

    // ── Placement with the redeploy's inputs, against the real scheduler ──

    use sea_orm::{ActiveModelTrait, Set};
    use std::sync::Arc;
    use temps_test_utils::TestDatabase;

    async fn test_db() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker unavailable; skipping: {error}");
                None
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        }
    }

    async fn worker(
        db: &temps_database::DbConnection,
        name: &str,
        architecture: &str,
        labels: serde_json::Value,
    ) -> i32 {
        let encryption = temps_core::EncryptionService::new("01234567890123456789012345678901")
            .expect("test key");
        temps_entities::nodes::ActiveModel {
            name: Set(name.to_string()),
            token_hash: Set(format!("hash-{name}")),
            token_encrypted: Set(Some(encryption.encrypt(b"agent-token").expect("encrypt"))),
            address: Set("http://127.0.0.1:9".to_string()),
            private_address: Set("127.0.0.1".to_string()),
            role: Set("worker".to_string()),
            status: Set("active".to_string()),
            labels: Set(labels),
            capacity: Set(serde_json::json!({})),
            architecture: Set(Some(architecture.to_string())),
            last_heartbeat: Set(Some(chrono::Utc::now())),
            dns_resolver_consecutive_failures: Set(0),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert node")
        .id
    }

    /// Workers only, no local workloads: node A (being drained) and two
    /// amd64 workers B and C, B labelled `gpu`.
    struct Cluster {
        _db: TestDatabase,
        scheduler: NodeScheduler,
        draining: i32,
        b: i32,
        c: i32,
    }

    async fn cluster() -> Option<Cluster> {
        let test_db = test_db().await?;
        let db = test_db.connection_arc();
        let draining = worker(&db, "node-a", "linux/amd64", serde_json::json!({})).await;
        let b = worker(
            &db,
            "node-b",
            "linux/amd64",
            serde_json::json!({"gpu": "true"}),
        )
        .await;
        let c = worker(&db, "node-c", "linux/amd64", serde_json::json!({})).await;
        let scheduler = NodeScheduler::new(Arc::new(crate::services::NodeService::new(db.clone())))
            .with_local_workloads_enabled(false);
        Some(Cluster {
            _db: test_db,
            scheduler,
            draining,
            b,
            c,
        })
    }

    impl Cluster {
        async fn assess(
            &self,
            rules: &PlacementRules,
            image_platforms: Option<&[String]>,
            confirmed_elsewhere: usize,
        ) -> DrainDecision {
            assess_replacement(
                &self.scheduler,
                &reachable(&[self.b, self.c]),
                self.draining,
                Replacement {
                    rules,
                    image_platforms,
                    outgoing_nodes: &[],
                },
                confirmed_elsewhere,
                &dep(),
                &mut HashMap::new(),
            )
            .await
            .expect("the scheduler answers")
        }
    }

    fn platforms(platforms: &[&str]) -> Vec<String> {
        platforms
            .iter()
            .map(|platform| platform.to_string())
            .collect()
    }

    /// The redeploy's node pool is the environment's or project's labels and
    /// target nodes. A pool with no node but the draining one leaves the
    /// replacement nowhere to go, though other nodes are up: with nothing else
    /// serving, the drain is refused.
    #[tokio::test]
    async fn a_node_pool_without_another_node_refuses_the_drain() {
        let Some(cluster) = cluster().await else {
            return;
        };
        let pinned = PlacementRules::resolve(
            None,
            Some(&DeploymentConfig {
                target_nodes: Some(vec![cluster.draining]),
                ..Default::default()
            }),
            None,
        );
        let labelled = PlacementRules::resolve(
            Some(&DeploymentConfig {
                target_labels: Some(serde_json::json!({"zone": "edge"})),
                ..Default::default()
            }),
            None,
            None,
        );
        let amd64 = platforms(&["linux/amd64"]);
        for rules in [&pinned, &labelled] {
            let decision = cluster.assess(rules, Some(&amd64), 0).await;
            assert!(
                matches!(decision, DrainDecision::Refuse { .. }),
                "{rules:?}: {decision:?}"
            );
        }
        // The label the pool asks for is on B: the replacement goes there.
        let on_b = PlacementRules::resolve(
            Some(&DeploymentConfig {
                target_labels: Some(serde_json::json!({"gpu": "true"})),
                ..Default::default()
            }),
            None,
            None,
        );
        assert!(matches!(
            cluster.assess(&on_b, Some(&amd64), 0).await,
            DrainDecision::Redeploy { .. }
        ));
    }

    /// An arm64-only image can't run on the amd64 nodes left: nothing serving
    /// elsewhere refuses the drain, and a replica confirmed elsewhere retires
    /// this one rather than starting a redeploy the scheduler would refuse.
    #[tokio::test]
    async fn an_image_no_other_node_can_run_refuses_or_retires() {
        let Some(cluster) = cluster().await else {
            return;
        };
        let rules = PlacementRules::default();
        let arm64 = platforms(&["linux/arm64"]);
        let decision = cluster.assess(&rules, Some(&arm64), 0).await;
        assert!(
            matches!(decision, DrainDecision::Refuse { .. }),
            "{decision:?}"
        );
        assert_eq!(
            cluster.assess(&rules, Some(&arm64), 1).await,
            DrainDecision::Retire {
                restore_after_undrain: true
            }
        );
    }

    /// Without the image's platforms the check is today's: nodes aren't
    /// filtered by platform, so the drain redeploys, whatever the image runs
    /// on, and warns that the redeploy may be refused.
    #[tokio::test]
    async fn unknown_platforms_fall_back_to_placing_without_them_and_warn() {
        let Some(cluster) = cluster().await else {
            return;
        };
        let decision = cluster.assess(&PlacementRules::default(), None, 0).await;
        assert_eq!(decision, DrainDecision::Redeploy { shares_node: false });

        let mut dep = dep();
        dep.image_platforms_unknown = platforms_unknown_for(&decision, None, "shop", "production");
        dep.drain_decision = Some(decision);
        let [warning] = dep.drain_warnings().try_into().expect("one warning");
        assert!(
            warning.starts_with(
                "Could not verify image platforms for shop/production (deployment 3); the \
                 redeploy may be refused"
            ),
            "{warning}"
        );
    }

    #[test]
    fn only_a_redeploy_without_platforms_is_warned_about() {
        let redeploy = DrainDecision::Redeploy { shares_node: false };
        let retire = DrainDecision::Retire {
            restore_after_undrain: true,
        };
        let amd64 = platforms(&["linux/amd64"]);
        assert_eq!(
            platforms_unknown_for(&redeploy, None, "shop", "production"),
            Some("shop/production".to_string())
        );
        assert_eq!(
            platforms_unknown_for(&redeploy, Some(&amd64), "shop", "production"),
            None
        );
        assert_eq!(
            platforms_unknown_for(&retire, None, "shop", "production"),
            None
        );
    }

    #[tokio::test]
    async fn an_image_another_node_runs_is_redeployed() {
        let Some(cluster) = cluster().await else {
            return;
        };
        let rules = PlacementRules::resolve(
            Some(&DeploymentConfig {
                replicas: 2,
                ..Default::default()
            }),
            None,
            None,
        );
        let both = platforms(&["linux/amd64", "linux/arm64"]);
        assert_eq!(
            cluster.assess(&rules, Some(&both), 1).await,
            DrainDecision::Redeploy { shares_node: false }
        );
    }

    /// The redeploy keeps off the nodes of the deployment it replaces when it
    /// can; with B excluded, both replicas land on C.
    #[tokio::test]
    async fn the_replacement_keeps_off_the_outgoing_replicas_nodes() {
        let Some(cluster) = cluster().await else {
            return;
        };
        let rules = PlacementRules::resolve(
            Some(&DeploymentConfig {
                replicas: 2,
                ..Default::default()
            }),
            None,
            None,
        );
        let decision = assess_replacement(
            &cluster.scheduler,
            &reachable(&[cluster.b, cluster.c]),
            cluster.draining,
            Replacement {
                rules: &rules,
                image_platforms: Some(&platforms(&["linux/amd64"])),
                outgoing_nodes: &[cluster.b],
            },
            1,
            &dep(),
            &mut HashMap::new(),
        )
        .await
        .expect("the scheduler answers");
        assert_eq!(decision, DrainDecision::Redeploy { shares_node: true });
    }

    /// The platforms come from what the build recorded, else the control
    /// plane's copy of a single image; a registry image or a deployment with
    /// no image isn't guessed at.
    #[test]
    fn image_platforms_are_read_from_the_build_or_the_local_image() {
        use temps_entities::source_type::SourceType;
        let multi = serde_json::json!({
            "image_tag": "app:1",
            "image_tags_by_platform": {"linux/arm64": "app:1-arm64", "linux/amd64": "app:1"},
        });
        assert_eq!(
            platform_lookup(Some(&multi), Some("app:1"), None, Some(SourceType::Git)),
            PlatformLookup::Recorded(platforms(&["linux/amd64", "linux/arm64"]))
        );
        let single = serde_json::json!({"image_tag": "app:1", "image_tags_by_platform": {}});
        assert_eq!(
            platform_lookup(Some(&single), Some("app:1"), None, Some(SourceType::Git)),
            PlatformLookup::InspectLocal("app:1".to_string())
        );
        assert_eq!(
            platform_lookup(None, Some("app:1"), None, Some(SourceType::Git)),
            PlatformLookup::InspectLocal("app:1".to_string())
        );
        assert_eq!(
            platform_lookup(
                None,
                Some("registry.example.com/app:1"),
                None,
                Some(SourceType::DockerImage)
            ),
            PlatformLookup::Unknown
        );
        assert_eq!(
            platform_lookup(Some(&single), None, None, Some(SourceType::Git)),
            PlatformLookup::Unknown
        );
        assert_eq!(
            platform_lookup(None, Some("app:1"), None, None),
            PlatformLookup::Unknown
        );
    }
}
