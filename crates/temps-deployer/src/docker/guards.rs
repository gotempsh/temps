// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Drop guards that clean up probe execs and helper containers on every
//! exit path, including cancellation.

use crate::BuilderError;
use bollard::{
    query_parameters::{RemoveContainerOptions, StopContainerOptions},
    Docker,
};
use std::sync::Arc;
use tracing::{error, warn};

/// Own a possibly running deployment probe across cancellation and error paths.
/// Docker cannot kill only an exec, so cleanup stops its immutable candidate ID.
pub(super) struct ProbeExecCleanup {
    docker: Arc<Docker>,
    container_id: String,
    armed: bool,
}

impl ProbeExecCleanup {
    pub(super) fn new(docker: Arc<Docker>, container_id: String) -> Self {
        Self {
            docker,
            container_id,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProbeExecCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let docker = self.docker.clone();
        let container_id = self.container_id.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(
                container_id,
                "Probe cleanup could not start because the async runtime stopped"
            );
            return;
        };
        runtime.spawn(async move {
            // Bound both request duration and retries. No container restart is
            // ever issued, even if retention has already stopped this candidate.
            for attempt in 0..3 {
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    docker.stop_container(
                        &container_id,
                        Some(StopContainerOptions {
                            t: Some(0),
                            ..Default::default()
                        }),
                    ),
                )
                .await;
                if matches!(
                    result,
                    Ok(Ok(()))
                        | Ok(Err(bollard::errors::Error::DockerResponseServerError {
                            status_code: 304 | 404,
                            ..
                        }))
                ) {
                    return;
                }
                warn!(
                    container_id,
                    attempt = attempt + 1,
                    "Probe candidate stop could not be confirmed"
                );
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * (1 << attempt)))
                        .await;
                }
            }
            error!(
                container_id,
                "Probe candidate cleanup exhausted its bounded stop retries"
            );
        });
    }
}

pub(super) struct DockerContainerCleanupGuard {
    docker: Arc<Docker>,
    pub(super) container_id: String,
    image_name: String,
    source_path: String,
    armed: bool,
}

impl DockerContainerCleanupGuard {
    pub(super) fn new(
        docker: Arc<Docker>,
        container_id: String,
        image_name: &str,
        source_path: &str,
    ) -> Self {
        Self {
            docker,
            container_id,
            image_name: image_name.to_string(),
            source_path: source_path.to_string(),
            armed: true,
        }
    }

    pub(super) async fn cleanup(&mut self) -> Result<(), String> {
        self.docker
            .remove_container(
                &self.container_id,
                Some(RemoveContainerOptions {
                    force: true,
                    // The daemon creates an anonymous volume for each
                    // `VOLUME` of the image at create time; without this
                    // every extraction would leave them behind.
                    v: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|error| error.to_string())?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for DockerContainerCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let docker = self.docker.clone();
        let container_id = self.container_id.clone();
        let image_name = self.image_name.clone();
        let source_path = self.source_path.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            error!(
                container_id,
                image_name,
                source_path,
                "Could not schedule cancellation cleanup for Docker extraction container: no Tokio runtime"
            );
            return;
        };
        runtime.spawn(async move {
            if let Err(error) = docker
                .remove_container(
                    &container_id,
                    Some(RemoveContainerOptions {
                        force: true,
                        v: true,
                        ..Default::default()
                    }),
                )
                .await
            {
                error!(
                    container_id,
                    image_name,
                    source_path,
                    reason = %error,
                    "Failed to remove Docker extraction container during cancellation cleanup"
                );
            }
        });
    }
}

pub(super) fn combine_extraction_and_cleanup(
    operation: Result<(), BuilderError>,
    cleanup: Result<(), String>,
    container_id: &str,
    image_name: &str,
    source_path: &str,
) -> Result<(), BuilderError> {
    match (operation, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(operation_error), Ok(())) => Err(operation_error),
        (Ok(()), Err(cleanup_error)) => Err(BuilderError::Other(format!(
            "Static extraction completed for image '{image_name}' path '{source_path}', but failed to remove temporary Docker container '{container_id}': {cleanup_error}"
        ))),
        (Err(operation_error), Err(cleanup_error)) => Err(BuilderError::Other(format!(
            "Static extraction failed for image '{image_name}' path '{source_path}': {operation_error}; additionally failed to remove temporary Docker container '{container_id}': {cleanup_error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_and_cleanup_errors_preserve_both_causes() {
        let result = combine_extraction_and_cleanup(
            Err(BuilderError::InvalidContext("unsafe archive".to_string())),
            Err("daemon unavailable".to_string()),
            "container-1",
            "image-1",
            "/app/dist",
        )
        .expect_err("operation and cleanup failures must be reported");
        let message = result.to_string();
        assert!(message.contains("unsafe archive"));
        assert!(message.contains("daemon unavailable"));
        assert!(message.contains("container-1"));
    }

    /// A never-started extraction container with an anonymous volume (what
    /// an image's `VOLUME` gives it), plus that volume's name.
    async fn extraction_container_with_a_volume(docker: &Docker) -> (String, String) {
        let created = docker
            .create_container(
                None::<bollard::query_parameters::CreateContainerOptions>,
                bollard::models::ContainerCreateBody {
                    image: Some("alpine:latest".to_string()),
                    cmd: Some(vec!["true".to_string()]),
                    volumes: Some(vec!["/data".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .expect("create the extraction container");
        let inspected = docker
            .inspect_container(&created.id, None)
            .await
            .expect("inspect the extraction container");
        let volume = inspected
            .mounts
            .unwrap_or_default()
            .into_iter()
            .find_map(|mount| mount.name)
            .expect("the container has an anonymous volume");
        (created.id, volume)
    }

    /// Whether `volume` is gone, waiting up to ten seconds for a cleanup
    /// that runs in the background.
    async fn volume_removed(docker: &Docker, volume: &str) -> bool {
        for _ in 0..50 {
            match docker.inspect_volume(volume).await {
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => return true,
                // Only "not found" proves removal; any other failure would
                // let the assertion pass without checking anything.
                Err(error) => panic!("inspect volume {volume}: {error}"),
                Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
            }
        }
        false
    }

    /// Both the normal cleanup and the cancellation cleanup remove the
    /// anonymous volumes with the container. Only the volume this test
    /// created is checked, so other activity on the daemon cannot affect it.
    #[tokio::test]
    async fn extraction_cleanup_removes_the_containers_anonymous_volumes() {
        if crate::docker::test_support::create_test_docker_runtime()
            .await
            .is_err()
        {
            println!("Docker or alpine:latest is unavailable, skipping");
            return;
        }
        let docker = Arc::new(Docker::connect_with_local_defaults().expect("local Docker client"));

        let (container, volume) = extraction_container_with_a_volume(&docker).await;
        let mut guard =
            DockerContainerCleanupGuard::new(docker.clone(), container, "alpine:latest", "/data");
        guard
            .cleanup()
            .await
            .expect("remove the extraction container");
        assert!(
            volume_removed(&docker, &volume).await,
            "cleanup left the anonymous volume {volume} behind"
        );

        let (container, volume) = extraction_container_with_a_volume(&docker).await;
        drop(DockerContainerCleanupGuard::new(
            docker.clone(),
            container,
            "alpine:latest",
            "/data",
        ));
        assert!(
            volume_removed(&docker, &volume).await,
            "cancellation cleanup left the anonymous volume {volume} behind"
        );
    }

    #[test]
    fn cleanup_failure_turns_successful_extraction_into_error() {
        let result = combine_extraction_and_cleanup(
            Ok(()),
            Err("permission denied".to_string()),
            "container-2",
            "image-2",
            "/public",
        );
        assert!(matches!(result, Err(BuilderError::Other(message)) if
            message.contains("permission denied") && message.contains("container-2")));
    }
}

/// Own what a deployment's create makes until `deploy_container` returns
/// it: the host directory its file secrets were written to, from before the
/// create call, and the container once Docker answers with its ID. A deploy
/// cancelled in between (during the create, secret delivery, a network attach
/// or the start) leaves no record of either anywhere, so this deletes the
/// secrets directory at once (no runtime needed), forgets the container's
/// runtime receipt, and removes the container with its anonymous volumes
/// (and any secrets already extracted into them).
pub(super) struct CreatedContainerCleanup {
    docker: Arc<Docker>,
    container_id: Option<String>,
    secrets_dir: Option<std::path::PathBuf>,
    armed: bool,
}

impl CreatedContainerCleanup {
    pub(super) fn new(docker: Arc<Docker>, secrets_dir: Option<std::path::PathBuf>) -> Self {
        Self {
            docker,
            container_id: None,
            secrets_dir,
            armed: true,
        }
    }

    /// Docker created the container: a cancel from here on removes it too.
    pub(super) fn created(&mut self, container_id: &str) {
        self.container_id = Some(container_id.to_string());
    }

    /// The container was handed to the caller, or removed on an error path.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreatedContainerCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(dir) = self.secrets_dir.take() {
            if dir.exists() {
                if let Err(error) = std::fs::remove_dir_all(&dir) {
                    warn!(
                        dir = %dir.display(),
                        %error,
                        "Could not delete the secrets of a cancelled deployment; delete {} by hand",
                        dir.display()
                    );
                }
            }
        }
        let Some(container_id) = self.container_id.take() else {
            return;
        };
        crate::runtime_health::forget_creation(&crate::runtime_health::data_root(), &container_id);
        let docker = self.docker.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(
                container_id,
                "A cancelled deployment left container {container_id} and no runtime is left to \
                 remove it; remove it with `docker rm -f --volumes {container_id}`"
            );
            return;
        };
        runtime.spawn(async move {
            let removed = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                docker.remove_container(
                    &container_id,
                    Some(RemoveContainerOptions {
                        force: true,
                        v: true,
                        ..Default::default()
                    }),
                ),
            )
            .await;
            match removed {
                Ok(Ok(()))
                | Ok(Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                })) => {}
                Ok(Err(error)) => warn!(
                    container_id,
                    %error,
                    "Could not remove the container of a cancelled deployment; remove it with \
                     `docker rm -f --volumes {container_id}`"
                ),
                Err(_) => warn!(
                    container_id,
                    "Removing the container of a cancelled deployment timed out; remove it with \
                     `docker rm -f --volumes {container_id}`"
                ),
            }
        });
    }
}

#[cfg(test)]
mod created_container_tests {
    use super::*;

    #[tokio::test]
    async fn a_deploy_dropped_after_create_removes_its_container() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/created-1",
            204,
            serde_json::Value::Null,
        );

        let mut guard = CreatedContainerCleanup::new(Arc::new(fake.docker()), None);
        guard.created("created-1");
        drop(guard);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !fake
            .calls()
            .iter()
            .any(|call| call.method == "DELETE" && call.path == "/containers/created-1")
        {
            assert!(tokio::time::Instant::now() < deadline, "{:?}", fake.calls());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_returned_container_is_kept() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();

        let secrets = tempfile::tempdir().unwrap();
        let mut guard = CreatedContainerCleanup::new(
            Arc::new(fake.docker()),
            Some(secrets.path().to_path_buf()),
        );
        guard.created("kept");
        guard.disarm();
        drop(guard);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        assert!(
            secrets.path().exists(),
            "a returned container keeps its secrets"
        );
    }

    /// Cancelled while attaching networks, after the create and the secret
    /// files: the host-side plaintext secrets go with the container.
    #[tokio::test]
    async fn a_cancelled_deploy_deletes_its_host_secrets() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let secrets = root.path().join("app-1");
        std::fs::create_dir(&secrets).unwrap();
        std::fs::write(secrets.join("API_TOKEN"), "v").unwrap();

        let mut guard =
            CreatedContainerCleanup::new(Arc::new(fake.docker()), Some(secrets.clone()));
        guard.created("created-2");
        drop(guard);

        assert!(!secrets.exists(), "the secrets were deleted at once");
    }

    /// Cancelled before Docker answered the create: no container ID is
    /// known, and the secrets written for it are still deleted.
    #[tokio::test]
    async fn a_deploy_cancelled_during_create_deletes_its_host_secrets() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let secrets = root.path().join("app-2");
        std::fs::create_dir(&secrets).unwrap();

        drop(CreatedContainerCleanup::new(
            Arc::new(fake.docker()),
            Some(secrets.clone()),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(!secrets.exists());
        assert!(
            fake.calls().is_empty(),
            "no container to remove: {:?}",
            fake.calls()
        );
    }
}
