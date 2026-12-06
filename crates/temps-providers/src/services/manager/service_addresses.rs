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
//!   record and stored address of a service whose container moved
//!   ([`ExternalServiceManager::follow_standalone_service_addresses`]), and
//!   [`StandaloneAddressFollower`] logs and alarms each move.

use crate::services::*;
use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};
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

fn stored_compute_ip(parameters: &HashMap<String, serde_json::Value>) -> Option<String> {
    parameters
        .get(COMPUTE_IP)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|ip| !ip.is_empty())
        .map(str::to_string)
}

impl ExternalServiceManager {
    /// How the agent should pick the overlay address of service
    /// `service_id`'s new container on `node_id`: keep the address stored
    /// for it, and never take one another record on that node names.
    /// `None` when the registry cannot be read: the agent then picks the
    /// highest free address, as an older control plane would have it.
    pub(super) async fn overlay_hint_for(
        &self,
        service_id: i32,
        node_id: i32,
        parameters: &HashMap<String, serde_json::Value>,
    ) -> Option<OverlayAddressHint> {
        let preferred = stored_compute_ip(parameters).and_then(|ip| ip.parse::<Ipv4Addr>().ok());
        match self
            .dns_registry
            .addresses_named_on_host(
                Some(node_id),
                (
                    temps_dns::InternalOwnerKind::ServiceRole,
                    i64::from(service_id),
                ),
            )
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
                Some(hint)
            }
            Err(error) => {
                warn!(
                    service_id,
                    node_id,
                    %error,
                    "could not read which overlay addresses records on the node name; the \
                     agent picks the container's address without them"
                );
                preferred.map(|preferred| OverlayAddressHint::new(Some(preferred), []))
            }
        }
    }

    /// The overlay address the container of worker service `service_id`
    /// holds now, asked of its node's agent, stored as the service's
    /// `compute_ip` when it moved. Falls back to the stored address when the
    /// agent does not answer in time, does not report one (an older agent,
    /// a stopped container) or the node is unknown.
    pub(super) async fn live_remote_compute_ip(
        &self,
        service_id: i32,
        node_id: i32,
        container_name: &str,
        stored: Option<String>,
    ) -> Option<String> {
        let live = async {
            let client = self.get_remote_client(node_id).await.ok()?;
            let status = client.service_status(container_name).await.ok()?;
            status
                .compute_ip
                .map(|ip| ip.trim().to_string())
                .filter(|ip| ip.parse::<IpAddr>().is_ok())
        };
        let Ok(Some(live)) = tokio::time::timeout(LIVE_ADDRESS_TIMEOUT, live).await else {
            return stored;
        };
        if stored.as_deref() == Some(live.as_str()) {
            return stored;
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
        if let Err(error) = self.store_compute_ip(service_id, &live).await {
            warn!(
                service_id,
                node_id,
                %error,
                "could not store the managed service's new overlay address; its record is \
                 still published on it"
            );
        }
        Some(live)
    }

    /// Store `ip` as the overlay address of service `service_id`.
    async fn store_compute_ip(
        &self,
        service_id: i32,
        ip: &str,
    ) -> Result<(), ExternalServiceError> {
        let mut parameters = self.get_service_parameters(service_id).await?;
        parameters.insert(
            COMPUTE_IP.to_string(),
            serde_json::Value::String(ip.to_string()),
        );
        let encrypted = self.encrypt_parameters(&parameters)?;
        let service = self.get_service(service_id).await?;
        let mut update: external_services::ActiveModel = service.into();
        update.config = Set(Some(encrypted));
        update.updated_at = Set(Utc::now());
        self.persist_service_config(service_id, update).await?;
        Ok(())
    }

    /// Move the stored address and record of every standalone service on
    /// `node_id` whose container holds another overlay address than they
    /// name, from a heartbeat's report (`observed`: container name →
    /// address of every running managed container on the node). Returns
    /// the services moved. A service that cannot be read or republished is
    /// logged and the others still go ahead.
    pub async fn follow_standalone_service_addresses(
        &self,
        node_id: i32,
        observed: &[(String, IpAddr)],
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
        let mut moved = Vec::new();
        for service in services {
            match self
                .follow_one_standalone_address(&service, node_id, &observed)
                .await
            {
                Ok(Some(drift)) => moved.push(drift),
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

    async fn follow_one_standalone_address(
        &self,
        service: &external_services::Model,
        node_id: i32,
        observed: &HashMap<&str, IpAddr>,
    ) -> Result<Option<ServiceAddressDrift>, ExternalServiceError> {
        let (container_name, _, _) = self.get_service_effective_address(service.id).await?;
        if !observed.contains_key(container_name.as_str()) {
            return Ok(None);
        }
        let parameters = self.get_service_parameters(service.id).await?;
        let stored = stored_compute_ip(&parameters);
        let published: Vec<String> = self
            .dns_registry
            .list_by_owner(
                temps_dns::InternalOwnerKind::ServiceRole,
                i64::from(service.id),
            )
            .await
            .map_err(|e| ExternalServiceError::InternalError {
                reason: format!(
                    "could not read the DNS records of service {} ('{}'): {e}",
                    service.id, service.name
                ),
            })?
            .into_iter()
            .filter(|record| record.record_type == "A" || record.record_type == "AAAA")
            .filter_map(|record| record.target_ip)
            .collect();
        let Some(actual) =
            drifted_address(&container_name, stored.as_deref(), &published, observed)
        else {
            return Ok(None);
        };
        if stored.as_deref() != Some(actual.to_string().as_str()) {
            self.store_compute_ip(service.id, &actual.to_string())
                .await?;
        }
        self.register_standalone_service_dns(service.id).await?;
        let drift = ServiceAddressDrift {
            service_id: service.id,
            service_name: service.name.clone(),
            node_id,
            container_name,
            recorded: stored.or_else(|| published.first().cloned()),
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
        let moved = self
            .manager
            .follow_standalone_service_addresses(node_id, observed)
            .await
            .map_err(|error| ServiceAddressFollowError::List {
                node_id,
                reason: error.to_string(),
            })?;
        let Some(alarms) = self.alarms.as_ref() else {
            return Ok(moved);
        };
        for drift in &moved {
            match alarms.fire_alarm(Self::alarm_for(drift)).await {
                Ok(Some(alarm_id)) => info!(
                    alarm_id,
                    service_id = drift.service_id,
                    node_id,
                    "raised a service address drift alarm"
                ),
                Ok(None) => debug!(
                    service_id = drift.service_id,
                    "service address drift alarm suppressed by cooldown"
                ),
                Err(error) => error!(
                    service_id = drift.service_id,
                    node_id,
                    %error,
                    "could not raise a service address drift alarm; the record was still moved"
                ),
            }
        }
        Ok(moved)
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
                 labels, capacity) VALUES ('addr-follow-node', 'addr-follow-hash', \
                 'http://127.0.0.1:9', '10.0.0.1', 'worker', 'active', '{}', '{}') \
                 RETURNING id"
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
            .follow_standalone_service_addresses(node_id, &observed)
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
        assert!(record_ips(other.id)
            .await
            .iter()
            .all(|ip| ip == "10.0.4.253"));

        // A new service on the node never gets appdb's address, and keeps
        // the one stored for it.
        let parameters = HashMap::from([(COMPUTE_IP.to_string(), "10.0.4.253".into())]);
        let hint = manager
            .overlay_hint_for(other.id, node_id, &parameters)
            .await
            .unwrap();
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
            .follow_standalone_service_addresses(node_id, &observed)
            .await
            .unwrap();
        assert!(again.is_empty(), "{again:?}");
    }
}
