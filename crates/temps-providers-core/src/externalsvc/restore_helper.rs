// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Identity and fencing for short-lived restore helper containers.
//!
//! Every engine's restore path launches one-shot helper containers (a WAL-G
//! fetcher, a datadir swapper, a `mongorestore` sidecar, ...) that run
//! independently of the Temps process. When Temps restarts mid-restore the
//! helper keeps writing into the target's volume while the restore run row
//! still says `running`. Before startup reconciliation releases the
//! "one active in-place restore per service" constraint it must make sure no
//! such helper is still alive, otherwise a second restore could race the
//! surviving one on the same data directory.
//!
//! Helpers created by this binary carry two labels:
//!
//! - `sh.temps.kind=restore-helper`
//! - `sh.temps.restore.target=<target container name>`
//!
//! Helpers created by older binaries carry no labels, so the fence also
//! recognises the legacy names that embed the target container name
//! (`<target>-restore-helper`, `<target>-restore-helper-<suffix>`,
//! `<target>-walg-restore-<uuid>`).
//!
//! A restore may also stage the backup in a scratch Docker volume of its own
//! (an HA PostgreSQL cluster restore recovers the backup there before it
//! touches the cluster). Such a volume holds a full copy of the database and
//! is removed when the restore returns; a restart in between would leave it
//! on disk. It carries `sh.temps.kind=restore-scratch` and the same target
//! label, and the fence removes it once the helpers that used it are gone.

use std::collections::HashMap;

use bollard::query_parameters::{
    ListContainersOptionsBuilder, ListVolumesOptionsBuilder, RemoveContainerOptions,
    RemoveContainerOptionsBuilder, RemoveVolumeOptions, StopContainerOptions,
};
use bollard::Docker;
use tracing::{info, warn};

/// Label key identifying the container's role.
pub const KIND_LABEL: &str = "sh.temps.kind";
/// Value of [`KIND_LABEL`] for restore helpers.
pub const RESTORE_HELPER_KIND: &str = "restore-helper";
/// Label key naming the service container a helper restores into.
pub const RESTORE_TARGET_LABEL: &str = "sh.temps.restore.target";
/// Value of [`KIND_LABEL`] for a scratch volume a restore stages data in.
pub const RESTORE_SCRATCH_KIND: &str = "restore-scratch";

/// Seconds Docker waits after SIGTERM before SIGKILL when fencing a helper.
const FENCE_STOP_TIMEOUT_SECS: i32 = 30;

/// Labels to attach to every restore helper container.
pub fn restore_helper_labels(target_container: &str) -> HashMap<String, String> {
    temps_workload::labels::pinned(HashMap::from([
        (KIND_LABEL.to_string(), RESTORE_HELPER_KIND.to_string()),
        (
            RESTORE_TARGET_LABEL.to_string(),
            target_container.to_string(),
        ),
    ]))
}

/// Labels to attach to a scratch volume a restore into `target_container`
/// stages data in, so [`fence_restore_helpers`] can remove it after a
/// restart. Only ever put on a volume the restore created for itself: the
/// fence deletes whatever carries them.
pub fn restore_scratch_volume_labels(target_container: &str) -> HashMap<String, String> {
    HashMap::from([
        (KIND_LABEL.to_string(), RESTORE_SCRATCH_KIND.to_string()),
        (
            RESTORE_TARGET_LABEL.to_string(),
            target_container.to_string(),
        ),
    ])
}

/// Whether `name` (without Docker's leading `/`) is a helper that an older
/// binary created for `target_container`, before helpers were labelled.
pub fn is_legacy_restore_helper_name(target_container: &str, name: &str) -> bool {
    let name = name.trim_start_matches('/');
    let Some(rest) = name.strip_prefix(target_container) else {
        return false;
    };
    rest == "-restore-helper"
        || rest.starts_with("-restore-helper-")
        || rest.starts_with("-walg-restore-")
}

/// What the fence found and did for one target container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreFenceReport {
    /// Helper containers that were still running and have been stopped.
    pub stopped: Vec<String>,
    /// Exited helper containers that were removed.
    pub removed: Vec<String>,
    /// Scratch volumes an interrupted restore staged data in, now removed.
    pub removed_volumes: Vec<String>,
}

impl RestoreFenceReport {
    pub fn is_empty(&self) -> bool {
        self.stopped.is_empty() && self.removed.is_empty() && self.removed_volumes.is_empty()
    }
}

/// Error raised when a helper could not be fenced. The restore run that owns
/// it must stay active so a second restore cannot race it.
#[derive(Debug, thiserror::Error)]
pub enum RestoreFenceError {
    #[error("Failed to list restore helper containers for '{target_container}': {reason}")]
    List {
        target_container: String,
        reason: String,
    },
    #[error(
        "Failed to stop surviving restore helper '{helper}' for '{target_container}': {reason}"
    )]
    Stop {
        target_container: String,
        helper: String,
        reason: String,
    },
    #[error(
        "Could not resolve the container of {service_type} service '{service_name}' to fence \
         its restore helpers: {reason}"
    )]
    Resolve {
        service_name: String,
        service_type: String,
        reason: String,
    },
}

/// Stop and remove every restore helper that targets `target_container`,
/// then remove the scratch volumes restores into it staged data in.
///
/// Running helpers are stopped first (the caller is reconciling a restore
/// whose owning process is gone, so the helper's work can no longer be
/// observed or verified). A helper that cannot be stopped is an error;
/// failing to *remove* an already-stopped helper, or a scratch volume, is
/// only logged, because neither can touch the target's data any more. Only
/// volumes labelled with [`restore_scratch_volume_labels`] for this target
/// are removed; the target's own data volume never carries them.
pub async fn fence_restore_helpers(
    docker: &Docker,
    target_container: &str,
) -> Result<RestoreFenceReport, RestoreFenceError> {
    let list = |filters: HashMap<String, Vec<String>>| {
        docker.list_containers(Some(
            ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
    };

    let labelled = list(HashMap::from([(
        "label".to_string(),
        vec![format!("{}={}", RESTORE_TARGET_LABEL, target_container)],
    )]))
    .await
    .map_err(|e| RestoreFenceError::List {
        target_container: target_container.to_string(),
        reason: e.to_string(),
    })?;
    // Docker's `name` filter is a substring match; the exact legacy shapes
    // are checked below.
    let by_name = list(HashMap::from([(
        "name".to_string(),
        vec![target_container.to_string()],
    )]))
    .await
    .map_err(|e| RestoreFenceError::List {
        target_container: target_container.to_string(),
        reason: e.to_string(),
    })?;

    let mut helpers: Vec<(String, bool)> = Vec::new();
    for container in labelled.into_iter().chain(by_name) {
        let names = container.names.clone().unwrap_or_default();
        let labelled_for_target = container
            .labels
            .as_ref()
            .and_then(|labels| labels.get(RESTORE_TARGET_LABEL))
            .is_some_and(|target| target == target_container);
        let legacy = names
            .iter()
            .any(|name| is_legacy_restore_helper_name(target_container, name));
        if !labelled_for_target && !legacy {
            continue;
        }
        let Some(id) = container.id.clone() else {
            continue;
        };
        if helpers.iter().any(|(seen, _)| seen == &id) {
            continue;
        }
        let running = matches!(
            container.state,
            Some(bollard::models::ContainerSummaryStateEnum::RUNNING)
                | Some(bollard::models::ContainerSummaryStateEnum::RESTARTING)
                | Some(bollard::models::ContainerSummaryStateEnum::PAUSED)
        );
        helpers.push((id, running));
    }

    let mut report = RestoreFenceReport::default();
    for (id, running) in helpers {
        if running {
            docker
                .stop_container(
                    &id,
                    Some(StopContainerOptions {
                        t: Some(FENCE_STOP_TIMEOUT_SECS),
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|e| RestoreFenceError::Stop {
                    target_container: target_container.to_string(),
                    helper: id.clone(),
                    reason: e.to_string(),
                })?;
            info!(
                target_container,
                helper = %id,
                "stopped surviving restore helper left by an interrupted restore"
            );
            report.stopped.push(id.clone());
        }
        match docker
            .remove_container(
                &id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
        {
            Ok(()) => {
                if !running {
                    report.removed.push(id);
                }
            }
            Err(e) => warn!(
                target_container,
                helper = %id,
                "restore helper is stopped but could not be removed: {}",
                e
            ),
        }
    }
    report.removed_volumes = remove_restore_scratch_volumes(docker, target_container).await;
    Ok(report)
}

/// Remove every scratch volume labelled for `target_container`. Returns the
/// names removed. A volume that cannot be listed or removed is logged and
/// left, since it holds a copy of a backup and no longer the service's data;
/// it is retried by the next restore into the same target, which calls this
/// before it stages (one destructive restore runs per target at a time, so
/// no scratch volume of a live restore can be selected), and by the next
/// startup that reconciles an interrupted restore of it.
pub async fn remove_restore_scratch_volumes(
    docker: &Docker,
    target_container: &str,
) -> Vec<String> {
    let filters = HashMap::from([(
        "label".to_string(),
        vec![
            format!("{KIND_LABEL}={RESTORE_SCRATCH_KIND}"),
            format!("{RESTORE_TARGET_LABEL}={target_container}"),
        ],
    )]);
    let volumes = match docker
        .list_volumes(Some(
            ListVolumesOptionsBuilder::new().filters(&filters).build(),
        ))
        .await
    {
        Ok(list) => list.volumes.unwrap_or_default(),
        Err(e) => {
            warn!(
                target_container,
                "could not list restore scratch volumes to remove: {}", e
            );
            return Vec::new();
        }
    };
    let mut removed = Vec::new();
    for volume in volumes {
        // The daemon applied both label filters; check again so a daemon
        // that ignored one can never make this delete a foreign volume.
        let labels = &volume.labels;
        if labels.get(KIND_LABEL).map(String::as_str) != Some(RESTORE_SCRATCH_KIND)
            || labels.get(RESTORE_TARGET_LABEL).map(String::as_str) != Some(target_container)
        {
            continue;
        }
        match docker
            .remove_volume(&volume.name, Some(RemoveVolumeOptions { force: true }))
            .await
        {
            Ok(()) => {
                info!(
                    target_container,
                    volume = %volume.name,
                    "removed scratch volume left by an interrupted restore"
                );
                removed.push(volume.name);
            }
            Err(e) => warn!(
                target_container,
                volume = %volume.name,
                "could not remove scratch volume left by an interrupted restore: {}",
                e
            ),
        }
    }
    removed
}

/// How to remove a one-shot helper container. `v` takes along the anonymous
/// volumes its image declares: the `mongo` and `postgres` images both have a
/// `VOLUME`, so without it every run leaves one behind that nothing owns.
/// Docker keeps named volumes whatever this says, so a service's data is safe.
pub fn helper_container_removal() -> RemoveContainerOptions {
    RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many of `volumes` still exist. Only ever asked about volumes the
    /// calling test created, so other work on the daemon cannot change it.
    async fn surviving_volumes(docker: &Docker, volumes: &[&str]) -> usize {
        let mut surviving = 0;
        for volume in volumes {
            if docker.inspect_volume(volume).await.is_ok() {
                surviving += 1;
            }
        }
        surviving
    }

    #[tokio::test]
    async fn helper_removal_takes_anonymous_volumes_and_keeps_named_ones() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker unavailable, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker daemon not responding, skipping");
            return;
        }
        crate::utils::pull_image_with_retry(&docker, "busybox:latest", None)
            .await
            .unwrap();

        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let helper = format!("temps-helper-removal-test-{suffix}");
        let named = format!("temps-helper-removal-test-{suffix}");
        docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&helper)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some("busybox:latest".to_string()),
                    // As an image's `VOLUME` does: Docker makes up the name.
                    volumes: Some(vec!["/anonymous".to_string()]),
                    host_config: Some(bollard::models::HostConfig {
                        binds: Some(vec![format!("{named}:/named")]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mounts = docker
            .inspect_container(
                &helper,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .unwrap()
            .mounts
            .unwrap_or_default();
        let anonymous = mounts
            .iter()
            .find(|mount| mount.destination.as_deref() == Some("/anonymous"))
            .and_then(|mount| mount.name.clone())
            .expect("the container has an anonymous volume");
        let volumes = [anonymous.as_str(), named.as_str()];
        let before = surviving_volumes(&docker, &volumes).await;

        let removed = docker
            .remove_container(&helper, Some(helper_container_removal()))
            .await;

        let after = surviving_volumes(&docker, &volumes).await;
        let anonymous_survived = docker.inspect_volume(&anonymous).await.is_ok();
        // Only what this test created, whatever the assertions below decide.
        if removed.is_err() {
            let _ = docker
                .remove_container(
                    &helper,
                    Some(RemoveContainerOptions {
                        force: true,
                        v: true,
                        ..Default::default()
                    }),
                )
                .await;
        }
        for volume in volumes {
            let _ = docker
                .remove_volume(
                    volume,
                    None::<bollard::query_parameters::RemoveVolumeOptions>,
                )
                .await;
        }

        removed.unwrap();
        assert_eq!(before, 2, "the helper starts with both of its volumes");
        assert!(!anonymous_survived, "the anonymous volume must go with it");
        assert_eq!(after, 1, "the named volume must survive");
    }

    /// A helper runs the service's own image, whose labels Docker would
    /// otherwise copy to it.
    #[test]
    fn a_helper_takes_no_identity_from_its_image() {
        let labels = restore_helper_labels("postgres-orders");
        assert_eq!(labels[KIND_LABEL], RESTORE_HELPER_KIND);
        for key in temps_workload::labels::IDENTITY {
            assert!(labels.contains_key(key), "{key}");
        }
    }

    #[test]
    fn labels_name_the_target_container() {
        let labels = restore_helper_labels("postgres-orders");
        assert_eq!(
            labels.get(KIND_LABEL).map(String::as_str),
            Some("restore-helper")
        );
        assert_eq!(
            labels.get(RESTORE_TARGET_LABEL).map(String::as_str),
            Some("postgres-orders")
        );
    }

    #[test]
    fn legacy_names_match_only_their_target() {
        assert!(is_legacy_restore_helper_name(
            "postgres-orders",
            "/postgres-orders-restore-helper"
        ));
        assert!(is_legacy_restore_helper_name(
            "redis-cache",
            "redis-cache-restore-helper-1a2b3c4d"
        ));
        assert!(is_legacy_restore_helper_name(
            "mariadb-shop",
            "/mariadb-shop-walg-restore-0f1e2d3c"
        ));
        // The service container itself is never a helper.
        assert!(!is_legacy_restore_helper_name(
            "postgres-orders",
            "/postgres-orders"
        ));
        // A service whose name extends the target's is a different target.
        assert!(!is_legacy_restore_helper_name(
            "postgres-orders",
            "/postgres-orders-eu-restore-helper"
        ));
        assert!(!is_legacy_restore_helper_name(
            "postgres-orders",
            "/temps-redis-rdb-restore-1234"
        ));
    }

    #[tokio::test]
    async fn fence_stops_running_helpers_and_spares_the_service() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let image = "busybox:latest";
        if crate::utils::pull_image_with_retry(&docker, image, None)
            .await
            .is_err()
        {
            println!("Could not pull {image}, skipping");
            return;
        }
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let target = format!("temps-fence-target-{}", &suffix[..8]);
        let create = |name: String, labels: HashMap<String, String>| {
            let docker = docker.clone();
            async move {
                docker
                    .create_container(
                        Some(
                            bollard::query_parameters::CreateContainerOptionsBuilder::new()
                                .name(&name)
                                .build(),
                        ),
                        bollard::models::ContainerCreateBody {
                            image: Some(image.to_string()),
                            cmd: Some(vec!["sleep".into(), "300".into()]),
                            labels: Some(labels),
                            ..Default::default()
                        },
                    )
                    .await
                    .map(|c| c.id)
            }
        };
        let service = create(target.clone(), HashMap::new()).await;
        let labelled = create(
            format!("temps-fence-helper-{}", &suffix[..8]),
            restore_helper_labels(&target),
        )
        .await;
        let legacy = create(format!("{}-restore-helper", target), HashMap::new()).await;
        let (Ok(service), Ok(labelled), Ok(legacy)) = (service, labelled, legacy) else {
            println!("Could not create fence test containers, skipping");
            return;
        };
        for id in [&service, &labelled, &legacy] {
            let _ = docker
                .start_container(id, None::<bollard::query_parameters::StartContainerOptions>)
                .await;
        }

        let report = fence_restore_helpers(&docker, &target).await;

        let service_running = docker
            .inspect_container(
                &service,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .ok()
            .and_then(|c| c.state)
            .and_then(|s| s.running);
        let mut helpers_left = Vec::new();
        for id in [&labelled, &legacy] {
            if docker
                .inspect_container(
                    id,
                    None::<bollard::query_parameters::InspectContainerOptions>,
                )
                .await
                .is_ok()
            {
                helpers_left.push(id.to_string());
                let _ = docker
                    .remove_container(
                        id,
                        Some(RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await;
            }
        }
        let _ = docker
            .remove_container(
                &service,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        let report = report.expect("fence should succeed against a reachable daemon");
        assert_eq!(report.stopped.len(), 2, "both helpers were running");
        assert_eq!(service_running, Some(true), "service must not be fenced");
        assert!(helpers_left.is_empty(), "helpers must be removed");
    }

    #[tokio::test]
    async fn fence_removes_only_the_targets_scratch_volumes() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let target = format!("temps-fence-scratch-target-{suffix}");
        let neighbour = format!("temps-fence-scratch-neighbour-{suffix}");
        let create = |name: String, labels: HashMap<String, String>| {
            let docker = docker.clone();
            async move {
                docker
                    .create_volume(bollard::models::VolumeCreateRequest {
                        name: Some(name.clone()),
                        labels: Some(labels),
                        ..Default::default()
                    })
                    .await
                    .map(|_| name)
            }
        };
        // Docker answered: from here on a failure is the test's. Every volume
        // created so far is removed before a setup error fails it.
        let specs = [
            // The interrupted restore's scratch copy: must go.
            (
                format!("temps-fence-scratch-{suffix}"),
                restore_scratch_volume_labels(&target),
            ),
            // Another service's scratch copy, whose restore may still run.
            (
                format!("temps-fence-scratch-other-{suffix}"),
                restore_scratch_volume_labels(&neighbour),
            ),
            // The target's own data volume, which carries no scratch label.
            (format!("{target}_data"), HashMap::new()),
            // A volume labelled for the target but as a helper, not as scratch.
            (
                format!("temps-fence-scratch-helper-{suffix}"),
                restore_helper_labels(&target),
            ),
        ];
        let mut created: Vec<String> = Vec::new();
        for (name, labels) in specs {
            match create(name.clone(), labels).await {
                Ok(name) => created.push(name),
                Err(error) => {
                    for volume in &created {
                        let _ = docker
                            .remove_volume(volume, Some(RemoveVolumeOptions { force: true }))
                            .await;
                    }
                    panic!("could not create fence test volume '{name}': {error}");
                }
            }
        }
        let [scratch, neighbours_scratch, data, helper_labelled] =
            <[String; 4]>::try_from(created).expect("four volumes were created");

        let report = fence_restore_helpers(&docker, &target).await;

        let mut surviving = Vec::new();
        for volume in [&scratch, &neighbours_scratch, &data, &helper_labelled] {
            if docker.inspect_volume(volume).await.is_ok() {
                surviving.push(volume.clone());
            }
            // Only what this test created, whatever the assertions decide.
            let _ = docker
                .remove_volume(volume, Some(RemoveVolumeOptions { force: true }))
                .await;
        }

        let report = report.expect("fence should succeed against a reachable daemon");
        assert_eq!(report.removed_volumes, vec![scratch.clone()]);
        assert_eq!(
            surviving,
            vec![neighbours_scratch, data, helper_labelled],
            "only the target's scratch volume is removed"
        );
    }

    /// What a restore runs before it stages (`restore_postgres_cluster`): a
    /// helper an earlier restore stopped but could not remove still mounts
    /// its scratch volume, which Docker then refuses to remove. The fence
    /// removes the helper first, so the volume goes too.
    #[tokio::test]
    async fn fence_removes_a_stopped_helper_before_the_scratch_volume_it_holds() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker not available, skipping");
            return;
        };
        if docker.ping().await.is_err() {
            println!("Docker not available, skipping");
            return;
        }
        let image = "busybox:latest";
        if crate::utils::pull_image_with_retry(&docker, image, None)
            .await
            .is_err()
        {
            println!("Could not pull {image}, skipping");
            return;
        }
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let target = format!("temps-fence-held-target-{suffix}");
        let scratch = format!("temps-fence-held-scratch-{suffix}");
        let helper = format!("temps-fence-held-helper-{suffix}");
        let remove_all = || async {
            let _ = docker
                .remove_container(
                    &helper,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            let _ = docker
                .remove_volume(&scratch, Some(RemoveVolumeOptions { force: true }))
                .await;
        };
        // Docker answered: from here on a failure is the test's, after
        // removing what was created.
        let setup = async {
            docker
                .create_volume(bollard::models::VolumeCreateRequest {
                    name: Some(scratch.clone()),
                    labels: Some(restore_scratch_volume_labels(&target)),
                    ..Default::default()
                })
                .await?;
            // Created and never started: a stopped container mounting it.
            docker
                .create_container(
                    Some(
                        bollard::query_parameters::CreateContainerOptionsBuilder::new()
                            .name(&helper)
                            .build(),
                    ),
                    bollard::models::ContainerCreateBody {
                        image: Some(image.to_string()),
                        cmd: Some(vec!["true".into()]),
                        labels: Some(restore_helper_labels(&target)),
                        host_config: Some(bollard::models::HostConfig {
                            binds: Some(vec![format!("{scratch}:/scratch")]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await?;
            Ok::<(), bollard::errors::Error>(())
        };
        if let Err(error) = setup.await {
            remove_all().await;
            panic!("could not set up the held scratch volume: {error}");
        }
        let held = docker
            .remove_volume(&scratch, None::<RemoveVolumeOptions>)
            .await;
        let report = fence_restore_helpers(&docker, &target).await;
        let helper_left = docker
            .inspect_container(
                &helper,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .is_ok();
        let volume_left = docker.inspect_volume(&scratch).await.is_ok();
        remove_all().await;

        assert!(held.is_err(), "Docker keeps a volume a container mounts");
        let report = report.expect("fence should succeed against a reachable daemon");
        assert_eq!(report.removed_volumes, vec![scratch.clone()], "{report:?}");
        assert!(!helper_left, "the stopped helper is removed");
        assert!(!volume_left, "then its scratch volume");
    }
}
