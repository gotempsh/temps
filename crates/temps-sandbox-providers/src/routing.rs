// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Backend-routing sandbox provider (ADR-029 §2).
//!
//! Keeps ADR-010's invariant intact: consumers hold exactly one
//! `Arc<dyn SandboxProvider>`. This impl owns the concrete backends and
//! dispatches per call — `create` by the requested `SandboxBackend`,
//! handle-based methods by the typed `SandboxHandle.backend` the owning
//! provider stamped (no name parsing, no per-call DB lookup).
//!
//! Every trait method is overridden, including the ones with default
//! bodies — a default body running on the router would silently bypass a
//! backend's own override (e.g. Docker's `exec_as_root`).

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;

use super::{
    KillSignal, OnStreamEventCallback, RuntimeCompatibility, SandboxBackend, SandboxCreateConfig,
    SandboxExecResult, SandboxHandle, SandboxProvider, SnapshotArtifact,
};
use temps_agent_core::error::AgentError;
use temps_agent_core::OnEventCallback;

pub struct RoutingSandboxProvider {
    backends: HashMap<SandboxBackend, Arc<dyn SandboxProvider>>,
    default: SandboxBackend,
}

impl RoutingSandboxProvider {
    pub fn new(
        backends: HashMap<SandboxBackend, Arc<dyn SandboxProvider>>,
        default: SandboxBackend,
    ) -> Self {
        debug_assert!(backends.contains_key(&default));
        Self { backends, default }
    }

    pub fn default_backend(&self) -> SandboxBackend {
        self.default
    }

    pub fn backends(&self) -> impl Iterator<Item = (SandboxBackend, &Arc<dyn SandboxProvider>)> {
        self.backends.iter().map(|(b, p)| (*b, p))
    }

    fn get(&self, backend: SandboxBackend) -> Result<&Arc<dyn SandboxProvider>, AgentError> {
        self.backends
            .get(&backend)
            .ok_or_else(|| AgentError::SandboxCreationFailed {
                run_id: 0,
                provider: backend.to_string(),
                reason: format!(
                    "sandbox backend '{}' is not available on this host \
                     (available: {})",
                    backend,
                    self.backends
                        .keys()
                        .map(|b| b.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            })
    }

    /// Which backend owns an existing handle. Reads the typed `backend`
    /// stamped by the provider that created/recovered it — no name parsing.
    /// Falls back to the default if that backend isn't registered (e.g. a
    /// handle recovered for a backend later disabled).
    fn owner_of(&self, handle: &SandboxHandle) -> Result<&Arc<dyn SandboxProvider>, AgentError> {
        self.backends
            .get(&handle.backend)
            .or_else(|| self.backends.get(&self.default))
            .ok_or_else(|| AgentError::SandboxProviderUnavailable {
                provider: handle.backend.to_string(),
                reason: format!(
                    "neither sandbox {}'s backend '{}' nor the default backend '{}' is registered",
                    handle.sandbox_id, handle.backend, self.default
                ),
            })
    }

    /// Iteration order for recovery scans: default backend first, then the
    /// rest — deterministic so a name that could exist in two backends
    /// resolves stably.
    fn scan_order(&self) -> Vec<&Arc<dyn SandboxProvider>> {
        let mut order: Vec<(SandboxBackend, &Arc<dyn SandboxProvider>)> =
            self.backends.iter().map(|(b, p)| (*b, p)).collect();
        order.sort_by_key(|(b, _)| (*b != self.default, b.to_string()));
        order.into_iter().map(|(_, p)| p).collect()
    }
}

#[async_trait]
impl SandboxProvider for RoutingSandboxProvider {
    async fn service_access(
        &self,
        handle: &SandboxHandle,
        command: crate::service_access::ServiceAccessCommand,
    ) -> Result<crate::service_access::ServiceAccessReply, AgentError> {
        // Credential authority must never follow the legacy default-backend
        // fallback used by ordinary lifecycle operations.
        let owner = self.backends.get(&handle.backend).ok_or_else(|| {
            AgentError::SandboxProviderUnavailable {
                provider: handle.backend.to_string(),
                reason: format!(
                    "cannot deliver service access for sandbox '{}': its backend is not registered",
                    handle.sandbox_id
                ),
            }
        })?;
        owner.service_access(handle, command).await
    }

    async fn image_identity(&self, handle: &SandboxHandle) -> Result<String, AgentError> {
        self.owner_of(handle)?.image_identity(handle).await
    }
    async fn check_agent_runtime(
        &self,
        handle: &SandboxHandle,
    ) -> Result<RuntimeCompatibility, AgentError> {
        self.owner_of(handle)?.check_agent_runtime(handle).await
    }
    async fn recover_agent_harness(
        &self,
        handle: &SandboxHandle,
        epoch: u64,
    ) -> Result<(), AgentError> {
        self.owner_of(handle)?
            .recover_agent_harness(handle, epoch)
            .await
    }
    async fn create(&self, config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
        let backend = config.backend.unwrap_or(self.default);
        self.get(backend)?.create(config).await
    }

    async fn model_relay_base_url(
        &self,
        handle: &SandboxHandle,
        control_plane_url: &str,
    ) -> Result<String, AgentError> {
        self.owner_of(handle)?
            .model_relay_base_url(handle, control_plane_url)
            .await
    }

    async fn git_relay_base_url(
        &self,
        handle: &SandboxHandle,
        control_plane_url: &str,
    ) -> Result<String, AgentError> {
        self.owner_of(handle)?
            .git_relay_base_url(handle, control_plane_url)
            .await
    }

    async fn harness_mcp_url(
        &self,
        handle: &SandboxHandle,
        control_plane_url: &str,
        registered_url: &str,
    ) -> Result<String, AgentError> {
        self.owner_of(handle)?
            .harness_mcp_url(handle, control_plane_url, registered_url)
            .await
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_output: Option<OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        self.owner_of(handle)?
            .exec(handle, cmd, env, on_output)
            .await
    }

    async fn exec_as_root(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_output: Option<OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        self.owner_of(handle)?
            .exec_as_root(handle, cmd, env, on_output)
            .await
    }

    async fn exec_as_user(
        &self,
        handle: &SandboxHandle,
        user: &str,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_output: Option<OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        self.owner_of(handle)?
            .exec_as_user(handle, user, cmd, env, on_output)
            .await
    }

    async fn exec_streamed(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_event: Option<OnStreamEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        self.owner_of(handle)?
            .exec_streamed(handle, cmd, env, on_event)
            .await
    }

    async fn is_alive(&self, handle: &SandboxHandle) -> Result<bool, AgentError> {
        self.owner_of(handle)?.is_alive(handle).await
    }

    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        contents: &[u8],
        mode: u32,
    ) -> Result<(), AgentError> {
        self.owner_of(handle)?
            .write_file(handle, path, contents, mode)
            .await
    }

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, AgentError> {
        self.owner_of(handle)?.read_file(handle, path).await
    }

    async fn read_file_bounded(
        &self,
        handle: &SandboxHandle,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, AgentError> {
        self.owner_of(handle)?
            .read_file_bounded(handle, path, max_bytes)
            .await
    }

    async fn write_directory(
        &self,
        handle: &SandboxHandle,
        local_dir: &std::path::Path,
        target_path: &str,
    ) -> Result<(), AgentError> {
        self.owner_of(handle)?
            .write_directory(handle, local_dir, target_path)
            .await
    }

    async fn sync_workspace_to_host(
        &self,
        handle: &SandboxHandle,
        host_dir: &std::path::Path,
    ) -> Result<(), AgentError> {
        self.owner_of(handle)?
            .sync_workspace_to_host(handle, host_dir)
            .await
    }

    async fn kill_processes(
        &self,
        handle: &SandboxHandle,
        pattern: &str,
        signal: KillSignal,
    ) -> Result<(), AgentError> {
        self.owner_of(handle)?
            .kill_processes(handle, pattern, signal)
            .await
    }

    async fn destroy(&self, handle: &SandboxHandle, purge_volumes: bool) -> Result<(), AgentError> {
        self.owner_of(handle)?.destroy(handle, purge_volumes).await
    }

    async fn stop(&self, handle: &SandboxHandle) -> Result<(), AgentError> {
        self.owner_of(handle)?.stop(handle).await
    }

    async fn start(&self, handle: &SandboxHandle) -> Result<(), AgentError> {
        self.owner_of(handle)?.start(handle).await
    }

    async fn restart(&self, handle: &SandboxHandle) -> Result<(), AgentError> {
        self.owner_of(handle)?.restart(handle).await
    }

    /// Delegate to whichever backend owns this sandbox. Without this the
    /// trait's default would fire and report "not supported by provider
    /// 'routing'" even for a Docker sandbox that supports it perfectly well.
    async fn attach_pty(&self, handle: &SandboxHandle) -> Result<super::PtyAttachment, AgentError> {
        self.owner_of(handle)?.attach_pty(handle).await
    }

    async fn connect_port(
        &self,
        handle: &SandboxHandle,
        port: u16,
    ) -> Result<super::PtyAttachment, AgentError> {
        self.owner_of(handle)?.connect_port(handle, port).await
    }

    async fn resize_disk(
        &self,
        handle: &SandboxHandle,
        new_size_mb: u64,
    ) -> Result<(), AgentError> {
        self.owner_of(handle)?
            .resize_disk(handle, new_size_mb)
            .await
    }

    async fn set_egress_policy(
        &self,
        handle: &SandboxHandle,
        policy: &super::SandboxEgressPolicy,
    ) -> Result<(), AgentError> {
        self.owner_of(handle)?
            .set_egress_policy(handle, policy)
            .await
    }

    async fn take_snapshot(
        &self,
        handle: &SandboxHandle,
        label: Option<String>,
        max_size_bytes: u64,
    ) -> Result<SnapshotArtifact, AgentError> {
        self.owner_of(handle)?
            .take_snapshot(handle, label, max_size_bytes)
            .await
    }

    async fn create_from_snapshot(
        &self,
        artifact: &SnapshotArtifact,
        config: SandboxCreateConfig,
    ) -> Result<SandboxHandle, AgentError> {
        self.get(artifact.backend)?
            .create_from_snapshot(artifact, config)
            .await
    }

    async fn delete_image(&self, image_ref: &str) -> Result<(), AgentError> {
        // Snapshot image references currently belong only to Docker. Keep
        // this dispatch explicit so enabling Firecracker cannot turn Docker
        // snapshot deletion into the trait default's silent no-op.
        self.get(SandboxBackend::Docker)?
            .delete_image(image_ref)
            .await
    }

    async fn recover(&self, run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
        for provider in self.scan_order() {
            if let Some(handle) = provider.recover(run_id).await? {
                return Ok(Some(handle));
            }
        }
        Ok(None)
    }

    async fn recover_by_name(
        &self,
        container_name: &str,
    ) -> Result<Option<SandboxHandle>, AgentError> {
        for provider in self.scan_order() {
            if let Some(handle) = provider.recover_by_name(container_name).await? {
                return Ok(Some(handle));
            }
        }
        Ok(None)
    }

    async fn release_orphaned_resources(&self, container_name: &str) -> Result<(), AgentError> {
        // The container is gone, so the owning backend cannot be told from
        // a handle: every backend gets the chance, and each is a no-op for a
        // name it never created.
        let mut first_error = None;
        for provider in self.scan_order() {
            if let Err(error) = provider.release_orphaned_resources(container_name).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    async fn release_orphaned_resources_keeping_data(
        &self,
        container_name: &str,
    ) -> Result<(), AgentError> {
        let mut first_error = None;
        for provider in self.scan_order() {
            if let Err(error) = provider
                .release_orphaned_resources_keeping_data(container_name)
                .await
            {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Answers for exactly the backends registered on this host, so a
    /// request for an unprovisioned one is rejected before any work starts
    /// (the trait default is permissive).
    fn supports_backend(&self, backend: SandboxBackend) -> bool {
        self.backends.contains_key(&backend)
    }

    async fn host_capacity(
        &self,
        _node_id: Option<i32>,
        backend: Option<SandboxBackend>,
    ) -> Result<Option<crate::SandboxHostCapacity>, AgentError> {
        self.get(backend.unwrap_or(self.default))?
            .host_capacity(None, backend)
            .await
    }

    fn default_resource_limits(
        &self,
        backend: Option<SandboxBackend>,
    ) -> super::DefaultResourceLimits {
        self.get(backend.unwrap_or(self.default))
            .map(|provider| provider.default_resource_limits(backend))
            .unwrap_or_default()
    }

    async fn default_image(
        &self,
        config: &super::SandboxCreateConfig,
    ) -> Result<Option<super::DefaultImage>, AgentError> {
        self.get(config.backend.unwrap_or(self.default))?
            .default_image(config)
            .await
    }

    fn temps_api_url(&self, config: &super::SandboxCreateConfig) -> Option<String> {
        self.get(config.backend.unwrap_or(self.default))
            .ok()
            .and_then(|provider| provider.temps_api_url(config))
    }

    fn name(&self) -> &str {
        "routing"
    }

    async fn is_available(&self) -> bool {
        for provider in self.backends.values() {
            if provider.is_available().await {
                return true;
            }
        }
        false
    }

    async fn image_status(&self) -> Result<(bool, String), AgentError> {
        self.get(self.default)?.image_status().await
    }

    async fn rebuild_image(&self) -> Result<String, AgentError> {
        self.get(self.default)?.rebuild_image().await
    }

    async fn prepare_image(
        &self,
        image: Option<&str>,
        backend: Option<SandboxBackend>,
    ) -> Result<crate::ImagePrepareStatus, AgentError> {
        let backend = backend.unwrap_or(self.default);
        match self.backends.get(&backend) {
            Some(provider) => provider.prepare_image(image, Some(backend)).await,
            None => Ok(unregistered_backend_status(image, backend)),
        }
    }

    async fn image_prepare_status(
        &self,
        image: Option<&str>,
        backend: Option<SandboxBackend>,
    ) -> Result<crate::ImagePrepareStatus, AgentError> {
        let backend = backend.unwrap_or(self.default);
        match self.backends.get(&backend) {
            Some(provider) => provider.image_prepare_status(image, Some(backend)).await,
            None => Ok(unregistered_backend_status(image, backend)),
        }
    }

    async fn sync_drives(
        &self,
        drives: &[temps_workload_drives::DriveSpec],
    ) -> Result<Vec<temps_workload_drives::DriveMountStatus>, AgentError> {
        // Drives are mounted by the Docker backend, which binds them.
        match self.backends.get(&SandboxBackend::Docker) {
            Some(provider) => provider.sync_drives(drives).await,
            None => Ok(drives
                .iter()
                .map(|drive| temps_workload_drives::DriveMountStatus {
                    drive_id: drive.drive_id,
                    name: drive.name.clone(),
                    mounted: false,
                    error: Some(
                        "this host has no Docker sandbox backend, which is what mounts drives"
                            .to_string(),
                    ),
                })
                .collect()),
        }
    }

    async fn drive_capability(&self) -> temps_workload_drives::DriveHostCapability {
        match self.backends.get(&SandboxBackend::Docker) {
            Some(provider) => provider.drive_capability().await,
            None => temps_workload_drives::DriveHostCapability::unavailable(
                "this host has no Docker sandbox backend, which is what mounts drives",
                None,
            ),
        }
    }

    async fn remove_prepared_image(&self, image: &str) -> Result<crate::ImageRemoval, AgentError> {
        // Prepared images are Docker images.
        match self.backends.get(&SandboxBackend::Docker) {
            Some(provider) => provider.remove_prepared_image(image).await,
            None => Ok(crate::ImageRemoval::Unsupported),
        }
    }

    async fn rebuild_image_with_progress(
        &self,
        on_progress: tokio::sync::mpsc::Sender<String>,
    ) -> Result<String, AgentError> {
        self.get(self.default)?
            .rebuild_image_with_progress(on_progress)
            .await
    }

    async fn rootfs_report(&self) -> Result<super::RootfsReport, AgentError> {
        // Merge every backend's report; only Firecracker returns non-empty.
        let mut merged = super::RootfsReport::default();
        for provider in self.backends.values() {
            let r = provider.rootfs_report().await?;
            merged.cache_bytes += r.cache_bytes;
            merged.vm_bytes += r.vm_bytes;
            merged.cache.extend(r.cache);
            merged.vms.extend(r.vms);
        }
        Ok(merged)
    }

    async fn gc_rootfs(&self) -> Result<super::RootfsGcReport, AgentError> {
        let mut merged = super::RootfsGcReport::default();
        for provider in self.backends.values() {
            let r = provider.gc_rootfs().await?;
            merged.freed_bytes += r.freed_bytes;
            merged.removed_digests.extend(r.removed_digests);
        }
        Ok(merged)
    }
}

/// Status for a prepare asked of a backend this host has not registered.
fn unregistered_backend_status(
    image: Option<&str>,
    backend: SandboxBackend,
) -> crate::ImagePrepareStatus {
    crate::ImagePrepareStatus::unsupported(
        image.unwrap_or_default(),
        format!("the '{backend}' sandbox backend is not available on this host"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct RecordingProvider {
        backend: SandboxBackend,
        snapshots: AtomicUsize,
        restores: AtomicUsize,
        image_deletes: AtomicUsize,
        syncs: AtomicUsize,
    }

    impl RecordingProvider {
        fn new(backend: SandboxBackend) -> Self {
            Self {
                backend,
                snapshots: AtomicUsize::new(0),
                restores: AtomicUsize::new(0),
                image_deletes: AtomicUsize::new(0),
                syncs: AtomicUsize::new(0),
            }
        }

        fn handle(&self) -> SandboxHandle {
            SandboxHandle {
                node_id: None,
                sandbox_id: format!("{}-id", self.backend),
                sandbox_name: format!("{}-sandbox", self.backend),
                work_dir: "/home/temps/workspace".into(),
                backend: self.backend,
                image: "test-image".to_string(),
                conditions: Vec::new(),
            }
        }
    }

    #[async_trait]
    impl SandboxProvider for RecordingProvider {
        async fn service_access(
            &self,
            handle: &SandboxHandle,
            _: crate::service_access::ServiceAccessCommand,
        ) -> Result<crate::service_access::ServiceAccessReply, AgentError> {
            assert_eq!(handle.backend, self.backend);
            Ok(crate::service_access::ServiceAccessReply::Retired {
                target: crate::service_access::ServiceAccessTarget {
                    incarnation: "test-incarnation".into(),
                    container_id: handle.sandbox_id.clone(),
                },
            })
        }
        async fn create(&self, _config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
            Ok(self.handle())
        }

        async fn sync_workspace_to_host(
            &self,
            _handle: &SandboxHandle,
            _host_dir: &std::path::Path,
        ) -> Result<(), AgentError> {
            self.syncs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn exec(
            &self,
            _handle: &SandboxHandle,
            _cmd: Vec<String>,
            _env: HashMap<String, String>,
            _on_output: Option<OnEventCallback>,
        ) -> Result<SandboxExecResult, AgentError> {
            Ok(SandboxExecResult {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        async fn is_alive(&self, _handle: &SandboxHandle) -> Result<bool, AgentError> {
            Ok(true)
        }

        async fn write_file(
            &self,
            _handle: &SandboxHandle,
            _path: &str,
            _contents: &[u8],
            _mode: u32,
        ) -> Result<(), AgentError> {
            Ok(())
        }

        async fn read_file(
            &self,
            _handle: &SandboxHandle,
            _path: &str,
        ) -> Result<Vec<u8>, AgentError> {
            // The owning backend's name, so a test sees who answered.
            Ok(self.handle().sandbox_name.into_bytes())
        }

        async fn write_directory(
            &self,
            _handle: &SandboxHandle,
            _local_dir: &std::path::Path,
            _target_path: &str,
        ) -> Result<(), AgentError> {
            Ok(())
        }

        async fn kill_processes(
            &self,
            _handle: &SandboxHandle,
            _pattern: &str,
            _signal: KillSignal,
        ) -> Result<(), AgentError> {
            Ok(())
        }

        async fn destroy(
            &self,
            _handle: &SandboxHandle,
            _purge_volumes: bool,
        ) -> Result<(), AgentError> {
            Ok(())
        }

        async fn recover(&self, _run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
            Ok(None)
        }

        async fn take_snapshot(
            &self,
            _handle: &SandboxHandle,
            _label: Option<String>,
            _max_size_bytes: u64,
        ) -> Result<SnapshotArtifact, AgentError> {
            self.snapshots.fetch_add(1, Ordering::SeqCst);
            Ok(SnapshotArtifact {
                content_path: "/tmp/test-snapshot".into(),
                content_digest: "a".repeat(64),
                primary_digest: "a".repeat(64),
                size_bytes: 1,
                backend: self.backend,
                image_ref: None,
                image_id: None,
                workspace: None,
            })
        }

        async fn create_from_snapshot(
            &self,
            _artifact: &SnapshotArtifact,
            _config: SandboxCreateConfig,
        ) -> Result<SandboxHandle, AgentError> {
            self.restores.fetch_add(1, Ordering::SeqCst);
            Ok(self.handle())
        }

        async fn delete_image(&self, _image_ref: &str) -> Result<(), AgentError> {
            self.image_deletes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn supports_backend(&self, backend: SandboxBackend) -> bool {
            backend == self.backend
        }

        fn name(&self) -> &str {
            match self.backend {
                SandboxBackend::Docker => "docker-test",
                SandboxBackend::Firecracker => "firecracker-test",
                SandboxBackend::Microsandbox => "microsandbox-test",
                SandboxBackend::Local => "local-test",
            }
        }

        async fn is_available(&self) -> bool {
            true
        }

        async fn image_status(&self) -> Result<(bool, String), AgentError> {
            Ok((true, "test-image".to_string()))
        }

        async fn rebuild_image(&self) -> Result<String, AgentError> {
            Ok("test-image".to_string())
        }
    }

    fn create_config() -> SandboxCreateConfig {
        SandboxCreateConfig {
            drives: Vec::new(),
            node_id: None,
            owner_user_id: None,
            run_id: 1,
            container_name_override: None,
            host_work_dir: "/tmp/workspace".into(),
            workspace_volume: None,
            image: None,
            cpu_limit: None,
            memory_limit_mb: None,
            pids_limit: None,
            disk_size_mb: None,
            allow_docker: false,
            egress_policy: Default::default(),
            network_mode: Some("none".to_string()),
            env_vars: HashMap::new(),
            idle_timeout: Duration::from_secs(60),
            backend: None,
        }
    }

    fn router(
        docker: Arc<RecordingProvider>,
        firecracker: Arc<RecordingProvider>,
    ) -> RoutingSandboxProvider {
        let mut backends: HashMap<SandboxBackend, Arc<dyn SandboxProvider>> = HashMap::new();
        backends.insert(SandboxBackend::Docker, docker);
        backends.insert(SandboxBackend::Firecracker, firecracker);
        RoutingSandboxProvider::new(backends, SandboxBackend::Docker)
    }

    fn three_backend_router(
        docker: Arc<RecordingProvider>,
        firecracker: Arc<RecordingProvider>,
        microsandbox: Arc<RecordingProvider>,
    ) -> RoutingSandboxProvider {
        let mut backends: HashMap<SandboxBackend, Arc<dyn SandboxProvider>> = HashMap::new();
        backends.insert(SandboxBackend::Docker, docker);
        backends.insert(SandboxBackend::Firecracker, firecracker);
        backends.insert(SandboxBackend::Microsandbox, microsandbox);
        RoutingSandboxProvider::new(backends, SandboxBackend::Docker)
    }

    #[tokio::test]
    async fn create_dispatches_to_the_requested_microsandbox_backend() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let firecracker = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let microsandbox = Arc::new(RecordingProvider::new(SandboxBackend::Microsandbox));
        let router = three_backend_router(docker, firecracker, microsandbox.clone());

        let mut config = create_config();
        config.backend = Some(SandboxBackend::Microsandbox);
        let handle = router.create(config).await.unwrap();
        assert_eq!(handle.backend, SandboxBackend::Microsandbox);

        // Handle-based calls go to the backend stamped on the handle.
        let contents = router
            .read_file(&microsandbox.handle(), "/etc/hostname")
            .await
            .unwrap();
        assert_eq!(contents, b"microsandbox-sandbox");
        assert!(router.supports_backend(SandboxBackend::Microsandbox));
    }

    #[tokio::test]
    async fn workspace_sync_goes_to_the_handle_backend_only() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let firecracker = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let microsandbox = Arc::new(RecordingProvider::new(SandboxBackend::Microsandbox));
        let router =
            three_backend_router(docker.clone(), firecracker.clone(), microsandbox.clone());

        router
            .sync_workspace_to_host(&microsandbox.handle(), std::path::Path::new("/tmp/run-1"))
            .await
            .unwrap();
        assert_eq!(microsandbox.syncs.load(Ordering::SeqCst), 1);
        assert_eq!(docker.syncs.load(Ordering::SeqCst), 0);
        assert_eq!(firecracker.syncs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn requesting_unregistered_microsandbox_fails_instead_of_downgrading() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let firecracker = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let router = router(docker, firecracker);

        let mut config = create_config();
        config.backend = Some(SandboxBackend::Microsandbox);
        match router.create(config).await {
            Err(AgentError::SandboxCreationFailed {
                provider, reason, ..
            }) => {
                assert_eq!(provider, "microsandbox");
                assert!(
                    reason.contains("'microsandbox' is not available"),
                    "{reason}"
                );
                assert!(reason.contains("docker"), "{reason}");
            }
            Ok(handle) => panic!("silently created on {:?}", handle.backend),
            Err(other) => panic!("expected SandboxCreationFailed, got {other:?}"),
        }
        assert!(!router.supports_backend(SandboxBackend::Microsandbox));
    }

    #[tokio::test]
    async fn snapshot_delegates_to_the_handle_backend() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let firecracker = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let router = router(docker.clone(), firecracker.clone());

        let artifact = router
            .take_snapshot(&firecracker.handle(), None, 1024)
            .await
            .unwrap();

        assert_eq!(artifact.backend, SandboxBackend::Firecracker);
        assert_eq!(firecracker.snapshots.load(Ordering::SeqCst), 1);
        assert_eq!(docker.snapshots.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn restore_delegates_to_the_artifact_backend() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let firecracker = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let router = router(docker.clone(), firecracker.clone());
        let artifact = SnapshotArtifact {
            content_path: "/tmp/firecracker-snapshot".into(),
            content_digest: "b".repeat(64),
            primary_digest: "b".repeat(64),
            size_bytes: 1,
            backend: SandboxBackend::Firecracker,
            image_ref: None,
            image_id: None,
            workspace: None,
        };

        let handle = router
            .create_from_snapshot(&artifact, create_config())
            .await
            .unwrap();

        assert_eq!(handle.backend, SandboxBackend::Firecracker);
        assert_eq!(firecracker.restores.load(Ordering::SeqCst), 1);
        assert_eq!(docker.restores.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn image_delete_reaches_docker_when_router_is_active() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let firecracker = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let router = router(docker.clone(), firecracker);

        router
            .delete_image("temps-snapshot/test:latest")
            .await
            .unwrap();

        assert_eq!(docker.image_deletes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bounded_reads_go_to_the_owner_and_refuse_oversized_files() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let firecracker = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let router = router(docker.clone(), firecracker.clone());

        let contents = router
            .read_file_bounded(&firecracker.handle(), "/etc/hostname", 1024)
            .await
            .unwrap();
        assert_eq!(contents, b"firecracker-sandbox");

        // The trait default checks the size after reading.
        let err = router
            .read_file_bounded(&docker.handle(), "/etc/hostname", 4)
            .await
            .unwrap_err();
        match err {
            AgentError::Validation { message } => {
                assert!(message.contains("/etc/hostname"), "{message}");
                assert!(message.contains("docker-sandbox"), "{message}");
                assert!(message.contains("4 byte"), "{message}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
    }
    #[tokio::test]
    async fn service_access_uses_the_handle_backend_and_rejects_missing_backends() {
        let docker = Arc::new(RecordingProvider::new(SandboxBackend::Docker));
        let fc = Arc::new(RecordingProvider::new(SandboxBackend::Firecracker));
        let router = router(docker.clone(), fc.clone());
        for backend in [docker, fc] {
            router
                .service_access(
                    &backend.handle(),
                    crate::service_access::ServiceAccessCommand::Inspect,
                )
                .await
                .unwrap();
        }
        let missing = RecordingProvider::new(SandboxBackend::Microsandbox);
        assert!(router
            .service_access(
                &missing.handle(),
                crate::service_access::ServiceAccessCommand::Inspect
            )
            .await
            .is_err());
    }
}
