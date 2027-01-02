// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public TCP and UDP ports of an environment: the environment side
//! (ADR-143).
//!
//! Pools, claims and their states are written once, for every workload kind,
//! in `temps-workload-ports`. This module answers what is particular to an
//! environment: which server it is on, which of its settings a port does not
//! work with, which protections a port bypasses, and how it is redeployed
//! when a port is given up.
//!
//! An environment with a claim is pinned with the setting users already
//! have: the claim writes its server into the environment's `target_nodes`,
//! so scheduling, drains and failover treat it as any other pinned
//! environment. Saving the settings refuses to change that while the claim
//! exists (`workload_public_ports::refuses_deployment_config`).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, DatabaseTransaction,
    EntityTrait, QueryFilter, QueryOrder, QuerySelect,
};
use temps_config::deployment_config::DeploymentConfigExt;
use temps_core::public_ports::STOP_TIMEOUT_WITH_PORT_SECONDS;
use temps_entities::environment_workload_mode::EnvironmentWorkloadMode;
use temps_entities::preset::Preset;
use temps_entities::{
    compose_placements, deployment_containers, deployments, environments, ingress_access_policies,
    ingress_endpoints, nodes, project_ip_access_rules, projects,
    workload_public_ports::PublicPortTransport,
};
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_ports::adapter::{SuggestedPort, WorkloadService};
use temps_workload_ports::service::{Claimed, WorkloadPorts};
use temps_workload_ports::{
    Blocker, NewClaim, PortsWorkload, PublicPortError, PublicPortService, Removal, Republish,
    ServerPin, WorkloadPortsAdapter,
};

use super::egress_recording::running_container;
use super::job_processor::supersede::{self, SUPERSEDABLE_STATES};
use super::services::DeploymentService;

mod rollout;

pub(crate) use rollout::port_mapping;
pub use rollout::{FormerPorts, PublicPortRollout, RolloutError, Stopping};

const NOUN: &str = "environment";

/// The identity of environment `id` as a workload.
pub fn workload(environment_id: i32) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Deployment, i64::from(environment_id))
}

/// An environment's row, or nothing when it does not exist, was deleted, or
/// its id does not fit one.
async fn live_environment<C: sea_orm::ConnectionTrait>(
    conn: &C,
    id: i64,
    lock: bool,
) -> Result<environments::Model, PublicPortError> {
    let not_found = || PublicPortError::WorkloadNotFound { noun: NOUN, id };
    let environment_id = i32::try_from(id).map_err(|_| not_found())?;
    let mut query = environments::Entity::find_by_id(environment_id)
        .filter(environments::Column::DeletedAt.is_null());
    if lock {
        query = query.lock_exclusive();
    }
    query
        .one(conn)
        .await
        .map_err(PublicPortError::db("reading an environment"))?
        .ok_or_else(not_found)
}

async fn project_of<C: sea_orm::ConnectionTrait>(
    conn: &C,
    environment: &environments::Model,
) -> Result<projects::Model, PublicPortError> {
    projects::Entity::find_by_id(environment.project_id)
        .one(conn)
        .await
        .map_err(PublicPortError::db("reading an environment's project"))?
        .ok_or(PublicPortError::WorkloadNotFound {
            noun: NOUN,
            id: i64::from(environment.id),
        })
}

/// Why a deployment of an image cannot publish the public ports its
/// environment holds. The settings are checked when a port is claimed and
/// when they are saved; a deployment planned before that may have others.
pub(crate) fn publishing_blocker(mode: EnvironmentWorkloadMode, replicas: u32) -> Option<String> {
    if mode == EnvironmentWorkloadMode::Enforce {
        return Some(
            "This environment has public ports, which its workload_mode (enforce) cannot publish \
             yet. Set workload_mode to legacy or shadow, or remove the ports"
                .to_string(),
        );
    }
    (replicas > 1).then(|| {
        format!(
            "This environment has public ports, and one port can only reach one container, but \
             this deployment was to start {replicas} replicas. Set its replicas to 1 and deploy \
             again, or remove the ports"
        )
    })
}

/// The settings of `environment` that a public port does not work with.
fn blockers(environment: &environments::Model, project: &projects::Model) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    // As the deploy path resolves them: the environment's own settings when
    // it has any, else the project's.
    let config = environment
        .deployment_config
        .as_ref()
        .or(project.deployment_config.as_ref());
    if environment.is_preview {
        blockers.push(Blocker {
            code: "preview",
            reason: "preview environments come and go with their branch, and a public port \
                     belongs to one environment for good. Use a permanent environment"
                .to_string(),
        });
    }
    let replicas = config.map_or(1, |config| config.replicas);
    if replicas > 1 {
        blockers.push(Blocker {
            code: "replicas",
            reason: format!(
                "it runs {replicas} replicas, and one port can only reach one. Set its replicas \
                 to 1"
            ),
        });
    }
    if config.is_some_and(|config| config.on_demand) {
        blockers.push(Blocker {
            code: "on_demand",
            reason: "it scales to zero, and only a web request wakes it: a client of the public \
                     port never could. Turn scale-to-zero off"
                .to_string(),
        });
    }
    if environment.workload_mode == EnvironmentWorkloadMode::Enforce
        && project.preset != Preset::DockerCompose
    {
        blockers.push(Blocker {
            code: "workload",
            reason: "its workload mode is `enforce`, which cannot publish a public port yet. Set \
                     the workload mode to `legacy` or `shadow`"
                .to_string(),
        });
    }
    blockers
}

/// The shared port service as an environment's own URLs use it: every call
/// names the project too, and an environment of another project does not
/// exist.
pub struct EnvironmentPublicPorts {
    db: Arc<DatabaseConnection>,
    ports: Arc<PublicPortService>,
    /// This server's image store, for the ports an image says it listens on.
    images: Arc<dyn temps_deployer::ImageBuilder>,
}

/// How long the page waits to learn what an image exposes.
const SUGGESTIONS_TIMEOUT: Duration = Duration::from_secs(2);
/// Services looked at for suggestions, each one request to Docker.
const MAX_SUGGESTED_SERVICES: usize = 16;

impl EnvironmentPublicPorts {
    pub fn new(
        db: Arc<DatabaseConnection>,
        ports: Arc<PublicPortService>,
        images: Arc<dyn temps_deployer::ImageBuilder>,
    ) -> Self {
        Self { db, ports, images }
    }

    async fn of_project(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<environments::Model, PublicPortError> {
        let id = i64::from(environment_id);
        let environment = live_environment(self.db.as_ref(), id, false).await?;
        if environment.project_id != project_id {
            return Err(PublicPortError::WorkloadNotFound { noun: NOUN, id });
        }
        Ok(environment)
    }

    pub async fn status(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<WorkloadPorts, PublicPortError> {
        let environment = self.of_project(project_id, environment_id).await?;
        let mut status = self.ports.status(workload(environment.id)).await?;
        self.suggest(&environment, &mut status).await?;
        Ok(status)
    }

    /// Fill in the ports the running images `EXPOSE`, except the ones that
    /// are open already and an app's own port: that one is reached through
    /// the proxy, and opening it would only go around it. Only a help for the form: an image on a worker is
    /// not looked at, and one that cannot be read suggests nothing.
    async fn suggest(
        &self,
        environment: &environments::Model,
        status: &mut WorkloadPorts,
    ) -> Result<(), PublicPortError> {
        let running = running_containers(self.db.as_ref(), environment).await?;
        let containers: Vec<_> = status
            .workload
            .services
            .iter()
            .take(MAX_SUGGESTED_SERVICES)
            .map(|service| {
                running
                    .iter()
                    .filter(|container| container.node_id.is_none())
                    .find(|container| {
                        service.name.is_none() || container.service_name == service.name
                    })
            })
            .collect();
        let exposed = futures::future::join_all(containers.iter().map(|container| {
            self.exposed_by(container.and_then(|container| container.image_name.clone()))
        }))
        .await;
        for ((service, container), mut ports) in status
            .workload
            .services
            .iter_mut()
            .zip(containers)
            .zip(exposed)
        {
            // A Compose service's first port may be any kind of port.
            let proxied = container
                .filter(|_| service.name.is_none())
                .and_then(|container| container.container_port);
            ports.retain(|port| {
                let own = port.transport == PublicPortTransport::Tcp
                    && proxied == Some(i32::from(port.container_port));
                !own && !status.claims.iter().any(|claim| {
                    claim.service_name == service.name
                        && claim.transport == port.transport
                        && claim.container_port == i32::from(port.container_port)
                })
            });
            service.suggested_ports = ports;
        }
        Ok(())
    }

    async fn exposed_by(&self, image: Option<String>) -> Vec<SuggestedPort> {
        let Some(image) = image else {
            return Vec::new();
        };
        let inspected =
            tokio::time::timeout(SUGGESTIONS_TIMEOUT, self.images.inspect_image(&image)).await;
        let config = match inspected {
            Ok(Ok(info)) => info.config.unwrap_or_default(),
            Ok(Err(error)) => {
                tracing::debug!(%image, %error, "Could not read which ports an image exposes");
                return Vec::new();
            }
            Err(_) => {
                tracing::debug!(%image, "Reading which ports an image exposes took too long");
                return Vec::new();
            }
        };
        // UDP first: HTTP is what the proxy is for.
        let of = |transport: PublicPortTransport, ports: Vec<u16>| {
            ports.into_iter().map(move |container_port| SuggestedPort {
                container_port,
                transport,
            })
        };
        of(PublicPortTransport::Udp, config.exposed_udp_ports)
            .chain(of(PublicPortTransport::Tcp, config.exposed_ports))
            .collect()
    }

    pub async fn claim(
        &self,
        project_id: i32,
        environment_id: i32,
        request: NewClaim,
    ) -> Result<Claimed, PublicPortError> {
        let workload = workload(self.of_project(project_id, environment_id).await?.id);
        self.ports.claim(workload, request).await
    }

    pub async fn remove(
        &self,
        project_id: i32,
        environment_id: i32,
        port_id: i64,
    ) -> Result<Removal, PublicPortError> {
        let workload = workload(self.of_project(project_id, environment_id).await?.id);
        self.ports.remove(workload, port_id).await
    }
}

/// The running containers of the environment's current deployment.
async fn running_containers(
    db: &DatabaseConnection,
    environment: &environments::Model,
) -> Result<Vec<deployment_containers::Model>, PublicPortError> {
    let Some(deployment_id) = environment.current_deployment_id else {
        return Ok(Vec::new());
    };
    deployment_containers::Entity::find()
        .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
        .filter(deployment_containers::Column::DeletedAt.is_null())
        .filter(running_container())
        .order_by_asc(deployment_containers::Column::Id)
        .all(db)
        .await
        .map_err(PublicPortError::db(
            "reading where an environment's containers run",
        ))
}

pub struct EnvironmentPortsAdapter {
    db: Arc<DatabaseConnection>,
    deployments: Arc<DeploymentService>,
    /// Whether this process runs workloads itself.
    local_workloads: bool,
}

impl EnvironmentPortsAdapter {
    pub fn new(
        db: Arc<DatabaseConnection>,
        deployments: Arc<DeploymentService>,
        local_workloads: bool,
    ) -> Self {
        Self {
            db,
            deployments,
            local_workloads,
        }
    }

    /// A Compose stack is where its volumes are. An image goes where its
    /// target nodes say, and otherwise stays where it runs.
    async fn server(
        &self,
        environment: &environments::Model,
        project: &projects::Model,
        running: &[deployment_containers::Model],
    ) -> Result<(ServerPin, Option<Blocker>), PublicPortError> {
        if project.preset == Preset::DockerCompose {
            let placement = compose_placements::Entity::find_by_id(environment.id)
                .one(self.db.as_ref())
                .await
                .map_err(PublicPortError::db("reading where a Compose stack lives"))?;
            if let Some(placement) = placement {
                let moving = moving(&placement);
                return Ok((ServerPin::Fixed(placement.node_id), moving));
            }
        }
        let on: BTreeSet<Option<i32>> = running.iter().map(|container| container.node_id).collect();
        let targets: Option<Vec<Option<i32>>> = target_nodes(environment, project).map(|nodes| {
            nodes
                .into_iter()
                .map(temps_workload_ports::types::stored_node)
                .collect()
        });
        Ok(match targets.as_deref() {
            Some([only]) => (ServerPin::Fixed(*only), None),
            Some(several) => (
                ServerPin::Free {
                    default: on
                        .iter()
                        .copied()
                        .find(|node| several.contains(node))
                        .unwrap_or(several[0]),
                },
                None,
            ),
            None => {
                let default = match on.first() {
                    Some(node) => *node,
                    None if self.local_workloads => None,
                    None => self.any_worker().await?,
                };
                (ServerPin::Free { default }, None)
            }
        })
    }

    /// For an environment that never ran, on a control plane that runs
    /// nothing itself.
    async fn any_worker(&self) -> Result<Option<i32>, PublicPortError> {
        nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .filter(nodes::Column::Status.eq("active"))
            .filter(nodes::Column::Role.eq("worker"))
            .order_by_asc(nodes::Column::Id)
            .limit(1)
            .into_tuple()
            .one(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("choosing a server for a public port"))
    }

    /// The proxy's protections this environment has on, by the names the
    /// console gives them.
    async fn protections(
        &self,
        environment: &environments::Model,
        project: &projects::Model,
    ) -> Result<Vec<String>, PublicPortError> {
        let mut names = protections_in_settings(environment, project);
        let signs_in = ingress_access_policies::Entity::find()
            .select_only()
            .column(ingress_access_policies::Column::Id)
            .join(
                sea_orm::JoinType::InnerJoin,
                sea_orm::RelationTrait::def(&ingress_access_policies::Relation::Endpoint),
            )
            .filter(ingress_endpoints::Column::EnvironmentId.eq(environment.id))
            .limit(1)
            .into_tuple::<i64>()
            .one(self.db.as_ref())
            .await
            .map_err(PublicPortError::db(
                "reading an environment's access control",
            ))?;
        if signs_in.is_some() {
            names.push("Access control".to_string());
        }
        let ip_rules = project_ip_access_rules::Entity::find()
            .select_only()
            .column(project_ip_access_rules::Column::Id)
            .filter(project_ip_access_rules::Column::ProjectId.eq(project.id))
            .filter(project_ip_access_rules::Column::Mode.ne("disabled"))
            .filter(
                project_ip_access_rules::Column::EnvironmentId
                    .is_null()
                    .or(project_ip_access_rules::Column::EnvironmentId.eq(environment.id)),
            )
            .limit(1)
            .into_tuple::<i32>()
            .one(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading an environment's IP rules"))?;
        if ip_rules.is_some() {
            names.push("IP access rules".to_string());
        }
        Ok(names)
    }
}

/// A stack that is leaving a server runs on one and belongs to another.
fn moving(placement: &compose_placements::Model) -> Option<Blocker> {
    placement.vacate_pending.then(|| Blocker {
        code: "several_servers",
        reason: "it is moving to another server. Redeploy it to finish the move first".to_string(),
    })
}

/// The environment's target nodes, else the project's, as the scheduler
/// resolves them.
fn target_nodes(environment: &environments::Model, project: &projects::Model) -> Option<Vec<i32>> {
    [
        environment.deployment_config.as_ref(),
        project.deployment_config.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find_map(|config| config.configured_target_nodes().map(<[i32]>::to_vec))
}

fn protections_in_settings(
    environment: &environments::Model,
    project: &projects::Model,
) -> Vec<String> {
    let layers: Vec<_> = [
        environment.deployment_config.as_ref(),
        project.deployment_config.as_ref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|config| config.security.as_ref())
    .collect();
    let mut names = Vec::new();
    let mut add = |on: bool, name: &str| {
        if on {
            names.push(name.to_string());
        }
    };
    add(
        layers
            .iter()
            .find_map(|security| security.password_protection.as_ref())
            .is_some_and(|password| password.enabled),
        "Password protection",
    );
    add(
        layers
            .iter()
            .find_map(|security| security.rate_limiting.as_ref())
            .is_some_and(|limits| limits.enabled == Some(true)),
        "Rate limits",
    );
    add(
        layers
            .iter()
            .find_map(|security| security.geo_restrictions.as_ref())
            .is_some_and(|geo| {
                !geo.blocked_countries.is_empty() || !geo.allowed_countries.is_empty()
            }),
        "Country rules",
    );
    add(
        temps_shield::ShieldMode::effective(
            environment.shield_mode.as_deref(),
            &project.shield_mode,
            environment.attack_mode,
            project.attack_mode,
        )
        .enforces(),
        "Shield",
    );
    names
}

/// How long the environment's process gets to save and exit: what it or its
/// project sets, else the longer default a public port comes with.
fn stop_timeout(environment: &environments::Model, project: &projects::Model) -> i32 {
    let configured = [
        environment.deployment_config.as_ref(),
        project.deployment_config.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find_map(|config| config.stop_timeout_seconds)
    .or(Some(STOP_TIMEOUT_WITH_PORT_SECONDS));
    i32::try_from(temps_config::deployment_config::resolve_stop_timeout_seconds(configured))
        .unwrap_or(STOP_TIMEOUT_WITH_PORT_SECONDS)
}

#[async_trait]
impl WorkloadPortsAdapter for EnvironmentPortsAdapter {
    fn kind(&self) -> WorkloadKind {
        WorkloadKind::Deployment
    }

    fn noun(&self) -> &'static str {
        NOUN
    }

    async fn load(&self, id: i64) -> Result<PortsWorkload, PublicPortError> {
        let environment = live_environment(self.db.as_ref(), id, false).await?;
        let project = project_of(self.db.as_ref(), &environment).await?;
        let running = running_containers(self.db.as_ref(), &environment).await?;
        let (server, moving) = self.server(&environment, &project, &running).await?;
        let mut blockers = blockers(&environment, &project);
        blockers.extend(moving);
        let compose = project.preset == Preset::DockerCompose;
        let services = if compose {
            running
                .iter()
                .filter_map(|container| container.service_name.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|name| WorkloadService {
                    name: Some(name),
                    suggested_ports: Vec::new(),
                })
                .collect()
        } else {
            vec![WorkloadService {
                name: None,
                suggested_ports: Vec::new(),
            }]
        };
        Ok(PortsWorkload {
            workload: workload(environment.id),
            project_id: project.id,
            environment_id: Some(environment.id),
            name: environment.name.clone(),
            server,
            blockers,
            unprotected_by: self.protections(&environment, &project).await?,
            stop_timeout_seconds: stop_timeout(&environment, &project),
            compose,
            services,
        })
    }

    async fn pin(
        &self,
        txn: &DatabaseTransaction,
        id: i64,
        node: Option<i32>,
    ) -> Result<(), PublicPortError> {
        // The order every writer of placement takes them in: the placement
        // lock, then the environment's row.
        temps_entities::deployment_config::lock_node_placements(txn)
            .await
            .map_err(PublicPortError::db("locking node placements"))?;
        let environment = live_environment(txn, id, true).await?;
        let project = project_of(txn, &environment).await?;
        if let Some(blocker) = blockers(&environment, &project).into_iter().next() {
            return Err(PublicPortError::Blocked {
                noun: NOUN,
                name: environment.name,
                code: blocker.code,
                reason: blocker.reason,
            });
        }
        let refuse = |reason: String| PublicPortError::InvalidClaim {
            noun: NOUN,
            id,
            reason,
        };
        // Read again: a deployment or a move may have said where the stack
        // lives since the claim looked, and both take the lock held here.
        if project.preset == Preset::DockerCompose {
            let placement = compose_placements::Entity::find_by_id(environment.id)
                .one(txn)
                .await
                .map_err(PublicPortError::db("reading where a Compose stack lives"))?;
            if let Some(blocker) = placement.as_ref().and_then(moving) {
                return Err(PublicPortError::Blocked {
                    noun: NOUN,
                    name: environment.name,
                    code: blocker.code,
                    reason: blocker.reason,
                });
            }
            if let Some(home) = placement.filter(|placement| placement.node_id != node) {
                return Err(refuse(format!(
                    "its stack runs on server {}, so its ports can only be there",
                    home.node_id.unwrap_or(temps_core::CONTROL_PLANE_NODE_ID)
                )));
            }
        }
        let node_id = node.unwrap_or(temps_core::CONTROL_PLANE_NODE_ID);
        let targets = target_nodes(&environment, &project);
        if targets
            .as_ref()
            .is_some_and(|targets| !targets.contains(&node_id))
        {
            return Err(refuse(format!(
                "its target nodes do not include server {node_id}"
            )));
        }
        if node.is_none() && !self.local_workloads {
            return Err(refuse(
                "the control plane runs no workloads here. Name a worker (`node_id`)".to_string(),
            ));
        }
        let selector = [
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        ]
        .into_iter()
        .flatten()
        .find_map(|config| config.configured_target_labels());
        if let Some(selector) = selector {
            let matches = match node {
                // The control plane has no labels, so no selector matches it.
                None => false,
                Some(node_id) => nodes::Entity::find_by_id(node_id)
                    .one(txn)
                    .await
                    .map_err(PublicPortError::db("reading a server's labels"))?
                    .is_some_and(|row| nodes::node_matches_labels(&row.labels, selector)),
            };
            if !matches {
                return Err(refuse(format!(
                    "its target labels do not match server {node_id}"
                )));
            }
        }
        if environment
            .deployment_config
            .as_ref()
            .and_then(|config| config.configured_target_nodes())
            == Some(&[node_id])
        {
            return Ok(());
        }
        let mut config = environment.deployment_config.clone().unwrap_or_default();
        config.target_nodes = Some(vec![node_id]);
        let mut row: environments::ActiveModel = environment.into();
        row.deployment_config = Set(Some(config));
        row.updated_at = Set(chrono::Utc::now());
        row.update(txn)
            .await
            .map_err(PublicPortError::db("pinning an environment to a server"))?;
        Ok(())
    }

    async fn is_deploying(
        &self,
        txn: &DatabaseTransaction,
        id: i64,
        deployment_id: i32,
    ) -> Result<bool, PublicPortError> {
        let environment = live_environment(txn, id, false).await?;
        if environment.current_deployment_id == Some(deployment_id) {
            return Ok(false);
        }
        let settled_by = chrono::Utc::now()
            - chrono::Duration::seconds(super::workflow_execution_service::ABANDONED_SETTLE_SECS);
        Ok(deployments::Entity::find_by_id(deployment_id)
            .filter(
                deployments::Column::State
                    .is_in(SUPERSEDABLE_STATES)
                    .or(deployments::Column::FinishedAt.gt(settled_by)),
            )
            .select_only()
            .column(deployments::Column::Id)
            .into_tuple::<i32>()
            .one(txn)
            .await
            .map_err(PublicPortError::db(
                "reading the deployment that opens a public port",
            ))?
            .is_some())
    }

    async fn republish(&self, id: i64) -> Result<Republish, PublicPortError> {
        let environment = live_environment(self.db.as_ref(), id, false).await?;
        // A stopped container of the current deployment counts: started
        // again it would publish the port again.
        let Some(deployment_id) = environment.current_deployment_id else {
            return Ok(Republish::NothingRunning);
        };
        let exists = deployment_containers::Entity::find()
            .select_only()
            .column(deployment_containers::Column::Id)
            .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .limit(1)
            .into_tuple::<i32>()
            .one(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading an environment's containers"))?;
        if exists.is_none() {
            return Ok(Republish::NothingRunning);
        }
        // It did not take the port up, or the removal would have been
        // refused, and it replaces the container that has it. Repeating the
        // running version now would cancel it. One that starts in between is
        // seen when the redeploy is created.
        let newer = supersede::newer_under_way(self.db.as_ref(), environment.id, deployment_id)
            .await
            .map_err(PublicPortError::db(
                "looking for a deployment that is under way",
            ))?;
        if newer.is_some() {
            return Ok(Republish::Started);
        }
        self.deployments
            .redeploy_environment(environment.project_id, environment.id, deployment_id)
            .await
            .map_err(|error| PublicPortError::NotRedeployed {
                noun: NOUN,
                id,
                reason: error.to_string(),
            })?;
        Ok(Republish::Started)
    }
}

#[cfg(test)]
mod tests;
