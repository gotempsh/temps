// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pause, resume, restart, resize, idle-timeout bookkeeping, and resolving a
//! public id to a live handle (waking a stopped workspace).

use super::*;

impl SandboxService {
    // ── Lifecycle ────────────────────────────────────────────────────────

    /// Pause a running sandbox (non-destructive). Stops the underlying
    /// container but leaves the DB row, volumes, and filesystem intact so
    /// the user can resume later. Idempotent on already-stopped sandboxes.
    pub async fn pause_sandbox(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
    ) -> Result<sandboxes::Model, SandboxError> {
        let row = self
            .find_accessible(public_id_value, caller, SandboxAction::Write)
            .await?
            .row;
        ensure_not_agent_run(&row)?;
        if row.status == "stopped" {
            return Ok(row);
        }
        if row.status != "running" {
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: row.status.clone(),
                operation: "pause".into(),
            });
        }
        self.jobs.abort_all(row.id).await;
        match self.registry.stop(row.id, public_id_value).await {
            Ok(()) | Err(temps_agent_core::error::AgentError::SandboxNotFound { .. }) => {}
            Err(error) => return Err(from_agent_error(public_id_value, error)),
        }
        let now = Utc::now();
        let sandbox_id = row.id;
        // A worker's "not found" above may mean an eviction or destroy
        // removed the container meanwhile: only a row still `running` is
        // moved to `stopped`, never a destroyed one.
        let changes = sandboxes::ActiveModel {
            id: Set(row.id),
            status: Set("stopped".to_string()),
            last_activity_at: Set(now),
            ..Default::default()
        };
        let updated = self
            .update_row_if(
                &row,
                changes,
                Expect::Status("running"),
                Some("stopped"),
                "pause",
            )
            .await?;
        self.record_event(sandbox_id, "stopped", None).await;
        Ok(updated)
    }

    /// Resume a paused sandbox. Restarts the container and bumps
    /// `expires_at` to `now + timeout_secs` so the user gets a fresh
    /// idle window. Idempotent on already-running sandboxes.
    pub async fn resume_sandbox(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
    ) -> Result<sandboxes::Model, SandboxError> {
        let mut row = self
            .find_accessible(public_id_value, caller, SandboxAction::Write)
            .await?
            .row;
        ensure_not_agent_run(&row)?;
        if row.status == "running" {
            // A row can say `running` for a VM that died with the Temps service
            // or the host. Resume is what the "VM not running" error tells the
            // caller to run, so it must not be a no-op for that row: when the
            // provider proves the VM is down, reconcile the row and boot it.
            // Anything short of proof (alive, or the check failed) keeps the
            // idempotent answer.
            match self.registry.probe(row.id, public_id_value).await {
                VmProbe::Down(cause) if self.mark_vm_lost(&row, &cause, "resume").await => {
                    row.status = "stopped".to_string();
                }
                VmProbe::Alive(_) | VmProbe::Down(_) | VmProbe::Unknown(_) => return Ok(row),
            }
        }
        if row.status != "stopped" {
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: row.status.clone(),
                operation: "resume".into(),
            });
        }
        let network_guard = self.reconcile_data_network_before_start(&row).await?;
        self.start_compute(row, network_guard, StartKind::Resume)
            .await
    }

    /// Start the sandbox's compute and move its row to `running`, in a task of
    /// its own: a start that reached the provider takes effect whether or not
    /// its caller still waits, so a caller that gives up must not leave the
    /// compute up under a row that says `stopped`. `network_guard` is held
    /// until compute and row agree, and so is the sandbox's start lock: an
    /// application workspace's own lock belongs to the caller, and one that
    /// gives up must not let a retry start what this start may stop again.
    async fn start_compute(
        &self,
        row: sandboxes::Model,
        network_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
        kind: StartKind,
    ) -> Result<sandboxes::Model, SandboxError> {
        let service = self.clone();
        let public_id = row.public_id.clone();
        let key = managed_application_id_from_name(&row.name).unwrap_or(&row.public_id);
        let start_guard = self.lock_start(key).await;
        let waiting = Arc::new(());
        let caller = Arc::downgrade(&waiting);
        let task = tokio::spawn(async move {
            let result = service
                .start_compute_steps(&row, network_guard.is_some(), &caller, kind)
                .await;
            if caller.strong_count() == 0 {
                match &result {
                    Ok(_) => tracing::info!(
                        sandbox_id = %row.public_id,
                        internal_id = row.id,
                        operation = kind.operation(),
                        "completed a sandbox start its caller no longer waited for"
                    ),
                    Err(error) => tracing::warn!(
                        sandbox_id = %row.public_id,
                        internal_id = row.id,
                        operation = kind.operation(),
                        error = %error,
                        "a sandbox start its caller no longer waited for failed"
                    ),
                }
            }
            drop(start_guard);
            drop(network_guard);
            result
        });
        let result = task.await.map_err(|error| SandboxError::Unavailable {
            reason: format!("the start of sandbox {public_id} stopped unexpectedly: {error}"),
        })?;
        drop(waiting);
        result
    }

    async fn start_compute_steps(
        &self,
        row: &sandboxes::Model,
        network_locked: bool,
        caller: &std::sync::Weak<()>,
        kind: StartKind,
    ) -> Result<sandboxes::Model, SandboxError> {
        self.ready_drives(row).await?;
        let was_down = self.compute_is_down(row).await;
        let start = self.registry.start(row.id, &row.public_id);
        let started = match tokio::time::timeout(START_DEADLINE, start).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(missing @ temps_agent_core::error::AgentError::SandboxNotFound { .. })) => {
                return Err(from_agent_error(&row.public_id, missing));
            }
            Ok(Err(error)) => Err(from_agent_error(&row.public_id, error)),
            Err(_) => Err(SandboxError::Timeout {
                sandbox_id: row.public_id.clone(),
                timeout_secs: START_DEADLINE.as_secs(),
            }),
        };
        // An application workspace's start belongs to a request that prepares
        // it under the workspace lock. Once that is gone nobody will use it.
        // Compute that may have been up before is not this start's to stop, so
        // its row is moved to `running` instead: idle suspension then finds it.
        let started = started.and_then(|()| {
            if was_down && !network_locked && caller.strong_count() == 0 {
                return Err(SandboxError::InvalidState {
                    sandbox_id: row.public_id.clone(),
                    state: row.status.clone(),
                    operation: format!("{} it after its request was abandoned", kind.operation()),
                });
            }
            Ok(())
        });
        let finished = match started {
            Ok(()) => self.finish_start(row, kind).await,
            Err(error) => Err(error),
        };
        match &finished {
            Ok(_) => self.record_event(row.id, kind.event(), None).await,
            // Even a start that failed may have brought the compute up.
            Err(error) if was_down => {
                self.stop_after_failed_start(row, kind.operation(), error)
                    .await;
            }
            Err(_) => {}
        }
        finished
    }

    /// Whether the provider proves that the sandbox's compute is down, asked
    /// before starting it.
    async fn compute_is_down(&self, row: &sandboxes::Model) -> bool {
        matches!(
            self.registry.probe(row.id, &row.public_id).await,
            VmProbe::Down(_)
        )
    }

    /// Re-apply the egress policy of compute that was just started and move its
    /// row to `running`.
    async fn finish_start(
        &self,
        row: &sandboxes::Model,
        kind: StartKind,
    ) -> Result<sandboxes::Model, SandboxError> {
        self.enforce_stored_egress_policy(row).await?;
        let now = Utc::now();
        let changes = sandboxes::ActiveModel {
            id: Set(row.id),
            status: Set("running".to_string()),
            last_activity_at: Set(now),
            expires_at: Set(idle_deadline(now, row.timeout_secs)),
            ..Default::default()
        };
        let (expect, settled) = match kind {
            StartKind::Resume => (Expect::Status("stopped"), Some("running")),
            StartKind::Wake => (Expect::Live, None),
        };
        self.update_row_if(row, changes, expect, settled, kind.operation())
            .await
    }

    /// Stop compute whose start could not be completed, so that a row that is
    /// not `running` never hides live compute from idle suspension and from
    /// revoking its services. A row that does say `running` is left alone:
    /// another request started it too, or the write reached the database and
    /// only its answer was lost. Compute that could not get its egress policy
    /// back was stopped by [`Self::enforce_stored_egress_policy`], whatever its
    /// row says.
    async fn stop_after_failed_start(
        &self,
        row: &sandboxes::Model,
        operation: &str,
        error: &SandboxError,
    ) {
        match sandboxes::Entity::find_by_id(row.id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(current)) if current.status == "running" => return,
            Ok(_) => {}
            Err(read_error) => tracing::warn!(
                sandbox_id = %row.public_id,
                internal_id = row.id,
                operation,
                error = %read_error,
                "could not re-read a sandbox whose start failed partway; stopping its compute"
            ),
        }
        tracing::error!(
            sandbox_id = %row.public_id,
            internal_id = row.id,
            operation,
            error = %error,
            "could not finish starting a sandbox; stopping its compute again"
        );
        let stop = self.registry.stop(row.id, &row.public_id);
        match tokio::time::timeout(WAKE_TIMEOUT, stop).await {
            Ok(Ok(()) | Err(temps_agent_core::error::AgentError::SandboxNotFound { .. })) => {}
            Ok(Err(stop_error)) => tracing::error!(
                sandbox_id = %row.public_id,
                internal_id = row.id,
                operation,
                error = %stop_error,
                "failed to stop the compute of a sandbox whose start failed partway"
            ),
            Err(_) => tracing::error!(
                sandbox_id = %row.public_id,
                internal_id = row.id,
                operation,
                timeout_secs = WAKE_TIMEOUT.as_secs(),
                "timed out stopping the compute of a sandbox whose start failed partway"
            ),
        }
    }

    /// Restart a running sandbox in-place (stop + start). Filesystem and
    /// volumes survive. Rejected on stopped sandboxes (use resume instead).
    pub async fn restart_sandbox(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
    ) -> Result<sandboxes::Model, SandboxError> {
        let row = self
            .find_accessible(public_id_value, caller, SandboxAction::Write)
            .await?
            .row;
        ensure_not_agent_run(&row)?;
        if row.status != "running" {
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: row.status.clone(),
                operation: "restart".into(),
            });
        }
        self.ready_drives(&row).await?;
        self.jobs.abort_all(row.id).await;
        self.registry
            .restart(row.id, public_id_value)
            .await
            .map_err(|e| from_agent_error(public_id_value, e))?;
        self.enforce_stored_egress_policy(&row).await?;
        let now = Utc::now();
        let sandbox_id = row.id;
        let changes = sandboxes::ActiveModel {
            id: Set(row.id),
            last_activity_at: Set(now),
            ..Default::default()
        };
        let updated = self
            .update_row_if(&row, changes, Expect::Live, None, "restart")
            .await?;
        self.record_event(sandbox_id, "restarted", None).await;
        Ok(updated)
    }

    /// Grow the sandbox's root disk to `new_size_mb`. Firecracker only —
    /// the resize is done offline (stop → grow ext4 → start), so the VM
    /// reboots but its filesystem and data survive. Grow-only. Records a
    /// `resized` event and persists the new size in `metadata`.
    pub async fn resize_sandbox(
        &self,
        public_id_value: &str,
        user_id: i32,
        new_size_mb: u64,
    ) -> Result<sandboxes::Model, SandboxError> {
        const MIN_DISK_MB: u64 = 256;
        const MAX_DISK_MB: u64 = 64 * 1024;
        if !(MIN_DISK_MB..=MAX_DISK_MB).contains(&new_size_mb) {
            return Err(SandboxError::Validation {
                message: format!(
                    "disk_size_mb must be between {} and {}",
                    MIN_DISK_MB, MAX_DISK_MB
                ),
            });
        }
        // A stopped sandbox can be resized, and the stopped-sandbox retention
        // destroys stopped sandboxes while holding this lock: holding it for
        // the whole resize keeps the retention from deleting the VM's files
        // mid-resize, and the activity the resize records afterwards takes
        // the sandbox out of the retention's reach.
        let _start = self.lock_start(public_id_value).await;
        let row = self.find_by_public_id(public_id_value, user_id).await?;
        ensure_not_agent_run(&row)?;
        if row.backend.as_deref() != Some("firecracker") {
            return Err(SandboxError::Validation {
                message: "disk resize is only supported on Firecracker sandboxes".into(),
            });
        }
        let old_mb = row
            .metadata
            .as_ref()
            .and_then(|v| v.get("disk_size_mb"))
            .and_then(|v| v.as_u64())
            .unwrap_or(1024);
        let sandbox_id = row.id;

        self.registry
            .resize_disk(row.id, public_id_value, new_size_mb)
            .await
            .map_err(|e| from_agent_error(public_id_value, e))?;

        // Persist the new size into metadata (preserving ports).
        let mut meta = row
            .metadata
            .clone()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        meta.insert("disk_size_mb".into(), serde_json::json!(new_size_mb));
        let changes = sandboxes::ActiveModel {
            id: Set(row.id),
            metadata: Set(Some(serde_json::Value::Object(meta))),
            last_activity_at: Set(Utc::now()),
            ..Default::default()
        };
        let updated = self
            .update_row_if(&row, changes, Expect::Live, None, "resize")
            .await?;

        self.record_event(
            sandbox_id,
            "resized",
            Some(serde_json::json!({ "from_mb": old_mb, "to_mb": new_size_mb })),
        )
        .await;
        Ok(updated)
    }

    /// Extend the sandbox's `expires_at` by `extra_secs`. Does not
    /// change `timeout_secs` — just pushes the deadline forward. Used
    /// by the SDK's `extendTimeout()` so long-running operations can
    /// keep the sandbox alive without recreating it.
    pub async fn extend_timeout(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        extra_secs: u64,
    ) -> Result<sandboxes::Model, SandboxError> {
        if extra_secs == 0 {
            return Err(SandboxError::Validation {
                message: "extra_secs must be greater than zero".into(),
            });
        }
        if extra_secs > MAX_TIMEOUT_SECS {
            return Err(SandboxError::Validation {
                message: format!(
                    "extra_secs {} exceeds maximum of {}",
                    extra_secs, MAX_TIMEOUT_SECS
                ),
            });
        }
        // The stopped-sandbox retention destroys a sandbox while holding its
        // start lock. Taking it here makes an extension that lands during
        // that destroy wait for its outcome: the sandbox is gone, or the
        // removal failed and the sandbox stays. A worker that does not
        // answer within the retention's deadline releases the lock with
        // its removal still possibly in flight, the same window a user's
        // own destroy of a sandbox on an unresponsive worker has.
        let _start = self.lock_start(public_id_value).await;
        let row = self
            .find_accessible(public_id_value, caller, SandboxAction::Write)
            .await?
            .row;
        let sandbox_id = row.id;
        let new_expires = row.expires_at + chrono::Duration::seconds(extra_secs as i64);
        let changes = sandboxes::ActiveModel {
            id: Set(row.id),
            expires_at: Set(new_expires),
            last_activity_at: Set(Utc::now()),
            ..Default::default()
        };
        let updated = self
            .update_row_if(&row, changes, Expect::Live, None, "extend timeout")
            .await?;
        self.record_event(
            sandbox_id,
            "timeout_extended",
            Some(serde_json::json!({
                "extra_secs": extra_secs,
                "expires_at": new_expires.to_rfc3339(),
            })),
        )
        .await;
        Ok(updated)
    }

    /// Record activity on a sandbox: bump `last_activity_at` **and** push
    /// `expires_at` out to `now + timeout_secs`.
    ///
    /// Moving `expires_at` here is what makes `timeout_secs` an *idle*
    /// timeout, which is what the column has always been documented as
    /// (and what the API calls it). Before this, `expires_at` was set once
    /// at create and never moved by activity, so a sandbox in continuous
    /// use was still stopped at its original deadline.
    ///
    /// The deadline is materialised in the indexed column rather than
    /// computed by the sweeper (`last_activity_at + timeout_secs`) on
    /// purpose: the sweep query rides the partial index on
    /// `(expires_at) WHERE status = 'running'`, and a predicate over an
    /// expression would not use it.
    ///
    /// Called on every exec and filesystem operation, so it must stay a
    /// single UPDATE with no read-modify-write. `timeout_secs` is taken
    /// from the caller (who already has the row) to avoid a SELECT here.
    ///
    /// **The deadline only ever moves forward.** `extend_timeout` (the SDK's
    /// `extendTimeout()`) pushes `expires_at` past `now + timeout_secs`
    /// precisely so a long operation can outlive the idle window — and the
    /// first thing that operation does is exec, which lands here. Assigning
    /// the idle deadline unconditionally would silently undo the extension
    /// the caller just paid for, so the write is `CASE WHEN`-guarded in SQL:
    /// still one statement, still no read-modify-write, but never a
    /// regression. `last_activity_at` is always bumped — it records activity,
    /// not a deadline.
    ///
    /// Swallows DB errors: activity bumps are best-effort, and failing a
    /// user's exec because a bookkeeping write lost a race would be worse
    /// than a sandbox expiring slightly early.
    pub async fn touch(&self, sandbox_id: i32, timeout_secs: i32) {
        let now = Utc::now();
        let deadline = idle_deadline(now, timeout_secs);
        let result = sandboxes::Entity::update_many()
            .col_expr(sandboxes::Column::LastActivityAt, Expr::value(now))
            .col_expr(
                sandboxes::Column::ExpiresAt,
                Expr::cust_with_values(
                    "CASE WHEN expires_at < $1 THEN $2 ELSE expires_at END",
                    [deadline, deadline],
                ),
            )
            .filter(sandboxes::Column::Id.eq(sandbox_id))
            .exec(self.db.as_ref())
            .await;
        if let Err(e) = result {
            tracing::debug!(
                "touch: failed to bump last_activity_at for {}: {}",
                sandbox_id,
                e
            );
        }
    }

    /// Load + authorize + return the internal ID **without** waking a
    /// suspended workspace.
    ///
    /// For endpoints that only need to prove ownership and then answer from
    /// the row or from in-memory state — preview URLs, job listings, job
    /// status. Those are reads; booting a container as a side effect of a
    /// `GET` is a surprise that costs real memory on a 3 vCPU / 4 GB host, and
    /// in the job cases it is pure waste: the in-memory job table was emptied
    /// when the container stopped, so waking it cannot change the answer.
    ///
    /// Use [`Self::resolve_id`] on paths that genuinely need the container
    /// running (exec, filesystem, terminal). Creator-only; see
    /// [`Self::resolve_for_no_wake`] for a caller who may be a project member.
    pub async fn resolve_id_no_wake(
        &self,
        public_id_value: &str,
        user_id: i32,
    ) -> Result<(sandboxes::Model, i32), SandboxError> {
        self.resolve_for_no_wake(
            public_id_value,
            SandboxCaller::Creator(user_id),
            SandboxAction::Read,
        )
        .await
    }

    /// [`Self::resolve_id_no_wake`] for `caller`, authorized for `action`.
    pub async fn resolve_for_no_wake(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        action: SandboxAction,
    ) -> Result<(sandboxes::Model, i32), SandboxError> {
        let row = self
            .find_accessible(public_id_value, caller, action)
            .await?
            .row;
        let id = row.id;
        Ok((row, id))
    }

    /// Load + authorize + return the internal ID, or a typed error that
    /// already includes the public ID. Exec/fs modules call this first.
    /// Explicitly stopped ephemeral sandboxes return `InvalidState` (→ HTTP
    /// 409); durable workspaces wake transparently when either the row or the
    /// provider reports that the runtime is stopped.
    ///
    /// **Wakes a suspended workspace as a side effect** (ADR-036), so only
    /// call it where the container must actually be running. Creator-only;
    /// see [`Self::resolve_for`] for a caller who may be a project member.
    pub async fn resolve_id(
        &self,
        public_id_value: &str,
        user_id: i32,
    ) -> Result<(sandboxes::Model, i32), SandboxError> {
        self.resolve_for(
            public_id_value,
            SandboxCaller::Creator(user_id),
            SandboxAction::Exec,
        )
        .await
    }

    /// [`Self::resolve_id`] for `caller`, authorized for `action`. Wakes a
    /// suspended workspace the same way.
    pub async fn resolve_for(
        &self,
        public_id_value: &str,
        caller: impl Into<SandboxCaller>,
        action: SandboxAction,
    ) -> Result<(sandboxes::Model, i32), SandboxError> {
        let row = self
            .find_accessible(public_id_value, caller, action)
            .await?
            .row;
        if self.creates_in_progress.contains(public_id_value) {
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: "starting".to_string(),
                operation: "run exec or filesystem operations until its create finishes \
                            (the first sandbox on a node builds its image, which can take \
                            several minutes); retry when its status is running"
                    .to_string(),
            });
        }
        if row.status == row_status::REMOVAL_PENDING {
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: row.status.clone(),
                operation: "run exec or filesystem operations while it is being removed"
                    .to_string(),
            });
        }
        let lifecycle = SandboxLifecycle::from_row(&row);
        if row.status == "stopped" {
            // Workspaces (ADR-036) are places a human comes back to, so a
            // suspended one wakes instead of erroring. Ephemeral sandboxes
            // keep the 409: their lifetime belongs to whoever created them,
            // and `@vercel/sandbox` consumers rely on a stopped sandbox
            // staying stopped rather than silently restarting under them.
            if lifecycle == SandboxLifecycle::Workspace {
                return self.wake_workspace(row).await;
            }
            return Err(SandboxError::InvalidState {
                sandbox_id: public_id_value.to_string(),
                state: row.status.clone(),
                operation: format!(
                    "run exec or filesystem operations until it is resumed \
                     (`bunx @temps-sdk/cli sandbox resume {public_id_value}`)"
                ),
            });
        }

        // Docker (or another provider) can stop a container without passing
        // through SandboxService: daemon pressure, an operator `docker kill`,
        // or the application harness hard deadline are all legitimate ways to
        // reach that state. In those cases the DB row still says `running`.
        // Trusting only the row makes the first application-workspace access
        // fail in `registry.get()` before the later harness recovery path gets
        // a chance to start the container.
        //
        // Only workspaces auto-recover. Ephemeral sandboxes retain their
        // caller-owned lifecycle semantics, and `registry.get()` below the
        // service layer will still return a typed not-found error for them.
        if row.status == "running" && lifecycle == SandboxLifecycle::Workspace {
            match self.registry.get(row.id, public_id_value).await {
                Ok(_) => {}
                Err(
                    temps_agent_core::error::AgentError::SandboxNotFound { .. }
                    | temps_agent_core::error::AgentError::SandboxNotRunning { .. },
                ) => {
                    tracing::warn!(
                        sandbox_id = public_id_value,
                        internal_id = row.id,
                        "Workspace row says running but its provider runtime is stopped; waking it on access"
                    );
                    return self.wake_workspace(row).await;
                }
                Err(error) => return Err(from_agent_error(public_id_value, error)),
            }
        }
        let id = row.id;
        Ok((row, id))
    }

    /// Start a suspended workspace's container and reconcile its row to
    /// `running`. Called from [`Self::resolve_id`] on the access path for both
    /// an explicitly stopped row and a stale `running` row whose provider
    /// runtime has died, so the caller experiences recovery as a slow first
    /// request rather than a failure.
    ///
    /// A wake is a container start, not a create: the image is local, the
    /// home volume exists, and the work dir is still populated on the
    /// host. Nothing is re-cloned and nothing is lost.
    ///
    /// If the provider can't start it, the row stays `stopped` and the
    /// caller gets the provider's error — deliberately not swallowed. A
    /// workspace that silently fails to wake and then reports "not found"
    /// on every subsequent call is exactly the debugging dead end
    /// self-hosted users can't escape.
    async fn wake_workspace(
        &self,
        row: sandboxes::Model,
    ) -> Result<(sandboxes::Model, i32), SandboxError> {
        let public_id_value = row.public_id.clone();
        let sandbox_id = row.id;
        tracing::info!(
            "Waking workspace sandbox {} (internal {}) on access",
            public_id_value,
            sandbox_id
        );
        // Bounded: a wake happens inline on a user's request, and a wedged
        // container runtime would otherwise hang that request forever with no
        // way for the caller to tell a slow start from a dead daemon.
        let starting = std::sync::atomic::AtomicBool::new(false);
        let start = async {
            let guard = self.reconcile_data_network_before_start(&row).await?;
            starting.store(true, std::sync::atomic::Ordering::Relaxed);
            self.start_compute(row, guard, StartKind::Wake).await
        };
        match tokio::time::timeout(WAKE_TIMEOUT, start).await {
            Ok(result) => Ok((result?, sandbox_id)),
            Err(_) => Err(SandboxError::InvalidState {
                sandbox_id: public_id_value,
                state: "stopped".to_string(),
                operation: wake_timeout_message(
                    starting.load(std::sync::atomic::Ordering::Relaxed),
                ),
            }),
        }
    }

    /// Build a typed provider error into a `SandboxError` carrying the
    /// public ID. Thin wrapper — module-private modules call this.
    pub(crate) fn provider_err(
        public_id_value: &str,
        err: temps_agent_core::error::AgentError,
    ) -> SandboxError {
        from_agent_error(public_id_value, err)
    }
}

/// Why stopped compute is started.
#[derive(Clone, Copy)]
enum StartKind {
    /// Asked for by the sandbox's owner.
    Resume,
    /// A suspended workspace was accessed.
    Wake,
}

impl StartKind {
    fn operation(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Wake => "wake",
        }
    }

    /// The timeline event of a completed start.
    fn event(self) -> &'static str {
        match self {
            Self::Resume => "resumed",
            Self::Wake => "woken",
        }
    }
}

/// What a wake that ran out of time was doing: starting the workspace, or
/// still preparing its data network.
fn wake_timeout_message(starting: bool) -> String {
    let cause = if starting {
        "the container runtime has not started the workspace yet. Retry shortly, and check the \
         daemon if it keeps failing"
    } else {
        "its data network was not ready, so the workspace was not started. Another operation on \
         it may still be running, or its linked services may be unreachable; retry"
    };
    format!("wake timed out after {}s; {cause}", WAKE_TIMEOUT.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_timeout_only_blames_the_container_runtime_for_the_start() {
        assert!(wake_timeout_message(true).contains("container runtime"));
        let preparing = wake_timeout_message(false);
        assert!(preparing.contains("data network"), "{preparing}");
        assert!(!preparing.contains("container runtime"), "{preparing}");
    }
}
