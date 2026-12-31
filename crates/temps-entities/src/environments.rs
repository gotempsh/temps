// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, QueryFilter,
    Statement,
};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

use super::deployment_config::DeploymentConfig;
use super::upstream_config::UpstreamList;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "environments")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    pub slug: String,
    pub subdomain: String,
    pub last_deployment: Option<DBDateTime>,
    pub host: String,
    pub upstreams: UpstreamList,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
    pub project_id: i32,
    pub current_deployment_id: Option<i32>,
    pub branch: Option<String>,
    pub deleted_at: Option<DBDateTime>,
    /// Deployment configuration (CPU, memory, port, analytics, auto-deploy settings, security)
    /// These override project-level defaults for this specific environment
    /// Security settings are in deployment_config.security
    pub deployment_config: Option<DeploymentConfig>,
    /// Indicates if this is a preview environment (auto-created per branch)
    /// Use the 'branch' field to track which branch this preview is for
    pub is_preview: bool,
    /// When true, git pushes do NOT auto-deploy to this environment.
    /// Deployments must be promoted from another environment.
    pub protected: bool,
    /// When true, the environment's containers have been stopped due to inactivity
    /// (on-demand mode). They will be started on the next incoming request.
    pub sleeping: bool,
    /// Per-environment override for the CAPTCHA attack-mode challenge.
    /// `None` (NULL) means inherit the project-level `attack_mode` setting;
    /// `Some(true)`/`Some(false)` explicitly enable/disable the challenge for
    /// this environment, taking precedence over the project default.
    /// (A nullable boolean column maps to `Option<bool>` automatically.)
    pub attack_mode: Option<bool>,
    /// ADR 066 D1: this environment's Shield mode; `None` inherits the
    /// project's.
    pub shield_mode: Option<String>,
    /// ADR 066 D7: paths Shield never challenges here (`/api/*`, `/healthz`).
    #[sea_orm(column_type = "JsonBinary")]
    #[serde(default)]
    pub shield_exempt_paths: ShieldExemptPaths,
    /// Per-environment override for the proxy's HTTP→HTTPS redirect.
    /// `None` (NULL) means inherit the proxy default, which redirects only when
    /// the requested host has an active TLS certificate. `Some(true)` always
    /// redirects plain HTTP for this environment (useful when TLS is terminated
    /// by an upstream CDN, so no local cert exists to trigger the default);
    /// `Some(false)` never redirects it (HTTP-only clients).
    /// Requests under `/.well-known/acme-challenge/` are exempt in every case so
    /// Let's Encrypt HTTP-01 issuance and renewal can always complete.
    pub force_https: Option<bool>,
    /// Last proxied request timestamp for on-demand environments.
    /// Persisted periodically by the idle sweep, not on every request.
    pub last_activity_at: Option<DBDateTime>,
    /// Which access evaluator decides this environment's requests
    /// (ADR-055 §11): the legacy chain, the legacy chain compared against the
    /// compiled endpoint, or the compiled endpoint. A serialized row from
    /// before the column reads as `legacy`.
    #[serde(default)]
    pub ingress_mode: super::ingress_mode::IngressMode,
    /// Which scheduler places this environment's deployments (ADR-055
    /// Phase 5): `NodeScheduler`, both compared, or the unified scheduler and
    /// the workload plane. A serialized row from before the column reads as
    /// `legacy`.
    #[serde(default)]
    pub workload_mode: super::environment_workload_mode::EnvironmentWorkloadMode,
    /// Record every outbound connection this environment's deployments make
    /// through the per-node egress proxy, as OpenTelemetry log records of
    /// its project. Off by default (the column default). It is on the
    /// environment, not the deployment, so it survives redeploys; a
    /// deployment's containers are sent through the proxy when they start,
    /// and the control plane re-checks it on every record it ingests.
    #[serde(default)]
    pub egress_recording: bool,
    /// How this environment's deployments receive credentials (ADR-137):
    /// in the container's configured environment (`env`, the column
    /// default and what every environment had before the column), or only
    /// as files under `/run/secrets` (`file`). Applies to containers
    /// created after it changes. A serialized row from before the column
    /// reads as `env`.
    #[serde(default)]
    pub credential_delivery: super::environment_credential_delivery::EnvironmentCredentialDelivery,
}

/// Serialize a claim on the global preview-hostname namespace and return any
/// active environment that already owns it. Callers must keep `txn` open until
/// the corresponding create, restore, or rename is committed.
pub async fn claim_subdomain(
    txn: &DatabaseTransaction,
    subdomain: &str,
    excluded_environment_ids: &[i32],
) -> Result<Option<Model>, DbErr> {
    let canonical_subdomain = subdomain.trim().to_ascii_lowercase();
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT pg_advisory_xact_lock(hashtext($1))",
        [canonical_subdomain.clone().into()],
    ))
    .await?;

    let mut conflict = Entity::find()
        // Include legacy mixed-case rows because DNS and the route store treat
        // hostnames case-insensitively.
        .filter(sea_orm::sea_query::Expr::cust_with_values(
            "LOWER(BTRIM(\"subdomain\")) = $1",
            [canonical_subdomain],
        ))
        .filter(Column::DeletedAt.is_null());
    if !excluded_environment_ids.is_empty() {
        conflict = conflict.filter(Column::Id.is_not_in(excluded_environment_ids.iter().copied()));
    }
    conflict.one(txn).await
}

/// The exempt path patterns an environment stores (ADR 066, D7).
#[derive(
    Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, sea_orm::FromJsonQueryResult,
)]
pub struct ShieldExemptPaths(pub Vec<String>);

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::projects::Entity",
        from = "Column::ProjectId",
        to = "super::projects::Column::Id"
    )]
    Project,
    #[sea_orm(has_many = "super::env_vars::Entity")]
    EnvVars,
    #[sea_orm(
        belongs_to = "super::deployments::Entity",
        from = "Column::CurrentDeploymentId",
        to = "super::deployments::Column::Id",
        on_update = "NoAction",
        on_delete = "SetNull"
    )]
    CurrentDeployment,
    #[sea_orm(has_many = "super::environment_domains::Entity")]
    EnvironmentDomains,
}

impl Related<super::projects::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Project.def()
    }
}

impl Related<super::env_vars::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::EnvVars.def()
    }
}

impl Related<super::deployments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::CurrentDeployment.def()
    }
}

impl Related<super::environment_domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::EnvironmentDomains.def()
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

/// Take the lock that orders protecting an environment of `project_id` with
/// writing how that project is built, for the rest of the transaction.
///
/// While second-person approvals are on (ADR-136), changing the build of a
/// project waits for a second person once one of its environments is
/// protected. Whoever takes this second sees what the first one wrote. Call
/// it before any row lock: a project and its environments are locked in
/// different orders elsewhere, and a holder that waits only for rows cannot
/// close a cycle.
pub async fn lock_project_protection<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
) -> Result<(), DbErr> {
    conn.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        [format!("temps-project-protection:{project_id}").into()],
    ))
    .await
    .map(|_| ())
}
