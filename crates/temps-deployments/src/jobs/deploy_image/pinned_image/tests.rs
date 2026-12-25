// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{DatabaseBackend, MockDatabase};
use temps_deployer::remote::RemoteNodeDeployer;

use super::super::tests::{job_with_target, spawn_sequenced_agent, TrackingMockContainerDeployer};
use super::*;

const TAG: &str = "registry.example.com/team/app:main";
const OTHER_REPOSITORY: &str = "registry.example.com/mirror/app";

fn digest(fill: char) -> String {
    format!("sha256:{}", fill.to_string().repeat(64))
}

fn pinned(fill: char) -> String {
    format!("registry.example.com/team/app@{}", digest(fill))
}

fn registry_job() -> DeployImageJob {
    job_with_target(Arc::new(TrackingMockContainerDeployer::new()))
        .with_external_image_tag(TAG.to_string())
        .with_image_source(DeployImageSource::Registry)
}

fn context() -> WorkflowContext {
    crate::test_utils::create_test_context("wf-pinned".to_string(), 7, 1, 1)
}

fn output(image: &str) -> BuildImageOutput {
    let mut context = context();
    context.set_output("build", "image_tag", image).unwrap();
    context.set_output("build", "image_id", "").unwrap();
    context.set_output("build", "size_bytes", 0_u64).unwrap();
    context.set_output("build", "build_context", "").unwrap();
    context.set_output("build", "dockerfile_path", "").unwrap();
    BuildImageOutput::from_context(&context, "build").unwrap()
}

/// A worker whose pull answers `pull` and which knows an image by any of
/// `held` (`repository@digest`). Returns the paths it was asked for.
async fn worker(
    pull: Result<Option<String>, ()>,
    held: Vec<String>,
) -> (Arc<RemoteNodeDeployer>, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let url = spawn_sequenced_agent(6, move |request| {
        let path = request.split_whitespace().nth(1).unwrap_or_default();
        log.lock().unwrap().push(path.to_string());
        if path.starts_with("/agent/images/pull") {
            assert!(
                request.contains(r#""replace_cached":true"#),
                "a tag must be looked up in the registry again: {request}"
            );
            return match &pull {
                Ok(digest) => (
                    "200 OK",
                    serde_json::json!({
                        "success": true,
                        "data": { "image_id": "sha256:local", "digest": digest },
                    })
                    .to_string(),
                ),
                Err(()) => (
                    "500 Internal Server Error",
                    r#"{"success":false,"data":null,"error":"registry unreachable"}"#.to_string(),
                ),
            };
        }
        if path.starts_with("/agent/images/inspect") {
            return (
                "200 OK",
                serde_json::json!({
                    "id": "sha256:local",
                    "architecture": "amd64",
                    "os": "linux",
                    "platform": "linux/amd64",
                    "size_bytes": 1,
                    "tags": [TAG],
                    "created": null,
                    "working_dir": null,
                    "repo_digests": held,
                })
                .to_string(),
            );
        }
        let exists = path
            .strip_prefix("/agent/images/")
            .and_then(|path| path.strip_suffix("/exists"))
            .map(|name| urlencoding::decode(name).unwrap().to_string())
            .is_some_and(|name| held.contains(&name));
        (
            "200 OK",
            format!(r#"{{"success":true,"data":{exists},"error":null}}"#),
        )
    })
    .await;
    let remote = RemoteNodeDeployer::new(url, "token".to_string(), "worker-1".to_string())
        .unwrap()
        .with_platform(Some("linux/amd64".to_string()));
    (Arc::new(remote), asked)
}

#[tokio::test]
async fn the_digest_the_pull_job_found_replaces_the_tag() {
    let mut context = context();
    context
        .set_output("build", RESOLVED_IMAGE_OUTPUT, pinned('a'))
        .unwrap();

    let image = registry_job()
        .pin_registry_image(output(TAG), &context)
        .await
        .unwrap();

    assert_eq!(image.image_tag, pinned('a'));
}

#[tokio::test]
async fn an_image_asked_for_by_digest_drops_a_tag_that_says_nothing() {
    let requested = format!("{TAG}@{}", digest('b'));

    let image = registry_job()
        .with_external_image_tag(requested.clone())
        .pin_registry_image(output(&requested), &context())
        .await
        .unwrap();

    assert_eq!(image.image_tag, pinned('b'));
}

#[tokio::test]
async fn an_image_made_on_this_server_has_no_registry_digest() {
    let mut context = context();
    context
        .set_output("build", RESOLVED_IMAGE_OUTPUT, pinned('a'))
        .unwrap();

    let image = registry_job()
        .with_image_source(DeployImageSource::ControlPlaneLocal)
        .pin_registry_image(output(TAG), &context)
        .await
        .unwrap();

    assert_eq!(image.image_tag, TAG);
}

#[tokio::test]
async fn a_digest_that_cannot_be_recorded_fails_the_deployment() {
    let mut context = context();
    context
        .set_output("build", RESOLVED_IMAGE_OUTPUT, pinned('a'))
        .unwrap();
    let mut job = registry_job();
    job.failed_container_db = Some(Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
            .into_connection(),
    ));

    let error = job
        .pin_registry_image(output(TAG), &context)
        .await
        .expect_err("a deployment must not run an image nobody can name later");

    let message = error.to_string();
    assert!(message.contains("deployment 7"), "{message}");
    assert!(message.contains(&pinned('a')), "{message}");
    assert!(message.contains("connection lost"), "{message}");
}

#[tokio::test]
async fn the_first_worker_settles_the_digest_when_this_server_has_no_docker() {
    let (remote, asked) = worker(Ok(Some(digest('c'))), vec![pinned('c')]).await;

    let image = registry_job()
        .pin_on_worker(TAG, 0, &remote, "worker-1", &context())
        .await
        .unwrap();

    assert_eq!(image, Some(pinned('c')));
    let asked = asked.lock().unwrap();
    assert!(asked[0].starts_with("/agent/images/pull"), "{asked:?}");
}

/// An agent of an earlier release reports the first digest Docker lists,
/// which can belong to another repository serving the same image.
#[tokio::test]
async fn a_digest_the_worker_does_not_know_in_this_repository_is_not_used() {
    let (remote, _) = worker(
        Ok(Some(digest('d'))),
        vec![format!("{OTHER_REPOSITORY}@{}", digest('d'))],
    )
    .await;

    let image = registry_job()
        .pin_on_worker(TAG, 0, &remote, "worker-1", &context())
        .await
        .unwrap();

    assert_eq!(image, None);
}

#[tokio::test]
async fn an_unreachable_registry_falls_back_to_the_digest_the_worker_holds() {
    let (remote, _) = worker(Err(()), vec![pinned('e')]).await;

    let image = registry_job()
        .pin_on_worker(TAG, 0, &remote, "worker-1", &context())
        .await
        .unwrap();

    assert_eq!(image, Some(pinned('e')));
}

/// The second replica gets the digest the first one settled, so no worker is
/// asked what the tag means now.
#[tokio::test]
async fn a_digest_is_never_looked_up_again() {
    let (remote, asked) = worker(Ok(Some(digest('f'))), vec![pinned('f')]).await;

    let image = registry_job()
        .pin_on_worker(&pinned('a'), 0, &remote, "worker-1", &context())
        .await
        .unwrap();

    assert_eq!(image, None);
    assert!(asked.lock().unwrap().is_empty());
}

/// A rollback of a deployment that recorded an image but no digest must not
/// be moved to whatever the tag names today.
#[tokio::test]
async fn a_deployment_that_repeats_a_recorded_image_does_not_follow_the_tag() {
    let (remote, asked) = worker(Ok(Some(digest('f'))), vec![pinned('f')]).await;

    let image = registry_job()
        .with_expected_image_identity(ExpectedImageIdentity::RepoDigest(digest('a')))
        .pin_on_worker(TAG, 0, &remote, "worker-1", &context())
        .await
        .unwrap();

    assert_eq!(image, None);
    assert!(asked.lock().unwrap().is_empty());
}

/// The first replica could not be settled and runs from the tag, which may
/// have moved since: what a later worker finds is not what the deployment runs.
#[tokio::test]
async fn a_later_replica_does_not_settle_the_digest() {
    let (remote, asked) = worker(Ok(Some(digest('c'))), vec![pinned('c')]).await;

    let image = registry_job()
        .pin_on_worker(TAG, 1, &remote, "worker-1", &context())
        .await
        .unwrap();

    assert_eq!(image, None);
    assert!(asked.lock().unwrap().is_empty());
}
