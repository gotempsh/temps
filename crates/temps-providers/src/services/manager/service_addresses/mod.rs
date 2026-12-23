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
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use temps_alarms::alarm_service::{AlarmService, AlarmSeverity, AlarmType, FireAlarmRequest};
use temps_dns::{ServiceAddressDrift, ServiceAddressFollowError, ServiceAddressFollower};
use temps_entities::external_services;
use temps_service_protocol::{ObservationOrder, ObservationStamp, OverlayAddressHint};
use tracing::{debug, error, info, warn};

/// How long a publish waits for the agent to say which address the
/// container holds before it uses the stored one. A node that is down
/// answers nothing; the publish must not wait the agent client's own
/// timeout for every service of a sweep.
const LIVE_ADDRESS_TIMEOUT: Duration = Duration::from_secs(5);

/// The parameter a worker service's overlay address is stored under.
const COMPUTE_IP: &str = "compute_ip";

/// The parameter holding the [`ObservationStamp`] of the stored overlay
/// address ([`ObservationStamp::to_parameter`]): an observation the agent
/// made before it (a heartbeat report waiting in the queue, a resent one)
/// never replaces it, nor does one from an agent that does not stamp.
pub(super) const COMPUTE_IP_OBSERVED: &str = "compute_ip_observed";

/// The parameter holding when the stored overlay address was received
/// (RFC 3339), when the agent that reported it does not stamp
/// ([`ObservationOrder::Received`]). At most one of this and
/// [`COMPUTE_IP_OBSERVED`] is stored.
pub(super) const COMPUTE_IP_RECEIVED_AT: &str = "compute_ip_received_at";

/// Where the stored overlay address stands ([`ObservationOrder`]); `None`
/// when nothing was recorded with it, which any observation may replace.
fn stored_observation(parameters: &HashMap<String, serde_json::Value>) -> Option<ObservationOrder> {
    let text = |key: &str| parameters.get(key).and_then(|v| v.as_str());
    if let Some(stamp) = text(COMPUTE_IP_OBSERVED).and_then(ObservationStamp::from_parameter) {
        return Some(ObservationOrder::Stamped(stamp));
    }
    text(COMPUTE_IP_RECEIVED_AT)
        .and_then(|at| DateTime::parse_from_rfc3339(at.trim()).ok())
        .map(|at| ObservationOrder::Received(at.with_timezone(&Utc)))
}

/// Record `observed` as where the stored overlay address stands, in place
/// of what was recorded before; nothing for `None` (no address stored).
pub(super) fn record_observation(
    parameters: &mut HashMap<String, serde_json::Value>,
    observed: Option<&ObservationOrder>,
) {
    parameters.remove(COMPUTE_IP_OBSERVED);
    parameters.remove(COMPUTE_IP_RECEIVED_AT);
    match observed {
        Some(ObservationOrder::Stamped(stamp)) => parameters.insert(
            COMPUTE_IP_OBSERVED.to_string(),
            serde_json::Value::String(stamp.to_parameter()),
        ),
        Some(ObservationOrder::Received(at)) => parameters.insert(
            COMPUTE_IP_RECEIVED_AT.to_string(),
            serde_json::Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
        ),
        None => None,
    };
}

/// Keep in `proposed` (a configuration about to replace `stored` under the
/// service's row lock) the overlay address and order `stored` records, when
/// `proposed` carries an older observation of the address or none at all
/// ([`ObservationOrder::may_replace`]): a copy read before a later
/// observation was stored (a create's answer that waited, a settings save)
/// does not write its older address back. The pair is kept or replaced
/// together; every other key of `proposed` is left as it is. Returns the
/// order kept, `None` when `proposed` is written as it is.
pub(super) fn keep_later_observed_address(
    stored: &HashMap<String, serde_json::Value>,
    proposed: &mut HashMap<String, serde_json::Value>,
) -> Option<ObservationOrder> {
    let stored_order = stored_observation(stored)?;
    let proposed_order = stored_observation(proposed);
    if proposed_order
        .as_ref()
        .is_some_and(|order| order.may_replace(Some(&stored_order)))
    {
        return None;
    }
    let stored_ip = stored.get(COMPUTE_IP);
    if proposed.get(COMPUTE_IP) == stored_ip && proposed_order.as_ref() == Some(&stored_order) {
        return None;
    }
    match stored_ip {
        Some(ip) => proposed.insert(COMPUTE_IP.to_string(), ip.clone()),
        None => proposed.remove(COMPUTE_IP),
    };
    record_observation(proposed, Some(&stored_order));
    Some(stored_order)
}

/// Keep in `proposed` the overlay address and order `stored` records when
/// `proposed` carries a new address outside the overlay subnet of node
/// `node_id` (a create answered while the subnet was reallocated): every
/// stored address of a worker service is inside it. Returns the address
/// refused. Read under the service's row lock, with the node's row shared.
pub(super) async fn keep_address_inside_node_subnet<C: sea_orm::ConnectionTrait>(
    conn: &C,
    node_id: i32,
    stored: &HashMap<String, serde_json::Value>,
    proposed: &mut HashMap<String, serde_json::Value>,
) -> Result<Option<String>, sea_orm::DbErr> {
    let Some(ip) = stored_compute_ip(proposed) else {
        return Ok(None);
    };
    if stored_compute_ip(stored).as_deref() == Some(ip.as_str()) {
        return Ok(None);
    }
    let subnet = node_compute_cidr(conn, node_id).await?;
    if admitted(subnet.as_deref(), &ip) {
        return Ok(None);
    }
    match stored.get(COMPUTE_IP) {
        Some(stored_ip) => proposed.insert(COMPUTE_IP.to_string(), stored_ip.clone()),
        None => proposed.remove(COMPUTE_IP),
    };
    record_observation(proposed, stored_observation(stored).as_ref());
    Ok(Some(ip))
}

/// Take the overlay address's observation order out of `parameters`: it is
/// the control plane's own bookkeeping (merged under the row lock when the
/// configuration is saved), never shown in a service's settings nor taken
/// from a client, which could only send back a stale copy.
pub(super) fn hide_observation(parameters: &mut HashMap<String, serde_json::Value>) {
    parameters.remove(COMPUTE_IP_OBSERVED);
    parameters.remove(COMPUTE_IP_RECEIVED_AT);
}

/// [`ObservationOrder`] for a log line.
pub(super) fn describe(order: &ObservationOrder) -> String {
    match order {
        ObservationOrder::Stamped(stamp) => stamp.to_parameter(),
        ObservationOrder::Received(at) => format!("unstamped, received {}", at.to_rfc3339()),
    }
}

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

/// The address the service's DNS record named before it moved to `actual`:
/// the first published one naming another address; `None` when no record
/// did (none existed, or every record already named `actual`).
fn published_before(published: &[String], actual: IpAddr) -> Option<String> {
    published
        .iter()
        .find(|ip| ip.trim().parse::<IpAddr>().ok() != Some(actual))
        .cloned()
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
    // `FOR SHARE`: a reallocation of the node's subnet waits until the
    // address checked against it is stored or published, and the next
    // check sees the new subnet. A caller that also writes DNS records in
    // `conn` takes the registry's generation lock before this (see
    // `lock_worker_record`), as a node's removal does.
    Ok(temps_entities::nodes::Entity::find_by_id(node_id)
        .lock_shared()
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
            // The generation lock before the node row, as every DNS writer
            // and a node's removal take them: the record is published in
            // this transaction, so taking the node row first would wait on
            // a removal holding the generation lock while it waits on ours.
            temps_dns::DnsRegistry::lock_generation_in(&txn)
                .await
                .map_err(|e| match e {
                    // A lock wait that timed out reads as the service's
                    // `LockTimeout` below, as the other waits here do.
                    temps_dns::DnsRegistryError::Database(db) => ExternalServiceError::from(db),
                    other => ExternalServiceError::InternalError {
                        reason: format!(
                            "could not take the DNS generation lock to publish the record of \
                             service {service_id} on node {node_id}: {other}"
                        ),
                    },
                })?;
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
    /// legacy bare name is never trusted (nor is one in a heartbeat report,
    /// see [`Self::follow_standalone_service_addresses`]).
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
            let ip = status
                .compute_ip
                .map(|ip| ip.trim().to_string())
                .filter(|ip| ip.parse::<IpAddr>().is_ok())?;
            Some((ip, status.observed))
        };
        // No answer in time, or none valid: nothing observed, nothing
        // recorded.
        let Ok(Some((live, stamp))) = tokio::time::timeout(LIVE_ADDRESS_TIMEOUT, live).await else {
            return Ok(stored);
        };
        // From an agent that does not stamp, the answer is ordered by when
        // it arrived.
        let observed = ObservationOrder::of(stamp, Utc::now());
        if stored.as_deref() == Some(live.as_str()) {
            // A confirmation: no move, but where it stands is recorded, so
            // a heartbeat report made before it (still queued, for another
            // address) cannot move the service afterwards.
            return self
                .store_compute_ip_if(service_id, Some(stored.as_deref()), &live, &observed)
                .await;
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
            .store_compute_ip_if(service_id, Some(stored.as_deref()), &live, &observed)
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
    /// skips that check. Never over an address the agent observed after
    /// `observed` ([`ObservationOrder::may_replace`]): a heartbeat report
    /// that waited in its queue while a later observation was stored is not
    /// stored over it, and one from an agent that does not stamp (ordered by
    /// when it was received) never replaces a stamped address. `observed` is
    /// recorded with the address, also when it confirms the address already
    /// stored. Returns the address stored once it is done: `ip`, or the one
    /// found when it was not `expected` or was observed later, or when `ip`
    /// is outside the overlay subnet of the service's node (logged): every
    /// stored address of a worker service passes that check here.
    pub(super) async fn store_compute_ip_if(
        &self,
        service_id: i32,
        expected: Option<Option<&str>>,
        ip: &str,
        observed: &ObservationOrder,
    ) -> Result<Option<String>, ExternalServiceError> {
        const OPERATION: &str = "storing the overlay address of";
        let txn = begin_bounded_transaction(&self.db, service_id, OPERATION, SERVICE_LOCK_TIMEOUT)
            .await?;
        let stored = match self
            .store_compute_ip_in_transaction(service_id, expected, ip, observed, &txn)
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
        observed: &ObservationOrder,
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
        let stored_order = stored_observation(&parameters);
        if !observed.may_replace(stored_order.as_ref()) {
            if found.as_deref() != Some(ip) {
                info!(
                    service_id,
                    address = %ip,
                    observed = %describe(observed),
                    stored = ?found,
                    stored_observed = ?stored_order.as_ref().map(describe),
                    "kept the overlay address observed after this one (or stamped by the agent, \
                     over one from an agent that does not stamp)"
                );
            }
            return Ok(found);
        }
        let records_nothing =
            found.as_deref() == Some(ip) && stored_order.as_ref() == Some(observed);
        if records_nothing {
            // The same address, and no later observation of it to record.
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
        record_observation(&mut parameters, Some(observed));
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
    /// A stamped report that confirms a stored address it observed later
    /// than the stored order adds one short row write for that service (and
    /// no DNS write unless the record names another address); the agent
    /// sends addresses when they change and every 20 beats otherwise.
    /// It never calls the node's agent: a record is published on the
    /// reported address, so an agent API that does not answer cannot hold
    /// it up. The caller checks the addresses are inside the node's overlay
    /// subnet first.
    ///
    /// `on_moved` is handed each move as soon as its record is written,
    /// before the next service is followed, so a move outlives a follow cut
    /// short after it.
    ///
    /// `order` is the report's [`ObservationOrder`]: an address stored from
    /// a later observation (the agent's answer to a status call, a create)
    /// is not replaced by it, nor is a stamped address by an unstamped
    /// report.
    pub async fn follow_standalone_service_addresses(
        &self,
        node_id: i32,
        observed: &[(String, IpAddr)],
        order: &ObservationOrder,
        on_moved: &(dyn Fn(&ServiceAddressDrift) + Send + Sync),
    ) -> Result<FollowedAddresses, ExternalServiceError> {
        if observed.is_empty() {
            return Ok(FollowedAddresses::default());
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
                // Only the persisted or canonical name. A container under the
                // legacy bare name is not followed: the report says only that
                // it is Temps-managed, not that it is this service's, so such
                // a service keeps its stored address.
                Ok((container_name, stored)) => {
                    if observed.contains_key(container_name.as_str()) {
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
            return Ok(FollowedAddresses::default());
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

        let mut followed = FollowedAddresses::default();
        for (service, container_name, stored) in reported {
            let published = published.remove(&i64::from(service.id)).unwrap_or_default();
            match self
                .follow_one_standalone_address(
                    &service,
                    node_id,
                    container_name,
                    stored,
                    &published,
                    Report {
                        addresses: &observed,
                        order,
                    },
                )
                .await
            {
                Ok(Some(drift)) => {
                    on_moved(&drift);
                    followed.moved.push(drift);
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(
                        service_id = service.id,
                        service_name = %service.name,
                        node_id,
                        %error,
                        "could not follow a managed service's overlay address; the report is \
                         followed again when resent"
                    );
                    followed.failed.push(service.id);
                }
            }
        }
        Ok(followed)
    }

    /// The container name of worker service `service` (the persisted one,
    /// else the canonical one) and its stored overlay address and order,
    /// from the row already read.
    fn container_and_stored_address(
        &self,
        service: &external_services::Model,
    ) -> Result<(String, StoredAddress), ExternalServiceError> {
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let parameters = self.parameters_of(service)?;
        let (container_name, _legacy) = super::remote::expected_remote_container_name(
            service.id,
            &service.name,
            service_type,
            &parameters,
        )?;
        Ok((
            container_name,
            StoredAddress {
                address: stored_compute_ip(&parameters),
                order: stored_observation(&parameters),
            },
        ))
    }

    async fn follow_one_standalone_address(
        &self,
        service: &external_services::Model,
        node_id: i32,
        container_name: String,
        stored: StoredAddress,
        published: &[String],
        report: Report<'_>,
    ) -> Result<Option<ServiceAddressDrift>, ExternalServiceError> {
        let StoredAddress {
            address: stored,
            order: stored_order,
        } = stored;
        // Whether this report is a stamped observation later than the order
        // stored with the address: one that confirms the stored address
        // records it (below), so an answer the agent gave before it (a
        // status call whose reply is still on its way, naming another
        // address) does not move the service afterwards. Nothing is written
        // when the row read shows nothing later to record, nor for an
        // unstamped report: an answer received after it is newer anyway.
        let later = report.order.stamp().is_some()
            && report.order.may_replace(stored_order.as_ref())
            && stored_order.as_ref() != Some(report.order);
        let held = report.addresses.get(container_name.as_str()).copied();
        if let Some(stored_ip) = stored.as_deref().filter(|_| later) {
            if held.is_some_and(|held| stored_ip.parse::<IpAddr>().ok() == Some(held)) {
                // The same checks as a move (not older than the stored
                // order, inside the node's subnet, still the stored address,
                // all under the row lock), then the record is repaired below
                // if it names another address, or left as it is.
                self.store_compute_ip_if(
                    service.id,
                    Some(Some(stored_ip)),
                    stored_ip,
                    report.order,
                )
                .await?;
            }
        }
        let Some(actual) = drifted_address(
            &container_name,
            stored.as_deref(),
            published,
            report.addresses,
        ) else {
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
                .store_compute_ip_if(service.id, None, &actual_text, report.order)
                .await?;
            if now.as_deref() != Some(actual_text.as_str()) {
                // Refused (outside the node's subnet, or an address observed
                // after this report is stored; logged): nothing moved.
                return Ok(None);
            }
        }
        // Published on the address the heartbeat reported, without asking the
        // agent again: the heartbeat is its answer, and an agent API that
        // does not answer must not hold the follow up. A report older than an
        // address stored since (a recreate, an agent's answer) stored nothing
        // above, and returned already.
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
            published_before: published_before(published, actual),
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

/// What following one heartbeat's report did: the services moved (each
/// already handed to `on_moved`), and those that could not be followed (a
/// store or a record write failed; logged), which a resend retries.
#[derive(Debug, Default)]
pub struct FollowedAddresses {
    pub moved: Vec<ServiceAddressDrift>,
    pub failed: Vec<i32>,
}

/// A worker service's stored overlay address and where it stands, from the
/// row read.
struct StoredAddress {
    address: Option<String>,
    order: Option<ObservationOrder>,
}

/// A heartbeat's report being followed: container name → address, and
/// where it stands ([`ObservationOrder`]).
#[derive(Clone, Copy)]
struct Report<'a> {
    addresses: &'a HashMap<&'a str, IpAddr>,
    order: &'a ObservationOrder,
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
        let held = format!(
            "The container '{}' of service '{}' on node {} holds {} on the workload overlay",
            drift.container_name, drift.service_name, drift.node_id, drift.actual
        );
        let message = match drift.published_before.as_deref() {
            Some(before) => format!(
                "{held}, but its record named {before}. Until the record was moved, \
                 connections to the service's internal name reached whatever held {before}. \
                 The record now names {}.",
                drift.actual
            ),
            None => format!(
                "{held}, but its stored address was {}. No internal DNS record named another \
                 address; the stored address and record now name {}.",
                drift.recorded.as_deref().unwrap_or("not set"),
                drift.actual
            ),
        };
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
            message,
            metadata: Some(serde_json::json!({
                "node_id": drift.node_id,
                "service_name": drift.service_name,
                "container_name": drift.container_name,
                "recorded": drift.recorded,
                "published_before": drift.published_before,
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
        order: &ObservationOrder,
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
        let followed = self
            .manager
            .follow_standalone_service_addresses(node_id, observed, order, &raise)
            .await
            .map_err(|error| ServiceAddressFollowError::List {
                node_id,
                reason: error.to_string(),
            })?;
        if !followed.failed.is_empty() {
            return Err(ServiceAddressFollowError::Incomplete {
                node_id,
                failed: followed.failed,
                moved: followed.moved.len(),
            });
        }
        Ok(followed.moved)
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
