// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The managed superuser of an HA PostgreSQL cluster: prove the stored
//! credentials log in on the primary before the cluster is `running`, and
//! put the password back when they stop working.
//!
//! pg_auto_failover's initdb leaves the superuser without a password. Each
//! data node's entrypoint sets it from a background loop once PostgreSQL
//! accepts connections (see `NODE_APP_USER_LOOP` in `temps-providers-postgres`).
//! That loop used to give up after about two minutes, silently: a primary
//! that came up later never got the password, the cluster still reported
//! `running` (its health probe only reads the monitor), and every linked app
//! failed with `password authentication failed`. The control plane therefore
//! checks the one thing apps depend on, a login with the stored credentials:
//!
//! - [`wait_for_superuser_login`] gates `running` when a cluster is built,
//!   and fails it with a message naming the service and the member when no
//!   login succeeds in time;
//! - [`self_heal_superuser`] runs on every health check of a running cluster
//!   and re-applies the password on the primary, with bounded exponential
//!   backoff, when the primary refuses the credentials.
//!
//! Only credentials Temps manages are touched: the `username` / `password`
//! stored in the service's encrypted parameters. A cluster without a stored
//! password is left alone. The password never appears in a log line, an
//! error message or a command line.

use crate::externalsvc::postgres_cluster::{
    PostgresClusterService, SUPERUSER_APPLY_FAILED_EXIT, SUPERUSER_APPLY_STANDBY_EXIT,
    SUPERUSER_APPLY_UNREACHABLE_EXIT,
};
use crate::services::*;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How long, how often and how hard the readiness gate tries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SuperuserGatePolicy {
    /// Fail the cluster after this long without a successful login.
    pub deadline: Duration,
    /// Time between login attempts.
    pub poll_interval: Duration,
    /// Minimum time between two repairs while the primary keeps refusing
    /// the credentials; the member's own loop usually wins the race.
    pub repair_interval: Duration,
}

/// The gate a new cluster passes before it is `running`. Generous: a
/// restored primary replays WAL before it accepts connections, and a member
/// on a fresh worker may still be pulling its image. A primary that answers
/// and refuses the credentials is repaired within seconds, so the deadline
/// only matters when PostgreSQL never comes up.
pub(crate) const CLUSTER_SUPERUSER_GATE: SuperuserGatePolicy = SuperuserGatePolicy {
    deadline: Duration::from_secs(15 * 60),
    poll_interval: Duration::from_secs(5),
    repair_interval: Duration::from_secs(30),
};

/// Bound on one login attempt, so a black-holed address cannot stall the
/// gate or a health check.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound on one repair (`docker exec` of the repair command). The command
/// bounds its own psql calls (10 s connect, 10 s lock wait, 30 s per
/// statement); this also covers an exec that never returns, so a repair can
/// neither outlive the gate's deadline nor stall a health-check cycle.
const REPAIR_TIMEOUT: Duration = Duration::from_secs(90);

/// The managed superuser's stored credentials. `Debug` never shows the
/// password.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct StoredSuperuser {
    pub username: String,
    pub password: String,
    pub database: String,
}

impl std::fmt::Debug for StoredSuperuser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredSuperuser")
            .field("username", &self.username)
            .field("password", &"***")
            .field("database", &self.database)
            .finish()
    }
}

impl StoredSuperuser {
    /// The managed credentials in a cluster's decrypted parameters, or
    /// `None` when Temps stores no password for it (then it is not Temps'
    /// to verify or repair).
    pub fn from_parameters(parameters: &HashMap<String, serde_json::Value>) -> Option<Self> {
        let param = |key: &str| {
            parameters
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        Some(Self {
            password: param("password")?,
            username: param("username").unwrap_or_else(|| "postgres".to_string()),
            database: param("database").unwrap_or_else(|| "postgres".to_string()),
        })
    }

    /// `text` with every occurrence of the password replaced by `***`.
    /// Applied to every message built from a driver error or a member's
    /// output before it is logged or stored.
    pub fn redact(&self, text: &str) -> String {
        if self.password.is_empty() {
            text.to_string()
        } else {
            text.replace(&self.password, "***")
        }
    }
}

/// One login attempt as the managed superuser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SuperuserProbe {
    /// The primary accepted the stored credentials.
    Authenticated { member: String },
    /// The primary answered and refused them: the role, its password or
    /// its database is missing. Re-applying them fixes this.
    Rejected { member: String, reason: String },
    /// No answer to judge by: no primary is known yet, PostgreSQL is not
    /// accepting connections, or the network failed.
    Unavailable { reason: String },
}

/// Why the managed superuser could not be verified or repaired.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClusterSuperuserError {
    #[error(
        "Cluster service {service_id} ('{service_name}'): primary member '{member}' still refuses \
         the managed superuser '{username}' after {waited_secs}s ({reason}). Temps re-applied the \
         stored password {repairs} time(s){last_repair}. Apps linked to this cluster cannot log \
         in. Read the 'temps:' lines in the logs of '{member}', then Retry the cluster."
    )]
    StillRejected {
        service_id: i32,
        service_name: String,
        username: String,
        member: String,
        waited_secs: u64,
        reason: String,
        repairs: u32,
        last_repair: String,
    },

    #[error(
        "Cluster service {service_id} ('{service_name}'): could not log in as the managed \
         superuser '{username}' on any primary within {waited_secs}s ({reason}). Check that every \
         data member is running and has registered with the monitor (its logs say why not), then \
         Retry the cluster."
    )]
    NoLogin {
        service_id: i32,
        service_name: String,
        username: String,
        waited_secs: u64,
        reason: String,
    },

    #[error(
        "Cluster service {service_id}: could not re-apply the managed superuser on member \
         '{member}' (exit status {exit_code}): {reason}"
    )]
    RepairRefused {
        service_id: i32,
        member: String,
        exit_code: i64,
        reason: String,
    },

    #[error(
        "Cluster service {service_id}: could not re-apply the managed superuser on member \
         '{member}': {reason}"
    )]
    RepairUnreachable {
        service_id: i32,
        member: String,
        reason: String,
    },
}

/// What the gate and the self-heal need from a cluster. Implemented over
/// the manager for real clusters and by fakes in tests.
pub(crate) trait SuperuserCredentials: Send + Sync {
    /// Log in once on the current primary. Bounded in time.
    fn probe(&self) -> impl std::future::Future<Output = SuperuserProbe> + Send;

    /// Set the stored password (and create the role and database if
    /// missing) on `member`, which must be the primary.
    fn reapply(
        &self,
        member: &str,
    ) -> impl std::future::Future<Output = Result<(), ClusterSuperuserError>> + Send;
}

/// Who the gate is waiting for, for its messages.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GateSubject<'a> {
    pub service_id: i32,
    pub service_name: &'a str,
    pub username: &'a str,
}

/// Wait until the managed superuser logs in on the primary, re-applying the
/// password (at most every `repair_interval`) while the primary refuses it.
/// Fails after `deadline` with an error that names the service, the member
/// and the last reason. The error is boxed: it carries the whole story
/// (service, member, reason, repairs) and is returned once per gate.
pub(crate) async fn wait_for_superuser_login<C: SuperuserCredentials>(
    credentials: &C,
    subject: GateSubject<'_>,
    policy: SuperuserGatePolicy,
) -> Result<(), Box<ClusterSuperuserError>> {
    // One absolute deadline bounds everything: each probe and repair gets at
    // most the time left, the wait between attempts never sleeps past it,
    // and no probe starts once it has passed.
    let started = Instant::now();
    let deadline_at = started + policy.deadline;
    let mut last_repair_at: Option<Instant> = None;
    let mut repairs = 0u32;
    let mut last_repair_error: Option<String> = None;
    // The last completed refusal: kept through a later login attempt that
    // never finishes, so the final error still names the member and why.
    let mut last_rejection: Option<(String, String)> = None;
    // Set by every attempt before it is read.
    let mut last_reason: String;

    loop {
        let remaining = deadline_at.saturating_duration_since(Instant::now());
        let Ok(probe) = tokio::time::timeout(remaining, credentials.probe()).await else {
            last_reason = format!(
                "the login attempt did not finish within the gate's {}s",
                policy.deadline.as_secs()
            );
            // Out of time: this attempt ended at the deadline.
            let waited_secs = started.elapsed().as_secs();
            return Err(Box::new(gate_failure(
                subject,
                waited_secs,
                last_rejection,
                last_reason,
                repairs,
                last_repair_error,
            )));
        };
        match probe {
            SuperuserProbe::Authenticated { member } => {
                info!(
                    service_id = subject.service_id,
                    member = %member,
                    waited_secs = started.elapsed().as_secs(),
                    repairs,
                    "The managed superuser logs in on the cluster's primary"
                );
                return Ok(());
            }
            SuperuserProbe::Rejected { member, reason } => {
                // No repair is started once the deadline has passed: the
                // gate fails with what it has instead of outliving it.
                let due = Instant::now() < deadline_at
                    && last_repair_at.is_none_or(|at| at.elapsed() >= policy.repair_interval);
                if due {
                    warn!(
                        service_id = subject.service_id,
                        member = %member,
                        reason = %reason,
                        "The cluster's primary refuses the managed superuser; re-applying the \
                         stored password"
                    );
                    repairs += 1;
                    last_repair_at = Some(Instant::now());
                    let remaining = deadline_at.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(remaining, credentials.reapply(&member)).await {
                        Ok(Ok(())) => last_repair_error = None,
                        Ok(Err(e)) => {
                            warn!(
                                service_id = subject.service_id,
                                member = %member,
                                error = %e,
                                "Re-applying the managed superuser failed; will retry"
                            );
                            last_repair_error = Some(e.to_string());
                        }
                        Err(_) => {
                            warn!(
                                service_id = subject.service_id,
                                member = %member,
                                "Re-applying the managed superuser did not finish before the \
                                 gate's deadline"
                            );
                            last_repair_error =
                                Some("the repair did not finish before the deadline".to_string());
                        }
                    }
                }
                last_reason = reason.clone();
                last_rejection = Some((member, reason));
            }
            SuperuserProbe::Unavailable { reason } => {
                debug!(
                    service_id = subject.service_id,
                    reason = %reason,
                    "Waiting for the cluster's primary to accept a login as the managed superuser"
                );
                last_reason = reason;
                last_rejection = None;
            }
        }

        let now = Instant::now();
        if now < deadline_at {
            tokio::time::sleep(policy.poll_interval.min(deadline_at - now)).await;
        }
        if Instant::now() >= deadline_at {
            let waited_secs = started.elapsed().as_secs();
            return Err(Box::new(gate_failure(
                subject,
                waited_secs,
                last_rejection,
                last_reason,
                repairs,
                last_repair_error,
            )));
        }
    }
}

/// The gate's error at its deadline: the last refusal when the primary
/// refused the credentials, otherwise the last reason no login happened.
fn gate_failure(
    subject: GateSubject<'_>,
    waited_secs: u64,
    last_rejection: Option<(String, String)>,
    last_reason: String,
    repairs: u32,
    last_repair_error: Option<String>,
) -> ClusterSuperuserError {
    match last_rejection {
        Some((member, reason)) => ClusterSuperuserError::StillRejected {
            service_id: subject.service_id,
            service_name: subject.service_name.to_string(),
            username: subject.username.to_string(),
            member,
            waited_secs,
            reason,
            repairs,
            last_repair: last_repair_error
                .map(|e| format!("; the last attempt failed: {e}"))
                .unwrap_or_default(),
        },
        None => ClusterSuperuserError::NoLogin {
            service_id: subject.service_id,
            service_name: subject.service_name.to_string(),
            username: subject.username.to_string(),
            waited_secs,
            reason: last_reason,
        },
    }
}

/// What a cluster build does when the managed superuser still cannot log
/// in at the gate's deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuperuserGate {
    /// Fail the build: the cluster is marked `failed` with the gate's
    /// message, and Retry rebuilds it. For a new cluster and a Retry.
    Required,
    /// Warn and mark the cluster running anyway. For the rebuild after a
    /// restore: its primary carries the restored data, a long WAL replay
    /// can outlast the deadline, and a failed cluster invites a Retry that
    /// rebuilds members on empty volumes. The health check then reports the
    /// cluster degraded and keeps re-applying the password.
    BestEffort,
}

impl SuperuserGate {
    /// Apply this policy to the gate's result.
    pub(crate) fn verdict(
        self,
        service_id: i32,
        gate: Result<(), ExternalServiceError>,
    ) -> Result<(), ExternalServiceError> {
        match (self, gate) {
            (_, Ok(())) => Ok(()),
            (Self::Required, Err(e)) => Err(e),
            (Self::BestEffort, Err(e)) => {
                warn!(
                    service_id,
                    error = %e,
                    "The restored cluster is marked running although its managed superuser \
                     cannot log in yet; the health check keeps re-applying the stored password"
                );
                Ok(())
            }
        }
    }
}

/// Bounded exponential backoff between self-heal repairs of one cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RepairBackoff {
    /// Repairs since the credentials last worked.
    attempts: u32,
    /// No repair before this instant.
    next_at: Instant,
}

/// First wait after a repair that did not help: one health-check cycle.
const REPAIR_BACKOFF_BASE: Duration = Duration::from_secs(30);
/// The wait never grows past this, so a cluster fixed by hand, or one whose
/// primary comes back, is repaired within half an hour.
const REPAIR_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);

impl RepairBackoff {
    fn due(state: Option<&Self>, now: Instant) -> bool {
        state.is_none_or(|s| now >= s.next_at)
    }

    /// The state after a repair attempt at `now` that did not restore the
    /// login: the wait doubles from [`REPAIR_BACKOFF_BASE`] up to
    /// [`REPAIR_BACKOFF_MAX`].
    fn after_attempt(state: Option<&Self>, now: Instant) -> Self {
        let attempts = state.map_or(0, |s| s.attempts).saturating_add(1);
        let factor = 1u32
            .checked_shl(attempts.saturating_sub(1).min(16))
            .unwrap_or(u32::MAX);
        let wait = REPAIR_BACKOFF_BASE
            .saturating_mul(factor)
            .min(REPAIR_BACKOFF_MAX);
        Self {
            attempts,
            next_at: now + wait,
        }
    }
}

/// Self-heal state per cluster service id. Process-wide, like the readiness
/// watches: several manager instances can exist in one process. Holds one
/// small entry per cluster whose credentials are currently refused, removed
/// as soon as they work again, and pruned once stale (see
/// [`REPAIR_BACKOFF_STALE_AFTER`]), so a cluster deleted while broken does
/// not leave its entry behind for the life of the process.
static REPAIR_BACKOFF: LazyLock<Mutex<HashMap<i32, RepairBackoff>>> =
    LazyLock::new(Default::default);

/// An entry whose next attempt is this far in the past belongs to a cluster
/// that is no longer checked (deleted, or no longer running): a checked
/// cluster with a refused login re-reserves within one health-check cycle
/// of `next_at`. Dropping a live entry early only means one earlier repair.
const REPAIR_BACKOFF_STALE_AFTER: Duration = Duration::from_secs(60 * 60);

fn repair_backoff() -> std::sync::MutexGuard<'static, HashMap<i32, RepairBackoff>> {
    // Plain values only: a panic elsewhere cannot leave the map
    // inconsistent, so recover from poisoning instead of propagating it.
    REPAIR_BACKOFF
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Reserve the next repair of `service_id` at `now`, under the caller's lock
/// and before the repair is awaited, so two checks racing on one cluster
/// cannot both repair it or overwrite each other's backoff. `Ok` is the
/// state recorded for this attempt (a repair that does not help leaves it
/// in place); `Err` is how long until a repair is due. Prunes stale entries.
fn reserve_repair(
    backoff: &mut HashMap<i32, RepairBackoff>,
    service_id: i32,
    now: Instant,
) -> Result<RepairBackoff, Duration> {
    backoff.retain(|_, state| {
        now.saturating_duration_since(state.next_at) < REPAIR_BACKOFF_STALE_AFTER
    });
    let state = backoff.get(&service_id).copied();
    if !RepairBackoff::due(state.as_ref(), now) {
        return Err(state.map_or(Duration::ZERO, |s| s.next_at.saturating_duration_since(now)));
    }
    let next = RepairBackoff::after_attempt(state.as_ref(), now);
    backoff.insert(service_id, next);
    Ok(next)
}

/// What one self-heal pass found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelfHealOutcome {
    /// The managed superuser logs in; nothing to report.
    Healthy,
    /// It was refused, the password was re-applied, and it logs in now.
    Repaired { member: String },
    /// It is still refused. `message` says so for the health check.
    Refused { member: String, message: String },
    /// No primary answered; the cluster probe reports that on its own.
    Unknown,
}

/// One self-heal pass for a running cluster: log in, and when the primary
/// refuses the stored credentials, re-apply them unless the backoff says to
/// wait. Logged at `warn` with the service id; the password is never logged.
pub(crate) async fn self_heal_superuser<C: SuperuserCredentials>(
    credentials: &C,
    service_id: i32,
    username: &str,
) -> SelfHealOutcome {
    let (member, reason) = match credentials.probe().await {
        SuperuserProbe::Authenticated { .. } => {
            repair_backoff().remove(&service_id);
            return SelfHealOutcome::Healthy;
        }
        SuperuserProbe::Unavailable { .. } => return SelfHealOutcome::Unknown,
        SuperuserProbe::Rejected { member, reason } => (member, reason),
    };

    let reserved = reserve_repair(&mut repair_backoff(), service_id, Instant::now());
    let next = match reserved {
        Ok(next) => next,
        Err(wait) => {
            return SelfHealOutcome::Refused {
                message: format!(
                    "Apps cannot log in: primary member '{member}' refuses the managed superuser \
                     '{username}' ({reason}). Temps re-applies the stored password automatically; \
                     next attempt in {}s.",
                    wait.as_secs()
                ),
                member,
            };
        }
    };

    warn!(
        service_id,
        member = %member,
        reason = %reason,
        "The cluster's primary refuses the managed superuser; re-applying the stored password"
    );
    let repair = credentials.reapply(&member).await;
    if let Err(e) = &repair {
        warn!(
            service_id,
            member = %member,
            error = %e,
            "Re-applying the managed superuser failed"
        );
    }
    if let SuperuserProbe::Authenticated { member } = credentials.probe().await {
        repair_backoff().remove(&service_id);
        info!(
            service_id,
            member = %member,
            "Re-applied the managed superuser; apps can log in again"
        );
        return SelfHealOutcome::Repaired { member };
    }

    let detail = match repair {
        Ok(()) => "the repair ran but the login is still refused".to_string(),
        Err(e) => e.to_string(),
    };
    SelfHealOutcome::Refused {
        message: format!(
            "Apps cannot log in: primary member '{member}' refuses the managed superuser \
             '{username}' ({reason}). Re-applying the stored password did not help ({detail}); \
             next attempt in {}s.",
            next.next_at
                .saturating_duration_since(Instant::now())
                .as_secs()
        ),
        member,
    }
}

/// Classify a failed login by the server's answer. A refused password, a
/// missing role or a missing database are what re-applying the managed
/// superuser fixes; anything else (no route, TLS, a missing `pg_hba` entry,
/// the server starting up) is not judged.
fn classify_login_failure(member: String, message: String) -> SuperuserProbe {
    let lower = message.to_ascii_lowercase();
    let refused = lower.contains("password authentication failed")
        || lower.contains("28p01")
        || (lower.contains("role \"") && lower.contains("does not exist"))
        || (lower.contains("database \"") && lower.contains("does not exist"));
    if refused {
        SuperuserProbe::Rejected {
            member,
            reason: message,
        }
    } else {
        SuperuserProbe::Unavailable {
            reason: format!("primary member '{member}' did not accept a login: {message}"),
        }
    }
}

/// The cluster's primary according to monitor rows a health probe already
/// read: the one healthy node reporting a writable primary state, resolved
/// to its running data member. `None` when that is not unique (failover in
/// progress, stale reports), and then the self-heal skips this cycle rather
/// than guess.
pub(super) fn primary_from_monitor_states(
    states: &[ClusterNodeState],
    members: &[ServiceMemberInfo],
) -> Option<ServiceMemberInfo> {
    let mut writers = states.iter().filter(|node| {
        node.health == 1 && live_state_is_writable_primary(Some(node.state.as_str()))
    });
    let writer = writers.next()?;
    if writers.next().is_some() {
        return None;
    }
    trusted_primary_member(members, &writer.name).cloned()
}

/// [`classify_login_failure`] on the driver's raw message, then redact what
/// the outcome keeps. Redacting first could erase the very words a refusal
/// is recognised by when the password is one of them (`password`).
fn classify_login_error(login: &StoredSuperuser, member: String, raw: &str) -> SuperuserProbe {
    match classify_login_failure(member, raw.to_string()) {
        SuperuserProbe::Rejected { member, reason } => SuperuserProbe::Rejected {
            member,
            reason: login.redact(&reason),
        },
        SuperuserProbe::Unavailable { reason } => SuperuserProbe::Unavailable {
            reason: login.redact(&reason),
        },
        authenticated @ SuperuserProbe::Authenticated { .. } => authenticated,
    }
}

/// How one login on the presumed primary went.
#[derive(Debug)]
enum LoginAttempt {
    /// The server accepted the credentials; `in_recovery` is the session's
    /// answer to `SELECT pg_is_in_recovery()`.
    Accepted { in_recovery: Result<bool, String> },
    /// The connection or the authentication failed, with the driver's raw
    /// message (it may contain the password).
    Refused(String),
    /// Neither finished within [`LOGIN_TIMEOUT`].
    TimedOut,
}

/// The probe's verdict on one login. Only a session that is writable counts
/// as the primary accepting the managed superuser: a failover between the
/// monitor's answer and the dial can land on the former primary, now a
/// standby, which accepts the same credentials read-only.
fn judge_login(
    login: &StoredSuperuser,
    member: String,
    endpoint: &str,
    attempt: LoginAttempt,
) -> SuperuserProbe {
    match attempt {
        LoginAttempt::Accepted {
            in_recovery: Ok(false),
        } => SuperuserProbe::Authenticated { member },
        LoginAttempt::Accepted {
            in_recovery: Ok(true),
        } => SuperuserProbe::Unavailable {
            reason: format!(
                "member '{member}' accepted the login but is a standby (a failover is in progress)"
            ),
        },
        LoginAttempt::Accepted {
            in_recovery: Err(e),
        } => SuperuserProbe::Unavailable {
            reason: login.redact(&format!(
                "member '{member}' accepted the login but could not say whether it is the \
                 primary: {e}"
            )),
        },
        LoginAttempt::Refused(raw) => classify_login_error(login, member, &raw),
        LoginAttempt::TimedOut => SuperuserProbe::Unavailable {
            reason: format!(
                "login on primary member '{member}' at {endpoint} timed out after {}s",
                LOGIN_TIMEOUT.as_secs()
            ),
        },
    }
}

/// [`SuperuserCredentials`] for a real cluster, through the manager.
pub(crate) struct ManagedClusterSuperuser<'a> {
    manager: &'a ExternalServiceManager,
    service_id: i32,
    login: StoredSuperuser,
    /// The primary, when the caller already asked the monitor (the health
    /// probe has). `None`: look it up on every probe.
    known_primary: Option<ServiceMemberInfo>,
}

impl<'a> ManagedClusterSuperuser<'a> {
    /// `None` when Temps stores no password for the cluster.
    pub async fn load(
        manager: &'a ExternalServiceManager,
        service_id: i32,
    ) -> Result<Option<Self>, ExternalServiceError> {
        let parameters = manager.get_service_parameters(service_id).await?;
        Ok(
            StoredSuperuser::from_parameters(&parameters).map(|login| Self {
                manager,
                service_id,
                login,
                known_primary: None,
            }),
        )
    }

    /// Log in on `primary` instead of asking the monitor again.
    pub fn with_primary(mut self, primary: ServiceMemberInfo) -> Self {
        self.known_primary = Some(primary);
        self
    }

    pub fn username(&self) -> &str {
        &self.login.username
    }
}

impl SuperuserCredentials for ManagedClusterSuperuser<'_> {
    async fn probe(&self) -> SuperuserProbe {
        let lookup = match &self.known_primary {
            Some(primary) => Ok(Some(primary.clone())),
            None => {
                self.manager
                    .get_cluster_primary_member(self.service_id)
                    .await
            }
        };
        let primary = match lookup {
            Ok(Some(primary)) => primary,
            Ok(None) => {
                return SuperuserProbe::Unavailable {
                    reason: format!("service {} is not a cluster", self.service_id),
                }
            }
            Err(e) => {
                return SuperuserProbe::Unavailable {
                    reason: self.login.redact(&e.to_string()),
                }
            }
        };
        let (host, port) = match self
            .manager
            .stored_member_endpoint(self.service_id, &primary)
            .await
        {
            Ok(endpoint) => endpoint,
            Err(e) => {
                return SuperuserProbe::Unavailable {
                    reason: self.login.redact(&e.to_string()),
                }
            }
        };
        // Log in and ask the session whether it is writable, in one bound:
        // a failover between the monitor's answer and this dial can land on
        // the former primary, now a standby, which accepts the same login
        // read-only. That must not count as the primary accepting it.
        let login = tokio::time::timeout(LOGIN_TIMEOUT, async {
            let client = temps_providers_postgres::query::connect_with_private_tls_ladder(
                &host,
                port,
                &self.login.username,
                &self.login.password,
                &self.login.database,
            )
            .await
            .map_err(|e| e.to_string())?;
            let in_recovery = client
                .query_one("SELECT pg_is_in_recovery()", &[])
                .await
                .map(|row| row.get::<_, bool>(0))
                .map_err(|e| e.to_string());
            Ok::<_, String>(in_recovery)
        })
        .await;
        let attempt = match login {
            Ok(Ok(in_recovery)) => LoginAttempt::Accepted { in_recovery },
            Ok(Err(raw)) => LoginAttempt::Refused(raw),
            Err(_) => LoginAttempt::TimedOut,
        };
        judge_login(
            &self.login,
            primary.container_name,
            &format!("{host}:{port}"),
            attempt,
        )
    }

    async fn reapply(&self, member: &str) -> Result<(), ClusterSuperuserError> {
        let unreachable = |reason: String| ClusterSuperuserError::RepairUnreachable {
            service_id: self.service_id,
            member: member.to_string(),
            reason,
        };
        let members = self
            .manager
            .get_service_members(self.service_id)
            .await
            .map_err(|e| unreachable(self.login.redact(&e.to_string())))?;
        let target = members
            .iter()
            .find(|m| m.container_name == member && !m.is_monitor())
            .ok_or_else(|| {
                unreachable(format!(
                    "no data member named '{member}' in service {}",
                    self.service_id
                ))
            })?;
        let exec = tokio::time::timeout(
            REPAIR_TIMEOUT,
            self.manager.exec_in_member_with_env(
                target,
                PostgresClusterService::superuser_repair_command(),
                None,
                PostgresClusterService::superuser_repair_env(
                    &self.login.username,
                    &self.login.password,
                    &self.login.database,
                ),
            ),
        )
        .await
        .map_err(|_| {
            unreachable(format!(
                "the repair command did not finish within {}s",
                REPAIR_TIMEOUT.as_secs()
            ))
        })?;
        let (exit_code, _stdout, stderr) =
            exec.map_err(|e| unreachable(self.login.redact(&e.to_string())))?;
        if exit_code == 0 {
            return Ok(());
        }
        let stderr = self.login.redact(stderr.trim());
        let reason = if !stderr.is_empty() {
            stderr
        } else {
            match exit_code {
                SUPERUSER_APPLY_STANDBY_EXIT => "the member is a standby",
                SUPERUSER_APPLY_UNREACHABLE_EXIT => "PostgreSQL is not accepting local connections",
                SUPERUSER_APPLY_FAILED_EXIT => "PostgreSQL refused the statements",
                _ => "the repair command printed no reason",
            }
            .to_string()
        };
        Err(ClusterSuperuserError::RepairRefused {
            service_id: self.service_id,
            member: member.to_string(),
            exit_code,
            reason,
        })
    }
}

impl ExternalServiceManager {
    /// The readiness gate of a cluster being built: returns once the managed
    /// superuser logs in on the primary, or the error that fails the
    /// cluster. A cluster without a stored password passes.
    pub(super) async fn gate_cluster_on_superuser_login(
        &self,
        service_id: i32,
        service_name: &str,
    ) -> Result<(), ExternalServiceError> {
        let Some(credentials) = ManagedClusterSuperuser::load(self, service_id).await? else {
            debug!(
                service_id,
                "Cluster has no stored superuser password; nothing to verify before running"
            );
            return Ok(());
        };
        info!(
            service_id,
            deadline_secs = CLUSTER_SUPERUSER_GATE.deadline.as_secs(),
            "Waiting for the cluster's primary to accept the managed superuser before marking \
             it running"
        );
        let subject = GateSubject {
            service_id,
            service_name,
            username: credentials.username(),
        };
        wait_for_superuser_login(&credentials, subject, CLUSTER_SUPERUSER_GATE)
            .await
            .map_err(|e| ExternalServiceError::InitializationFailed {
                id: service_id,
                reason: e.to_string(),
            })
    }

    /// Self-heal pass for a running cluster, from its health check. Returns
    /// the message to report when apps still cannot log in.
    ///
    /// `primary` is the member the probe's own monitor query named, so this
    /// adds one login per check and nothing else (no second monitor query,
    /// no replication report).
    pub(super) async fn heal_cluster_superuser(
        &self,
        service: &temps_entities::external_services::Model,
        primary: ServiceMemberInfo,
    ) -> Option<String> {
        let credentials = match ManagedClusterSuperuser::load(self, service.id).await {
            Ok(Some(credentials)) => credentials.with_primary(primary),
            Ok(None) => return None,
            Err(e) => {
                warn!(
                    service_id = service.id,
                    error = %e,
                    "Could not read the cluster's stored credentials to verify its superuser"
                );
                return None;
            }
        };
        match self_heal_superuser(&credentials, service.id, credentials.username()).await {
            SelfHealOutcome::Refused { member, message } => {
                debug!(
                    service_id = service.id,
                    member = %member,
                    "Reporting the cluster degraded: its primary refuses the managed superuser"
                );
                Some(message)
            }
            SelfHealOutcome::Repaired { member } => {
                debug!(
                    service_id = service.id,
                    member = %member,
                    "Cluster superuser repaired during its health check"
                );
                None
            }
            SelfHealOutcome::Healthy | SelfHealOutcome::Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const SECRET: &str = "s3cret-pw-9f2c";

    /// Scripted cluster: answers `probe` from `answers` in order (the last
    /// one repeats) and records every repair.
    struct FakeCluster {
        answers: Mutex<Vec<SuperuserProbe>>,
        repairs: AtomicU32,
        /// After this many repairs the login works.
        heals_after_repairs: Option<u32>,
        repair_error: Option<String>,
        /// How long each probe and each repair takes.
        probe_delay: Duration,
        /// Probes before this many have been made are not delayed.
        delay_probes_after: u32,
        repair_delay: Duration,
        probes: AtomicU32,
    }

    impl FakeCluster {
        fn new(answers: Vec<SuperuserProbe>) -> Self {
            Self {
                answers: Mutex::new(answers),
                repairs: AtomicU32::new(0),
                heals_after_repairs: None,
                repair_error: None,
                probe_delay: Duration::ZERO,
                delay_probes_after: 0,
                repair_delay: Duration::ZERO,
                probes: AtomicU32::new(0),
            }
        }

        fn probes(&self) -> u32 {
            self.probes.load(Ordering::SeqCst)
        }

        fn repairs(&self) -> u32 {
            self.repairs.load(Ordering::SeqCst)
        }
    }

    impl SuperuserCredentials for FakeCluster {
        async fn probe(&self) -> SuperuserProbe {
            let earlier = self.probes.fetch_add(1, Ordering::SeqCst);
            if earlier >= self.delay_probes_after {
                tokio::time::sleep(self.probe_delay).await;
            }
            if let Some(n) = self.heals_after_repairs {
                if self.repairs() >= n {
                    return authenticated();
                }
            }
            let mut answers = self.answers.lock().unwrap();
            if answers.len() > 1 {
                answers.remove(0)
            } else {
                answers[0].clone()
            }
        }

        async fn reapply(&self, member: &str) -> Result<(), ClusterSuperuserError> {
            self.repairs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.repair_delay).await;
            match &self.repair_error {
                Some(reason) => Err(ClusterSuperuserError::RepairRefused {
                    service_id: 7,
                    member: member.to_string(),
                    exit_code: SUPERUSER_APPLY_FAILED_EXIT,
                    reason: reason.clone(),
                }),
                None => Ok(()),
            }
        }
    }

    fn authenticated() -> SuperuserProbe {
        SuperuserProbe::Authenticated {
            member: "postgres-db-1".to_string(),
        }
    }

    fn refused() -> SuperuserProbe {
        SuperuserProbe::Rejected {
            member: "postgres-db-1".to_string(),
            reason: "FATAL: password authentication failed for user \"postgres\"".to_string(),
        }
    }

    fn starting() -> SuperuserProbe {
        SuperuserProbe::Unavailable {
            reason: "no healthy primary reported by the monitor yet".to_string(),
        }
    }

    fn subject() -> GateSubject<'static> {
        GateSubject {
            service_id: 7,
            service_name: "orders-db",
            username: "postgres",
        }
    }

    const FAST_GATE: SuperuserGatePolicy = SuperuserGatePolicy {
        deadline: Duration::from_secs(120),
        poll_interval: Duration::from_secs(5),
        repair_interval: Duration::from_secs(30),
    };

    #[tokio::test(start_paused = true)]
    async fn gate_refuses_until_the_superuser_logs_in() {
        // PostgreSQL is not up, then refuses the password, then accepts it.
        let cluster = FakeCluster::new(vec![
            starting(),
            starting(),
            refused(),
            refused(),
            authenticated(),
        ]);
        let started = Instant::now();
        wait_for_superuser_login(&cluster, subject(), FAST_GATE)
            .await
            .expect("passes once the login works");
        // Four failed polls, five seconds apart, before the fifth succeeded.
        assert_eq!(started.elapsed(), Duration::from_secs(20));
        // Repaired on the first refusal, not again within the repair interval.
        assert_eq!(cluster.repairs(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn gate_fails_naming_the_service_and_member_when_the_password_never_works() {
        let mut cluster = FakeCluster::new(vec![refused()]);
        cluster.repair_error = Some("temps: PostgreSQL on port 5432 refused the statements".into());
        let error = wait_for_superuser_login(&cluster, subject(), FAST_GATE)
            .await
            .expect_err("never logs in");
        let message = error.to_string();
        for expected in [
            "Cluster service 7 ('orders-db')",
            "primary member 'postgres-db-1'",
            "managed superuser 'postgres'",
            "password authentication failed",
            "refused the statements",
            "Retry",
        ] {
            assert!(
                message.contains(expected),
                "missing {expected:?}: {message}"
            );
        }
        // Repaired every 30s within the 120s window (at 0, 30, 60 and 90s),
        // and never once the deadline has passed.
        assert_eq!(cluster.repairs(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn gate_fails_with_the_last_reason_when_no_primary_ever_answers() {
        let cluster = FakeCluster::new(vec![starting()]);
        let error = wait_for_superuser_login(&cluster, subject(), FAST_GATE)
            .await
            .expect_err("never answers");
        let message = error.to_string();
        assert!(
            matches!(
                *error,
                ClusterSuperuserError::NoLogin {
                    waited_secs: 120,
                    ..
                }
            ),
            "{message}"
        );
        assert!(message.contains("no healthy primary"), "{message}");
        assert_eq!(cluster.repairs(), 0, "nothing to repair without an answer");
    }

    #[tokio::test(start_paused = true)]
    async fn self_heal_reapplies_the_password_and_reports_the_cluster_healthy() {
        let service_id = 9_001;
        let mut cluster = FakeCluster::new(vec![refused()]);
        cluster.heals_after_repairs = Some(1);
        let outcome = self_heal_superuser(&cluster, service_id, "postgres").await;
        assert_eq!(
            outcome,
            SelfHealOutcome::Repaired {
                member: "postgres-db-1".into()
            }
        );
        assert_eq!(cluster.repairs(), 1);
        assert!(!repair_backoff().contains_key(&service_id));

        // Healthy clusters are left alone.
        let healthy = FakeCluster::new(vec![authenticated()]);
        assert_eq!(
            self_heal_superuser(&healthy, service_id, "postgres").await,
            SelfHealOutcome::Healthy
        );
        assert_eq!(healthy.repairs(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn self_heal_backs_off_between_repairs_that_do_not_help() {
        let service_id = 9_002;
        let cluster = FakeCluster::new(vec![refused()]);

        let first = self_heal_superuser(&cluster, service_id, "postgres").await;
        assert!(
            matches!(&first, SelfHealOutcome::Refused { message, .. } if message.contains("next attempt in 30s")),
            "{first:?}"
        );
        assert_eq!(cluster.repairs(), 1);

        // Within the backoff: reported, not repaired again.
        tokio::time::advance(Duration::from_secs(10)).await;
        self_heal_superuser(&cluster, service_id, "postgres").await;
        assert_eq!(cluster.repairs(), 1);

        // After it: repaired again, and the wait doubles.
        tokio::time::advance(Duration::from_secs(25)).await;
        let third = self_heal_superuser(&cluster, service_id, "postgres").await;
        assert_eq!(cluster.repairs(), 2);
        assert!(
            matches!(&third, SelfHealOutcome::Refused { message, .. } if message.contains("next attempt in 60s")),
            "{third:?}"
        );

        // A login that works again clears the backoff.
        let healed = FakeCluster::new(vec![authenticated()]);
        self_heal_superuser(&healed, service_id, "postgres").await;
        assert!(!repair_backoff().contains_key(&service_id));
    }

    #[tokio::test(start_paused = true)]
    async fn self_heal_does_not_repair_when_no_primary_answers() {
        let cluster = FakeCluster::new(vec![starting()]);
        assert_eq!(
            self_heal_superuser(&cluster, 9_003, "postgres").await,
            SelfHealOutcome::Unknown
        );
        assert_eq!(cluster.repairs(), 0);
    }

    #[test]
    fn repair_backoff_doubles_and_is_bounded() {
        let now = Instant::now();
        let mut state: Option<RepairBackoff> = None;
        let mut waits = Vec::new();
        for _ in 0..12 {
            let next = RepairBackoff::after_attempt(state.as_ref(), now);
            waits.push(next.next_at - now);
            state = Some(next);
        }
        assert_eq!(waits[0], Duration::from_secs(30));
        assert_eq!(waits[1], Duration::from_secs(60));
        assert_eq!(waits[2], Duration::from_secs(120));
        assert!(waits.iter().all(|w| *w <= REPAIR_BACKOFF_MAX));
        assert_eq!(*waits.last().unwrap(), REPAIR_BACKOFF_MAX);
        assert!(RepairBackoff::due(None, now));
        assert!(!RepairBackoff::due(state.as_ref(), now));
    }

    /// Two checks racing on one cluster (the background health loop and an
    /// on-demand check): the first reserves the repair before awaiting it,
    /// so the second sees it is not due instead of repairing too.
    #[test]
    fn a_repair_is_reserved_before_it_runs_so_racing_checks_do_not_repeat_it() {
        let mut backoff = HashMap::new();
        let now = Instant::now();
        let first = reserve_repair(&mut backoff, 1, now).expect("first check repairs");
        assert_eq!(first.attempts, 1);
        assert_eq!(
            reserve_repair(&mut backoff, 1, now),
            Err(REPAIR_BACKOFF_BASE),
            "the racing check waits for the reserved attempt"
        );
        assert_eq!(backoff[&1], first, "the reservation is not overwritten");
        // Once due, the next reservation doubles the wait.
        let second = reserve_repair(&mut backoff, 1, now + REPAIR_BACKOFF_BASE).unwrap();
        assert_eq!(second.attempts, 2);
        assert_eq!(
            second.next_at,
            now + REPAIR_BACKOFF_BASE + REPAIR_BACKOFF_BASE * 2
        );
    }

    /// A cluster deleted while its login was refused is never checked
    /// again; its entry is pruned by the next reservation instead of living
    /// for the life of the process. A cluster still being checked keeps its
    /// entry.
    #[test]
    fn stale_backoff_entries_are_pruned() {
        let mut backoff = HashMap::new();
        let now = Instant::now();
        reserve_repair(&mut backoff, 1, now).unwrap();
        let later = now + REPAIR_BACKOFF_BASE + REPAIR_BACKOFF_STALE_AFTER;
        reserve_repair(&mut backoff, 2, later - Duration::from_secs(1)).unwrap();
        assert!(backoff.contains_key(&1), "not stale yet");
        reserve_repair(&mut backoff, 3, later).unwrap();
        assert!(!backoff.contains_key(&1), "stale entry pruned");
        assert!(backoff.contains_key(&2) && backoff.contains_key(&3));
    }

    fn data_member(name: &str, status: &str) -> ServiceMemberInfo {
        ServiceMemberInfo {
            id: 1,
            role: "replica".to_string(),
            node_id: None,
            container_name: name.to_string(),
            hostname: None,
            port: Some(5432),
            status: status.to_string(),
            ordinal: 1,
            compute_ip: None,
            provisioning_step: None,
            provisioning_error: None,
            monitor_dropped_at: None,
            created_at: chrono::Utc::now(),
            live_state: None,
        }
    }

    fn node(name: &str, state: &str, health: i32) -> ClusterNodeState {
        ClusterNodeState {
            name: name.to_string(),
            state: state.to_string(),
            health,
            seconds_since_report: 0,
        }
    }

    /// The health probe hands the self-heal the primary from the monitor
    /// rows it already read, so the check adds one login and nothing else;
    /// when the rows do not name one healthy writer it skips the cycle.
    #[test]
    fn the_health_probe_names_the_primary_from_its_own_monitor_rows() {
        let members = [
            data_member("pg-1", "running"),
            data_member("pg-2", "running"),
        ];
        let primary = primary_from_monitor_states(
            &[node("pg-1", "secondary", 1), node("pg-2", "primary", 1)],
            &members,
        )
        .expect("one healthy primary");
        assert_eq!(primary.container_name, "pg-2");

        for (states, why) in [
            (
                vec![node("pg-1", "primary", 0), node("pg-2", "secondary", 1)],
                "unhealthy writer",
            ),
            (
                vec![node("pg-1", "primary", 1), node("pg-2", "wait_primary", 1)],
                "two writers",
            ),
            (
                vec![node("pg-1", "secondary", 1), node("pg-2", "catchingup", 1)],
                "no writer",
            ),
            (vec![node("pg-9", "primary", 1)], "writer is not a member"),
        ] {
            assert!(
                primary_from_monitor_states(&states, &members).is_none(),
                "{why}"
            );
        }
        let stopped = [data_member("pg-1", "stopped")];
        assert!(
            primary_from_monitor_states(&[node("pg-1", "primary", 1)], &stopped).is_none(),
            "a member that is not running is not trusted"
        );
    }

    /// A new cluster fails at the gate; a restored one is kept (its data
    /// must not be put at risk by a Retry) and left to the self-heal.
    #[test]
    fn the_gate_fails_a_new_cluster_but_not_a_restored_one() {
        let refused = || {
            Err(ExternalServiceError::InitializationFailed {
                id: 7,
                reason: "primary member 'pg-1' still refuses the managed superuser".into(),
            })
        };
        let error = SuperuserGate::Required
            .verdict(7, refused())
            .expect_err("a new cluster fails");
        assert!(error.to_string().contains("still refuses"), "{error}");
        assert!(SuperuserGate::BestEffort.verdict(7, refused()).is_ok());
        assert!(SuperuserGate::Required.verdict(7, Ok(())).is_ok());
    }

    /// A password that is one of the words a refusal is recognised by
    /// still classifies as a refusal (so the gate repairs it), and the kept
    /// reason is redacted.
    #[test]
    fn a_refusal_is_recognised_before_the_password_is_redacted() {
        let login = StoredSuperuser {
            username: "postgres".into(),
            password: "password".into(),
            database: "postgres".into(),
        };
        let probe = classify_login_error(
            &login,
            "pg-1".into(),
            "db error: FATAL: password authentication failed for user \"postgres\"",
        );
        match probe {
            SuperuserProbe::Rejected { member, reason } => {
                assert_eq!(member, "pg-1");
                assert!(!reason.contains("password"), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        let unavailable =
            classify_login_error(&login, "pg-1".into(), "connection refused: password");
        assert!(
            matches!(&unavailable, SuperuserProbe::Unavailable { reason } if !reason.contains("password")),
            "{unavailable:?}"
        );
    }

    /// A failover between the monitor's answer and the dial lands on the
    /// former primary, now a standby, which accepts the same login
    /// read-only. That must not satisfy the gate or the self-heal.
    #[tokio::test(start_paused = true)]
    async fn a_login_accepted_by_a_standby_is_not_the_primary_accepting_it() {
        let login = StoredSuperuser {
            username: "postgres".into(),
            password: SECRET.into(),
            database: "postgres".into(),
        };
        let judge = |attempt| judge_login(&login, "pg-1".into(), "db:5432", attempt);
        let standby = judge(LoginAttempt::Accepted {
            in_recovery: Ok(true),
        });
        assert!(
            matches!(&standby, SuperuserProbe::Unavailable { reason } if reason.contains("standby")),
            "{standby:?}"
        );
        assert_eq!(
            judge(LoginAttempt::Accepted {
                in_recovery: Ok(false)
            }),
            SuperuserProbe::Authenticated {
                member: "pg-1".into()
            }
        );
        let unknown = judge(LoginAttempt::Accepted {
            in_recovery: Err(format!("connection reset ({SECRET})")),
        });
        assert!(
            matches!(&unknown, SuperuserProbe::Unavailable { reason } if !reason.contains(SECRET)),
            "{unknown:?}"
        );
        assert!(matches!(
            judge(LoginAttempt::TimedOut),
            SuperuserProbe::Unavailable { .. }
        ));

        // The gate keeps waiting through a standby's answer and only passes
        // once the writable primary accepts the login.
        let cluster = FakeCluster::new(vec![standby, authenticated()]);
        let started = Instant::now();
        wait_for_superuser_login(&cluster, subject(), FAST_GATE)
            .await
            .expect("passes on the primary");
        assert_eq!(started.elapsed(), FAST_GATE.poll_interval);
        assert_eq!(cluster.repairs(), 0);
    }

    /// A repair that hangs (an exec that never returns) cannot hold the
    /// gate past its deadline.
    #[tokio::test(start_paused = true)]
    async fn the_gate_ends_at_its_deadline_even_when_a_repair_hangs() {
        let mut cluster = FakeCluster::new(vec![refused()]);
        cluster.repair_delay = Duration::from_secs(10_000);
        let started = Instant::now();
        let error = wait_for_superuser_login(&cluster, subject(), FAST_GATE)
            .await
            .expect_err("never logs in");
        assert_eq!(started.elapsed(), FAST_GATE.deadline);
        assert_eq!(cluster.repairs(), 1);
        assert!(
            error
                .to_string()
                .contains("did not finish before the deadline"),
            "{error}"
        );
    }

    /// Neither can a login attempt that hangs.
    #[tokio::test(start_paused = true)]
    async fn the_gate_ends_at_its_deadline_even_when_a_login_hangs() {
        let mut cluster = FakeCluster::new(vec![authenticated()]);
        cluster.probe_delay = Duration::from_secs(10_000);
        let started = Instant::now();
        let error = wait_for_superuser_login(&cluster, subject(), FAST_GATE)
            .await
            .expect_err("the login never finishes");
        assert_eq!(started.elapsed(), FAST_GATE.deadline);
        assert!(
            matches!(*error, ClusterSuperuserError::NoLogin { .. }),
            "{error}"
        );
    }

    /// A login that hangs after the primary refused the credentials does
    /// not erase that refusal: the error still names the member and why.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_login_after_a_refusal_keeps_the_refusal_in_the_error() {
        let mut cluster = FakeCluster::new(vec![refused()]);
        cluster.probe_delay = Duration::from_secs(10_000);
        cluster.delay_probes_after = 1;
        let started = Instant::now();
        let error = wait_for_superuser_login(&cluster, subject(), FAST_GATE)
            .await
            .expect_err("never logs in");
        assert_eq!(started.elapsed(), FAST_GATE.deadline);
        match *error {
            ClusterSuperuserError::StillRejected {
                ref member,
                ref reason,
                ..
            } => {
                assert_eq!(member, "postgres-db-1");
                assert!(
                    reason.contains("password authentication failed"),
                    "{reason}"
                );
            }
            ref other => panic!("expected the refusal, got {other:?}"),
        }
        assert_eq!(cluster.repairs(), 1);
    }

    /// The wait between attempts never sleeps past the deadline, and no
    /// probe starts after it: with a poll interval that does not divide the
    /// deadline, the gate still ends exactly at it.
    #[tokio::test(start_paused = true)]
    async fn the_gate_never_sleeps_or_probes_past_its_deadline() {
        let cluster = FakeCluster::new(vec![starting()]);
        let policy = SuperuserGatePolicy {
            deadline: Duration::from_secs(100),
            poll_interval: Duration::from_secs(30),
            repair_interval: Duration::from_secs(30),
        };
        let started = Instant::now();
        wait_for_superuser_login(&cluster, subject(), policy)
            .await
            .expect_err("never answers");
        assert_eq!(started.elapsed(), policy.deadline);
        // Probes at 0, 30, 60 and 90 s; none at 100 s.
        assert_eq!(cluster.probes(), 4);
    }

    #[test]
    fn login_failures_are_classified_by_what_a_repair_can_fix() {
        let member = || "postgres-db-1".to_string();
        for refused in [
            "db error: FATAL: password authentication failed for user \"postgres\"",
            "FATAL: role \"app\" does not exist",
            "FATAL: database \"app\" does not exist",
            "error 28P01",
        ] {
            assert!(
                matches!(
                    classify_login_failure(member(), refused.into()),
                    SuperuserProbe::Rejected { .. }
                ),
                "{refused}"
            );
        }
        for not_judged in [
            "connection refused",
            "FATAL: no pg_hba.conf entry for host \"10.0.0.5\", user \"postgres\"",
            "FATAL: the database system is starting up",
            "timed out",
        ] {
            assert!(
                matches!(
                    classify_login_failure(member(), not_judged.into()),
                    SuperuserProbe::Unavailable { .. }
                ),
                "{not_judged}"
            );
        }
    }

    #[test]
    fn stored_superuser_is_only_managed_with_a_password_and_never_shows_it() {
        let params = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
                .collect::<HashMap<_, _>>()
        };
        assert_eq!(StoredSuperuser::from_parameters(&params(&[])), None);
        assert_eq!(
            StoredSuperuser::from_parameters(&params(&[("password", "")])),
            None
        );
        let login = StoredSuperuser::from_parameters(&params(&[("password", SECRET)])).unwrap();
        assert_eq!(login.username, "postgres");
        assert_eq!(login.database, "postgres");
        assert!(!format!("{login:?}").contains(SECRET));
        assert_eq!(
            login.redact(&format!("postgresql://postgres:{SECRET}@db/x failed")),
            "postgresql://postgres:***@db/x failed"
        );
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The gate and the self-heal log what was refused and by whom, at
    /// `warn` with the service id, and neither the logs nor the messages
    /// they return carry the password, even when the cluster's own answers
    /// would have (the real implementation redacts them first).
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn neither_the_gate_nor_the_self_heal_logs_the_password() {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let login = StoredSuperuser {
            username: "postgres".into(),
            password: SECRET.into(),
            database: "postgres".into(),
        };
        // A driver error that echoes a connection string, redacted the way
        // the real probe redacts it.
        let echoed = login.redact(&format!(
            "password authentication failed for postgresql://postgres:{SECRET}@db/postgres"
        ));
        let rejected = SuperuserProbe::Rejected {
            member: "postgres-db-1".into(),
            reason: echoed,
        };
        let mut cluster = FakeCluster::new(vec![rejected]);
        cluster.repair_error = Some(login.redact(&format!("psql: {SECRET}")));

        let gate = wait_for_superuser_login(&cluster, subject(), FAST_GATE).await;
        let heal = self_heal_superuser(&cluster, 9_004, "postgres").await;

        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(captured.contains("WARN"), "logs: {captured}");
        assert!(captured.contains("service_id=7"), "logs: {captured}");
        assert!(captured.contains("service_id=9004"), "logs: {captured}");
        assert!(captured.contains("postgres-db-1"), "logs: {captured}");
        assert!(!captured.contains(SECRET), "password logged: {captured}");
        let gate_message = gate.expect_err("still refused").to_string();
        assert!(!gate_message.contains(SECRET), "{gate_message}");
        assert!(!format!("{heal:?}").contains(SECRET), "{heal:?}");
    }
}
