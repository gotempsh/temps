// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "external_services")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    pub service_type: String,
    pub version: Option<String>,
    pub status: String,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    pub slug: Option<String>,
    /// Encrypted JSON configuration for the service
    pub config: Option<String>,
    /// Node this service runs on. NULL = local node (single-node mode).
    pub node_id: Option<i32>,
    /// Service topology: 'standalone' (single container) or 'cluster' (multiple members).
    #[sea_orm(default_value = "standalone")]
    pub topology: String,
    /// Error message from failed initialization (null if no error).
    pub error_message: Option<String>,
    /// Latest health-check result: "operational" | "degraded" | "down".
    /// NULL means the service has not yet been probed.
    pub health_status: Option<String>,
    /// When the last health probe ran.
    pub last_health_check_at: Option<DBDateTime>,
    /// Error message from the most recent failed probe (cleared on recovery).
    pub last_health_error: Option<String>,
    /// Consecutive failed probes. Used to suppress flapping alerts.
    #[sea_orm(default_value = 0)]
    pub consecutive_health_failures: i32,
    /// Engine-specific health snapshots keyed by signal name (e.g.,
    /// `postgres_wal`). Populated by the background health monitor.
    /// NULL means no probe has populated any signal yet.
    pub health_metadata: Option<Json>,
    /// Whether the MetricsScraper should collect DB-level metrics for this
    /// service (pg_stat_*, Redis INFO, etc.).  Defaults to false — operators
    /// opt in explicitly.  Added by migration
    /// `m20260601_000002_add_monitoring_settings`.
    #[sea_orm(default_value = false)]
    pub metrics_enabled: bool,
    /// Whether legacy automatic schedule provisioning is closed for this
    /// service. New managed services set this to `true` so backup setup stays
    /// an explicit operator choice. Older rows remain eligible while `false`;
    /// the reconciler sets it to `true` after provisioning, preventing it from
    /// recreating a schedule the operator later deletes. Added by migration
    /// `m20260623_000001_add_external_services_default_backup_provisioned`.
    #[sea_orm(default_value = false)]
    pub default_backup_provisioned: bool,
    /// Real Docker container name this service's logs are collected under.
    /// Plaintext (unlike the encrypted `config`) so the log collector can map
    /// a running container back to its service without decryption. Set for
    /// IMPORTED services to the pre-existing container's actual name (which
    /// carries no `temps.*` labels); NULL for Temps-created services, which
    /// the collector already resolves via the `temps.service_name` Docker
    /// label. Added by `m20260707_000002_add_external_services_container_name`.
    pub container_name: Option<String>,
    /// Human principal that created this service through the authenticated
    /// API. This allows a newly-created, not-yet-linked service to be claimed
    /// by that same user during project creation without trusting a guessed ID.
    pub created_by_user_id: Option<i32>,
    /// The one S3 source this service's continuous, standing archiving
    /// process is pinned to: Postgres WAL-G's `archive_command`, or
    /// MariaDB's binlog shipper. Both write to a destination that persists
    /// across backup runs rather than being chosen fresh each time, so
    /// unlike a one-shot snapshot engine they cannot silently move between
    /// sources without stranding data already written under the previous
    /// one — WAL-G needs a base backup and the WAL segments covering its
    /// start/end LSN under the same S3 prefix to be restorable at all, and
    /// MariaDB PITR needs an unbroken binlog chain in one place. NULL until
    /// the first archiving run (or an explicit repoint) establishes a pin.
    /// Added by
    /// `m20260904_000003_add_continuous_archive_source_to_external_services`.
    pub continuous_archive_s3_source_id: Option<i32>,
    /// When `continuous_archive_s3_source_id` was established or last deliberately
    /// changed. Lets the Cloud mirror (Postgres) and PITR restore (MariaDB)
    /// tell "this data is still catching up" (its timestamp is after this)
    /// apart from "this data was written to a since-abandoned source and can
    /// never appear here" (its timestamp is before this) — the latter is
    /// permanent, not worth retrying forever. Added by
    /// `m20260904_000003_add_continuous_archive_source_to_external_services`.
    pub continuous_archive_pinned_at: Option<DBDateTime>,
    /// How this database's containers are created (ADR-055 Phase 4): the
    /// engine's own request (`legacy`), the same with the workload spec
    /// compared in the background (`shadow`), or the admitted spec through
    /// the Docker driver (`enforce`). Changed only by an administrator, and
    /// audit-logged. A serialized row from before the column reads as
    /// `legacy`. Added by `m20261022_000004_external_services_workload_mode`.
    #[serde(default)]
    pub workload_mode: super::external_service_workload_mode::ServiceWorkloadMode,
    /// Container log ingestion budget for this service's containers, in
    /// lines per second. NULL inherits the platform budget
    /// (`AppSettings.container_logs.ingest_lines_per_sec`); 0 disables it.
    pub log_ingest_lines_per_sec: Option<i32>,
    /// As `log_ingest_lines_per_sec`, in KiB per second.
    pub log_ingest_kib_per_sec: Option<i32>,
    /// Docker healthcheck overrides for this service's container, in seconds
    /// (`healthcheck_retries` is a count). NULL inherits the instance default
    /// (`AppSettings.managed_service_healthchecks`), then Temps' built-in
    /// value. Applied when the container is next created or recreated. Added
    /// by `m20261113_000001_add_external_services_healthcheck_overrides`.
    pub healthcheck_interval_secs: Option<i32>,
    pub healthcheck_start_interval_secs: Option<i32>,
    pub healthcheck_start_period_secs: Option<i32>,
    pub healthcheck_timeout_secs: Option<i32>,
    pub healthcheck_retries: Option<i32>,
    /// The identity of the lifecycle claim (`stopping`, `starting`,
    /// `restarting`) the cluster is held by: a fresh value per claim or
    /// takeover, NULL when nobody holds it. A holder writes only while the
    /// row carries its own token. Added by
    /// `m20261205_000002_add_external_services_claim_token`.
    pub claim_token: Option<Uuid>,
    /// When the claim's holder last refreshed it; a claim is judged
    /// abandoned by this, not by `updated_at`. NULL with no claim, or for
    /// one taken by a binary older than this column.
    pub claim_heartbeat_at: Option<DBDateTime>,
    /// The members a cluster was asked for (`[{ "role", "node_id" }]`), while it
    /// has no `service_members` rows that say so: a Retry without a list builds
    /// them. NULL once the rows are written. Added by
    /// `m20261230_000001_add_external_services_requested_members`.
    pub requested_members: Option<Json>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::external_service_backups::Entity")]
    Backups,
    #[sea_orm(has_many = "super::project_services::Entity")]
    ProjectServices,
    #[sea_orm(has_many = "super::service_members::Entity")]
    Members,
    #[sea_orm(has_many = "super::backup_schedule_services::Entity")]
    BackupScheduleServices,
    #[sea_orm(
        belongs_to = "super::nodes::Entity",
        from = "Column::NodeId",
        to = "super::nodes::Column::Id"
    )]
    Node,
}

impl Related<super::external_service_backups::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Backups.def()
    }
}

impl Related<super::project_services::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ProjectServices.def()
    }
}

impl Related<super::service_members::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Members.def()
    }
}

impl Related<super::backup_schedule_services::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::BackupScheduleServices.def()
    }
}

impl Related<super::nodes::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Node.def()
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}
