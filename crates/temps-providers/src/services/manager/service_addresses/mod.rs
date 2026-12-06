// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A standalone managed service on a worker keeps its record on the overlay
//! address its container actually holds.
//!
//! The control plane cannot inspect a worker's Docker daemon, so it stored
//! the address the agent reported when it created the container
//! (`compute_ip`) and published `<service>.temps.local` from it. A recreate
//! on the node (turning WAL archiving on, a restore) gave the container
//! another address, and every later publish, including the periodic sweep,
//! republished the stored one. The next container given the old address
//! then received the service's traffic: another service's database.
//!
//! Three things keep the record true here:
//!
//! - a create asks the agent to keep the address the service's records
//!   name, and never to hand out one another record on that node still
//!   names ([`ExternalServiceManager::overlay_hint_for`]);
//! - a publish asks the agent which address the container holds now, and
//!   stores it when it moved, before the record is written
//!   ([`ExternalServiceManager::live_remote_compute_ip`]);
//! - every heartbeat's report of the node's container addresses moves the
//!   record and stored address of a service whose container moved, on
//!   the reported address without asking the agent again
//!   ([`ExternalServiceManager::follow_standalone_service_addresses`]), and
//!   [`StandaloneAddressFollower`] logs and alarms each move.

use crate::externalsvc::ServiceType;
use crate::services::*;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use temps_alarms::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use temps_dns::{ServiceAddressDrift, ServiceAddressFollowError, ServiceAddressFollower};
use temps_entities::external_services;
use temps_service_protocol::OverlayAddressHint;
use tracing::{debug, error, info, warn};

/// How long a publish waits for the agent to say which address the
/// container holds before it uses the stored one. A node that is down
/// answers nothing; the publish must not wait the agent client's own
/// timeout for every service of a sweep.
const LIVE_ADDRESS_TIMEOUT: Duration = Duration::from_secs(5);

/// The parameter a worker service's overlay address is stored under.
const COMPUTE_IP: &str = "compute_ip";

/// The address `observed` reports for `container_name`, when it differs from
/// the stored address or from any published record of the service. `None`
/// when the container is not running on the overlay (nothing to follow) or
/// everything already names its address.
pub(super) fn drifted_address(
    container_name: &str,
    stored: Option<&str>,
    published: &[String],
    observed: &HashMap<&str, IpAddr>,
) -> Option<IpAddr> {
    let actual = *observed.get(container_name)?;
    let names_actual = |ip: &str| ip.trim().parse::<IpAddr>().ok() == Some(actual);
    let stored_moved = !stored.is_some_and(names_actual);
    let record_moved = published.iter().any(|ip| !names_actual(ip));
    (stored_moved || record_moved).then_some(actual)
}

/// The address the service was recorded on before it moved to `actual`:
/// the stored one when that differs, otherwise a published record still
/// naming another (the stored address was moved earlier but the record
/// was not republished).
fn recorded_before(stored: Option<&str>, published: &[String], actual: IpAddr) -> Option<String> {
    let names_actual = |ip: &str| ip.trim().parse::<IpAddr>().ok() == Some(actual);
    match stored {
        Some(stored) if !names_actual(stored) => Some(stored.to_string()),
        _ => published
            .iter()
            .find(|ip| !names_actual(ip))
            .cloned()
            .or_else(|| stored.map(str::to_string)),
    }
}

fn stored_compute_ip(parameters: &HashMap<String, serde_json::Value>) -> Option<String> {
    parameters
        .get(COMPUTE_IP)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|ip| !ip.is_empty())
        .map(str::to_string)
}

/// The overlay subnet allocated node `node_id`, read on `conn`. `None` when
/// it has none (or is gone): no address is admitted then.
async fn node_compute_cidr<C: sea_orm::ConnectionTrait>(
    conn: &C,
    node_id: i32,
) -> Result<Option<String>, sea_orm::DbErr> {
    Ok(temps_entities::nodes::Entity::find_by_id(node_id)
        .one(conn)
        .await?
        .and_then(|node| node.compute_cidr))
}

/// Whether `address` may be stored or published for a container of a node
/// with `subnet` ([`temps_core::node_address::in_node_overlay_subnet`]).
fn admitted(subnet: Option<&str>, address: &str) -> bool {
    address
        .trim()
        .parse::<IpAddr>()
        .is_ok_and(|address| temps_core::node_address::in_node_overlay_subnet(subnet, address))
}

impl ExternalServiceManager {
    /// How the agent should pick the overlay address of service
    /// `service_id`'s new container on `node_id`: keep the address stored
    /// for it, and never take one another record on that node names.
    ///
    /// An error when the registry cannot be read: without the reserved
    /// addresses the container could be given one a record still names and
    /// receive that record's traffic, so the create does not go ahead.
    pub(super) async fn overlay_hint_for(
        &self,
        service_id: i32,
        node_id: i32,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Result<OverlayAddressHint, ExternalServiceError> {
        let preferred = stored_compute_ip(parameters).and_then(|ip| ip.parse::<Ipv4Addr>().ok());
        // The service's own records name the address it keeps.
        let own_records = (
            temps_dns::InternalOwnerKind::ServiceRole,
            i64::from(service_id),
        );
        self.overlay_hint_excluding(service_id, node_id, preferred, own_records)
            .await
    }

    /// The hint keeping `preferred`, with every address a record on
    /// `node_id` names reserved, except those owned by `except`.
    async fn overlay_hint_excluding(
        &self,
        service_id: i32,
        node_id: i32,
        preferred: Option<Ipv4Addr>,
        except: (temps_dns::InternalOwnerKind, i64),
    ) -> Result<OverlayAddressHint, ExternalServiceError> {
        match self
            .dns_registry
            .addresses_named_on_host(Some(node_id), except)
            .await
        {
            Ok(reserved) => {
                let hint = OverlayAddressHint::new(preferred, reserved);
                debug!(
                    service_id,
                    node_id,
                    preferred = ?hint.preferred,
                    reserved = hint.reserved.len(),
                    "overlay address hint for the service's container"
                );
                Ok(hint)
            }
            Err(error) => Err(ExternalServiceError::InitializationFailed {
                id: service_id,
                reason: format!(
                    "could not read which overlay addresses DNS records on node {node_id} still \
                     name, so the container was not created: it could be given one of them \
                     and receive that record's traffic ({error})"
                ),
            }),
        }
    }

    /// The hint for a new member of cluster `service_id` on `node_id`: no
    /// address to keep (a member is new), and every address a record or a
    /// member on that node names reserved, the cluster's own members'
    /// included: one whose container is gone may still be named by the
    /// cluster's role records.
    pub(super) async fn cluster_member_overlay_hint(
        &self,
        service_id: i32,
        node_id: i32,
    ) -> Result<OverlayAddressHint, ExternalServiceError> {
        // No owner has a negative ID: nothing is excluded.
        let nobody = (temps_dns::InternalOwnerKind::Node, -1);
        self.overlay_hint_excluding(service_id, node_id, None, nobody)
            .await
    }

    /// Serialize the DNS writes of worker service `service_id`: a
    /// per-service advisory lock held until the returned transaction ends,
    /// and the address stored for the service, read under it, when it is
    /// inside its node's current overlay subnet. Every writer
    /// stores an address before it publishes, and every publish writes the
    /// address read here, so the record ends on the last address stored,
    /// whichever publish runs last.
    pub(super) async fn lock_worker_record(
        &self,
        service_id: i32,
    ) -> Result<(sea_orm::DatabaseTransaction, Option<String>), ExternalServiceError> {
        use sea_orm::ConnectionTrait;
        const OPERATION: &str = "publishing the internal DNS record of";
        let txn = begin_bounded_transaction(&self.db, service_id, OPERATION, SERVICE_LOCK_TIMEOUT)
            .await?;
        let stored = async {
            txn.execute(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT pg_advisory_xact_lock(hashtextextended('external-service-record:' || $1, 0))",
                [service_id.to_string().into()],
            ))
            .await?;
            let row = external_services::Entity::find_by_id(service_id)
                .one(&txn)
                .await?
                .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
            let stored = stored_compute_ip(&self.parameters_of(&row)?);
            // Checked against the node's subnet as it is now: one
            // reallocated since the address was stored makes it stale.
            let (Some(node_id), Some(address)) = (row.node_id, stored) else {
                return Ok(None);
            };
            let subnet = node_compute_cidr(&txn, node_id).await?;
            if !admitted(subnet.as_deref(), &address) {
                warn!(
                    service_id,
                    node_id,
                    address = %address,
                    compute_cidr = ?subnet,
                    "not publishing a stored overlay address outside the node's current overlay \
                     subnet; the record is left as it is until the container reports its new one"
                );
                return Ok(None);
            }
            Ok::<_, ExternalServiceError>(Some(address))
        }
        .await;
        match stored {
            Ok(stored) => Ok((txn, stored)),
            Err(error) => {
                let error = lock_timeout_or_database_error(
                    service_id,
                    OPERATION,
                    SERVICE_LOCK_TIMEOUT,
                    error,
                );
                Err(rollback_before_error(txn, error).await)
            }
        }
    }

    /// The overlay address the container of worker service `service_id`
    /// holds now, asked of its node's agent, stored as the service's
    /// `compute_ip` when it moved. Falls back to the stored address when the
    /// agent does not answer in time, does not report one (an older agent,
    /// a stopped container) or the node is unknown.
    ///
    /// Only `container_name` is asked: the agent's status call does not
    /// prove a container is this service's, so a container answering to a
    /// legacy bare name is never trusted here (heartbeat reports, which
    /// list only Temps-managed containers, still follow one).
    ///
    /// The moved address is stored only if the stored one is still the
    /// `stored` read before asking, and only inside the node's overlay
    /// subnet ([`Self::store_compute_ip_if`]): otherwise the address stored
    /// is returned (and published) instead.
    ///
    /// An error when the moved address cannot be stored: publishing it
    /// anyway would let a later fallback to the stored address move the
    /// record back, so the publish fails and is retried instead.
    pub(super) async fn live_remote_compute_ip(
        &self,
        service_id: i32,
        node_id: i32,
        container_name: &str,
        stored: Option<String>,
    ) -> Result<Option<String>, ExternalServiceError> {
        let live = async {
            let client = self.get_remote_client(node_id).await.ok()?;
            let status = client.service_status(container_name).await.ok()?;
            status
                .compute_ip
                .map(|ip| ip.trim().to_string())
                .filter(|ip| ip.parse::<IpAddr>().is_ok())
        };
        let Ok(Some(live)) = tokio::time::timeout(LIVE_ADDRESS_TIMEOUT, live).await else {
            return Ok(stored);
        };
        if stored.as_deref() == Some(live.as_str()) {
            return Ok(stored);
        }
        warn!(
            service_id,
            node_id,
            container = %container_name,
            recorded = ?stored,
            actual = %live,
            "managed service container holds another overlay address than recorded; storing \
             the one it holds before publishing its record"
        );
        let now = self
            .store_compute_ip_if(service_id, Some(stored.as_deref()), &live)
            .await?;
        if now.as_deref() != Some(live.as_str()) {
            info!(
                service_id,
                node_id,
                container = %container_name,
                asked = %live,
                stored = ?now,
                "kept the stored overlay address instead of the agent's answer: a newer one was \
                 stored meanwhile, or the answer is outside the node's overlay subnet"
            );
        }
        Ok(now)
    }

    /// Store `ip` as the overlay address of service `service_id`.
    ///
    /// The configuration is read, changed and written under the row lock
    /// every configuration writer takes, so a settings save that lands
    /// meanwhile is kept rather than overwritten with the copy read before.
    ///
    /// Only when the stored address is still `expected` (`Some(None)`: none stored) under the row lock; `None`
    /// stores unconditionally. Returns the address stored once it is done:
    /// `ip`, or the one found when it was not `expected`, or when `ip` is
    /// outside the overlay subnet of the service's node (logged): every
    /// stored address of a worker service passes that check here.
    pub(super) async fn store_compute_ip_if(
        &self,
        service_id: i32,
        expected: Option<Option<&str>>,
        ip: &str,
    ) -> Result<Option<String>, ExternalServiceError> {
        const OPERATION: &str = "storing the overlay address of";
        let txn = begin_bounded_transaction(&self.db, service_id, OPERATION, SERVICE_LOCK_TIMEOUT)
            .await?;
        let stored = match self
            .store_compute_ip_in_transaction(service_id, expected, ip, &txn)
            .await
        {
            Ok(stored) => stored,
            Err(error) => {
                let error = lock_timeout_or_database_error(
                    service_id,
                    OPERATION,
                    SERVICE_LOCK_TIMEOUT,
                    error,
                );
                return Err(rollback_before_error(txn, error).await);
            }
        };
        txn.commit().await?;
        Ok(stored)
    }

    async fn store_compute_ip_in_transaction(
        &self,
        service_id: i32,
        expected: Option<Option<&str>>,
        ip: &str,
        txn: &sea_orm::DatabaseTransaction,
    ) -> Result<Option<String>, ExternalServiceError> {
        let current = external_services::Entity::find_by_id(service_id)
            .lock_exclusive()
            .one(txn)
            .await?
            .ok_or(ExternalServiceError::ServiceNotFound { id: service_id })?;
        let mut parameters = self.parameters_of(&current)?;
        let found = stored_compute_ip(&parameters);
        if expected.is_some_and(|expected| expected != found.as_deref()) {
            return Ok(found);
        }
        if let Some(node_id) = current.node_id {
            let subnet = node_compute_cidr(txn, node_id).await?;
            if !admitted(subnet.as_deref(), ip) {
                warn!(
                    service_id,
                    node_id,
                    address = %ip,
                    compute_cidr = ?subnet,
                    "refused to store an overlay address outside the node's overlay subnet; the \
                     stored address is kept"
                );
                return Ok(found);
            }
        }
        parameters.insert(
            COMPUTE_IP.to_string(),
            serde_json::Value::String(ip.to_string()),
        );
        let encrypted = self.encrypt_parameters(&parameters)?;
        let mut update: external_services::ActiveModel = current.into();
        update.config = Set(Some(encrypted));
        update.updated_at = Set(Utc::now());
        update.update(txn).await?;
        Ok(Some(ip.to_string()))
    }

    /// Move the stored address and record of every standalone service on
    /// `node_id` whose container holds another overlay address than they
    /// name, from a heartbeat's report (`observed`: container name →
    /// address of every running managed container on the node). Returns
    /// the services moved. A service that cannot be read or republished is
    /// logged and the others still go ahead.
    ///
    /// Two queries when nothing moved, whatever the number of services:
    /// the node's services (their parameters are decrypted from the rows
    /// read) and the records of those whose container is on the report.
    /// It never calls the node's agent: a record is published on the
    /// reported address, so an agent API that does not answer cannot hold
    /// it up. The caller checks the addresses are inside the node's overlay
    /// subnet first.
    ///
    /// `on_moved` is handed each move as soon as its record is written,
    /// before the next service is followed, so a move outlives a follow cut
    /// short after it.
    pub async fn follow_standalone_service_addresses(
        &self,
        node_id: i32,
        observed: &[(String, IpAddr)],
        on_moved: &(dyn Fn(&ServiceAddressDrift) + Send + Sync),
    ) -> Result<Vec<ServiceAddressDrift>, ExternalServiceError> {
        if observed.is_empty() {
            return Ok(Vec::new());
        }
        let services = external_services::Entity::find()
            .filter(external_services::Column::NodeId.eq(node_id))
            .filter(external_services::Column::Topology.ne("cluster"))
            .all(self.db.as_ref())
            .await?;
        let observed: HashMap<&str, IpAddr> = observed
            .iter()
            .map(|(name, ip)| (name.as_str(), *ip))
            .collect();

        let mut reported = Vec::new();
        for service in services {
            match self.container_and_stored_address(&service) {
                Ok((canonical, legacy, stored)) => {
                    // The legacy name only when the canonical container is
                    // not on the report, as the lifecycle resolves it.
                    let container_name = if observed.contains_key(canonical.as_str()) {
                        Some(canonical)
                    } else {
                        legacy.filter(|legacy| observed.contains_key(legacy.as_str()))
                    };
                    if let Some(container_name) = container_name {
                        reported.push((service, container_name, stored));
                    }
                }
                Err(error) => warn!(
                    service_id = service.id,
                    service_name = %service.name,
                    node_id,
                    %error,
                    "could not read a managed service's container to follow its overlay address"
                ),
            }
        }
        if reported.is_empty() {
            return Ok(Vec::new());
        }

        let owner_ids: Vec<i64> = reported
            .iter()
            .map(|(service, _, _)| i64::from(service.id))
            .collect();
        let mut published: HashMap<i64, Vec<String>> = HashMap::new();
        for record in self
            .dns_registry
            .list_by_owners(temps_dns::InternalOwnerKind::ServiceRole, &owner_ids)
            .await
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!(
                    "could not read the DNS records of the {} service(s) on node {node_id}: {e}",
                    owner_ids.len()
                ),
            })?
        {
            if record.record_type != "A" && record.record_type != "AAAA" {
                continue;
            }
            if let Some(ip) = record.target_ip {
                published.entry(record.owner_id).or_default().push(ip);
            }
        }

        let mut moved = Vec::new();
        for (service, container_name, stored) in reported {
            let published = published.remove(&i64::from(service.id)).unwrap_or_default();
            match self
                .follow_one_standalone_address(
                    &service,
                    node_id,
                    container_name,
                    stored,
                    &published,
                    &observed,
                )
                .await
            {
                Ok(Some(drift)) => {
                    on_moved(&drift);
                    moved.push(drift);
                }
                Ok(None) => {}
                Err(error) => warn!(
                    service_id = service.id,
                    service_name = %service.name,
                    node_id,
                    %error,
                    "could not follow a managed service's overlay address"
                ),
            }
        }
        Ok(moved)
    }

    /// The container name of worker service `service` (the persisted one,
    /// else the canonical one and the legacy one it may run as instead) and
    /// its stored overlay address, from the row already read.
    fn container_and_stored_address(
        &self,
        service: &external_services::Model,
    ) -> Result<(String, Option<String>, Option<String>), ExternalServiceError> {
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.parameters_of(service)?;
        let (container_name, legacy) = super::remote::expected_remote_container_name(
            service.id,
            &service.name,
            service_type,
            &parameters,
        )?;
        Ok((container_name, legacy, stored_compute_ip(&parameters)))
    }

    async fn follow_one_standalone_address(
        &self,
        service: &external_services::Model,
        node_id: i32,
        container_name: String,
        stored: Option<String>,
        published: &[String],
        observed: &HashMap<&str, IpAddr>,
    ) -> Result<Option<ServiceAddressDrift>, ExternalServiceError> {
        let Some(actual) = drifted_address(&container_name, stored.as_deref(), published, observed)
        else {
            // Stored and held agree, but no record was ever written (its
            // publish failed after the address was stored): publish it now.
            // Not a move, so no drift is reported.
            if published.is_empty() && stored.is_some() {
                let written = self
                    .publish_standalone_service_record_at(service.id, stored.as_deref())
                    .await?;
                if written.is_some() {
                    info!(
                        service_id = service.id,
                        service_name = %service.name,
                        node_id,
                        "published the missing internal DNS record of a managed service"
                    );
                }
            }
            return Ok(None);
        };
        let actual_text = actual.to_string();
        if stored.as_deref() != Some(actual_text.as_str()) {
            let now = self
                .store_compute_ip_if(service.id, None, &actual_text)
                .await?;
            if now.as_deref() != Some(actual_text.as_str()) {
                // Refused (outside the node's subnet, logged): nothing moved.
                return Ok(None);
            }
        }
        // Published on the address the heartbeat reported, without asking the
        // agent again: the heartbeat is its answer, and an agent API that
        // does not answer must not hold the follow up. A report older than a
        // later recreate is corrected by the next one, which the agent sends
        // on every change.
        // No record written (a name with no DNS label has none): the address
        // is stored, but nothing was moved to report. A record written
        // reports the address it names, which a store that raced this one
        // may have changed.
        let Some((_, written)) = self
            .publish_standalone_service_record_at(service.id, Some(&actual_text))
            .await?
        else {
            info!(
                service_id = service.id,
                service_name = %service.name,
                node_id,
                actual = %actual,
                "stored a managed service's new overlay address; it has no internal DNS record \
                 to move"
            );
            return Ok(None);
        };
        let actual = written.parse::<IpAddr>().unwrap_or(actual);
        let drift = ServiceAddressDrift {
            service_id: service.id,
            service_name: service.name.clone(),
            node_id,
            container_name,
            recorded: recorded_before(stored.as_deref(), published, actual),
            actual,
        };
        warn!(
            service_id = drift.service_id,
            service_name = %drift.service_name,
            node_id,
            container = %drift.container_name,
            recorded = ?drift.recorded,
            actual = %drift.actual,
            "managed service container held another overlay address than its record named; \
             moved its record and stored address to it"
        );
        Ok(Some(drift))
    }
}

/// The heartbeat's [`ServiceAddressFollower`]: follows a node's standalone
/// services through the manager and raises a
/// [`AlarmType::ServiceAddressDrift`] alarm for each one it moved.
pub struct StandaloneAddressFollower {
    manager: Arc<ExternalServiceManager>,
    alarms: Option<Arc<AlarmService>>,
}

impl StandaloneAddressFollower {
    pub fn new(manager: Arc<ExternalServiceManager>, alarms: Option<Arc<AlarmService>>) -> Self {
        Self { manager, alarms }
    }

    fn alarm_for(drift: &ServiceAddressDrift) -> FireAlarmRequest {
        let recorded = drift.recorded.as_deref().unwrap_or("no address");
        FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: Some(drift.service_id),
            alarm_type: AlarmType::ServiceAddressDrift,
            severity: AlarmSeverity::Warning,
            title: format!(
                "Service '{}' changed overlay address on node {}",
                drift.service_name, drift.node_id
            ),
            message: format!(
                "The container '{}' of service '{}' on node {} holds {} on the workload \
                 overlay, but its record named {}. Until the record was moved, connections to \
                 the service's internal name reached whatever held {}. The record now names \
                 {}.",
                drift.container_name,
                drift.service_name,
                drift.node_id,
                drift.actual,
                recorded,
                recorded,
                drift.actual
            ),
            metadata: Some(serde_json::json!({
                "node_id": drift.node_id,
                "service_name": drift.service_name,
                "container_name": drift.container_name,
                "recorded": drift.recorded,
                "actual": drift.actual.to_string(),
            })),
        }
    }
}

#[async_trait::async_trait]
impl ServiceAddressFollower for StandaloneAddressFollower {
    async fn follow_service_addresses(
        &self,
        node_id: i32,
        observed: &[(String, IpAddr)],
    ) -> Result<Vec<ServiceAddressDrift>, ServiceAddressFollowError> {
        // Each move's alarm is raised in a task of its own, started as soon
        // as its record is written: nothing that cuts the follow short
        // afterwards can drop it, or its notification and `AlarmFired` job.
        // At most one task per service on the report.
        let alarms = self.alarms.clone();
        let raise = move |drift: &ServiceAddressDrift| {
            if let Some(alarms) = alarms.clone() {
                tokio::spawn(raise_drift_alarm(alarms, drift.clone()));
            }
        };
        self.manager
            .follow_standalone_service_addresses(node_id, observed, &raise)
            .await
            .map_err(|error| ServiceAddressFollowError::List {
                node_id,
                reason: error.to_string(),
            })
    }
}

async fn raise_drift_alarm(alarms: Arc<AlarmService>, drift: ServiceAddressDrift) {
    match alarms
        .fire_alarm(StandaloneAddressFollower::alarm_for(&drift))
        .await
    {
        Ok(Some(alarm_id)) => info!(
            alarm_id,
            service_id = drift.service_id,
            node_id = drift.node_id,
            "raised a service address drift alarm"
        ),
        Ok(None) => debug!(
            service_id = drift.service_id,
            "service address drift alarm suppressed by cooldown"
        ),
        Err(error) => error!(
            service_id = drift.service_id,
            node_id = drift.node_id,
            %error,
            "could not raise a service address drift alarm; the record was still moved"
        ),
    }
}

#[cfg(test)]
mod tests;
