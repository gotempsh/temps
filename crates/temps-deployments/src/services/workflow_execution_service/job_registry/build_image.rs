// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Build a [`BuildImageJob`] from its `deployment_jobs` row, which decides who
//! builds the image.

use super::super::{
    inlined_variables_allow_offload, resolve_placement_constraints, withheld_inlined_variables,
};
use super::{FromJobRecord, JobRecord, WorkflowExecutionError};
use crate::jobs::{BuildImageJob, BuildImageJobBuilder, OffloadFallback};
use async_trait::async_trait;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::sync::Arc;
use temps_config::deployment_config::DeploymentConfigExt;
use temps_deployer::ImageBuilder;
use temps_entities::{deployment_jobs, deployments};
use tracing::{debug, info, warn};

/// The ownership labels for the image the build of `deployment_id` (of
/// `project_id`) produces, or none when this install's image ownership ID
/// cannot be read or created.
async fn build_image_labels<C: sea_orm::ConnectionTrait>(
    db: &C,
    data_dir: &std::path::Path,
    project_id: i32,
    deployment_id: i32,
) -> std::collections::HashMap<String, String> {
    use temps_docker_housekeeping::services::image_ownership;
    match image_ownership::ensure_image_owner_id(db, data_dir).await {
        Ok(instance_id) => {
            image_ownership::image_ownership_labels(&instance_id, project_id, deployment_id)
        }
        Err(error) => {
            warn!(
                deployment_id,
                project_id,
                %error,
                "Could not read this install's image ownership ID; building the image without ownership labels"
            );
            std::collections::HashMap::new()
        }
    }
}

/// The registry a blank Registry URL stands for: the settings page tells the
/// operator to leave the URL empty for Docker Hub.
const BLANK_URL_REGISTRY: &str = "docker.io";

/// The credentials of the Docker registry configured in settings, for the
/// build's base-image pulls: none when it is disabled or incomplete. A blank
/// URL means Docker Hub. The daemon sends them only to that registry.
fn build_registry_credentials(
    registry: &temps_config::DockerRegistrySettings,
) -> temps_deployer::BuildRegistryCredentials {
    if !registry.enabled {
        return Default::default();
    }
    let (Some(username), Some(password)) = (registry.username.as_ref(), registry.password.as_ref())
    else {
        return Default::default();
    };
    // An empty login is no account, whatever the registry: sending it could
    // turn an anonymous pull that works into a failed login.
    if username.trim().is_empty() || password.is_empty() {
        return Default::default();
    }
    let registry_url = match registry.registry_url.as_deref() {
        Some(url) if !url.trim().is_empty() => url,
        _ => BLANK_URL_REGISTRY,
    };
    let credentials = temps_deployer::remote::RemotePullCredentials {
        username: Some(username.clone()),
        password: Some(password.clone()),
        identity_token: None,
        server_address: Some(registry_url.to_string()),
    };
    match temps_deployer::BuildRegistryCredentials::for_registry(registry_url, credentials) {
        Some(credentials) => {
            debug!(
                registries = ?credentials,
                "Builds pull base images from the configured Docker registry with its credentials"
            );
            credentials
        }
        None => {
            warn!(
                registry_host = %registry_host_for_log(registry_url),
                "The configured Docker registry URL names no usable host; builds pull base images anonymously"
            );
            Default::default()
        }
    }
}

/// The host a registry URL names, for a log line: the scheme, any
/// `user:password@` userinfo and the path are dropped, so a URL that embeds
/// credentials never puts them in the logs.
fn registry_host_for_log(registry_url: &str) -> &str {
    let trimmed = registry_url.trim();
    let without_scheme = temps_deployer::strip_url_scheme(trimmed);
    // Everything up to the last `@` is userinfo, even when the password
    // itself holds an `@` or a `/`.
    let without_userinfo = without_scheme
        .rsplit_once('@')
        .map_or(without_scheme, |(_, host)| host);
    without_userinfo
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
}

#[async_trait]
impl FromJobRecord for BuildImageJob {
    const JOB_TYPES: &'static [&'static str] = &["BuildImageJob"];

    /// Reads `dockerfile_path` (default `Dockerfile`), `build_context` and the
    /// sealed `build_args` from the config, takes the download job from the first
    /// dependency (default `download_repo`), names the image after the deployment
    /// as it is now, and chooses who builds it from the build location.
    async fn from_record(record: &JobRecord<'_>) -> Result<Self, WorkflowExecutionError> {
        let JobRecord {
            service,
            project,
            db_job,
            ..
        } = *record;

        let config = record.config()?;

        let dockerfile_path = config
            .get("dockerfile_path")
            .and_then(|v| v.as_str())
            .unwrap_or("Dockerfile");

        // Get dependencies to find the download job
        let download_job_id = record.first_dependency_or("download_repo");

        // Fetch deployment to get its URL for naming
        let deployment = record.reload_deployment().await?;

        let image_tag = format!("{}:latest", deployment.slug);

        // Route implicit Docker Hub base images through the
        // operator's configured registry mirror/prefix, if any, and pull
        // `FROM` images from the configured Docker registry with its
        // credentials. Falls back to unconfigured (no rewriting, anonymous
        // pulls) rather than failing the build if settings can't be read.
        let settings = service.config_service.get_settings().await.ok();
        let registry_credentials = settings
            .as_ref()
            .map(|settings| build_registry_credentials(&settings.docker_registry))
            .unwrap_or_default();
        let registry_mirror_prefix = settings.and_then(|settings| settings.registry_mirror_prefix);

        // Same source of truth as placement: a control-plane profile
        // must select a remote builder before constructing the job.
        let local_workloads_enabled = service
            .node_scheduler
            .get()
            .map(|scheduler| scheduler.local_workloads_enabled())
            .unwrap_or(true);

        let mut builder = BuildImageJobBuilder::new()
            .job_id(db_job.job_id.clone())
            .download_job_id(download_job_id)
            .image_tag(image_tag)
            .dockerfile_path(dockerfile_path.to_string())
            .log_id(db_job.log_id.clone())
            .log_service(service.log_service.clone())
            .registry_mirror_prefix(registry_mirror_prefix)
            .registry_credentials(registry_credentials)
            .local_workloads_enabled(local_workloads_enabled);

        builder = builder
            .preset(project.preset)
            .preset_config(project.preset_config.clone());

        // Record on the image which install, project and deployment built
        // it, so housekeeping can still recognise it once the project and
        // its rows are deleted. Without the install ID the image is built
        // unlabelled: retention then only finds it through the deployment
        // rows, as before, and the orphan sweep never touches it.
        builder = builder.image_labels(
            build_image_labels(
                service.db.as_ref(),
                &service.config_service.data_dir(),
                deployment.project_id,
                deployment.id,
            )
            .await,
        );

        // Unseal build args from job_config. The planner derives build
        // args from env vars and stores them encrypted (build_args
        // contain everything env vars contain, including any value
        // marked secret — they leak into `docker history` if dumped
        // in plaintext).
        let enc_for_build_args = service.encryption_service.get();
        let build_args_map = crate::services::sensitive_envelope::read_sealed(
            config,
            enc_for_build_args,
            "build_args",
        )
        .map_err(|e| WorkflowExecutionError::InvalidJobConfig(e.to_string()))?;
        // Worker builds cannot receive registry credentials, so a
        // build that needs them stays on the control plane.
        let needs_npm_credentials = crate::jobs::npmrc::plan_npmrc(&build_args_map).is_some();
        // Names whose values may be sent to a worker build (names
        // only, plaintext). A job planned before the field existed
        // has none: a worker then receives no value at all.
        let worker_build_arg_keys: std::collections::BTreeSet<String> = config
            .get(crate::services::workflow_planner::WORKER_BUILD_ARG_KEYS_FIELD)
            .and_then(|value| value.as_array())
            .map(|keys| {
                keys.iter()
                    .filter_map(|key| key.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        // Only a secret value the framework inlines changes what a
        // worker builds; such a build stays here when it can.
        let inlined_build_variables =
            withheld_inlined_variables(build_args_map.keys(), &worker_build_arg_keys);
        builder = builder.worker_build_arg_keys(worker_build_arg_keys);
        if !build_args_map.is_empty() {
            let build_args: Vec<(String, String)> = build_args_map.into_iter().collect();
            builder = builder.build_args(build_args);
        }

        // Add build context if present (for monorepo subdirectories)
        if let Some(build_context_value) = config.get("build_context") {
            if let Some(build_context_str) = build_context_value.as_str() {
                if !build_context_str.is_empty() && build_context_str != "." {
                    builder = builder.build_context(build_context_str.to_string());
                }
            }
        }

        let (builder, cross_build_platforms) =
            cross_build_platforms(record, builder, local_workloads_enabled).await?;
        let choice = BuilderChoice {
            record,
            deployment: &deployment,
            local_workloads_enabled,
            cross_build_platforms: &cross_build_platforms,
            needs_npm_credentials,
            inlined_build_variables: &inlined_build_variables,
        };
        let (mut builder, image_builder) = choose_image_builder(&choice, builder).await?;
        if let Some(settings) = identical_build_settings(record, &deployment).await {
            builder = builder.identical_builds(settings);
        }
        let job = builder.build(image_builder)?;

        Ok(job)
    }
}

/// How the build coordinates with identical builds (ADR 114), or `None` when
/// the project builds in parallel, or when what coordination needs cannot be
/// read: the build then runs on its own, as every build did before.
async fn identical_build_settings(
    record: &JobRecord<'_>,
    deployment: &deployments::Model,
) -> Option<crate::jobs::IdenticalBuildSettings> {
    let JobRecord {
        service, project, ..
    } = *record;
    if !project.identical_build_mode.coordinates() {
        return None;
    }
    let Some(encryption) = service.encryption_service.get() else {
        warn!(
            deployment_id = deployment.id,
            project_id = project.id,
            "No encryption service to key build fingerprints; building without identical build coordination"
        );
        return None;
    };
    let access_boundary = match crate::services::identical_builds::access_boundary(
        service.db.as_ref(),
        project.id,
    )
    .await
    {
        Ok(boundary) => boundary,
        Err(error) => {
            warn!(
                deployment_id = deployment.id,
                project_id = project.id,
                %error,
                "Could not read the project's team access; building without identical build coordination"
            );
            return None;
        }
    };
    Some(crate::jobs::IdenticalBuildSettings {
        coordinator: crate::services::identical_builds::IdenticalBuildCoordinator::new(
            service.db.clone(),
        ),
        key: encryption.clone(),
        mode: project.identical_build_mode,
        scope: project.identical_build_scope,
        project_id: project.id,
        source: crate::services::identical_builds::SourceIdentity {
            git_provider_connection_id: project.git_provider_connection_id,
            git_url: project.git_url.clone(),
            repo_owner: project.repo_owner.clone(),
            repo_name: project.repo_name.clone(),
            pull_only_root_directory: project.pull_only_root_directory,
        },
        access_boundary,
    })
}

/// What deciding who builds the image depends on.
struct BuilderChoice<'a> {
    record: &'a JobRecord<'a>,
    deployment: &'a deployments::Model,
    local_workloads_enabled: bool,
    cross_build_platforms: &'a [String],
    needs_npm_credentials: bool,
    inlined_build_variables: &'a [String],
}

/// The platforms a multi-arch build must cover; empty for the usual single
/// native build.
async fn cross_build_platforms(
    record: &JobRecord<'_>,
    mut builder: BuildImageJobBuilder,
    local_workloads_enabled: bool,
) -> Result<(BuildImageJobBuilder, Vec<String>), WorkflowExecutionError> {
    let JobRecord {
        service,
        project,
        environment,
        db_job,
        ..
    } = *record;

    // Cross-build for any worker architecture this deployment could
    // be scheduled onto. Empty on a homogeneous cluster, which is
    // the single native build every deployment does today.
    //
    // This runs at build time even though placement happens later,
    // because the build job precedes scheduling in the workflow;
    // the node selectors below are the same ones the scheduler will
    // apply, so we never build for an architecture this deployment
    // cannot land on.
    //
    // Off unless the operator asked for it. Cross-builds are
    // emulated and slow, and deriving them from cluster topology
    // would let one node joining change build behaviour for every
    // deployment — including breaking builds outright on a control
    // plane without the matching QEMU binfmt handlers. Environment
    // setting wins, inheriting the project's when unset.
    let cross_builds_enabled = environment
        .deployment_config
        .as_ref()
        .and_then(|c| c.cross_architecture_builds)
        .or_else(|| {
            project
                .deployment_config
                .as_ref()
                .and_then(|c| c.cross_architecture_builds)
        })
        .unwrap_or(false);

    if !cross_builds_enabled && local_workloads_enabled {
        debug!(
            deployment_id = db_job.deployment_id,
            "Cross-architecture builds disabled; building for the control plane's \
             platform only"
        );
    }

    // The platforms a multi-arch build must cover; empty for the
    // usual single native build.
    let mut cross_build_platforms: Vec<String> = Vec::new();
    if let (true, Some(scheduler)) = (
        cross_builds_enabled && local_workloads_enabled,
        service.node_scheduler.get(),
    ) {
        let (target_nodes, target_labels) = resolve_placement_constraints(
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        );

        match scheduler
            .required_build_platforms_for_project(
                target_labels.as_ref(),
                target_nodes.as_deref(),
                Some(&project.slug),
            )
            .await
        {
            Ok(platforms) if !platforms.is_empty() => {
                info!(
                    deployment_id = db_job.deployment_id,
                    platforms = ?platforms,
                    "Cluster spans multiple architectures — building one image per platform"
                );
                cross_build_platforms = platforms.clone();
                builder = builder.target_platforms(platforms);
            }
            Ok(_) => {}
            Err(crate::services::node_service::NodeError::Validation { message }) => {
                return Err(WorkflowExecutionError::InvalidJobConfig(message));
            }
            // Not being able to enumerate nodes must not block a
            // build: fall back to the native-only build and let the
            // deploy path's architecture check catch a mismatch.
            Err(e) => {
                warn!(
                    deployment_id = db_job.deployment_id,
                    "Could not determine cluster architectures ({}); \
                     building for the control plane's platform only",
                    e
                );
            }
        }
    }

    Ok((builder, cross_build_platforms))
}

/// The image builder the environment's build location calls for.
async fn choose_image_builder(
    choice: &BuilderChoice<'_>,
    builder: BuildImageJobBuilder,
) -> Result<(BuildImageJobBuilder, Arc<dyn ImageBuilder>), WorkflowExecutionError> {
    let JobRecord {
        service,
        project,
        environment,
        ..
    } = *choice.record;

    let build_location =
        temps_entities::deployment_config::DeploymentConfig::resolve_build_location(
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        );
    if build_location == temps_entities::deployment_config::BuildLocation::Ci {
        ci_image_builder(choice, builder).await
    } else if choice.local_workloads_enabled
        && build_location == temps_entities::deployment_config::BuildLocation::ControlPlane
    {
        Ok((builder, service.image_builder.clone()))
    } else if choice.local_workloads_enabled {
        Ok(offload_image_builder(choice, builder).await)
    } else {
        worker_image_builder(choice, builder).await
    }
}

/// Whether this deployment's image is only read for its static output files.
async fn builds_static_output_only(
    choice: &BuilderChoice<'_>,
) -> Result<bool, WorkflowExecutionError> {
    Ok(deployment_jobs::Entity::find()
        .filter(deployment_jobs::Column::DeploymentId.eq(choice.deployment.id))
        .filter(deployment_jobs::Column::JobType.eq("DeployStaticJob"))
        .one(choice.record.service.db.as_ref())
        .await?
        .is_some())
}

/// CI builds the image remotely; its artifacts land on a worker that can
/// receive them, or on this host's daemon when no worker can.
async fn ci_image_builder(
    choice: &BuilderChoice<'_>,
    mut builder: BuildImageJobBuilder,
) -> Result<(BuildImageJobBuilder, Arc<dyn ImageBuilder>), WorkflowExecutionError> {
    let BuilderChoice {
        record, deployment, ..
    } = *choice;
    let JobRecord {
        service,
        project,
        environment,
        ..
    } = *record;

    let image_builder: Arc<dyn ImageBuilder> = {
        inlined_variables_allow_offload(choice.inlined_build_variables).map_err(|reason| {
            WorkflowExecutionError::InvalidJobConfig(format!(
                "Deployment {} CI build cannot transfer inlined secrets: {reason}",
                deployment.id
            ))
        })?;
        if choice.needs_npm_credentials {
            return Err(WorkflowExecutionError::InvalidJobConfig(format!(
                "Deployment {} CI build cannot transfer package-manager credentials",
                deployment.id
            )));
        }
        builder = builder.external_build(true);
        let (target_nodes, target_labels) = resolve_placement_constraints(
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        );
        let local_platform = if choice.local_workloads_enabled {
            service.image_builder.ensure_platform_discovered().await
        } else {
            None
        };
        let selected = if let Some(platform) = &local_platform {
            let platforms = if choice.cross_build_platforms.is_empty() {
                vec![platform.clone()]
            } else {
                choice.cross_build_platforms.to_vec()
            };
            service
                .select_platform_builders(
                    deployment.id,
                    &project.slug,
                    target_nodes.as_deref(),
                    target_labels.as_ref(),
                    &platforms,
                )
                .await
        } else {
            let static_output_only = builds_static_output_only(choice).await?;
            service
                .select_node_builder(
                    deployment.id,
                    &project.slug,
                    target_nodes.as_deref(),
                    target_labels.as_ref(),
                    static_output_only,
                )
                .await
        };
        match selected {
            Ok(selected) => {
                let targets: Vec<_> = selected
                    .into_iter()
                    .map(|selected| crate::jobs::build_image::WorkerPlatformBuilder {
                        platform: selected.platform,
                        node_id: selected.node_id,
                        node_name: selected.node_name,
                        builder: Arc::new(crate::services::ci_dispatch::CiImageBuilder {
                            service: service.ci_dispatch.clone(),
                            deployment_id: deployment.id,
                            target: selected.remote,
                        }),
                    })
                    .collect();
                let primary = targets
                    .first()
                    .ok_or_else(|| {
                        WorkflowExecutionError::InvalidJobConfig(
                            "CI build has no artifact target worker".into(),
                        )
                    })?
                    .builder
                    .clone();
                builder = builder.platform_builders(targets);
                primary
            }
            Err(error) if local_platform.is_some() => {
                if choice.cross_build_platforms.is_empty() {
                    builder = builder.target_platforms(local_platform.into_iter().collect());
                }
                builder = builder.build_location_notice(format!("CI builds run remotely. Artifacts use the control plane's daemon because no eligible worker can receive them: {error}"));
                Arc::new(crate::services::ci_dispatch::CiImageBuilder {
                    service: service.ci_dispatch.clone(),
                    deployment_id: deployment.id,
                    target: service.image_builder.clone(),
                })
            }
            Err(error) => return Err(error),
        }
    };
    Ok((builder, image_builder))
}

/// Prefer a worker for a build the operator asked to keep off the control
/// plane.
async fn offload_image_builder(
    choice: &BuilderChoice<'_>,
    mut builder: BuildImageJobBuilder,
) -> (BuildImageJobBuilder, Arc<dyn ImageBuilder>) {
    let BuilderChoice {
        record, deployment, ..
    } = *choice;
    let JobRecord {
        service,
        project,
        environment,
        ..
    } = *record;

    let image_builder: Arc<dyn ImageBuilder> = {
        // The operator asked to keep this build off the control
        // plane. A worker build is a preference: when no worker
        // can produce the same image the control plane would, the
        // build stays here and the build log says why.
        let (target_nodes, target_labels) = resolve_placement_constraints(
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        );
        match service
            .select_offload_builder(
                deployment.id,
                &project.slug,
                target_nodes.as_deref(),
                target_labels.as_ref(),
                choice.cross_build_platforms,
                choice.needs_npm_credentials,
                choice.inlined_build_variables,
            )
            .await
        {
            Ok(selected) => {
                // Whether the node has a free build slot is only
                // known when the build is about to be sent, after
                // the repository download. The build job asks
                // then, and builds on the control plane instead
                // when the node stays busy. This must come before
                // `target_platforms`, which it records to restore.
                builder = builder.offload_fallback(OffloadFallback::new(
                    selected.agent.clone(),
                    selected.node_id,
                    selected.node_name.clone(),
                    selected.agent.build_queue_wait(),
                    service.image_builder.clone(),
                ));
                // The control plane's own post-build jobs read
                // the image from its daemon, so the finished
                // image is streamed back once the build is done.
                builder = builder
                    .remote_builder_node_id(selected.node_id)
                    .remote_builder_node_name(selected.node_name.clone())
                    .target_platforms(vec![selected.platform.clone()])
                    .copy_image_to_control_plane(
                        service.image_builder.clone(),
                        selected.node_name.clone(),
                    );
                selected.remote
            }
            Err(reason) => {
                warn!(
                    deployment_id = deployment.id,
                    project_slug = %project.slug,
                    "Build location is 'node' but building on the control plane: {}",
                    reason
                );
                builder = builder.build_location_notice(format!(
                    "⚠️ Build location is set to 'node', but this build runs on the \
                     control plane: {reason}"
                ));
                service.image_builder.clone()
            }
        }
    };
    (builder, image_builder)
}

/// With no local daemon, a node builds the image.
async fn worker_image_builder(
    choice: &BuilderChoice<'_>,
    mut builder: BuildImageJobBuilder,
) -> Result<(BuildImageJobBuilder, Arc<dyn ImageBuilder>), WorkflowExecutionError> {
    let BuilderChoice {
        record, deployment, ..
    } = *choice;
    let JobRecord {
        service,
        project,
        environment,
        ..
    } = *record;

    let image_builder: Arc<dyn ImageBuilder> = {
        // A static site's image is only read for its output
        // files, which DeployStaticJob fetches from the build node
        // and the control plane serves; it never runs anywhere.
        let static_output_only = builds_static_output_only(choice).await?;
        // No local daemon: build on a node. The image is then
        // handed to each replica's node by DeployImageJob.
        let (target_nodes, target_labels) = resolve_placement_constraints(
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        );
        let mut selected = service
            .select_node_builder(
                deployment.id,
                &project.slug,
                target_nodes.as_deref(),
                target_labels.as_ref(),
                static_output_only,
            )
            .await?;
        if selected.len() > 1 {
            // A mixed-architecture deployment: one native build
            // per architecture, each on its own worker.
            let primary = selected[0].remote.clone();
            builder = builder.platform_builders(
                selected
                    .into_iter()
                    .map(|selected| crate::jobs::build_image::WorkerPlatformBuilder {
                        platform: selected.platform,
                        node_id: selected.node_id,
                        node_name: selected.node_name,
                        builder: selected.remote,
                    })
                    .collect(),
            );
            primary
        } else {
            let selected = selected.pop().ok_or_else(|| {
                WorkflowExecutionError::JobCreationFailed(format!(
                    "Deployment {}: no build node was selected",
                    deployment.id
                ))
            })?;
            builder = builder
                .remote_builder_node_id(selected.node_id)
                .remote_builder_node_name(selected.node_name.clone())
                .target_platforms(vec![selected.platform.clone()]);
            selected.remote
        }
    };
    Ok((builder, image_builder))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, Value};
    use std::collections::BTreeMap;
    use temps_docker_housekeeping::services::image_ownership::{
        IMAGE_DEPLOYMENT_LABEL, IMAGE_INSTANCE_LABEL, IMAGE_PROJECT_LABEL,
    };

    #[tokio::test]
    async fn the_built_image_names_this_install_its_project_and_its_deployment() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([(
                "instance_id".to_string(),
                Value::from("install-a".to_string()),
            )])]])
            .into_connection();
        let data_dir = tempfile::tempdir().expect("temp dir");
        let labels = build_image_labels(&db, data_dir.path(), 7, 42).await;
        let marker = std::fs::read_to_string(
            data_dir
                .path()
                .join(temps_docker_housekeeping::services::image_ownership::INSTALL_MARKER_FILE),
        )
        .expect("the marker is created with the first build");
        assert_eq!(labels[IMAGE_INSTANCE_LABEL], format!("install-a.{marker}"));
        assert_eq!(
            IMAGE_INSTANCE_LABEL,
            temps_deployer::IMAGE_OWNER_LABEL,
            "a worker lists images by the label builds set"
        );
        assert_eq!(labels[IMAGE_PROJECT_LABEL], "7");
        assert_eq!(labels[IMAGE_DEPLOYMENT_LABEL], "42");
        assert!(
            labels
                .keys()
                .all(|key| key.starts_with(temps_deployer::build_protocol::IMAGE_LABEL_PREFIX)),
            "every label must also be accepted by a worker build: {labels:?}"
        );
    }

    fn registry(
        enabled: bool,
        registry_url: Option<&str>,
        password: Option<&str>,
    ) -> temps_config::DockerRegistrySettings {
        temps_config::DockerRegistrySettings {
            enabled,
            registry_url: registry_url.map(str::to_string),
            username: Some("builder".to_string()),
            password: password.map(str::to_string),
            ..Default::default()
        }
    }

    /// The Docker registry configured in settings is the one builds pull a
    /// private `FROM` image from, with its credentials.
    #[test]
    fn builds_use_the_configured_docker_registry_credentials() {
        let credentials = build_registry_credentials(&registry(
            true,
            Some("https://registry.example.com:5000"),
            Some("registry-password-7f3a"),
        ));
        assert_eq!(
            credentials.registries().collect::<Vec<_>>(),
            ["registry.example.com:5000"]
        );
        let sent = credentials
            .docker_credentials()
            .expect("the build carries the credentials");
        let auth = &sent["registry.example.com:5000"];
        assert_eq!(auth.username.as_deref(), Some("builder"));
        assert_eq!(auth.password.as_deref(), Some("registry-password-7f3a"));
    }

    /// A disabled or incomplete registry, or one whose URL names no host,
    /// gives the build no credentials: it pulls anonymously, as before.
    /// An empty login is incomplete too, with a URL or without one, so
    /// anonymous pulls are not turned into failed logins.
    #[test]
    fn builds_pull_anonymously_without_a_usable_configured_registry() {
        let login = |registry_url: Option<&str>, username: &str, password: &str| {
            temps_config::DockerRegistrySettings {
                username: Some(username.to_string()),
                ..registry(true, registry_url, Some(password))
            }
        };
        for settings in [
            registry(false, Some("registry.example.com"), Some("pw")),
            registry(false, None, Some("pw")),
            registry(true, None, None),
            registry(true, Some("registry.example.com"), None),
            registry(true, Some("https://"), Some("pw")),
            login(None, " ", "pw"),
            login(None, "builder", ""),
            login(Some("registry.example.com"), "", "pw"),
            login(Some("registry.example.com"), " ", "pw"),
            login(Some("registry.example.com"), "builder", ""),
            login(Some("registry.example.com"), "", ""),
        ] {
            assert!(
                build_registry_credentials(&settings).is_empty(),
                "{:?}",
                settings.registry_url
            );
        }
    }

    /// The settings page says to leave the Registry URL empty for Docker
    /// Hub, so a blank URL with a login pulls private Docker Hub images with
    /// it, and is still not sent to any other registry.
    #[test]
    fn a_blank_registry_url_means_docker_hub() {
        let docker_hub = temps_deployer::BuildRegistryCredentials::for_registry(
            "docker.io",
            temps_deployer::remote::RemotePullCredentials::default(),
        )
        .expect("docker.io names a registry");
        let docker_hub: Vec<&str> = docker_hub.registries().collect();
        let scoped = |credentials: &temps_deployer::BuildRegistryCredentials, dockerfile: &str| {
            credentials
                .scoped_to(&temps_deployer::build_protocol::dockerfile_pulled_images(
                    dockerfile,
                    &std::collections::HashMap::new(),
                ))
                .registries()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        for url in [None, Some(""), Some("   ")] {
            let credentials = build_registry_credentials(&registry(true, url, Some("hub-pw-90c1")));
            assert_eq!(
                credentials.registries().collect::<Vec<_>>(),
                docker_hub,
                "{url:?}"
            );
            for dockerfile in [
                "FROM team/private:1\n",
                "FROM library/node:22\n",
                "FROM docker.io/team/private:1\n",
            ] {
                assert_eq!(
                    scoped(&credentials, dockerfile),
                    docker_hub,
                    "{url:?} {dockerfile}"
                );
            }
            assert!(
                scoped(&credentials, "FROM registry.example.com/team/base:1\n").is_empty(),
                "{url:?}: another registry gets no Docker Hub login"
            );
            let sent = credentials
                .docker_credentials()
                .expect("the build carries the credentials");
            assert!(
                sent.values()
                    .all(|auth| auth.password.as_deref() == Some("hub-pw-90c1")),
                "{url:?}"
            );
        }
        // An explicit URL keeps naming its own registry.
        assert_eq!(
            build_registry_credentials(&registry(true, Some("registry.example.com"), Some("pw")))
                .registries()
                .collect::<Vec<_>>(),
            ["registry.example.com"]
        );
    }

    /// Collects what a `fmt` subscriber writes, so a test can assert a log line.
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A registry URL holding `user:password@` is rejected, and the warning
    /// that says so names the host only: the password never reaches the logs.
    #[test]
    fn a_rejected_registry_url_with_credentials_is_logged_without_them() {
        // Keep a second dispatcher registered so the scoped capture is never
        // the lone one (see `failure_report_service` tests for why).
        static SECOND_DISPATCHER: std::sync::OnceLock<tracing::Dispatch> =
            std::sync::OnceLock::new();
        SECOND_DISPATCHER
            .get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));

        let password = "url-password-91c4";
        for url in [
            format!("https://builder:{password}@registry.example.com/v2"),
            format!("builder:{password}@registry.example.com"),
            format!("builder:p/{password}@registry.example.com"),
            format!("builder:p@{password}@registry.example.com:5000"),
        ] {
            let logs = CapturedLogs::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish();
            let credentials = tracing::subscriber::with_default(subscriber, || {
                tracing::callsite::rebuild_interest_cache();
                build_registry_credentials(&registry(true, Some(&url), Some("pw")))
            });
            assert!(credentials.is_empty(), "{url} is rejected");

            let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
            assert!(logged.contains("WARN"), "{logged}");
            assert!(logged.contains("registry.example.com"), "{logged}");
            assert!(!logged.contains(password), "{logged}");
            assert!(!logged.contains("builder"), "{logged}");
        }
    }

    #[test]
    fn registry_host_for_log_keeps_only_the_host() {
        for (url, host) in [
            ("registry.example.com", "registry.example.com"),
            (
                "https://registry.example.com:5000/v2/",
                "registry.example.com:5000",
            ),
            (
                "https://user:secret@registry.example.com/v2",
                "registry.example.com",
            ),
            (
                "user:s/e@c#ret@registry.example.com",
                "registry.example.com",
            ),
            ("https://", ""),
            (
                "registry.example.com?redirect=https://other.example.com",
                "registry.example.com",
            ),
        ] {
            assert_eq!(registry_host_for_log(url), host, "{url}");
        }
    }

    #[tokio::test]
    async fn without_the_install_id_the_image_is_built_unlabelled() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection();
        assert!(
            build_image_labels(&db, std::path::Path::new("/nonexistent"), 7, 42)
                .await
                .is_empty()
        );
    }
}
