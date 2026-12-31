// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asks the optional [`temps_core::WorkloadSourceGate`] where a deployment
//! comes from: when its jobs are planned, when they start (it can wait for an
//! approval in between), and once more for a Compose stack, whose images are
//! known only after its file is resolved.

use std::collections::HashSet;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use temps_core::{
    FollowedImage, ImageRole, WorkloadSource, WorkloadSourceError, WorkloadSourceScope,
    WorkloadSources,
};
use temps_database::DbConnection;
use temps_deployer::compose::CheckedComposeConfiguration;
use temps_entities::deployments;

use super::image_trigger_context::IMAGE_SCAN_TRIGGER;
use super::services::DeploymentError;

/// `context_vars` key naming the deployment whose running workload this one
/// moves to another node. Written only by the server.
pub(crate) const CONTINUES_DEPLOYMENT_KEY: &str = "continues_deployment_id";

/// `context_vars` key naming the deployment a failover brings back.
const RECOVERY_OF_DEPLOYMENT_KEY: &str = "recovery_of_deployment_id";

/// Whether `deployment` moves what is already running because its node is
/// drained or lost. Nobody asked for anything new then, and a rule turned on
/// since must not take the workload down.
pub(crate) fn moves_running_workload(deployment: &deployments::Model) -> bool {
    deployment.context_vars.as_ref().is_some_and(|context| {
        [CONTINUES_DEPLOYMENT_KEY, RECOVERY_OF_DEPLOYMENT_KEY]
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
    db: &DbConnection,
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
    gate.check(scope, sources).await?;
    for source in sources {
        if let WorkloadSource::Image { reference, .. } = source {
            check_who_chose(gate, db, scope, deployment, reference).await?;
        }
    }
    Ok(())
}

/// May `reference`, the registry image `deployment` runs, be used in `scope`
/// as far as it matters whether a person or a scan chose it?
pub(crate) async fn check_who_chose(
    gate: &WorkloadSources,
    db: &DbConnection,
    scope: WorkloadSourceScope,
    deployment: &deployments::Model,
    reference: &str,
) -> Result<(), WorkloadSourceError> {
    if !gate.has_gate() {
        return Ok(());
    }
    let follows = followed_reference(db, deployment).await.map_err(|error| {
        tracing::error!(
            project_id = deployment.project_id,
            deployment_id = deployment.id,
            %error,
            "Could not tell whether a scan chose the image of a deployment; refusing it"
        );
        WorkloadSourceError::CheckFailed {
            source: Box::new(error),
        }
    })?;
    match follows {
        Some(follows) => {
            let image = FollowedImage {
                reference: reference.to_string(),
                follows,
            };
            gate.check_followed_image(scope, &image).await
        }
        None => Ok(()),
    }
}

/// What the image source followed whose scan chose the image of `deployment`,
/// or `None` when a person did. A rollback, a promotion and a move to another
/// node run an image that was chosen for an earlier deployment, which each of
/// them names.
async fn followed_reference(
    db: &DbConnection,
    deployment: &deployments::Model,
) -> Result<Option<String>, DeploymentError> {
    let mut current = deployment.clone();
    let mut visited = HashSet::from([current.id]);
    loop {
        let context = current.context_vars.as_ref();
        // What was asked for: `image_name` is written again when it is ready.
        let requested = current
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.external_image_ref.as_deref())
            .or(current.image_name.as_deref());
        if let Some(follows) = scanned_reference(context, requested) {
            return Ok(Some(follows));
        }
        let Some(source) = earlier_deployment(context) else {
            return Ok(None);
        };
        let source_id = source
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .ok_or_else(|| {
                DeploymentError::InvalidDeploymentState(format!(
                    "Deployment {} of project {} runs the image of deployment {source}, which is \
                     not a deployment id",
                    current.id, deployment.project_id
                ))
            })?;
        if !visited.insert(source_id) {
            return Err(DeploymentError::AssetOriginCycle {
                project_id: deployment.project_id,
                deployment_id: deployment.id,
                source_deployment_id: source_id,
            });
        }
        current = deployments::Entity::find_by_id(source_id)
            .filter(deployments::Column::ProjectId.eq(deployment.project_id))
            .one(db)
            .await?
            .ok_or(DeploymentError::AssetOriginNotFound {
                project_id: deployment.project_id,
                deployment_id: deployment.id,
                source_deployment_id: source_id,
            })?;
    }
}

/// The deployment whose image one with this context runs again.
fn earlier_deployment(context: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
    [
        "source_deployment_id",
        CONTINUES_DEPLOYMENT_KEY,
        RECOVERY_OF_DEPLOYMENT_KEY,
    ]
    .into_iter()
    .find_map(|key| context?.get(key).filter(|id| !id.is_null()))
}

/// `registry/repository:tag` when a scan asked for the deployment with this
/// context. `image` is what it asked for, `registry/repository@digest`.
fn scanned_reference(context: Option<&serde_json::Value>, image: Option<&str>) -> Option<String> {
    let context = context?;
    if context.get("trigger")?.as_str()? != IMAGE_SCAN_TRIGGER {
        return None;
    }
    let image = image.unwrap_or_default();
    let repository = image.split_once('@').map_or(image, |(name, _)| name);
    Some(
        match context.get("image_tag").and_then(|tag| tag.as_str()) {
            Some(tag) => format!("{repository}:{tag}"),
            None => repository.to_string(),
        },
    )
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
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
    use serde_json::json;
    use temps_core::GateDecision;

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
    fn a_scan_is_told_by_what_its_deployment_recorded() {
        let pinned = Some("registry.example.com:5000/team/app@sha256:0");
        let scan = json!({"trigger": IMAGE_SCAN_TRIGGER, "image_tag": "v1.4.0"});
        assert_eq!(
            scanned_reference(Some(&scan), pinned).as_deref(),
            Some("registry.example.com:5000/team/app:v1.4.0")
        );
        // Still a scan when the tag is not on record.
        assert_eq!(
            scanned_reference(Some(&json!({"trigger": IMAGE_SCAN_TRIGGER})), pinned).as_deref(),
            Some("registry.example.com:5000/team/app")
        );
        for by_a_person in [
            None,
            Some(json!({})),
            Some(json!({"trigger": "remote_deploy", "image_tag": "v1.4.0"})),
        ] {
            assert_eq!(scanned_reference(by_a_person.as_ref(), pinned), None);
        }
    }

    fn deployment(id: i32, context: serde_json::Value) -> deployments::Model {
        serde_json::from_value(json!({
            "id": id, "project_id": 1, "environment_id": 2, "slug": format!("app-{id}"),
            "state": "pending", "context_vars": context, "docker_socket_mounted": false,
            "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
        }))
        .expect("a deployment")
    }

    /// Who chose the image is on an earlier deployment that cannot be read:
    /// not knowing it refuses, also when the check itself would accept.
    #[tokio::test]
    async fn an_image_is_refused_when_nobody_can_tell_who_chose_it() {
        let accepts =
            WorkloadSources::gated_by(Arc::new(|_: WorkloadSourceScope, _: &[WorkloadSource]| {
                GateDecision::Allow
            }));
        let image = [WorkloadSource::Image {
            reference: "registry.example.com/app@sha256:0".to_string(),
            role: ImageRole::Application,
        }];
        let rollback = deployment(7, json!({"trigger": "rollback", "source_deployment_id": 6}));
        let mock = || MockDatabase::new(DatabaseBackend::Postgres);
        let not_there = mock().append_query_results([Vec::<deployments::Model>::new()]);
        let names_each_other = mock().append_query_results([vec![deployment(
            6,
            json!({"trigger": "rollback", "source_deployment_id": 7}),
        )]]);
        let failing = mock().append_query_errors([DbErr::Custom("connection reset".to_string())]);
        for (db, cause) in [
            (not_there, "AssetOriginNotFound"),
            (names_each_other, "AssetOriginCycle"),
            (failing, "connection reset"),
        ] {
            let refused = check_deployment(&accepts, &db.into_connection(), &rollback, &image)
                .await
                .expect_err(cause);
            assert!(
                matches!(&refused, WorkloadSourceError::CheckFailed { source }
                    if format!("{source:?}").contains(cause)),
                "{cause}: {refused:?}"
            );
            assert!(!refused.to_string().contains(cause), "{refused}");
        }
        for not_an_id in [json!("6"), json!(i64::from(i32::MAX) + 1)] {
            let unreadable = deployment(7, json!({"source_deployment_id": not_an_id}));
            check_deployment(&accepts, &mock().into_connection(), &unreadable, &image)
                .await
                .expect_err("names no deployment");
        }
        // As a deployment that moves nothing records it.
        let by_a_person = deployment(7, json!({CONTINUES_DEPLOYMENT_KEY: null}));
        check_deployment(&accepts, &mock().into_connection(), &by_a_person, &image)
            .await
            .expect("chosen by a person");

        // Nothing is read when nobody asks.
        let unread = mock().into_connection();
        check_deployment(&WorkloadSources::default(), &unread, &rollback, &image)
            .await
            .expect("no check");
        assert!(unread.into_transaction_log().is_empty());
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
