// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The agent proxy (ADR-132): the same data plane a sandbox's credential
//! proxy runs, in this process, with one binding per live agent session.
//!
//! - The reconciler reads every live agent session, signs one snapshot for
//!   all of them and installs it, every [`RECONCILE_INTERVAL`] and whenever a
//!   session starts or ends here. Snapshot leases last 30 seconds, so a
//!   revocation made anywhere is enforced within a lease even if this
//!   process never hears of it.
//! - The listener ([`listener`]) accepts TLS connections from
//!   `temps vault run`, reads the first request head, and hands the
//!   connection to the binding whose session token it carries. Tokens are
//!   looked up by hash in a map swapped atomically, never on the database.

pub mod listener;
mod plan;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use base64::{engine::general_purpose::STANDARD, Engine};
use sea_orm::{DatabaseConnection, EntityTrait};
use temps_core::{source_networks::AllowedSources, AuditLogger, EncryptionService};
use temps_service_access_runtime::{
    AuditSlot, SandboxBinding, SessionDelivery, WorkerAuthority, WorkerControl,
};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::authority::AuthorityStore;

pub use listener::{ListenerIdentity, LISTENER_SERVER_NAME};

/// How often the gateway renews its bindings' policy lease (30 seconds) and
/// drops sessions that ended elsewhere.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(10);

/// How long a session start or end waits for the proxy to apply it.
const APPLY_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("Cannot register the agent proxy's worker boot {boot_id}: {reason}")]
    Register { boot_id: Uuid, reason: String },
    #[error("Cannot plan the agent proxy's sessions: {0}")]
    Plan(#[from] plan::PlanError),
    #[error("Cannot sign the agent proxy's policy for boot {boot_id}: {reason}")]
    Issue { boot_id: Uuid, reason: String },
    #[error("The agent proxy did not apply its policy within {seconds} seconds")]
    Timeout { seconds: u64 },
    #[error(
        "The agent proxy refuses agent key {api_key_id}'s ended sessions, but {open} of their \
         bindings still had connections open after {seconds} seconds"
    )]
    NotCut {
        api_key_id: i32,
        open: usize,
        seconds: u64,
    },
}

struct Registered {
    authority: WorkerAuthority,
    ca_pem: String,
}

struct Live {
    binding: Arc<SandboxBinding>,
    token_hash: String,
    api_key_id: i32,
    sources: AllowedSources,
}

/// A revoked binding whose connections may still be closing: kept until it
/// is seen closed, so a key cut waits on it whichever path revoked it, and a
/// cut that timed out can be confirmed again.
struct Cutting {
    api_key_id: i32,
    binding: Arc<SandboxBinding>,
}

/// What the listener looks a token up to: the binding that serves it, and
/// whose session it is, so a key's sessions can be cut by key. A session is
/// used where its key may be (ADR-137): `sources` holds the key's allowed
/// networks.
#[derive(Clone)]
struct Route {
    binding: Arc<SandboxBinding>,
    session_id: String,
    api_key_id: i32,
    sources: AllowedSources,
}

#[derive(Default)]
struct State {
    registered: Option<Arc<Registered>>,
    live: HashMap<String, Live>,
    /// Advances every reconciliation: a binding's version must grow.
    version: u64,
}

pub struct AgentGateway {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    authorities: AuthorityStore,
    control: WorkerControl,
    listener: ListenerIdentity,
    /// Token hash -> route, read by the listener without locking.
    routes: ArcSwap<HashMap<String, Route>>,
    state: Mutex<State>,
    /// Revoked bindings whose connections were not yet seen closed. Held
    /// briefly, never across an await, and pruned of closed bindings on
    /// every key cut and reconciliation, so it holds at most the ended
    /// sessions whose tunnels are still closing.
    cutting: std::sync::Mutex<Vec<Cutting>>,
    wake: Arc<Notify>,
    reconciler: std::sync::Mutex<Option<JoinHandle<()>>>,
    supervisor: listener::Supervisor,
    /// How long a session start or end waits for the proxy, in milliseconds:
    /// [`APPLY_DEADLINE`], shortened only by tests.
    apply_deadline_ms: std::sync::atomic::AtomicU64,
    /// Whether the access data model's copy is complete (ADR-131).
    foundation_copy: crate::foundation_copy::FoundationCopy,
    /// Tests: a reconciliation holds the state and waits while this is set,
    /// as a slow one would.
    #[cfg(test)]
    stalled: std::sync::atomic::AtomicBool,
}

impl AgentGateway {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        audit: Arc<dyn AuditLogger>,
        slot: Arc<AuditSlot>,
    ) -> Result<Self, listener::ListenerError> {
        Ok(Self {
            authorities: AuthorityStore::new(Arc::clone(&db), Arc::clone(&encryption), audit),
            db,
            encryption,
            control: WorkerControl::with_audit_slot(slot),
            listener: ListenerIdentity::generate()?,
            routes: ArcSwap::from_pointee(HashMap::new()),
            state: Mutex::new(State::default()),
            cutting: std::sync::Mutex::new(Vec::new()),
            wake: Arc::new(Notify::new()),
            reconciler: std::sync::Mutex::new(None),
            supervisor: listener::Supervisor::default(),
            apply_deadline_ms: std::sync::atomic::AtomicU64::new(
                u64::try_from(APPLY_DEADLINE.as_millis()).unwrap_or(u64::MAX),
            ),
            foundation_copy: Default::default(),
            #[cfg(test)]
            stalled: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The listener's certificate, which `temps vault run` pins.
    pub fn listener_certificate_pem(&self) -> &str {
        self.listener.certificate_pem()
    }

    pub(crate) fn listener_identity(&self) -> &ListenerIdentity {
        &self.listener
    }

    pub fn supervisor(&self) -> &listener::Supervisor {
        &self.supervisor
    }

    /// The binding serving the session whose token hashes to `token_hash`.
    pub fn route(&self, token_hash: &str) -> Option<Arc<SandboxBinding>> {
        self.routes
            .load()
            .get(token_hash)
            .map(|route| Arc::clone(&route.binding))
    }

    /// [`Self::route`] for a connection from `source`: a session whose key
    /// lists allowed networks is not served to an address outside them, so a
    /// session token is no way around the list its key is held to. In memory,
    /// like the lookup: at most 32 prefix comparisons.
    pub fn route_from(&self, token_hash: &str, source: IpAddr) -> Option<Arc<SandboxBinding>> {
        let routes = self.routes.load();
        let route = routes.get(token_hash)?;
        if !route.sources.allows(Some(source)) {
            tracing::warn!(
                api_key_id = route.api_key_id,
                session_id = %route.session_id,
                %source,
                "Agent session refused: its key does not allow this source network"
            );
            return None;
        }
        Some(Arc::clone(&route.binding))
    }

    /// Registers this process's worker boot once, and returns the interception
    /// CA agents must trust.
    pub async fn interception_ca_pem(&self) -> Result<String, GatewayError> {
        let mut state = self.state.lock().await;
        Ok(self.registered(&mut state).await?.ca_pem.clone())
    }

    async fn registered(&self, state: &mut State) -> Result<Arc<Registered>, GatewayError> {
        if let Some(registered) = &state.registered {
            return Ok(Arc::clone(registered));
        }
        let identity = self.control.identity();
        let register = |reason: String| GatewayError::Register {
            boot_id: identity.boot_id,
            reason,
        };
        let authority = self
            .authorities
            .register(None, &identity)
            .await
            .map_err(|e| register(e.to_string()))?;
        self.control
            .configure(authority.clone())
            .await
            .map_err(|e| register(e.to_string()))?;
        let row = temps_entities::sandbox_access_authorities::Entity::find_by_id(identity.boot_id)
            .one(self.db.as_ref())
            .await
            .map_err(|error| {
                tracing::error!(%error, boot_id = %identity.boot_id, "Cannot read the agent proxy's worker registration");
                register("reading its registration failed".into())
            })?
            .ok_or_else(|| register("registration disappeared".into()))?;
        let der = STANDARD
            .decode(&row.ca_certificate)
            .map_err(|_| register("stored CA certificate is not base64".into()))?;
        let registered = Arc::new(Registered {
            authority,
            ca_pem: der_to_pem(&der),
        });
        state.registered = Some(Arc::clone(&registered));
        Ok(registered)
    }

    /// Starts the reconciler. Calling it again does nothing.
    pub fn start(self: &Arc<Self>) {
        let Ok(mut task) = self.reconciler.lock() else {
            return;
        };
        if task.is_some() {
            return;
        }
        // The task holds the gateway weakly, so dropping the gateway aborts it.
        let gateway = Arc::downgrade(self);
        let wake = Arc::clone(&self.wake);
        *task = Some(tokio::spawn(async move {
            loop {
                let Some(current) = gateway.upgrade() else {
                    return;
                };
                current.supervisor.retry(&current).await;
                if let Err(error) = current.reconcile().await {
                    tracing::warn!(%error, "Agent proxy reconciliation failed; retrying on the next tick");
                }
                drop(current);
                tokio::select! {
                    _ = tokio::time::sleep(RECONCILE_INTERVAL) => {}
                    _ = wake.notified() => {}
                }
            }
        }));
    }

    /// Applies the current sessions now, bounded by a deadline: a started
    /// session is served, and an ended one cut, before the API answers.
    pub async fn apply_now(&self) -> Result<(), GatewayError> {
        let deadline = self.apply_deadline();
        tokio::time::timeout(deadline, self.reconcile())
            .await
            .map_err(|_| GatewayError::Timeout {
                seconds: deadline.as_secs(),
            })?
    }

    fn apply_deadline(&self) -> Duration {
        Duration::from_millis(
            self.apply_deadline_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Stops serving one ended session and cuts its tunnels now, without a
    /// reconciliation: an ended session must not depend on one completing.
    /// Its route is removed by token too, since a reconciliation interrupted
    /// by its deadline can leave a route its state no longer holds. Waits
    /// for a reconciliation under way, which may have read the session as
    /// live, and refuses only if that outlasts the deadline.
    pub async fn retire_session(
        &self,
        session_id: &str,
        token_hash: Option<&str>,
    ) -> Result<(), GatewayError> {
        let deadline = self.apply_deadline();
        let mut state = tokio::time::timeout(deadline, self.state.lock())
            .await
            .map_err(|_| GatewayError::Timeout {
                seconds: deadline.as_secs(),
            })?;
        let held = state.live.remove(session_id);
        let mut routes = HashMap::clone(&self.routes.load());
        let routed = token_hash.and_then(|hash| routes.remove(hash));
        if let Some(held) = &held {
            self.retire_binding(held.api_key_id, &held.binding);
        }
        if let Some(route) = routed {
            if !held
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(&held.binding, &route.binding))
            {
                self.retire_binding(route.api_key_id, &route.binding);
            }
        }
        // Under the state lock, so no reconciliation publishes in between.
        self.routes.store(Arc::new(routes));
        Ok(())
    }

    /// Stops serving every session of agent key `api_key_id` that storage no
    /// longer holds live (revoked, expired, deleted, or its key no longer
    /// active), and cuts their tunnels now, without a reconciliation: a key
    /// change must not depend on one completing. Sessions of the key still
    /// live (an expiry moved, not past) keep their binding. Succeeds only
    /// once every connection those bindings opened is closed. Waits for a
    /// reconciliation under way, and fails if that, the read and the closing
    /// outlast the deadline; bindings still closing are kept, so calling it
    /// again confirms them.
    pub async fn cut_ended_sessions_of_key(&self, api_key_id: i32) -> Result<usize, GatewayError> {
        let deadline = self.apply_deadline();
        let until = tokio::time::Instant::now() + deadline;
        let cut = tokio::time::timeout(deadline, self.cut_ended_of_key(api_key_id))
            .await
            .map_err(|_| GatewayError::Timeout {
                seconds: deadline.as_secs(),
            })??;
        let closing: Vec<Arc<SandboxBinding>> = self
            .cutting_lock()
            .iter()
            .filter(|cutting| cutting.api_key_id == api_key_id)
            .map(|cutting| Arc::clone(&cutting.binding))
            .collect();
        let mut open = 0;
        for binding in &closing {
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if let Err(error) = binding.revoke_and_wait(left).await {
                tracing::warn!(api_key_id, %error, "An ended agent session's connections are still closing");
                open += 1;
            }
        }
        self.prune_cutting();
        if open > 0 {
            return Err(GatewayError::NotCut {
                api_key_id,
                open,
                seconds: deadline.as_secs(),
            });
        }
        Ok(cut)
    }

    fn cutting_lock(&self) -> std::sync::MutexGuard<'_, Vec<Cutting>> {
        // The list holds no invariant a panicking holder could break.
        self.cutting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Forgets the revoked bindings whose connections are all closed.
    fn prune_cutting(&self) {
        self.cutting_lock()
            .retain(|cutting| cutting.binding.status().open_connections > 0);
    }

    /// Revokes a binding of agent key `api_key_id` and keeps it until its
    /// connections are seen closed. Every path that stops serving a session
    /// goes through here, so a cut of the key waits on the binding whichever
    /// path (a reconciliation, an end, the cut itself) revoked it first.
    fn retire_binding(&self, api_key_id: i32, binding: &Arc<SandboxBinding>) {
        binding.revoke();
        let mut cutting = self.cutting_lock();
        if !cutting
            .iter()
            .any(|held| Arc::ptr_eq(&held.binding, binding))
        {
            cutting.push(Cutting {
                api_key_id,
                binding: Arc::clone(binding),
            });
        }
    }

    async fn cut_ended_of_key(&self, api_key_id: i32) -> Result<usize, GatewayError> {
        use sea_orm::{ConnectionTrait, Statement};
        let mut state = self.state.lock().await;
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT s.id, k.allowed_cidrs FROM access_sessions s \
                 JOIN access_consumers c ON c.id = s.access_consumer_id AND c.kind = 'api_key' \
                 JOIN api_keys k ON k.id = c.api_key_id AND k.is_active \
                   AND (k.expires_at IS NULL OR k.expires_at > now()) \
                 WHERE c.api_key_id = $1 AND s.consumer_kind = 'api_key' \
                   AND s.revoked_at IS NULL AND s.expires_at > now()",
                [api_key_id.into()],
            ))
            .await
            .map_err(|source| plan::PlanError::Database {
                operation: "read an agent key's live sessions",
                source,
            })?;
        let mut live = std::collections::HashSet::new();
        let mut sources = AllowedSources::ANYWHERE;
        for row in &rows {
            let read = |source| plan::PlanError::Database {
                operation: "decode an agent key's live sessions",
                source,
            };
            live.insert(row.try_get::<String>("", "id").map_err(read)?);
            // The same key on every row.
            let cidrs: Option<Vec<String>> = row.try_get("", "allowed_cidrs").map_err(read)?;
            sources = AllowedSources::from_stored(cidrs.as_deref());
        }
        let ended = |key: i32, session_id: &str| key == api_key_id && !live.contains(session_id);
        let mut cut: Vec<Arc<SandboxBinding>> = Vec::new();
        state.live.retain(|session_id, held| {
            if ended(held.api_key_id, session_id) {
                cut.push(Arc::clone(&held.binding));
                false
            } else {
                true
            }
        });
        // By route too: a reconciliation interrupted by its deadline can
        // leave a route its state no longer holds.
        let mut routes = HashMap::clone(&self.routes.load());
        routes.retain(|_, route| {
            if ended(route.api_key_id, &route.session_id) {
                if !cut
                    .iter()
                    .any(|binding| Arc::ptr_eq(binding, &route.binding))
                {
                    cut.push(Arc::clone(&route.binding));
                }
                false
            } else {
                true
            }
        });
        for binding in &cut {
            self.retire_binding(api_key_id, binding);
        }
        // A changed list of allowed networks holds for the next connection of
        // the sessions kept, not only after the next reconciliation.
        for held in state.live.values_mut() {
            if held.api_key_id == api_key_id {
                held.sources = sources.clone();
            }
        }
        for route in routes.values_mut() {
            if route.api_key_id == api_key_id {
                route.sources = sources.clone();
            }
        }
        // Under the state lock, so no reconciliation publishes in between.
        self.routes.store(Arc::new(routes));
        if !cut.is_empty() {
            tracing::info!(
                api_key_id,
                sessions = cut.len(),
                "Agent key changed; cut the proxy bindings of its ended sessions"
            );
        }
        Ok(cut.len())
    }

    /// The binding serving live session `session_id`, so a test can watch
    /// its connections after the session is cut.
    #[cfg(test)]
    pub(crate) async fn binding_of(&self, session_id: &str) -> Option<Arc<SandboxBinding>> {
        let state = self.state.lock().await;
        state
            .live
            .get(session_id)
            .map(|live| Arc::clone(&live.binding))
    }

    /// How many revoked bindings of agent key `api_key_id` are kept until
    /// their connections are seen closed.
    #[cfg(test)]
    pub(crate) fn closing_bindings(&self, api_key_id: i32) -> usize {
        self.cutting_lock()
            .iter()
            .filter(|cutting| cutting.api_key_id == api_key_id)
            .count()
    }

    /// Shortens how long session starts and ends wait for the proxy.
    #[cfg(test)]
    pub(crate) fn set_apply_deadline(&self, deadline: Duration) {
        self.apply_deadline_ms.store(
            u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Makes reconciliations hold the proxy's state and wait while set.
    #[cfg(test)]
    pub(crate) fn stall_reconciliation(&self, stalled: bool) {
        self.stalled
            .store(stalled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Reads every live agent session and makes the data plane serve exactly
    /// those, renewing their lease.
    pub async fn reconcile(&self) -> Result<(), GatewayError> {
        self.prune_cutting();
        let mut state = self.state.lock().await;
        #[cfg(test)]
        while self.stalled.load(std::sync::atomic::Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !self.supervisor.accepting() {
            // Turned off: serve nothing, and cut the tunnels still open.
            self.retire_all(&mut state);
            return Ok(());
        }
        if state.registered.is_none() && !self.any_live_session().await? {
            // Nothing to serve and nothing served: do not register a boot.
            return Ok(());
        }
        let registered = self.registered(&mut state).await?;
        let boot_id = registered.authority.boot_id;
        let (row, rows) = plan::read(self.db.as_ref(), &self.foundation_copy, boot_id).await?;
        state.version += 1;
        let planned = plan::prepare(
            rows,
            row.sdk_node_id,
            state.version,
            self.encryption.as_ref(),
            chrono::Utc::now(),
        );
        if planned.is_empty() {
            self.retire_all(&mut state);
            return Ok(());
        }
        let identity = self.control.identity();
        let mut hashes = HashMap::new();
        let bindings = planned
            .into_iter()
            .map(|session| {
                let incarnation = session.binding.plan.target().incarnation_id;
                hashes.insert(
                    incarnation,
                    (
                        session.session_id,
                        session.token_hash,
                        session.api_key_id,
                        session.sources,
                    ),
                );
                session.binding
            })
            .collect();
        let issued = self
            .authorities
            .issue(None, &identity, row.desired_revision, bindings)
            .await
            .map_err(|e| GatewayError::Issue {
                boot_id,
                reason: e.to_string(),
            })?;
        // One snapshot carries every session's rules; install it once.
        let Some(first) = hashes
            .keys()
            .find_map(|incarnation| issued.binding_delivery(*incarnation, false).ok())
        else {
            self.retire_all(&mut state);
            return Ok(());
        };
        let install = |reason: String| GatewayError::Issue { boot_id, reason };
        let snapshot = first
            .policy
            .into_snapshot()
            .map_err(|e| install(e.to_string()))?;
        let (snapshot_version, _) = self
            .control
            .install_with_certificate(boot_id, &snapshot)
            .await
            .map_err(|e| install(e.to_string()))?;
        let mut live = HashMap::new();
        for (incarnation, (session_id, token_hash, api_key_id, sources)) in hashes {
            // Omitted for space by the issuer: not served this lease.
            let Ok(delivery) = issued.binding_delivery(incarnation, true) else {
                continue;
            };
            let existing = state.live.remove(&session_id);
            match self
                .apply(boot_id, incarnation, existing, delivery, snapshot_version)
                .await
            {
                Ok(binding) => {
                    live.insert(
                        session_id,
                        Live {
                            binding,
                            token_hash,
                            api_key_id,
                            sources,
                        },
                    );
                }
                Err(reason) => {
                    // One session's failure leaves the others served.
                    tracing::warn!(%session_id, reason, "Agent proxy could not apply a session; it is not served this lease");
                }
            }
        }
        // Whatever is left was not planned again: it ended, expired or lost
        // its key, link or issuer. Cut it now rather than at lease expiry.
        for (session_id, ended) in state.live.drain() {
            tracing::info!(%session_id, "Agent session ended; closing its proxy binding");
            self.retire_binding(ended.api_key_id, &ended.binding);
        }
        state.live = live;
        self.publish(&state);
        Ok(())
    }

    /// Updates a served session's binding, or creates it, and waits until
    /// it enforces `snapshot_version`. A failed binding is revoked.
    async fn apply(
        &self,
        boot_id: Uuid,
        incarnation: Uuid,
        existing: Option<Live>,
        delivery: SessionDelivery,
        snapshot_version: u64,
    ) -> Result<Arc<SandboxBinding>, String> {
        let binding = match existing {
            Some(existing) => {
                if let Err(error) = self
                    .control
                    .update(
                        boot_id,
                        &existing.binding,
                        SessionDelivery::binding_update(delivery.session, delivery.version),
                    )
                    .await
                {
                    self.retire_binding(existing.api_key_id, &existing.binding);
                    return Err(error.to_string());
                }
                existing.binding
            }
            None => self
                .control
                .bind(
                    boot_id,
                    SessionDelivery::binding_spec(
                        incarnation.to_string(),
                        delivery.session,
                        delivery.version,
                    ),
                    snapshot_version,
                )
                .await
                .map_err(|e| e.to_string())?,
        };
        if let Err(error) = binding.ready(snapshot_version).await {
            binding.revoke();
            return Err(error.to_string());
        }
        Ok(binding)
    }

    async fn any_live_session(&self) -> Result<bool, GatewayError> {
        use sea_orm::{ConnectionTrait, Statement};
        let row = self
            .db
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT EXISTS (SELECT 1 FROM access_sessions WHERE consumer_kind='api_key' \
                 AND revoked_at IS NULL AND expires_at > now()) AS live",
            ))
            .await
            .map_err(|source| plan::PlanError::Database {
                operation: "check for live agent sessions",
                source,
            })?;
        Ok(row
            .and_then(|row| row.try_get::<bool>("", "live").ok())
            .unwrap_or(false))
    }

    fn retire_all(&self, state: &mut State) {
        for (session_id, ended) in state.live.drain() {
            tracing::info!(%session_id, "Agent session ended; closing its proxy binding");
            self.retire_binding(ended.api_key_id, &ended.binding);
        }
        self.publish(state);
    }

    fn publish(&self, state: &State) {
        let routes = state
            .live
            .iter()
            .map(|(session_id, live)| {
                (
                    live.token_hash.clone(),
                    Route {
                        binding: Arc::clone(&live.binding),
                        session_id: session_id.clone(),
                        api_key_id: live.api_key_id,
                        sources: live.sources.clone(),
                    },
                )
            })
            .collect();
        self.routes.store(Arc::new(routes));
    }

    /// Wakes the reconciler without waiting for it.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Live bindings, for status and tests.
    pub fn live_sessions(&self) -> usize {
        self.routes.load().len()
    }
}

impl temps_auth::AgentKeyChangeListener for AgentGateway {
    /// Cuts the key's ended sessions now, then wakes the reconciler so the
    /// sessions still live (an expiry moved) are applied at once too.
    fn agent_key_changed(&self, api_key_id: i32) -> temps_auth::AgentKeyCutFuture<'_> {
        Box::pin(async move {
            tracing::debug!(api_key_id, "Agent key changed; cutting its ended sessions");
            let cut = self.cut_ended_sessions_of_key(api_key_id).await;
            self.wake();
            cut.map(|_| ())
                .map_err(|source| temps_auth::AgentKeyCutError {
                    api_key_id,
                    source: Box::new(source),
                })
        })
    }
}

impl Drop for AgentGateway {
    fn drop(&mut self) {
        if let Ok(mut task) = self.reconciler.lock() {
            if let Some(task) = task.take() {
                task.abort();
            }
        }
    }
}

/// The hash a session token is stored and looked up under.
pub fn token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn der_to_pem(der: &[u8]) -> String {
    let encoded = STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        pem.push_str(&String::from_utf8_lossy(chunk));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

#[cfg(test)]
mod tests;
