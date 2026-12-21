// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request, response and report types of the external-service manager.

use super::*;
use crate::externalsvc::{HealthProbeStatus, ServiceType};
use crate::readiness::{self, ReadinessPhase, ServiceReadiness};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use temps_entities::{external_services, project_services};
use utoipa::ToSchema;

/// Outcome of copying one managed S3 service's buckets into another.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct S3MigrationReport {
    pub source_service_id: i32,
    pub target_service_id: i32,
    pub source_backend: String,
    pub target_backend: String,
    /// Buckets that were copied, by their name on the source.
    pub buckets: Vec<String>,
}

/// Controls which logical database a deployment receives through a
/// project-to-service link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseProvisioningMode {
    /// All environments in the project share one database.
    Project,
    /// Each project/environment pair receives its own database.
    #[default]
    ProjectEnvironment,
    /// Every deployment reuses the explicitly configured database name.
    Custom,
}

impl DatabaseProvisioningMode {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::ProjectEnvironment => "project_environment",
            Self::Custom => "custom",
        }
    }

    pub(super) fn from_persisted(
        value: &str,
        service_id: i32,
        project_id: i32,
    ) -> Result<Self, ExternalServiceError> {
        match value {
            "project" => Ok(Self::Project),
            "project_environment" => Ok(Self::ProjectEnvironment),
            "custom" => Ok(Self::Custom),
            _ => Err(ExternalServiceError::InvalidDatabaseProvisioning {
                service_id,
                project_id,
                reason: format!("unknown persisted mode '{value}'"),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DatabaseProvisioningConfig {
    pub mode: DatabaseProvisioningMode,
    pub custom_database_name: Option<String>,
}

impl DatabaseProvisioningConfig {
    pub(super) fn validate(
        &self,
        service_id: i32,
        project_id: i32,
        service_type: &str,
    ) -> Result<(), ExternalServiceError> {
        let is_named_database = matches!(service_type, "postgres" | "mariadb" | "mongodb");
        if !is_named_database && self != &Self::default() {
            return Err(ExternalServiceError::InvalidDatabaseProvisioning {
                service_id,
                project_id,
                reason: format!("service type '{service_type}' does not provision named databases"),
            });
        }

        match (self.mode, self.custom_database_name.as_deref()) {
            (DatabaseProvisioningMode::Custom, Some(name))
                if crate::sandbox_engines::is_reserved_sandbox_database_name(name) =>
            {
                Err(ExternalServiceError::InvalidDatabaseProvisioning {
                    service_id,
                    project_id,
                    reason: format!(
                        "custom database name '{name}' starts with '{}', which is reserved for \
                         sandbox databases",
                        crate::sandbox_engines::SANDBOX_DATABASE_PREFIX
                    ),
                })
            }
            (DatabaseProvisioningMode::Custom, Some(name))
                if is_valid_custom_database_name(name) =>
            {
                Ok(())
            }
            (DatabaseProvisioningMode::Custom, Some(name)) => {
                Err(ExternalServiceError::InvalidDatabaseProvisioning {
                    service_id,
                    project_id,
                    reason: format!(
                        "custom database name '{name}' must match [a-z_][a-z0-9_]{{0,62}}"
                    ),
                })
            }
            (DatabaseProvisioningMode::Custom, None) => {
                Err(ExternalServiceError::InvalidDatabaseProvisioning {
                    service_id,
                    project_id,
                    reason: "custom mode requires custom_database_name".to_string(),
                })
            }
            (_, Some(_)) => Err(ExternalServiceError::InvalidDatabaseProvisioning {
                service_id,
                project_id,
                reason: "custom_database_name is only valid in custom mode".to_string(),
            }),
            (_, None) => Ok(()),
        }
    }

    pub(super) fn runtime_scope(
        &self,
        project_slug: &str,
        environment_slug: &str,
        service_id: i32,
        project_id: i32,
    ) -> Result<(String, String), ExternalServiceError> {
        match self.mode {
            DatabaseProvisioningMode::Project => Ok((project_slug.to_string(), String::new())),
            DatabaseProvisioningMode::ProjectEnvironment => {
                Ok((project_slug.to_string(), environment_slug.to_string()))
            }
            DatabaseProvisioningMode::Custom => self
                .custom_database_name
                .clone()
                .map(|name| (name, String::new()))
                .ok_or_else(|| ExternalServiceError::InvalidDatabaseProvisioning {
                    service_id,
                    project_id,
                    reason: "custom mode has no persisted custom database name".to_string(),
                }),
        }
    }

    pub(super) fn from_link(link: &project_services::Model) -> Result<Self, ExternalServiceError> {
        Ok(Self {
            mode: DatabaseProvisioningMode::from_persisted(
                &link.database_provisioning_mode,
                link.service_id,
                link.project_id,
            )?,
            custom_database_name: link.custom_database_name.clone(),
        })
    }
}

/// Whether `name` can be a link's custom database: `[a-z_][a-z0-9_]{0,62}`.
pub fn is_valid_custom_database_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=63).contains(&bytes.len())
        && matches!(bytes[0], b'a'..=b'z' | b'_')
        && bytes[1..]
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalServiceProjectScope {
    pub service_id: i32,
    pub project_ids: Vec<i32>,
    pub created_by_user_id: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct CreateExternalServiceRequest {
    pub name: String,
    pub service_type: ServiceType,
    pub version: Option<String>,
    pub parameters: HashMap<String, serde_json::Value>,
    /// Target node ID for the service. None = local (control plane).
    /// For cluster topology, this is ignored (members specify their own node_ids).
    pub node_id: Option<i32>,
    /// Service topology: "standalone" (default, single container) or "cluster" (HA multi-member).
    #[serde(default = "default_topology")]
    pub topology: String,
    /// Cluster member specifications for topology "cluster". Optional: when
    /// omitted the cluster gets a monitor, a primary and a replica, all on the
    /// control plane. When given it must hold exactly one monitor and at least
    /// one primary or replica. Each member specifies a role and a target node.
    #[serde(default)]
    pub members: Vec<ClusterMemberRequest>,
}

pub(super) fn default_topology() -> String {
    "standalone".to_string()
}

/// Request spec for a single cluster member.
#[derive(Debug, Clone, Deserialize)]
pub struct ClusterMemberRequest {
    /// Service-type-specific role (e.g., "monitor", "primary", "replica")
    pub role: String,
    /// Target worker node ID. None = local (control plane).
    pub node_id: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct ImportExternalServiceRequest {
    pub name: String,
    pub service_type: ServiceType,
    pub version: Option<String>,
    pub parameters: HashMap<String, serde_json::Value>,
    pub container_id: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateExternalServiceRequest {
    pub name: Option<String>,
    pub parameters: HashMap<String, serde_json::Value>,
    /// Docker image to use for the service (e.g., "gotempsh/postgres-walg:18-bookworm", "timescale/timescaledb-ha:pg18")
    /// When provided, the service container will be recreated with the new image
    pub docker_image: Option<String>,
}

/// Options for getting environment variables
#[derive(Debug, Clone, Default)]
pub struct EnvironmentVariableOptions {
    /// Include Docker container environment variables
    pub include_docker: bool,
    /// Include runtime-provisioned environment variables (requires project_id and environment_id)
    pub include_runtime: bool,
    /// Mask sensitive values (password, secret, key, token, etc.)
    pub mask_sensitive: bool,
    /// Return only variable names (no values)
    pub names_only: bool,
}

/// Response containing environment variables
#[derive(Debug, Serialize)]
pub struct EnvironmentVariablesResponse {
    pub variables: HashMap<String, String>,
    pub masked: bool,
}

#[derive(Debug, Serialize)]
pub struct ExternalServiceDetails {
    pub service: ExternalServiceInfo,
    pub parameter_schema: Option<serde_json::Value>,
    pub current_parameters: Option<HashMap<String, serde_json::Value>>,
    pub sensitive_parameters: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalServiceInfo {
    pub id: i32,
    pub name: String,
    pub service_type: ServiceType,
    pub version: Option<String>,
    pub status: String,
    pub connection_info: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Node ID where the service runs. None = control plane (local).
    /// For cluster topology, this is None (members have their own node_ids).
    pub node_id: Option<i32>,
    /// Service topology: "standalone" or "cluster".
    pub topology: String,
    /// Cluster members (empty for standalone services).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<ServiceMemberInfo>,
    /// Error message from failed initialization (None if no error).
    pub error_message: Option<String>,
    /// Whether metric collection is enabled for this service.
    #[serde(default)]
    pub metrics_enabled: bool,
    /// S3 source ID that this service's continuous archiving (Postgres/
    /// Timescale WAL-G `archive_command`, or MariaDB's binlog shipper)
    /// currently writes to. `None` for service types with no continuous
    /// archiving concept, or a Postgres/MariaDB service that has never had
    /// one provisioned. See `repoint_continuous_archive_source`.
    pub continuous_archive_s3_source_id: Option<i32>,
    /// When `continuous_archive_s3_source_id` was last set. `None` alongside
    /// a `Some` source id means it was set by the original provisioning
    /// flow rather than an explicit repoint.
    pub continuous_archive_pinned_at: Option<String>,
    /// Startup readiness while the service is `starting`, or why it failed
    /// to initialize when it is `failed`. `None` otherwise, and for engines
    /// without a readiness gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<ServiceReadiness>,
}

/// The readiness snapshot worth reporting for a service in `status`: the
/// live one while it is starting, the failure once it has failed. A
/// snapshot left over from an earlier start is never reported.
pub(crate) fn reported_readiness(
    status: &str,
    health_metadata: Option<&serde_json::Value>,
) -> Option<ServiceReadiness> {
    let readiness = ServiceReadiness::from_health_metadata(health_metadata)?;
    let current = match status {
        readiness::STARTING_STATUS => readiness.phase == ReadinessPhase::Starting,
        "failed" => readiness.phase == ReadinessPhase::Failed,
        _ => false,
    };
    current.then_some(readiness)
}

/// Aggregate health-probe result for a cluster service. Returned by
/// [`ExternalServiceManager::probe_cluster`] and consumed by the
/// background health monitor.
#[derive(Debug, Clone)]
pub struct ClusterProbeResult {
    pub status: HealthProbeStatus,
    /// Average response time across reachable members (ms).
    pub response_time_ms: Option<i32>,
    /// Per-member failure detail when status is Degraded or Down.
    pub error_message: Option<String>,
}

impl ClusterProbeResult {
    pub(super) fn down(reason: String) -> Self {
        Self {
            status: HealthProbeStatus::Down,
            response_time_ms: None,
            error_message: Some(reason),
        }
    }
}

/// Per-member health snapshot returned by
/// [`ExternalServiceManager::cluster_health`]. Renders the row in the
/// cluster-detail UI's Members table.
#[derive(Debug, Clone, Serialize)]
pub struct ClusterMemberHealth {
    /// pg_auto_failover's `nodename` for this member (e.g. `node-1`).
    pub nodename: String,
    /// `nodehost` reported by pg_auto_failover.
    pub nodehost: String,
    /// `nodeport` reported by pg_auto_failover.
    pub nodeport: i32,
    /// `pgautofailover.node.reportedstate` — what the node *last told the
    /// monitor* it was. Doesn't change when the node stops phoning home;
    /// use `health` + `seconds_since_report` to detect that.
    pub reported_state: String,
    /// `pgautofailover.node.goalstate` — what the monitor wants this node
    /// to become. When `goalstate != reported_state`, the cluster is in
    /// the middle of a transition (failover, demotion, etc.) and the UI
    /// should render an arrow.
    pub goal_state: String,
    /// `pgautofailover.node.health`, the monitor's own check of the node's
    /// PostgreSQL: `1` it answers, `0` the check fails, `-1` not checked
    /// yet. A node whose PostgreSQL stopped answering can still have a
    /// fresh `seconds_since_report`, its keeper being alive (F-ha-20).
    pub health: i32,
    /// Wall-clock seconds since pg_auto_failover last received a status
    /// report from this node. Computed server-side as
    /// `EXTRACT(EPOCH FROM now() - reporttime)`.
    pub seconds_since_report: i64,
    /// `pgautofailover.node.candidatepriority` — 0 means "never promote".
    pub candidate_priority: i32,
    /// `pgautofailover.node.replicationquorum` — t/f.
    pub replication_quorum: bool,
    /// From `pg_stat_replication.sync_state` on the primary, joined by
    /// `application_name = nodename`. `Some("sync"|"quorum"|"async")` for
    /// secondaries, `None` for the primary itself.
    pub sync_state: Option<String>,
    /// `replay_lag` from `pg_stat_replication`, in milliseconds. `None`
    /// for the primary or when no streaming row exists yet.
    pub replay_lag_ms: Option<i64>,
    /// `pgautofailover.node.reportedlsn`, as a byte position: the WAL
    /// position the node's keeper last reported (the primary's current
    /// position, a standby's received one). `None` when the monitor did
    /// not give one. Not part of the response.
    #[serde(skip)]
    pub reported_lsn: Option<i64>,
}

/// Health report for a cluster — what the UI needs to render the
/// per-member table. Returned by [`ExternalServiceManager::cluster_health`].
#[derive(Debug, Clone, Serialize)]
pub struct ClusterHealthReport {
    /// Wall-clock time the report was generated. Useful for the UI to
    /// display "X seconds ago".
    pub checked_at: chrono::DateTime<chrono::Utc>,
    /// Total round-trip to read `pgautofailover.node` from the monitor (ms).
    pub monitor_response_ms: i64,
    /// One row per registered data member in `pgautofailover.node`.
    /// Monitor itself is excluded because it has no `reportedstate` row.
    pub members: Vec<ClusterMemberHealth>,
    /// Set when the monitor itself was unreachable. UI should show a
    /// banner instead of (or above) the table in this case.
    pub monitor_error: Option<String>,
    /// Data members Temps runs for this cluster beyond the primary, whether
    /// or not they have registered with the monitor yet. Tells "a standby is
    /// still being set up" apart from "the cluster has no standby".
    pub configured_standbys: usize,
    /// Data members whose container Temps recorded as not running (stopped,
    /// exited, failed). A member like that is not being set up: it is down,
    /// and the protection verdict says so. Only feeds [`Self::protection`]'s
    /// sentence; not part of the response.
    #[serde(skip)]
    pub down_members: Vec<DownDataMember>,
    /// Every data member Temps records for this cluster, with its recorded
    /// status: who Temps may promote ([`RecordedDataMember::allows_promotion`]).
    /// Empty when the report was not built from Temps' records. Not part of
    /// the response.
    #[serde(skip)]
    pub data_members: Vec<RecordedDataMember>,
    /// What a login as the cluster's app user to the monitor's healthy
    /// primary found (F-ha-22): the monitor's own checks log in as
    /// pg_auto_failover's roles, which a switchover's fence lets through,
    /// so a primary that refuses every app looks healthy to it. `None`
    /// when it was not checked or the check said nothing either way. Not
    /// part of the response.
    #[serde(skip)]
    pub primary_app_access: Option<PrimaryAppAccess>,
    /// While [`Self::primary_app_access`] says the primary refuses the
    /// app's writes: since when, and what Temps knows of why (F-ha-23). Not
    /// part of the response.
    #[serde(skip)]
    pub primary_refusal: Option<PrimaryRefusal>,
}

/// Since when the primary refuses the app's writes, and what Temps knows
/// of the cause: see [`ClusterHealthReport::primary_refusal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryRefusal {
    /// When Temps fenced it, if it did and still remembers; otherwise when
    /// Temps' health check first saw it refusing.
    pub since: chrono::DateTime<chrono::Utc>,
    /// Why Temps fenced it, when it did, in a sentence.
    pub cause: Option<String>,
}

/// `seconds` as the operator reads a duration: `45s`, `13m 27s`, `2h 05m`.
pub(crate) fn describe_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60),
    }
}

/// What the app's login to the primary found: see
/// [`ClusterHealthReport::primary_app_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryAppAccess {
    /// Logged in, and a new session may write.
    Writable,
    /// Logged in, but every new session is read-only
    /// (`default_transaction_read_only` is on).
    ReadOnly,
    /// Its `pg_hba.conf` rejects the app's logins.
    Rejected,
}

/// A data member as Temps records it, for deciding whether it may be
/// promoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedDataMember {
    pub container_name: String,
    pub ordinal: i32,
    pub status: String,
}

impl RecordedDataMember {
    /// Whether the monitor row named `nodename` is this member's: under its
    /// container name, or `node-<ordinal>` for older clusters.
    pub fn is_listed_as(&self, nodename: &str) -> bool {
        self.container_name == nodename || format!("node-{}", self.ordinal) == nodename
    }

    /// Temps promotes only a standby it records as `running`: one being
    /// removed, failed, stopped or in any other lifecycle state is not,
    /// even while the monitor still reports it a healthy standby.
    pub fn allows_promotion(&self) -> Result<(), String> {
        if self.status != "running" {
            return Err(format!(
                "standby member {} is '{}', not running",
                self.container_name, self.status
            ));
        }
        Ok(())
    }
}

/// A data member of a cluster that is not running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownDataMember {
    pub container_name: String,
    /// Its provisioning failed, so a Start cannot bring it back: it has to
    /// be removed and the replica added again. Otherwise it was stopped (or
    /// exited) and a Start resumes it.
    pub provisioning_failed: bool,
    /// Lost with its node (offline past the failover grace period): neither
    /// a Start nor waiting brings it back; it has to be removed and replaced.
    pub lost: bool,
    /// Its row says running, but the monitor, read fine, does not list it
    /// past its join window (F-ha-18): dropped from the monitor, or never
    /// joined. Not being set up; it has to be removed and replaced.
    pub unregistered: bool,
    /// Older clusters registered the member with the monitor as
    /// `node-<ordinal>` rather than by its container name.
    pub ordinal: i32,
}

impl DownDataMember {
    /// Whether the monitor row named `nodename` is this member's.
    pub fn is_listed_as(&self, nodename: &str) -> bool {
        nodename == self.container_name || nodename == format!("node-{}", self.ordinal)
    }
}

/// Whether a cluster could fail over if its primary failed right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterProtectionState {
    /// At least one healthy, promotable standby is `secondary`.
    Protected,
    /// No standby could take over: none is configured, the first one is
    /// still being cloned (`wait_standby`/`catchingup`), or all are unhealthy.
    /// The cluster accepts writes, but a primary failure would be an outage.
    /// Also the state of a cluster whose primary takes no writes, whatever
    /// its standbys (the detail then opens with [`NOT_ACCEPTING_WRITES`]).
    NotProtected,
    /// The monitor could not be read, so it is not known.
    Unknown,
}

/// How [`ClusterProtection::detail`] opens when the primary the monitor
/// lists takes no writes (F-ha-20). The console titles the verdict by it.
pub const NOT_ACCEPTING_WRITES: &str = "Not accepting writes";

/// [`ClusterProtectionState`] plus the sentence that explains it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClusterProtection {
    pub state: ClusterProtectionState,
    /// Names the standby that protects the cluster, or what is missing and
    /// whether it is expected to resolve on its own.
    pub detail: String,
}

impl ClusterHealthReport {
    /// A report of a monitor that could not be read: no member rows, and
    /// `monitor_error` saying why, after `monitor_response_ms`.
    pub(crate) fn unreadable(monitor_response_ms: i64, monitor_error: String) -> Self {
        Self {
            configured_standbys: 0,
            down_members: Vec::new(),
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
            checked_at: chrono::Utc::now(),
            monitor_response_ms,
            members: vec![],
            monitor_error: Some(monitor_error),
        }
    }

    /// Whether a standby could take over now, from the monitor's view.
    ///
    /// A standby protects the cluster only once pg_auto_failover reports it
    /// `secondary` (and wants it there), healthy, and promotable
    /// (`candidate_priority > 0`). Until then a new cluster accepts SQL and
    /// lists every member as running, yet a primary failure cannot fail over,
    /// which is what this tells the operator.
    pub fn protection(&self) -> ClusterProtection {
        let protection = self.protection_with_lost_members();
        let unregistered = self.unregistered_member_names();
        if unregistered.is_empty() || protection.state == ClusterProtectionState::Unknown {
            return protection;
        }
        let note = crate::services::manager::unregistered_members_note(&unregistered);
        // F-ha-20: an outage of writes is what an operator reads first.
        let detail = if protection.detail.starts_with(NOT_ACCEPTING_WRITES) {
            format!("{} {note}.", protection.detail)
        } else {
            format!("{note}. {}", protection.detail)
        };
        ClusterProtection {
            state: protection.state,
            detail,
        }
    }

    /// Running data members the monitor does not list past their join
    /// window (see [`DownDataMember::unregistered`]), in a stable order.
    pub fn unregistered_member_names(&self) -> Vec<String> {
        self.down_members
            .iter()
            .filter(|m| m.unregistered)
            .map(|m| m.container_name.clone())
            .collect()
    }

    fn protection_with_lost_members(&self) -> ClusterProtection {
        let protection = self.protection_verdict();
        let lost = self.lost_member_names();
        if lost.is_empty() || protection.state == ClusterProtectionState::Unknown {
            return protection;
        }
        // F-ha-12: a lost member is reported whatever else holds, even with
        // a standby still protecting the primary.
        let data_members = self.configured_standbys + 1;
        let degraded = format!(
            "Degraded: {} of {} data members lost ({}): remove {} and add a replica on \
             another node to restore the cluster's redundancy.",
            lost.len(),
            data_members.max(lost.len()),
            lost.join(", "),
            if lost.len() == 1 { "it" } else { "them" },
        );
        // F-ha-20: an outage of writes is what an operator reads first.
        let detail = if protection.detail.starts_with(NOT_ACCEPTING_WRITES) {
            format!("{} {degraded}", protection.detail)
        } else {
            format!("{degraded} {}", protection.detail)
        };
        ClusterProtection {
            state: protection.state,
            detail,
        }
    }

    /// The verdict for a cluster whose `primary` takes no writes (see
    /// [`crate::services::cluster_state::unwritable_primary`]), naming what
    /// the monitor sees and who can take over. `ready` are the standbys
    /// that could.
    fn not_accepting_writes(
        report: &ClusterHealthReport,
        primary: &ClusterMemberHealth,
        ready: &[&str],
    ) -> ClusterProtection {
        use crate::services::cluster_state::keeper_reports;
        use crate::services::UNWRITABLE_PRIMARY_FAILOVER_AFTER;

        let keeper_reporting = keeper_reports(primary);
        let what = if keeper_reporting {
            format!(
                "{NOT_ACCEPTING_WRITES}: primary {} fails the monitor's health check while \
                 its keeper still reports it {} ({}s ago), so failover has not happened: \
                 pg_auto_failover fails over only once the keeper stops reporting.",
                primary.nodename, primary.reported_state, primary.seconds_since_report
            )
        } else {
            format!(
                "{NOT_ACCEPTING_WRITES}: primary {} has not reported to the monitor for {}s{}, \
                 and failover has not happened yet.",
                primary.nodename,
                primary.seconds_since_report,
                if primary.health == 0 {
                    " and fails its health check"
                } else {
                    ""
                }
            )
        };
        let standbys = ready.join(", ");
        let next = match crate::services::unwritable_primary_verdict(report) {
            crate::services::UnwritablePrimaryVerdict::FailOver { standby, .. } => format!(
                "Standby {standby} is in sync and can take over: Temps asks the monitor to \
                 fail over to it once the primary has taken no writes for {}s, or promote it \
                 now. A full disk on the primary's node is the usual cause.",
                UNWRITABLE_PRIMARY_FAILOVER_AFTER.as_secs()
            ),
            _ if ready.is_empty() => "No standby is ready to take over: bring the primary \
                 back (check its node's free disk space and its PostgreSQL log)."
                .to_string(),
            // A held failover is not one to force by hand: the reason may
            // be that promoting would lose acknowledged writes.
            crate::services::UnwritablePrimaryVerdict::Hold { reason, .. } if keeper_reporting => {
                format!(
                    "Temps is not asking the monitor to fail over: {reason}. Do not promote a \
                     standby by hand while that holds; bring the primary back (check its \
                     node's free disk space and its PostgreSQL log). A full disk on the \
                     primary's node is the usual cause."
                )
            }
            _ => {
                format!("The monitor promotes standby {standbys} once it gives up on the primary.")
            }
        };
        ClusterProtection {
            state: ClusterProtectionState::NotProtected,
            detail: format!("{what} {next}"),
        }
    }

    /// The verdict for a primary the monitor calls healthy that refuses the
    /// app's writes ([`Self::primary_app_access`]), most often a read-only
    /// fence Temps left on it (F-ha-22).
    fn primary_refuses_writes(&self) -> Option<ClusterProtection> {
        let primary = crate::services::cluster_state::healthy_writable_primary_nodename(self)?;
        let what = match self.primary_app_access? {
            PrimaryAppAccess::Writable => return None,
            PrimaryAppAccess::ReadOnly => format!(
                "primary {primary} lets the app connect, but every new session is read-only \
                 (default_transaction_read_only is on)"
            ),
            PrimaryAppAccess::Rejected => {
                format!("primary {primary} refuses the app's connections in its pg_hba.conf")
            }
        };
        let (how_long, cause) = match &self.primary_refusal {
            Some(refusal) => (
                format!(
                    " for {} (since {})",
                    describe_duration((self.checked_at - refusal.since).num_seconds()),
                    refusal.since.format("%Y-%m-%dT%H:%M:%SZ")
                ),
                refusal
                    .cause
                    .as_ref()
                    .map(|cause| format!(" {cause}."))
                    .unwrap_or_default(),
            ),
            None => (String::new(), String::new()),
        };
        Some(ClusterProtection {
            state: ClusterProtectionState::NotProtected,
            detail: format!(
                "{NOT_ACCEPTING_WRITES}: {what}{how_long}, while the failover monitor, whose \
                 checks it still lets in, reports it healthy.{cause} A '# temps-fence' block at \
                 the top of its pg_hba.conf means Temps made it read-only for a switchover or a \
                 demotion: Temps lifts it on the write guard's next pass (every few seconds) once \
                 the monitor shows {primary} as the settled primary with no switchover running. \
                 Without that block, an operator setting does this: check its pg_hba.conf and \
                 default_transaction_read_only."
            ),
        })
    }

    /// Data members lost with their node, or that the monitor has not heard
    /// from in a minute while failing its checks, in a stable order. Each
    /// counts once, under its container name when Temps knows it, whatever
    /// name the monitor lists it under.
    pub fn lost_member_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .down_members
            .iter()
            .filter(|m| m.lost)
            .map(|m| m.container_name.clone())
            .collect();
        for member in &self.members {
            if !crate::services::manager::monitor_lost_member(member) {
                continue;
            }
            let name = self
                .down_members
                .iter()
                .find(|down| down.is_listed_as(&member.nodename))
                .map_or_else(
                    || member.nodename.clone(),
                    |down| down.container_name.clone(),
                );
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    fn protection_verdict(&self) -> ClusterProtection {
        use crate::externalsvc::cluster_role::PgAutoFailoverState;

        if let Some(error) = &self.monitor_error {
            return ClusterProtection {
                state: ClusterProtectionState::Unknown,
                detail: format!(
                    "Failover protection is unknown: the monitor could not be read ({error})"
                ),
            };
        }
        let state_of = |m: &ClusterMemberHealth| {
            m.reported_state
                .parse::<PgAutoFailoverState>()
                .unwrap_or(PgAutoFailoverState::Other("(other)"))
        };
        // A member the monitor is turning into the primary (`init` → `single`
        // while the cluster starts) is not a standby, whatever it reports.
        let becoming_primary = |m: &ClusterMemberHealth| {
            state_of(m).is_primary()
                || m.goal_state
                    .parse::<PgAutoFailoverState>()
                    .is_ok_and(|goal| goal.is_primary())
        };
        let standbys: Vec<&ClusterMemberHealth> = self
            .members
            .iter()
            .filter(|m| !becoming_primary(m))
            .collect();
        let ready: Vec<&str> = standbys
            .iter()
            .filter(|m| {
                state_of(m) == PgAutoFailoverState::Secondary
                    && m.goal_state == "secondary"
                    && m.health == 1
                    && m.candidate_priority > 0
                    // A standby whose keeper went quiet is not known to be
                    // in sync: the failover eligibility uses the same bound.
                    && crate::services::cluster_state::keeper_reports(m)
            })
            .map(|m| m.nodename.as_str())
            .collect();
        // F-ha-20: a standby in sync does not make a cluster whose primary
        // takes no writes "Protected"; that is an outage, said first.
        if let Some(primary) = crate::services::cluster_state::unwritable_primary(self) {
            return Self::not_accepting_writes(self, primary, &ready);
        }
        // F-ha-22: nor does one whose primary refuses the apps' writes while
        // the monitor, whose checks it still lets in, calls it healthy.
        if let Some(refused) = self.primary_refuses_writes() {
            return refused;
        }
        // No member reports a writable state, as mid-failover (`demoted`
        // next to `prepare_promotion`): writes fail until one does,
        // whatever standbys stand ready. A cluster still starting (`init`)
        // keeps its own verdict below.
        let no_writer = !self
            .members
            .iter()
            .any(|m| crate::services::cluster_state::reports_writer_state(&m.reported_state));
        // Only a member the monitor still hears can be failing over, the
        // probe's rule: a silent one stays in its last state forever.
        let failing_over = self.members.iter().any(|m| {
            crate::services::cluster_state::monitor_hears(m)
                && crate::services::cluster_state::cluster_states::TRANSITIONAL
                    .contains(&m.reported_state.as_str())
        });
        if no_writer && (failing_over || !ready.is_empty()) {
            let states = self
                .members
                .iter()
                .map(|m| format!("{}={}", m.nodename, m.reported_state))
                .collect::<Vec<_>>()
                .join(", ");
            return ClusterProtection {
                state: ClusterProtectionState::NotProtected,
                detail: format!(
                    "{NOT_ACCEPTING_WRITES}: no member reports a writable state ({states}). {}",
                    if failing_over {
                        "A failover is in progress; this normally clears within seconds. If it \
                         persists, promote a running standby."
                    } else {
                        "The monitor has no primary: promote a running standby, or start the \
                         cluster's stopped members first."
                    }
                ),
            };
        }
        if !ready.is_empty() {
            return ClusterProtection {
                state: ClusterProtectionState::Protected,
                detail: if ready.len() == 1 {
                    format!(
                        "Protected: standby {} is in sync and can take over if the primary fails",
                        ready[0]
                    )
                } else {
                    format!(
                        "Protected: standbys {} are in sync and can take over if the primary fails",
                        ready.join(", ")
                    )
                },
            };
        }
        // No standby can take over and Temps recorded a data member as down:
        // that is the cause to act on, whatever state the monitor last saw it
        // in (a standby stopped during its initial copy still reads as
        // catching up there). Waiting will not fix it.
        // Only with a standby configured: starting the only data member
        // cannot create one, so that case keeps the add-a-replica advice.
        // A lost member is reported by `protection` itself, with its own
        // remedy: starting the stopped members cannot bring it back.
        let lost = self.lost_member_names();
        let unregistered = self.unregistered_member_names();
        let down: Vec<&DownDataMember> = self
            .down_members
            .iter()
            .filter(|m| !m.lost && !m.unregistered && !lost.contains(&m.container_name))
            .collect();
        if self.configured_standbys > 0 && !down.is_empty() {
            let names = |failed: bool| {
                down.iter()
                    .filter(|m| m.provisioning_failed == failed)
                    .map(|m| m.container_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let (stopped, failed) = (names(false), names(true));
            let mut detail =
                "Not protected: no standby can take over if the primary fails.".to_string();
            if !stopped.is_empty() {
                detail.push_str(&format!(
                    " Member(s) {stopped} are not running: start the service's stopped \
                     members to restore failover."
                ));
            }
            if !failed.is_empty() {
                detail.push_str(&format!(
                    " Member(s) {failed} did not finish provisioning: add a replica first, then \
                     remove them (a cluster keeps at least two data members, so a removal is \
                     refused until the new replica is in)."
                ));
            }
            return ClusterProtection {
                state: ClusterProtectionState::NotProtected,
                detail,
            };
        }
        if standbys.is_empty() {
            // F-ha-18: only members neither lost nor unregistered past their
            // join window can still be joining. The others are named, with
            // their remedy, by `protection`; waiting does not fix them.
            // Only members of the roster count against it: a monitor
            // registration with no member behind it (left by a removal while
            // the monitor was unreadable) is named as lost, but it never
            // took a configured slot.
            let lost_in_roster = self.down_members.iter().filter(|m| m.lost).count();
            let joining = self
                .configured_standbys
                .saturating_sub(lost_in_roster + unregistered.len());
            return ClusterProtection {
                state: ClusterProtectionState::NotProtected,
                detail: if joining > 0 {
                    format!(
                        "Not yet protected: {joining} standby member(s) are still being set up \
                         and have not registered with the monitor. The cluster cannot fail over \
                         until a standby reaches secondary"
                    )
                } else if self.configured_standbys > 0 {
                    "Not protected: no standby is registered with the monitor, so a primary \
                     failure cannot fail over"
                        .to_string()
                } else {
                    "Not protected: the cluster has no standby, so a primary failure \
                     cannot fail over. Add a replica member"
                        .to_string()
                },
            };
        }
        // A lost standby is not copying anything, whatever it last reported:
        // `protection` already says to remove and replace it.
        let row_lost = |m: &ClusterMemberHealth| {
            crate::services::manager::monitor_lost_member(m)
                || self
                    .down_members
                    .iter()
                    .any(|down| down.lost && down.is_listed_as(&m.nodename))
        };
        let cloning: Vec<String> = standbys
            .iter()
            .filter(|m| !row_lost(m))
            .filter(|m| {
                matches!(m.reported_state.as_str(), "wait_standby" | "catchingup")
                    || (m.reported_state == "init" && m.goal_state != "init")
            })
            .map(|m| format!("{} ({})", m.nodename, m.reported_state))
            .collect();
        if !cloning.is_empty() {
            return ClusterProtection {
                state: ClusterProtectionState::NotProtected,
                detail: format!(
                    "Not yet protected: standby {} is still copying or catching up with \
                     the primary. The cluster accepts writes, but cannot fail over until a \
                     standby reaches secondary",
                    cloning.join(", ")
                ),
            };
        }
        ClusterProtection {
            state: ClusterProtectionState::NotProtected,
            detail: format!(
                "Not protected: no standby is a healthy, promotable secondary ({})",
                standbys
                    .iter()
                    .map(|m| format!(
                        "{}: {} → {}, health {}, candidate priority {}",
                        m.nodename, m.reported_state, m.goal_state, m.health, m.candidate_priority
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        }
    }
}

/// Public info about a cluster member.
#[derive(Debug, Clone, Serialize)]
pub struct ServiceMemberInfo {
    pub id: i32,
    pub role: String,
    pub node_id: Option<i32>,
    pub container_name: String,
    pub hostname: Option<String>,
    pub port: Option<i32>,
    pub status: String,
    pub ordinal: i32,
    /// Container's overlay IP from `temps-overlay`, when known. Populated
    /// by the lifecycle hook (ADR-011 Phase 3). The cluster health probe
    /// prefers this over `hostname` because it's the only path that
    /// reliably reaches the container from any node.
    pub compute_ip: Option<String>,
    /// Most recent provisioning phase, written by initial cluster creation
    /// and by the add-member task. See `member_provisioning_step` for the
    /// canonical names. NULL for members created before steps were recorded.
    pub provisioning_step: Option<String>,
    pub provisioning_error: Option<String>,
    /// When Temps force-dropped this member from the pg_auto_failover
    /// monitor while it was lost with its node (see
    /// `service_members.monitor_dropped_at`). Internal: feeds the health
    /// verdict, not part of any response.
    #[serde(skip)]
    pub monitor_dropped_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the member's row was created. Internal: tells a member still
    /// joining the monitor from one that should have joined long ago.
    #[serde(skip)]
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Live FSM state from the pg_auto_failover monitor (`primary`,
    /// `secondary`, `catchingup`, `report_lsn`, …). `None` when the
    /// monitor is unreachable, not applicable (non-cluster service), or
    /// the row is the monitor itself.
    ///
    /// **This is the source of truth for the "is this node primary?"
    /// question.** `role` reflects what we wrote at provisioning time and
    /// can lag behind reality after a failover. UI badges, role checks
    /// in admin actions, and connection-string builders should prefer
    /// `live_state` when set.
    pub live_state: Option<String>,
}

impl ServiceMemberInfo {
    /// Typed view of `role`. Returns `None` for any unrecognised string —
    /// callers that only care about `is_monitor()`/`is_data_member()` should
    /// use those helpers instead.
    pub fn cluster_role(&self) -> Option<crate::ClusterRole> {
        role_from_str(&self.role)
    }

    pub fn is_monitor(&self) -> bool {
        is_role_monitor(&self.role)
    }

    pub fn is_primary(&self) -> bool {
        is_role_primary(&self.role)
    }

    pub fn is_data_member(&self) -> bool {
        is_role_data_member(&self.role)
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct ProjectInfo {
    pub id: i32,
    pub slug: String,
    pub created_at: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct ProjectServiceInfo {
    pub id: i32,
    pub project: ProjectInfo,
    pub service: ExternalServiceInfo,
    pub database_provisioning_mode: DatabaseProvisioningMode,
    pub custom_database_name: Option<String>,
}

/// Persisted health snapshot returned by `get_health_snapshot`.
#[derive(Debug, Clone, Serialize)]
pub struct ServiceHealthSnapshot {
    pub service_id: i32,
    /// "operational" | "degraded" | "down" | null (never probed)
    pub status: Option<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub consecutive_failures: i32,
    pub response_time_ms: Option<i32>,
    /// 24-hour uptime percentage computed from stored history (0.0 — 100.0).
    /// None when there's not enough history to compute.
    pub uptime_24h_percent: Option<f64>,
    /// Most recent check results, newest-first.
    pub recent_checks: Vec<HealthCheckEntry>,
    /// The still-open (firing or acknowledged) down alarm for this service.
    /// Only looked up once the failure streak reaches the alert threshold.
    pub down_alarm: Option<ServiceDownAlarm>,
}

/// The open `external_service_down` alarm raised by the health monitor.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ServiceDownAlarm {
    pub alarm_id: i32,
    pub status: String,
    pub fired_at: chrono::DateTime<chrono::Utc>,
    pub silenced_until: Option<chrono::DateTime<chrono::Utc>>,
}

/// Minimal per-service status entry returned by `list_health_statuses`.
/// Powers the status dot on the Storage list page.
#[derive(Debug, Clone, Serialize)]
pub struct ServiceHealthStatusEntry {
    pub service_id: i32,
    /// "operational" | "degraded" | "down" | null (never probed)
    pub status: Option<String>,
    pub last_checked_at: Option<String>,
    pub consecutive_failures: i32,
}

/// A single history entry returned alongside the health snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct HealthCheckEntry {
    pub checked_at: String,
    pub status: String,
    pub response_time_ms: Option<i32>,
    pub error_message: Option<String>,
}

/// Snapshot of a container's lifecycle state from `docker inspect`.
/// `restart_count` and `oom_killed` are the load-bearing fields when
/// diagnosing crash loops — the kernel OOM killer never reaches the
/// application's logs, so seeing `oom_killed=true` is the only signal
/// that a memory limit was the cause.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ContainerRuntimeInfo {
    /// `service_members.role` for cluster members; "standalone" otherwise.
    pub role: String,
    /// Stable name of the Docker container (e.g. `postgres-mydb`).
    pub container_name: String,
    /// Container Docker id, when present. None = container does not exist
    /// (was never created or was removed externally).
    pub container_id: Option<String>,
    /// Bollard container state ("running", "exited", "dead", etc.). None
    /// when the container does not exist.
    pub status: Option<String>,
    /// Total restarts since the container was created. Useful for
    /// detecting crash loops — a steady stream means something is killing
    /// the container repeatedly (frequently OOM).
    pub restart_count: Option<i64>,
    /// True when the container's last termination was caused by the
    /// kernel OOM killer. Set if the user enabled hard memory limits
    /// and the working set exceeded them.
    pub oom_killed: Option<bool>,
    /// Last container exit code, when known. Non-zero = unclean stop.
    pub exit_code: Option<i64>,
    /// ISO-8601 timestamp of when the container last started. None when
    /// it has never started (i.e. created but never run).
    pub started_at: Option<String>,
    /// ISO-8601 timestamp of the most recent termination, when known.
    pub finished_at: Option<String>,
    /// Currently-effective Docker image (e.g. `gotempsh/postgres-walg:18-bookworm`).
    pub image: Option<String>,
    /// Currently-applied resource limits read off the container's
    /// `HostConfig`. Compare this against the user-configured limits to
    /// detect drift (an old container that never picked up new caps).
    pub resource_limits: crate::externalsvc::ServiceResourceLimits,
    /// Why the fields above could not be read, when they could not: this
    /// server has no Docker daemon for a local container, the agent on the
    /// container's node could not be reached, or it is too old to report
    /// this. `None` with an empty `container_id` means the container does
    /// not exist.
    pub unavailable_reason: Option<String>,
}

/// Aggregate runtime info for an external service. For standalone services,
/// `members` has exactly one entry. For clusters, one entry per member.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceRuntimeReport {
    pub service_id: i32,
    pub topology: String,
    pub members: Vec<ContainerRuntimeInfo>,
}

/// Live resource usage sample for a single container.
///
/// `cpu_percent` is computed by Docker's standard formula:
///   ((cpu_delta / system_delta) * online_cpus) * 100
/// `memory_percent` is `(memory_usage / memory_limit) * 100` — when no
/// memory limit is set the limit reported by Docker is the host's total
/// RAM, so a 5% reading means "5% of host RAM", not "5% of allocated".
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ContainerStatsSample {
    pub role: String,
    pub container_name: String,
    /// CPU usage as a percentage. `None` when the container is not running
    /// (Docker returns no usable counters).
    pub cpu_percent: Option<f64>,
    /// Resident memory usage in bytes.
    pub memory_usage_bytes: Option<u64>,
    /// Memory limit in bytes (host RAM if no limit set).
    pub memory_limit_bytes: Option<u64>,
    /// Memory usage as a percentage of `memory_limit_bytes`.
    pub memory_percent: Option<f64>,
    /// Number of cores Docker observed at sample time. Used by the UI
    /// to label "x/y cores" instead of just a percent.
    pub online_cpus: Option<u32>,
    /// Why no sample could be taken, when none could: this server has no
    /// Docker daemon for a local container, the agent on the container's
    /// node could not be reached, or it is too old to report usage. `None`
    /// with empty fields means the container is missing or stopped.
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceStatsReport {
    pub service_id: i32,
    pub topology: String,
    pub members: Vec<ContainerStatsSample>,
}

/// Per-container outcome of a live `docker update` call. Surfaced from the
/// PATCH /resources endpoint so the UI can tell the operator whether the
/// new caps are already in effect or whether they only apply on next
/// recreate (e.g., container was missing).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ResourceLimitApplyResult {
    /// `service_members.role` for cluster members; "standalone" otherwise.
    pub role: String,
    pub container_name: String,
    /// One of:
    /// - "applied"  — Docker accepted the update; caps are live now.
    /// - "missing"  — container does not exist; caps stored, will apply on next start.
    /// - "stopped"  — container exists but isn't running; Docker still
    ///   accepts the update (the new caps apply on next start).
    /// - "failed"   — `docker update` returned an error (see `error`).
    pub outcome: String,
    /// Populated only when `outcome == "failed"`.
    pub error: Option<String>,
}

/// Response from PATCH /external-services/{id}/resources.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ResourceLimitsUpdateResponse {
    /// The limits that were persisted to the encrypted config.
    pub limits: crate::externalsvc::ServiceResourceLimits,
    /// Per-container result of trying to apply the limits live.
    pub applied: Vec<ResourceLimitApplyResult>,
    /// Set when a new `/dev/shm` size was saved but could not be applied,
    /// because that needs a new container and replacing it was refused or
    /// failed (the reason says which, and that no data was changed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shm_not_applied: Option<String>,
}

/// A managed service's own container log ingestion budget. `None` inherits
/// the platform budget (Settings → Monitoring → Container log ingestion);
/// `Some(0)` lifts that limit for this service's containers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ServiceLogIngestion {
    /// Lines per second per container (0–1,000,000). null = platform default.
    #[schema(minimum = 0, maximum = 1000000, example = 2000)]
    #[serde(default)]
    pub log_ingest_lines_per_sec: Option<i32>,
    /// KiB of log text per second per container (0–1,048,576). null =
    /// platform default.
    #[schema(minimum = 0, maximum = 1048576, example = 4096)]
    #[serde(default)]
    pub log_ingest_kib_per_sec: Option<i32>,
}

impl ServiceLogIngestion {
    pub fn of(service: &external_services::Model) -> Self {
        Self {
            log_ingest_lines_per_sec: service.log_ingest_lines_per_sec,
            log_ingest_kib_per_sec: service.log_ingest_kib_per_sec,
        }
    }
}

/// What [`ExternalServiceManager::set_log_ingestion`] changed, read under the
/// row lock that carried the write so the audit trail pairs a real before
/// with a real after.
#[derive(Debug, Clone)]
pub struct ServiceLogIngestionUpdate {
    pub service_id: i32,
    pub service_name: String,
    pub previous: ServiceLogIngestion,
    pub current: ServiceLogIngestion,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::ServiceType;
    use crate::readiness::{ReadinessPhase, ServiceReadiness};
    use crate::services::test_support::*;
    use chrono::Utc;

    #[test]
    fn readiness_is_reported_only_for_the_phase_the_status_is_in() {
        use crate::readiness::{
            with_readiness_metadata, InitializationFailure, InitializationFailureKind,
            ReadinessPolicy,
        };
        let policy = ReadinessPolicy {
            deadline: std::time::Duration::from_secs(180),
            poll_interval: std::time::Duration::from_secs(3),
            max_restarts: 3,
        };
        let starting = ServiceReadiness::starting(Utc::now(), &policy);
        let attempt = crate::readiness::ReadinessAttempt::new();
        let starting_meta = with_readiness_metadata(None, Some((&starting, &attempt)));
        let mut failed = starting.clone();
        failed.phase = ReadinessPhase::Failed;
        failed.failure = Some(InitializationFailure {
            kind: InitializationFailureKind::Timeout,
            reason: "Initialization did not finish within 180s".to_string(),
            log_excerpt: vec![],
            next_actions: vec![],
        });
        let failed_meta = with_readiness_metadata(None, Some((&failed, &attempt)));

        assert_eq!(
            reported_readiness("starting", starting_meta.as_ref()),
            Some(starting.clone())
        );
        assert_eq!(
            reported_readiness("failed", failed_meta.as_ref()),
            Some(failed)
        );
        // A running service, or a snapshot from an earlier phase, reports nothing.
        assert_eq!(reported_readiness("running", starting_meta.as_ref()), None);
        assert_eq!(reported_readiness("stopped", failed_meta.as_ref()), None);
        assert_eq!(reported_readiness("failed", starting_meta.as_ref()), None);
        assert_eq!(reported_readiness("starting", None), None);
    }

    #[test]
    fn a_custom_database_name_in_the_sandbox_namespace_is_refused() {
        let config = |name: &str| DatabaseProvisioningConfig {
            mode: DatabaseProvisioningMode::Custom,
            custom_database_name: Some(name.to_string()),
        };
        let error = config("_sandbox_shop")
            .validate(71, 10, "postgres")
            .expect_err("the sandbox namespace is reserved");
        match error {
            ExternalServiceError::InvalidDatabaseProvisioning {
                service_id: 71,
                project_id: 10,
                reason,
            } => assert!(reason.contains("reserved for sandbox"), "{reason}"),
            other => panic!("expected InvalidDatabaseProvisioning, got {other:?}"),
        }
        // Names merely mentioning a sandbox are still allowed.
        for name in ["shop_sandbox", "sandbox_shop", "_shop"] {
            config(name)
                .validate(71, 10, "postgres")
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
    }

    #[test]
    fn database_provisioning_modes_resolve_expected_runtime_scopes() {
        let per_environment = DatabaseProvisioningConfig::default()
            .runtime_scope("storefront", "preview", 7, 11)
            .expect("default scope");
        assert_eq!(per_environment, ("storefront".into(), "preview".into()));

        let per_project = DatabaseProvisioningConfig {
            mode: DatabaseProvisioningMode::Project,
            custom_database_name: None,
        }
        .runtime_scope("storefront", "preview", 7, 11)
        .expect("project scope");
        assert_eq!(per_project, ("storefront".into(), String::new()));

        let custom = DatabaseProvisioningConfig {
            mode: DatabaseProvisioningMode::Custom,
            custom_database_name: Some("shared_catalog".to_string()),
        }
        .runtime_scope("storefront", "preview", 7, 11)
        .expect("custom scope");
        assert_eq!(custom, ("shared_catalog".into(), String::new()));
    }

    #[test]
    fn custom_database_provisioning_requires_a_safe_exact_name() {
        let valid = DatabaseProvisioningConfig {
            mode: DatabaseProvisioningMode::Custom,
            custom_database_name: Some("shared_catalog_2".to_string()),
        };
        assert!(valid.validate(7, 11, "postgres").is_ok());

        for name in ["", "SharedCatalog", "2catalog", "shared-catalog"] {
            let invalid = DatabaseProvisioningConfig {
                mode: DatabaseProvisioningMode::Custom,
                custom_database_name: Some(name.to_string()),
            };
            assert!(matches!(
                invalid.validate(7, 11, "postgres"),
                Err(ExternalServiceError::InvalidDatabaseProvisioning { .. })
            ));
        }
    }

    #[test]
    fn non_database_services_reject_non_default_database_provisioning() {
        let custom = DatabaseProvisioningConfig {
            mode: DatabaseProvisioningMode::Custom,
            custom_database_name: Some("shared_cache".to_string()),
        };
        assert!(matches!(
            custom.validate(7, 11, "redis"),
            Err(ExternalServiceError::InvalidDatabaseProvisioning { .. })
        ));
    }

    // ── Cluster write availability ──────────────────────────────────────

    /// The window from the issue: SQL is accepted and every member runs, but
    /// the only standby is still taking its base backup.
    #[test]
    fn a_new_cluster_is_not_yet_protected_while_its_standby_is_cloning() {
        for standby_state in ["wait_standby", "catchingup"] {
            let mut standby = cluster_member_health("app-ha-2", standby_state);
            standby.goal_state = "secondary".to_string();
            standby.health = -1;
            let report = health_report(vec![
                cluster_member_health("app-ha-1", "wait_primary"),
                standby,
            ]);
            let protection = report.protection();
            assert_eq!(protection.state, ClusterProtectionState::NotProtected);
            assert!(
                protection.detail.starts_with("Not yet protected")
                    && protection.detail.contains("app-ha-2")
                    && protection.detail.contains(standby_state),
                "{}",
                protection.detail
            );
        }
    }

    /// F-ha-20: the primary's disk filled, its PostgreSQL stuck in crash
    /// recovery and refused connections, while its keeper kept reporting
    /// `primary`. The monitor's check of it failed, so no write was taken,
    /// yet the in-sync standby made the panel say "Protected" for the
    /// whole outage, and pg_auto_failover did not fail over.
    #[test]
    fn a_primary_failing_its_health_check_is_not_protected_by_its_standby() {
        let mut primary = cluster_member_health("app-ha-1", "primary");
        primary.health = 0;
        primary.seconds_since_report = 4;
        let report = health_report(vec![
            primary,
            cluster_member_health("app-ha-2", "secondary"),
        ]);
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        let detail = &protection.detail;
        assert!(
            detail.starts_with(
                "Not accepting writes: primary app-ha-1 fails the monitor's health check"
            ),
            "{detail}"
        );
        assert!(detail.contains("failover has not happened"), "{detail}");
        assert!(detail.contains("Standby app-ha-2 is in sync and can take over: Temps asks the monitor to fail over"), "{detail}");
        assert!(!detail.contains("Protected"), "{detail}");
    }

    /// F-ha-22: a primary the monitor calls healthy (its checks log in as
    /// pg_auto_failover's roles, which a switchover's fence lets through)
    /// but that refuses the app's logins, or makes every session read-only,
    /// takes no writes: never "Protected", whatever standby stands ready.
    #[test]
    fn a_primary_that_refuses_the_apps_writes_is_not_accepting_writes() {
        let base = || {
            health_report(vec![
                cluster_member_health("app-ha-1", "primary"),
                cluster_member_health("app-ha-2", "secondary"),
            ])
        };
        for (access, says) in [
            (
                PrimaryAppAccess::Rejected,
                "primary app-ha-1 refuses the app's connections in its pg_hba.conf",
            ),
            (PrimaryAppAccess::ReadOnly, "every new session is read-only"),
        ] {
            let mut report = base();
            report.primary_app_access = Some(access);
            let protection = report.protection();
            assert_eq!(
                protection.state,
                ClusterProtectionState::NotProtected,
                "{access:?}"
            );
            assert!(
                protection.detail.starts_with(NOT_ACCEPTING_WRITES),
                "{}",
                protection.detail
            );
            assert!(protection.detail.contains(says), "{}", protection.detail);
            assert!(
                protection.detail.contains("# temps-fence"),
                "{}",
                protection.detail
            );
        }

        // F-ha-23: since when, and why, when Temps knows.
        let mut report = base();
        report.primary_app_access = Some(PrimaryAppAccess::Rejected);
        report.primary_refusal = Some(PrimaryRefusal {
            since: report.checked_at - chrono::Duration::seconds(807),
            cause: Some("Temps fenced it as the old primary of a switchover".to_string()),
        });
        let detail = report.protection().detail;
        assert!(detail.contains(" for 13m 27s (since "), "{detail}");
        assert!(
            detail.contains("Temps fenced it as the old primary of a switchover."),
            "{detail}"
        );

        // Writable, or not checked: the monitor's verdict stands.
        for access in [Some(PrimaryAppAccess::Writable), None] {
            let mut report = base();
            report.primary_app_access = access;
            assert_eq!(
                report.protection().state,
                ClusterProtectionState::Protected,
                "{access:?}"
            );
        }
    }

    #[test]
    fn durations_read_as_an_operator_says_them() {
        assert_eq!(describe_duration(-3), "0s");
        assert_eq!(describe_duration(45), "45s");
        assert_eq!(describe_duration(807), "13m 27s");
        assert_eq!(describe_duration(7500), "2h 05m");
    }

    /// A primary whose keeper went silent too takes no writes: until the
    /// monitor gives up on it, failover has not happened either.
    #[test]
    fn a_silent_failing_primary_is_not_accepting_writes() {
        let mut primary = cluster_member_health("app-ha-1", "primary");
        primary.health = 0;
        primary.seconds_since_report = 45;
        let report = health_report(vec![
            primary,
            cluster_member_health("app-ha-2", "secondary"),
        ]);
        let detail = report.protection().detail;
        assert!(
            detail.starts_with("Not accepting writes: primary app-ha-1 has not reported"),
            "{detail}"
        );
        assert!(detail.contains("failover has not happened"), "{detail}");
    }

    /// Only an actively failing check stops a primary: a fresh one the
    /// monitor has not checked yet (`-1`) is not an outage, and a stale,
    /// failing former primary next to a healthy promoted one is superseded.
    #[test]
    fn a_primary_is_unwritable_only_without_any_serving_writer() {
        let mut unchecked = cluster_member_health("app-ha-1", "primary");
        unchecked.health = -1;
        let report = health_report(vec![
            unchecked,
            cluster_member_health("app-ha-2", "secondary"),
        ]);
        assert_eq!(report.protection().state, ClusterProtectionState::Protected);

        let mut former = cluster_member_health("app-ha-1", "primary");
        former.health = 0;
        former.seconds_since_report = 40;
        let mut standby = cluster_member_health("app-ha-3", "secondary");
        standby.health = 1;
        let report = health_report(vec![
            former,
            cluster_member_health("app-ha-2", "primary"),
            standby,
        ]);
        let protection = report.protection();
        assert!(
            !protection.detail.starts_with("Not accepting writes"),
            "{}",
            protection.detail
        );
    }

    /// A lost primary that takes no writes leads with that, then names the
    /// lost member: the title the console shows is the outage.
    #[test]
    fn a_lost_unwritable_primary_leads_with_the_outage() {
        let mut primary = cluster_member_health("app-ha-1", "primary");
        primary.health = 0;
        primary.seconds_since_report = 300;
        let mut report = health_report(vec![
            primary,
            cluster_member_health("app-ha-2", "secondary"),
        ]);
        report.configured_standbys = 1;
        let detail = report.protection().detail;
        assert!(detail.starts_with("Not accepting writes"), "{detail}");
        assert!(
            detail.contains("Degraded: 1 of 2 data members lost (app-ha-1)"),
            "{detail}"
        );
    }

    #[test]
    fn a_healthy_promotable_secondary_protects_the_cluster() {
        let report = health_report(vec![
            cluster_member_health("app-ha-1", "primary"),
            cluster_member_health("app-ha-2", "secondary"),
        ]);
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::Protected);
        assert!(
            protection.detail.contains("app-ha-2"),
            "{}",
            protection.detail
        );
    }

    #[test]
    fn a_secondary_that_cannot_take_over_does_not_protect_the_cluster() {
        let mut never_promoted = cluster_member_health("app-ha-2", "secondary");
        never_promoted.candidate_priority = 0;
        let mut unhealthy = cluster_member_health("app-ha-3", "secondary");
        unhealthy.health = 0;
        let mut leaving = cluster_member_health("app-ha-4", "secondary");
        leaving.goal_state = "draining".to_string();
        let report = health_report(vec![
            cluster_member_health("app-ha-1", "primary"),
            never_promoted,
            unhealthy,
            leaving,
        ]);
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        for name in ["app-ha-2", "app-ha-3", "app-ha-4"] {
            assert!(protection.detail.contains(name), "{}", protection.detail);
        }
    }

    /// Before the standby registers with the monitor, only the primary is
    /// listed; the member being created must not read as "no standby".
    #[test]
    fn a_standby_still_being_created_is_not_yet_protected_not_missing() {
        let mut report = health_report(vec![cluster_member_health("app-ha-1", "single")]);
        report.configured_standbys = 1;
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        assert!(
            protection
                .detail
                .starts_with("Not yet protected: 1 standby member(s)"),
            "{}",
            protection.detail
        );
    }

    /// A standby that stopped (or exited) and dropped out of the monitor's
    /// list is down, not "still being set up".
    #[test]
    fn a_stopped_standby_is_reported_down_not_being_set_up() {
        let mut report = health_report(vec![cluster_member_health("app-ha-1", "single")]);
        report.configured_standbys = 1;
        report.down_members = vec![stopped("app-ha-2")];
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        assert!(
            protection
                .detail
                .contains("Member(s) app-ha-2 are not running: start")
                && !protection.detail.contains("being set up"),
            "{}",
            protection.detail
        );
    }

    /// F-ha-18: a two-member cluster after its old primary (app-ha-1) was
    /// dropped from the monitor while lost and its node came back. The
    /// monitor lists only the promoted member. Kept lost, app-ha-1 is named
    /// with its remedy; nothing claims a standby is still being set up.
    #[test]
    fn a_member_dropped_while_lost_is_not_a_standby_being_set_up() {
        let mut report = health_report(vec![cluster_member_health("app-ha-2", "wait_primary")]);
        report.configured_standbys = 1;
        report.down_members = vec![lost("app-ha-1")];
        let detail = report.protection().detail;
        assert!(
            detail.starts_with("Degraded: 1 of 2 data members lost (app-ha-1)")
                && detail.contains("no standby is registered with the monitor")
                && !detail.contains("being set up"),
            "{detail}"
        );
    }

    /// F-ha-18, a cluster an earlier release left behind: the dropped member
    /// was put back to `running`, so the row looks healthy while the monitor
    /// does not list it. Past its join window it is reported as not
    /// registered, with what to do, never as being set up.
    #[test]
    fn a_running_member_the_monitor_does_not_list_is_named_not_being_set_up() {
        let mut report = health_report(vec![cluster_member_health("app-ha-2", "wait_primary")]);
        report.configured_standbys = 1;
        report.down_members = vec![DownDataMember {
            unregistered: true,
            ..stopped("app-ha-1")
        }];
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        assert!(
            protection.detail.starts_with(
                "Degraded: data member(s) app-ha-1 is running but not registered with the \
                 pg_auto_failover monitor"
            ) && protection.detail.contains("remove it and add a replica")
                && protection
                    .detail
                    .contains("no standby is registered with the monitor")
                && !protection.detail.contains("being set up")
                && !protection.detail.contains("are not running: start"),
            "{}",
            protection.detail
        );

        // One member still joining beside it is still counted as joining.
        report.configured_standbys = 2;
        let detail = report.protection().detail;
        assert!(
            detail.contains("app-ha-1 is running but not registered")
                && detail.contains("Not yet protected: 1 standby member(s) are still being set up"),
            "{detail}"
        );
    }

    /// CodeRabbit on #2322: a stale monitor registration with no member
    /// behind it is named as lost, but the new standby still joining is
    /// still reported as joining.
    #[test]
    fn a_registration_with_no_member_does_not_hide_a_standby_still_joining() {
        let mut stale = cluster_member_health("app-ha-old", "primary");
        stale.health = 0;
        stale.seconds_since_report = 600;
        let mut report = health_report(vec![
            stale,
            cluster_member_health("app-ha-2", "wait_primary"),
        ]);
        report.configured_standbys = 1;
        let detail = report.protection().detail;
        assert!(
            detail.contains("lost (app-ha-old)")
                && detail.contains("Not yet protected: 1 standby member(s) are still being set up"),
            "{detail}"
        );
    }

    /// The ordinal a test member name such as `app-ha-2` ends with.
    fn ordinal_of(name: &str) -> i32 {
        name.rsplit('-')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    }

    fn stopped(name: &str) -> DownDataMember {
        DownDataMember {
            container_name: name.to_string(),
            provisioning_failed: false,
            lost: false,
            unregistered: false,
            ordinal: ordinal_of(name),
        }
    }

    fn lost(name: &str) -> DownDataMember {
        DownDataMember {
            container_name: name.to_string(),
            provisioning_failed: false,
            lost: true,
            unregistered: false,
            ordinal: ordinal_of(name),
        }
    }

    /// A member lost with its node that the monitor also lists, silent,
    /// under its legacy `node-N` name is one lost member, not two.
    #[test]
    fn a_lost_member_listed_under_its_legacy_name_counts_once() {
        let mut silent = cluster_member_health("node-1", "primary");
        silent.health = 0;
        silent.seconds_since_report = 300;
        let mut report = health_report(vec![
            silent,
            cluster_member_health("app-ha-2", "wait_primary"),
        ]);
        report.configured_standbys = 1;
        report.down_members = vec![lost("app-ha-1")];
        assert_eq!(report.lost_member_names(), vec!["app-ha-1"]);
        let detail = report.protection().detail;
        assert!(
            detail.starts_with("Degraded: 1 of 2 data members lost (app-ha-1)"),
            "{detail}"
        );
    }

    /// A standby lost while it was still copying is not told it is still
    /// copying: it is told to be removed and replaced.
    #[test]
    fn a_lost_standby_is_not_reported_as_still_copying() {
        let mut silent = cluster_member_health("app-ha-2", "catchingup");
        silent.health = 0;
        silent.seconds_since_report = 300;
        let mut report = health_report(vec![
            cluster_member_health("app-ha-1", "wait_primary"),
            silent,
        ]);
        report.configured_standbys = 1;
        let detail = report.protection().detail;
        assert!(
            detail.starts_with("Degraded: 1 of 2 data members lost (app-ha-2)"),
            "{detail}"
        );
        assert!(!detail.contains("still copying"), "{detail}");

        // A standby that is copying and not lost keeps the advice.
        report.members[1].health = 1;
        report.members[1].seconds_since_report = 1;
        assert!(report.protection().detail.contains("still copying"));
    }

    /// A stopped member the monitor has not heard from in a minute is lost,
    /// even on a node Temps still has: it is told to be removed and
    /// replaced, not to be started as well.
    #[test]
    fn a_stopped_member_silent_to_the_monitor_is_not_told_to_start() {
        let mut silent = cluster_member_health("app-ha-3", "secondary");
        silent.health = 0;
        silent.seconds_since_report = 300;
        let mut report = health_report(vec![
            cluster_member_health("app-ha-1", "wait_primary"),
            silent,
        ]);
        report.configured_standbys = 2;
        report.down_members = vec![stopped("app-ha-2"), stopped("app-ha-3")];
        let detail = report.protection().detail;
        assert!(
            detail.starts_with("Degraded: 1 of 3 data members lost (app-ha-3)"),
            "{detail}"
        );
        assert!(
            detail.contains("Member(s) app-ha-2 are not running: start"),
            "a stopped member that is not lost keeps its advice: {detail}"
        );
        assert!(
            !detail.contains("app-ha-2, app-ha-3") && !detail.contains("Member(s) app-ha-3"),
            "{detail}"
        );
    }

    /// F-ha-12: with a member lost, the verdict says so first, even while a
    /// standby still protects the primary.
    #[test]
    fn a_lost_member_degrades_even_a_protected_cluster() {
        let mut report = health_report(vec![
            cluster_member_health("app-ha-2", "primary"),
            cluster_member_health("app-ha-3", "secondary"),
        ]);
        report.configured_standbys = 2;
        report.down_members = vec![lost("app-ha-1")];
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::Protected);
        assert!(
            protection.detail.starts_with(
                "Degraded: 1 of 3 data members lost (app-ha-1): remove it and add a replica"
            ) && protection.detail.contains("Protected: standby app-ha-3"),
            "{}",
            protection.detail
        );
    }

    /// The reported two-member case: the primary's member is lost and the
    /// survivor has no standby. It is told the member is lost, not to start
    /// stopped members.
    #[test]
    fn a_lost_member_of_two_is_not_told_to_start() {
        let mut report = health_report(vec![cluster_member_health("app-ha-2", "wait_primary")]);
        report.configured_standbys = 1;
        report.down_members = vec![lost("app-ha-1")];
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        assert!(
            protection
                .detail
                .starts_with("Degraded: 1 of 2 data members lost (app-ha-1)")
                && !protection
                    .detail
                    .contains("start the service's stopped members"),
            "{}",
            protection.detail
        );
    }

    /// A member the monitor has not heard from in a minute counts as lost
    /// too, without Temps having given its node up; a restart does not.
    #[test]
    fn a_member_silent_to_the_monitor_is_lost_after_a_minute() {
        let mut silent = cluster_member_health("app-ha-1", "primary");
        silent.health = 0;
        silent.seconds_since_report = 300;
        let mut report = health_report(vec![
            silent.clone(),
            cluster_member_health("app-ha-2", "wait_primary"),
        ]);
        report.configured_standbys = 1;
        assert_eq!(report.lost_member_names(), vec!["app-ha-1"]);

        report.members[0].seconds_since_report = 5;
        assert!(report.lost_member_names().is_empty());
    }

    /// A standby whose provisioning failed is not resumed by a Start: the
    /// verdict says how to bring it back instead, beside a stopped one.
    #[test]
    fn a_standby_that_failed_provisioning_is_not_told_to_start() {
        let mut report = health_report(vec![cluster_member_health("app-ha-1", "single")]);
        report.configured_standbys = 2;
        report.down_members = vec![
            stopped("app-ha-2"),
            DownDataMember {
                container_name: "app-ha-3".to_string(),
                provisioning_failed: true,
                lost: false,
                unregistered: false,
                ordinal: 3,
            },
        ];
        let detail = report.protection().detail;
        assert!(
            detail.contains("Member(s) app-ha-2 are not running: start")
                && detail.contains(
                    "Member(s) app-ha-3 did not finish provisioning: add a replica first, then \
                     remove them"
                )
                && !detail.contains("app-ha-2, app-ha-3"),
            "{detail}"
        );
    }

    /// A cluster with one data member, stopped, has no standby to start:
    /// the verdict keeps telling the operator to add one.
    #[test]
    fn a_lone_stopped_primary_is_still_told_to_add_a_replica() {
        let mut report = health_report(vec![cluster_member_health("app-ha-1", "single")]);
        report.configured_standbys = 0;
        report.down_members = vec![stopped("app-ha-1")];
        let detail = report.protection().detail;
        assert!(detail.ends_with("Add a replica member"), "{detail}");
    }

    /// A stopped standby the monitor still lists, whether as an unhealthy
    /// secondary or still catching up (stopped during its initial copy), is
    /// named as not running, never as something to wait for.
    #[test]
    fn a_stopped_standby_the_monitor_still_lists_is_named_not_awaited() {
        for state in ["secondary", "catchingup", "wait_standby"] {
            let mut standby = cluster_member_health("app-ha-2", state);
            standby.health = 0;
            let mut report =
                health_report(vec![cluster_member_health("app-ha-1", "primary"), standby]);
            report.configured_standbys = 1;
            report.down_members = vec![stopped("app-ha-2")];
            let protection = report.protection();
            assert_eq!(protection.state, ClusterProtectionState::NotProtected);
            assert!(
                protection
                    .detail
                    .contains("Member(s) app-ha-2 are not running: start")
                    && !protection.detail.contains("catching up"),
                "{state}: {}",
                protection.detail
            );
        }
    }

    /// Seen live: the first member registers as `init` with goal `single`
    /// while it becomes the primary. It must not be described as a standby.
    #[test]
    fn the_member_becoming_primary_is_not_reported_as_a_cloning_standby() {
        let mut starting = cluster_member_health("app-ha-1", "init");
        starting.goal_state = "single".to_string();
        let mut report = health_report(vec![starting]);
        report.configured_standbys = 1;
        let protection = report.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        assert!(
            protection
                .detail
                .starts_with("Not yet protected: 1 standby member(s)")
                && !protection.detail.contains("app-ha-1"),
            "{}",
            protection.detail
        );
    }

    #[test]
    fn a_cluster_without_a_standby_or_monitor_says_so() {
        let alone = health_report(vec![cluster_member_health("app-ha-1", "single")]);
        let protection = alone.protection();
        assert_eq!(protection.state, ClusterProtectionState::NotProtected);
        assert!(
            protection.detail.contains("no standby"),
            "{}",
            protection.detail
        );

        let mut unreadable = health_report(vec![]);
        unreadable.monitor_error = Some("connection refused".to_string());
        let protection = unreadable.protection();
        assert_eq!(protection.state, ClusterProtectionState::Unknown);
        assert!(protection.detail.contains("connection refused"));
    }

    #[test]
    fn test_external_service_info_structure() {
        // Test that ExternalServiceInfo struct is properly created for import
        let service_info = ExternalServiceInfo {
            id: 1,
            name: "imported-postgres".to_string(),
            service_type: ServiceType::Postgres,
            version: Some("15-alpine".to_string()),
            status: "running".to_string(),
            connection_info: Some("postgresql://localhost:5432/postgres".to_string()),
            created_at: "2025-01-12T10:30:00Z".to_string(),
            updated_at: "2025-01-12T10:30:00Z".to_string(),
            node_id: None,
            topology: "standalone".to_string(),
            members: Vec::new(),
            error_message: None,
            metrics_enabled: false,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            readiness: None,
        };

        assert_eq!(service_info.id, 1);
        assert_eq!(service_info.name, "imported-postgres");
        assert_eq!(service_info.service_type, ServiceType::Postgres);
        assert_eq!(service_info.status, "running");
        assert!(service_info.connection_info.is_some());
    }

    /// CodeRabbit on #2323: an unregistered member's notice comes after
    /// the outage, so the detail still opens with "Not accepting writes".
    #[test]
    fn an_outage_stays_first_next_to_an_unregistered_member() {
        let mut primary = cluster_member_health("app-ha-1", "primary");
        primary.health = 0;
        primary.seconds_since_report = 4;
        let mut report = health_report(vec![
            primary,
            cluster_member_health("app-ha-2", "secondary"),
        ]);
        report.down_members.push(DownDataMember {
            container_name: "app-ha-3".to_string(),
            provisioning_failed: false,
            lost: false,
            unregistered: true,
            ordinal: 3,
        });
        let detail = report.protection().detail;
        assert!(detail.starts_with(NOT_ACCEPTING_WRITES), "{detail}");
        assert!(detail.contains("app-ha-3"), "{detail}");
    }

    /// CodeRabbit on #2323: a member the monitor no longer hears is not
    /// failing over, whatever state it last reported (the probe's rule):
    /// the outage is not described as clearing on its own.
    #[test]
    fn a_silent_transitional_member_is_not_a_failover_in_progress() {
        let mut demoted = cluster_member_health("app-ha-1", "demoted");
        demoted.health = 0;
        demoted.seconds_since_report = 300;
        let report = health_report(vec![
            demoted,
            cluster_member_health("app-ha-2", "secondary"),
        ]);
        let detail = report.protection().detail;
        assert!(detail.starts_with(NOT_ACCEPTING_WRITES), "{detail}");
        assert!(!detail.contains("failover is in progress"), "{detail}");
    }
}

/// Why an update of a service failed, and whether its new configuration was
/// stored first. The update saves the configuration before it applies it to
/// the container, so a failure after the save (the container could not be
/// recreated, an image could not be pulled) still changed what is stored:
/// that write is audited, even though the request fails.
#[derive(Debug)]
pub struct ServiceUpdateFailure {
    pub error: ExternalServiceError,
    /// The new configuration was saved before `error`.
    pub committed: bool,
}

impl ServiceUpdateFailure {
    /// A failure after the new configuration was saved.
    pub fn after_commit(error: ExternalServiceError) -> Self {
        Self {
            error,
            committed: true,
        }
    }

    /// What the audit record of a committed update that failed may say:
    /// which change did not apply and how, for an edited port or environment
    /// overrides ([`ExternalServiceError::saved_but_not_applied_summary`]),
    /// and otherwise only that applying it failed. Never the error's text,
    /// which can quote a container's output. `None` when nothing was saved.
    pub fn committed_outcome(&self) -> Option<String> {
        if !self.committed {
            return None;
        }
        Some(
            self.error
                .saved_but_not_applied_summary()
                .unwrap_or_else(|| COMMITTED_BUT_NOT_APPLIED.to_string()),
        )
    }
}

/// The audit outcome of an update that was saved and then failed for a
/// reason other than an unapplied port or override change.
pub const COMMITTED_BUT_NOT_APPLIED: &str =
    "saved, but applying it to the service failed (the server log has the error)";

/// Any error before the configuration is saved changed nothing.
impl From<ExternalServiceError> for ServiceUpdateFailure {
    fn from(error: ExternalServiceError) -> Self {
        Self {
            error,
            committed: false,
        }
    }
}

impl std::fmt::Display for ServiceUpdateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// What a deployment of one environment would receive from a linked
/// service, as a side-effect-free preview shows it: the variables it can
/// show, and those a deployment is only given at its first provisioning
/// (#2555 review).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceEnvPreview {
    pub variables: HashMap<String, String>,
    pub pending: Vec<temps_core::PendingIntegrationEnvVar>,
}

/// What an agent that predates [`ServiceEnvPreview::pending`] puts in a
/// variable it cannot show yet, in place of leaving it out.
const LEGACY_PENDING_PLACEHOLDER: &str = "assigned at first deploy";

impl ServiceEnvPreview {
    /// A preview where every variable is known.
    pub fn complete(variables: HashMap<String, String>) -> Self {
        Self {
            variables,
            pending: Vec::new(),
        }
    }

    /// An engine's preview: each of `assigned_at_deploy` it left out is
    /// pending, and one it gave the old placeholder text is left out too.
    pub fn from_preview(
        mut variables: HashMap<String, String>,
        assigned_at_deploy: &[&str],
    ) -> Self {
        let mut pending = Vec::new();
        for name in assigned_at_deploy {
            if variables
                .get(*name)
                .is_some_and(|value| value.contains(LEGACY_PENDING_PLACEHOLDER))
            {
                variables.remove(*name);
            }
            if !variables.contains_key(*name) {
                pending.push(temps_core::PendingIntegrationEnvVar {
                    key: (*name).to_string(),
                    reason: crate::externalsvc::ASSIGNED_AT_FIRST_DEPLOY.to_string(),
                });
            }
        }
        Self { variables, pending }
    }
}

#[cfg(test)]
mod service_env_preview_tests {
    use super::*;

    /// Review of #2555: the preview of a Redis link before its first deploy
    /// returned prose as `REDIS_URL` and `REDIS_DATABASE`. Those variables
    /// are pending, with why, and never carry a value; one already assigned
    /// is a value; an older agent's placeholder text is treated as pending.
    #[test]
    fn variables_a_first_deploy_assigns_are_pending_never_prose() {
        let assigned = ["REDIS_DATABASE", "REDIS_URL"];
        let before = ServiceEnvPreview::from_preview(
            HashMap::from([("REDIS_HOST".to_string(), "redis-cache".to_string())]),
            &assigned,
        );
        assert_eq!(before.variables.len(), 1);
        assert_eq!(
            before
                .pending
                .iter()
                .map(|pending| pending.key.as_str())
                .collect::<Vec<_>>(),
            assigned
        );
        assert!(before
            .pending
            .iter()
            .all(|pending| pending.reason == crate::externalsvc::ASSIGNED_AT_FIRST_DEPLOY));

        let legacy = ServiceEnvPreview::from_preview(
            HashMap::from([
                (
                    "REDIS_DATABASE".to_string(),
                    "assigned at first deploy".to_string(),
                ),
                (
                    "REDIS_URL".to_string(),
                    "redis://redis-cache:6379/assigned at first deploy".to_string(),
                ),
            ]),
            &assigned,
        );
        assert!(legacy.variables.is_empty(), "{:?}", legacy.variables);
        assert_eq!(legacy.pending.len(), 2);

        let deployed = ServiceEnvPreview::from_preview(
            HashMap::from([
                ("REDIS_DATABASE".to_string(), "4".to_string()),
                (
                    "REDIS_URL".to_string(),
                    "redis://redis-cache:6379/4".to_string(),
                ),
            ]),
            &assigned,
        );
        assert!(deployed.pending.is_empty());
        assert_eq!(deployed.variables["REDIS_DATABASE"], "4");
    }

    /// Review of #2555: the audit record of an update rolled back with its
    /// image names the image the service is stored with again, and never
    /// what failed, which can quote the replacement's output.
    #[test]
    fn a_rolled_back_image_is_audited_without_the_failure() {
        let failure = ServiceUpdateFailure::after_commit(ExternalServiceError::Engine {
            service_id: Some(17),
            source: Box::new(crate::externalsvc::EngineError::PortChangeRolledBack {
                service: "orders".to_string(),
                container: "postgres-orders".to_string(),
                restored: std::collections::BTreeMap::from([(
                    "port".to_string(),
                    "5432".to_string(),
                )]),
                restored_image: Some("postgres:18-alpine".into()),
                reason: "the replacement printed 'synthetic-token-4832'".to_string(),
            }),
        });

        let outcome = failure
            .committed_outcome()
            .expect("a saved update has an outcome");

        assert!(
            outcome.contains("docker_image postgres:18-alpine"),
            "{outcome}"
        );
        assert!(outcome.contains("port 5432"), "{outcome}");
        assert!(!outcome.contains("synthetic-token"), "{outcome}");
        assert!(!outcome.contains("printed"), "{outcome}");
    }
}
