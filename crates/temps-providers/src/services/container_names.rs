// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which services have a Docker container name.
//!
//! A container is named after its service, and its data volume after the
//! container. Two services with different names can still derive the same
//! container name: the service `orders-1`, and member 1 of the PostgreSQL
//! cluster `orders`, are both `postgres-orders-1`. So a service that takes a
//! name reserves its container names too ([`reserve_container_names`]).
//!
//! The reservation covers the whole installation, not one machine. A node's id
//! does not tell machines apart: a worker's agent may run on the control
//! plane's host, and a machine enrolled again gets a new id while its
//! containers stay. A cluster also gets members on other machines later. And a
//! service that does not exist yet can take any other name.
//!
//! A cluster has the names of its monitor and of every ordinal it can ever give
//! a member, not only of the members it has now: otherwise a replica added later
//! would find its name taken.

use sea_orm::{ConnectionTrait, DbErr, FromQueryResult, Statement};
use temps_core::EncryptionService;
use temps_providers_core::externalsvc::naming::{
    postgres_cluster_member_container_name, postgres_cluster_monitor_container_name,
};

use super::cluster_topology::CLUSTER_PORT_BLOCK_SIZE;
use super::{ContainerNameOwner, ServiceIdentityReservationError};

const CLUSTER_TOPOLOGY: &str = "cluster";

/// What each stored service type puts before a standalone service's name. An
/// S3-compatible service may run any of three engines.
const STANDALONE_PREFIXES: [(&str, &str); 15] = [
    ("postgres", "postgres-"),
    ("redis", "redis-"),
    ("kv", "redis-"),
    ("mariadb", "mariadb-"),
    ("mongodb", "temps-mongodb-"),
    ("rustfs", "rustfs-"),
    ("rustfs", "garage-"),
    ("rustfs", "minio-"),
    ("blob", "rustfs-"),
    ("blob", "garage-"),
    ("blob", "minio-"),
    ("s3", "rustfs-"),
    ("s3", "garage-"),
    ("s3", "minio-"),
    ("minio", "minio-"),
];

/// The container names a service named `name` has, now or once it grows.
pub(crate) fn container_names_of(service_type: &str, topology: &str, name: &str) -> Vec<String> {
    if topology == CLUSTER_TOPOLOGY {
        return std::iter::once(postgres_cluster_monitor_container_name(name))
            .chain(
                (0..i32::from(CLUSTER_PORT_BLOCK_SIZE))
                    .map(|ordinal| postgres_cluster_member_container_name(name, ordinal)),
            )
            .collect();
    }
    STANDALONE_PREFIXES
        .iter()
        .filter(|(of, _)| *of == service_type)
        .map(|(_, prefix)| format!("{prefix}{name}"))
        .collect()
}

/// The cluster that has `container` among the names of [`container_names_of`].
fn cluster_with(container: &str) -> Option<&str> {
    let (cluster, member) = container.strip_prefix("postgres-")?.rsplit_once('-')?;
    let is_member = member == "monitor"
        || (0..CLUSTER_PORT_BLOCK_SIZE).any(|ordinal| member == ordinal.to_string());
    (is_member && !cluster.is_empty()).then_some(cluster)
}

/// How a service comes to have a container name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldAs {
    /// Its container has the name: it was imported with it, or it is an old
    /// service on a worker, which may run under its bare service name.
    ItsContainer,
    /// The name is derived from its own.
    ItsName,
    /// Derived from its name too, but its container has another: it was
    /// imported, or runs under an older name on a worker.
    ItsNameOnly,
    /// One of its members has the name.
    Member,
    /// The name is one its members can take.
    ClusterRange,
    /// A restore that is creating it as a new service.
    Restore,
}

/// What tells that the container under a name is a service's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContainerEvidence {
    /// Its container is on record under the name.
    Recorded,
    /// It runs, or did, so its container has the name, or one of these others.
    RunsAsOneOf { others: Vec<String> },
    /// Nothing: it may never have had a container.
    Nothing,
}

/// The states of a service that has a container.
const WITH_A_CONTAINER: [&str; 5] = ["running", "stopping", "stopped", "starting", "unavailable"];

/// A service that has a container name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContainerNameHolder {
    pub container: String,
    pub held_as: HeldAs,
    pub owner: ContainerNameOwner,
    /// Where its container is: a worker, or `None` for this server.
    pub node_id: Option<i32>,
    /// Docker's id of the container, for a [`HeldAs::Member`] that has one.
    pub container_id: Option<String>,
    pub evidence: ContainerEvidence,
}

impl ContainerNameHolder {
    /// Whether a container under the name can be this one's: neither a name
    /// that is only kept free, nor one whose service has another container.
    pub(crate) fn may_have_a_container(&self) -> bool {
        !matches!(self.held_as, HeldAs::ClusterRange | HeldAs::ItsNameOnly)
    }
}

#[derive(FromQueryResult)]
struct HolderRow {
    container: String,
    held_as: String,
    id: i32,
    name: String,
    node_id: Option<i32>,
    container_id: Option<String>,
    service_type: String,
    status: String,
    /// The encrypted parameters of a `bare_name` or a `name`, which may name
    /// the service's container. `NULL` for the others.
    config: Option<String>,
}

/// The container name a service's encrypted parameters say it has. `None` for a
/// service from before that was recorded, or if they cannot be read.
fn recorded_container(encryption: &EncryptionService, config: Option<&str>) -> Option<String> {
    let parameters = encryption.decrypt_string(config?).ok()?;
    let parameters: serde_json::Value = serde_json::from_str(&parameters).ok()?;
    let name = parameters.get("container_name")?.as_str()?;
    (!name.is_empty()).then(|| name.to_string())
}

impl HolderRow {
    /// What tells that a service that is `held_as` one has its container under
    /// the name, with the name `recorded` in its parameters.
    fn evidence(&self, held_as: HeldAs, recorded: Option<&str>) -> ContainerEvidence {
        let imported = self.held_as == "container";
        if imported || recorded == Some(self.container.as_str()) {
            return ContainerEvidence::Recorded;
        }
        if !matches!(held_as, HeldAs::ItsContainer | HeldAs::ItsName)
            || !WITH_A_CONTAINER.contains(&self.status.as_str())
        {
            return ContainerEvidence::Nothing;
        }
        // Only a worker ever ran a service under its bare name.
        let mut others = match self.node_id {
            Some(_) => container_names_of(&self.service_type, "standalone", &self.name),
            None => Vec::new(),
        };
        others.extend(self.node_id.map(|_| self.name.clone()));
        others.retain(|name| *name != self.container);
        ContainerEvidence::RunsAsOneOf { others }
    }

    /// `None` for a service that is only called like the container.
    fn into_holder(
        self,
        encryption: &EncryptionService,
    ) -> Result<Option<ContainerNameHolder>, DbErr> {
        let recorded = recorded_container(encryption, self.config.as_deref());
        let has_another = recorded
            .as_ref()
            .is_some_and(|name| *name != self.container);
        let held_as = match self.held_as.as_str() {
            "bare_name" if has_another => return Ok(None),
            "container" | "bare_name" => HeldAs::ItsContainer,
            "name" if has_another => HeldAs::ItsNameOnly,
            "name" => HeldAs::ItsName,
            "name_only" => HeldAs::ItsNameOnly,
            "member" => HeldAs::Member,
            "range" => HeldAs::ClusterRange,
            "restore" => HeldAs::Restore,
            other => {
                return Err(DbErr::Type(format!(
                    "unknown holder kind '{other}' of container name '{}'",
                    self.container
                )))
            }
        };
        let evidence = self.evidence(held_as, recorded.as_deref());
        let owner = match held_as {
            HeldAs::Restore => ContainerNameOwner::Restore {
                restore_run_id: self.id,
                service_name: self.name,
            },
            _ => ContainerNameOwner::Service {
                id: self.id,
                name: self.name,
            },
        };
        Ok(Some(ContainerNameHolder {
            container: self.container,
            held_as,
            owner,
            node_id: self.node_id,
            container_id: self.container_id.filter(|id| !id.is_empty()),
            evidence,
        }))
    }
}

/// One statement, so one snapshot: a restore's run ends in the transaction
/// that inserts its service, or later, so one of the two is always seen.
///
/// `$1` lists the names, each once with the cluster it would belong to, and
/// once more per service type and service name it derives from. `$2` and `$3`
/// are the service and the restore run that ask.
const HOLDERS: &str = "\
WITH wanted AS (
    SELECT * FROM jsonb_to_recordset($1::jsonb)
        AS w(container text, cluster text, service_type text, service text)
)
SELECT w.container, 'container' AS held_as, s.id, s.name, s.node_id, NULL::text AS container_id,
       NULL::text AS config, s.service_type, s.status
  FROM wanted w JOIN external_services s ON s.container_name = w.container
 WHERE w.service IS NULL AND s.id IS DISTINCT FROM $2
UNION ALL
SELECT w.container, 'bare_name', s.id, s.name, s.node_id, NULL, s.config, s.service_type, s.status
  FROM wanted w JOIN external_services s ON s.name = w.container
 WHERE w.service IS NULL AND s.id IS DISTINCT FROM $2
   AND s.node_id IS NOT NULL AND s.topology <> 'cluster' AND s.container_name IS NULL
UNION ALL
SELECT w.container, CASE WHEN s.container_name IS NULL THEN 'name' ELSE 'name_only' END,
       s.id, s.name, s.node_id, NULL,
       CASE WHEN s.container_name IS NULL THEN s.config END, s.service_type, s.status
  FROM wanted w JOIN external_services s
    ON s.name = w.service AND s.service_type = w.service_type AND s.topology <> 'cluster'
 WHERE s.id IS DISTINCT FROM $2
UNION ALL
SELECT w.container, 'member', s.id, s.name, m.node_id, m.container_id, NULL, s.service_type, s.status
  FROM wanted w
  JOIN service_members m ON m.container_name = w.container
  JOIN external_services s ON s.id = m.service_id
 WHERE w.service IS NULL AND s.id IS DISTINCT FROM $2
UNION ALL
SELECT w.container, 'range', s.id, s.name, s.node_id, NULL, NULL, s.service_type, s.status
  FROM wanted w JOIN external_services s ON s.name = w.cluster AND s.topology = 'cluster'
 WHERE s.id IS DISTINCT FROM $2
UNION ALL
SELECT w.container, 'restore', r.id, r.target_service_name, NULL, NULL, NULL, s.service_type, r.status
  FROM wanted w
  JOIN restore_runs r ON r.target_service_name = w.service
  JOIN external_services s ON s.id = r.source_service_id AND s.service_type = w.service_type
 WHERE r.status IN ('pending', 'running') AND r.id IS DISTINCT FROM $3
 ORDER BY 1, 3";

/// The services that have one of `containers`, other than `own_service_id`
/// and the new service of `own_restore_run_id`.
///
/// A service imported before its container's name had a column of its own keeps
/// it in its encrypted parameters only, and is not found by it. `encryption`
/// opens the parameters of a service whose name gives it one of `containers`,
/// and of no other: only they tell whether its container has that name.
pub(crate) async fn container_name_holders<C: ConnectionTrait>(
    db: &C,
    encryption: &EncryptionService,
    containers: &[String],
    own_service_id: Option<i32>,
    own_restore_run_id: Option<i32>,
) -> Result<Vec<ContainerNameHolder>, DbErr> {
    if containers.is_empty() {
        return Ok(Vec::new());
    }
    let mut wanted = Vec::new();
    for container in containers {
        wanted.push(serde_json::json!({
            "container": container,
            "cluster": cluster_with(container),
        }));
        for (service_type, prefix) in STANDALONE_PREFIXES {
            if let Some(service) = container.strip_prefix(prefix) {
                wanted.push(serde_json::json!({
                    "container": container,
                    "service_type": service_type,
                    "service": service,
                }));
            }
        }
    }
    HolderRow::find_by_statement(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        HOLDERS,
        [
            serde_json::Value::Array(wanted).into(),
            own_service_id.into(),
            own_restore_run_id.into(),
        ],
    ))
    .all(db)
    .await?
    .into_iter()
    .filter_map(|row| row.into_holder(encryption).transpose())
    .collect()
}

/// Reserve `containers` for the service `name` until `txn` ends, by when its
/// row, or its restore run, has to hold them.
///
/// Two requests for different service names meet here when they share a
/// container name: each name is locked, in one order everywhere, before anything
/// is read. Any row lock and the service name's own lock come first.
pub(crate) async fn reserve_container_names(
    txn: &sea_orm::DatabaseTransaction,
    encryption: &EncryptionService,
    name: &str,
    mut containers: Vec<String>,
    own_service_id: Option<i32>,
    own_restore_run_id: Option<i32>,
) -> Result<(), ServiceIdentityReservationError> {
    containers.sort_unstable();
    containers.dedup();
    if containers.is_empty() {
        return Ok(());
    }
    txn.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT pg_advisory_xact_lock(hashtextextended('external-service-container-name:' || container, 0)) \
         FROM jsonb_array_elements_text($1::jsonb) AS container",
        [serde_json::json!(containers).into()],
    ))
    .await?;
    let taken = container_name_holders(
        txn,
        encryption,
        &containers,
        own_service_id,
        own_restore_run_id,
    )
    .await?
    .into_iter()
    .next();
    match taken {
        None => Ok(()),
        Some(holder) => {
            tracing::info!(
                service = name,
                container = %holder.container,
                owner = %holder.owner,
                "Refusing a service whose container name another service has"
            );
            Err(ServiceIdentityReservationError::ContainerNameTaken {
                name: name.to_string(),
                container: holder.container,
                owner: holder.owner,
            })
        }
    }
}

/// [`reserve_container_names`] for the service that restore run `run_id`, or
/// one not inserted yet, will create as `name` from a service of
/// `service_type`.
pub async fn reserve_restored_service_containers(
    txn: &sea_orm::DatabaseTransaction,
    encryption: &EncryptionService,
    service_type: &str,
    name: &str,
    run_id: Option<i32>,
) -> Result<(), ServiceIdentityReservationError> {
    let containers = container_names_of(service_type, "standalone", name);
    reserve_container_names(txn, encryption, name, containers, None, run_id).await
}

#[cfg(test)]
mod tests;
