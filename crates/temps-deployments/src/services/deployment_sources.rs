// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asks the optional [`temps_core::WorkloadSourceGate`] where a deployment
//! comes from: when its jobs are planned, when they start (it can wait for an
//! approval in between), and once more for a Compose stack, whose images are
//! known only after its file is resolved.

use temps_core::{
    ImageRole, WorkloadSource, WorkloadSourceError, WorkloadSourceScope, WorkloadSources,
};
use temps_deployer::compose::CheckedComposeConfiguration;
use temps_entities::deployments;

/// `context_vars` key naming the deployment whose running workload this one
/// moves to another node. Written only by the server.
pub(crate) const CONTINUES_DEPLOYMENT_KEY: &str = "continues_deployment_id";

/// Whether `deployment` moves what is already running because its node is
/// drained or lost. Nobody asked for anything new then, and a rule turned on
/// since must not take the workload down.
pub(crate) fn moves_running_workload(deployment: &deployments::Model) -> bool {
    deployment.context_vars.as_ref().is_some_and(|context| {
        [CONTINUES_DEPLOYMENT_KEY, "recovery_of_deployment_id"]
            .into_iter()
            .any(|key| context.get(key).is_some_and(|id| id.is_i64()))
    })
}

/// Where a deployment made of these jobs (type and configuration) comes from.
/// Only a job can clone, build, pull or take an upload, so this holds for
/// every way a deployment is requested.
pub(crate) fn sources_of_jobs<'a>(
    jobs: impl IntoIterator<Item = (&'a str, Option<&'a serde_json::Value>)>,
) -> Vec<WorkloadSource> {
    jobs.into_iter()
        .filter_map(|(job_type, config)| match job_type {
            "DownloadRepoJob" => Some(WorkloadSource::Git),
            "BuildImageJob" => Some(WorkloadSource::SourceBuild),
            "VerifyLocalImageJob" => Some(WorkloadSource::ImageUpload),
            "PullExternalImageJob" => Some(pulled_image(config)),
            _ => None,
        })
        .collect()
}

/// The reference a pull job will use: the digest an earlier deployment
/// recorded, or else the image as it was requested.
fn pulled_image(config: Option<&serde_json::Value>) -> WorkloadSource {
    let field = |name| config?.get(name)?.as_str();
    match field("recorded_image").or_else(|| field("image_ref")) {
        Some(reference) => WorkloadSource::Image {
            reference: reference.to_string(),
            role: ImageRole::Application,
        },
        None => WorkloadSource::Unlisted {
            reason: "the deployment does not say which image it pulls".to_string(),
        },
    }
}

/// May `deployment` come from `sources`?
pub(crate) async fn check_deployment(
    gate: &WorkloadSources,
    deployment: &deployments::Model,
    sources: &[WorkloadSource],
) -> Result<(), WorkloadSourceError> {
    if moves_running_workload(deployment) {
        return Ok(());
    }
    let scope = WorkloadSourceScope {
        project_id: Some(deployment.project_id),
        environment_id: Some(deployment.environment_id),
    };
    gate.check(scope, sources).await
}

/// May every image a checked Compose configuration pulls be used, and may the
/// ones it builds be built? Compose is given exactly this configuration, here
/// or on a worker. Values of variables in the answer are redacted.
pub(crate) async fn check_stack(
    gate: &WorkloadSources,
    scope: WorkloadSourceScope,
    checked: &CheckedComposeConfiguration,
) -> Result<(), WorkloadSourceError> {
    if !gate.has_gate() {
        return Ok(());
    }
    gate.check(scope, &sources_of_stack(checked))
        .await
        .map_err(|error| match error {
            WorkloadSourceError::Refused { reason } => WorkloadSourceError::Refused {
                reason: checked.resolution.substituted_values.redact(&reason),
            },
            failed => failed,
        })
}

fn sources_of_stack(checked: &CheckedComposeConfiguration) -> Vec<WorkloadSource> {
    let listed = checked
        .built_services()
        .and_then(|built| Ok((built, checked.registry_images()?)));
    match listed {
        Ok((built, images)) => built
            .first()
            .map(|service| {
                [
                    WorkloadSource::SourceBuild,
                    WorkloadSource::UnlistedBaseImages {
                        reason: format!(
                            "Compose builds the image of service '{service}' itself, and its \
                             Dockerfile is not read before that"
                        ),
                    },
                ]
            })
            .into_iter()
            .flatten()
            .chain(images.into_iter().map(|image| WorkloadSource::Image {
                reference: image.image,
                role: ImageRole::ComposeService {
                    service: image.service,
                },
            }))
            .collect(),
        // It may have a `build:` too, so a gate that only refuses builds has
        // to refuse it as well.
        Err(error) => vec![
            WorkloadSource::SourceBuild,
            WorkloadSource::Unlisted {
                reason: error.to_string(),
            },
            WorkloadSource::UnlistedBaseImages {
                reason: error.to_string(),
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The planner names its jobs by text. One that is renamed there would
    /// silently stop being asked about here.
    #[test]
    fn the_jobs_that_bring_a_workload_are_the_planners() {
        let planner = include_str!("workflow_planner.rs");
        for (job_type, source) in [
            ("DownloadRepoJob", WorkloadSource::Git),
            ("BuildImageJob", WorkloadSource::SourceBuild),
            ("VerifyLocalImageJob", WorkloadSource::ImageUpload),
        ] {
            assert!(
                planner.contains(&format!("job_type: \"{job_type}\"")),
                "{job_type}"
            );
            assert_eq!(sources_of_jobs([(job_type, None)]), [source]);
        }
        assert!(planner.contains("job_type: \"PullExternalImageJob\""));
        assert!(sources_of_jobs([("DeployStaticBundleJob", None)]).is_empty());
    }

    #[test]
    fn a_pull_is_asked_about_as_docker_will_be_given_it() {
        let pull = |config| sources_of_jobs([("PullExternalImageJob", Some(&config))]);
        let image = |reference: &str| {
            [WorkloadSource::Image {
                reference: reference.to_string(),
                role: ImageRole::Application,
            }]
        };
        assert_eq!(
            pull(json!({"image_ref": "app:1", "recorded_image": null})),
            image("app:1")
        );
        assert_eq!(
            pull(json!({"image_ref": "app:1", "recorded_image": "app@sha256:0"})),
            image("app@sha256:0")
        );
        assert!(matches!(
            pull(json!({})).as_slice(),
            [WorkloadSource::Unlisted { .. }]
        ));
    }
}
