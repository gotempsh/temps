// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Error types of the external-service manager.

use crate::externalsvc::EngineError;
use temps_core::problemdetails::Problem;
use temps_core::DockerUnavailable;
use thiserror::Error;

/// What has a Docker container name that a service would take. For the server's
/// log: whoever asked for the name may not be allowed to see that service, so no
/// error message names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerNameOwner {
    Service {
        id: i32,
        name: String,
    },
    /// A restore that is creating a new service, which has no row yet.
    Restore {
        restore_run_id: i32,
        service_name: String,
    },
}

impl std::fmt::Display for ContainerNameOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Service { id, name } => write!(f, "service '{name}' (id {id})"),
            Self::Restore {
                restore_run_id,
                service_name,
            } => write!(
                f,
                "service '{service_name}', which restore run {restore_run_id} is creating"
            ),
        }
    }
}

/// What to do about a container name that is taken, for a service that has no
/// container yet.
pub const CHOOSE_ANOTHER_NAME: &str = "Choose another name";
/// The same for a cluster that exists: it cannot be renamed.
pub const RECREATE_WITH_ANOTHER_NAME: &str =
    "Nothing was changed. Delete this cluster and create it again with another name";

/// The same for the own name of a container that is being imported.
pub const RENAME_THE_CONTAINER: &str = "It is the name of the container to import: rename that \
     container with `docker rename`, or import another one";

/// A short database reservation shared by every service-name writer,
/// including restore admission and final clone registration.
#[derive(Debug, thiserror::Error)]
pub enum ServiceIdentityReservationError {
    #[error("Database error while reserving service name: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Service name '{name}' is already used by service {existing_service_id}. Choose a unique name before creating or changing a service.")]
    Registered {
        name: String,
        existing_service_id: i32,
    },
    #[error("Service name '{name}' is reserved by restore run {restore_run_id}. Wait for that restore to finish or choose a unique name.")]
    Restoring { name: String, restore_run_id: i32 },
    #[error("Service '{name}' would use the Docker container name '{container}', which another service already has. {CHOOSE_ANOTHER_NAME}.")]
    ContainerNameTaken {
        name: String,
        container: String,
        owner: ContainerNameOwner,
    },
}

#[derive(Error, Debug)]
pub enum ExternalServiceError {
    /// An engine turned the request down for a reason the caller can act on,
    /// so it keeps its own status (see `From<&EngineError> for Problem`).
    /// `service_id` is `None` where the error was raised before a service row
    /// was in hand.
    #[error("{source}")]
    Engine {
        service_id: Option<i32>,
        /// Boxed: this enum's `Err` is returned from nearly every manager call.
        #[source]
        source: Box<EngineError>,
    },

    /// A plugin refuses the image named for a service, or could not be asked.
    #[error(transparent)]
    SourceRefused(#[from] temps_core::WorkloadSourceError),

    #[error("Service {id} not found")]
    ServiceNotFound { id: i32 },

    #[error("Service name '{name}' is already used by service {existing_service_id}. Choose a unique name before creating or changing a service.")]
    ServiceNameConflict {
        name: String,
        existing_service_id: i32,
    },

    #[error("Service name '{name}' is reserved by restore run {restore_run_id}. Wait for that restore to finish or choose a unique name.")]
    ServiceNameRestoreConflict { name: String, restore_run_id: i32 },

    /// The replay of a dump writes into the service, or its end is unknown.
    #[error("Restore run {restore_run_id} may still be writing into service {service_id}, so nothing was changed. Temps checks every minute whether it ended; try again then. Restarting the service also ends it.")]
    RestoreMayBeWriting {
        service_id: i32,
        restore_run_id: i32,
    },

    /// Two services with different names can still derive the same container
    /// name: `orders-1`, and member 1 of the cluster `orders`.
    #[error("Service '{name}' would use the Docker container name '{container}', which another service already has. {advice}.")]
    ServiceContainerNameConflict {
        name: String,
        container: String,
        /// Boxed, like [`Self::Engine`]'s source.
        owner: Box<ContainerNameOwner>,
        advice: &'static str,
    },

    #[error("Docker container '{container}' is being created by restore run {restore_run_id}. Wait for that restore to finish before importing an unowned container.")]
    ServiceContainerRestoreConflict {
        container: String,
        restore_run_id: i32,
    },

    #[error("Service {service_id} cannot control resources for name '{name}': it is also used by service {existing_service_id}. Resolve the duplicate service records before retrying.")]
    AmbiguousServiceName {
        service_id: i32,
        name: String,
        existing_service_id: i32,
    },

    #[error("Cannot create service '{name}': Docker resource '{resource}' already exists. Choose a unique name, or use the explicit import flow to validate and adopt an existing container.")]
    ServiceResourceConflict { name: String, resource: String },

    #[error("Docker container '{container}' is already managed by service {existing_service_id}. Choose an unowned container to import; keep the existing service and its data")]
    ServiceContainerConflict {
        container: String,
        existing_service_id: i32,
    },

    /// Also the answer for a container of something the caller may not see, so
    /// that it does not tell one from the other.
    #[error("There is no container '{container}' that you can import. Check its ID or name; if it belongs to a project you cannot open, or was created by Temps, ask an instance administrator")]
    ImportContainerNotFound { container: String },

    #[error("Service with name '{name}' not found")]
    ServiceNotFoundByName { name: String },

    #[error("Service with slug '{slug}' not found")]
    ServiceNotFoundBySlug { slug: String },

    #[error("Cluster member {member_id} not found in service {service_id}")]
    ClusterMemberNotFound { service_id: i32, member_id: i32 },

    #[error("Node {node_id} not found: cannot place a member of service {service_id} on it")]
    NodeNotFound { service_id: i32, node_id: i32 },

    #[error("Failed to initialize service {id}: {reason}")]
    InitializationFailed { id: i32, reason: String },

    /// A same-version `upgrade()` call was rejected before touching the
    /// container (unsupported downgrade, or a major-version change that
    /// must go through the dedicated upgrade orchestrator instead). Client
    /// error, not a server failure -- kept distinct from
    /// `InitializationFailed` so handlers can map it to 400 without
    /// string-matching the message.
    #[error("Upgrade rejected for service {id}: {reason}")]
    UpgradeRejected { id: i32, reason: String },

    #[error("Failed to encrypt parameter '{param_name}' for service {service_id}: {reason}")]
    EncryptionFailed {
        service_id: i32,
        param_name: String,
        reason: String,
    },

    #[error("Failed to decrypt parameter '{param_name}' for service {service_id}: {reason}")]
    DecryptionFailed {
        service_id: i32,
        param_name: String,
        reason: String,
    },

    #[error("Invalid service type '{service_type}' for service {id}")]
    InvalidServiceType { id: i32, service_type: String },

    #[error("Service {service_id} is not linked to project {project_id}")]
    ServiceNotLinkedToProject { service_id: i32, project_id: i32 },

    #[error("Service {service_id} ({service_type}) has no sandbox access engine: this type cannot give a sandbox credentials of its own yet")]
    NoSandboxAccessEngine {
        service_id: i32,
        service_type: String,
    },

    #[error(
        "Service {service_id} ({service_type}) cannot give a sandbox its own credentials: {reason}"
    )]
    SandboxAccessUnsupported {
        service_id: i32,
        service_type: String,
        reason: String,
    },

    /// A database a sandbox or a deployment asked for belongs to the other
    /// side, so it was left untouched (ADR-051). A conflict, not a failure:
    /// the operator renames or removes one side.
    #[error("Service {service_id}: {conflict}")]
    SandboxNamespaceConflict {
        service_id: i32,
        conflict: crate::sandbox_namespace::SandboxNamespaceConflict,
    },

    #[error("Service {service_id} is no longer available to claim")]
    ServiceClaimDenied { service_id: i32 },

    #[error(
        "Invalid database provisioning for service {service_id} in project {project_id}: {reason}"
    )]
    InvalidDatabaseProvisioning {
        service_id: i32,
        project_id: i32,
        reason: String,
    },

    #[error("Project {id} not found")]
    ProjectNotFound { id: i32 },

    #[error("Environment {environment_id} not found in project {project_id}")]
    EnvironmentNotFound {
        environment_id: i32,
        project_id: i32,
    },

    #[error("Database error: {reason}")]
    DatabaseError { reason: String },

    /// The lost-member sweep could not record on a member's row that it is
    /// about to force-drop that member from the cluster's pg_auto_failover
    /// monitor (`service_members.monitor_dropped_at`), so the drop is called
    /// off and retried on the next health check (F-ha-18).
    #[error(
        "Could not record that member {member_id} ('{member}') of cluster service {service_id} \
         is being dropped from its pg_auto_failover monitor, so the drop was not run: {source}"
    )]
    MonitorDropNotRecorded {
        service_id: i32,
        member_id: i32,
        member: String,
        #[source]
        source: sea_orm::DbErr,
    },

    /// `repoint_continuous_archive_source` physically repoints the
    /// container's `archive_command` before persisting the new pin -- if the
    /// persist step then fails (after retrying), the live WAL destination
    /// and the recorded pin disagree, and every later mirror/restore
    /// decision keyed on the pin (`temps-cloud`'s `backup_mirror.rs`) is
    /// wrong until this is reconciled. Kept distinct from `DatabaseError` so
    /// this specific, actionable state is never mistaken for an ordinary
    /// transient failure that left nothing inconsistent behind.
    ///
    /// `message` is computed at construction time to produce an engine-accurate
    /// description. Postgres/Timescale physically repoints WAL-G's
    /// `archive_command` before persisting, so a DB failure creates a genuine
    /// live desync. MariaDB's shipper re-reads the pin every tick, so if the
    /// DB persist fails there is no live desync — archiving has not moved.
    #[error("{message}")]
    ArchiveSourceDesynced {
        service_id: i32,
        new_s3_source_id: i32,
        attempts: u32,
        reason: String,
        /// `true` when the container-side archive was physically repointed
        /// before the DB persist failed (Postgres/Timescale: WAL-G
        /// `archive_command` already rewritten). `false` for MariaDB: the pin
        /// update is the entire repoint, so nothing changed on the container.
        physical_repoint_occurred: bool,
        /// Engine-accurate error text derived from `physical_repoint_occurred`.
        message: String,
    },

    #[error("Parameter validation failed for service {service_id}: {reason}")]
    ParameterValidationFailed { service_id: i32, reason: String },

    /// Continuous archiving (the standing WAL or binlog stream point-in-time
    /// recovery replays) cannot be set up for this service: `reason` says
    /// why and what the operator can do instead.
    #[error("Continuous archiving is not available for service {service_id} ('{name}'): {reason}")]
    ContinuousArchiveUnsupported {
        service_id: i32,
        name: String,
        reason: String,
    },

    /// The service needs a certificate, and with this server's encryption key
    /// the CA that signs it can neither be read nor made.
    #[error("External service '{name}' cannot get its TLS certificate: {reason}")]
    EncryptionKeyDoesNotFit { name: String, reason: String },

    /// A change was refused because carrying it out would leave the service
    /// running without the data it has: its container would be replaced by
    /// one on other storage, or a rename would start it on a new, empty
    /// volume (#1415). Nothing was changed.
    #[error("Refusing to change service {service_id} ('{name}'): {reason}")]
    DataSafetyRefusal {
        service_id: i32,
        name: String,
        reason: String,
    },

    /// A change of settings was refused because it needs a new container and
    /// the service runs on a worker node, whose container Temps does not
    /// replace. Nothing was stored, and the service was not stopped.
    #[error(
        "Service {service_id} ('{name}') runs on worker node {node_id}, where Temps does not \
         replace a service's container, and changing {settings} needs a new one. Nothing was \
         changed and the service was not stopped. To use other values, take a backup, create a \
         service with them on the node and restore into it"
    )]
    WorkerContainerFixed {
        service_id: i32,
        name: String,
        node_id: i32,
        /// The changed settings by name, never their values.
        settings: String,
    },

    /// The service's container has no cluster resolver, so it cannot
    /// resolve the overlay address (`*.temps.local`) its backup would use.
    /// Docker fixes a container's resolver at creation; `reason` names the
    /// service and the node, and says whether recreating the container
    /// fixes it. Nothing was run.
    #[error("Service {service_id} ('{name}') cannot reach {endpoint}: {reason}")]
    ClusterDnsUnavailable {
        service_id: i32,
        name: String,
        endpoint: String,
        reason: String,
    },

    /// An in-place restore of a PostgreSQL HA cluster that did not end with
    /// the restored data served. `step` names where it stopped; `outcome`
    /// says whether the cluster was left untouched or had already been
    /// replaced (and is then marked failed).
    #[error(
        "In-place restore of PostgreSQL HA cluster service {service_id} ('{service}') failed \
         at step '{step}': {reason}. {outcome}"
    )]
    ClusterRestoreFailed {
        service_id: i32,
        service: String,
        step: &'static str,
        reason: String,
        outcome: String,
        /// A restore helper could not be confirmed stopped: it may still
        /// write into the scratch or seed volume, so the restore run must
        /// keep holding the service until it is fenced.
        helper_not_stopped: bool,
    },

    #[error("Failed to start service {id}: {reason}")]
    StartFailed { id: i32, reason: String },

    #[error(
        "Service {id} has a major upgrade in progress (upgrade_id={upgrade_id}, phase={phase}); \
         refusing to start/reconcile the container until it completes or is cancelled"
    )]
    UpgradeInProgress {
        id: i32,
        upgrade_id: i32,
        phase: String,
    },

    #[error("Failed to stop service {id}: {reason}")]
    StopFailed { id: i32, reason: String },

    #[error(
        "Cannot {action} cluster service {service_id}: member '{container_name}' is still being \
         provisioned ({status}). Wait until it is running or failed, then retry"
    )]
    ClusterMemberProvisioning {
        service_id: i32,
        action: &'static str,
        container_name: String,
        status: String,
    },

    #[error("Cannot {action} cluster service {service_id}: the cluster is '{status}'. {remedy}")]
    ClusterNotSettled {
        service_id: i32,
        action: &'static str,
        status: String,
        remedy: &'static str,
    },

    /// A switchover Temps refused before changing anything: the monitor
    /// does not show a state in which promoting `member` keeps every
    /// acknowledged write (F-ha-21). The cluster is untouched.
    #[error(
        "Cannot switch cluster service {service_id} over to member '{member}': {reason}. \
         Nothing was changed; wait for the cluster to report it is protected and retry"
    )]
    SwitchoverRefused {
        service_id: i32,
        member: String,
        reason: String,
    },

    /// A switchover that stopped part way. `primary_read_only` says whether
    /// the primary Temps fenced is still read-only: writes are refused
    /// until the switchover completes or an operator turns it back on.
    #[error(
        "Switchover of cluster service {service_id} to member '{member}' stopped at \
         '{stage}': {reason}. {outcome}"
    )]
    SwitchoverFailed {
        service_id: i32,
        member: String,
        stage: &'static str,
        reason: String,
        /// What state the cluster was left in, written for the operator.
        outcome: String,
    },

    #[error(
        "Cannot {action} cluster service {service_id}: another Stop, Start or member restart \
         is already in progress on it. Try again once it finishes"
    )]
    ClusterBusy {
        service_id: i32,
        action: &'static str,
    },

    /// A member whose removal was admitted is still there in part: the
    /// failover monitor still lists it, or its container could not be
    /// removed. Its row is kept as `removing`, so retrying the removal
    /// finishes it.
    #[error(
        "Could not finish removing member '{container_name}' (id {member_id}) of cluster \
         service {service_id}: {reason}. The member is kept as being removed; retry the removal \
         to finish it"
    )]
    ClusterMemberRemovalIncomplete {
        service_id: i32,
        member_id: i32,
        container_name: String,
        reason: String,
    },

    /// The removal of a member whose node is reachable was not admitted
    /// because the failover monitor could not be read. The stored role is
    /// `replica` for every data member, so only the monitor tells whether
    /// this one is the primary. Nothing was changed.
    #[error(
        "Cannot remove member '{container_name}' (id {member_id}) of cluster service {service_id} \
         while its failover monitor cannot be read: only the monitor can tell whether this member \
         is the primary. Nothing was changed. Bring the monitor back, then remove the member. \
         The monitor's error: {reason}"
    )]
    ClusterMemberRemovalNeedsMonitor {
        service_id: i32,
        member_id: i32,
        container_name: String,
        reason: String,
    },

    /// The removal of a member was not admitted because the failover
    /// monitor could not be read again, under the removal's lock, to
    /// confirm the peers still protecting the cluster. Nothing was changed.
    #[error(
        "Could not confirm that cluster service {service_id} keeps its quorum without member          {member_id}: the standing of {peers} changed since the removal was requested and the          failover monitor could not be read again ({reason}). Nothing was changed; retry the          removal"
    )]
    ClusterMemberRemovalUnconfirmed {
        service_id: i32,
        member_id: i32,
        peers: String,
        reason: String,
    },

    /// A Stop or Start stalled past the claim's stale window and another
    /// action took the cluster over; this one stopped before the member it
    /// was on and left the cluster's status to the new holder.
    #[error(
        "The {action} of cluster service {service_id} was taken over by another action after it \
         stalled; it stopped acting on members and left the cluster's status to that action. \
         Members it had already acted on: {done}"
    )]
    ClusterClaimTakenOver {
        service_id: i32,
        action: &'static str,
        done: String,
    },

    /// A Stop or Start could not refresh its claim (the database write
    /// failed), so it cannot tell whether another action took the cluster
    /// over; it stopped before its next member.
    #[error(
        "The {action} of cluster service {service_id} stopped before its next member: it could \
         not confirm it still holds the cluster ({reason}). Members it had already acted on: \
         {done}"
    )]
    ClusterClaimUnconfirmed {
        service_id: i32,
        action: &'static str,
        done: String,
        reason: String,
    },

    /// A database lock this operation needs was still held by another
    /// transaction after `timeout_secs`. The wait is bounded so a stuck
    /// holder surfaces as this error naming the service and the operation,
    /// not as a request that never returns. Only the database write was
    /// refused: a caller that saves after Docker work (an upgrade, say) may
    /// already have changed the container, so this does not promise the
    /// service is untouched.
    #[error(
        "Timed out after {timeout_secs}s waiting for a database lock while {operation} \
         service {service_id}: another operation is holding it. The database change was \
         not applied; check the service's state, and retry once the other operation finishes"
    )]
    LockTimeout {
        service_id: i32,
        operation: &'static str,
        timeout_secs: u64,
    },

    /// Healthcheck settings (the instance default and every service's
    /// overrides) are saved one at a time across all Temps processes, so
    /// each is checked against the other as saved. This one waited too long
    /// for another save to finish.
    #[error(
        "Timed out after {timeout_secs}s waiting for another healthcheck settings save while \
         {operation}. Nothing was saved; retry once the other save finishes"
    )]
    HealthcheckSettingsBusy {
        operation: &'static str,
        timeout_secs: u64,
    },

    #[error(transparent)]
    SettingsRefused(#[from] temps_core::settings_refusal::SettingsWriteRefusal),

    #[error("Failed to delete service {id}: {reason}")]
    DeletionFailed { id: i32, reason: String },

    #[error("Cannot delete service {service_id}: still linked to {project_count} project(s)")]
    ServiceHasLinkedProjects {
        service_id: i32,
        project_count: usize,
    },

    #[error("Environment variable '{var_name}' not found for service {service_id}")]
    EnvironmentVariableNotFound { service_id: i32, var_name: String },

    #[error("Parameter '{param_name}' not found for service {service_id}")]
    ParameterNotFound { service_id: i32, param_name: String },

    #[error("Parameter '{param_name}' for service {service_id} is not sensitive")]
    ParameterNotSensitive { service_id: i32, param_name: String },

    #[error("Access denied for encrypted variable '{var_name}' in service {service_id}")]
    EncryptedVariableAccessDenied { service_id: i32, var_name: String },

    #[error("Docker operation failed for service {id}: {reason}")]
    DockerError { id: i32, reason: String },

    #[error("Project {project_id} already has a linked service of type '{service_type}'")]
    DuplicateServiceType {
        project_id: i32,
        service_type: String,
    },

    #[error("Internal error: {reason}")]
    InternalError { reason: String },

    /// A worker node turned a backup or restore away because it already runs
    /// as many as it allows at once (its agent answered 429). Nothing ran on
    /// the node; the same request succeeds once one of the others finishes,
    /// so callers wait and retry instead of failing.
    #[error("Node '{node}' is busy and did not start {route}: {detail}")]
    NodeBusy {
        node: String,
        route: String,
        detail: String,
    },

    /// The host policy of the worker the service runs on refused what was
    /// asked of its agent (ADR-135). Nothing ran.
    #[error("{source}")]
    HostPolicyDenied {
        #[source]
        source: temps_host_policy::HostPolicyDenied,
    },

    /// The node's agent has no such managed-service operation: it is older
    /// than this control plane. This operation did not run (earlier steps of
    /// the same request, on other nodes, may have), and the control plane has no
    /// other way to ask: a command line of its own would bypass what the node
    /// verifies.
    #[error(
        "Node '{node}' cannot run managed-service operation '{operation}': its agent is older \
         than this control plane, and did not run it. Update the node's agent to this version and \
         try again"
    )]
    ServiceOperationUnsupported {
        node: String,
        operation: &'static str,
    },

    /// A member's node does not run a step a switchover needs, and an earlier
    /// step had already lifted an older fence from the target: unlike
    /// [`Self::HostPolicyDenied`] and [`Self::ServiceOperationUnsupported`]
    /// (one of which is the `source`), something ran.
    #[error(
        "The switchover to '{target}' did not start: {refusal}. The primary was not changed, but \
         the read-only fence '{target}' kept from an earlier switchover was lifted"
    )]
    SwitchoverRefusedAfterLift {
        target: String,
        refusal: String,
        #[source]
        source: Box<ExternalServiceError>,
    },

    /// A stored value cannot be used in the command an operation runs in the
    /// service's container. Nothing ran.
    #[error("Container '{container}' was not touched: {source}")]
    InvalidServiceOperation {
        container: String,
        #[source]
        source: temps_service_protocol::ServiceOperationRefusal,
    },

    /// The node a service (or one of its cluster members) runs on stopped
    /// sending heartbeats, so its data cannot be reached and nothing is sent
    /// to its agent. Raised instead of waiting for the agent to time out, so
    /// a deploy fails at once with the service and node named, and what to
    /// do about it.
    #[error(
        "Service '{service_name}' (id {service_id}) runs on node '{node_name}' (id {node_id}), \
         which is offline (no heartbeat), so its data cannot be reached. Bring the node back, \
         or, if it is gone for good, restore the service from a backup onto another node, \
         delete this one together with its project links (unlink=true; its container on the \
         lost node is recorded as orphaned), link the project to the restored service, then \
         deploy again"
    )]
    ServiceNodeLost {
        service_id: i32,
        service_name: String,
        node_id: i32,
        node_name: String,
    },

    /// The node's agent never answered `route`: the request timed out, or
    /// its connection dropped or could not be made. Unlike an error the
    /// agent returned, the operation may have started and may still be
    /// running there, so a caller that must know its outcome asks the node
    /// again instead of assuming it failed.
    #[error("Node '{node}' did not answer {route}: {detail}")]
    AgentUnanswered {
        node: String,
        route: String,
        detail: String,
    },

    /// The node's agent turned a managed-service operation down for something
    /// about the request itself: a parameter, the control plane's token, or a
    /// container it does not have. Asking again gets the same answer.
    #[error("Node '{node}' rejected '{operation}' ({status}): {detail}")]
    ServiceOperationRejected {
        node: String,
        operation: &'static str,
        /// The HTTP status of the agent's answer.
        status: u16,
        detail: String,
    },

    /// The local Docker daemon is structurally unavailable in this process —
    /// the process was started without a socket (e.g. a containerised
    /// control plane). Use [`Self::LocalWorkloadsDisabled`] when the daemon
    /// *could* be present but the serve profile forbids using it.
    #[error(transparent)]
    DockerUnavailable(#[from] DockerUnavailable),

    /// A request tried to provision or start a container locally on a process
    /// that was started with `--profile control-plane`. Workloads run on
    /// worker nodes instead; the HTTP surface stays mounted so the console
    /// can still list remote services and explain that provisioning is
    /// unavailable here.
    #[error(
        "Managed service '{name}' cannot run on this control plane: it was started with serve \
         profile 'control-plane', which runs no local containers. Create the service on a \
         worker node (set `node_id`) — join one with `temps join` — or run the control \
         plane with `--profile full`"
    )]
    LocalWorkloadsDisabled { name: String },

    /// A cluster spans the control plane and worker nodes, but the control
    /// plane has no address its workers can reach. Members on the control
    /// plane would advertise an address nothing on a worker can connect to,
    /// so data nodes could never register with a control-plane monitor.
    #[error(
        "Cluster '{name}' has members on both the control plane and worker nodes, but the \
         control plane has no address the workers can reach: {reason}. Start the control plane \
         with `temps serve --private-address <IP>` using its address on the network the workers \
         share, or place every member on worker nodes"
    )]
    ControlPlaneAddressRequired { name: String, reason: String },

    /// A worker member was requested for a cluster whose existing
    /// control-plane member only publishes its port on loopback.
    #[error(
        "Cannot add a worker-node member to cluster '{name}': its control-plane member \
         '{container_name}' publishes port {port} only on loopback, not on the control plane's \
         address {address}, so a member on a worker could never reach it. The cluster was \
         created with every member on the control plane (or by an earlier release); recreate it \
         with the members placed where they should run"
    )]
    ControlPlaneMemberUnreachable {
        name: String,
        container_name: String,
        port: u16,
        address: String,
    },

    /// A cluster's members cannot be given host ports: either its 10-port
    /// block is full, or no free block is left in the cluster port range.
    #[error("Cannot assign host ports for cluster service {service_id}: {reason}")]
    ClusterPortsUnavailable { service_id: i32, reason: String },

    /// More members were requested than a cluster's port block can hold.
    #[error(
        "Cluster '{name}' requests {requested} members, but a cluster has at most {max} \
         (one host port each in its {max}-port block)"
    )]
    ClusterMemberLimitExceeded {
        name: String,
        requested: usize,
        max: u16,
    },
    /// A healthcheck override (of a service, or the instance default when
    /// `service_id` is `None`) is out of bounds or does not combine.
    #[error("Invalid healthcheck for {target}: {source}", target = healthcheck_target(*service_id))]
    InvalidHealthcheck {
        service_id: Option<i32>,
        #[source]
        source: crate::healthcheck::HealthcheckValidationError,
    },
    /// The service's container has no healthcheck Temps builds (a cluster,
    /// an imported container, an engine without one), or Temps cannot
    /// recreate it from here to apply one (a worker database).
    #[error("Cannot {operation} of service {service_id} ('{name}'): {reason}")]
    HealthcheckUnsupported {
        service_id: i32,
        name: String,
        operation: &'static str,
        reason: String,
    },
    /// The new instance default would no longer combine with the overrides
    /// a service already has, so its next container would silently drop
    /// them.
    #[error(
        "The healthcheck instance default would make the overrides of service {service_id} \
         ('{name}') invalid: {source}{others}. Change or clear those overrides first.",
        others = more_services(*others)
    )]
    HealthcheckDefaultConflictsWithService {
        service_id: i32,
        name: String,
        #[source]
        source: crate::healthcheck::HealthcheckValidationError,
        /// How many other services would be affected too.
        others: usize,
    },
}

impl ExternalServiceError {
    /// Whether a managed-service operation was turned down before anything
    /// ran in the container, for a reason another attempt will not change:
    /// the worker's host policy, an agent without the operation, or a stored
    /// value it cannot use. [`service_operation_refused`] is its HTTP answer.
    pub fn refused_service_operation(&self) -> bool {
        matches!(
            self,
            Self::HostPolicyDenied { .. }
                | Self::ServiceOperationUnsupported { .. }
                | Self::InvalidServiceOperation { .. }
        )
    }
}

impl ExternalServiceError {
    /// Whether the answer to a managed-service operation says it did not run
    /// and will not if asked again: it was refused (see
    /// [`Self::refused_service_operation`]), or the agent rejected the request
    /// itself. Unlike no answer, which leaves it open whether it ran.
    pub fn answered_without_running(&self) -> bool {
        self.refused_service_operation() || matches!(self, Self::ServiceOperationRejected { .. })
    }
}

fn more_services(others: usize) -> String {
    match others {
        0 => String::new(),
        1 => " (and 1 other service)".to_string(),
        n => format!(" (and {n} other services)"),
    }
}

fn healthcheck_target(service_id: Option<i32>) -> String {
    match service_id {
        Some(id) => format!("service {id}"),
        None => "the instance default".to_string(),
    }
}

impl From<ServiceIdentityReservationError> for ExternalServiceError {
    fn from(error: ServiceIdentityReservationError) -> Self {
        match error {
            ServiceIdentityReservationError::Database(error) => error.into(),
            ServiceIdentityReservationError::Registered {
                name,
                existing_service_id,
            } => Self::ServiceNameConflict {
                name,
                existing_service_id,
            },
            ServiceIdentityReservationError::Restoring {
                name,
                restore_run_id,
            } => Self::ServiceNameRestoreConflict {
                name,
                restore_run_id,
            },
            ServiceIdentityReservationError::ContainerNameTaken {
                name,
                container,
                owner,
            } => Self::ServiceContainerNameConflict {
                name,
                container,
                owner: Box::new(owner),
                advice: CHOOSE_ANOTHER_NAME,
            },
        }
    }
}

impl From<sea_orm::DbErr> for ExternalServiceError {
    fn from(err: sea_orm::DbErr) -> Self {
        ExternalServiceError::DatabaseError {
            reason: err.to_string(),
        }
    }
}

impl From<EngineError> for ExternalServiceError {
    fn from(source: EngineError) -> Self {
        if source.is_client_error() {
            ExternalServiceError::Engine {
                service_id: None,
                source: Box::new(source),
            }
        } else {
            ExternalServiceError::InternalError {
                reason: source.to_string(),
            }
        }
    }
}

impl ExternalServiceError {
    /// Report an engine failure on service `service_id`: an error the caller
    /// can act on keeps its class, and anything else becomes the failure the
    /// operation has always reported, built by `otherwise`.
    pub fn from_engine(
        service_id: i32,
        source: EngineError,
        otherwise: impl FnOnce(String) -> Self,
    ) -> Self {
        if source.is_client_error() {
            Self::Engine {
                service_id: Some(service_id),
                source: Box::new(source),
            }
        } else {
            otherwise(source.to_string())
        }
    }
}

impl From<temps_service_protocol::ServiceTypeParseError> for ExternalServiceError {
    fn from(source: temps_service_protocol::ServiceTypeParseError) -> Self {
        EngineError::from(source).into()
    }
}

impl From<sea_orm::TransactionError<ExternalServiceError>> for ExternalServiceError {
    fn from(err: sea_orm::TransactionError<ExternalServiceError>) -> Self {
        match err {
            sea_orm::TransactionError::Connection(e) => ExternalServiceError::DatabaseError {
                reason: e.to_string(),
            },
            sea_orm::TransactionError::Transaction(e) => e,
        }
    }
}

/// The answer for a managed-service operation that was turned down before
/// anything ran in the container (ADR-135 §5): the worker's host policy denies
/// it (the same `403` a control plane denial gives), its agent is too old to
/// have it, or a stored value cannot be used in it. Shared, so every endpoint
/// that needs one of these operations answers alike.
///
/// Returns `None` for every other variant.
pub fn service_operation_refused(error: &ExternalServiceError) -> Option<Problem> {
    use temps_core::error_builder::{bad_request, conflict};
    use ExternalServiceError as E;
    if let E::HostPolicyDenied { source } = error {
        return Some(Problem::from(source.clone()));
    }
    if let E::ServiceOperationUnsupported { node, operation } = error {
        return Some(
            conflict()
                .title("Node Agent Update Required")
                .detail(error.to_string())
                .value("error_code", "NODE_AGENT_UPDATE_REQUIRED")
                .value("node", node.as_str())
                .value("operation", *operation)
                .build(),
        );
    }
    // The refusal's own answer, except that it cannot say nothing ran.
    if let E::SwitchoverRefusedAfterLift { target, source, .. } = error {
        return service_operation_refused(source).map(|problem| {
            problem
                .with_detail(error.to_string())
                .with_value("fence_lifted_from", target.as_str())
        });
    }
    if let E::InvalidServiceOperation { container, .. } = error {
        return Some(
            bad_request()
                .title("Invalid Service Parameter")
                .detail(error.to_string())
                .value("container", container.as_str())
                .build(),
        );
    }
    None
}

/// The shared, uniform mapping for the two `ExternalServiceError` variants
/// that both mean "this process cannot run containers here".
///
/// Both produce the same 409 `WORKER_NODE_REQUIRED` Problem (built in
/// `temps_core`), so the status code, error code, title, remedy sentence and
/// `setup_path` are byte-identical on every endpoint in every crate. Before
/// this existed the same condition surfaced as a 500 on one route, a 409 on
/// another and a 503 on a third, which is unreadable for a self-hosted
/// operator who has nobody to ask.
///
/// Returns `None` for every other variant, so callers keep their own, more
/// specific classification.
pub fn worker_node_required(error: &ExternalServiceError) -> Option<Problem> {
    use ExternalServiceError as E;
    match error {
        // Capability: this process has no daemon at all.
        E::DockerUnavailable(inner) => Some(Problem::from(inner)),
        // Policy: a daemon may exist, but the serve profile forbids local
        // workloads. Same remedy, so the same response.
        E::LocalWorkloadsDisabled { .. } => {
            Some(temps_core::worker_node_required_problem(error.to_string()))
        }
        E::ServiceNameConflict { .. }
        | E::ServiceNameRestoreConflict { .. }
        | E::RestoreMayBeWriting { .. }
        | E::ServiceContainerRestoreConflict { .. }
        | E::AmbiguousServiceName { .. }
        | E::ServiceResourceConflict { .. }
        | E::ServiceContainerConflict { .. }
        | E::ServiceContainerNameConflict { .. }
        | E::ServiceNotFound { .. }
        | E::ServiceNotFoundByName { .. }
        | E::ServiceNotFoundBySlug { .. }
        | E::ClusterMemberNotFound { .. }
        | E::NodeNotFound { .. }
        | E::InitializationFailed { .. }
        | E::UpgradeRejected { .. }
        | E::SourceRefused(_)
        | E::EncryptionFailed { .. }
        | E::DecryptionFailed { .. }
        | E::InvalidServiceType { .. }
        | E::ServiceNotLinkedToProject { .. }
        | E::SandboxAccessUnsupported { .. }
        | E::SandboxNamespaceConflict { .. }
        | E::NoSandboxAccessEngine { .. }
        | E::ServiceClaimDenied { .. }
        | E::InvalidDatabaseProvisioning { .. }
        | E::ProjectNotFound { .. }
        | E::EnvironmentNotFound { .. }
        | E::DatabaseError { .. }
        | E::MonitorDropNotRecorded { .. }
        | E::ArchiveSourceDesynced { .. }
        | E::ParameterValidationFailed { .. }
        | E::DataSafetyRefusal { .. }
        | E::WorkerContainerFixed { .. }
        | E::ClusterDnsUnavailable { .. }
        | E::StartFailed { .. }
        | E::ClusterRestoreFailed { .. }
        | E::UpgradeInProgress { .. }
        | E::StopFailed { .. }
        | E::DeletionFailed { .. }
        | E::ServiceHasLinkedProjects { .. }
        | E::EnvironmentVariableNotFound { .. }
        | E::ParameterNotFound { .. }
        | E::ParameterNotSensitive { .. }
        | E::EncryptedVariableAccessDenied { .. }
        | E::DockerError { .. }
        | E::DuplicateServiceType { .. }
        | E::ImportContainerNotFound { .. }
        | E::InternalError { .. }
        | E::AgentUnanswered { .. }
        | E::ServiceOperationRejected { .. }
        | E::NodeBusy { .. }
        | E::HostPolicyDenied { .. }
        | E::ServiceOperationUnsupported { .. }
        | E::InvalidServiceOperation { .. }
        | E::SwitchoverRefusedAfterLift { .. }
        | E::ServiceNodeLost { .. }
        | E::ControlPlaneAddressRequired { .. }
        | E::ControlPlaneMemberUnreachable { .. }
        | E::ClusterPortsUnavailable { .. }
        | E::ClusterMemberLimitExceeded { .. }
        | E::InvalidHealthcheck { .. }
        | E::HealthcheckUnsupported { .. }
        | E::ContinuousArchiveUnsupported { .. }
        | E::EncryptionKeyDoesNotFit { .. }
        | E::HealthcheckDefaultConflictsWithService { .. }
        | E::ClusterMemberProvisioning { .. }
        | E::ClusterNotSettled { .. }
        | E::ClusterBusy { .. }
        | E::SwitchoverRefused { .. }
        | E::SwitchoverFailed { .. }
        | E::ClusterMemberRemovalIncomplete { .. }
        | E::ClusterMemberRemovalNeedsMonitor { .. }
        | E::ClusterMemberRemovalUnconfirmed { .. }
        | E::ClusterClaimTakenOver { .. }
        | E::ClusterClaimUnconfirmed { .. }
        | E::LockTimeout { .. }
        | E::HealthcheckSettingsBusy { .. }
        | E::SettingsRefused(_)
        | E::Engine { .. } => None,
    }
}

#[cfg(test)]
mod engine_error_tests {
    use super::*;

    #[test]
    fn from_engine_keeps_an_error_the_caller_can_act_on_typed() {
        let error = ExternalServiceError::from_engine(
            7,
            EngineError::invalid_input("orders", "Missing port parameter"),
            |reason| ExternalServiceError::StartFailed { id: 7, reason },
        );
        let ExternalServiceError::Engine {
            service_id: Some(7),
            source,
        } = &error
        else {
            panic!("expected a typed engine error, got {error:?}");
        };
        assert!(
            matches!(source.as_ref(), EngineError::InvalidInput { .. }),
            "{source:?}"
        );
    }

    #[test]
    fn from_engine_reports_a_server_failure_as_the_operation_failing() {
        let error = ExternalServiceError::from_engine(
            7,
            EngineError::failed("orders", "container exited"),
            |reason| ExternalServiceError::StartFailed { id: 7, reason },
        );
        assert!(
            matches!(
                &error,
                ExternalServiceError::StartFailed { id: 7, reason }
                    if reason.contains("orders") && reason.contains("container exited")
            ),
            "{error:?}"
        );
    }

    #[test]
    fn question_mark_keeps_the_class_and_has_no_service_id() {
        let client: ExternalServiceError = EngineError::conflict("orders", "busy").into();
        let ExternalServiceError::Engine {
            service_id: None,
            source,
        } = &client
        else {
            panic!("expected a typed engine error, got {client:?}");
        };
        assert!(
            matches!(source.as_ref(), EngineError::Conflict { .. }),
            "{source:?}"
        );
        let server: ExternalServiceError = EngineError::failed("orders", "broke").into();
        assert!(
            matches!(server, ExternalServiceError::InternalError { .. }),
            "{server:?}"
        );
    }
}
