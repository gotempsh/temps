// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Docker [`RuntimeDriver`] (ADR-055 §6).
//!
//! [`container_create_body`] is the one function that turns an
//! [`InstanceSpec`] into Docker's container-create request. Every stack that
//! creates a workload container moves onto it (deployments in phase 1,
//! databases in phase 4, sandboxes in phase 6), which is how the hardening,
//! limits and labels stop drifting between them. The golden captures in
//! `temps-deployer/tests/golden_container_create.rs` pin it to the request
//! `DockerRuntime` sent before the extraction, byte for byte.
//!
//! Host-local decisions stay with the caller and arrive as binds: where
//! secret files are written and who owns them, and whether this host grants
//! the Docker socket (ADR-045).

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bollard::models::{
    ContainerCreateBody, HostConfig, HostConfigLogConfig, NetworkConnectRequest,
    RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, InspectContainerOptions, ListContainersOptions, LogsOptions,
    RemoveContainerOptions, StartContainerOptions, StatsOptions, StopContainerOptions,
    WaitContainerOptions,
};
use bollard::Docker;
use futures::StreamExt;
pub mod data;
pub mod secrets;
pub mod shape;
pub mod staging;
pub mod volume;

pub use data::{data_container_create_body, data_host_config, DataExtras, DATA_DEFAULT_PIDS_LIMIT};
pub use shape::{diff as shape_diff, ContainerShape, ShapeDifference, ShapeField};
pub use volume::DockerVolumeProvider;

use temps_workload::{
    Artifact, ArtifactKinds, AttachmentKind, Attachments, ContainerCapability, DriverCapabilities,
    DriverError, InstanceHandle, InstanceSpec, InstanceState, InstanceStats, InstanceStatus,
    Isolation, LimitSupport, ListedInstance, LogLine, LogQuery, LogRotation, LogStream,
    PortProtocol, PreparedArtifact, RestartPolicy, RuntimeDriver, SecurityProfile, VolumeKinds,
};

/// The driver's name in handles, capabilities and errors.
pub const DRIVER: &str = "docker";

/// The PID cap every workload container gets unless its spec sets one.
pub const DEFAULT_PIDS_LIMIT: i64 = 512;

/// The hardened host config every workload container starts from.
///
/// Capability drops, `no-new-privileges`, the PID limit and the init
/// process are not optional. Binds are collected rather than assigned, so
/// adding one can never drop another (the secrets mount in particular).
pub fn hardened_host_config(binds: Vec<String>) -> HostConfig {
    hardened_host_config_with_capabilities(binds, &[])
}

/// [`hardened_host_config`], with a project's allow-listed capabilities
/// added back after `cap_drop: ALL`.
///
/// Only [`ContainerCapability`] values are representable, so nothing a
/// request carries can widen this past the allow-list. Everything else
/// stays: `cap_drop: ALL`, `no-new-privileges`, the PID limit and init.
/// The capability enters the bounding set, which is what the kernel's
/// exec check for a `setcap` entrypoint needs; with `no-new-privileges`
/// the process is still not granted it.
pub fn hardened_host_config_with_capabilities(
    binds: Vec<String>,
    capabilities: &[ContainerCapability],
) -> HostConfig {
    let mut cap_add: Vec<String> = capabilities
        .iter()
        .map(|capability| capability.as_str().to_string())
        .collect();
    cap_add.sort();
    cap_add.dedup();
    HostConfig {
        // Drop every Linux capability.
        cap_drop: Some(vec!["ALL".to_string()]),
        // Then add back only what the project explicitly allowed. `None`
        // (not an empty list) by default, so the request is byte-for-byte
        // the one every unconfigured project has always sent.
        cap_add: (!cap_add.is_empty()).then_some(cap_add),
        // No privilege escalation through setuid/setgid binaries.
        security_opt: Some(vec!["no-new-privileges:true".to_string()]),
        // No fork bombs.
        pids_limit: Some(DEFAULT_PIDS_LIMIT),
        // An init process for signal handling and zombie reaping.
        init: Some(true),
        binds: (!binds.is_empty()).then_some(binds),
        ..Default::default()
    }
}

pub fn restart_policy_name(policy: RestartPolicy) -> RestartPolicyNameEnum {
    match policy {
        RestartPolicy::Never => RestartPolicyNameEnum::NO,
        RestartPolicy::Always => RestartPolicyNameEnum::ALWAYS,
        RestartPolicy::OnFailure => RestartPolicyNameEnum::ON_FAILURE,
        RestartPolicy::UnlessStopped => RestartPolicyNameEnum::UNLESS_STOPPED,
    }
}

pub fn log_config(rotation: &LogRotation) -> HostConfigLogConfig {
    HostConfigLogConfig {
        typ: Some("json-file".to_string()),
        config: Some(HashMap::from([
            ("max-size".to_string(), rotation.max_size.clone()),
            ("max-file".to_string(), rotation.max_file.to_string()),
        ])),
    }
}

fn protocol(protocol: PortProtocol) -> &'static str {
    match protocol {
        PortProtocol::Tcp => "tcp",
        PortProtocol::Udp => "udp",
    }
}

/// The container-create request for `spec`.
///
/// `binds` are the caller's host-local binds (the secrets directory, the
/// ADR-045 socket), in order; the attachment's volume binds follow them.
/// Secret values are never part of the request: `spec.secret_files` are
/// delivered through a bind the caller prepared.
pub fn container_create_body(
    spec: &InstanceSpec,
    attach: &Attachments,
    binds: Vec<String>,
) -> ContainerCreateBody {
    let mut port_bindings = HashMap::new();
    let mut exposed_ports = Vec::with_capacity(spec.ports.len());
    for port in &spec.ports {
        let key = format!("{}/{}", port.container_port, protocol(port.protocol));
        port_bindings.insert(
            key.clone(),
            Some(vec![bollard::models::PortBinding {
                host_ip: Some(port.host_ip.clone()),
                host_port: port.host_port.map(|p| p.to_string()),
            }]),
        );
        exposed_ports.push(key);
    }

    let binds = binds
        .into_iter()
        .chain(attach.volumes.iter().cloned())
        .collect();
    // `Data` (databases) is the control-plane database host config; every
    // other profile starts from the hardened one. Capabilities are honoured
    // only for deployments (`Trusted`, and `HostPrivileged` for an ADR-045
    // project); admission refuses them for every other kind, and a
    // sandbox or function that somehow carried one still gets none.
    let mut hardened = match spec.security {
        SecurityProfile::Data => data_host_config(binds),
        SecurityProfile::Trusted | SecurityProfile::HostPrivileged => {
            hardened_host_config_with_capabilities(binds, &spec.capabilities)
        }
        SecurityProfile::Untrusted => hardened_host_config(binds),
    };
    if let Some(pids) = spec.limits.pids {
        hardened.pids_limit = Some(pids);
    }
    let host_config = HostConfig {
        port_bindings: Some(port_bindings),
        network_mode: attach.network.primary.clone(),
        dns_search: attach
            .network
            .dns
            .as_ref()
            .map(|_| vec!["temps.local".to_string()]),
        dns: attach.network.dns.clone(),
        restart_policy: Some(bollard::models::RestartPolicy {
            name: Some(restart_policy_name(spec.restart)),
            ..Default::default()
        }),
        memory: spec.limits.memory_bytes,
        memory_swap: spec.limits.memory_swap_bytes,
        nano_cpus: spec.limits.nano_cpus,
        log_config: spec.log_rotation.as_ref().map(log_config),
        ..hardened
    };

    ContainerCreateBody {
        image: Some(spec.image.clone()),
        env: Some(spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
        exposed_ports: Some(exposed_ports),
        host_config: Some(host_config),
        cmd: spec.command.clone(),
        entrypoint: docker_entrypoint_override(spec.entrypoint.as_deref()),
        working_dir: spec.workdir.clone(),
        user: spec.user.clone(),
        labels: (!spec.labels.is_empty()).then(|| spec.labels.clone().into_iter().collect()),
        ..Default::default()
    }
}

pub fn capabilities() -> DriverCapabilities {
    DriverCapabilities {
        name: DRIVER.to_string(),
        artifacts: ArtifactKinds {
            oci: true,
            wasm: false,
            rootfs: false,
        },
        isolation: Isolation::Process,
        network_attachment: AttachmentKind::DockerNetwork,
        volumes: VolumeKinds {
            named: true,
            block_image: false,
            preopened_dir: false,
        },
        exec: false,
        snapshot: false,
        resize_disk: false,
        limits: LimitSupport {
            cpu: true,
            memory: true,
            pids: true,
            disk: false,
            disk_io: false,
            network: false,
        },
    }
}

fn runtime<'a>(
    operation: &'static str,
    instance: &'a str,
) -> impl FnOnce(bollard::errors::Error) -> DriverError + 'a {
    move |e| DriverError::Runtime {
        driver: DRIVER.to_string(),
        operation,
        instance: instance.to_string(),
        reason: e.to_string(),
    }
}

fn is_not_found(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// What [`DockerDriver::prepare_secret_files`] left to do for a create.
enum PreparedSecrets {
    /// The spec has no secret files.
    None,
    /// Written to `dir`; `bind` mounts them.
    Bound { dir: PathBuf, bind: String },
    /// To upload once the container exists.
    Upload,
}

/// Owns what a create has made until [`DockerDriver::create`] returns it:
/// the host secrets directory from the moment it is written, and the
/// container once Docker has answered with its ID. Dropped while still armed
/// (the create was cancelled), it deletes the directory at once (no runtime
/// needed) and removes the container on a spawned task.
///
/// A cancel can still beat both: before Docker's create answer arrives (the
/// container exists but its ID is unknown here), or a runtime shutting down
/// before the removal task runs. The plane covers those by recreating, never
/// starting, a pending instance it finds created but not started.
struct CreatedInstanceCleanup {
    docker: Docker,
    container_id: Option<String>,
    secrets_dir: Option<PathBuf>,
    armed: bool,
}

impl CreatedInstanceCleanup {
    fn new(docker: Docker, secrets_dir: Option<PathBuf>) -> Self {
        Self {
            docker,
            container_id: None,
            secrets_dir,
            armed: true,
        }
    }

    /// Docker created the container: a cancel from here on removes it too.
    fn created(&mut self, container_id: &str) {
        self.container_id = Some(container_id.to_string());
    }

    /// The container was returned: nothing is removed.
    fn disarm(&mut self) {
        self.armed = false;
    }

    /// An error path removed the container itself: only this create's own
    /// secrets directory is left to delete, when the guard drops.
    fn container_discarded(&mut self) {
        self.container_id = None;
    }
}

impl Drop for CreatedInstanceCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(dir) = self.secrets_dir.take() {
            secrets::remove_secrets_dir(&dir);
        }
        let Some(container_id) = self.container_id.take() else {
            return;
        };
        let docker = self.docker.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                container_id,
                "A cancelled create left container {container_id} and no runtime is left to \
                 remove it; remove it with `docker rm -f {container_id}`"
            );
            return;
        };
        runtime.spawn(async move {
            let removed = docker
                .remove_container(
                    &container_id,
                    Some(RemoveContainerOptions {
                        force: true,
                        v: true,
                        ..Default::default()
                    }),
                )
                .await;
            if let Err(error) = removed {
                if !is_not_found(&error) {
                    tracing::warn!(
                        container_id,
                        %error,
                        "Could not remove the container of a cancelled create; remove it with \
                         `docker rm -f {container_id}`"
                    );
                }
            }
        });
    }
}

pub struct DockerDriver {
    docker: Docker,
    capabilities: DriverCapabilities,
    /// How secret files reach an instance's `/run/secrets`. `None`: specs
    /// with secret files are refused.
    secret_delivery: Option<secrets::SecretDelivery>,
    /// Whether the daemon places containers with systemd on cgroup v2, so a
    /// workload slice can be their cgroup parent. Asked once, on the first
    /// create.
    slices: Arc<tokio::sync::OnceCell<bool>>,
}

impl DockerDriver {
    pub fn new(docker: Docker) -> Self {
        Self {
            docker,
            capabilities: capabilities(),
            secret_delivery: None,
            slices: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    /// Deliver secret files at `/run/secrets` from `<root>/<instance>`
    /// (mode 0700, files 0400, owned by the image's numeric `USER`), the way
    /// the legacy deployer does. The root must survive a reboot: the
    /// directory is bind-mounted for the container's whole life.
    pub fn with_secrets_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.secret_delivery = Some(secrets::SecretDelivery::HostDirectory(root.into()));
        self
    }

    /// Deliver secret files at `/run/secrets` by uploading them into the
    /// created container through the daemon: owned by root and readable by
    /// the image user's group (see [`secrets::secrets_archive`]). For a
    /// process whose filesystem the daemon cannot see, where a directory
    /// written here cannot be bound. Unlike the bind of
    /// [`Self::with_secrets_root`], a root workload can change them. They
    /// live in a volume of the container's own
    /// ([`secrets::uploaded_secrets_mount`]), so a commit or export of the
    /// container does not include them.
    pub fn with_uploaded_secrets(mut self) -> Self {
        self.secret_delivery = Some(secrets::SecretDelivery::Upload);
        self
    }

    /// Deliver secret files the way `delivery` says.
    pub fn with_secret_delivery(mut self, delivery: secrets::SecretDelivery) -> Self {
        self.secret_delivery = Some(delivery);
        self
    }

    fn secrets_error(spec: &InstanceSpec, reason: String) -> DriverError {
        DriverError::Secrets {
            driver: DRIVER.to_string(),
            instance: spec.name.clone(),
            reason,
        }
    }

    fn secret_files_of(spec: &InstanceSpec) -> HashMap<String, String> {
        spec.secret_files
            .iter()
            .map(|file| (file.name.clone(), file.value.clone()))
            .collect()
    }

    /// Prepare `spec`'s secret files for a create.
    ///
    /// With a host directory they are written now and the bind that mounts
    /// them is returned; with upload there is nothing to do until the
    /// container exists (see [`Self::upload_secret_files`]).
    async fn prepare_secret_files(
        &self,
        spec: &InstanceSpec,
    ) -> Result<PreparedSecrets, DriverError> {
        if spec.secret_files.is_empty() {
            return Ok(PreparedSecrets::None);
        }
        match &self.secret_delivery {
            None => Err(Self::secrets_error(
                spec,
                "secret files need a delivery and this driver has none; create through a \
                 driver built with a secrets root or with uploaded secrets"
                    .to_string(),
            )),
            Some(secrets::SecretDelivery::Upload) => Ok(PreparedSecrets::Upload),
            Some(secrets::SecretDelivery::HostDirectory(root)) => {
                // One directory per create, never one per instance name: two
                // creates of the same instance (overlapping passes) must not
                // write, or delete, each other's files. Removal finds it from
                // the container's own `/run/secrets` mount.
                let dir_name = staging::staging_name(&spec.name);
                secrets::validate_secret_dir_name(&dir_name)
                    .map_err(|e| Self::secrets_error(spec, format!("derive host dir: {e}")))?;
                let dir = root.join(&dir_name);
                let owner = secrets::image_owner(&self.docker, &spec.image).await;
                secrets::write_secrets_to_host_dir(&dir, &Self::secret_files_of(spec), Some(owner))
                    .map_err(|e| {
                        Self::secrets_error(spec, format!("write host dir {}: {e}", dir.display()))
                    })?;
                let bind = secrets::secrets_bind(&dir);
                Ok(PreparedSecrets::Bound { dir, bind })
            }
        }
    }

    /// Upload `spec`'s secret files into its created container.
    async fn upload_secret_files(
        &self,
        spec: &InstanceSpec,
        handle: &InstanceHandle,
    ) -> Result<(), DriverError> {
        let owner = secrets::container_owner(&self.docker, &handle.id)
            .await
            .map_err(|e| Self::secrets_error(spec, e.to_string()))?;
        secrets::upload_secrets(
            &self.docker,
            &handle.id,
            &Self::secret_files_of(spec),
            owner,
        )
        .await
        .map_err(|e| Self::secrets_error(spec, e.to_string()))
    }

    /// Remove a container whose create failed after it was created, and
    /// return the error to report: `error`, or, when the removal fails too,
    /// both, since the container then stays behind under its name (holding
    /// whatever secrets reached it) and a retry conflicts with it.
    async fn discard_failed_create(
        &self,
        handle: &InstanceHandle,
        error: DriverError,
    ) -> DriverError {
        let removed = self.remove(handle, true).await;
        match removed {
            Ok(()) => error,
            Err(removal) => {
                tracing::warn!(
                    "Container '{}' ({}) stays after its create failed ({}); removing it \
                     failed: {}",
                    handle.name,
                    handle.id,
                    error,
                    removal
                );
                DriverError::Runtime {
                    driver: DRIVER.to_string(),
                    operation: "create",
                    instance: handle.name.clone(),
                    reason: format!(
                        "{error}; removing the half-created container '{}' ({}) also \
                         failed, so it may stay and a new create under its name conflicts \
                         with it. Remove it by its ID, which a replacement created under the \
                         same name does not share: `docker rm -f {}`: {removal}",
                        handle.name, handle.id, handle.id
                    ),
                }
            }
        }
    }

    /// The secrets directory of instance `name` as drivers before per-create
    /// directories named it, when this driver keeps them.
    fn legacy_secrets_dir_of(&self, name: &str) -> Option<PathBuf> {
        let Some(secrets::SecretDelivery::HostDirectory(root)) = &self.secret_delivery else {
            return None;
        };
        secrets::validate_secret_dir_name(name).ok()?;
        Some(root.join(name))
    }

    /// The secrets directory `inspected` mounts at `/run/secrets`, when it is
    /// one of this driver's (under its secrets root).
    fn mounted_secrets_dir(
        &self,
        inspected: &bollard::models::ContainerInspectResponse,
    ) -> Option<PathBuf> {
        let Some(secrets::SecretDelivery::HostDirectory(root)) = &self.secret_delivery else {
            return None;
        };
        inspected
            .mounts
            .iter()
            .flatten()
            .find(|mount| mount.destination.as_deref() == Some("/run/secrets"))
            .and_then(|mount| mount.source.as_deref())
            .map(PathBuf::from)
            .filter(|dir| dir.starts_with(root) && dir != root)
    }

    /// Creates the container with the caller's host-local binds (see
    /// [`container_create_body`]). The create of [`RuntimeDriver`] is this
    /// with no binds, and refuses specs carrying secret files, which need a
    /// host directory only the caller can own.
    pub async fn create_with_binds(
        &self,
        spec: &InstanceSpec,
        attach: &Attachments,
        binds: Vec<String>,
    ) -> Result<InstanceHandle, DriverError> {
        self.create_with_mounts(spec, attach, binds, Vec::new())
            .await
    }

    /// [`Self::create_with_binds`], with `mounts` added to the container's
    /// mounts (the volume uploaded secrets go in:
    /// [`secrets::uploaded_secrets_mount`]).
    pub async fn create_with_mounts(
        &self,
        spec: &InstanceSpec,
        attach: &Attachments,
        binds: Vec<String>,
        mounts: Vec<bollard::models::Mount>,
    ) -> Result<InstanceHandle, DriverError> {
        let mut body = container_create_body(spec, attach, binds);
        if !mounts.is_empty() {
            if let Some(host_config) = body.host_config.as_mut() {
                host_config
                    .mounts
                    .get_or_insert_with(Vec::new)
                    .extend(mounts);
            }
        }
        self.create_from_body(spec, body).await
    }

    /// Creates a database container: the `Data` request of
    /// [`data_container_create_body`] (healthcheck from the probes, the
    /// database's extra host settings). Both the control plane and the worker
    /// agent create managed databases through this (ADR-055 Phase 4).
    pub async fn create_data_with_binds(
        &self,
        spec: &InstanceSpec,
        probes: &temps_workload::Probes,
        extras: &DataExtras,
        attach: &Attachments,
        binds: Vec<String>,
    ) -> Result<InstanceHandle, DriverError> {
        let body = data_container_create_body(spec, probes, extras, attach, binds);
        self.create_from_body(spec, body).await
    }

    /// Whether the daemon uses the systemd cgroup driver on cgroup v2: then
    /// a slice name as cgroup parent nests the container's scope under it,
    /// and systemd creates the slice when the first container starts.
    async fn supports_slices(&self) -> bool {
        *self
            .slices
            .get_or_init(|| async {
                match self.docker.info().await {
                    Ok(info) => {
                        let systemd = matches!(
                            info.cgroup_driver,
                            Some(bollard::models::SystemInfoCgroupDriverEnum::SYSTEMD)
                        );
                        let v2 = matches!(
                            info.cgroup_version,
                            Some(bollard::models::SystemInfoCgroupVersionEnum::_2)
                        );
                        tracing::info!(
                            systemd,
                            cgroup_v2 = v2,
                            "workload slices {}",
                            if systemd && v2 { "enabled" } else { "unavailable on this daemon" }
                        );
                        systemd && v2
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "could not read the Docker daemon's cgroup driver; workload slices disabled");
                        false
                    }
                }
            })
            .await
    }

    async fn create_from_body(
        &self,
        spec: &InstanceSpec,
        mut body: ContainerCreateBody,
    ) -> Result<InstanceHandle, DriverError> {
        // Docker only inherits image CMD when no ENTRYPOINT override is sent.
        // Resolve it here for both custom and cleared entrypoints, keeping the
        // two overrides independent as promised by the workload contract.
        if spec.entrypoint.is_some() && spec.command.is_none() {
            let image = self
                .docker
                .inspect_image(&spec.image)
                .await
                .map_err(runtime("inspect image command", &spec.name))?;
            body.cmd = image.config.and_then(|config| config.cmd);
        }
        // Each workload's containers share a slice, so network policy can
        // identify them by cgroup from their first instruction (network
        // access plan, §4.15).
        if let Some(subject) = temps_workload::labels::policy_subject(spec.owner, &spec.labels) {
            let host = body.host_config.get_or_insert_with(Default::default);
            if host.cgroup_parent.is_none() && self.supports_slices().await {
                host.cgroup_parent = Some(temps_workload::labels::workload_slice(subject));
            }
        }
        let mut options = CreateContainerOptionsBuilder::new().name(&spec.name);
        if let Some(platform) = &spec.platform {
            options = options.platform(platform);
        }
        let created = self
            .docker
            .create_container(Some(options.build()), body)
            .await
            .map_err(runtime("create", &spec.name))?;
        Ok(InstanceHandle {
            driver: DRIVER.to_string(),
            id: created.id,
            name: spec.name.clone(),
        })
    }

    async fn connect(&self, network: &str, container: &str) -> Result<(), bollard::errors::Error> {
        self.docker
            .connect_network(
                network,
                NetworkConnectRequest {
                    container: container.to_string(),
                    endpoint_config: None,
                },
            )
            .await
    }

    /// Joins the attachment's extra networks. Required networks fail the
    /// create; optional ones are skipped when they do not exist.
    pub async fn attach_networks(
        &self,
        handle: &InstanceHandle,
        attach: &Attachments,
    ) -> Result<(), DriverError> {
        for network in &attach.network.optional {
            match self.connect(network, &handle.id).await {
                Ok(()) => {}
                Err(e) if is_not_found(&e) => {
                    tracing::debug!(network = %network, instance = %handle.name, "optional network absent, skipped");
                }
                Err(e) => {
                    return Err(DriverError::Attach {
                        driver: DRIVER.to_string(),
                        instance: handle.name.clone(),
                        network: network.clone(),
                        reason: e.to_string(),
                    })
                }
            }
        }
        for network in &attach.network.required {
            self.connect(network, &handle.id)
                .await
                .map_err(|e| DriverError::Attach {
                    driver: DRIVER.to_string(),
                    instance: handle.name.clone(),
                    network: network.clone(),
                    reason: e.to_string(),
                })?;
        }
        Ok(())
    }
}

#[async_trait]
impl RuntimeDriver for DockerDriver {
    fn capabilities(&self) -> &DriverCapabilities {
        &self.capabilities
    }

    async fn prepare(&self, artifact: &Artifact) -> Result<PreparedArtifact, DriverError> {
        let Artifact::OciImage { reference, digest } = artifact else {
            return Err(DriverError::Unsupported {
                driver: DRIVER.to_string(),
                operation: "non-OCI artifacts",
                instance: String::new(),
            });
        };
        let local_ref = match digest {
            Some(digest) => format!(
                "{}@{digest}",
                reference.split('@').next().unwrap_or(reference)
            ),
            None => reference.clone(),
        };
        if self.docker.inspect_image(&local_ref).await.is_err() {
            temps_docker_util::pull_image(
                &self.docker,
                temps_docker_util::PullSpec::new(&local_ref),
            )
            .await
            .map_err(|e| DriverError::Artifact {
                driver: DRIVER.to_string(),
                artifact: local_ref.clone(),
                reason: e.cause_text(),
            })?;
        }
        Ok(PreparedArtifact {
            artifact: artifact.clone(),
            local_ref,
        })
    }

    async fn create(
        &self,
        spec: &InstanceSpec,
        attach: &Attachments,
    ) -> Result<InstanceHandle, DriverError> {
        let secrets = self.prepare_secret_files(spec).await?;
        let (binds, secrets_dir) = match &secrets {
            PreparedSecrets::Bound { bind, dir } => (vec![bind.clone()], Some(dir.clone())),
            PreparedSecrets::None | PreparedSecrets::Upload => (Vec::new(), None),
        };
        let mounts = if matches!(secrets, PreparedSecrets::Upload) {
            vec![secrets::uploaded_secrets_mount()]
        } else {
            Vec::new()
        };
        // Until the handle is returned, the caller does not know what this
        // create made: a create dropped from here on deletes the secrets
        // written to the host and, once it exists, the container, rather
        // than leave plaintext credentials or a container a later pass
        // would start without its secrets or networks. A failed create
        // drops it armed too.
        let mut created = CreatedInstanceCleanup::new(self.docker.clone(), secrets_dir);
        // With steps after Docker's create, the container is built under a
        // staging name and only takes the instance's name once they all
        // succeeded: an interrupted create (one no guard can clean up after,
        // such as a crash) leaves nothing a later pass would start
        // half-configured (see [`staging`]).
        let staged = matches!(secrets, PreparedSecrets::Upload)
            || !attach.network.optional.is_empty()
            || !attach.network.required.is_empty();
        let handle = if staged {
            let staging_spec = InstanceSpec {
                name: staging::staging_name(&spec.name),
                ..spec.clone()
            };
            let staged_handle = self
                .create_with_mounts(&staging_spec, attach, binds, mounts)
                .await?;
            // Every later step, its errors and its cleanup name the instance;
            // Docker is addressed by the ID.
            InstanceHandle {
                name: spec.name.clone(),
                ..staged_handle
            }
        } else {
            self.create_with_mounts(spec, attach, binds, mounts).await?
        };
        created.created(&handle.id);
        if matches!(secrets, PreparedSecrets::Upload) {
            // A container that starts without its secrets is worse than no
            // container: remove it and report why.
            if let Err(error) = self.upload_secret_files(spec, &handle).await {
                let error = self.discard_failed_create(&handle, error).await;
                created.container_discarded();
                return Err(error);
            }
        }
        if let Err(error) = self.attach_networks(&handle, attach).await {
            let error = self.discard_failed_create(&handle, error).await;
            created.container_discarded();
            return Err(error);
        }
        if staged {
            if let Err(error) = staging::rename_to_final(&self.docker, &handle.id, &spec.name).await
            {
                let error = runtime("rename the finished container", &spec.name)(error);
                let error = self.discard_failed_create(&handle, error).await;
                created.container_discarded();
                return Err(error);
            }
        }
        created.disarm();
        Ok(handle)
    }

    async fn start(&self, handle: &InstanceHandle) -> Result<(), DriverError> {
        self.docker
            .start_container(&handle.id, None::<StartContainerOptions>)
            .await
            .map_err(runtime("start", &handle.name))
    }

    async fn stop(&self, handle: &InstanceHandle) -> Result<(), DriverError> {
        match self
            .docker
            .stop_container(&handle.id, None::<StopContainerOptions>)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            // 304: already stopped.
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(e) => Err(runtime("stop", &handle.name)(e)),
        }
    }

    async fn remove(&self, handle: &InstanceHandle, purge: bool) -> Result<(), DriverError> {
        let options = RemoveContainerOptions {
            force: true,
            v: purge,
            ..Default::default()
        };
        // Only the container's own record names its secrets directory, and
        // it is gone with the container: read it first. A container already
        // gone has none left to find; any other failure stops here, so a
        // retry can still find it.
        let mounted = if matches!(
            self.secret_delivery,
            Some(secrets::SecretDelivery::HostDirectory(_))
        ) {
            match self
                .docker
                .inspect_container(&handle.id, None::<InspectContainerOptions>)
                .await
            {
                Ok(inspected) => self.mounted_secrets_dir(&inspected),
                Err(e) if is_not_found(&e) => None,
                Err(e) => return Err(runtime("inspect before removing", &handle.name)(e)),
            }
        } else {
            None
        };
        let removed = match self
            .docker
            .remove_container(&handle.id, Some(options))
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(runtime("remove", &handle.name)(e)),
        };
        // The container is gone, so nothing holds its secrets any more.
        if removed.is_ok() {
            if let Some(dir) = mounted {
                secrets::remove_secrets_dir(&dir);
            }
            // A container created before per-create directories.
            if let Some(dir) = self.legacy_secrets_dir_of(&handle.name) {
                secrets::remove_secrets_dir(&dir);
            }
        }
        removed
    }

    async fn inspect(&self, handle: &InstanceHandle) -> Result<InstanceStatus, DriverError> {
        let inspect = match self
            .docker
            .inspect_container(&handle.id, None::<InspectContainerOptions>)
            .await
        {
            Ok(inspect) => inspect,
            Err(e) if is_not_found(&e) => {
                return Ok(InstanceStatus {
                    restart_at: None,
                    state: InstanceState::Missing,
                    exit_code: None,
                    started_at: None,
                    finished_at: None,
                    address: None,
                    published_ports: Vec::new(),
                })
            }
            Err(e) => return Err(runtime("inspect", &handle.name)(e)),
        };
        let state = inspect.state.unwrap_or_default();
        let parse = |t: Option<String>| {
            t.and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
                .map(|t| t.with_timezone(&chrono::Utc))
                // Docker reports never-set times as the zero time.
                .filter(|t| t.timestamp() > 0)
        };
        let running = state.running.unwrap_or(false);
        let started_at = parse(state.started_at);
        let instance_state = if running {
            InstanceState::Running
        } else if started_at.is_some() {
            InstanceState::Exited
        } else {
            InstanceState::Created
        };
        let settings = inspect.network_settings.unwrap_or_default();
        let address = settings.networks.as_ref().and_then(|n| {
            n.values()
                .find_map(|e| e.ip_address.clone().filter(|ip| !ip.is_empty()))
        });
        let mut published_ports = Vec::new();
        for (key, bindings) in settings.ports.unwrap_or_default() {
            let Some((port, proto)) = key.split_once('/') else {
                continue;
            };
            let (Ok(container_port), proto) = (port.parse::<u16>(), proto) else {
                continue;
            };
            let protocol = if proto == "udp" {
                PortProtocol::Udp
            } else {
                PortProtocol::Tcp
            };
            for binding in bindings.unwrap_or_default() {
                published_ports.push(temps_workload::PortBinding {
                    container_port,
                    protocol,
                    host_ip: binding.host_ip.unwrap_or_default(),
                    host_port: binding.host_port.and_then(|p| p.parse().ok()),
                });
            }
        }
        published_ports.sort_by_key(|p| (p.container_port, p.host_ip.clone()));
        Ok(InstanceStatus {
            restart_at: None,
            state: instance_state,
            exit_code: (!running).then_some(state.exit_code).flatten(),
            started_at,
            finished_at: parse(state.finished_at),
            address,
            published_ports,
        })
    }

    async fn logs(
        &self,
        handle: &InstanceHandle,
        query: LogQuery,
    ) -> Result<LogStream, DriverError> {
        let options = LogsOptions {
            stdout: true,
            stderr: true,
            follow: query.follow,
            since: query.since.map(|t| t.timestamp() as i32).unwrap_or(0),
            tail: query
                .tail
                .map(|n| n.to_string())
                .unwrap_or_else(|| "all".to_string()),
            ..Default::default()
        };
        let name = handle.name.clone();
        let stream = self
            .docker
            .logs(&handle.id, Some(options))
            .map(move |chunk| {
                let chunk = chunk.map_err(|e| DriverError::Runtime {
                    driver: DRIVER.to_string(),
                    operation: "logs",
                    instance: name.clone(),
                    reason: e.to_string(),
                })?;
                let stderr = matches!(chunk, bollard::container::LogOutput::StdErr { .. });
                // Docker's own timestamps are not requested here; the
                // container log path asks Docker for them directly.
                Ok(LogLine {
                    stderr,
                    line: chunk.into_bytes(),
                    timestamp: None,
                })
            });
        Ok(Box::pin(stream))
    }

    async fn stats(&self, handle: &InstanceHandle) -> Result<InstanceStats, DriverError> {
        let options = StatsOptions {
            stream: false,
            one_shot: true,
        };
        let mut stream = self.docker.stats(&handle.id, Some(options));
        let stats = match stream.next().await {
            Some(stats) => stats.map_err(runtime("stats", &handle.name))?,
            None => return Ok(InstanceStats::default()),
        };
        Ok(InstanceStats {
            cpu_nanos: stats
                .cpu_stats
                .and_then(|c| c.cpu_usage)
                .and_then(|u| u.total_usage),
            memory_bytes: stats.memory_stats.and_then(|m| m.usage),
            pids: stats.pids_stats.and_then(|p| p.current),
            ..InstanceStats::default()
        })
    }

    async fn list(
        &self,
        labels: &std::collections::BTreeMap<String, String>,
    ) -> Result<Vec<ListedInstance>, DriverError> {
        let options = ListContainersOptions {
            all: true,
            filters: Some(HashMap::from([(
                "label".to_string(),
                labels.iter().map(|(k, v)| format!("{k}={v}")).collect(),
            )])),
            ..Default::default()
        };
        let containers = self
            .docker
            .list_containers(Some(options))
            .await
            .map_err(runtime("list", "*"))?;
        Ok(containers
            .into_iter()
            .filter_map(|c| {
                let id = c.id?;
                let name = c
                    .names
                    .and_then(|names| names.into_iter().next())
                    .map(|n| n.trim_start_matches('/').to_string())
                    .unwrap_or_else(|| id.clone());
                Some(ListedInstance {
                    handle: InstanceHandle {
                        driver: DRIVER.to_string(),
                        id,
                        name,
                    },
                    labels: c.labels.unwrap_or_default().into_iter().collect(),
                })
            })
            .collect())
    }

    async fn wait(&self, handle: &InstanceHandle) -> Result<(), DriverError> {
        let options = WaitContainerOptions {
            condition: "not-running".to_string(),
        };
        let mut stream = self.docker.wait_container(&handle.id, Some(options));
        match stream.next().await {
            // A non-zero exit arrives as an error carrying the code; either
            // way the instance has stopped running.
            None
            | Some(Ok(_))
            | Some(Err(bollard::errors::Error::DockerContainerWaitError { .. })) => Ok(()),
            Some(Err(e)) if is_not_found(&e) => Ok(()),
            Some(Err(e)) => Err(runtime("wait", &handle.name)(e)),
        }
    }
}

/// Docker's image-config merge treats [] as unspecified. [""] explicitly
/// removes the image ENTRYPOINT (Engine API ContainerCreateBody contract).
fn docker_entrypoint_override(entrypoint: Option<&[String]>) -> Option<Vec<String>> {
    entrypoint.map(|args| {
        if args.is_empty() {
            vec![String::new()]
        } else {
            args.to_vec()
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn container_dns_search_is_internal_only() {
        let mut attach = Attachments::default();
        attach.network.dns = Some(vec!["10.0.0.1".into()]);
        let body = container_create_body(&spec(), &attach, vec![]);
        let host = body.host_config.unwrap();
        assert_eq!(host.dns_search, Some(vec!["temps.local".into()]));
    }

    #[tokio::test]
    async fn entrypoint_override_inherits_image_command() {
        use serde_json::json;
        use temps_docker_capture::{FakeDocker, Method};

        for entrypoint in [vec![], vec!["/custom-entrypoint".into()]] {
            for command in [None, Some(vec!["explicit-command".into()])] {
                let fake = FakeDocker::start().await.unwrap();
                fake.allow_create("shop-production-31");
                fake.respond(
                    Method::GET,
                    "/images/",
                    200,
                    json!({"Config": {"Cmd": ["image-command", "argument with spaces"]}}),
                );
                let mut s = spec();
                s.entrypoint = Some(entrypoint.clone());
                s.command = command.clone();
                DockerDriver::new(fake.docker())
                    .create(&s, &attach())
                    .await
                    .unwrap();
                let creates = fake.creates();
                assert_eq!(creates[0].body["Image"], s.image);
                assert_eq!(
                    creates[0].body["Cmd"],
                    command.map_or(
                        json!(["image-command", "argument with spaces"]),
                        |cmd| json!(cmd)
                    )
                );
                assert_eq!(
                    fake.calls()
                        .iter()
                        .filter(|c| c.path.starts_with("/images/"))
                        .count(),
                    usize::from(s.command.is_none()),
                    "only inspect when inheriting CMD with an entrypoint override"
                );
            }
        }
    }

    #[tokio::test]
    async fn entrypoint_override_stops_before_create_if_image_inspection_fails() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        let root = tempfile::tempdir().unwrap();
        let mut s = spec();
        s.entrypoint = Some(vec![]);
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "seeded-token-value".into(),
        });
        let error = DockerDriver::new(fake.docker())
            .with_secrets_root(root.path())
            .create(&s, &attach())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("inspect"), "{error}");
        assert!(
            !root.path().join(&s.name).exists(),
            "failed inspection must clean up secrets"
        );
        assert!(
            fake.creates().is_empty(),
            "do not start with a silently missing command"
        );
    }

    #[test]
    fn dockerfile_entrypoint_inheritance_override_and_reset() {
        for (entrypoint, expected) in [
            (None, None),
            (Some(vec![]), Some(vec![String::new()])),
            (
                Some(vec!["/bin/sh".into(), "-c".into()]),
                Some(vec!["/bin/sh".into(), "-c".into()]),
            ),
        ] {
            let mut spec = spec();
            spec.command = Some(vec!["printf '%s' 'argument with spaces'".into()]);
            spec.entrypoint = entrypoint;
            let body = container_create_body(&spec, &attach(), vec![]);
            assert_eq!(body.cmd, spec.command);
            assert_eq!(body.entrypoint, expected);
        }
    }

    use super::*;
    use std::collections::BTreeMap;
    use temps_workload::{
        InstanceLimits, NetworkAttachment, PortBinding, SecurityProfile, WorkloadKind, WorkloadRef,
    };

    fn spec() -> InstanceSpec {
        InstanceSpec {
            owner: WorkloadRef::new(WorkloadKind::Deployment, 31),
            name: "shop-production-31".into(),
            image: "registry.example.test/shop/web:4f2a9c1".into(),
            platform: None,
            env: vec![("PORT".into(), "3000".into())],
            secret_files: vec![],
            command: None,
            entrypoint: None,
            workdir: None,
            user: None,
            ports: vec![PortBinding {
                container_port: 3000,
                protocol: PortProtocol::Tcp,
                host_ip: "127.0.0.1".into(),
                host_port: None,
            }],
            restart: RestartPolicy::OnFailure,
            limits: InstanceLimits {
                nano_cpus: Some(500_000_000),
                memory_bytes: Some(512 * 1024 * 1024),
                memory_swap_bytes: Some(512 * 1024 * 1024),
                pids: None,
                disk_mb: None,
                ..InstanceLimits::default()
            },
            log_rotation: Some(LogRotation {
                max_size: "50m".into(),
                max_file: 3,
            }),
            labels: BTreeMap::from([("sh.temps.deploy_id".into(), "31".into())]),
            security: SecurityProfile::Trusted,
            capabilities: vec![],
        }
    }

    fn attach() -> Attachments {
        Attachments {
            network: NetworkAttachment {
                primary: Some("temps-app-network".into()),
                ..Default::default()
            },
            volumes: vec!["temps-vol-1:/data".into()],
        }
    }

    #[test]
    fn the_body_is_hardened_and_carries_the_spec() {
        let body = container_create_body(
            &spec(),
            &attach(),
            vec!["/srv/secrets/x:/run/secrets:ro".into()],
        );
        let host = body.host_config.as_ref().unwrap();
        assert_eq!(host.cap_drop, Some(vec!["ALL".into()]));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges:true".into()])
        );
        assert_eq!(host.pids_limit, Some(DEFAULT_PIDS_LIMIT));
        assert_eq!(host.init, Some(true));
        assert_eq!(
            host.binds,
            Some(vec![
                "/srv/secrets/x:/run/secrets:ro".into(),
                "temps-vol-1:/data".into()
            ]),
            "caller binds first, volumes after; none dropped"
        );
        assert_eq!(host.network_mode.as_deref(), Some("temps-app-network"));
        assert_eq!(host.memory, host.memory_swap, "swap is disabled");
        assert_eq!(body.env, Some(vec!["PORT=3000".into()]));
        assert_eq!(body.exposed_ports, Some(vec!["3000/tcp".into()]));
        let binding = &host.port_bindings.as_ref().unwrap()["3000/tcp"]
            .as_ref()
            .unwrap()[0];
        assert_eq!(binding.host_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(binding.host_port, None, "Docker picks the port");
    }

    #[test]
    fn the_default_body_adds_no_capability() {
        let body = container_create_body(&spec(), &attach(), vec![]);
        let host = body.host_config.unwrap();
        assert_eq!(host.cap_add, None);
        assert_eq!(host.privileged, None);
        assert_eq!(hardened_host_config(vec![]).cap_add, None);
    }

    #[test]
    fn an_allowed_capability_is_added_and_every_other_hardening_stays() {
        let mut s = spec();
        s.capabilities = vec![
            ContainerCapability::NetBindService,
            ContainerCapability::NetBindService,
        ];
        for security in [SecurityProfile::Trusted, SecurityProfile::HostPrivileged] {
            s.security = security;
            let host = container_create_body(&s, &attach(), vec![])
                .host_config
                .unwrap();
            assert_eq!(
                host.cap_add,
                Some(vec!["NET_BIND_SERVICE".into()]),
                "{security:?}"
            );
            assert_eq!(host.cap_drop, Some(vec!["ALL".into()]));
            assert_eq!(
                host.security_opt,
                Some(vec!["no-new-privileges:true".into()]),
                "no-new-privileges is kept"
            );
            assert_eq!(host.pids_limit, Some(DEFAULT_PIDS_LIMIT));
            assert_eq!(host.init, Some(true));
            assert_eq!(host.privileged, None);
        }
    }

    #[test]
    fn capabilities_are_ignored_for_sandboxes_and_databases() {
        let mut s = spec();
        s.capabilities = vec![ContainerCapability::NetBindService];
        for security in [SecurityProfile::Untrusted, SecurityProfile::Data] {
            s.security = security;
            let host = container_create_body(&s, &attach(), vec![])
                .host_config
                .unwrap();
            assert_eq!(host.cap_add, None, "{security:?}");
        }
    }

    #[test]
    fn a_spec_pids_cap_overrides_the_default_and_empty_labels_are_omitted() {
        let mut s = spec();
        s.limits.pids = Some(2048);
        s.labels.clear();
        let body = container_create_body(&s, &Attachments::default(), vec![]);
        assert_eq!(body.host_config.as_ref().unwrap().pids_limit, Some(2048));
        assert_eq!(body.labels, None);
        assert_eq!(body.host_config.as_ref().unwrap().binds, None);
    }

    #[test]
    fn secret_values_never_reach_the_request() {
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "seeded-token-value".into(),
        });
        let body = container_create_body(&s, &attach(), vec![]);
        let json = serde_json::to_string(&body).unwrap();
        assert!(!json.contains("seeded-token-value"), "{json}");
    }

    #[test]
    fn restart_policies_map_one_to_one() {
        assert_eq!(
            restart_policy_name(RestartPolicy::Never),
            RestartPolicyNameEnum::NO
        );
        assert_eq!(
            restart_policy_name(RestartPolicy::Always),
            RestartPolicyNameEnum::ALWAYS
        );
        assert_eq!(
            restart_policy_name(RestartPolicy::OnFailure),
            RestartPolicyNameEnum::ON_FAILURE
        );
        assert_eq!(
            restart_policy_name(RestartPolicy::UnlessStopped),
            RestartPolicyNameEnum::UNLESS_STOPPED
        );
    }

    /// A staged create whose final rename loses to another create of the
    /// same instance removes its own container and its own secrets
    /// directory: each create writes one of its own, so the winner's (here,
    /// another directory of the same instance) is never touched.
    #[tokio::test]
    async fn a_lost_rename_removes_only_its_own_secrets() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        fake.respond(
            temps_docker_capture::Method::POST,
            "/networks/",
            200,
            serde_json::json!({}),
        );
        fake.respond(
            temps_docker_capture::Method::POST,
            "/containers/fake-shop-production-31/rename",
            409,
            serde_json::json!({ "message": "Conflict. The container name is already in use" }),
        );
        let root = tempfile::tempdir().unwrap();
        let winner = root.path().join("shop-production-31-creating-0a1b");
        std::fs::create_dir(&winner).unwrap();
        std::fs::write(winner.join("API_TOKEN"), "winner").unwrap();
        let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
        let s = with_secret(spec());
        let mut attach = attach();
        attach.network.required = vec!["temps-overlay".into()];

        driver
            .create(&s, &attach)
            .await
            .expect_err("the rename lost");

        assert_eq!(
            std::fs::read_to_string(winner.join("API_TOKEN")).unwrap(),
            "winner",
            "the winner's secrets stay"
        );
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert_eq!(left, vec![winner], "its own directory went");
        assert!(
            fake.calls().iter().any(|call| call.method == "DELETE"
                && call.path == "/containers/fake-shop-production-31"),
            "its own container went: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn secret_files_are_written_privately_and_bound_read_only() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        let root = tempfile::tempdir().unwrap();
        let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "seeded-token-value".into(),
        });
        let handle = driver.create(&s, &attach()).await.expect("created");

        let dir = only_secrets_dir(root.path());
        assert!(
            dir.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("shop-production-31-creating-")),
            "a directory of this create's own: {}",
            dir.display()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("API_TOKEN")).unwrap(),
            "seeded-token-value"
        );
        let create = &fake.creates()[0];
        let body = serde_json::to_string(&create.body).unwrap();
        assert!(
            body.contains(&format!("{}:/run/secrets:ro", dir.display())),
            "{body}"
        );
        assert!(!body.contains("seeded-token-value"), "{body}");

        // Removal finds the directory from the container's own mount.
        fake.respond(
            temps_docker_capture::Method::GET,
            &format!("/containers/{}/json", handle.id),
            200,
            serde_json::json!({
                "Id": handle.id,
                "Mounts": [{ "Type": "bind", "Source": dir.display().to_string(), "Destination": "/run/secrets" }],
            }),
        );
        driver.remove(&handle, true).await.expect("removed");
        assert!(!dir.exists(), "removing the instance removes its secrets");
    }

    /// The one secrets directory under `root`.
    fn only_secrets_dir(root: &std::path::Path) -> std::path::PathBuf {
        let dirs: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert_eq!(dirs.len(), 1, "{dirs:?}");
        dirs[0].clone()
    }

    /// A containerized control plane cannot bind a directory it wrote: the
    /// daemon resolves the bind source on the host and the workload gets an
    /// empty `/run/secrets`. Its secrets go in through the daemon instead.
    /// Answer the inspect of the created container, as running as `user`.
    fn answer_inspect_as_user(fake: &temps_docker_capture::FakeDocker, user: &str) {
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/fake-shop-production-31/json",
            200,
            serde_json::json!({ "Id": "fake-shop-production-31", "Config": { "User": user } }),
        );
    }

    #[tokio::test]
    async fn uploaded_secret_files_reach_the_container_without_a_bind() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        answer_inspect_as_user(&fake, "1000:1000");
        fake.respond(
            temps_docker_capture::Method::PUT,
            "/containers/fake-shop-production-31/archive",
            200,
            serde_json::json!({}),
        );
        let driver = DockerDriver::new(fake.docker()).with_uploaded_secrets();
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "seeded-token-value".into(),
        });

        driver.create(&s, &attach()).await.expect("created");

        let create = &fake.creates()[0];
        let body = serde_json::to_string(&create.body).unwrap();
        let binds = create.body["HostConfig"]["Binds"].to_string();
        assert!(!binds.contains("/run/secrets"), "no bind: {body}");
        assert!(!body.contains("seeded-token-value"), "{body}");
        let uploads: Vec<_> = fake
            .calls()
            .into_iter()
            .filter(|call| call.method == "PUT" && call.path.ends_with("/archive"))
            .collect();
        assert_eq!(uploads.len(), 1, "{:?}", fake.calls());
        assert_eq!(
            uploads[0].path,
            "/containers/fake-shop-production-31/archive"
        );
        assert!(uploads[0].query.contains("path=%2F"), "{}", uploads[0]);
    }

    /// A create with steps after Docker's create is built under a staging
    /// name, and takes the instance's name only after its secrets are in:
    /// a crash in between leaves nothing under the name for recovery to
    /// start half-configured.
    #[tokio::test]
    async fn a_staged_create_takes_its_name_only_once_finished() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        answer_inspect_as_user(&fake, "1000:1000");
        fake.respond(
            temps_docker_capture::Method::PUT,
            "/containers/fake-shop-production-31/archive",
            200,
            serde_json::json!({}),
        );
        let driver = DockerDriver::new(fake.docker()).with_uploaded_secrets();
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });

        let handle = driver.create(&s, &attach()).await.expect("created");

        assert_eq!(handle.name, "shop-production-31");
        // The secrets go in a volume of the container's own, never its
        // writable layer.
        let mounts = fake.creates()[0].body["HostConfig"]["Mounts"].clone();
        assert_eq!(mounts[0]["Target"], "/run/secrets", "{mounts}");
        assert_eq!(mounts[0]["Type"], "volume", "{mounts}");
        assert_eq!(
            mounts[0]["VolumeOptions"]["Labels"][secrets::SECRETS_VOLUME_LABEL],
            "true",
            "{mounts}"
        );
        // Not seeded with files the image ships at `/run/secrets`.
        assert_eq!(mounts[0]["VolumeOptions"]["NoCopy"], true, "{mounts}");
        let created_as = fake.creates()[0].name.clone().unwrap();
        assert_eq!(
            staging::final_name_of(&created_as),
            Some("shop-production-31"),
            "created under a staging name: {created_as}"
        );
        let calls = fake.calls();
        let upload = calls
            .iter()
            .position(|call| call.method == "PUT" && call.path.ends_with("/archive"))
            .expect("uploaded");
        let rename = calls
            .iter()
            .position(|call| call.path == "/containers/fake-shop-production-31/rename")
            .expect("renamed");
        assert!(upload < rename, "renamed after the secrets: {calls:?}");
        assert!(
            calls[rename].query.contains("name=shop-production-31"),
            "{}",
            calls[rename]
        );
        // Nothing else is touched: no container is looked up by its name
        // and removed as a leftover of an earlier create.
        assert!(
            !calls
                .iter()
                .any(|call| call.path == "/containers/json" || call.method == "DELETE"),
            "{calls:?}"
        );
    }

    /// A create with nothing after Docker's create is complete as soon as
    /// it exists: built under the instance's name directly.
    #[tokio::test]
    async fn a_create_without_later_steps_is_not_staged() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        let driver = DockerDriver::new(fake.docker());

        driver.create(&spec(), &attach()).await.expect("created");

        assert_eq!(
            fake.creates()[0].name.as_deref(),
            Some("shop-production-31")
        );
        assert!(!fake
            .calls()
            .iter()
            .any(|call| call.path.ends_with("/rename")));
    }

    #[tokio::test]
    async fn a_failed_secret_upload_removes_the_container() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        answer_inspect_as_user(&fake, "1000:1000");
        fake.respond(
            temps_docker_capture::Method::PUT,
            "/containers/fake-shop-production-31/archive",
            500,
            serde_json::json!({ "message": "no space left on device" }),
        );
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/fake-shop-production-31",
            204,
            serde_json::json!({}),
        );
        let driver = DockerDriver::new(fake.docker()).with_uploaded_secrets();
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });

        let err = driver.create(&s, &attach()).await.unwrap_err();

        assert!(matches!(err, DriverError::Secrets { .. }), "{err}");
        let text = err.to_string();
        assert!(text.contains("shop-production-31"), "{text}");
        assert!(text.contains("no space left on device"), "{text}");
        assert!(
            fake.calls().iter().any(|call| call.method == "DELETE"
                && call.path == "/containers/fake-shop-production-31"),
            "the container without secrets is removed: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn a_failed_cleanup_after_a_failed_upload_is_reported_with_it() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        answer_inspect_as_user(&fake, "1000:1000");
        fake.respond(
            temps_docker_capture::Method::PUT,
            "/containers/fake-shop-production-31/archive",
            500,
            serde_json::json!({ "message": "no space left on device" }),
        );
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/fake-shop-production-31",
            500,
            serde_json::json!({ "message": "daemon is shutting down" }),
        );
        let driver = DockerDriver::new(fake.docker()).with_uploaded_secrets();
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });

        let err = driver.create(&s, &attach()).await.unwrap_err();

        let text = err.to_string();
        assert!(text.contains("no space left on device"), "{text}");
        assert!(text.contains("daemon is shutting down"), "{text}");
        assert!(
            text.contains("docker rm -f fake-shop-production-31`"),
            "removed by its ID, not its reusable name: {text}"
        );
    }

    #[tokio::test]
    async fn an_uninspectable_container_gets_no_secrets_and_is_removed() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/fake-shop-production-31/json",
            500,
            serde_json::json!({ "message": "inspect timed out" }),
        );
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/fake-shop-production-31",
            204,
            serde_json::json!({}),
        );
        let driver = DockerDriver::new(fake.docker()).with_uploaded_secrets();
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });

        let err = driver.create(&s, &attach()).await.unwrap_err();

        assert!(matches!(err, DriverError::Secrets { .. }), "{err}");
        assert!(err.to_string().contains("inspect timed out"), "{err}");
        let calls = fake.calls();
        assert!(
            !calls.iter().any(|call| call.method == "PUT"),
            "no secrets uploaded for an unknown user: {calls:?}"
        );
        assert!(
            calls.iter().any(|call| call.method == "DELETE"),
            "the container is removed: {calls:?}"
        );
    }

    #[tokio::test]
    async fn an_unreadable_passwd_fails_the_create_instead_of_guessing_a_group() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        answer_inspect_as_user(&fake, "1000");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/fake-shop-production-31/archive",
            500,
            serde_json::json!({ "message": "archive read interrupted" }),
        );
        fake.respond(
            temps_docker_capture::Method::DELETE,
            "/containers/fake-shop-production-31",
            204,
            serde_json::json!({}),
        );
        let driver = DockerDriver::new(fake.docker()).with_uploaded_secrets();
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });

        let err = driver.create(&s, &attach()).await.unwrap_err();

        assert!(matches!(err, DriverError::Secrets { .. }), "{err}");
        let text = err.to_string();
        assert!(text.contains("/etc/passwd"), "{text}");
        assert!(text.contains("archive read interrupted"), "{text}");
        assert!(
            !fake.calls().iter().any(|call| call.method == "PUT"),
            "no secrets uploaded for a guessed group: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn a_numeric_user_without_passwd_reads_its_secrets_through_group_zero() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        answer_inspect_as_user(&fake, "65532");
        fake.respond(
            temps_docker_capture::Method::GET,
            "/containers/fake-shop-production-31/archive",
            404,
            serde_json::json!({ "message": "Could not find the file /etc/passwd" }),
        );

        assert_eq!(
            secrets::container_owner(&fake.docker(), "fake-shop-production-31")
                .await
                .unwrap(),
            (65532, 0)
        );
    }

    fn with_secret(mut s: InstanceSpec) -> InstanceSpec {
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });
        s
    }

    /// Drive `create` until the fake has received `stalled_call`, which it
    /// never answers, then drop the create future there, as an aborted
    /// reconcile pass does.
    async fn cancel_create_at(
        driver: &DockerDriver,
        s: &InstanceSpec,
        attach: &Attachments,
        fake: &temps_docker_capture::FakeDocker,
        stalled_call: &str,
    ) {
        let create = driver.create(s, attach);
        tokio::pin!(create);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            tokio::select! {
                result = &mut create => panic!("the create finished: {result:?}"),
                () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
            if fake.calls().iter().any(|call| call.path == stalled_call) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{:?}", fake.calls());
        }
    }

    async fn wait_for_delete(fake: &temps_docker_capture::FakeDocker, path: &str) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !fake
            .calls()
            .iter()
            .any(|call| call.method == "DELETE" && call.path == path)
        {
            assert!(tokio::time::Instant::now() < deadline, "{:?}", fake.calls());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_create_cancelled_while_uploading_secrets_removes_its_container() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        fake.stall(
            temps_docker_capture::Method::GET,
            "/containers/fake-shop-production-31/json",
        );
        let driver = DockerDriver::new(fake.docker()).with_uploaded_secrets();

        cancel_create_at(
            &driver,
            &with_secret(spec()),
            &attach(),
            &fake,
            "/containers/fake-shop-production-31/json",
        )
        .await;

        wait_for_delete(&fake, "/containers/fake-shop-production-31").await;
    }

    #[tokio::test]
    async fn a_create_cancelled_while_attaching_networks_removes_its_container_and_host_secrets() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        fake.stall(
            temps_docker_capture::Method::POST,
            "/networks/temps-extra/connect",
        );
        let root = tempfile::tempdir().unwrap();
        let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
        let mut attach = attach();
        attach.network.required.push("temps-extra".into());

        cancel_create_at(
            &driver,
            &with_secret(spec()),
            &attach,
            &fake,
            "/networks/temps-extra/connect",
        )
        .await;

        assert!(
            !root.path().join("shop-production-31").exists(),
            "the plaintext secrets left the host with the cancelled create"
        );
        wait_for_delete(&fake, "/containers/fake-shop-production-31").await;
    }

    #[tokio::test]
    async fn a_create_cancelled_before_docker_answers_removes_its_host_secrets() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.stall(temps_docker_capture::Method::POST, "/containers/create");
        let root = tempfile::tempdir().unwrap();
        let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());

        cancel_create_at(
            &driver,
            &with_secret(spec()),
            &attach(),
            &fake,
            "/containers/create",
        )
        .await;

        assert!(!root.path().join("shop-production-31").exists());
    }

    #[tokio::test]
    async fn a_returned_container_is_not_removed() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        fake.allow_create("shop-production-31");
        let root = tempfile::tempdir().unwrap();
        let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
        driver
            .create(&with_secret(spec()), &attach())
            .await
            .expect("created");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !fake.calls().iter().any(|call| call.method == "DELETE"),
            "{:?}",
            fake.calls()
        );
        only_secrets_dir(root.path());
    }

    #[tokio::test]
    async fn a_failed_create_leaves_no_secrets_behind() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });
        driver.create(&s, &attach()).await.unwrap_err();
        assert!(!root.path().join("shop-production-31").exists());
    }

    #[tokio::test]
    async fn the_trait_create_refuses_secret_files_it_cannot_place() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        let driver = DockerDriver::new(fake.docker());
        let mut s = spec();
        s.secret_files.push(temps_workload::SecretFile {
            name: "API_TOKEN".into(),
            value: "v".into(),
        });
        let err = driver.create(&s, &attach()).await.unwrap_err();
        assert!(matches!(err, DriverError::Secrets { .. }), "{err}");
        assert!(fake.creates().is_empty(), "nothing reached Docker");
    }

    #[tokio::test]
    async fn create_errors_name_the_instance_and_the_driver() {
        let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
        let driver = DockerDriver::new(fake.docker());
        let err = driver.create(&spec(), &attach()).await.unwrap_err();
        let text = err.to_string();
        assert!(
            text.starts_with("driver 'docker' failed to create instance 'shop-production-31'"),
            "{text}"
        );
        assert_eq!(fake.creates().len(), 1);
        assert_eq!(
            fake.creates()[0].name.as_deref(),
            Some("shop-production-31")
        );
    }
}
