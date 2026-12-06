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
mod tests {
    use super::*;

    fn observed(pairs: &[(&'static str, &str)]) -> HashMap<&'static str, IpAddr> {
        pairs
            .iter()
            .map(|(name, ip)| (*name, ip.parse().unwrap()))
            .collect()
    }

    /// A record left on .7 after the stored address already moved to .9:
    /// the alarm names .7, not .9 twice.
    #[test]
    fn the_address_moved_from_is_the_stale_one() {
        let actual: IpAddr = "10.0.4.9".parse().unwrap();
        assert_eq!(
            recorded_before(Some("10.0.4.7"), &["10.0.4.7".to_string()], actual).as_deref(),
            Some("10.0.4.7")
        );
        assert_eq!(
            recorded_before(Some("10.0.4.9"), &["10.0.4.7".to_string()], actual).as_deref(),
            Some("10.0.4.7")
        );
        assert_eq!(
            recorded_before(None, &["10.0.4.7".to_string()], actual).as_deref(),
            Some("10.0.4.7")
        );
        assert_eq!(
            recorded_before(None, &[], actual),
            None,
            "nothing was recorded before"
        );
    }

    /// Without the addresses other records name, a create could hand one
    /// of them to the new container: it is refused instead.
    #[tokio::test]
    async fn a_create_is_refused_when_the_reserved_addresses_cannot_be_read() {
        use crate::services::test_support::*;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db) else {
            eprintln!("Skipping: no Docker client configuration to build the manager with");
            return;
        };
        let parameters = HashMap::from([(COMPUTE_IP.to_string(), "10.0.4.254".into())]);
        let error = manager
            .overlay_hint_for(21, 4, &parameters)
            .await
            .expect_err("the create does not go ahead");
        let message = error.to_string();
        assert!(
            matches!(
                error,
                ExternalServiceError::InitializationFailed { id: 21, .. }
            ) && message.contains("node 4"),
            "{message}"
        );
    }

    /// A new cluster member on a node never gets an address another record
    /// there still names: it is created with those reserved, as a
    /// standalone create is, and no address to keep.
    #[tokio::test]
    async fn a_cluster_member_create_reserves_the_addresses_other_records_name() {
        use crate::services::test_support::*;
        let row = |ip: &str| {
            std::collections::BTreeMap::from([(
                "ip".to_string(),
                sea_orm::Value::String(Some(Box::new(ip.to_string()))),
            )])
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![row("10.0.4.9"), row("10.0.4.12")]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            eprintln!("Skipping: no Docker client configuration to build the manager with");
            return;
        };
        let hint = manager
            .cluster_member_overlay_hint(21, 4)
            .await
            .expect("the reserved addresses are read");
        assert_eq!(hint.preferred, None);
        assert_eq!(
            hint.reserved,
            vec![
                "10.0.4.9".parse::<Ipv4Addr>().unwrap(),
                "10.0.4.12".parse::<Ipv4Addr>().unwrap()
            ]
        );
        drop(manager);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .unwrap_or_else(|_| panic!("db still has owners"))
                .into_transaction_log()
        );
        assert!(log.contains("Int(Some(4))"), "read for node 4: {log}");
    }

    /// A heartbeat that moves nothing costs two queries however many
    /// services the node runs: its services, whose parameters come from the
    /// rows read, and the records of those on the report, in one batch.
    #[tokio::test]
    async fn a_heartbeat_with_nothing_moved_reads_services_and_records_once() {
        use crate::services::test_support::*;
        let service = |id: i32, container: &str, ip: &str| {
            let mut model = encrypted_service_model(
                id,
                serde_json::json!({
                    "container_name": container,
                    "port": "5432",
                    "compute_ip": ip,
                }),
            );
            model.node_id = Some(4);
            model
        };
        let record = |id: i64, owner_id: i64, ip: &str| temps_entities::service_endpoints::Model {
            id,
            fqdn: format!("svc-{owner_id}.temps.local"),
            record_type: "A".to_string(),
            target_ip: Some(ip.to_string()),
            target_port: Some(5432),
            ttl: 30,
            owner_kind: "service_role".to_string(),
            owner_id,
            node_id: Some(4),
            generation: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![
                    service(11, "postgres-a", "10.0.4.254"),
                    service(12, "postgres-b", "10.0.4.253"),
                    service(13, "postgres-gone", "10.0.4.252"),
                ]])
                .append_query_results([vec![
                    record(1, 11, "10.0.4.254"),
                    record(2, 12, "10.0.4.253"),
                ]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            eprintln!("Skipping: no Docker client configuration to build the manager with");
            return;
        };
        let observed = [
            ("postgres-a".to_string(), "10.0.4.254".parse().unwrap()),
            ("postgres-b".to_string(), "10.0.4.253".parse().unwrap()),
        ];

        let moved = manager
            .follow_standalone_service_addresses(4, &observed, &|_| {})
            .await
            .unwrap();

        assert!(moved.is_empty(), "{moved:?}");
        drop(manager);
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        assert_eq!(log.len(), 2, "{log:#?}");
        let records = format!("{:?}", log[1]);
        assert!(
            records.contains("service_endpoints") && records.contains("IN"),
            "{records}"
        );
    }

    /// A settings save that lands while a moved address is being stored is
    /// kept: the address is merged into the configuration under the row
    /// lock, not into a copy read before the save.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn storing_an_address_keeps_a_setting_saved_meanwhile() {
        use crate::services::test_support::*;
        use sea_orm::TransactionTrait;
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let parameters = |max_connections: &str| -> HashMap<String, serde_json::Value> {
            HashMap::from([
                ("container_name".to_string(), "postgres-limitsdb".into()),
                ("max_connections".to_string(), max_connections.into()),
                (COMPUTE_IP.to_string(), "10.0.4.254".into()),
            ])
        };
        let service = external_services::ActiveModel {
            name: Set("limitsdb".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            config: Set(Some(
                manager.encrypt_parameters(&parameters("100")).unwrap(),
            )),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        // A settings save holds the row lock while the address is stored.
        let save = db.begin().await.unwrap();
        let locked = external_services::Entity::find_by_id(service.id)
            .lock_exclusive()
            .one(&save)
            .await
            .unwrap()
            .unwrap();
        let store = tokio::spawn({
            let manager = manager.clone();
            async move {
                manager
                    .store_compute_ip_if(service.id, None, "10.0.4.252")
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut update: external_services::ActiveModel = locked.into();
        update.config = Set(Some(
            manager.encrypt_parameters(&parameters("200")).unwrap(),
        ));
        update.update(&save).await.unwrap();
        save.commit().await.unwrap();
        store.await.unwrap().unwrap();

        let stored = manager.get_service_parameters(service.id).await.unwrap();
        assert_eq!(
            stored.get("max_connections"),
            Some(&serde_json::Value::from("200")),
            "the setting saved meanwhile is kept: {stored:?}"
        );
        assert_eq!(stored_compute_ip(&stored).as_deref(), Some("10.0.4.252"));
    }

    /// The reported failure: the recreated container holds .9 while the
    /// stored address and the record still name .7.
    #[test]
    fn a_container_on_another_address_than_recorded_has_drifted() {
        let seen = observed(&[("postgres-appdb", "10.0.4.9"), ("redis-cache", "10.0.4.7")]);
        assert_eq!(
            drifted_address(
                "postgres-appdb",
                Some("10.0.4.7"),
                &["10.0.4.7".to_string()],
                &seen
            ),
            Some("10.0.4.9".parse().unwrap())
        );
    }

    #[test]
    fn a_record_left_behind_is_drift_even_when_the_stored_address_moved() {
        let seen = observed(&[("postgres-appdb", "10.0.4.9")]);
        assert_eq!(
            drifted_address(
                "postgres-appdb",
                Some("10.0.4.9"),
                &["10.0.4.7".to_string()],
                &seen
            ),
            Some("10.0.4.9".parse().unwrap())
        );
        // A service that never stored one gets the one its container holds.
        assert_eq!(
            drifted_address("postgres-appdb", None, &[], &seen),
            Some("10.0.4.9".parse().unwrap())
        );
    }

    #[test]
    fn nothing_moves_when_everything_names_the_held_address_or_it_is_not_running() {
        let seen = observed(&[("postgres-appdb", "10.0.4.9")]);
        assert_eq!(
            drifted_address(
                "postgres-appdb",
                Some(" 10.0.4.9 "),
                &["10.0.4.9".to_string()],
                &seen
            ),
            None
        );
        // Not running on the overlay: the report says nothing about it.
        assert_eq!(
            drifted_address(
                "postgres-other",
                Some("10.0.4.7"),
                &["10.0.4.7".to_string()],
                &seen
            ),
            None
        );
    }

    #[test]
    fn the_alarm_names_the_service_node_and_both_addresses() {
        let drift = ServiceAddressDrift {
            service_id: 12,
            service_name: "appdb".into(),
            node_id: 3,
            container_name: "postgres-appdb".into(),
            recorded: Some("10.0.4.7".into()),
            actual: "10.0.4.9".parse().unwrap(),
        };
        let alarm = StandaloneAddressFollower::alarm_for(&drift);
        assert_eq!(alarm.alarm_type, AlarmType::ServiceAddressDrift);
        assert_eq!(alarm.service_id, Some(12));
        assert!(alarm.title.contains("appdb") && alarm.title.contains("node 3"));
        assert!(alarm.message.contains("10.0.4.7") && alarm.message.contains("10.0.4.9"));
        assert_eq!(alarm.metadata.unwrap()["node_id"], 3);
    }

    /// The follower finds a service still running under the legacy bare
    /// name, stores the address of a service whose name has no DNS label
    /// without reporting a move it never published, and the live lookup
    /// never stores over an address stored while it asked.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_heartbeat_follows_legacy_names_and_skips_services_without_a_record() {
        use crate::services::test_support::*;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node_id: i32 = db
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
                 labels, capacity, compute_cidr) VALUES ('legacy-name-node', \
                 'legacy-name-hash', 'http://127.0.0.1:9', '10.0.0.3', 'worker', 'active', \
                 '{}', '{}', '10.0.4.0/24') RETURNING id"
                    .to_string(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap();
        let insert = |name: &str, parameters: HashMap<String, serde_json::Value>| {
            external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("running".to_string()),
                topology: Set("standalone".to_string()),
                node_id: Set(Some(node_id)),
                config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
                ..Default::default()
            }
        };
        // Created by an earlier release: no persisted container name, and
        // the container runs under the bare service name.
        let orders = insert(
            "orders",
            HashMap::from([
                ("port".to_string(), "5432".into()),
                (COMPUTE_IP.to_string(), "10.0.4.254".into()),
            ]),
        )
        .insert(db.as_ref())
        .await
        .unwrap();
        manager
            .register_standalone_service_dns(orders.id)
            .await
            .unwrap()
            .expect("record published");
        // A name with no DNS label: it never has a record.
        let unnamed = insert(
            "!!!",
            HashMap::from([
                ("container_name".to_string(), "postgres-unnamed".into()),
                ("port".to_string(), "5432".into()),
                (COMPUTE_IP.to_string(), "10.0.4.250".into()),
            ]),
        )
        .insert(db.as_ref())
        .await
        .unwrap();

        let observed = [
            ("orders".to_string(), "10.0.4.252".parse().unwrap()),
            (
                "postgres-unnamed".to_string(),
                "10.0.4.249".parse().unwrap(),
            ),
        ];
        let moved = manager
            .follow_standalone_service_addresses(node_id, &observed, &|_| {})
            .await
            .unwrap();
        assert_eq!(moved.len(), 1, "only the published move: {moved:?}");
        assert_eq!(moved[0].service_id, orders.id);
        assert_eq!(moved[0].container_name, "orders");
        let records = manager
            .dns_registry
            .list_by_owner(
                temps_dns::InternalOwnerKind::ServiceRole,
                i64::from(orders.id),
            )
            .await
            .unwrap();
        assert!(
            !records.is_empty()
                && records
                    .iter()
                    .all(|r| r.target_ip.as_deref() == Some("10.0.4.252")),
            "{records:?}"
        );
        let stored = |id: i32| {
            let manager = manager.clone();
            async move { stored_compute_ip(&manager.get_service_parameters(id).await.unwrap()) }
        };
        assert_eq!(stored(unnamed.id).await.as_deref(), Some("10.0.4.249"));
        assert!(manager
            .dns_registry
            .list_by_owner(
                temps_dns::InternalOwnerKind::ServiceRole,
                i64::from(unnamed.id),
            )
            .await
            .unwrap()
            .is_empty());

        // A lookup that read .254 before a heartbeat stored .252 does not
        // store its answer over it, and is told the newer address.
        let now = manager
            .store_compute_ip_if(orders.id, Some(Some("10.0.4.254")), "10.0.4.9")
            .await
            .unwrap();
        assert_eq!(now.as_deref(), Some("10.0.4.252"));
        assert_eq!(stored(orders.id).await.as_deref(), Some("10.0.4.252"));
        let now = manager
            .store_compute_ip_if(orders.id, Some(Some("10.0.4.252")), "10.0.4.9")
            .await
            .unwrap();
        assert_eq!(now.as_deref(), Some("10.0.4.9"));
        assert_eq!(stored(orders.id).await.as_deref(), Some("10.0.4.9"));
    }

    /// Inserts a worker node for a Docker DB test and returns its ID.
    #[cfg(feature = "docker-tests")]
    async fn insert_worker_node(db: &sea_orm::DatabaseConnection, name: &str) -> i32 {
        use sea_orm::ConnectionTrait;
        db.query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
             labels, capacity, compute_cidr) VALUES ($1, $2, 'http://127.0.0.1:9', \
             '10.0.0.4', 'worker', 'active', '{}', '{}', '10.0.4.0/24') RETURNING id",
            [name.into(), format!("{name}-hash").into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap()
    }

    /// A worker standalone postgres service stored on `ip`, for Docker DB
    /// tests.
    #[cfg(feature = "docker-tests")]
    fn worker_service(
        manager: &ExternalServiceManager,
        node_id: i32,
        name: &str,
        topology: &str,
        ip: &str,
    ) -> external_services::ActiveModel {
        let parameters: HashMap<String, serde_json::Value> = HashMap::from([
            (
                "container_name".to_string(),
                format!("postgres-{name}").into(),
            ),
            ("port".to_string(), "5432".into()),
            (COMPUTE_IP.to_string(), ip.into()),
        ]);
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set(topology.to_string()),
            node_id: Set(Some(node_id)),
            config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
            ..Default::default()
        }
    }

    /// A new cluster member never gets an address one of its own cluster's
    /// members is recorded on: the cluster's role records may still name
    /// it after that member's container is gone.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_cluster_member_create_reserves_its_own_clusters_member_addresses() {
        use crate::services::test_support::*;
        use sea_orm::ActiveModelTrait;
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node_id = insert_worker_node(db.as_ref(), "cluster-hint-node").await;
        let cluster = worker_service(&manager, node_id, "pgcluster", "cluster", "10.0.4.20")
            .insert(db.as_ref())
            .await
            .unwrap();
        temps_entities::service_members::ActiveModel {
            service_id: Set(cluster.id),
            node_id: Set(Some(node_id)),
            role: Set("primary".to_string()),
            container_name: Set("pgcluster-0".to_string()),
            compute_ip: Set(Some("10.0.4.5".to_string())),
            status: Set("running".to_string()),
            ordinal: Set(0),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let hint = manager
            .cluster_member_overlay_hint(cluster.id, node_id)
            .await
            .unwrap();
        assert_eq!(hint.preferred, None);
        assert!(
            hint.reserved.contains(&"10.0.4.5".parse().unwrap()),
            "{hint:?}"
        );
    }

    /// A publish that set out with an address older than the one stored
    /// since writes the stored one, and waits for a publish holding the
    /// service's record lock instead of interleaving with it.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_publish_that_raced_a_newer_store_writes_the_newer_address() {
        use crate::services::test_support::*;
        use sea_orm::ActiveModelTrait;
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node_id = insert_worker_node(db.as_ref(), "record-lock-node").await;
        let service = worker_service(&manager, node_id, "racedb", "standalone", "10.0.4.254")
            .insert(db.as_ref())
            .await
            .unwrap();
        let record_ips = || {
            let manager = manager.clone();
            async move {
                manager
                    .dns_registry
                    .list_by_owner(
                        temps_dns::InternalOwnerKind::ServiceRole,
                        i64::from(service.id),
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|r| r.target_ip)
                    .collect::<Vec<_>>()
            }
        };

        // A heartbeat stored .252; a publish that read .254 before it runs
        // now, and writes .252.
        manager
            .store_compute_ip_if(service.id, None, "10.0.4.252")
            .await
            .unwrap();
        let published = manager
            .publish_standalone_service_record_at(service.id, Some("10.0.4.254"))
            .await
            .unwrap()
            .expect("record published");
        assert_eq!(published.1, "10.0.4.252");
        let ips = record_ips().await;
        assert!(
            !ips.is_empty() && ips.iter().all(|ip| ip == "10.0.4.252"),
            "{ips:?}"
        );

        // While another publish holds the lock, this one waits for it.
        let (held, _) = manager.lock_worker_record(service.id).await.unwrap();
        let waiting = tokio::spawn({
            let manager = manager.clone();
            async move {
                manager
                    .publish_standalone_service_record_at(service.id, Some("10.0.4.252"))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "waits for the record lock");
        held.commit().await.unwrap();
        waiting.await.unwrap().unwrap().expect("record published");
    }

    /// Each move is handed off as soon as its record is written, before
    /// the rest of the report is followed: a follow cut short after a move
    /// still raises that move's alarm.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_move_is_handed_off_before_the_rest_is_followed() {
        use crate::services::test_support::*;
        use sea_orm::ActiveModelTrait;
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node_id = insert_worker_node(db.as_ref(), "hand-off-node").await;
        for (name, ip) in [("firstdb", "10.0.4.254"), ("seconddb", "10.0.4.253")] {
            let service = worker_service(&manager, node_id, name, "standalone", ip)
                .insert(db.as_ref())
                .await
                .unwrap();
            manager
                .register_standalone_service_dns(service.id)
                .await
                .unwrap()
                .expect("record published");
        }
        let observed = [
            (
                "postgres-firstdb".to_string(),
                "10.0.4.252".parse().unwrap(),
            ),
            (
                "postgres-seconddb".to_string(),
                "10.0.4.251".parse().unwrap(),
            ),
        ];
        let handed = std::sync::Mutex::new(Vec::new());
        let first_moved = tokio::sync::Notify::new();
        let on_moved = |drift: &ServiceAddressDrift| {
            handed.lock().unwrap().push(drift.clone());
            first_moved.notify_one();
        };
        // Cut the follow short as soon as the first move is handed off.
        tokio::select! {
            biased;
            () = first_moved.notified() => {}
            _ = manager.follow_standalone_service_addresses(node_id, &observed, &on_moved) => {
                panic!("the follow ran to its end before the first move was handed off")
            }
        }
        let handed = handed.lock().unwrap().clone();
        assert_eq!(handed.len(), 1, "{handed:?}");
    }

    /// Every write of a worker service's address goes through the node's
    /// overlay subnet: a heartbeat move to an address outside it, a store
    /// (the sweep's and the live lookup's), and a publish of an address
    /// stored before the node's subnet was reallocated are all refused,
    /// leaving the stored address and the record as they were.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn addresses_outside_the_nodes_subnet_are_never_stored_or_published() {
        use crate::services::test_support::*;
        use sea_orm::{ActiveModelTrait, ConnectionTrait};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node_id = insert_worker_node(db.as_ref(), "subnet-check-node").await;
        let service = worker_service(&manager, node_id, "fencedb", "standalone", "10.0.4.254")
            .insert(db.as_ref())
            .await
            .unwrap();
        manager
            .register_standalone_service_dns(service.id)
            .await
            .unwrap()
            .expect("record published");
        let stored = || {
            let manager = manager.clone();
            async move { stored_compute_ip(&manager.get_service_parameters(service.id).await.unwrap()) }
        };
        let record_ips = || {
            let manager = manager.clone();
            async move {
                manager
                    .dns_registry
                    .list_by_owner(
                        temps_dns::InternalOwnerKind::ServiceRole,
                        i64::from(service.id),
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|r| r.target_ip)
                    .collect::<Vec<_>>()
            }
        };

        // Heartbeat follow.
        let observed = [("postgres-fencedb".to_string(), "10.0.9.9".parse().unwrap())];
        let moved = manager
            .follow_standalone_service_addresses(node_id, &observed, &|_| {})
            .await
            .unwrap();
        assert!(moved.is_empty(), "{moved:?}");
        // A store, conditional (the live lookup's) or not.
        assert_eq!(
            manager
                .store_compute_ip_if(service.id, None, "10.0.9.9")
                .await
                .unwrap()
                .as_deref(),
            Some("10.0.4.254")
        );
        assert_eq!(
            manager
                .store_compute_ip_if(service.id, Some(Some("10.0.4.254")), "10.0.9.9")
                .await
                .unwrap()
                .as_deref(),
            Some("10.0.4.254")
        );
        assert_eq!(stored().await.as_deref(), Some("10.0.4.254"));
        assert_eq!(record_ips().await, vec!["10.0.4.254".to_string()]);

        // The node's subnet is reallocated: the address stored before is no
        // longer published.
        db.execute_unprepared(&format!(
            "UPDATE nodes SET compute_cidr = '10.0.7.0/24' WHERE id = {node_id}"
        ))
        .await
        .unwrap();
        assert_eq!(
            manager
                .publish_standalone_service_record_at(service.id, Some("10.0.4.254"))
                .await
                .unwrap(),
            None
        );
        assert_eq!(record_ips().await, vec!["10.0.4.254".to_string()]);
    }

    /// The live lookup trusts only the service's own container: one
    /// answering to the legacy bare name is not asked (the status call
    /// cannot tell it is this service's), and an answer outside the node's
    /// subnet is not stored. A canonical container inside it is.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn the_live_lookup_trusts_only_the_services_own_container_inside_the_subnet() {
        use crate::services::test_support::*;
        use axum::{extract::Path, routing::get, Json, Router};
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        // A foreign container runs as `orders`; `postgres-orders` is absent.
        let app = Router::new().route(
            "/agent/services/{name}/status",
            get(|Path(name): Path<String>| async move {
                let address = match name.as_str() {
                    "orders" => Some("10.0.4.9"),
                    "postgres-outdb" => Some("10.0.9.9"),
                    "postgres-gooddb" => Some("10.0.4.7"),
                    _ => None,
                };
                Json(serde_json::json!({
                    "success": true,
                    "data": {
                        "container_name": name,
                        "container_id": address.map(|_| format!("id-{name}")),
                        "running": address.is_some(),
                        "health": null,
                        "compute_ip": address,
                    },
                    "error": null,
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_port = listener.local_addr().unwrap().port();
        let agent = tokio::spawn(async move { axum::serve(listener, app).await });
        let token = manager
            .encryption_service
            .encrypt_string("agent-token")
            .unwrap();
        let node_id: i32 = db
            .query_one(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO nodes (name, token_hash, token_encrypted, address, \
                 private_address, role, status, labels, capacity, compute_cidr) VALUES \
                 ('live-lookup-node', 'live-lookup-hash', $1, $2, '10.0.0.5', 'worker', \
                 'active', '{}', '{}', '10.0.4.0/24') RETURNING id",
                [
                    token.into(),
                    format!("http://127.0.0.1:{agent_port}").into(),
                ],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap();
        let insert = |name: &str, parameters: HashMap<String, serde_json::Value>| {
            external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("running".to_string()),
                topology: Set("standalone".to_string()),
                node_id: Set(Some(node_id)),
                config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
                ..Default::default()
            }
        };
        let orders = insert(
            "orders",
            HashMap::from([
                ("port".to_string(), "5432".into()),
                (COMPUTE_IP.to_string(), "10.0.4.254".into()),
            ]),
        )
        .insert(db.as_ref())
        .await
        .unwrap();
        let stored_on = |name: &str, ip: &str| {
            HashMap::from([
                (
                    "container_name".to_string(),
                    serde_json::Value::from(format!("postgres-{name}")),
                ),
                ("port".to_string(), "5432".into()),
                (COMPUTE_IP.to_string(), ip.into()),
            ])
        };
        let outdb = insert("outdb", stored_on("outdb", "10.0.4.253"))
            .insert(db.as_ref())
            .await
            .unwrap();
        let gooddb = insert("gooddb", stored_on("gooddb", "10.0.4.252"))
            .insert(db.as_ref())
            .await
            .unwrap();

        for (service, expected) in [
            (&orders, "10.0.4.254"),
            (&outdb, "10.0.4.253"),
            (&gooddb, "10.0.4.7"),
        ] {
            manager
                .register_standalone_service_dns(service.id)
                .await
                .unwrap()
                .expect("record published");
            let stored =
                stored_compute_ip(&manager.get_service_parameters(service.id).await.unwrap());
            assert_eq!(stored.as_deref(), Some(expected), "{}", service.name);
            let records = manager
                .dns_registry
                .list_by_owner(
                    temps_dns::InternalOwnerKind::ServiceRole,
                    i64::from(service.id),
                )
                .await
                .unwrap();
            assert!(
                !records.is_empty()
                    && records
                        .iter()
                        .all(|r| r.target_ip.as_deref() == Some(expected)),
                "{}: {records:?}",
                service.name
            );
        }
        agent.abort();
    }

    /// With a one-connection pool, a worker record is still published: the
    /// record lock and the write share one connection.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_worker_record_is_published_on_a_one_connection_pool() {
        use crate::services::test_support::*;
        use sea_orm::ActiveModelTrait;
        let (manager, test_db) = setup_test_manager_or_skip!();
        let node_id = insert_worker_node(test_db.db.as_ref(), "one-connection-node").await;
        let service = worker_service(&manager, node_id, "tinydb", "standalone", "10.0.4.254")
            .insert(test_db.db.as_ref())
            .await
            .unwrap();
        let mut options = sea_orm::ConnectOptions::new(test_db.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(Duration::from_secs(5));
        let single = Arc::new(sea_orm::Database::connect(options).await.unwrap());
        let docker = Arc::new(bollard::Docker::connect_with_local_defaults().unwrap());
        let small = ExternalServiceManager::new(
            single.clone(),
            manager.encryption_service.clone(),
            docker,
            Arc::new(temps_dns::DnsRegistry::new(single)),
        );
        let published = tokio::time::timeout(
            Duration::from_secs(20),
            small.publish_standalone_service_record_at(service.id, Some("10.0.4.254")),
        )
        .await
        .expect("never waits for a second connection")
        .expect("published");
        assert_eq!(published.map(|(_, ip)| ip).as_deref(), Some("10.0.4.254"));
    }

    /// A node whose agent API accepts connections but never answers (its
    /// heartbeats still arrive) gets its records moved and republished
    /// within the heartbeat's budget, on the reported address: following
    /// never waits on the agent.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_heartbeat_repairs_records_when_the_agent_api_never_answers() {
        use crate::services::test_support::*;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        // Accepts every connection and never writes a byte back.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_port = listener.local_addr().unwrap().port();
        let silent_agent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        // With a token, so the lookup really dials the agent and waits.
        let token = manager
            .encryption_service
            .encrypt_string("agent-token")
            .unwrap();
        let node_id: i32 = db
            .query_one(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO nodes (name, token_hash, token_encrypted, address, \
                 private_address, role, status, labels, capacity, compute_cidr) VALUES \
                 ('silent-agent-node', 'silent-agent-hash', $1, $2, '10.0.0.2', 'worker', \
                 'active', '{}', '{}', '10.0.4.0/24') RETURNING id",
                [
                    token.into(),
                    format!("http://127.0.0.1:{agent_port}").into(),
                ],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap();
        let parameters: HashMap<String, serde_json::Value> = HashMap::from([
            ("container_name".to_string(), "postgres-quietdb".into()),
            ("port".to_string(), "5432".into()),
            (COMPUTE_IP.to_string(), "10.0.4.254".into()),
        ]);
        let service = external_services::ActiveModel {
            name: Set("quietdb".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            node_id: Set(Some(node_id)),
            config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        // Published on the stored .254 (the live lookup gives up on the
        // silent agent and falls back).
        manager
            .register_standalone_service_dns(service.id)
            .await
            .unwrap()
            .expect("record published");
        let record_ips = || {
            let manager = manager.clone();
            async move {
                manager
                    .dns_registry
                    .list_by_owner(
                        temps_dns::InternalOwnerKind::ServiceRole,
                        i64::from(service.id),
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|r| r.target_ip)
                    .collect::<Vec<_>>()
            }
        };
        // The heartbeat path's budget (`STANDALONE_FOLLOW_BUDGET` in
        // temps-nodes).
        let budget = Duration::from_secs(3);

        // The container was recreated on .252.
        let observed = [(
            "postgres-quietdb".to_string(),
            "10.0.4.252".parse().unwrap(),
        )];
        let moved = tokio::time::timeout(
            budget,
            manager.follow_standalone_service_addresses(node_id, &observed, &|_| {}),
        )
        .await
        .expect("following never waits on the silent agent")
        .unwrap();
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert_eq!(moved[0].actual, "10.0.4.252".parse::<IpAddr>().unwrap());
        let ips = record_ips().await;
        assert!(
            !ips.is_empty() && ips.iter().all(|ip| ip == "10.0.4.252"),
            "{ips:?}"
        );

        // A record lost after the address was stored is republished from
        // the next report, also without waiting on the agent.
        manager
            .dns_registry
            .delete_by_owner(
                temps_dns::InternalOwnerKind::ServiceRole,
                i64::from(service.id),
            )
            .await
            .unwrap();
        let moved = tokio::time::timeout(
            budget,
            manager.follow_standalone_service_addresses(node_id, &observed, &|_| {}),
        )
        .await
        .expect("republishing never waits on the silent agent")
        .unwrap();
        assert!(moved.is_empty(), "{moved:?}");
        let ips = record_ips().await;
        assert!(
            !ips.is_empty() && ips.iter().all(|ip| ip == "10.0.4.252"),
            "{ips:?}"
        );
        silent_agent.abort();
    }

    /// The reported failure end to end on a real database: a worker's
    /// database was recreated on another overlay address while its stored
    /// address and record kept the old one. The node's next heartbeat moves
    /// both, and leaves the service on the old address's new holder alone.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_heartbeat_moves_a_recreated_worker_services_record_and_address() {
        use crate::services::test_support::*;
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        // An agent address nothing listens on: the live lookup falls back.
        let node_id: i32 = db
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
                 labels, capacity, compute_cidr) VALUES ('addr-follow-node', \
                 'addr-follow-hash', 'http://127.0.0.1:9', '10.0.0.1', 'worker', 'active', \
                 '{}', '{}', '10.0.4.0/24') RETURNING id"
                    .to_string(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap();
        let insert = |name: &str, ip: &str| {
            let parameters: HashMap<String, serde_json::Value> = HashMap::from([
                (
                    "container_name".to_string(),
                    format!("postgres-{name}").into(),
                ),
                ("port".to_string(), "5432".into()),
                (COMPUTE_IP.to_string(), ip.into()),
            ]);
            external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("running".to_string()),
                topology: Set("standalone".to_string()),
                node_id: Set(Some(node_id)),
                config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
                ..Default::default()
            }
        };
        let appdb = insert("appdb", "10.0.4.254")
            .insert(db.as_ref())
            .await
            .unwrap();
        let other = insert("otherdb", "10.0.4.253")
            .insert(db.as_ref())
            .await
            .unwrap();
        for service in [&appdb, &other] {
            manager
                .register_standalone_service_dns(service.id)
                .await
                .unwrap()
                .expect("record published");
        }

        // appdb's container was recreated on .252.
        let observed = [
            ("postgres-appdb".to_string(), "10.0.4.252".parse().unwrap()),
            (
                "postgres-otherdb".to_string(),
                "10.0.4.253".parse().unwrap(),
            ),
        ];
        let moved = manager
            .follow_standalone_service_addresses(node_id, &observed, &|_| {})
            .await
            .unwrap();
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert_eq!(moved[0].service_id, appdb.id);
        assert_eq!(moved[0].recorded.as_deref(), Some("10.0.4.254"));
        assert_eq!(moved[0].actual, "10.0.4.252".parse::<IpAddr>().unwrap());

        let stored = stored_compute_ip(&manager.get_service_parameters(appdb.id).await.unwrap());
        assert_eq!(stored.as_deref(), Some("10.0.4.252"));
        let record_ips = |id: i32| {
            let manager = manager.clone();
            async move {
                manager
                    .dns_registry
                    .list_by_owner(temps_dns::InternalOwnerKind::ServiceRole, i64::from(id))
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|r| r.target_ip)
                    .collect::<Vec<_>>()
            }
        };
        assert!(record_ips(appdb.id)
            .await
            .iter()
            .all(|ip| ip == "10.0.4.252"));
        let other_ips = record_ips(other.id).await;
        assert!(
            !other_ips.is_empty() && other_ips.iter().all(|ip| ip == "10.0.4.253"),
            "otherdb keeps its record: {other_ips:?}"
        );

        // A new service on the node never gets appdb's address, and keeps
        // the one stored for it.
        let parameters = HashMap::from([(COMPUTE_IP.to_string(), "10.0.4.253".into())]);
        let hint = manager
            .overlay_hint_for(other.id, node_id, &parameters)
            .await
            .expect("the reserved addresses are read");
        assert_eq!(hint.preferred, Some("10.0.4.253".parse().unwrap()));
        assert!(
            hint.reserved.contains(&"10.0.4.252".parse().unwrap()),
            "{hint:?}"
        );
        assert!(
            !hint.reserved.contains(&"10.0.4.253".parse().unwrap()),
            "{hint:?}"
        );

        // Followed once: the next report changes nothing.
        let again = manager
            .follow_standalone_service_addresses(node_id, &observed, &|_| {})
            .await
            .unwrap();
        assert!(again.is_empty(), "{again:?}");

        // A record whose publish failed after its address was stored is
        // published from the next report, without reporting a move.
        manager
            .dns_registry
            .delete_by_owner(
                temps_dns::InternalOwnerKind::ServiceRole,
                i64::from(other.id),
            )
            .await
            .unwrap();
        assert!(record_ips(other.id).await.is_empty());
        let republished = manager
            .follow_standalone_service_addresses(node_id, &observed, &|_| {})
            .await
            .unwrap();
        assert!(republished.is_empty(), "{republished:?}");
        assert_eq!(record_ips(other.id).await, vec!["10.0.4.253".to_string()]);
    }
}
