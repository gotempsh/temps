// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `ExternalServiceManager` methods, grouped by concern. Each submodule adds
//! an `impl ExternalServiceManager` block.

mod archive_key;
mod archive_target;
mod backup_support;
mod cluster_auth;
mod cluster_backup;
mod cluster_dns_readiness;
mod cluster_lifecycle;
mod cluster_members;
mod cluster_provisioning;
mod cluster_restore;
mod cluster_superuser;
mod container_visibility;
mod crud;
mod data_carry_over;
mod deleted_members;
mod env_overrides;
mod env_vars;
mod environment_postgres_login;
mod free_names;
mod health;
mod healthcheck;
mod image_source;
#[cfg(test)]
pub(crate) use healthcheck::HEALTHCHECK_REGISTRY_TEST_LOCK;
pub(crate) use healthcheck::{HEALTHCHECK_CHANNEL, HEALTHCHECK_WRITES};
#[cfg(all(test, feature = "docker-tests"))]
pub(crate) use member_ownership::member_labels;
mod import;
pub use container_visibility::ImportReach;
mod interrupted_creations;
mod lifecycle;
pub mod link_env_aliases;
mod lost_members;
mod lost_node_members;
mod managed_s3;
mod member_addresses;
mod member_container;
mod member_ownership;
mod member_watch;
mod networking;
mod node_loss;
mod pending_removals;
mod persistence;
mod postgres_admin;
mod postgres_login_preview;
mod project_links;
mod project_postgres_login;
mod readiness;
mod remote;
mod requested_members;
mod restore_network;
mod restored_databases;
mod retry_cleanup;
mod runtime_limits;
mod s3_reach;
mod server_tls;
mod service_addresses;
mod service_operation;
mod stale_member_links;
mod stats_poll;
mod unwritable_primary;
#[cfg(all(test, feature = "docker-tests"))]
pub(crate) use health::{monitor_report_from_rows, MONITOR_NODES_QUERY};
mod switchover;
mod wal_health;
mod worker_update;

pub use archive_target::{ArchiveTargetTestError, ArchiveTargetTestOutcome};
pub use cluster_dns_readiness::{ClusterDnsAction, ClusterDnsReadiness, ServiceClusterDnsStatus};
pub(crate) use cluster_lifecycle::ClusterWork;
pub use cluster_restore::{in_place_cluster_restore_refusal, RestoreRecords};
pub use environment_postgres_login::{
    EnvironmentPostgresLogin, PostgresLoginNotSettled, PostgresLoginScope,
};
pub(crate) use health::unregistered_members_note;
pub use healthcheck::{
    service_overrides, HealthcheckApplied, HealthcheckCapability, ServiceHealthcheck,
    ServiceHealthcheckUpdate,
};
pub(crate) use lost_members::monitor_lost_member;
#[cfg(all(test, feature = "docker-tests"))]
pub(crate) use lost_members::{members_to_drop, monitor_has_live_writer};
pub use lost_members::{LostClusterMember, LostMemberSweep};
pub use lost_node_members::{LostMemberRetirementStopped, RetiredClusterMember};
pub use member_addresses::{MemberAddressError, CONTROL_PLANE_MEMBER_FOLLOW_INTERVAL};
pub use member_watch::{
    abandoned_cluster_claim, member_restart_delay, member_watch_decision, AbandonedClaim,
    ClusterMemberWatchReport, DownMember, MemberContainerState, MemberRestartBackoff,
    MemberRestartOutcome, MemberWatchDecision, RestartGate, MEMBER_EXITED_STATUS,
    MEMBER_REMOVING_STATUS, MEMBER_RESTART_BASE_DELAY, MEMBER_RESTART_CLAIM_STATUS,
    MEMBER_RESTART_MAX_DELAY, MEMBER_RESTART_STABLE_AFTER,
};
pub use node_loss::{
    ClusterMemberRemoval, KeptVolume, LostNode, OrphanedServiceContainer, RestoredLostServices,
    ServiceDeletion, ServiceOnLostNode, LOST_NODE_ALARM_REASON, LOST_NODE_RECOVERY_HEARTBEAT_SECS,
    MEMBER_STATUS_UNREACHABLE, SERVICE_STATUS_UNAVAILABLE,
};
pub use pending_removals::FinishedMemberRemovals;
pub use postgres_login_preview::{DatabaseLoginPreview, LoginPreviewOutcome, PostgresLoginPreview};
pub use restore_network::{routes_to, OverlayRestoreNetwork};
pub use restored_databases::{
    InventoryError, InventoryRole, LinkedDatabase, LinkedEnvironment, PostgresInventory,
    ServiceLinkedDatabases, MAX_INVENTORY_ENTRIES,
};
pub use s3_reach::{
    BackupUploadContainer, ContainerS3Endpoint, ManagedS3SourceDefaults, ServiceContainerProbe,
};
pub(super) use server_tls::ServiceLocks;
pub use service_addresses::StandaloneAddressFollower;
pub(crate) use service_operation::WriteGuardStep;
pub use service_operation::{service_operation_command, MARIADB_PITR_TOOLS_PROBE};
pub use stats_poll::{
    cpu_utilization_percent, ContainerStatsBaseline, CpuLimit, PolledContainerStats,
    CPU_LIMIT_REFRESH,
};
pub use switchover::{FencedMemberStatus, SwitchoverPhase, SwitchoverRegistry, SwitchoverStatus};
pub use unwritable_primary::{
    decision_still_holds, unwritable_primary_verdict, FormationState, UnwritablePrimaryEpisodes,
    UnwritablePrimaryFailover, UnwritablePrimaryFailoverAudit, UnwritablePrimaryFailoverError,
    UnwritablePrimaryVerdict, UNWRITABLE_PRIMARY_FAILOVER_AFTER,
    UNWRITABLE_PRIMARY_FAILOVER_TIMEOUT, UNWRITABLE_PRIMARY_RETRY_AFTER,
};
pub(crate) use wal_health::record_wal_outcome;
pub use wal_health::{WalHealthReading, WalHealthUnchecked, WalProbeOutcome};
