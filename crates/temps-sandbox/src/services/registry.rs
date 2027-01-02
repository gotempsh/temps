// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! In-memory map from sandbox internal ID → `SandboxHandle`. Keeps live
//! container handles for the lifetime of the server process.
//!
//! Separate from `temps_sandbox_providers::sandbox_registry::SandboxRegistry` because (a) we own
//! lifecycle differently (standalone sandboxes don't tie to agent runs)
//! and (b) `release` here marks the DB row "destroyed" rather than
//! deleting per-run data.
//!
//! # Post-restart behavior
//!
//! Every lifecycle method (`start`, `stop`, `restart`, `destroy`) MUST
//! locate the underlying container even when the in-memory handle map is
//! empty — which is the normal state after any server restart. The
//! registry does this by falling back to `recover_by_name` using the
//! sandbox's `public_id`. If neither the map nor recovery finds the
//! container, the method returns `SandboxNotFound` and does nothing.
//!
//! Silent no-ops (early-return `Ok(())` when the handle is missing) are
//! forbidden — they cause the DB row to drift from provider reality (e.g.
//! "DB says running, container is actually stopped or gone"), which then
//! makes the next `exec` call fail with NotFound and the user confused.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};

use temps_agent_core::error::AgentError;
use temps_sandbox_providers::{
    user::SANDBOX_CHOWN, RuntimeCompatibility, SandboxCreateConfig, SandboxHandle, SandboxProvider,
};

/// Outcome of [`StandaloneSandboxRegistry::probe`].
#[derive(Debug)]
pub enum VmProbe {
    /// The VM answered its liveness check.
    Alive(SandboxHandle),
    /// The provider answered and the VM is not running, or it has no trace of
    /// it (`SandboxNotRunning` / `SandboxNotFound`).
    Down(AgentError),
    /// The check itself failed (provider or node error): the VM may or may not
    /// be running.
    Unknown(AgentError),
}

/// Why a down VM is down, as far as the backend lets us say. Firecracker and
/// microsandbox VMMs are children of the Temps service, so a restart that kills
/// the service's whole control group (systemd's default) or a host reboot takes
/// them down; Docker containers and local processes are not, so that guess
/// would be wrong for them.
fn not_running_reason(backend: temps_sandbox_providers::SandboxBackend) -> String {
    use temps_sandbox_providers::SandboxBackend;
    match backend {
        SandboxBackend::Firecracker | SandboxBackend::Microsandbox => format!(
            "its {backend} VM process exited or was stopped (for example when the Temps service \
             restarted or the host rebooted)"
        ),
        SandboxBackend::Docker => "its container is stopped".to_string(),
        SandboxBackend::Local => "its process is not running".to_string(),
    }
}

/// Which sandboxes the control plane is deliberately taking down right now
/// (snapshot capture, restart, disk resize).
///
/// A planned stop makes the VM look exactly like a lost one to a concurrent
/// request, and the row still says `running` while it lasts. Whoever wants to
/// conclude "the VM is lost" must hold a shared claim, which cannot be taken
/// while a planned stop is in flight and keeps one from starting until the
/// conclusion is written. Entries exist only while somebody holds or awaits a
/// claim, so the map is bounded by the operations in flight.
#[derive(Default)]
struct PlannedDowntime {
    locks: std::sync::Mutex<HashMap<i32, Arc<RwLock<()>>>>,
}

impl PlannedDowntime {
    fn lock_for(&self, id: i32) -> Arc<RwLock<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(id).or_default().clone()
    }

    /// Drop the entry once nobody else references it. Called after the
    /// caller's own guard (and so its `Arc` clone) is gone.
    fn release(&self, id: i32) {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if locks.get(&id).is_some_and(|l| Arc::strong_count(l) == 1) {
            locks.remove(&id);
        }
    }
}

/// The lock guards are held only for their `Drop`.
#[allow(dead_code)] // variants hold their guard only for its Drop
enum Claim {
    Planned(tokio::sync::OwnedRwLockWriteGuard<()>),
    Observing(tokio::sync::OwnedRwLockReadGuard<()>),
}

/// Held for the whole of a planned stop-and-start of one sandbox. Dropping it
/// ends the planned downtime.
#[must_use = "the planned downtime ends when this guard is dropped"]
pub struct PlannedDowntimeGuard {
    claim: Option<Claim>,
    owner: Arc<PlannedDowntime>,
    id: i32,
}

/// Proof that no planned stop of the sandbox is running, and none can start
/// while it is held. See [`StandaloneSandboxRegistry::observe_unplanned`].
#[must_use = "the claim is released when this guard is dropped"]
pub struct UnplannedDowntimeClaim(#[allow(dead_code)] PlannedDowntimeGuard);

impl Drop for PlannedDowntimeGuard {
    fn drop(&mut self) {
        self.claim.take();
        self.owner.release(self.id);
    }
}

pub struct StandaloneSandboxRegistry {
    provider: Arc<dyn SandboxProvider>,
    handles: RwLock<HashMap<i32, SandboxHandle>>,
    runtime_compatibility: Mutex<HashMap<i32, (String, Instant, RuntimeCompatibility)>>,
    /// Sandboxes whose live provider handle was adopted in this server
    /// generation. Their previous Temps process may have died while a harness
    /// exec was active, so the first managed workspace operation must fence
    /// those provider CLIs before reusing the container.
    recovered_in_this_generation: RwLock<HashSet<i32>>,
    /// Serialize the first verified fence per recovered sandbox. The
    /// generation marker remains set while the future is in flight, making
    /// cancellation fail closed; concurrent callers wait here and re-check it.
    recovery_fence_locks: Mutex<HashMap<i32, Arc<Mutex<()>>>>,
    /// One handle recovery per sandbox at a time. Recovering re-checks the
    /// container's file ownership, which takes seconds on a large workspace;
    /// requests that arrive together (a chat opening several panels after a
    /// restart) wait for the first recovery and reuse its handle instead of
    /// each repeating it.
    recover_locks: Mutex<HashMap<i32, Arc<Mutex<()>>>>,
    /// Stop-then-start operations the control plane itself performs. See
    /// [`PlannedDowntime`].
    planned_downtime: Arc<PlannedDowntime>,
    /// Finds the node hosting a sandbox (ADR-048) when its handle has to be
    /// recovered by name. Required: without it a worker sandbox would be
    /// looked for on the control plane and silently reported missing.
    nodes: Arc<dyn SandboxNodeLookup>,
}

/// The handle of agent run `run_id`'s Docker container on `node_id`, by its
/// name (`temps-sandbox-<run>`), which Docker resolves to the container
/// holding it now.
fn agent_run_handle(node_id: Option<i32>, run_id: i32) -> SandboxHandle {
    let name = format!("temps-sandbox-{run_id}");
    SandboxHandle {
        node_id,
        sandbox_id: name.clone(),
        sandbox_name: name,
        work_dir: std::path::PathBuf::from("/home/temps/workspace"),
        backend: temps_sandbox_providers::SandboxBackend::Docker,
        image: String::new(),
        conditions: Vec::new(),
    }
}

/// Why a sandbox on a backend this host has not registered cannot be reached,
/// and what brings it back.
fn unregistered_backend_reason(
    public_id: &str,
    backend: temps_sandbox_providers::SandboxBackend,
) -> String {
    use temps_sandbox_providers::SandboxBackend;
    let fix = match backend {
        SandboxBackend::Firecracker | SandboxBackend::Microsandbox => format!(
            "Check the backend's status on the sandbox settings page, run `temps {backend} \
             setup` if it asks for it, and restart Temps"
        ),
        SandboxBackend::Docker | SandboxBackend::Local => format!(
            "Check the backend's status on the sandbox settings page and make sure {backend} \
             is available to Temps, then restart Temps"
        ),
    };
    format!(
        "sandbox {public_id} was created on the {backend} backend, which is not available on \
         this host, so it cannot be reached. The sandbox and its data are left as they are. {fix}"
    )
}

/// Which node hosts a sandbox, by its internal id (ADR-048).
#[async_trait::async_trait]
pub trait SandboxNodeLookup: Send + Sync {
    /// `Ok(None)` = the control plane (or no such row).
    async fn node_of(&self, sandbox_id: i32) -> Result<Option<i32>, AgentError>;

    /// The backend the sandbox's row was created on (`"microsandbox"`, ...),
    /// or `Ok(None)` when the row has none recorded (or does not exist).
    /// Read only when a recovery finds nothing, to tell a VM that is gone
    /// from one whose backend is not running on this host.
    async fn backend_of(&self, sandbox_id: i32) -> Result<Option<String>, AgentError> {
        let _ = sandbox_id;
        Ok(None)
    }
}

/// The production lookup: the sandbox row's `node_id`.
#[async_trait::async_trait]
impl SandboxNodeLookup for sea_orm::DatabaseConnection {
    async fn node_of(&self, sandbox_id: i32) -> Result<Option<i32>, AgentError> {
        use sea_orm::EntityTrait;
        Ok(temps_entities::sandboxes::Entity::find_by_id(sandbox_id)
            .one(self)
            .await
            .map_err(AgentError::Database)?
            .and_then(|row| row.node_id))
    }

    async fn backend_of(&self, sandbox_id: i32) -> Result<Option<String>, AgentError> {
        use sea_orm::EntityTrait;
        Ok(temps_entities::sandboxes::Entity::find_by_id(sandbox_id)
            .one(self)
            .await
            .map_err(AgentError::Database)?
            .and_then(|row| row.backend))
    }
}

/// Every sandbox is on the control plane. For tests that only exercise
/// local sandboxes.
#[cfg(test)]
pub(crate) struct ControlPlaneOnly;

#[cfg(test)]
#[async_trait::async_trait]
impl SandboxNodeLookup for ControlPlaneOnly {
    async fn node_of(&self, _sandbox_id: i32) -> Result<Option<i32>, AgentError> {
        Ok(None)
    }
}

const STARTUP_RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const RUNTIME_COMPATIBILITY_TTL: Duration = Duration::from_secs(30);

impl StandaloneSandboxRegistry {
    pub fn new(provider: Arc<dyn SandboxProvider>, nodes: Arc<dyn SandboxNodeLookup>) -> Self {
        Self {
            provider,
            handles: RwLock::new(HashMap::new()),
            runtime_compatibility: Mutex::new(HashMap::new()),
            recovered_in_this_generation: RwLock::new(HashSet::new()),
            recovery_fence_locks: Mutex::new(HashMap::new()),
            recover_locks: Mutex::new(HashMap::new()),
            planned_downtime: Arc::new(PlannedDowntime::default()),
            nodes,
        }
    }

    /// A registry whose sandboxes are all on the control plane (tests).
    #[cfg(test)]
    pub(crate) fn local_only(provider: Arc<dyn SandboxProvider>) -> Self {
        Self::new(provider, Arc::new(ControlPlaneOnly))
    }

    /// Node hosting sandbox `id` according to its row (`None` = local).
    async fn node_of(&self, id: i32) -> Result<Option<i32>, AgentError> {
        self.nodes.node_of(id).await
    }

    pub fn provider(&self) -> &dyn SandboxProvider {
        self.provider.as_ref()
    }

    pub fn provider_arc(&self) -> Arc<dyn SandboxProvider> {
        self.provider.clone()
    }

    pub async fn runtime_compatibility(
        &self,
        id: i32,
        public_id: &str,
    ) -> Result<RuntimeCompatibility, AgentError> {
        let handle = self.get(id, public_id).await?;
        if let Some((container_id, checked_at, status)) =
            self.runtime_compatibility.lock().await.get(&id)
        {
            if container_id == &handle.sandbox_id
                && checked_at.elapsed() < RUNTIME_COMPATIBILITY_TTL
            {
                return Ok(status.clone());
            }
        }
        let status = self.provider.check_agent_runtime(&handle).await?;
        self.runtime_compatibility
            .lock()
            .await
            .insert(id, (handle.sandbox_id, Instant::now(), status.clone()));
        Ok(status)
    }

    /// Create and register a new sandbox for the given internal ID.
    pub async fn create(&self, config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
        let id = config.run_id;
        let handle = self.provider.create(config).await?;
        self.handles.write().await.insert(id, handle.clone());
        self.recovered_in_this_generation.write().await.remove(&id);
        Ok(handle)
    }

    /// Create a sandbox from a snapshot artifact (ADR-037). Registers the
    /// handle identically to `create` — the difference is only at the
    /// provider level (image is loaded from the tarball if not present).
    pub async fn create_from_snapshot(
        &self,
        artifact: &temps_sandbox_providers::SnapshotArtifact,
        config: SandboxCreateConfig,
    ) -> Result<SandboxHandle, AgentError> {
        let id = config.run_id;
        let handle = self.provider.create_from_snapshot(artifact, config).await?;
        self.handles.write().await.insert(id, handle.clone());
        self.recovered_in_this_generation.write().await.remove(&id);
        Ok(handle)
    }

    /// The containers on the sandbox's data network, or `None` when it has no
    /// such network. A sandbox whose compute is gone has nothing left that
    /// could use one.
    pub async fn application_network_containers(
        &self,
        id: i32,
        public_id: &str,
        network_name: &str,
    ) -> Result<Option<Vec<String>>, AgentError> {
        match self.get_or_recover(id, public_id).await {
            Ok(handle) => {
                self.provider
                    .application_network_containers(&handle, network_name)
                    .await
            }
            Err(AgentError::SandboxNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Reconcile the isolated data-plane network for an application workspace.
    pub async fn configure_application_network(
        &self,
        id: i32,
        public_id: &str,
        network_name: &str,
        service_containers: &[String],
    ) -> Result<(), AgentError> {
        let handle = self.get_or_recover(id, public_id).await?;
        self.provider
            .configure_application_network(&handle, network_name, service_containers)
            .await
    }

    /// Replace compute while retaining provider-managed persistent volumes.
    /// The caller owns the durable host workspace and database state.
    pub async fn rebuild(
        &self,
        id: i32,
        public_id: &str,
        config: SandboxCreateConfig,
    ) -> Result<SandboxHandle, AgentError> {
        if let Ok(handle) = self.get_or_recover(id, public_id).await {
            self.provider.destroy(&handle, false).await?;
        }
        self.handles.write().await.remove(&id);
        let handle = self.provider.create(config).await?;
        self.handles.write().await.insert(id, handle.clone());
        self.recovered_in_this_generation.write().await.remove(&id);
        Ok(handle)
    }

    /// Switch compute after the caller has independently verified the new image.
    /// A failed replacement recreates the previous image against the same
    /// persistent volumes before the error is returned.
    pub async fn replace_with_rollback(
        &self,
        id: i32,
        public_id: &str,
        replacement: SandboxCreateConfig,
        previous: SandboxCreateConfig,
    ) -> Result<SandboxHandle, AgentError> {
        let old = self.get_or_recover(id, public_id).await?;
        self.provider.destroy(&old, false).await?;
        self.handles.write().await.remove(&id);
        match self.provider.create(replacement).await {
            Ok(handle) => {
                self.handles.write().await.insert(id, handle.clone());
                self.recovered_in_this_generation.write().await.remove(&id);
                Ok(handle)
            }
            Err(replacement_error) => {
                match self.provider.create(previous).await {
                    Ok(handle) => {
                        self.handles.write().await.insert(id, handle);
                        self.recovered_in_this_generation.write().await.remove(&id);
                        Err(replacement_error)
                    }
                    Err(rollback_error) => Err(AgentError::SandboxCreationFailed {
                        run_id: id,
                        provider: self.provider.name().to_string(),
                        reason: format!(
                            "runtime update for sandbox {public_id} failed: {replacement_error}; rollback also failed: {rollback_error}"
                        ),
                    }),
                }
            }
        }
    }

    pub async fn restore(
        &self,
        id: i32,
        public_id: &str,
        artifact: &temps_sandbox_providers::SnapshotArtifact,
        config: SandboxCreateConfig,
    ) -> Result<SandboxHandle, AgentError> {
        if let Ok(handle) = self.get_or_recover(id, public_id).await {
            self.provider.destroy(&handle, false).await?;
        }
        self.handles.write().await.remove(&id);
        let handle = self.provider.create_from_snapshot(artifact, config).await?;
        self.handles.write().await.insert(id, handle.clone());
        self.recovered_in_this_generation.write().await.remove(&id);
        Ok(handle)
    }

    pub async fn normalize_workspace_path(
        &self,
        id: i32,
        public_id: &str,
        container_path: &str,
    ) -> Result<(), AgentError> {
        let handle = self.get(id, public_id).await?;
        let result = self
            .provider
            .exec_as_root(
                &handle,
                vec![
                    "chown".to_string(),
                    "-R".to_string(),
                    SANDBOX_CHOWN.to_string(),
                    container_path.to_string(),
                ],
                HashMap::new(),
                None,
            )
            .await?;
        if result.exit_code != 0 {
            return Err(AgentError::SandboxExecFailed {
                run_id: id,
                sandbox_id: public_id.to_string(),
                reason: format!(
                    "normalize workspace path ownership failed with exit {}: {}",
                    result.exit_code,
                    result.stderr.trim()
                ),
            });
        }
        Ok(())
    }

    /// Strip the `sbx_` prefix from a public ID to get the container
    /// label the provider indexes by. Docker-side container names are
    /// `temps-sandbox-<hex>` where `<hex>` is the label returned here.
    fn label_for(public_id: &str) -> &str {
        public_id.strip_prefix("sbx_").unwrap_or(public_id)
    }

    /// Core handle resolution used by every lifecycle op. Checks the
    /// in-memory map first; if that misses, asks the provider to recover
    /// the handle by container name (i.e. by `public_id`). Either way the
    /// handle is re-inserted into the map on success so subsequent calls
    /// are fast.
    ///
    /// Returns `SandboxNotFound` only when the container genuinely isn't
    /// known to the provider (inspect returned `None`). Importantly, this
    /// does NOT reject stopped containers — `recover_container` on the
    /// provider side returns handles for stopped sandboxes too, so lifecycle
    /// ops like `start` can act on them. Callers that need the container
    /// to be running (e.g. `exec`) must check separately.
    pub(crate) async fn get_or_recover(
        &self,
        id: i32,
        public_id: &str,
    ) -> Result<SandboxHandle, AgentError> {
        if let Some(h) = self.handles.read().await.get(&id).cloned() {
            return Ok(h);
        }
        let recover_lock = {
            let mut locks = self.recover_locks.lock().await;
            locks
                .entry(id)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _recover_guard = recover_lock.lock().await;
        // Whoever held the lock before us may have recovered it already.
        if let Some(h) = self.handles.read().await.get(&id).cloned() {
            return Ok(h);
        }
        let label = Self::label_for(public_id);
        let node_id = self.node_of(id).await?;
        match self.provider.recover_by_name_on(node_id, label).await? {
            Some(recovered) => {
                self.handles.write().await.insert(id, recovered.clone());
                self.recovered_in_this_generation.write().await.insert(id);
                Ok(recovered)
            }
            None => {
                // Only the control plane's own answer can be the backend
                // missing here; a worker's providers are its own.
                if node_id.is_none() {
                    self.ensure_local_backend_registered(id, public_id).await?;
                }
                Err(AgentError::SandboxNotFound {
                    run_id: id,
                    sandbox: format!("{} (container {})", public_id, label),
                })
            }
        }
    }

    /// Fail with `SandboxProviderUnavailable` when the backend the row was
    /// created on is not registered on this host.
    ///
    /// A recovery that finds nothing normally proves the VM is gone, and
    /// callers act on that: the startup reconciliation and the liveness check
    /// mark the row stopped, `destroy` marks it destroyed without removing
    /// anything, a workspace is re-created. None of that is true when the
    /// backend itself did not come up (a microsandbox or Firecracker runtime
    /// that is missing, mismatched after an upgrade, or without KVM): its VMs
    /// and their disks are still on the host, merely unreachable until the
    /// backend is set up again. Reporting the backend as unavailable leaves
    /// every row and every VM as it is and tells the operator what to fix.
    async fn ensure_local_backend_registered(
        &self,
        id: i32,
        public_id: &str,
    ) -> Result<(), AgentError> {
        let Some(recorded) = self.nodes.backend_of(id).await? else {
            return Ok(());
        };
        let Ok(backend) = recorded.parse::<temps_sandbox_providers::SandboxBackend>() else {
            return Ok(());
        };
        if self.provider.supports_backend(backend) {
            return Ok(());
        }
        tracing::warn!(
            sandbox_id = public_id,
            internal_id = id,
            backend = %backend,
            "Sandbox was created on a backend that is not available on this host; leaving its row and VM untouched"
        );
        Err(AgentError::SandboxProviderUnavailable {
            provider: backend.to_string(),
            reason: unregistered_backend_reason(public_id, backend),
        })
    }

    /// Look up an existing handle for use by exec/read/write. Verifies
    /// liveness — returns `SandboxNotRunning` (naming the backend and why)
    /// if the VM or container is known but stopped, because non-lifecycle
    /// operations need a running sandbox. `SandboxNotFound` is only for a
    /// provider that has no trace of it at all. Lifecycle operations (`start`/`stop`/`restart`/`destroy`)
    /// use `get_or_recover` directly instead. A liveness check that fails
    /// outright is handled by [`Self::liveness_failure`]: `SandboxNotFound`
    /// for a local sandbox, the provider's error for a worker sandbox.
    ///
    /// `public_id` is the full `sbx_<hex>` identifier. The registry
    /// derives the container label from it so recovery after a server
    /// restart finds the container by name.
    pub async fn get(&self, id: i32, public_id: &str) -> Result<SandboxHandle, AgentError> {
        match self.probe(id, public_id).await {
            VmProbe::Alive(handle) => Ok(handle),
            VmProbe::Down(error) | VmProbe::Unknown(error) => Err(error),
        }
    }

    /// [`Self::get`] that also says whether the error proves the VM is gone.
    /// Callers that act on that (reconciling a row to `stopped`) must not act
    /// on [`VmProbe::Unknown`]: a liveness check that errors, or a worker that
    /// cannot be reached, says nothing about whether the VM is running.
    pub async fn probe(&self, id: i32, public_id: &str) -> VmProbe {
        let handle = match self.get_or_recover(id, public_id).await {
            Ok(handle) => handle,
            // The control-plane provider answered and has no trace of the VM.
            // A worker's "not found" is a reply over the network from a node
            // that may be misrouted or mid-restart, so it is not proof.
            Err(error @ AgentError::SandboxNotFound { .. }) => {
                return match self.node_of(id).await {
                    Ok(None) => VmProbe::Down(error),
                    Ok(Some(_)) | Err(_) => VmProbe::Unknown(error),
                };
            }
            Err(error) => return VmProbe::Unknown(error),
        };
        match self.provider.is_alive(&handle).await {
            Ok(true) => VmProbe::Alive(handle),
            Ok(false) => VmProbe::Down(Self::not_running(id, public_id, &handle)),
            Err(error) => VmProbe::Unknown(Self::liveness_failure(id, public_id, &handle, error)),
        }
    }

    /// The provider answered the liveness check and the VM is down.
    /// Typical causes: the Temps service was restarted (a systemd unit that
    /// kills its whole control group takes Firecracker/microsandbox VMs with
    /// it), the host rebooted, or the VMM crashed or was OOM-killed.
    fn not_running(id: i32, public_id: &str, handle: &SandboxHandle) -> AgentError {
        tracing::warn!(
            sandbox_id = public_id,
            internal_id = id,
            backend = %handle.backend,
            node_id = ?handle.node_id,
            container = %handle.sandbox_name,
            "Sandbox VM is not running"
        );
        AgentError::SandboxNotRunning {
            run_id: id,
            sandbox_id: public_id.to_string(),
            container: handle.sandbox_name.clone(),
            backend: handle.backend.to_string(),
            reason: not_running_reason(handle.backend),
        }
    }

    /// What a failed liveness check means depends on where the sandbox
    /// lives, which the handle's `node_id` records (the routing provider
    /// dispatches `is_alive` on that same field).
    ///
    /// - **Worker node** (ADR-048): the error is passed through. It is
    ///   typically `SandboxNodeUnavailable` — the sandbox still exists on a
    ///   node we cannot reach, so reporting it missing would make callers
    ///   wake, re-create or clean it up while it is alive over there.
    /// - **Control plane**: the error becomes `SandboxNotFound`, as before
    ///   ADR-048. A local Docker check fails when, for example, stopping a
    ///   container whose isolation policy is stale fails; the sandbox is not
    ///   usable either way, and `SandboxNotFound` is what lets `resolve_id`
    ///   wake a workspace instead of failing every request.
    fn liveness_failure(
        id: i32,
        public_id: &str,
        handle: &SandboxHandle,
        error: AgentError,
    ) -> AgentError {
        match handle.node_id {
            Some(node_id) => {
                tracing::warn!(
                    sandbox_id = public_id,
                    internal_id = id,
                    node_id,
                    container = %handle.sandbox_name,
                    error = %error,
                    "Liveness check for a worker-node sandbox failed; reporting the failure, not a missing sandbox"
                );
                error
            }
            None => {
                tracing::warn!(
                    sandbox_id = public_id,
                    internal_id = id,
                    container = %handle.sandbox_name,
                    error = %error,
                    "Liveness check for a local sandbox failed; treating it as not running"
                );
                AgentError::SandboxNotFound {
                    run_id: id,
                    sandbox: format!(
                        "{} (liveness check for container {} failed: {})",
                        public_id, handle.sandbox_name, error
                    ),
                }
            }
        }
    }

    /// Remove the handle from the registry and destroy the underlying
    /// container + volumes. Uses `get_or_recover` so post-restart destroy
    /// still reaches the container (pre-fix this was a silent no-op after
    /// a restart and leaked the container + volumes on every re-deploy).
    /// Returning `Ok(())` on already-gone containers keeps the call
    /// idempotent for callers driving cleanup.
    pub async fn destroy(&self, id: i32, public_id: &str) -> Result<(), AgentError> {
        let handle = match self.get_or_recover(id, public_id).await {
            Ok(h) => h,
            Err(AgentError::SandboxNotFound { .. }) => {
                // No container to remove — treat as already destroyed. The
                // caller will still transition the DB row to "destroyed".
                //
                // The container being gone does not mean everything is: a
                // failed create or a manual `docker rm` leaves the isolated
                // network (and the subnet it pins) behind, and `provider
                // .destroy` is never reached without a handle. Release those
                // here so deleting the sandbox always frees its network.
                self.handles.write().await.remove(&id);
                self.recovered_in_this_generation.write().await.remove(&id);
                match self.node_of(id).await {
                    Ok(node_id) => {
                        if let Err(error) = self
                            .provider
                            .release_orphaned_resources_on(node_id, Self::label_for(public_id))
                            .await
                        {
                            tracing::warn!(
                                sandbox_id = %public_id,
                                internal_id = id,
                                "Failed to release leftover resources of removed sandbox: {error}"
                            );
                        }
                    }
                    Err(error) => tracing::warn!(
                        sandbox_id = %public_id,
                        internal_id = id,
                        "Could not resolve the node of removed sandbox to release its leftover resources: {error}"
                    ),
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if let Err(e) = self.provider.destroy(&handle, true).await {
            tracing::warn!(
                "Failed to destroy standalone sandbox {} (internal id {}): {}",
                handle.sandbox_name,
                id,
                e
            );
            return Err(e);
        }
        self.handles.write().await.remove(&id);
        self.recovered_in_this_generation.write().await.remove(&id);
        Ok(())
    }

    /// Stop the container without destroying it. For lifecycle transitions
    /// that pause a sandbox. Callers own the DB state.
    ///
    /// Falls back to `recover_by_name` when the in-memory handle is gone
    /// (e.g. after a server restart). Returns `SandboxNotFound` if no
    /// container exists — the caller must NOT transition the DB row to
    /// "stopped" in that case or the record will lie about what's running.
    pub async fn stop(&self, id: i32, public_id: &str) -> Result<(), AgentError> {
        let handle = self.get_or_recover(id, public_id).await?;
        self.provider.stop(&handle).await
    }

    /// Start a previously-stopped container without re-creating it. Same
    /// recovery behavior as `stop`: the in-memory miss is expected after
    /// a server restart, and we must actually reach the provider — a
    /// silent no-op here used to flip the DB to "running" while the
    /// container stayed stopped, which made the next exec fail with a
    /// baffling NotFound.
    pub async fn start(&self, id: i32, public_id: &str) -> Result<(), AgentError> {
        let handle = self.get_or_recover(id, public_id).await?;
        self.provider.start(&handle).await
    }

    /// Restart a container (stop + start) preserving its filesystem.
    /// Same post-restart recovery as `start`/`stop`.
    pub async fn restart(&self, id: i32, public_id: &str) -> Result<(), AgentError> {
        let _planned = self.begin_planned_downtime(id).await;
        let handle = self.get_or_recover(id, public_id).await?;
        self.provider.restart(&handle).await
    }

    /// Mark the sandbox as being taken down on purpose until the returned
    /// guard is dropped. Waits for any other planned stop or pending
    /// conclusion about the sandbox. Callers that stop and start a VM without
    /// going through [`Self::restart`] / [`Self::resize_disk`] (snapshot
    /// capture) hold this around the whole stop-to-start window.
    pub async fn begin_planned_downtime(&self, id: i32) -> PlannedDowntimeGuard {
        // The guard exists before the wait so that a caller dropped while
        // queued (client disconnect, timeout) still runs `release` and does
        // not leave an idle entry in the map. It is declared before the lock
        // handle, so the handle's clone is gone by the time `release` counts.
        let mut guard = PlannedDowntimeGuard {
            claim: None,
            owner: self.planned_downtime.clone(),
            id,
        };
        let lock = self.planned_downtime.lock_for(id);
        guard.claim = Some(Claim::Planned(lock.write_owned().await));
        guard
    }

    /// Claim the right to conclude that a sandbox's VM was lost. `None` while
    /// a planned stop of that sandbox is in flight: its VM being down says
    /// nothing, and the operation will start it again. While the claim is
    /// held no planned stop can begin, so a liveness check made after taking
    /// it describes a VM nobody is about to stop.
    pub fn observe_unplanned(&self, id: i32) -> Option<UnplannedDowntimeClaim> {
        let claim = self.planned_downtime.lock_for(id).try_read_owned();
        match claim {
            Ok(claim) => Some(UnplannedDowntimeClaim(PlannedDowntimeGuard {
                claim: Some(Claim::Observing(claim)),
                owner: self.planned_downtime.clone(),
                id,
            })),
            Err(_) => {
                self.planned_downtime.release(id);
                None
            }
        }
    }

    /// Apply an egress policy to the sandbox's compute. Same recovery as
    /// [`Self::start`]. Callers serialize it with other compute changes
    /// through [`Self::begin_planned_downtime`].
    pub async fn set_egress_policy(
        &self,
        id: i32,
        public_id: &str,
        policy: &temps_sandbox_providers::SandboxEgressPolicy,
    ) -> Result<(), AgentError> {
        let handle = self.get_or_recover(id, public_id).await?;
        self.provider.set_egress_policy(&handle, policy).await
    }

    /// [`Self::set_egress_policy`] for sandbox `id` that agent run `run_id`
    /// started on the Docker backend. Its container is named after the run,
    /// not the public id, and its handle lives with the run rather than in
    /// this registry, so the container is reached by that name: Docker
    /// resolves a name to whatever container holds it now, so a replaced
    /// container is never mistaken for the old one. Nothing is recovered
    /// (recovery walks the workspace) and nothing is kept here, so this
    /// registry's own lifecycle calls never take it for a standalone
    /// sandbox. Callers serialize it as for [`Self::set_egress_policy`].
    pub async fn set_agent_run_egress_policy(
        &self,
        id: i32,
        run_id: i32,
        policy: &temps_sandbox_providers::SandboxEgressPolicy,
    ) -> Result<(), AgentError> {
        let node_id = self.node_of(id).await?;
        let handle = agent_run_handle(node_id, run_id);
        self.provider.set_egress_policy(&handle, policy).await
    }

    /// Grow the sandbox's root disk (Firecracker only). Same recovery.
    pub async fn resize_disk(
        &self,
        id: i32,
        public_id: &str,
        new_size_mb: u64,
    ) -> Result<(), AgentError> {
        let _planned = self.begin_planned_downtime(id).await;
        let handle = self.get_or_recover(id, public_id).await?;
        self.provider.resize_disk(&handle, new_size_mb).await
    }

    /// Recover handles for sandboxes that were running when the server
    /// last stopped. Called on startup. Unlike `StandaloneSandboxRegistry::get`,
    /// this doesn't error on missing containers — it just skips them and
    /// returns the count of successfully recovered handles so the plugin
    /// can log a summary.
    ///
    /// `entries` pairs each sandbox's internal numeric id with its
    /// container label (hex suffix of `public_id`). The provider looks
    /// up by label; the registry keys by numeric id for in-memory lookup.
    pub async fn recover_active(&self, entries: &[(i32, String)]) -> usize {
        let entries: Vec<(i32, String, Option<i32>)> = entries
            .iter()
            .map(|(id, label)| (*id, label.clone(), None))
            .collect();
        self.recover_active_on_nodes(&entries).await
    }

    /// Like [`Self::recover_active`], with the node hosting each sandbox
    /// (`None` = local) so worker sandboxes are recovered from their node.
    pub async fn recover_active_on_nodes(&self, entries: &[(i32, String, Option<i32>)]) -> usize {
        self.recover_active_with_timeout(entries, STARTUP_RECOVERY_TIMEOUT)
            .await
    }

    async fn recover_active_with_timeout(
        &self,
        entries: &[(i32, String, Option<i32>)],
        timeout: Duration,
    ) -> usize {
        let mut recovered = 0;
        for (id, label, node_id) in entries {
            match tokio::time::timeout(timeout, self.provider.recover_by_name_on(*node_id, label))
                .await
            {
                Ok(Ok(Some(handle))) => {
                    self.handles.write().await.insert(*id, handle);
                    self.recovered_in_this_generation.write().await.insert(*id);
                    recovered += 1;
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    tracing::warn!(
                        "Failed to recover standalone sandbox for id {} ({}): {}",
                        id,
                        label,
                        e
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        "Timed out after {:?} recovering standalone sandbox for id {} ({}) — \
                         startup will continue and lifecycle operations will retry recovery lazily",
                        timeout,
                        id,
                        label
                    );
                }
            }
        }
        recovered
    }

    /// Fence provider CLI processes that may have outlived the previous Temps
    /// server process. This is deliberately narrower than restarting the
    /// container: user dev servers, terminals, and other background work keep
    /// running, while only the three command shapes launched by the managed
    /// harness runtime are terminated before a new turn or model probe starts.
    ///
    /// A per-sandbox lock makes concurrent callers await the same fence. The
    /// generation marker is removed only after the provider verifies that the
    /// complete matching process trees are gone. Provider failure, timeout,
    /// or future cancellation leaves the marker intact so the next managed
    /// operation retries and fails closed until fencing succeeds.
    pub async fn fence_recovered_harness_processes(
        &self,
        id: i32,
        public_id: &str,
    ) -> Result<(), AgentError> {
        let fence_lock = {
            let mut locks = self.recovery_fence_locks.lock().await;
            locks
                .entry(id)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _fence_guard = fence_lock.lock().await;

        if !self.recovered_in_this_generation.read().await.contains(&id) {
            return Ok(());
        }
        let handle = self.get_or_recover(id, public_id).await?;
        self.provider
            .fence_process_trees(
                &handle,
                &[
                    r"(^|/)claude --print( |$)",
                    r"(^|/)codex exec( |$)",
                    r"(^|/)opencode run( |$)",
                ],
            )
            .await?;
        self.recovered_in_this_generation.write().await.remove(&id);
        Ok(())
    }

    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }
}

#[cfg(test)]
mod tests {
    //! These tests pin down the "lifecycle ops survive a server restart"
    //! invariant. The earlier version of the registry silently returned
    //! `Ok(())` when the in-memory handle map missed, which made
    //! `resume_sandbox` flip the DB row to "running" while never actually
    //! calling `docker start` on the container. The next exec then got a
    //! baffling NotFound. If any of these tests start failing, we've
    //! regressed on that invariant — please fix the registry, not the
    //! test.
    use super::*;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use temps_agent_core::OnEventCallback;
    use temps_sandbox_providers::{SandboxExecResult, SandboxHandle};

    /// What [`FakeProvider::is_alive`] answers.
    #[derive(Clone, Copy)]
    enum Liveness {
        Running,
        /// The container exists but is stopped (`Ok(false)`).
        Stopped,
        /// The check itself fails, like a local Docker quarantine failure.
        CheckFails,
        /// The check fails because the hosting worker node is offline.
        NodeUnreachable,
    }

    /// Fake provider that records how many times each lifecycle method
    /// was called, and whether `recover_by_name` succeeded for a given
    /// label. Implements only what the registry touches — the full
    /// trait has many more methods but they're either never called by
    /// the registry or have default impls in the trait.
    struct FakeProvider {
        /// Containers the provider "knows about" — maps label to sandbox_id.
        /// Configure per-test via `with_known`.
        known: HashMap<String, String>,
        starts: AtomicUsize,
        stops: AtomicUsize,
        restarts: AtomicUsize,
        destroys: AtomicUsize,
        create_failures_remaining: AtomicUsize,
        fence_patterns: std::sync::Mutex<Vec<Vec<String>>>,
        fence_attempts: AtomicUsize,
        fence_failures_remaining: AtomicUsize,
        fence_gate: Option<Arc<tokio::sync::Semaphore>>,
        recovery_delay: Duration,
        /// What `is_alive` answers.
        liveness: Liveness,
        /// Node each `recover_by_name_on` call was routed to.
        recovered_on: std::sync::Mutex<Vec<Option<i32>>>,
        /// `(node, container name)` of every `release_orphaned_resources_on`.
        released: std::sync::Mutex<Vec<(Option<i32>, String)>>,
        /// Whether releasing leftovers fails, like a daemon that is down.
        release_fails: bool,
        /// `(node, sandbox id)` of every egress policy applied.
        egress_applied: std::sync::Mutex<Vec<(Option<i32>, String)>>,
        /// How many egress policy changes fail before they succeed.
        egress_failures_remaining: AtomicUsize,
        /// Backends this provider has not registered (like a microsandbox
        /// runtime that failed its startup probe).
        unregistered: Vec<temps_sandbox_providers::SandboxBackend>,
    }

    impl FakeProvider {
        fn new() -> Self {
            Self {
                known: HashMap::new(),
                starts: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
                restarts: AtomicUsize::new(0),
                destroys: AtomicUsize::new(0),
                create_failures_remaining: AtomicUsize::new(0),
                fence_patterns: std::sync::Mutex::new(Vec::new()),
                fence_attempts: AtomicUsize::new(0),
                fence_failures_remaining: AtomicUsize::new(0),
                fence_gate: None,
                recovery_delay: Duration::ZERO,
                liveness: Liveness::Running,
                recovered_on: std::sync::Mutex::new(Vec::new()),
                released: std::sync::Mutex::new(Vec::new()),
                release_fails: false,
                egress_applied: std::sync::Mutex::new(Vec::new()),
                egress_failures_remaining: AtomicUsize::new(0),
                unregistered: Vec::new(),
            }
        }

        fn without_backend(mut self, backend: temps_sandbox_providers::SandboxBackend) -> Self {
            self.unregistered.push(backend);
            self
        }

        fn with_liveness(mut self, liveness: Liveness) -> Self {
            self.liveness = liveness;
            self
        }

        fn with_known(mut self, label: &str) -> Self {
            self.known
                .insert(label.to_string(), format!("docker-id-{}", label));
            self
        }

        fn with_recovery_delay(mut self, delay: Duration) -> Self {
            self.recovery_delay = delay;
            self
        }

        fn with_create_failures(self, failures: usize) -> Self {
            self.create_failures_remaining
                .store(failures, Ordering::SeqCst);
            self
        }

        fn with_fence_failures(self, failures: usize) -> Self {
            self.fence_failures_remaining
                .store(failures, Ordering::SeqCst);
            self
        }

        fn with_fence_gate(mut self, gate: Arc<tokio::sync::Semaphore>) -> Self {
            self.fence_gate = Some(gate);
            self
        }
    }

    #[async_trait]
    impl SandboxProvider for FakeProvider {
        fn supports_backend(&self, backend: temps_sandbox_providers::SandboxBackend) -> bool {
            !self.unregistered.contains(&backend)
        }

        async fn create(&self, config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
            if self
                .create_failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(AgentError::SandboxCreationFailed {
                    run_id: config.run_id,
                    provider: "fake".to_string(),
                    reason: "injected create failure".to_string(),
                });
            }
            Ok(SandboxHandle {
                node_id: None,
                sandbox_id: format!("docker-id-{}", config.run_id),
                sandbox_name: format!("temps-sandbox-{}", config.run_id),
                work_dir: PathBuf::from("/workspace"),
                backend: temps_sandbox_providers::SandboxBackend::Docker,
                image: String::new(),
                conditions: Vec::new(),
            })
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

        async fn is_alive(&self, handle: &SandboxHandle) -> Result<bool, AgentError> {
            match self.liveness {
                Liveness::Running => Ok(true),
                Liveness::Stopped => Ok(false),
                // What the Docker provider returns when it cannot stop a
                // container whose isolation policy is stale.
                Liveness::CheckFails => Err(AgentError::SandboxProviderUnavailable {
                    provider: "docker".into(),
                    reason: format!(
                        "stop sandbox '{}' after its isolation policy failed validation: \
                         daemon unreachable",
                        handle.sandbox_name
                    ),
                }),
                Liveness::NodeUnreachable => Err(AgentError::SandboxNodeUnavailable {
                    node_id: 2,
                    node_name: "worker-2".into(),
                    reason: "the node is offline".into(),
                }),
            }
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
            Ok(Vec::new())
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
            pattern: &str,
            _signal: temps_sandbox_providers::KillSignal,
        ) -> Result<(), AgentError> {
            let _ = pattern;
            Ok(())
        }

        async fn fence_process_trees(
            &self,
            _handle: &SandboxHandle,
            patterns: &[&str],
        ) -> Result<(), AgentError> {
            self.fence_attempts.fetch_add(1, Ordering::SeqCst);
            self.fence_patterns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(
                    patterns
                        .iter()
                        .map(|pattern| (*pattern).to_string())
                        .collect(),
                );
            if let Some(gate) = &self.fence_gate {
                gate.acquire()
                    .await
                    .expect("test fence gate remains open")
                    .forget();
            }
            if self
                .fence_failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(AgentError::SandboxExecFailed {
                    run_id: 42,
                    sandbox_id: "sbx_abc123".to_string(),
                    reason: "simulated strict fence failure".to_string(),
                });
            }
            Ok(())
        }

        async fn destroy(
            &self,
            _handle: &SandboxHandle,
            _purge_volumes: bool,
        ) -> Result<(), AgentError> {
            self.destroys.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn stop(&self, _handle: &SandboxHandle) -> Result<(), AgentError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn start(&self, _handle: &SandboxHandle) -> Result<(), AgentError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn restart(&self, _handle: &SandboxHandle) -> Result<(), AgentError> {
            self.restarts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn recover(&self, _run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
            Ok(None)
        }

        async fn recover_by_name(
            &self,
            container_name: &str,
        ) -> Result<Option<SandboxHandle>, AgentError> {
            if !self.recovery_delay.is_zero() {
                tokio::time::sleep(self.recovery_delay).await;
            }
            Ok(self.known.get(container_name).map(|id| SandboxHandle {
                node_id: None,
                sandbox_id: id.clone(),
                sandbox_name: format!("temps-sandbox-{}", container_name),
                work_dir: PathBuf::from("/workspace"),
                backend: temps_sandbox_providers::SandboxBackend::Docker,
                image: String::new(),
                conditions: Vec::new(),
            }))
        }

        async fn release_orphaned_resources_on(
            &self,
            node_id: Option<i32>,
            container_name: &str,
        ) -> Result<(), AgentError> {
            self.released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((node_id, container_name.to_string()));
            if self.release_fails {
                return Err(AgentError::SandboxProviderUnavailable {
                    provider: "fake".into(),
                    reason: "daemon unreachable".into(),
                });
            }
            Ok(())
        }

        async fn recover_by_name_on(
            &self,
            node_id: Option<i32>,
            container_name: &str,
        ) -> Result<Option<SandboxHandle>, AgentError> {
            self.recovered_on
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(node_id);
            let recovered = self.recover_by_name(container_name).await?;
            Ok(recovered.map(|h| SandboxHandle { node_id, ..h }))
        }

        async fn set_egress_policy(
            &self,
            handle: &SandboxHandle,
            _policy: &temps_sandbox_providers::SandboxEgressPolicy,
        ) -> Result<(), AgentError> {
            if self
                .egress_failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(AgentError::SandboxProviderUnavailable {
                    provider: "fake".into(),
                    reason: "container replaced".into(),
                });
            }
            self.egress_applied
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((handle.node_id, handle.sandbox_id.clone()));
            Ok(())
        }

        fn name(&self) -> &str {
            "fake"
        }

        async fn is_available(&self) -> bool {
            true
        }

        async fn image_status(&self) -> Result<(bool, String), AgentError> {
            Ok((true, "fake:latest".to_string()))
        }

        async fn rebuild_image(&self) -> Result<String, AgentError> {
            Ok("fake:latest".to_string())
        }
    }

    /// Answers a fixed node for every sandbox, or fails like a database
    /// that cannot be reached.
    struct FixedNode(Result<Option<i32>, ()>);

    #[async_trait]
    impl SandboxNodeLookup for FixedNode {
        async fn node_of(&self, _sandbox_id: i32) -> Result<Option<i32>, AgentError> {
            self.0.map_err(|()| {
                AgentError::Database(sea_orm::DbErr::Custom("database unavailable".into()))
            })
        }
    }

    /// A row on a node (or the control plane) created on a recorded backend.
    struct RowOn {
        node: Option<i32>,
        backend: Result<Option<&'static str>, ()>,
    }

    #[async_trait]
    impl SandboxNodeLookup for RowOn {
        async fn node_of(&self, _sandbox_id: i32) -> Result<Option<i32>, AgentError> {
            Ok(self.node)
        }

        async fn backend_of(&self, _sandbox_id: i32) -> Result<Option<String>, AgentError> {
            self.backend.map(|b| b.map(str::to_string)).map_err(|()| {
                AgentError::Database(sea_orm::DbErr::Custom("database unavailable".into()))
            })
        }
    }

    fn microsandbox_unregistered(node: Option<i32>) -> StandaloneSandboxRegistry {
        StandaloneSandboxRegistry::new(
            Arc::new(
                FakeProvider::new()
                    .without_backend(temps_sandbox_providers::SandboxBackend::Microsandbox),
            ),
            Arc::new(RowOn {
                node,
                backend: Ok(Some("microsandbox")),
            }),
        )
    }

    /// A local sandbox whose backend did not register (a microsandbox runtime
    /// missing or mismatched after an upgrade) is unreachable, not gone: the
    /// probe must not report it down, which would mark the row stopped.
    #[tokio::test]
    async fn a_sandbox_on_an_unregistered_backend_is_unknown_not_down() {
        let reg = microsandbox_unregistered(None);

        match reg.probe(42, "sbx_abc123").await {
            VmProbe::Unknown(AgentError::SandboxProviderUnavailable { provider, reason }) => {
                assert_eq!(provider, "microsandbox");
                assert!(reason.contains("sbx_abc123"), "{reason}");
                assert!(reason.contains("temps microsandbox setup"), "{reason}");
                assert!(reason.contains("left as they are"), "{reason}");
            }
            other => panic!("expected Unknown(SandboxProviderUnavailable), got {other:?}"),
        }
    }

    /// Destroying it must fail rather than report success: success would mark
    /// the row destroyed while its VM and disk stay on the host, unreachable
    /// from Temps forever after.
    #[tokio::test]
    async fn destroy_on_an_unregistered_backend_fails_instead_of_forgetting_the_vm() {
        let provider = Arc::new(
            FakeProvider::new()
                .without_backend(temps_sandbox_providers::SandboxBackend::Microsandbox),
        );
        let reg = StandaloneSandboxRegistry::new(
            provider.clone(),
            Arc::new(RowOn {
                node: None,
                backend: Ok(Some("microsandbox")),
            }),
        );

        let err = reg.destroy(42, "sbx_abc123").await.unwrap_err();
        assert!(
            matches!(err, AgentError::SandboxProviderUnavailable { .. }),
            "{err:?}"
        );
        assert!(
            provider.released.lock().expect("released").is_empty(),
            "nothing released for a sandbox that may still exist"
        );
        assert!(matches!(
            reg.stop(42, "sbx_abc123").await,
            Err(AgentError::SandboxProviderUnavailable { .. })
        ));
    }

    /// A registered backend with no trace of the VM still proves it gone, a
    /// row without a recorded (or with an unknown) backend keeps the old
    /// answer, and a worker's sandbox is judged by the worker, not by which
    /// backends the control plane registered.
    #[tokio::test]
    async fn only_an_unregistered_local_backend_changes_the_not_found_answer() {
        let registered = StandaloneSandboxRegistry::new(
            Arc::new(FakeProvider::new()),
            Arc::new(RowOn {
                node: None,
                backend: Ok(Some("microsandbox")),
            }),
        );
        assert!(matches!(
            registered.probe(42, "sbx_abc123").await,
            VmProbe::Down(AgentError::SandboxNotFound { .. })
        ));

        for backend in [None, Some("not-a-backend")] {
            let reg = StandaloneSandboxRegistry::new(
                Arc::new(
                    FakeProvider::new()
                        .without_backend(temps_sandbox_providers::SandboxBackend::Microsandbox),
                ),
                Arc::new(RowOn {
                    node: None,
                    backend: Ok(backend),
                }),
            );
            assert!(
                matches!(
                    reg.probe(42, "sbx_abc123").await,
                    VmProbe::Down(AgentError::SandboxNotFound { .. })
                ),
                "{backend:?}"
            );
        }

        assert!(matches!(
            microsandbox_unregistered(Some(3))
                .probe(42, "sbx_abc123")
                .await,
            VmProbe::Unknown(AgentError::SandboxNotFound { .. })
        ));
    }

    /// When the row cannot be read, nothing is proven either way.
    #[tokio::test]
    async fn an_unreadable_backend_is_unknown() {
        let reg = StandaloneSandboxRegistry::new(
            Arc::new(FakeProvider::new()),
            Arc::new(RowOn {
                node: None,
                backend: Err(()),
            }),
        );
        assert!(matches!(
            reg.probe(42, "sbx_abc123").await,
            VmProbe::Unknown(AgentError::Database(_))
        ));
    }

    /// ADR-048: after a restart a worker sandbox's handle is recovered from
    /// the node its row names, not from the control plane.
    #[tokio::test]
    async fn recovery_asks_the_node_the_row_names() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg =
            StandaloneSandboxRegistry::new(provider.clone(), Arc::new(FixedNode(Ok(Some(7)))));

        reg.stop(42, "sbx_abc123")
            .await
            .expect("stop on the worker");

        assert_eq!(
            *provider.recovered_on.lock().expect("recovered_on"),
            vec![Some(7)]
        );
        assert_eq!(provider.stops.load(Ordering::SeqCst), 1);
    }

    /// An agent run's sandbox is reached by its run's container name, on
    /// the node its row names, without a recovery (which walks the
    /// workspace) and without keeping a handle here: each change names the
    /// container afresh, so a replaced one is never confused with the old.
    #[tokio::test]
    async fn an_agent_run_sandbox_is_reached_by_its_runs_container_name() {
        let provider = Arc::new(FakeProvider::new());
        let reg =
            StandaloneSandboxRegistry::new(provider.clone(), Arc::new(FixedNode(Ok(Some(7)))));
        let policy = temps_sandbox_providers::SandboxEgressPolicy::internet();

        for _ in 0..2 {
            reg.set_agent_run_egress_policy(42, 17, &policy)
                .await
                .expect("applied");
        }
        assert_eq!(
            *provider.egress_applied.lock().expect("egress_applied"),
            vec![
                (Some(7), "temps-sandbox-17".to_string()),
                (Some(7), "temps-sandbox-17".to_string())
            ],
            "applied to the run's container on its node, each time by name"
        );
        assert!(
            provider
                .recovered_on
                .lock()
                .expect("recovered_on")
                .is_empty(),
            "nothing recovered"
        );
        assert!(
            reg.handles.read().await.get(&42).is_none(),
            "not taken for a standalone sandbox"
        );

        // A failure is the provider's, returned as it is.
        provider
            .egress_failures_remaining
            .store(1, Ordering::SeqCst);
        assert!(matches!(
            reg.set_agent_run_egress_policy(42, 17, &policy).await,
            Err(AgentError::SandboxProviderUnavailable { .. })
        ));
    }

    /// Requests that reach a sandbox together after a restart share one
    /// recovery instead of each re-running it.
    #[tokio::test]
    async fn concurrent_requests_after_a_restart_recover_the_sandbox_once() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_recovery_delay(Duration::from_millis(50)),
        );
        let reg = Arc::new(StandaloneSandboxRegistry::local_only(provider.clone()));

        let lookups = (0..4).map(|_| {
            let reg = reg.clone();
            tokio::spawn(async move { reg.get(42, "sbx_abc123").await })
        });
        for lookup in futures::future::join_all(lookups).await {
            let handle = lookup.expect("lookup task").expect("recovered handle");
            assert_eq!(handle.sandbox_id, "docker-id-abc123");
        }

        assert_eq!(
            provider.recovered_on.lock().expect("recovered_on").len(),
            1,
            "four concurrent lookups must share a single recovery"
        );
    }

    /// When the hosting node cannot be looked up, recovery fails instead of
    /// looking on the control plane and reporting the sandbox missing.
    #[tokio::test]
    async fn recovery_fails_closed_when_the_node_cannot_be_looked_up() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::new(provider.clone(), Arc::new(FixedNode(Err(()))));

        let err = reg.destroy(42, "sbx_abc123").await.unwrap_err();

        assert!(matches!(err, AgentError::Database(_)), "{err:?}");
        assert!(provider
            .recovered_on
            .lock()
            .expect("recovered_on")
            .is_empty());
        assert_eq!(provider.destroys.load(Ordering::SeqCst), 0);
    }

    /// ADR-048: an offline worker must surface as "node unavailable", not
    /// as a missing sandbox — the sandbox still exists on the node, and a
    /// `SandboxNotFound` would make `resolve_id` try to wake it.
    #[tokio::test]
    async fn get_reports_unreachable_node_instead_of_missing_sandbox() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_liveness(Liveness::NodeUnreachable),
        );
        let reg =
            StandaloneSandboxRegistry::new(provider.clone(), Arc::new(FixedNode(Ok(Some(2)))));

        let err = reg.get(42, "sbx_abc123").await.unwrap_err();
        assert!(
            matches!(err, AgentError::SandboxNodeUnavailable { node_id: 2, .. }),
            "{err:?}"
        );
        assert_eq!(
            *provider.recovered_on.lock().expect("recovered_on"),
            vec![Some(2)]
        );
    }

    /// Any other failed liveness check on a worker sandbox is passed
    /// through too: the control plane cannot tell from here whether the
    /// sandbox is gone, so it must not claim it is.
    #[tokio::test]
    async fn get_passes_through_a_failed_liveness_check_on_a_worker() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_liveness(Liveness::CheckFails),
        );
        let reg = StandaloneSandboxRegistry::new(provider, Arc::new(FixedNode(Ok(Some(2)))));

        let err = reg.get(42, "sbx_abc123").await.unwrap_err();
        assert!(
            matches!(err, AgentError::SandboxProviderUnavailable { .. }),
            "{err:?}"
        );
    }

    /// A local sandbox whose liveness check fails (e.g. Docker could not
    /// stop a container whose isolation policy is stale) is reported as
    /// not found, as before ADR-048, so `resolve_id` wakes a workspace
    /// instead of failing every exec.
    #[tokio::test]
    async fn get_reports_local_liveness_failure_as_missing_sandbox() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_liveness(Liveness::CheckFails),
        );
        let reg = StandaloneSandboxRegistry::local_only(provider);

        let err = reg.get(42, "sbx_abc123").await.unwrap_err();
        match err {
            AgentError::SandboxNotFound { run_id, sandbox } => {
                assert_eq!(run_id, 42);
                assert!(sandbox.contains("sbx_abc123"), "{sandbox}");
                assert!(
                    sandbox.contains("isolation policy failed validation"),
                    "the original failure must stay visible: {sandbox}"
                );
            }
            other => panic!("expected SandboxNotFound, got {other:?}"),
        }
    }

    /// A VM that is known to the provider but not running (the state a
    /// Firecracker or microsandbox sandbox is in after the Temps service
    /// restarted and took the VMM with it) is "not running", not "not found":
    /// the caller must be able to tell the user the sandbox exists.
    #[tokio::test]
    async fn get_reports_stopped_container_as_not_running_with_backend_and_ids() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_liveness(Liveness::Stopped),
        );
        let reg = StandaloneSandboxRegistry::local_only(provider);

        let err = reg.get(42, "sbx_abc123").await.unwrap_err();
        match err {
            AgentError::SandboxNotRunning {
                run_id,
                sandbox_id,
                container,
                backend,
                reason,
            } => {
                assert_eq!(run_id, 42);
                assert_eq!(sandbox_id, "sbx_abc123");
                assert_eq!(container, "temps-sandbox-abc123");
                assert_eq!(backend, "docker");
                assert_eq!(reason, "its container is stopped");
            }
            other => panic!("expected SandboxNotRunning, got {other:?}"),
        }
    }

    /// No trace of the sandbox at the provider (never created, or its files
    /// were deleted) stays `SandboxNotFound`: there is no VM to describe.
    #[tokio::test]
    async fn get_still_reports_an_unknown_container_as_not_found() {
        let provider = Arc::new(FakeProvider::new()); // No known containers.
        let reg = StandaloneSandboxRegistry::local_only(provider);

        let err = reg.get(42, "sbx_abc123").await.unwrap_err();
        assert!(
            matches!(err, AgentError::SandboxNotFound { run_id: 42, .. }),
            "{err:?}"
        );
    }

    /// The control-plane provider having no trace of a VM is proof it is gone;
    /// a worker saying so over the network is not, so it must not be used to
    /// rewrite the row.
    #[tokio::test]
    async fn probe_trusts_a_local_not_found_but_not_a_workers() {
        let local = StandaloneSandboxRegistry::local_only(Arc::new(FakeProvider::new()));
        assert!(
            matches!(
                local.probe(42, "sbx_abc123").await,
                VmProbe::Down(AgentError::SandboxNotFound { .. })
            ),
            "a local provider without the VM proves it is gone"
        );

        let worker = StandaloneSandboxRegistry::new(
            Arc::new(FakeProvider::new()),
            Arc::new(FixedNode(Ok(Some(2)))),
        );
        assert!(
            matches!(
                worker.probe(42, "sbx_abc123").await,
                VmProbe::Unknown(AgentError::SandboxNotFound { .. })
            ),
            "a worker's not-found is not proof"
        );
    }

    #[tokio::test]
    async fn a_conclusion_about_a_lost_vm_waits_out_a_planned_stop() {
        let reg = StandaloneSandboxRegistry::local_only(Arc::new(FakeProvider::new()));

        let planned = reg.begin_planned_downtime(7).await;
        assert!(reg.observe_unplanned(7).is_none());
        // Other sandboxes are unaffected.
        assert!(reg.observe_unplanned(8).is_some());
        drop(planned);

        let claim = reg.observe_unplanned(7).expect("planned stop is over");
        // While the claim is held a planned stop waits for it.
        let waiting =
            tokio::time::timeout(Duration::from_millis(50), reg.begin_planned_downtime(7));
        assert!(waiting.await.is_err(), "the planned stop must wait");
        drop(claim);
        let _ = reg.begin_planned_downtime(7).await;
    }

    /// A request that gives up while queued behind a planned stop must not
    /// leave its lock entry behind, even when the stop it queued behind has
    /// already finished (so nothing else is left to tidy the map).
    #[tokio::test]
    async fn a_cancelled_wait_for_a_planned_stop_leaves_no_entry() {
        use futures::FutureExt;

        let reg = StandaloneSandboxRegistry::local_only(Arc::new(FakeProvider::new()));

        let held = reg.begin_planned_downtime(7).await;
        let mut waiting = Box::pin(reg.begin_planned_downtime(7));
        assert!(
            (&mut waiting).now_or_never().is_none(),
            "the wait must be queued behind the held stop"
        );
        drop(held);
        drop(waiting);

        let locks = reg.planned_downtime.locks.lock().expect("lock map");
        assert!(locks.is_empty(), "{} stale entries", locks.len());
    }

    #[tokio::test]
    async fn planned_downtime_entries_do_not_accumulate() {
        let reg = StandaloneSandboxRegistry::local_only(Arc::new(FakeProvider::new()));
        for id in 0..50 {
            drop(reg.begin_planned_downtime(id).await);
            drop(reg.observe_unplanned(id));
        }
        let held = reg.begin_planned_downtime(99).await;
        assert!(reg.observe_unplanned(99).is_none());
        drop(held);
        let locks = reg.planned_downtime.locks.lock().expect("lock map");
        assert!(locks.is_empty(), "{} stale entries", locks.len());
    }

    #[tokio::test]
    async fn probe_does_not_treat_a_failed_liveness_check_as_proof() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_liveness(Liveness::CheckFails),
        );
        let reg = StandaloneSandboxRegistry::local_only(provider);
        assert!(matches!(
            reg.probe(42, "sbx_abc123").await,
            VmProbe::Unknown(_)
        ));
    }

    #[tokio::test]
    async fn get_returns_the_handle_of_a_running_sandbox() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::local_only(provider);

        let handle = reg.get(42, "sbx_abc123").await.expect("running sandbox");
        assert_eq!(handle.sandbox_id, "docker-id-abc123");
        assert_eq!(handle.node_id, None);
    }

    /// Simulate the exact post-restart condition: the container exists in
    /// Docker but the registry's in-memory handle map is empty. `start`
    /// must reach the provider via `recover_by_name` — anything else and
    /// the sandbox's DB row drifts to "running" while the container stays
    /// stopped.
    #[tokio::test]
    async fn start_after_restart_reaches_provider_via_recovery() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        // Map is empty — simulates fresh process after server restart.
        reg.start(42, "sbx_abc123").await.expect("start succeeds");

        assert_eq!(
            provider.starts.load(Ordering::SeqCst),
            1,
            "start must reach the provider; silent no-ops caused \
             DB/container drift in the previous version"
        );
    }

    /// Same invariant for `stop` — the expiration sweeper relies on this
    /// when the server restarted between create and expiry.
    #[tokio::test]
    async fn stop_after_restart_reaches_provider_via_recovery() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        reg.stop(42, "sbx_abc123").await.expect("stop succeeds");

        assert_eq!(provider.stops.load(Ordering::SeqCst), 1);
    }

    /// Same invariant for `restart`.
    #[tokio::test]
    async fn restart_after_restart_reaches_provider_via_recovery() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        reg.restart(42, "sbx_abc123")
            .await
            .expect("restart succeeds");

        assert_eq!(provider.restarts.load(Ordering::SeqCst), 1);
    }

    /// Same invariant for `destroy`. Pre-fix, destroy after restart left
    /// the container + volumes leaking on the host while the DB row
    /// claimed "destroyed".
    #[tokio::test]
    async fn destroy_after_restart_reaches_provider_via_recovery() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        reg.destroy(42, "sbx_abc123")
            .await
            .expect("destroy succeeds");

        assert_eq!(provider.destroys.load(Ordering::SeqCst), 1);
    }

    /// When the container is genuinely gone (no map entry, no provider
    /// recovery match), lifecycle ops must return `SandboxNotFound`
    /// rather than silently succeed. This is what lets callers avoid
    /// flipping the DB row to a state that doesn't match reality.
    #[tokio::test]
    async fn start_returns_not_found_when_container_truly_gone() {
        let provider = Arc::new(FakeProvider::new()); // No known containers.
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        let err = reg.start(42, "sbx_abc123").await.expect_err(
            "start must not silently succeed when the \
                         container is gone — that was the original bug",
        );
        assert!(matches!(
            err,
            AgentError::SandboxNotFound { run_id: 42, .. }
        ));
        assert_eq!(provider.starts.load(Ordering::SeqCst), 0);
    }

    /// `destroy` is the exception to the NotFound rule — treating an
    /// already-gone container as "already destroyed" makes the caller's
    /// cleanup idempotent. The DB row transition to "destroyed" still
    /// happens in the service layer.
    #[tokio::test]
    async fn destroy_is_idempotent_when_container_already_gone() {
        let provider = Arc::new(FakeProvider::new());
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        reg.destroy(42, "sbx_abc123")
            .await
            .expect("destroy is idempotent");

        assert_eq!(
            provider.destroys.load(Ordering::SeqCst),
            0,
            "nothing to destroy at the provider layer"
        );
    }

    /// A sandbox whose container is already gone can still own an isolated
    /// network, which pins a subnet from the daemon's address pool. Deleting
    /// it must release that on the node the row names, using the container
    /// label, even though `provider.destroy` has no handle to run with.
    #[tokio::test]
    async fn destroy_of_a_missing_container_releases_its_leftover_network() {
        let provider = Arc::new(FakeProvider::new());
        let reg =
            StandaloneSandboxRegistry::new(provider.clone(), Arc::new(FixedNode(Ok(Some(7)))));

        reg.destroy(42, "sbx_abc123")
            .await
            .expect("destroy is idempotent");

        assert_eq!(provider.destroys.load(Ordering::SeqCst), 0);
        assert_eq!(
            *provider.released.lock().expect("released"),
            vec![(Some(7), "abc123".to_string())]
        );
    }

    /// Failing to release leftovers must not turn an already-gone sandbox
    /// into a failed delete: the caller still has to mark the row destroyed.
    #[tokio::test]
    async fn destroy_of_a_missing_container_survives_a_failed_release() {
        let mut fake = FakeProvider::new();
        fake.release_fails = true;
        let provider = Arc::new(fake);
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        reg.destroy(42, "sbx_abc123")
            .await
            .expect("a failed release does not fail the destroy");

        assert_eq!(provider.released.lock().expect("released").len(), 1);
    }

    /// A live container is torn down through `provider.destroy`, which owns
    /// removing its network; the orphan path must not run as well.
    #[tokio::test]
    async fn destroy_of_a_live_container_does_not_use_the_orphan_path() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        reg.destroy(42, "sbx_abc123").await.expect("destroy");

        assert_eq!(provider.destroys.load(Ordering::SeqCst), 1);
        assert!(provider.released.lock().expect("released").is_empty());
    }

    /// A cached handle whose container was removed behind the registry's
    /// back still goes through `provider.destroy`, which owns removing the
    /// sandbox's network and proxy (the worker does so even when the
    /// container is already absent). The registry must drop its entry and
    /// not double-release through the orphan path.
    #[tokio::test]
    async fn destroy_with_a_stale_cached_handle_goes_through_the_provider() {
        let provider = Arc::new(FakeProvider::new()); // The container is not known.
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());
        reg.handles.write().await.insert(
            42,
            SandboxHandle {
                node_id: None,
                sandbox_id: "stale-docker-id".to_string(),
                sandbox_name: "temps-sandbox-abc123".to_string(),
                work_dir: PathBuf::from("/workspace"),
                backend: temps_sandbox_providers::SandboxBackend::Docker,
                image: String::new(),
                conditions: Vec::new(),
            },
        );

        reg.destroy(42, "sbx_abc123").await.expect("destroy");

        assert_eq!(provider.destroys.load(Ordering::SeqCst), 1);
        assert!(provider.released.lock().expect("released").is_empty());
        assert!(!reg.handles.read().await.contains_key(&42));
    }

    /// Warm-path check: when the handle IS in the map, lifecycle ops use
    /// it directly without touching `recover_by_name`. The fake
    /// provider's `known` map is empty here — if the registry fell back
    /// to recovery anyway, start would return NotFound.
    #[tokio::test]
    async fn start_uses_in_memory_handle_when_present() {
        let provider = Arc::new(FakeProvider::new()); // Empty — recovery would fail.
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        // Seed the handle the way `create()` would.
        reg.handles.write().await.insert(
            42,
            SandboxHandle {
                node_id: None,
                sandbox_id: "docker-id-42".to_string(),
                sandbox_name: "temps-sandbox-abc123".to_string(),
                work_dir: PathBuf::from("/workspace"),
                backend: temps_sandbox_providers::SandboxBackend::Docker,
                image: String::new(),
                conditions: Vec::new(),
            },
        );

        reg.start(42, "sbx_abc123").await.expect("start succeeds");

        assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn startup_recovery_timeout_does_not_block_the_control_plane() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("slow")
                .with_recovery_delay(Duration::from_secs(1)),
        );
        let reg = StandaloneSandboxRegistry::local_only(provider);
        let started = tokio::time::Instant::now();

        let recovered = reg
            .recover_active_with_timeout(
                &[(42, "slow".to_string(), None)],
                Duration::from_millis(20),
            )
            .await;

        assert_eq!(recovered, 0);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "sandbox recovery must not hold control-plane startup indefinitely"
        );
    }

    #[tokio::test]
    async fn first_workspace_use_fences_only_recovered_harness_processes_once() {
        let provider = Arc::new(FakeProvider::new().with_known("abc123"));
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        assert_eq!(reg.recover_active(&[(42, "abc123".to_string())]).await, 1);
        reg.fence_recovered_harness_processes(42, "sbx_abc123")
            .await
            .expect("first-generation fence");
        reg.fence_recovered_harness_processes(42, "sbx_abc123")
            .await
            .expect("already-fenced workspace");

        assert_eq!(provider.restarts.load(Ordering::SeqCst), 0);
        assert_eq!(
            provider
                .fence_patterns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            [[
                r"(^|/)claude --print( |$)",
                r"(^|/)codex exec( |$)",
                r"(^|/)opencode run( |$)",
            ]]
        );
    }

    #[tokio::test]
    async fn failed_recovery_fence_remains_required_until_verified() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_fence_failures(1),
        );
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());

        assert_eq!(reg.recover_active(&[(42, "abc123".to_string())]).await, 1);
        reg.fence_recovered_harness_processes(42, "sbx_abc123")
            .await
            .expect_err("an unverified fence must fail closed");
        reg.fence_recovered_harness_processes(42, "sbx_abc123")
            .await
            .expect("the next use retries the fence");
        reg.fence_recovered_harness_processes(42, "sbx_abc123")
            .await
            .expect("verified fence is not repeated");

        assert_eq!(provider.fence_attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancelled_recovery_fence_remains_required() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_fence_gate(gate.clone()),
        );
        let reg = Arc::new(StandaloneSandboxRegistry::local_only(provider.clone()));

        assert_eq!(reg.recover_active(&[(42, "abc123".to_string())]).await, 1);
        let cancelled = {
            let reg = reg.clone();
            tokio::spawn(async move {
                reg.fence_recovered_harness_processes(42, "sbx_abc123")
                    .await
            })
        };
        while provider.fence_attempts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        cancelled.abort();
        let _ = cancelled.await;

        gate.add_permits(1);
        reg.fence_recovered_harness_processes(42, "sbx_abc123")
            .await
            .expect("cancellation must leave the fence pending");
        assert_eq!(provider.fence_attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_first_use_shares_one_verified_fence() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_fence_gate(gate.clone()),
        );
        let reg = Arc::new(StandaloneSandboxRegistry::local_only(provider.clone()));

        assert_eq!(reg.recover_active(&[(42, "abc123".to_string())]).await, 1);
        let first = {
            let reg = reg.clone();
            tokio::spawn(async move {
                reg.fence_recovered_harness_processes(42, "sbx_abc123")
                    .await
            })
        };
        let second = {
            let reg = reg.clone();
            tokio::spawn(async move {
                reg.fence_recovered_harness_processes(42, "sbx_abc123")
                    .await
            })
        };
        while provider.fence_attempts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(provider.fence_attempts.load(Ordering::SeqCst), 1);

        gate.add_permits(1);
        first.await.expect("first fence task").expect("first fence");
        second
            .await
            .expect("second fence task")
            .expect("shared fence result");
        assert_eq!(provider.fence_attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_replacement_recreates_previous_compute() {
        let provider = Arc::new(
            FakeProvider::new()
                .with_known("abc123")
                .with_create_failures(1),
        );
        let registry = StandaloneSandboxRegistry::local_only(provider.clone());
        let config = |image: &str| SandboxCreateConfig {
            drives: Vec::new(),
            node_id: None,
            run_id: 42,
            container_name_override: Some("abc123".to_string()),
            host_work_dir: PathBuf::from("/workspace"),
            workspace_volume: None,
            image: Some(image.to_string()),
            cpu_limit: None,
            memory_limit_mb: None,
            pids_limit: None,
            disk_size_mb: None,
            allow_docker: false,
            egress_policy: Default::default(),
            network_mode: None,
            env_vars: HashMap::new(),
            idle_timeout: Duration::from_secs(60),
            backend: None,
            owner_user_id: Some(7),
        };
        let result = registry
            .replace_with_rollback(42, "sbx_abc123", config("new"), config("old"))
            .await;
        assert!(result.is_err());
        assert_eq!(provider.destroys.load(Ordering::SeqCst), 1);
        assert!(
            registry.get(42, "sbx_abc123").await.is_ok(),
            "previous compute must be registered after replacement failure"
        );
    }

    #[tokio::test]
    async fn newly_created_workspace_does_not_run_restart_fencing() {
        let provider = Arc::new(FakeProvider::new());
        let reg = StandaloneSandboxRegistry::local_only(provider.clone());
        reg.create(SandboxCreateConfig {
            drives: Vec::new(),
            node_id: None,
            run_id: 42,
            container_name_override: Some("abc123".to_string()),
            host_work_dir: PathBuf::from("/workspace"),
            workspace_volume: None,
            image: None,
            cpu_limit: None,
            memory_limit_mb: None,
            pids_limit: None,
            disk_size_mb: None,
            allow_docker: false,
            egress_policy: Default::default(),
            network_mode: None,
            env_vars: HashMap::new(),
            idle_timeout: Duration::from_secs(60),
            backend: None,
            owner_user_id: Some(7),
        })
        .await
        .expect("new workspace");

        reg.fence_recovered_harness_processes(42, "sbx_abc123")
            .await
            .expect("new workspace needs no fence");

        assert!(provider
            .fence_patterns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty());
    }

    #[test]
    fn label_for_strips_sbx_prefix() {
        assert_eq!(StandaloneSandboxRegistry::label_for("sbx_abc123"), "abc123");
    }

    #[test]
    fn label_for_is_identity_when_no_prefix() {
        // Defensive: if the prefix convention ever changes, `label_for`
        // won't silently mangle the ID. It just passes it through so the
        // provider gets a real lookup key to report back on.
        assert_eq!(StandaloneSandboxRegistry::label_for("abc123"), "abc123");
    }
}
