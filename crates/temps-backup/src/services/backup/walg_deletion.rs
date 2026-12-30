// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting WAL-G backups, target validation, repository identity and the
//! helper container that runs `wal-g delete`.

use super::*;

/// Owns one uniquely named, labelled cleanup helper before creation starts.
/// The create task retains this guard even if its caller is cancelled.
pub(super) struct OwnedWalgHelper {
    docker: bollard::Docker,
    name: String,
    backup_id: String,
    id: Option<String>,
    armed: bool,
}

impl Drop for OwnedWalgHelper {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let docker = self.docker.clone();
        let name = self.name.clone();
        let backup_id = self.backup_id.clone();
        let known_id = self.id.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let cleanup = async {
                    let id = match known_id {
                        Some(id) => id,
                        None => {
                            let container = match docker.inspect_container(&name, None::<bollard::query_parameters::InspectContainerOptions>).await {
                                Ok(container) => container,
                                Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => return Ok(()),
                                Err(error) => return Err(error),
                            };
                            // A name lookup after an ambiguous create failure
                            // may remove only this request's labelled helper.
                            let owned = container.config.as_ref()
                                .and_then(|config| config.labels.as_ref())
                                .and_then(|labels| labels.get("temps.backup_cleanup_id"))
                                == Some(&backup_id);
                            if !owned {
                                warn!(helper_name = %name, "Refusing to remove an unowned WAL-G helper name");
                                return Ok(());
                            }
                            let Some(id) = container.id else { return Ok(()) };
                            id
                        }
                    };
                    docker.remove_container(&id, Some(bollard::query_parameters::RemoveContainerOptions {
                        force: true, v: true, ..Default::default()
                    })).await
                };
                match time::timeout(std::time::Duration::from_secs(10), cleanup).await {
                    Ok(Ok(())) | Ok(Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. })) => {}
                    Ok(Err(error)) => warn!(helper_name = %name, %error, "WAL-G helper removal failed; inspect this labelled helper before retrying cleanup"),
                    Err(error) => warn!(helper_name = %name, %error, "WAL-G helper removal timed out; inspect this labelled helper before retrying cleanup"),
                }
            });
        }
    }
}

pub(super) async fn create_owned_walg_helper(
    docker: bollard::Docker,
    name: String,
    backup_id: String,
    config: bollard::models::ContainerCreateBody,
) -> Result<(String, OwnedWalgHelper), BackupError> {
    match docker
        .inspect_container(
            &name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        Ok(_) => {
            return Err(BackupError::Validation(format!(
                "Refusing to reuse existing WAL-G helper '{name}'"
            )))
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {}
        Err(error) => {
            return Err(BackupError::ExternalService(format!(
                "Failed to check new WAL-G helper '{name}': {error}"
            )))
        }
    }
    // Do not cancel an in-flight Docker create merely because the enclosing
    // deletion deadline expires. Docker may already have committed creation.
    // When this task finishes after its receiver disappeared, its owned guard
    // is dropped and removes the helper even if it was never started.
    tokio::spawn(async move {
        let mut owner = OwnedWalgHelper {
            docker: docker.clone(),
            name: name.clone(),
            backup_id,
            id: None,
            armed: true,
        };
        let created = docker
            .create_container(
                Some(bollard::query_parameters::CreateContainerOptions {
                    name: Some(name.clone()),
                    ..Default::default()
                }),
                config,
            )
            .await
            .map_err(|error| {
                if matches!(
                    error,
                    bollard::errors::Error::DockerResponseServerError {
                        status_code: 409,
                        ..
                    }
                ) {
                    owner.armed = false;
                }
                BackupError::ExternalService(format!(
                    "Failed to create WAL-G helper '{name}': {error}"
                ))
            })?;
        owner.id = Some(created.id.clone());
        Ok::<_, BackupError>((created.id, owner))
    })
    .await
    .map_err(|error| {
        BackupError::ExternalService(format!("WAL-G helper creation task failed: {error}"))
    })?
}

/// Backup provenance is retained independently of the live service. Require
/// agreement across every retained child before choosing an orphan repository.
fn retained_walg_service_identity(
    children: &[temps_entities::external_service_backups::Model],
    service_id: i32,
    backup_id: &str,
) -> Result<(String, String), BackupError> {
    let mut identity = None;
    for child in children {
        if child.service_id != service_id {
            return Err(BackupError::Validation(format!("Backup {backup_id} has inconsistent retained service identity; refusing orphan deletion")));
        }
        let candidate = child.service_name_snapshot.as_deref()
            .filter(|name| !name.is_empty())
            .zip(child.service_type_snapshot.as_deref().filter(|kind| !kind.is_empty()))
            .ok_or_else(|| BackupError::Validation(format!("Backup {backup_id} has no retained service provenance. Its repository cannot be safely deleted after service {service_id} was removed")))?;
        if identity.is_some_and(|previous| previous != candidate) {
            return Err(BackupError::Validation(format!("Backup {backup_id} has conflicting retained service provenance; refusing orphan deletion")));
        }
        identity = Some(candidate);
    }
    identity
        .map(|(name, kind)| (name.to_string(), kind.to_string()))
        .ok_or_else(|| {
            BackupError::Validation(format!(
                "Backup {backup_id} has no retained service provenance; refusing orphan deletion"
            ))
        })
}

/// Prefer the admitted repository identity even while the live service has
/// been renamed. A live identity is only a compatibility fallback for legacy
/// backups with no snapshots; partial or conflicting snapshots fail closed.
pub(super) fn deletion_walg_service_identity(
    children: &[temps_entities::external_service_backups::Model],
    service_id: i32,
    backup_id: &str,
    live_identity: Option<(&str, &str)>,
) -> Result<(String, String), BackupError> {
    if live_identity.is_none()
        || children.iter().any(|child| {
            child.service_name_snapshot.is_some() || child.service_type_snapshot.is_some()
        })
    {
        return retained_walg_service_identity(children, service_id, backup_id);
    }
    if children.iter().any(|child| child.service_id != service_id) {
        return Err(BackupError::Validation(format!(
            "Backup {backup_id} has inconsistent retained service identity; refusing deletion"
        )));
    }
    match live_identity {
        Some((name, kind)) => Ok((name.to_string(), kind.to_string())),
        None => retained_walg_service_identity(children, service_id, backup_id),
    }
}

/// A validated engine selection, never inferred from an operator-controlled S3 path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WalgDeletionEngine {
    Postgres,
    PostgresCluster,
    Redis,
    MongoDb,
    MariaDb,
}

impl WalgDeletionEngine {
    pub(super) fn resolve(
        engine: &str,
        service_type: &str,
        backup_id: &str,
    ) -> Result<Self, BackupError> {
        let selected = match (engine, service_type) {
            ("postgres_walg", "postgres" | "postgresql" | "timescale" | "timescaledb") => Self::Postgres,
            ("postgres_cluster", "postgres" | "postgresql" | "timescale" | "timescaledb") => Self::PostgresCluster,
            ("redis", "redis") => Self::Redis,
            ("mongodb", "mongodb" | "mongo") => Self::MongoDb,
            ("mariadb_physical", "mariadb") => Self::MariaDb,
            _ => return Err(BackupError::Validation(format!(
                "Backup {backup_id} WAL-G engine '{engine}' is unsupported or incompatible with service type '{service_type}'; refusing deletion"
            ))),
        };
        Ok(selected)
    }

    fn namespace(self) -> &'static str {
        match self {
            Self::Postgres | Self::PostgresCluster => "postgres",
            Self::Redis => "redis",
            Self::MongoDb => "mongodb",
            Self::MariaDb => "mariadb",
        }
    }

    /// Whether WAL-G for this engine deletes by user data and then collects
    /// the WAL no backup needs. Every other build of WAL-G has neither: it
    /// deletes by the exact name its own inventory gives the backup.
    fn deletes_by_user_data(self) -> bool {
        matches!(self, Self::Postgres | Self::PostgresCluster)
    }

    /// The fields of an inventory entry that hold the backup's name and the
    /// user data Temps wrote, which differ between the builds of WAL-G.
    fn inventory_fields(self) -> (&'static str, &'static str) {
        match self {
            Self::Redis | Self::MongoDb => ("BackupName", "UserData"),
            Self::Postgres | Self::PostgresCluster | Self::MariaDb => ("backup_name", "user_data"),
        }
    }

    /// The image of the cleanup helper: this engine's own build of WAL-G.
    fn helper_image(self) -> &'static str {
        match self {
            Self::Postgres | Self::PostgresCluster => "gotempsh/postgres-walg:18-bookworm",
            Self::Redis => "ghcr.io/gotempsh/redis-walg:8-trixie",
            Self::MongoDb => "gotempsh/mongodb-walg:8.0",
            // Published by digest only.
            Self::MariaDb => temps_image_pins::MARIADB_WALG.reference,
        }
    }

    /// The database volumes [`Self::helper_image`] declares. The helper hides
    /// them behind a tiny tmpfs: cleanup must not allocate a persistent volume.
    fn helper_volumes(self) -> &'static [&'static str] {
        match self {
            Self::Postgres | Self::PostgresCluster => &["/var/lib/postgresql"],
            Self::Redis => &[],
            Self::MongoDb => &["/data/db", "/data/configdb"],
            Self::MariaDb => &["/var/lib/mysql"],
        }
    }

    pub(super) fn validate_repository(
        self,
        location: &str,
        bucket: &str,
        bucket_path: &str,
        service_name: &str,
    ) -> Result<(), BackupError> {
        let key = s3_key_from_location(location, bucket)?;
        let expected = build_s3_key(
            bucket_path,
            &format!("external_services/{}/{service_name}/walg", self.namespace()),
        );
        if key.trim_end_matches('/') != expected {
            return Err(BackupError::Validation(format!(
                "Refusing WAL-G deletion for unexpected repository '{location}' (expected s3://{bucket}/{expected})"
            )));
        }
        Ok(())
    }
}

/// The complete user data WAL-G writes into a snapshot sentinel.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct WalgTargetUserData {
    temps_backup_id: String,
}

#[derive(Debug, Deserialize)]
struct WalgIdentityMetadata {
    walg_identity_version: u8,
    walg_target_user_data: WalgTargetUserData,
    walg_full_backup: Option<bool>,
}

pub(super) fn validated_walg_target(
    metadata: &serde_json::Value,
    backup_id: &str,
) -> Result<WalgTargetUserData, BackupError> {
    let parsed_id = Uuid::parse_str(backup_id).map_err(|_| {
        BackupError::Validation(format!(
            "Backup {backup_id} has an invalid WAL-G backup UUID; refusing deletion"
        ))
    })?;
    let identity: WalgIdentityMetadata = serde_json::from_value(metadata.clone()).map_err(|error| {
        BackupError::Unsupported(format!(
            "Backup {backup_id} has no verified exact WAL-G identity ({error}); retain it until a read-only repository inventory proves which snapshot belongs to this backup"
        ))
    })?;
    if parsed_id.to_string() != backup_id
        || identity.walg_identity_version != 1
        || identity.walg_target_user_data.temps_backup_id != backup_id
    {
        return Err(BackupError::Unsupported(format!(
            "Backup {backup_id} has no verified exact WAL-G identity; retain it until a read-only repository inventory proves which snapshot belongs to this backup"
        )));
    }
    if identity.walg_full_backup != Some(true) {
        return Err(BackupError::Validation(format!(
            "Backup {backup_id} lacks proof of an independent full WAL-G snapshot; refusing deletion that could affect dependent backups"
        )));
    }
    Ok(identity.walg_target_user_data)
}

/// Redis, MongoDB and MariaDB inventories use top-level sentinel objects. Never
/// recursively infer a target name from arbitrary nested metadata or from backup
/// timestamps.
fn stream_walg_target_name(
    repository: &serde_json::Value,
    target: &WalgTargetUserData,
    engine: WalgDeletionEngine,
) -> Result<Option<String>, BackupError> {
    let (name_field, user_data_field) = engine.inventory_fields();
    let entries = repository.as_array().ok_or_else(|| {
        BackupError::Validation(
            "WAL-G stream inventory is not an array; refusing deletion".to_string(),
        )
    })?;
    let mut found = None;
    for entry in entries {
        let name = entry.get(name_field).and_then(serde_json::Value::as_str)
            .ok_or_else(|| BackupError::Validation(format!("WAL-G stream inventory contains an entry without {name_field}; refusing deletion")))?;
        let Some(user_data) = entry.get(user_data_field) else {
            continue;
        };
        if user_data
            .get("temps_backup_id")
            .and_then(serde_json::Value::as_str)
            != Some(target.temps_backup_id.as_str())
        {
            continue;
        }
        let exact: WalgTargetUserData =
            serde_json::from_value(user_data.clone()).map_err(|_| {
                BackupError::Validation(
                    "WAL-G stream identity has unexpected additional fields; refusing deletion"
                        .to_string(),
                )
            })?;
        if exact != *target {
            continue;
        }
        if name.len() != 23
            || !name.starts_with("stream_")
            || chrono::NaiveDateTime::parse_from_str(&name[7..], "%Y%m%dT%H%M%SZ").is_err()
        {
            return Err(BackupError::Validation(format!(
                "WAL-G stream inventory contains unsafe backup name '{name}'; refusing deletion"
            )));
        }
        if found.replace(name.to_string()).is_some() {
            return Err(BackupError::Validation("Multiple WAL-G stream snapshots match the selected backup UUID; refusing ambiguous deletion".to_string()));
        }
    }
    Ok(found)
}

/// Refuse to delete a PostgreSQL backup another one is a delta of: `wal-g delete
/// target` deletes the deltas along with it. Temps only takes full backups, but
/// a repository may hold a delta that was taken by hand.
fn refuse_walg_delta_parent(
    repository: &serde_json::Value,
    backup_id: &str,
) -> Result<(), BackupError> {
    let entries = repository.as_array().ok_or_else(|| {
        BackupError::Validation(format!(
            "The WAL-G inventory for backup {backup_id} is not an array; refusing deletion"
        ))
    })?;
    let name = |entry: &serde_json::Value| {
        entry
            .get("backup_name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                BackupError::Validation(format!(
                    "The WAL-G inventory for backup {backup_id} has an entry without a name; \
                     refusing deletion"
                ))
            })
    };
    for entry in entries {
        if !json_contains_backup_identity(entry, backup_id) {
            continue;
        }
        // `base_<wal>` for a full backup, `base_<wal>_D_<wal of its parent>`
        // for a delta.
        let target = name(entry)?;
        let wal = target.strip_prefix("base_").unwrap_or(&target);
        let wal = wal.split('_').next().unwrap_or(wal);
        for other in entries {
            let other = name(other)?;
            if other
                .split_once("_D_")
                .is_some_and(|(_, parent)| parent.starts_with(wal))
            {
                return Err(BackupError::Unsupported(format!(
                    "Backup {backup_id} was not deleted: backup '{other}' in the same storage is \
                     a delta that needs it ('{target}') and would be deleted too"
                )));
            }
        }
    }
    Ok(())
}

/// [`refuse_walg_delta_parent`] before each `attempt`, because another program
/// can write a delta between two of them. After the first one a copy of the
/// backup may be gone already, so refusing is then a partial deletion.
fn refuse_delta_before_attempt(
    attempt: u32,
    repository: &serde_json::Value,
    backup_id: &str,
) -> Result<(), BackupError> {
    refuse_walg_delta_parent(repository, backup_id).map_err(|error| {
        if attempt == 1 {
            return error;
        }
        BackupError::PartialDeletion {
            backup_id: backup_id.to_string(),
            deleted_objects: 0,
            reason: format!("the deletion stopped before attempt {attempt}: {error}"),
        }
    })
}

/// Where the WAL-G commands of a deletion run.
#[derive(Debug, Clone, Copy)]
enum WalgRunner<'a> {
    /// The database's own container, on this host.
    Service(&'a str),
    /// The temporary container of a deletion that cannot use one. `hint` says
    /// why the storage may be out of its reach, when that is known.
    Helper {
        container: &'a str,
        hint: Option<&'a str>,
    },
}

/// How the helper reaches the storage.
enum HelperNetwork {
    /// From this host, as the control plane does. `hint` as in
    /// [`WalgRunner::Helper`].
    Local { hint: Option<String> },
    /// Over the cluster network, where a managed store on another node is.
    Overlay {
        dns: Vec<String>,
        overlay: Arc<dyn temps_providers::externalsvc::RestoreContainerNetwork>,
    },
}

impl WalgRunner<'_> {
    fn container(&self) -> &str {
        match self {
            Self::Service(container) | Self::Helper { container, .. } => container,
        }
    }

    /// WAL-G could not be started at all.
    fn unavailable(
        &self,
        service_name: &str,
        backup_id: &str,
        error: impl std::fmt::Display,
    ) -> BackupError {
        match self {
            Self::Service(container) => {
                service_container_unavailable(service_name, container, 0, error)
            }
            Self::Helper { .. } => {
                helper_unavailable(backup_id, "WAL-G could not be started in it", error)
            }
        }
    }

    /// WAL-G could not be run once the deletion had begun, so the backup may be
    /// gone in part. `step` says what was being done, and `deleted_objects` is 1
    /// when the backup itself is known to be gone. The container runtime's
    /// message is logged here and never sent to clients.
    fn unavailable_after_delete(
        &self,
        service_name: &str,
        backup_id: &str,
        deleted_objects: u64,
        step: &str,
        error: impl std::fmt::Display,
    ) -> BackupError {
        match self {
            // The caller goes on with the helper when the service is gone, and
            // reports a partial deletion when it is not.
            Self::Service(container) => {
                service_container_unavailable(service_name, container, deleted_objects, error)
            }
            Self::Helper { .. } => {
                error!(
                    backup_id = %backup_id,
                    step = %step,
                    reason = %error,
                    "the backup cleanup container failed after the deletion had begun"
                );
                BackupError::PartialDeletion {
                    backup_id: backup_id.to_string(),
                    deleted_objects,
                    reason: format!(
                        "the temporary container on the control plane failed while {step}. \
                         Delete the backup again to finish; the server log has the details"
                    ),
                }
            }
        }
    }

    /// WAL-G ran, but could not list the repository.
    fn storage_unreadable(
        &self,
        service_name: &str,
        backup_id: &str,
        source: &S3Source,
        mut reason: String,
    ) -> BackupError {
        let reader = match self {
            Self::Service(_) => format!("the container of service '{service_name}'"),
            Self::Helper { hint, .. } => {
                if let Some(hint) = hint {
                    reason.push_str(". ");
                    reason.push_str(hint);
                }
                "the control plane, which deletes the backups of databases on worker nodes and of \
                 deleted databases"
                    .to_string()
            }
        };
        BackupError::BackupStorageUnreadable {
            backup_id: backup_id.to_string(),
            s3_source: source.name.clone(),
            reader,
            reason,
        }
    }
}

/// The repository as `wal-g backup-list` prints it, or why it could not be read
/// whole. The outer error means that WAL-G could not be started in `container`.
async fn list_walg_repository(
    docker: &bollard::Docker,
    container: &str,
    env: &[String],
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<Result<serde_json::Value, String>, crate::execution::engine_v2::BackupError> {
    const LIST: &str = "timeout -k 5s 35s wal-g backup-list --json --detail";
    let (output, cut) =
        crate::engines::postgres_walg::run_walg_listing(docker, container, LIST, env, cancellation)
            .await?;
    Ok(if output.exit_code != 0 {
        Err(walg_failure(&output))
    } else if cut {
        Err("its list of backups is too long to be read whole".to_string())
    } else {
        serde_json::from_str(&output.stdout)
            .map_err(|error| format!("WAL-G printed a list that cannot be read: {error}"))
    })
}

/// What a failed WAL-G command answered: its error lines, without the warnings
/// it prints on every run, or that `timeout` ended it.
fn walg_failure(output: &crate::engines::postgres_walg::ExecResult) -> String {
    // 124: ended by `timeout`; 137: by the kill it sends after that.
    if matches!(output.exit_code, 124 | 137) {
        return "it did not answer within 35 seconds".to_string();
    }
    let errors: Vec<&str> = output
        .stderr
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("ERROR"))
        .collect();
    let text = if errors.is_empty() {
        output.stderr.trim().to_string()
    } else {
        errors.join("; ")
    };
    let skip = text.chars().count().saturating_sub(500);
    let tail: String = text.chars().skip(skip).collect();
    format!("WAL-G exited with code {}: {tail}", output.exit_code)
}

/// The control plane could not run the cleanup helper; nothing was deleted.
fn helper_unavailable(
    backup_id: &str,
    problem: impl Into<String>,
    error: impl std::fmt::Display,
) -> BackupError {
    BackupError::BackupCleanupUnavailable {
        backup_id: backup_id.to_string(),
        problem: problem.into(),
        reason: error.to_string(),
    }
}

/// The error of a deletion that ended with `result` and left its helper behind.
/// The container runtime's messages are logged and never sent to clients.
///
/// A deletion that failed before it removed anything keeps its own error, which
/// says so; the helper ends and removes itself later.
fn helper_not_removed(
    backup_id: &str,
    helper: &str,
    result: Result<(), BackupError>,
    error: &bollard::errors::Error,
) -> BackupError {
    error!(
        backup_id = %backup_id,
        helper = %helper,
        result = ?result,
        reason = %error,
        "the backup cleanup container could not be removed"
    );
    let (deleted_objects, outcome) = match result {
        Ok(()) => (1, "the backup itself is gone".to_string()),
        Err(BackupError::PartialDeletion {
            deleted_objects,
            reason,
            ..
        }) => (deleted_objects, reason),
        Err(error) => return error,
    };
    BackupError::PartialDeletion {
        backup_id: backup_id.to_string(),
        deleted_objects,
        reason: format!(
            "{}. The temporary container of the deletion could not be removed from the \
             control plane; it carries the label temps.backup_cleanup_id={backup_id}. Delete the \
             backup again to finish; the server log has the details",
            outcome.trim_end_matches('.')
        ),
    }
}

/// Longest a download of the helper's image may take. It outlives the deletion
/// that started it, so on a slow connection a later attempt finds the image.
const HELPER_IMAGE_PULL: temps_docker_util::PullTimeouts = temps_docker_util::PullTimeouts {
    idle: std::time::Duration::from_secs(120),
    total: std::time::Duration::from_secs(1800),
};

/// The immutable ID of the helper's image, downloaded when it is not here yet.
async fn helper_image_id(
    docker: &bollard::Docker,
    image_ref: &'static str,
    backup_id: &str,
) -> Result<String, BackupError> {
    let image = match docker.inspect_image(image_ref).await {
        Ok(image) => image,
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {
            let puller = docker.clone();
            let problem = || format!("its image {image_ref} could not be downloaded");
            tokio::spawn(async move {
                temps_image_pins::pull(&puller, image_ref, Some(HELPER_IMAGE_PULL)).await
            })
            .await
            .map_err(|error| helper_unavailable(backup_id, problem(), error))?
            .map_err(|error| helper_unavailable(backup_id, problem(), error.cause_text()))?;
            docker.inspect_image(image_ref).await.map_err(|error| {
                helper_unavailable(
                    backup_id,
                    format!("its image {image_ref} could not be read"),
                    error,
                )
            })?
        }
        Err(error) => {
            return Err(helper_unavailable(
                backup_id,
                "Docker on the control plane did not answer",
                error,
            ))
        }
    };
    image.id.ok_or_else(|| {
        helper_unavailable(
            backup_id,
            format!("its image {image_ref} has no immutable identity"),
            "Docker returned no image ID",
        )
    })
}

/// WAL-G was told to delete, and the repository could not be read afterwards to
/// see whether the backup is gone.
fn unverified_deletion(backup_id: &str, last_delete_detail: &str, reason: &str) -> BackupError {
    BackupError::PartialDeletion {
        backup_id: backup_id.to_string(),
        deleted_objects: 0,
        reason: format!(
            "wal-g repository verification failed after {last_delete_detail}: {reason}"
        ),
    }
}

/// A WAL-G command could not be run in `container` at all (as opposed to
/// running and failing): the container is missing, stopped or restarting,
/// typically because its service is being stopped or deleted right now.
fn service_container_unavailable(
    service_name: &str,
    container: &str,
    deleted_objects: u64,
    error: impl std::fmt::Display,
) -> BackupError {
    BackupError::ServiceContainerUnavailable {
        service_name: service_name.to_string(),
        container: container.to_string(),
        reason: error.to_string(),
        deleted_objects,
    }
}

impl BackupService {
    pub(super) async fn delete_walg_target_with_optional_service(
        &self,
        backup: &Backup,
        source: &S3Source,
        service_name: &str,
        container: Option<&str>,
        target: &WalgTargetUserData,
        engine: WalgDeletionEngine,
    ) -> Result<(), BackupError> {
        if let Some(container) = container {
            let runner = WalgRunner::Service(container);
            return self
                .delete_walg_target(backup, source, service_name, runner, target, engine)
                .await;
        }
        let backup_id = backup.backup_id.as_str();
        // The helper has no database volume and never starts the database. It
        // executes only the existing identity-checked WAL-G deletion path.
        let docker = bollard::Docker::connect_with_local_defaults().map_err(|error| {
            helper_unavailable(
                backup_id,
                "the control plane has no Docker to run it on",
                error,
            )
        })?;
        // A managed store on a worker node is reached by its overlay name, as
        // the database's own container did when it took the backup.
        let reach = self
            .external_service_manager
            .container_s3_endpoint(source, None)
            .await
            .map_err(|error| {
                helper_unavailable(
                    backup_id,
                    "the address of its storage could not be worked out",
                    error,
                )
            })?;
        let network = match &reach {
            temps_providers::ContainerS3Endpoint::Overlay { endpoint } => {
                let Some(dns) = temps_providers::cluster_dns::local_container_dns() else {
                    return Err(helper_unavailable(
                        backup_id,
                        "its storage has a cluster name, and cluster DNS is not running on the \
                         control plane",
                        endpoint,
                    ));
                };
                let overlay = temps_providers::services::OverlayRestoreNetwork::new(
                    self.external_service_manager.clone(),
                    endpoint,
                )
                .ok_or_else(|| {
                    helper_unavailable(
                        backup_id,
                        "the address of its storage could not be worked out",
                        endpoint,
                    )
                })?;
                HelperNetwork::Overlay {
                    dns,
                    overlay: Arc::new(overlay),
                }
            }
            temps_providers::ContainerS3Endpoint::OverlayUnavailable { reason } => {
                HelperNetwork::Local {
                    hint: Some(reason.clone()),
                }
            }
            temps_providers::ContainerS3Endpoint::Configured => HelperNetwork::Local { hint: None },
        };
        let mut reached = source.clone();
        reached.endpoint = reach.endpoint(source.endpoint.as_deref());
        self.delete_walg_target_with_helper(
            docker,
            backup,
            &reached,
            service_name,
            target,
            engine,
            network,
        )
        .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "what is deleted, from where, and over which network"
    )]
    async fn delete_walg_target_with_helper(
        &self,
        docker: bollard::Docker,
        backup: &Backup,
        source: &S3Source,
        service_name: &str,
        target: &WalgTargetUserData,
        engine: WalgDeletionEngine,
        network: HelperNetwork,
    ) -> Result<(), BackupError> {
        let backup_id = backup.backup_id.as_str();
        let image_id = helper_image_id(&docker, engine.helper_image(), backup_id).await?;
        let mut tmpfs = std::collections::HashMap::from([(
            "/tmp".to_string(),
            "rw,noexec,nosuid,size=64m".to_string(),
        )]);
        tmpfs.extend(engine.helper_volumes().iter().map(|volume| {
            (
                volume.to_string(),
                "rw,noexec,nosuid,size=1m,mode=1777".to_string(),
            )
        }));
        let mut host_config = bollard::models::HostConfig {
            auto_remove: Some(true),
            readonly_rootfs: Some(true),
            memory: Some(128 * 1024 * 1024),
            pids_limit: Some(64),
            cap_drop: Some(vec!["ALL".to_string()]),
            security_opt: Some(vec!["no-new-privileges:true".to_string()]),
            network_mode: Some(temps_core::NETWORK_NAME.to_string()),
            tmpfs: Some(tmpfs),
            ..Default::default()
        };
        if let HelperNetwork::Overlay { dns, .. } = &network {
            temps_providers::cluster_dns::apply_to_host_config(&mut host_config, Some(dns.clone()));
        }
        let helper = format!("temps-backup-cleanup-{}", Uuid::new_v4());
        let (created_id, mut helper_owner) = create_owned_walg_helper(
            docker.clone(),
            helper.clone(),
            backup.backup_id.clone(),
            bollard::models::ContainerCreateBody {
                image: Some(image_id),
                entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
                cmd: Some(vec!["sleep 360".to_string()]),
                user: Some("65534:65534".to_string()),
                labels: Some(temps_workload::labels::pinned(
                    std::collections::HashMap::from([(
                        "temps.backup_cleanup_id".to_string(),
                        backup.backup_id.clone(),
                    )]),
                )),
                host_config: Some(host_config),
                ..Default::default()
            },
        )
        .await
        .map_err(|error| helper_unavailable(backup_id, "it could not be created", error))?;
        let result = async {
            docker
                .start_container(
                    &created_id,
                    None::<bollard::query_parameters::StartContainerOptions>,
                )
                .await
                .map_err(|error| helper_unavailable(backup_id, "it could not be started", error))?;
            let hint = match &network {
                HelperNetwork::Local { hint } => hint.as_deref(),
                HelperNetwork::Overlay { overlay, .. } => {
                    let unreachable = |error| {
                        helper_unavailable(
                            backup_id,
                            "its storage is on another node, and the control plane could not \
                             reach it over the cluster network",
                            error,
                        )
                    };
                    overlay.attach(&helper).await.map_err(unreachable)?;
                    overlay.await_routes(&helper).await.map_err(unreachable)?;
                    None
                }
            };
            let runner = WalgRunner::Helper {
                container: &helper,
                hint,
            };
            self.delete_walg_target(backup, source, service_name, runner, target, engine)
                .await
        }
        .await;
        // Auto-removal plus the bounded sleep also clean a helper if the
        // outer deadline cancels this future before explicit cleanup runs.
        let cleanup = docker
            .remove_container(
                &created_id,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;
        if let Err(error) = cleanup {
            if !matches!(
                error,
                bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                }
            ) {
                return Err(helper_not_removed(backup_id, &helper, result, &error));
            }
        }
        helper_owner.armed = false;
        result
    }

    async fn delete_walg_target(
        &self,
        backup: &Backup,
        source: &S3Source,
        service_name: &str,
        runner: WalgRunner<'_>,
        target_user_data: &WalgTargetUserData,
        engine: WalgDeletionEngine,
    ) -> Result<(), BackupError> {
        let container = runner.container();
        let unavailable = |error| runner.unavailable(service_name, &backup.backup_id, error);
        let unavailable_after_delete = |deleted_objects, step, error| {
            runner.unavailable_after_delete(
                service_name,
                &backup.backup_id,
                deleted_objects,
                step,
                error,
            )
        };
        engine.validate_repository(
            &backup.s3_location,
            &source.bucket_name,
            &source.bucket_path,
            service_name,
        )?;

        let access_key = self
            .encryption_service
            .decrypt_string(&source.access_key_id)
            .map_err(|error| {
                BackupError::Configuration(format!(
                    "Failed to decrypt access key for S3 source {}: {}",
                    source.id, error
                ))
            })?;
        let secret_key = self
            .encryption_service
            .decrypt_string(&source.secret_key)
            .map_err(|error| {
                BackupError::Configuration(format!(
                    "Failed to decrypt secret key for S3 source {}: {}",
                    source.id, error
                ))
            })?;
        // `None` unless this source holds a temporary (STS-style) credential.
        let session_token = temps_entities::s3_sources::decrypt_session_token(
            self.encryption_service.as_ref(),
            source,
        )
        .map_err(|error| {
            BackupError::Configuration(format!(
                "Failed to decrypt session token for S3 source {}: {}",
                source.id, error
            ))
        })?;
        let docker = bollard::Docker::connect_with_local_defaults().map_err(|error| {
            BackupError::ExternalService(format!("Failed to connect to Docker: {}", error))
        })?;
        let endpoint = temps_providers::externalsvc::S3Credentials {
            access_key_id: access_key.clone(),
            secret_key: secret_key.clone(),
            session_token: session_token.clone(),
            region: source.region.clone(),
            endpoint: source.endpoint.clone(),
            bucket_name: source.bucket_name.clone(),
            bucket_path: source.bucket_path.clone(),
            force_path_style: source.effective_path_style(true).force_path_style,
        }
        .resolve_endpoint_for_container(&docker, container)
        .await;
        let mut env = vec![
            format!(
                "WALG_S3_PREFIX={}",
                backup.s3_location.trim_end_matches('/')
            ),
            format!(
                "WALG_TARGET_USER_DATA={}",
                serde_json::to_string(target_user_data)?
            ),
            format!("AWS_ACCESS_KEY_ID={}", access_key),
            format!("AWS_SECRET_ACCESS_KEY={}", secret_key),
            format!("AWS_REGION={}", source.region),
        ];
        // Absent for a long-lived credential, so its environment is unchanged.
        env.extend(temps_providers::externalsvc::aws_session_token_env(
            session_token.as_deref(),
        ));
        if let Some(endpoint) = endpoint {
            env.push(format!(
                "AWS_ENDPOINT={}",
                temps_core::s3_endpoint::endpoint_url(&endpoint)
            ));
        }
        if source.effective_path_style(true).force_path_style {
            env.push("AWS_S3_FORCE_PATH_STYLE=true".to_string());
        }
        if engine == WalgDeletionEngine::MongoDb {
            // WAL-G for MongoDB refuses to start without one. Listing and
            // deleting never connect to it.
            env.push("MONGODB_URI=mongodb://127.0.0.1:27017".to_string());
        }
        let cancellation = tokio_util::sync::CancellationToken::new();
        // Nothing is deleted from a repository that cannot be read first.
        let mut repository = match list_walg_repository(&docker, container, &env, &cancellation)
            .await
            .map_err(unavailable)?
        {
            Ok(repository) => repository,
            Err(reason) => {
                return Err(runner.storage_unreadable(
                    service_name,
                    &backup.backup_id,
                    source,
                    reason,
                ))
            }
        };
        let mut identity_remains = true;
        let mut last_delete_detail = String::new();
        for attempt in 1..=3 {
            let mut attempt_env = env.clone();
            let delete_command = if engine.deletes_by_user_data() {
                refuse_delta_before_attempt(attempt, &repository, &backup.backup_id)?;
                "timeout -k 5s 35s wal-g delete target --target-user-data \"$WALG_TARGET_USER_DATA\" --confirm"
            } else {
                let Some(name) = stream_walg_target_name(&repository, target_user_data, engine)?
                else {
                    // A successful complete inventory also makes retries after a
                    // committed remote delete safe: no matching snapshot remains.
                    return Ok(());
                };
                let recheck = list_walg_repository(&docker, container, &env, &cancellation)
                    .await
                    .map_err(|error| {
                        if attempt == 1 {
                            unavailable(error)
                        } else {
                            unavailable_after_delete(0, "checking what is left of it", error)
                        }
                    })?;
                let recheck = recheck.map_err(|reason| {
                    if attempt == 1 {
                        runner.storage_unreadable(service_name, &backup.backup_id, source, reason)
                    } else {
                        unverified_deletion(&backup.backup_id, &last_delete_detail, &reason)
                    }
                })?;
                let unchanged = stream_walg_target_name(&recheck, target_user_data, engine)?
                    .is_some_and(|listed| listed == name);
                if !unchanged {
                    return Err(BackupError::Validation(format!("Backup {} WAL-G stream inventory changed before deletion; retry with a fresh inventory", backup.backup_id)));
                }
                attempt_env.push(format!("WALG_DELETE_BACKUP_NAME={name}"));
                if engine == WalgDeletionEngine::MariaDb {
                    "timeout -k 5s 35s wal-g delete target \"$WALG_DELETE_BACKUP_NAME\" --confirm"
                } else {
                    "timeout -k 5s 35s wal-g backup-delete \"$WALG_DELETE_BACKUP_NAME\" --confirm"
                }
            };
            let result = crate::engines::postgres_walg::run_walg_exec(
                &docker,
                container,
                delete_command,
                &attempt_env,
                &cancellation,
            )
            .await
            // The connection can also break after WAL-G started to delete.
            .map_err(|error| unavailable_after_delete(0, "deleting it", error))?;
            last_delete_detail = format!(
                "attempt {} exited {}: {}",
                attempt,
                result.exit_code,
                if result.stderr.trim().is_empty() {
                    result.stdout.trim()
                } else {
                    result.stderr.trim()
                }
            );

            // WAL-G user data is not guaranteed unique. Always prove that no
            // matching full backup remains, even when delete reports success,
            // and repeat within the shared deadline if the repository held a
            // duplicate snapshot for the same Temps backup identity.
            repository = list_walg_repository(&docker, container, &env, &cancellation)
                .await
                .map_err(|error| unavailable_after_delete(0, "checking what is left of it", error))?
                .map_err(|reason| {
                    unverified_deletion(&backup.backup_id, &last_delete_detail, &reason)
                })?;
            identity_remains = if engine.deletes_by_user_data() {
                json_contains_backup_identity(&repository, &backup.backup_id)
            } else {
                stream_walg_target_name(&repository, target_user_data, engine)
                    .map_err(|error| BackupError::PartialDeletion {
                        backup_id: backup.backup_id.clone(),
                        deleted_objects: 0,
                        reason: format!("WAL-G stream inventory could not verify deletion after {last_delete_detail}: {error}"),
                    })?
                    .is_some()
            };
            if !identity_remains {
                break;
            }
        }
        if identity_remains {
            return Err(BackupError::PartialDeletion {
                backup_id: backup.backup_id.clone(),
                deleted_objects: 0,
                reason: format!(
                    "wal-g exact-target deletion left matching snapshots after three attempts; {}",
                    last_delete_detail
                ),
            });
        }
        // Stream backups have no PostgreSQL WAL to collect.
        if !engine.deletes_by_user_data() {
            return Ok(());
        }
        let garbage = crate::engines::postgres_walg::run_walg_exec(
            &docker,
            container,
            "timeout -k 5s 35s wal-g delete garbage ARCHIVES",
            &env,
            &cancellation,
        )
        .await
        .map_err(|error| {
            unavailable_after_delete(
                1,
                "removing the WAL that no backup needs any more; the backup itself is gone",
                error,
            )
        })?;
        if garbage.exit_code != 0 {
            return Err(BackupError::PartialDeletion {
                backup_id: backup.backup_id.clone(),
                deleted_objects: 1,
                reason: format!(
                    "WAL-G target was deleted but archive garbage collection failed: {}",
                    if garbage.stderr.trim().is_empty() {
                        garbage.stdout.trim()
                    } else {
                        garbage.stderr.trim()
                    }
                ),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg(feature = "docker-tests")]
mod worker_tests;

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    async fn fake_helper_docker(
        create_failure: bool,
    ) -> (
        bollard::Docker,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let deleted = Arc::new(tokio::sync::Notify::new());
        let (server_started, server_release, server_deleted) =
            (started.clone(), release.clone(), deleted.clone());
        tokio::spawn(async move {
            let mut created = false;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 8192];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let (status, body) = if request.starts_with("POST ")
                    && request.contains("/containers/create")
                {
                    server_started.notify_one();
                    server_release.notified().await;
                    created = true;
                    if create_failure {
                        (
                            "500 Internal Server Error",
                            r#"{"message":"ambiguous create response"}"#,
                        )
                    } else {
                        ("201 Created", r#"{"Id":"owned-helper-id","Warnings":[]}"#)
                    }
                } else if request.starts_with("DELETE ") {
                    assert!(created, "a helper must have been committed before removal");
                    assert!(
                        request.contains("/containers/owned-helper-id?"),
                        "cleanup must use the immutable owned ID: {request}"
                    );
                    assert!(request.contains("force=true") && request.contains("v=true"));
                    ("204 No Content", "")
                } else if created {
                    (
                        "200 OK",
                        r#"{"Id":"owned-helper-id","Name":"/owned-helper","Config":{"Labels":{"temps.backup_cleanup_id":"owned-backup"}}}"#,
                    )
                } else {
                    ("404 Not Found", r#"{"message":"No such container"}"#)
                };
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
                if request.starts_with("DELETE ") {
                    server_deleted.notify_one();
                    break;
                }
            }
        });
        let docker = bollard::Docker::connect_with_http(
            &format!("http://{address}"),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        (docker, started, release, deleted)
    }

    #[tokio::test]
    async fn orphan_helper_cancellation_during_create_removes_unstarted_helper() {
        let (docker, started, release, deleted) = fake_helper_docker(false).await;
        let caller = tokio::spawn(create_owned_walg_helper(
            docker,
            "owned-helper".to_string(),
            "owned-backup".to_string(),
            Default::default(),
        ));
        time::timeout(std::time::Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        caller.abort();
        assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
        // Docker commits after the deletion request has been cancelled.
        release.notify_one();
        time::timeout(std::time::Duration::from_secs(10), deleted.notified())
            .await
            .expect("the unstarted helper must be removed after the create reply arrives");
    }

    #[tokio::test]
    async fn orphan_helper_drop_before_start_removes_created_helper() {
        let (docker, _, release, deleted) = fake_helper_docker(false).await;
        release.notify_one();
        let (_, owner) = create_owned_walg_helper(
            docker,
            "owned-helper".to_string(),
            "owned-backup".to_string(),
            Default::default(),
        )
        .await
        .unwrap();
        drop(owner);
        time::timeout(std::time::Duration::from_secs(10), deleted.notified())
            .await
            .expect("Created-state helpers have no idle expiry and require owned cleanup");
    }

    #[tokio::test]
    async fn orphan_helper_ambiguous_create_failure_checks_label_before_cleanup() {
        let (docker, _, release, deleted) = fake_helper_docker(true).await;
        release.notify_one();
        assert!(create_owned_walg_helper(
            docker,
            "owned-helper".to_string(),
            "owned-backup".to_string(),
            Default::default()
        )
        .await
        .is_err());
        time::timeout(std::time::Duration::from_secs(10), deleted.notified())
            .await
            .expect(
                "a committed labelled helper must be removed after an ambiguous create failure",
            );
    }

    /// Once WAL-G was told to delete, the backup may be gone, so a helper that
    /// stops answering must not be reported as "the backup is kept". Before that
    /// nothing was deleted, and a service's own container stays retryable.
    #[test]
    fn a_helper_that_fails_after_the_deletion_began_is_a_partial_deletion() {
        let helper = WalgRunner::Helper {
            container: "temps-walg-cleanup-7",
            hint: None,
        };
        let runtime = "No such container: temps-walg-cleanup-7";

        let before = helper.unavailable("orders-db", "backup-7", runtime);
        assert!(
            matches!(before, BackupError::BackupCleanupUnavailable { .. }),
            "{before:?}"
        );

        let after = helper.unavailable_after_delete(
            "orders-db",
            "backup-7",
            1,
            "removing the WAL that no backup needs any more",
            runtime,
        );
        let message = after.to_string();
        assert!(
            matches!(
                after,
                BackupError::PartialDeletion {
                    deleted_objects: 1,
                    ..
                }
            ),
            "{message}"
        );
        assert!(message.contains("Delete the backup again"), "{message}");
        assert!(!message.contains("is kept"), "{message}");
        assert!(!message.contains("temps-walg-cleanup-7"), "{message}");

        let service = WalgRunner::Service("temps-postgres-orders-db");
        let busy = service.unavailable_after_delete("orders-db", "backup-7", 1, "cleaning up", "x");
        assert!(
            matches!(
                busy,
                BackupError::ServiceContainerUnavailable {
                    deleted_objects: 1,
                    ..
                }
            ),
            "{busy:?}"
        );
    }

    /// Another program can write a delta between two attempts. The next one
    /// would delete it too, so it is refused like the first.
    #[test]
    fn a_delta_that_appears_between_attempts_stops_the_deletion() {
        let full = serde_json::json!({
            "backup_name": "base_000000010000000000000004",
            "user_data": { "temps_backup_id": "backup-7" },
        });
        let alone = serde_json::json!([full]);
        let with_delta = serde_json::json!([
            full,
            { "backup_name": "base_000000010000000000000006_D_000000010000000000000004" },
        ]);

        for attempt in 1..=3 {
            assert!(refuse_delta_before_attempt(attempt, &alone, "backup-7").is_ok());
        }
        let first = refuse_delta_before_attempt(1, &with_delta, "backup-7").unwrap_err();
        assert!(matches!(first, BackupError::Unsupported(_)), "{first:?}");
        let later = refuse_delta_before_attempt(2, &with_delta, "backup-7").unwrap_err();
        assert!(
            matches!(
                &later,
                BackupError::PartialDeletion { deleted_objects: 0, reason, .. }
                    if reason.contains("base_000000010000000000000006_D_")
            ),
            "{later:?}"
        );
    }

    /// A helper that cannot be removed does not hide how far the deletion got,
    /// and what the container runtime said stays in the log.
    #[test]
    fn a_helper_that_cannot_be_removed_keeps_the_count_and_hides_the_runtime() {
        let helper = "temps-backup-cleanup-7";
        let runtime = || bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "dial unix /run/private.sock: refused".to_string(),
        };
        let partial = |deleted_objects| BackupError::PartialDeletion {
            backup_id: "backup-7".to_string(),
            deleted_objects,
            reason: "archive cleanup failed".to_string(),
        };
        for (result, count, says) in [
            (Ok(()), 1, "the backup itself is gone"),
            (Err(partial(1)), 1, "archive cleanup failed"),
            (Err(partial(0)), 0, "archive cleanup failed"),
        ] {
            let error = helper_not_removed("backup-7", helper, result, &runtime());
            assert!(
                matches!(&error, BackupError::PartialDeletion { deleted_objects, .. }
                    if *deleted_objects == count),
                "{error:?}"
            );
            let message = error.to_string();
            assert!(message.contains(says), "{message}");
            for hidden in [helper, "private.sock"] {
                assert!(!message.contains(hidden), "{message}");
            }
        }

        // Nothing was deleted: the error says that the backup is kept, and the
        // caller, who knows whether it was gone before, may have to correct it.
        let unavailable =
            helper_unavailable("backup-7", "it could not be started", "host-9 is down");
        let error = helper_not_removed("backup-7", helper, Err(unavailable), &runtime());
        assert!(
            matches!(error, BackupError::BackupCleanupUnavailable { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn orphan_walg_cleanup_uses_consistent_retained_identity() {
        let children = vec![
            make_external_service_backup(1, 801, 101),
            make_external_service_backup(2, 801, 101),
        ];
        assert_eq!(
            retained_walg_service_identity(&children, 101, "backup-801").unwrap(),
            ("service-101".to_string(), "postgres".to_string())
        );
        let engine =
            WalgDeletionEngine::resolve("postgres_walg", "postgres", "backup-801").unwrap();
        assert!(engine
            .validate_repository(
                "s3://bucket/external_services/postgres/service-101/walg",
                "bucket",
                "",
                "service-101",
            )
            .is_ok());
        assert!(engine
            .validate_repository(
                "s3://bucket/external_services/postgres/another-service/walg",
                "bucket",
                "",
                "service-101",
            )
            .is_err());
    }

    #[test]
    fn renamed_live_service_keeps_original_walg_repository_identity() {
        let child = make_external_service_backup(1, 801, 101);
        let identity = deletion_walg_service_identity(
            std::slice::from_ref(&child),
            101,
            "backup-801",
            Some(("renamed-service", "postgres")),
        )
        .unwrap();
        assert_eq!(
            identity,
            ("service-101".to_string(), "postgres".to_string())
        );
        let engine =
            WalgDeletionEngine::resolve("postgres_walg", &identity.1, "backup-801").unwrap();
        assert!(engine
            .validate_repository(
                "s3://bucket/owned/external_services/postgres/service-101/walg",
                "bucket",
                "owned",
                &identity.0
            )
            .is_ok());
        assert!(engine
            .validate_repository(
                "s3://bucket/owned/external_services/postgres/renamed-service/walg",
                "bucket",
                "owned",
                &identity.0
            )
            .is_err());
        assert!(engine
            .validate_repository(
                "s3://other/owned/external_services/postgres/service-101/walg",
                "bucket",
                "owned",
                &identity.0
            )
            .is_err());
        let mut legacy = child.clone();
        legacy.service_name_snapshot = None;
        legacy.service_type_snapshot = None;
        assert_eq!(
            deletion_walg_service_identity(
                std::slice::from_ref(&legacy),
                101,
                "backup-801",
                Some(("renamed-service", "postgres"))
            )
            .unwrap()
            .0,
            "renamed-service"
        );
        assert!(deletion_walg_service_identity(
            std::slice::from_ref(&legacy),
            101,
            "backup-801",
            None
        )
        .is_err());
        legacy.service_type_snapshot = Some("postgres".to_string());
        assert!(deletion_walg_service_identity(
            &[child, legacy],
            101,
            "backup-801",
            Some(("renamed-service", "postgres"))
        )
        .is_err());
    }

    #[test]
    fn orphan_walg_cleanup_refuses_missing_or_conflicting_provenance() {
        let child = make_external_service_backup(1, 801, 101);
        assert!(retained_walg_service_identity(&[], 101, "backup-801").is_err());
        assert!(
            retained_walg_service_identity(std::slice::from_ref(&child), 102, "backup-801")
                .is_err()
        );
        let mut missing = child.clone();
        missing.service_name_snapshot = None;
        assert!(retained_walg_service_identity(&[missing], 101, "backup-801").is_err());
        let mut conflicting = child.clone();
        conflicting.service_type_snapshot = Some("redis".to_string());
        assert!(retained_walg_service_identity(&[child, conflicting], 101, "backup-801").is_err());
    }

    #[test]
    fn walg_deletion_preserves_engine_repository_and_managed_prefix() {
        for (engine, service_type, namespace, by_user_data) in [
            ("postgres_walg", "postgres", "postgres", true),
            ("postgres_cluster", "timescaledb", "postgres", true),
            ("redis", "redis", "redis", false),
            ("mongodb", "mongo", "mongodb", false),
            ("mariadb_physical", "mariadb", "mariadb", false),
        ] {
            let plan = WalgDeletionEngine::resolve(engine, service_type, "backup-fixture").unwrap();
            assert_eq!(plan.deletes_by_user_data(), by_user_data);
            for prefix in ["", "tenant/managed-backups"] {
                let root = build_s3_key(
                    prefix,
                    &format!("external_services/{namespace}/fixture/walg"),
                );
                assert!(plan
                    .validate_repository(
                        &format!("s3://bucket/{root}"),
                        "bucket",
                        prefix,
                        "fixture"
                    )
                    .is_ok());
                assert!(plan
                    .validate_repository(&format!("s3://other/{root}"), "bucket", prefix, "fixture")
                    .is_err());
                assert!(plan
                    .validate_repository(
                        &format!("s3://bucket/{root}/another"),
                        "bucket",
                        prefix,
                        "fixture"
                    )
                    .is_err());
                assert!(plan
                    .validate_repository(
                        &format!("s3://bucket/{root}"),
                        "bucket",
                        prefix,
                        "other-service"
                    )
                    .is_err());
            }
        }
        let redis = WalgDeletionEngine::resolve("redis", "redis", "backup-fixture").unwrap();
        assert!(redis
            .validate_repository(
                "s3://bucket/external_services/postgres/fixture/walg",
                "bucket",
                "",
                "fixture"
            )
            .is_err());
    }

    #[test]
    fn walg_deletion_stream_inventory_is_exact_unique_and_path_safe() {
        let target = WalgTargetUserData {
            temps_backup_id: "00000000-0000-4000-8000-000000000001".to_string(),
        };
        let entry = json!({"BackupName":"stream_20260923T120000Z", "UserData":target});
        assert_eq!(
            stream_walg_target_name(&json!([entry.clone()]), &target, WalgDeletionEngine::Redis)
                .unwrap(),
            Some("stream_20260923T120000Z".to_string())
        );
        assert!(stream_walg_target_name(
            &json!([entry.clone(), entry.clone()]),
            &target,
            WalgDeletionEngine::Redis
        )
        .is_err());
        assert_eq!(
            stream_walg_target_name(&json!([]), &target, WalgDeletionEngine::Redis).unwrap(),
            None
        );
        assert!(stream_walg_target_name(&json!({}), &target, WalgDeletionEngine::Redis).is_err());
        assert!(stream_walg_target_name(&json!([{}]), &target, WalgDeletionEngine::Redis).is_err());
        for name in [
            "../other",
            "--all",
            "stream_20269999T999999Z",
            "stream_20260923T120000Z/",
            "stream_20260923T120000Z;rm",
        ] {
            let mut unsafe_entry = entry.clone();
            unsafe_entry["BackupName"] = json!(name);
            assert!(stream_walg_target_name(
                &json!([unsafe_entry]),
                &target,
                WalgDeletionEngine::Redis
            )
            .is_err());
        }
        let mut other = entry.clone();
        other["UserData"]["temps_backup_id"] = json!("00000000-0000-4000-8000-000000000002");
        assert_eq!(
            stream_walg_target_name(
                &json!([other, entry.clone()]),
                &target,
                WalgDeletionEngine::Redis
            )
            .unwrap(),
            Some("stream_20260923T120000Z".to_string())
        );
        let mut augmented = entry;
        augmented["UserData"]["extra"] = json!(true);
        assert!(
            stream_walg_target_name(&json!([augmented]), &target, WalgDeletionEngine::Redis)
                .is_err()
        );
    }

    /// MariaDB's WAL-G spells the fields its own way; the rules are the same.
    #[test]
    fn a_mariadb_inventory_is_read_with_its_own_field_names() {
        let target = WalgTargetUserData {
            temps_backup_id: "00000000-0000-4000-8000-000000000001".to_string(),
        };
        let name = "stream_20260923T120000Z";
        let repository = json!([
            {"backup_name": "stream_20260922T120000Z", "user_data": {"temps_backup_id": "00000000-0000-4000-8000-000000000002"}},
            {"backup_name": name, "user_data": target},
        ]);
        assert_eq!(
            stream_walg_target_name(&repository, &target, WalgDeletionEngine::MariaDb).unwrap(),
            Some(name.to_string())
        );
        assert!(stream_walg_target_name(&repository, &target, WalgDeletionEngine::Redis).is_err());
    }

    #[test]
    fn a_full_backup_is_kept_while_a_delta_needs_it() {
        let entry = |name: &str, id: &str| json!({"backup_name": name, "user_data": {"temps_backup_id": id}});
        let full = entry("base_000000010000000000000002", "wanted");
        let next = entry("base_000000010000000000000004", "other");
        let delta = |parent: &str| {
            entry(
                &format!("base_000000010000000000000003_D_{parent}"),
                "third",
            )
        };
        let own = delta("000000010000000000000002");
        let others = delta("000000010000000000000004");

        assert!(refuse_walg_delta_parent(&json!([full, next, others]), "wanted").is_ok());
        assert!(refuse_walg_delta_parent(&json!([next]), "wanted").is_ok());
        let error = refuse_walg_delta_parent(&json!([full, own, next]), "wanted").unwrap_err();
        assert!(matches!(error, BackupError::Unsupported(_)), "{error}");
        assert!(error.to_string().contains("_D_"), "{error}");
        // A delta is itself the parent of the next one.
        let chained = entry(
            "base_000000010000000000000005_D_000000010000000000000003",
            "fourth",
        );
        assert!(refuse_walg_delta_parent(&json!([full, own, chained]), "third").is_err());
        // What cannot be read is not deleted from.
        assert!(refuse_walg_delta_parent(&json!({}), "wanted").is_err());
        assert!(refuse_walg_delta_parent(&json!([full, {}]), "wanted").is_err());
    }

    #[test]
    fn a_failed_walg_command_is_reported_without_its_routine_warnings() {
        let output = |exit_code, stderr: &str| crate::engines::postgres_walg::ExecResult {
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_string(),
        };
        assert_eq!(
            walg_failure(&output(
                1,
                "WARNING: X is unknown\nERROR: list folder: InvalidAccessKeyId\n\tstatus code: 403"
            )),
            "WAL-G exited with code 1: ERROR: list folder: InvalidAccessKeyId"
        );
        assert_eq!(
            walg_failure(&output(127, "sh: wal-g: not found\n")),
            "WAL-G exited with code 127: sh: wal-g: not found"
        );
        assert_eq!(
            walg_failure(&output(124, "WARNING: X is unknown")),
            "it did not answer within 35 seconds"
        );
        assert!(walg_failure(&output(1, &"é".repeat(2000))).chars().count() < 600);
    }

    #[test]
    fn walg_deletion_rejects_unknown_or_mismatched_engine() {
        for (engine, service_type) in [
            ("unknown", "redis"),
            ("redis", "postgres"),
            ("postgres_walg", "redis"),
            ("mariadb_dump", "mariadb"),
        ] {
            assert!(matches!(
                WalgDeletionEngine::resolve(engine, service_type, "backup-fixture"),
                Err(BackupError::Validation(_))
            ));
        }
    }

    #[test]
    fn walg_deletion_requires_exact_identity_and_independent_full_snapshot() {
        let metadata = json!({"walg_identity_version":1, "walg_target_user_data":{"temps_backup_id":"00000000-0000-4000-8000-000000000001"}, "walg_full_backup":true});
        assert_eq!(
            validated_walg_target(&metadata, "00000000-0000-4000-8000-000000000001").unwrap(),
            WalgTargetUserData {
                temps_backup_id: "00000000-0000-4000-8000-000000000001".to_string(),
            }
        );
        assert!(validated_walg_target(&metadata, "00000000-0000-4000-8000-000000000002").is_err());
        for field in [
            "walg_identity_version",
            "walg_target_user_data",
            "walg_full_backup",
        ] {
            let mut incomplete = metadata.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(
                validated_walg_target(&incomplete, "00000000-0000-4000-8000-000000000001").is_err(),
                "{field}"
            );
        }
        assert!(matches!(
            validated_walg_target(&metadata, "not-a-uuid"),
            Err(BackupError::Validation(_))
        ));
        let mut augmented = metadata.clone();
        augmented["walg_target_user_data"]["unexpected"] = json!(true);
        assert!(validated_walg_target(&augmented, "00000000-0000-4000-8000-000000000001").is_err());
        let mut delta = metadata.clone();
        delta["walg_full_backup"] = json!(false);
        assert!(validated_walg_target(&delta, "00000000-0000-4000-8000-000000000001").is_err());
        assert!(matches!(
            validated_walg_target(&json!({}), "00000000-0000-4000-8000-000000000003"),
            Err(BackupError::Unsupported(_))
        ));
    }
}
