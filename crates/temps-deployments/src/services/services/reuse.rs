// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What rollback and promotion share: resolving the build artifact a
//! deployment reuses, its image provenance, health and resources, the static
//! reuse completion, and the failure paths.

use super::*;
use crate::jobs::pull_external_image::remote_pull_credentials;
use temps_config::deployment_config::DeploymentConfigExt;
use temps_entities::deployment_jobs;

fn resolve_reused_health(
    build_outputs: Option<&serde_json::Value>,
    environment: Option<&temps_entities::deployment_config::DeploymentConfig>,
    project: Option<&temps_entities::deployment_config::DeploymentConfig>,
) -> Result<Option<temps_core::repo_config::HealthCheckConfig>, DeploymentError> {
    let repo_health = build_outputs.and_then(|outputs| outputs.get("health"));
    let health = if let Some(value) = repo_health {
        Some(
            serde_json::from_value::<temps_core::repo_config::HealthCheckConfig>(value.clone())
                .map_err(|error| {
                    DeploymentError::InvalidInput(format!(
                        "Cannot reuse image health configuration: {error}"
                    ))
                })?,
        )
    } else {
        environment
            .and_then(|config| config.health.clone())
            .or_else(|| project.and_then(|config| config.health.clone()))
    };
    if let Some(health) = &health {
        health.validate().map_err(|reason| {
            DeploymentError::InvalidInput(format!(
                "Cannot reuse image health configuration: {reason}"
            ))
        })?;
    }
    Ok(health)
}

/// What decides the outcome of running `deployment` again: what it ran, and
/// where the project's code comes from and how it is built, which a rebuild
/// takes from the project as it is then. An approval only stands for these:
/// the gate holds it against them, and [`DeploymentService`] compares them
/// again on the rows it runs from.
pub(crate) fn rebuild_state(deployment: &deployments::Model, project: &projects::Model) -> String {
    temps_core::state_fingerprint(&(
        (
            &deployment.image_name,
            &deployment.branch_ref,
            &deployment.tag_ref,
            &deployment.commit_sha,
        ),
        (
            &project.source_type,
            project.git_provider_connection_id,
            &project.git_url,
            project.is_public_repo,
            &project.repo_owner,
            &project.repo_name,
            &project.main_branch,
        ),
        (
            &project.directory,
            project.pull_only_root_directory,
            &project.preset,
            &project.preset_config,
        ),
    ))
}

/// Whether running `deployment` again reuses static files. An uploaded static
/// bundle may use any static-capable preset (for example Vite): its retained
/// artifact determines how it is reused, rather than the project's framework
/// label.
pub(super) fn reuses_static_files(
    deployment: &deployments::Model,
    project: &projects::Model,
) -> bool {
    deployment.static_dir_location.is_some()
        || (deployment.image_name.is_none()
            && (project.source_type == temps_entities::source_type::SourceType::StaticFiles
                || project.preset == temps_entities::preset::Preset::Static))
}

/// Whether a rollback to `deployment` builds its recorded commit again from
/// the project's repository because the record names nothing to reuse.
///
/// Artifact availability is represented by durable deployment metadata. The
/// selected worker verifies or pulls a container image; the control plane may
/// intentionally have no Docker daemon at all.
pub(super) fn rollback_rebuilds(
    deployment: &deployments::Model,
    project: &projects::Model,
) -> bool {
    let named = |value: &Option<String>| value.as_ref().is_some_and(|value| !value.is_empty());
    let artifact_available = if reuses_static_files(deployment, project) {
        named(&deployment.static_dir_location)
    } else {
        named(&deployment.image_name)
            && deployment
                .image_name
                .as_ref()
                .is_some_and(|image| !image.starts_with(&format!("temps-{}:", project.slug)))
    };
    project.source_type == temps_entities::source_type::SourceType::Git
        && (named(&deployment.commit_sha) || named(&deployment.branch_ref))
        && !artifact_available
}

/// How many times the row of a failed promotion or rollback is read before
/// its `DeploymentFailed` is given up on.
const FAILED_REUSE_LOOKUP_ATTEMPTS: u32 = 3;

/// The retries of [`load_failed_reuse_deployment`]: short, because the
/// request that started the promotion or rollback waits for them.
fn failed_reuse_lookup_retry() -> temps_core::retry::RetryConfig {
    temps_core::retry::RetryConfig::new(FAILED_REUSE_LOOKUP_ATTEMPTS)
        .with_base_delay(std::time::Duration::from_millis(200))
        .with_max_delay(std::time::Duration::from_secs(2))
}

/// What a promotion or rollback knows of the deployment it failed without
/// reading it again: enough to announce the failure when every read of the
/// deployment fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FailedReuse {
    pub(super) deployment_id: i32,
    pub(super) project_id: i32,
    pub(super) environment_id: i32,
}

/// Read a failed promotion's or rollback's deployment and its environment
/// for the `DeploymentFailed` event, trying again when the read fails.
///
/// The failed state is committed before this read and is announced only
/// once: a later call for the same deployment finds it failed and publishes
/// nothing. One read that fails (a dropped connection, a pool with no free
/// connection) would otherwise leave the failure without its alarm,
/// webhooks and pull request comment for good.
pub(super) async fn load_failed_reuse_deployment(
    db: &sea_orm::DatabaseConnection,
    deployment_id: i32,
    retry: &temps_core::retry::RetryConfig,
) -> Result<Option<(deployments::Model, Option<environments::Model>)>, DbErr> {
    retry
        .retry(|| async {
            deployments::Entity::find_by_id(deployment_id)
                .find_also_related(environments::Entity)
                .one(db)
                .await
        })
        .await
}

/// Run a failed mark-complete job's cleanup and describe both outcomes.
///
/// Promotion and rollback drive their jobs by hand instead of through the
/// workflow executor, so they must also do what the executor does when a
/// job fails: call its `cleanup`. For `MarkDeploymentCompleteJob` that tears
/// down the containers the deploy step started, unless the deployment
/// already reached completed/deployed.
pub(super) async fn clean_up_failed_completion(
    job: &dyn WorkflowTask,
    context: &crate::workflow::WorkflowContext,
    error: &crate::workflow::WorkflowError,
    operation: &str,
) -> String {
    match job.cleanup(context).await {
        Ok(()) => format!("Mark complete failed: {error}"),
        Err(cleanup_error) => {
            error!(
                "{operation}: cleanup after failed mark-complete for deployment {} also failed: {}",
                context.deployment_id, cleanup_error
            );
            format!(
                "Mark complete failed: {error}; {operation} container cleanup also failed: {cleanup_error}"
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeploymentAssetOrigin {
    pub(super) deployment_id: i32,
    pub(super) environment_id: i32,
    pub(super) slug: String,
}

/// Resolve the immutable build artifact behind a deployment. Promotion and
/// rollback rows may already reference an earlier source, so propagating the
/// immediate row would lose assets after the second hop.
fn complete_deployment_asset_origin(
    deployment_id: i32,
    environment_id: i32,
    slug: &str,
    context: Option<&serde_json::Value>,
) -> Option<DeploymentAssetOrigin> {
    let source_deployment_id = context
        .and_then(|value| value.get("source_deployment_id"))
        .and_then(serde_json::Value::as_i64)
        .and_then(|value| i32::try_from(value).ok());
    let source_environment_id = context
        .and_then(|value| value.get("source_environment_id"))
        .and_then(serde_json::Value::as_i64)
        .and_then(|value| i32::try_from(value).ok());
    let source_slug = context
        .and_then(|value| value.get("source_deployment_slug"))
        .and_then(serde_json::Value::as_str);

    match (source_deployment_id, source_environment_id, source_slug) {
        (Some(deployment_id), Some(environment_id), Some(slug)) => Some(DeploymentAssetOrigin {
            deployment_id,
            environment_id,
            slug: slug.to_string(),
        }),
        (None, None, None) => Some(DeploymentAssetOrigin {
            deployment_id,
            environment_id,
            slug: slug.to_string(),
        }),
        _ => None,
    }
}

fn source_deployment_id(context: Option<&serde_json::Value>) -> Option<i32> {
    context
        .and_then(|value| value.get("source_deployment_id"))
        .and_then(serde_json::Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
}

/// Resolve both the current complete reuse metadata and the partial metadata
/// written by Temps before source slugs were persisted. Legacy rows are walked
/// back to the immutable build deployment so a second promotion/rollback does
/// not perpetuate an intermediate, asset-less deployment.
pub(super) async fn deployment_asset_origin(
    db: &temps_database::DbConnection,
    deployment: &deployments::Model,
) -> Result<DeploymentAssetOrigin, DeploymentError> {
    let root_deployment_id = deployment.id;
    let project_id = deployment.project_id;
    let mut current = deployment.clone();
    let mut visited = HashSet::from([current.id]);

    loop {
        if let Some(origin) = complete_deployment_asset_origin(
            current.id,
            current.environment_id,
            &current.slug,
            current.context_vars.as_ref(),
        ) {
            return Ok(origin);
        }

        let Some(source_id) = source_deployment_id(current.context_vars.as_ref()) else {
            return Ok(DeploymentAssetOrigin {
                deployment_id: current.id,
                environment_id: current.environment_id,
                slug: current.slug,
            });
        };

        if !visited.insert(source_id) {
            return Err(DeploymentError::AssetOriginCycle {
                project_id,
                deployment_id: root_deployment_id,
                source_deployment_id: source_id,
            });
        }

        current = deployments::Entity::find_by_id(source_id)
            .filter(deployments::Column::ProjectId.eq(project_id))
            .one(db)
            .await?
            .ok_or(DeploymentError::AssetOriginNotFound {
                project_id,
                deployment_id: root_deployment_id,
                source_deployment_id: source_id,
            })?;
    }
}

/// What a rollback or promotion knows about the image it reuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReuseImageProvenance {
    pub(super) source: crate::jobs::DeployImageSource,
    /// Whether an image that came from no registry was uploaded here rather
    /// than built.
    uploaded: bool,
    pub(super) expected_identity: Option<crate::jobs::ExpectedImageIdentity>,
    /// The workers holding the reused image, when the origin built it on
    /// workers and the control plane cannot serve it itself.
    worker_build: Option<crate::jobs::ReusedWorkerBuild>,
}

impl ReuseImageProvenance {
    pub(super) fn apply(&self, job: crate::jobs::DeployImageJob) -> crate::jobs::DeployImageJob {
        let job = job.with_image_source(self.source);
        let job = match &self.worker_build {
            Some(worker_build) => job.with_reused_worker_build(worker_build.clone()),
            None => job,
        };
        match &self.expected_identity {
            Some(expected) => job.with_expected_image_identity(expected.clone()),
            None => job,
        }
    }

    /// Whether this control plane's own image store is the only place the
    /// image can come from: it was built or uploaded here rather than pulled
    /// from a registry, and no worker that built it is recorded to fetch it
    /// from. Only then does the control plane's answer to "is the image
    /// still here?" decide whether the image still exists.
    pub(super) fn served_only_by_control_plane(&self) -> bool {
        self.source == crate::jobs::DeployImageSource::ControlPlaneLocal
            && self.worker_build.is_none()
    }

    pub(super) fn expected_identity_label(&self) -> String {
        self.expected_identity
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "none recorded".to_string())
    }
}

impl DeploymentService {
    /// Resolve CPU/memory limits + requests for a deploy from the environment
    /// config first, then the project config, leaving each field unset when
    /// neither configures it (→ no Docker limit = uncapped). Mirrors the
    /// resolution in `WorkflowExecutionService` so every deploy path (initial,
    /// rollback, promote) treats resource limits as opt-in identically.
    ///
    /// CPU is stored as microcores in the DB (1_000_000 = 1 core), memory as MB;
    /// emitted with the `u`/`Mi` suffixes the deployer's parsers understand.
    pub(super) fn resolve_resource_usage(
        env_cfg: Option<&temps_entities::deployment_config::DeploymentConfig>,
        proj_cfg: Option<&temps_entities::deployment_config::DeploymentConfig>,
    ) -> crate::jobs::ResourceUsage {
        let resolve = |getter: fn(
            &temps_entities::deployment_config::DeploymentConfig,
        ) -> Option<i32>|
         -> Option<i32> {
            env_cfg
                .and_then(getter)
                .or_else(|| proj_cfg.and_then(getter))
        };
        crate::jobs::ResourceUsage {
            cpu_limit: resolve(|c| c.cpu_limit).map(|u| format!("{}u", u)),
            memory_limit: resolve(|c| c.memory_limit).map(|mb| format!("{}Mi", mb)),
            cpu_request: resolve(|c| c.cpu_request).map(|u| format!("{}u", u)),
            memory_request: resolve(|c| c.memory_request).map(|mb| format!("{}Mi", mb)),
        }
    }

    /// Where the image reused by a rollback or promotion lives (and so how a
    /// remote worker obtains it), and which image the reuse is bound to.
    ///
    /// Classified from the deployment that originally produced the image
    /// (`origin_deployment_id`, from [`deployment_asset_origin`]): the
    /// rollback/promotion rows in between record no image metadata of their
    /// own. An uploaded or control-plane-built image must be streamed to the
    /// worker; only a registry image can be pulled there.
    ///
    /// For a registry image, the expected identity is the digest `target`
    /// resolved and ran, which is also what the reuse starts. For a deployment
    /// that recorded none it is the digest on the origin's registered external
    /// image, when there is one; the tag can have moved between that
    /// registration and the deployment. Without either the deploy job never substitutes the control plane's copy of the tag
    /// for a failed worker pull.
    pub(super) async fn reuse_image_provenance(
        &self,
        project: &projects::Model,
        target: &deployments::Model,
        origin_deployment_id: i32,
        image_name: &str,
    ) -> Result<ReuseImageProvenance, DeploymentError> {
        // `deployment_asset_origin` usually resolves the origin id from the
        // row's recorded context vars without loading the origin row, so its
        // metadata has to be fetched here.
        let origin = if origin_deployment_id == target.id {
            None
        } else {
            let origin = deployments::Entity::find_by_id(origin_deployment_id)
                .filter(deployments::Column::ProjectId.eq(project.id))
                .one(self.db.as_ref())
                .await?;
            if origin.is_none() {
                warn!(
                    project_id = project.id,
                    deployment_id = target.id,
                    origin_deployment_id,
                    image = %image_name,
                    "Origin deployment of reused image not found in this project; \
                     classifying the image source from the reused deployment's own metadata"
                );
            }
            origin
        };
        let metadata = origin.as_ref().unwrap_or(target).metadata.as_ref();
        let source = crate::jobs::DeployImageSource::for_existing_deployment(
            project.source_type,
            metadata,
            image_name,
        );

        let resolved = target
            .resolved_image
            .as_deref()
            .and_then(crate::jobs::ExpectedImageIdentity::repo_digest);
        let expected_identity = match (
            source,
            metadata.and_then(|metadata| metadata.external_image_id),
        ) {
            (crate::jobs::DeployImageSource::Registry, _) if resolved.is_some() => resolved,
            (crate::jobs::DeployImageSource::Registry, Some(external_image_id)) => {
                temps_entities::external_images::Entity::find_by_id(external_image_id)
                    .filter(temps_entities::external_images::Column::ProjectId.eq(project.id))
                    .one(self.db.as_ref())
                    .await?
                    .and_then(|external_image| external_image.digest)
                    .and_then(|digest| crate::jobs::ExpectedImageIdentity::repo_digest(&digest))
            }
            _ => None,
        };

        let worker_build = self
            .reused_worker_build(project.id, origin_deployment_id, image_name)
            .await?;

        Ok(ReuseImageProvenance {
            source,
            uploaded: crate::jobs::image_source::is_reserved_local_image_ref(image_name)
                || metadata.is_some_and(|metadata| metadata.image_uploaded_locally),
            expected_identity,
            worker_build,
        })
    }

    /// Whether anything decides where workloads may come from. Without it
    /// nothing has to be read to ask.
    pub(crate) fn asks_about_sources(&self) -> bool {
        self.workload_sources.has_gate()
    }

    /// May `deployment` be run again in `environment_id`, as a rollback or as
    /// a promotion into it? Both ask again where they create the new
    /// deployment; this is for asking before a second person is.
    pub(crate) async fn check_reuse(
        &self,
        project: &projects::Model,
        deployment: &deployments::Model,
        environment_id: i32,
        rollback: bool,
    ) -> Result<(), DeploymentError> {
        if !self.asks_about_sources() {
            return Ok(());
        }
        if rollback && rollback_rebuilds(deployment, project) {
            return self
                .check_sources(
                    project.id,
                    environment_id,
                    &temps_git::sources_of_git_deployment(project),
                )
                .await;
        }
        let Some(image) = deployment
            .image_name
            .as_deref()
            .filter(|_| !reuses_static_files(deployment, project))
        else {
            return Ok(());
        };
        let origin = deployment_asset_origin(self.db.as_ref(), deployment).await?;
        let provenance = self
            .reuse_image_provenance(project, deployment, origin.deployment_id, image)
            .await?;
        self.check_reused_image(environment_id, deployment, &provenance, image)
            .await
    }

    /// Whether the image `deployment` ran may be used again in
    /// `environment_id`, by the rules as they are now. Asked before a rollback
    /// or promotion creates anything.
    pub(super) async fn check_reused_image(
        &self,
        environment_id: i32,
        deployment: &deployments::Model,
        provenance: &ReuseImageProvenance,
        image_name: &str,
    ) -> Result<(), DeploymentError> {
        if provenance.source == crate::jobs::DeployImageSource::Registry {
            let reference = deployment.resolved_image.as_deref().unwrap_or(image_name);
            self.check_requested_image(deployment.project_id, environment_id, reference)
                .await?;
            let scope = temps_core::WorkloadSourceScope {
                project_id: Some(deployment.project_id),
                environment_id: Some(environment_id),
            };
            return Ok(crate::services::deployment_sources::check_who_chose(
                &self.workload_sources,
                self.db.as_ref(),
                scope,
                deployment,
                reference,
            )
            .await?);
        }
        let source = if provenance.uploaded {
            temps_core::WorkloadSource::ImageUpload
        } else {
            temps_core::WorkloadSource::SourceBuild
        };
        self.check_sources(deployment.project_id, environment_id, &[source])
            .await
    }

    /// What the origin deployment's build recorded about the workers holding
    /// `image_name`, for a rollback/promotion that must reach those workers.
    ///
    /// Used for a mixed-architecture worker build always -- the control
    /// plane never holds its other architectures -- for any worker build
    /// when this control plane runs no workloads, since it then has no copy
    /// of the image to stream from, and for a build whose node reported the
    /// image's configuration, which was therefore not copied back. A
    /// full-profile control plane keeps streaming a single-architecture
    /// image from its own copy when the build reported none, as before.
    pub(super) async fn reused_worker_build(
        &self,
        project_id: i32,
        origin_deployment_id: i32,
        image_name: &str,
    ) -> Result<Option<crate::jobs::ReusedWorkerBuild>, DeploymentError> {
        use temps_entities::deployment_jobs;
        // Only a build of this project's own deployment says where its image lives.
        let origin_in_project = deployments::Entity::find_by_id(origin_deployment_id)
            .filter(deployments::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .is_some();
        if !origin_in_project {
            return Ok(None);
        }
        let build_outputs = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(origin_deployment_id))
            .filter(deployment_jobs::Column::JobType.eq("BuildImageJob"))
            .filter(deployment_jobs::Column::Outputs.is_not_null())
            .order_by_desc(deployment_jobs::Column::Id)
            .one(self.db.as_ref())
            .await?
            .and_then(|job| job.outputs);
        let Some(worker_build) = build_outputs.and_then(|outputs| {
            crate::jobs::ReusedWorkerBuild::from_build_outputs(&outputs, image_name)
        }) else {
            return Ok(None);
        };
        let control_plane_has_no_copy = self
            .node_scheduler
            .get()
            .is_some_and(|scheduler| !scheduler.local_workloads_enabled());
        // A build whose node reported the image's configuration was not
        // copied back to the control plane, so its worker is the source.
        let control_plane_was_not_given_a_copy = worker_build.image_config.is_some();
        Ok((worker_build.is_per_architecture()
            || control_plane_has_no_copy
            || control_plane_was_not_given_a_copy)
            .then_some(worker_build))
    }

    /// Repository health travels with the reused image. Target environment settings
    /// retain their usual precedence over project defaults when no repo probe exists.
    pub(super) async fn reused_image_health(
        &self,
        origin_deployment_id: i32,
        environment: &environments::Model,
        project: &projects::Model,
    ) -> Result<Option<temps_core::repo_config::HealthCheckConfig>, DeploymentError> {
        use temps_entities::deployment_jobs;
        let outputs = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.eq(origin_deployment_id))
            .filter(deployment_jobs::Column::JobType.eq("BuildImageJob"))
            .filter(deployment_jobs::Column::Outputs.is_not_null())
            .order_by_desc(deployment_jobs::Column::Id)
            .one(self.db.as_ref())
            .await?
            .and_then(|job| job.outputs);
        resolve_reused_health(
            outputs.as_ref(),
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        )
    }

    pub(super) async fn configure_reuse_deploy_builder(
        &self,
        mut builder: crate::jobs::DeployImageJobBuilder,
        project: &projects::Model,
        environment: &environments::Model,
        image_name: &str,
        variables: &crate::services::credential_delivery::RuntimeVariables,
    ) -> Result<crate::jobs::DeployImageJobBuilder, DeploymentError> {
        if let Some(scheduler) = self.node_scheduler.get() {
            builder = builder.node_scheduler(scheduler.clone());
        }
        // The destination environment's own recording opt-in, as a normal
        // deployment reads it: a promoted or rolled-back image's replicas
        // are recorded exactly when a fresh deployment's would be.
        builder = builder
            .recorded_egress(crate::services::egress_recording::RecordedEgress::plan(
                environment,
                self.egress_recorder.get().map(Arc::as_ref),
            ))
            .egress_recorder(self.egress_recorder.get().cloned())
            .public_ports(self.public_ports.get().cloned())
            .image_admission(self.image_admission.get().cloned());
        // And its credential delivery: a promoted or rolled-back image's
        // replicas receive credentials the way a fresh deployment's would.
        // Under `file` that takes the declared secrets too: a variable that
        // contains one moves into a file only when the delivery rule is
        // given what to search for, and they are files beside it. Under
        // `env` a reused image's replicas get none, as before.
        builder = builder
            .credential_delivery(environment.credential_delivery)
            .secret_variables(variables.secret_names.clone());
        let declared = self
            .file_delivery_secrets(
                project,
                environment,
                &format!("the replicas of reused image {image_name}"),
            )
            .await?;
        if !declared.is_empty() {
            builder = builder.secrets(declared);
        }
        builder = builder
            .encryption_service(self.encryption_service.clone())
            .config_service(self.config_service.clone())
            .image_builder(self.image_builder.clone());

        let environment_config = environment.deployment_config.as_ref();
        let project_config = project.deployment_config.as_ref();
        builder = builder.health_check_timeout_secs(
            temps_config::deployment_config::resolve_health_check_timeout_seconds(
                environment_config
                    .and_then(|config| config.health_check_timeout_seconds)
                    .or_else(|| {
                        project_config.and_then(|config| config.health_check_timeout_seconds)
                    }),
            ),
        );
        if let Some(target_nodes) = environment_config
            .and_then(|config| config.configured_target_nodes().map(<[i32]>::to_vec))
            .or_else(|| {
                project_config
                    .and_then(|config| config.configured_target_nodes().map(<[i32]>::to_vec))
            })
        {
            builder = builder.target_nodes(target_nodes);
        }
        if let Some(target_labels) = environment_config
            .and_then(|config| config.configured_target_labels().cloned())
            .or_else(|| {
                project_config.and_then(|config| config.configured_target_labels().cloned())
            })
        {
            builder = builder.target_labels(target_labels);
        }
        builder = builder.anti_affinity(
            environment_config
                .map(|config| config.anti_affinity)
                .or_else(|| project_config.map(|config| config.anti_affinity))
                .unwrap_or(true),
        );

        if let Some(planner) = self.workflow_planner.get() {
            let remote_plan = planner
                .build_remote_environment_variables(project, &variables.values)
                .await;
            // A replica on the control plane reaches a linked service on a
            // worker by its internal DNS name, not its container name.
            if let Some(control_plane) = remote_plan.control_plane_variables {
                builder = builder.environment_variables(control_plane);
            }
            builder = builder
                .remote_environment_variables(remote_plan.variables)
                .cross_node_service_blockers(remote_plan.blockers)
                .cluster_dns_hosts(remote_plan.cluster_dns_hosts);
        }

        if let Ok(settings) = self.config_service.get_settings().await {
            builder = builder.container_log_config(temps_deployer::ContainerLogConfig::new(
                settings.container_logs.max_size.clone(),
                settings.container_logs.max_file,
            ));
        }
        if let Some(credentials) = self
            .registry_logins
            .credentials(project.id, image_name)
            .await
        {
            builder = builder.registry_credentials(remote_pull_credentials(credentials));
        }

        Ok(builder)
    }

    /// What a promotion or rollback does when its completion job fails:
    /// publish the failure when the job itself marked the deployment failed,
    /// then run the job's cleanup ([`clean_up_failed_completion`]), whose
    /// message it returns.
    ///
    /// A route confirmation or worker propagation that does not complete
    /// marks the deployment failed in the transaction that restores the
    /// previous route, before the job's error gets here. The caller's
    /// [`Self::fail_reuse_deployment`] then finds nothing left to mark and
    /// publishes nothing, so this is where that failure is announced: once,
    /// and only when this job made the transition. A deployment cancelled or
    /// superseded while the job waited keeps its state and publishes no
    /// failure.
    pub(super) async fn end_failed_completion(
        &self,
        job: &crate::jobs::MarkDeploymentCompleteJob,
        context: &crate::workflow::WorkflowContext,
        error: &crate::workflow::WorkflowError,
        operation: &str,
    ) -> String {
        if job.marked_deployment_failed() {
            let failed = FailedReuse {
                deployment_id: context.deployment_id,
                project_id: context.project_id,
                environment_id: context.environment_id,
            };
            self.publish_reuse_failure(failed, &error.to_string()).await;
        }
        clean_up_failed_completion(job, context, error, operation).await
    }

    /// Publish `DeploymentFailed` for a promotion or rollback that failed,
    /// as the build pipeline does for its deployments, so the failure
    /// reaches the alarm listener, webhooks and pull request comments. Call
    /// it once, where the deployment is marked failed. The event carries
    /// the classified cause, not the reason: that can hold container output
    /// or a probed URL with a credential, and webhooks and plugins forward
    /// the event as it is. The cause is the one stored on the deployment,
    /// which the console shows; `reason` stands in for a row without one.
    /// The deployment is already failed when this runs and nothing announces
    /// it again, so a lookup that fails is retried
    /// ([`load_failed_reuse_deployment`]). When it keeps failing the failure
    /// is announced all the same, with what `failed` holds: no environment
    /// name, and the classified cause of `reason`. The listeners read the
    /// deployment themselves and leave one that is not failed alone; an
    /// event nobody sent is one they cannot make up for. A queue failure is
    /// logged: the deployment still shows as failed.
    pub(super) async fn publish_reuse_failure(&self, failed: FailedReuse, reason: &str) {
        let deployment_id = failed.deployment_id;
        let found = load_failed_reuse_deployment(
            self.db.as_ref(),
            deployment_id,
            &failed_reuse_lookup_retry(),
        )
        .await;
        let event = match found {
            Ok(Some((deployment, environment))) => temps_core::DeploymentFailedJob {
                deployment_id,
                project_id: deployment.project_id,
                environment_id: deployment.environment_id,
                environment_name: environment
                    .map(|environment| environment.name)
                    .unwrap_or_default(),
                error_message: crate::services::failure_classifier::describe_failure(
                    Some(
                        deployment
                            .cancelled_reason
                            .as_deref()
                            .filter(|stored| !stored.trim().is_empty())
                            .unwrap_or(reason),
                    ),
                    Some(deployment.project_id),
                )
                .map(|failure| failure.title),
            },
            Ok(None) => {
                warn!(
                    deployment_id,
                    "Failed promotion or rollback deployment disappeared; DeploymentFailed not published"
                );
                return;
            }
            Err(error) => {
                error!(
                    deployment_id,
                    error = %error,
                    attempts = FAILED_REUSE_LOOKUP_ATTEMPTS,
                    "Could not load the failed promotion or rollback deployment; DeploymentFailed published without its environment's name"
                );
                temps_core::DeploymentFailedJob {
                    deployment_id,
                    project_id: failed.project_id,
                    environment_id: failed.environment_id,
                    environment_name: String::new(),
                    error_message: crate::services::failure_classifier::describe_failure(
                        Some(reason),
                        Some(failed.project_id),
                    )
                    .map(|failure| failure.title),
                }
            }
        };
        let event = temps_core::Job::DeploymentFailed(event);
        if let Err(error) = self.queue_service.send(event).await {
            warn!(
                deployment_id,
                error = %error,
                "Failed to publish DeploymentFailed for a failed promotion or rollback"
            );
        }
    }

    /// Mark an unfinished promotion or rollback failed with `reason` and
    /// publish its `DeploymentFailed`. Returns whether it did: a deployment
    /// that already ended keeps its state and publishes nothing. One the
    /// user cancelled is not a failure, whether the deploy step stopped for
    /// the cancellation or failed before it noticed.
    pub(super) async fn record_reuse_failure(
        &self,
        deployment_id: i32,
        reason: &str,
    ) -> Result<bool, DbErr> {
        let now = chrono::Utc::now();
        let written = deployments::Entity::update_many()
            .col_expr(
                deployments::Column::State,
                sea_orm::sea_query::Expr::value("failed"),
            )
            .col_expr(
                deployments::Column::FinishedAt,
                sea_orm::sea_query::Expr::value(Some(now)),
            )
            .col_expr(
                deployments::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(now),
            )
            .col_expr(
                deployments::Column::CancelledReason,
                sea_orm::sea_query::Expr::value(Some(reason.to_string())),
            )
            .filter(deployments::Column::Id.eq(deployment_id))
            .filter(deployments::Column::State.is_in(["pending", "running", "creating"]))
            .exec_with_returning(self.db.as_ref())
            .await?;
        // The row this write returns is what the announcement falls back on
        // when the deployment cannot be read afterwards.
        let Some(recorded) = written.into_iter().next() else {
            return Ok(false);
        };
        let failed = FailedReuse {
            deployment_id,
            project_id: recorded.project_id,
            environment_id: recorded.environment_id,
        };
        self.publish_reuse_failure(failed, reason).await;
        Ok(true)
    }

    /// [`Self::fail_reuse_deployment`] for an error of the reuse itself. An
    /// image that is not allowed stays that error, so the caller learns that
    /// trying again does not help. Unless the deployment did not end as failed,
    /// because it was cancelled meanwhile or the failure could not be recorded:
    /// then that is what has to be known.
    pub(super) async fn end_failed_reuse(
        &self,
        deployment_id: i32,
        operation: &str,
        error: DeploymentError,
    ) -> DeploymentError {
        let ended = self
            .fail_reuse_deployment(deployment_id, operation, &error)
            .await;
        if !matches!(error, DeploymentError::ImageRefused { .. }) {
            return ended;
        }
        match deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(deployment)) if deployment.state == "failed" => error,
            _ => ended,
        }
    }

    /// End a rollback or promotion that cannot go on: the deployment becomes
    /// `failed` unless it already ended another way, and the job rows it
    /// leaves unfinished are closed, because nothing else runs or closes them.
    pub(super) async fn fail_reuse_deployment(
        &self,
        deployment_id: i32,
        operation: &str,
        error: impl std::fmt::Display,
    ) -> DeploymentError {
        let reason = format!("{operation} for deployment {deployment_id}: {error}");
        let recorded = self.record_reuse_failure(deployment_id, &reason).await;

        if let Err(error) = crate::services::job_tracker::close_unfinished_jobs_of_ended_deployment(
            self.db.as_ref(),
            deployment_id,
            &reason,
        )
        .await
        {
            error!(
                deployment_id,
                %error,
                "Failed to close the unfinished jobs of a rollback or promotion that ended"
            );
        }

        match recorded {
            Ok(true) => DeploymentError::Other(reason),
            Ok(false) => match deployments::Entity::find_by_id(deployment_id)
                .one(self.db.as_ref())
                .await
            {
                Ok(Some(deployment))
                    if matches!(
                        deployment.state.as_str(),
                        "cancelled" | "stopped" | "completed" | "deployed" | "failed"
                    ) =>
                {
                    // Whoever recorded the terminal state published it: a
                    // failed deploy step does, a completion job that
                    // rejected the deployment does through
                    // `end_failed_completion`, and so does an earlier call
                    // of this function for the same promotion or rollback.
                    DeploymentError::Other(format!(
                        "{reason}; terminal state '{}' was preserved{}",
                        deployment.state,
                        deployment
                            .cancelled_reason
                            .as_deref()
                            .map(|existing| format!(": {existing}"))
                            .unwrap_or_default()
                    ))
                }
                Ok(Some(deployment)) => DeploymentError::DatabaseError {
                    reason: format!(
                        "{reason}; additionally failed to persist terminal state from unexpected state '{}'",
                        deployment.state
                    ),
                },
                Ok(None) => DeploymentError::DatabaseError {
                    reason: format!(
                        "{reason}; additionally failed to persist terminal state because the deployment disappeared"
                    ),
                },
                Err(read_error) => DeploymentError::DatabaseError {
                    reason: format!(
                        "{reason}; additionally failed to verify terminal state: {read_error}"
                    ),
                },
            },
            Err(update_error) => DeploymentError::DatabaseError {
                reason: format!(
                    "{reason}; additionally failed to persist terminal state: {update_error}"
                ),
            },
        }
    }

    /// Record on a rollback's or promotion's deploy job the variables its
    /// containers are about to be started with, sealed as the planner seals a
    /// normal deployment's. The cron scheduler reads the `CRON_SECRET` to send
    /// from there.
    ///
    /// Call it before anything is started: an app whose variables were not
    /// recorded compares its crons with a secret the scheduler cannot know, so
    /// a failure here fails the rollback or promotion while the environment's
    /// current deployment keeps running.
    pub(super) async fn record_reuse_variables(
        &self,
        deploy_job: deployment_jobs::Model,
        variables: &HashMap<String, String>,
    ) -> Result<deployment_jobs::Model, DeploymentError> {
        let deployment_id = deploy_job.deployment_id;
        let mut config = serde_json::Map::new();
        crate::services::sensitive_envelope::write_sealed(
            &mut config,
            self.encryption_service.as_ref(),
            "environment_variables",
            variables,
        )
        .map_err(|error| {
            DeploymentError::Other(format!(
                "Failed to seal the variables deployment {deployment_id} starts with: {error}"
            ))
        })?;
        let mut active_job: deployment_jobs::ActiveModel = deploy_job.into();
        active_job.job_config = Set(Some(serde_json::Value::Object(config)));
        active_job
            .update(self.db.as_ref())
            .await
            .map_err(|error| DeploymentError::DatabaseError {
                reason: format!(
                    "Failed to record the variables deployment {deployment_id} starts with: {error}"
                ),
            })
    }

    pub(super) async fn complete_static_reuse(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        deployment: &deployments::Model,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), DeploymentError> {
        let log_id = format!(
            "{}/{}/{}/{:02}/{:02}/{:02}/{:02}/deployment-{}-job-mark_deployment_complete.log",
            project.slug,
            environment.slug,
            now.format("%Y"),
            now.format("%m"),
            now.format("%d"),
            now.format("%H"),
            now.format("%M"),
            deployment.id
        );
        self.log_service
            .create_log_path(&log_id)
            .await
            .map_err(|error| {
                DeploymentError::Other(format!(
                    "Failed to create static completion log path: {error}"
                ))
            })?;

        let job = crate::jobs::MarkDeploymentCompleteJobBuilder::new()
            .environment_addresses(self.environment_addresses.get().cloned())
            .job_id("mark_deployment_complete".to_string())
            .deployment_id(deployment.id)
            .db(self.db.clone())
            .log_id(log_id)
            .log_service(self.log_service.clone())
            .container_deployer(self.deployer.clone())
            .queue(self.queue_service.clone())
            .config_service(self.config_service.clone())
            .encryption_service(self.encryption_service.clone())
            .workload_plane(self.workload_plane.get().cloned())
            .build()
            .map_err(|error| {
                DeploymentError::Other(format!("Failed to create static completion job: {error}"))
            })?;
        let context = crate::workflow::WorkflowContext::new(
            format!("static-reuse-{}", deployment.id),
            deployment.id,
            project.id,
            environment.id,
            Arc::new(crate::test_utils::MockLogWriter::new(0)),
        );
        match job.execute(context).await {
            Ok(_) => Ok(()),
            Err(error) => {
                // A job that rejected the deployment already marked it
                // failed and restored the previous route. The
                // reconciliation below then finds another deployment
                // selected, and the caller's `fail_reuse_deployment`
                // nothing left to mark, so the failure is published here,
                // as `end_failed_completion` does for a reused image.
                if job.marked_deployment_failed() {
                    let failed = FailedReuse {
                        deployment_id: deployment.id,
                        project_id: project.id,
                        environment_id: environment.id,
                    };
                    self.publish_reuse_failure(failed, &error.to_string()).await;
                }
                self.reconcile_static_completion_error(
                    environment.id,
                    deployment.id,
                    environment.current_deployment_id,
                    error,
                )
                .await
            }
        }
    }

    pub(super) async fn reconcile_static_completion_error(
        &self,
        environment_id: i32,
        deployment_id: i32,
        previous_deployment_id: Option<i32>,
        error: impl std::fmt::Display,
    ) -> Result<(), DeploymentError> {
        let reason = format!("Failed to complete static reuse: {error}");
        let mut route_receiver = self.queue_service.subscribe();
        let transaction = self.db.begin().await?;
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await?
            .ok_or_else(|| {
                DeploymentError::NotFound(format!(
                    "Environment {environment_id} not found while reconciling static deployment {deployment_id}"
                ))
            })?;
        let deployment = deployments::Entity::find_by_id(deployment_id)
            .lock(sea_orm::sea_query::LockType::Update)
            .one(&transaction)
            .await?
            .ok_or_else(|| {
                DeploymentError::NotFound(format!(
                    "Deployment {deployment_id} not found while reconciling static completion for environment {environment_id}"
                ))
            })?;

        if environment.current_deployment_id != Some(deployment_id) {
            transaction.commit().await?;
            return Err(DeploymentError::Other(reason));
        }
        if deployment.state == "completed" {
            let completed_environment = environment.clone();
            let completed_deployment = deployment.clone();
            let mut active_environment: environments::ActiveModel = environment.into();
            active_environment.sleeping = Set(false);
            active_environment.updated_at = Set(chrono::Utc::now());
            active_environment.update(&transaction).await?;
            transaction.commit().await?;

            self.queue_service
                .send(temps_core::Job::ForceRouteReload(
                    temps_core::ForceRouteReloadJob {
                        environment_id: Some(environment_id),
                        deployment_id: Some(deployment_id),
                        request_id: None,
                    },
                ))
                .await
                .map_err(|reload_error| DeploymentError::Other(format!(
                    "{reason}; completed deployment remained selected but its route reload request failed: {reload_error}"
                )))?;
            crate::jobs::MarkDeploymentCompleteJob::wait_for_route_ready(
                &mut route_receiver,
                self.db.as_ref(),
                environment_id,
                deployment_id,
                std::time::Duration::from_secs(60),
            )
            .await
            .map_err(|route_error| DeploymentError::Other(format!(
                "{reason}; completed deployment remained selected but route confirmation failed: {route_error}"
            )))?;
            let url = if !completed_environment.host.is_empty() {
                let scheme = self
                    .config_service
                    .get_url_scheme()
                    .await
                    .unwrap_or_else(|_| "https".to_string());
                Some(format!("{}://{}", scheme, completed_environment.host))
            } else if !completed_environment.subdomain.is_empty() {
                self.config_service
                    .get_deployment_url_by_slug(&completed_environment.subdomain)
                    .await
                    .ok()
            } else {
                None
            };
            if let Err(event_error) = self
                .queue_service
                .send(temps_core::Job::DeploymentSucceeded(
                    temps_core::DeploymentSucceededJob {
                        deployment_id,
                        project_id: completed_deployment.project_id,
                        environment_id,
                        environment_name: completed_environment.name,
                        commit_sha: completed_deployment.commit_sha,
                        url,
                        health_check_path: completed_deployment
                            .metadata
                            .and_then(|metadata| metadata.health_check_path),
                    },
                ))
                .await
            {
                warn!(
                    deployment_id,
                    environment_id,
                    error = %event_error,
                    "Failed to re-emit DeploymentSucceeded during static completion reconciliation"
                );
            }
            warn!(
                deployment_id,
                environment_id,
                error = %error,
                "Static deployment completed and remains selected; treating a post-completion side-effect failure as success"
            );
            return Ok(());
        }

        let previous_is_usable = match previous_deployment_id {
            Some(previous_id) => deployments::Entity::find_by_id(previous_id)
                .filter(deployments::Column::EnvironmentId.eq(environment_id))
                .filter(deployments::Column::State.is_in(["completed", "deployed", "stopped"]))
                .one(&transaction)
                .await?
                .is_some(),
            None => true,
        };
        if !previous_is_usable {
            transaction.commit().await?;
            return Err(DeploymentError::Other(format!(
                "{reason}; previous deployment is no longer usable, so the selected route was not changed"
            )));
        }

        let mut active_environment: environments::ActiveModel = environment.into();
        active_environment.current_deployment_id = Set(previous_deployment_id);
        active_environment.update(&transaction).await?;
        transaction.commit().await?;

        self.queue_service
            .send(temps_core::Job::ForceRouteReload(
                temps_core::ForceRouteReloadJob {
                    environment_id: Some(environment_id),
                    deployment_id: previous_deployment_id,
                    request_id: None,
                },
            ))
            .await
            .map_err(|reload_error| DeploymentError::Other(format!(
                "{reason}; restored the previous route in the database but failed to request a route reload: {reload_error}"
            )))?;

        if let Some(previous_id) = previous_deployment_id {
            crate::jobs::MarkDeploymentCompleteJob::wait_for_route_ready(
                &mut route_receiver,
                self.db.as_ref(),
                environment_id,
                previous_id,
                std::time::Duration::from_secs(60),
            )
            .await
            .map_err(|route_error| DeploymentError::Other(format!(
                "{reason}; restored deployment {previous_id} but route confirmation failed: {route_error}"
            )))?;
        }

        Err(DeploymentError::Other(reason))
    }
}

#[cfg(test)]
mod failed_completion_cleanup_tests {
    use super::*;
    use crate::workflow::JobResult;
    use crate::workflow::WorkflowContext;
    use crate::workflow::WorkflowError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NoopLogWriter;

    #[async_trait::async_trait]
    impl crate::workflow::LogWriter for NoopLogWriter {
        async fn write_log(&self, _message: String) -> Result<(), WorkflowError> {
            Ok(())
        }

        fn stage_id(&self) -> i32 {
            1
        }
    }

    /// A job whose cleanup counts its calls and optionally fails.
    #[derive(Debug)]
    struct CleanupProbe {
        cleanups: AtomicUsize,
        cleanup_error: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl WorkflowTask for CleanupProbe {
        fn job_id(&self) -> &str {
            "mark_deployment_complete"
        }

        fn name(&self) -> &str {
            "probe"
        }

        fn description(&self) -> &str {
            "records cleanup calls"
        }

        async fn execute(&self, _context: WorkflowContext) -> Result<JobResult, WorkflowError> {
            Err(WorkflowError::JobExecutionFailed("not used".to_string()))
        }

        async fn cleanup(&self, _context: &WorkflowContext) -> Result<(), WorkflowError> {
            self.cleanups.fetch_add(1, Ordering::SeqCst);
            match self.cleanup_error {
                Some(reason) => Err(WorkflowError::JobExecutionFailed(reason.to_string())),
                None => Ok(()),
            }
        }
    }

    fn context() -> WorkflowContext {
        WorkflowContext::new("run-1".to_string(), 31, 1, 2, Arc::new(NoopLogWriter))
    }

    #[tokio::test]
    async fn failed_completion_runs_the_jobs_cleanup() {
        let probe = CleanupProbe {
            cleanups: AtomicUsize::new(0),
            cleanup_error: None,
        };
        let error = WorkflowError::JobExecutionFailed("route never became ready".to_string());

        let message = clean_up_failed_completion(&probe, &context(), &error, "promotion").await;

        assert_eq!(probe.cleanups.load(Ordering::SeqCst), 1);
        assert!(message.contains("route never became ready"), "{message}");
        assert!(!message.contains("cleanup also failed"), "{message}");
    }

    #[tokio::test]
    async fn failed_cleanup_is_reported_alongside_the_original_error() {
        let probe = CleanupProbe {
            cleanups: AtomicUsize::new(0),
            cleanup_error: Some("worker node 4 unreachable"),
        };
        let error = WorkflowError::JobExecutionFailed("HTTP 503".to_string());

        let message = clean_up_failed_completion(&probe, &context(), &error, "rollback").await;

        assert_eq!(probe.cleanups.load(Ordering::SeqCst), 1);
        assert!(message.contains("HTTP 503"), "{message}");
        assert!(
            message.contains("rollback container cleanup also failed"),
            "{message}"
        );
        assert!(message.contains("worker node 4 unreachable"), "{message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_probe_reuse_preserves_repo_probe_and_target_setting_precedence() {
        use temps_core::repo_config::HealthCheckConfig;
        use temps_entities::deployment_config::DeploymentConfig;
        let exec = HealthCheckConfig {
            probe_type: Some("exec".into()),
            command: vec!["check-worker".into()],
            ..Default::default()
        };
        let project = DeploymentConfig {
            health: Some(exec.clone()),
            ..Default::default()
        };
        let environment = DeploymentConfig {
            health: Some(HealthCheckConfig {
                probe_type: Some("process".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            resolve_reused_health(None, None, Some(&project)).unwrap(),
            Some(exec.clone())
        );
        assert_eq!(
            resolve_reused_health(None, Some(&environment), Some(&project)).unwrap(),
            environment.health
        );
        assert_eq!(
            resolve_reused_health(
                Some(&serde_json::json!({"health":exec})),
                Some(&environment),
                Some(&project)
            )
            .unwrap(),
            Some(exec)
        );
        for health in [
            serde_json::json!({"type":"typo"}),
            serde_json::json!({"type":"exec","command":[]}),
            serde_json::json!("malformed"),
        ] {
            assert!(resolve_reused_health(
                Some(&serde_json::json!({"health":health})),
                None,
                Some(&project)
            )
            .is_err());
        }
    }

    #[test]
    fn complete_asset_origin_stays_canonical_across_reuse_hops() {
        let first_reuse_context = serde_json::json!({
            "source_deployment_id": 10,
            "source_environment_id": 20,
            "source_deployment_slug": "original-build",
        });

        let origin =
            complete_deployment_asset_origin(30, 40, "first-promotion", Some(&first_reuse_context))
                .expect("complete reuse metadata should resolve without a database lookup");
        assert_eq!(
            origin,
            DeploymentAssetOrigin {
                deployment_id: 10,
                environment_id: 20,
                slug: "original-build".to_string(),
            }
        );

        let second_reuse_context = serde_json::json!({
            "source_deployment_id": origin.deployment_id,
            "source_environment_id": origin.environment_id,
            "source_deployment_slug": origin.slug.clone(),
        });
        assert_eq!(
            complete_deployment_asset_origin(
                50,
                60,
                "second-promotion",
                Some(&second_reuse_context),
            ),
            Some(origin)
        );
    }
}
