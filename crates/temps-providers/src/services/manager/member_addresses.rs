// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The control plane's own cluster members follow their overlay addresses.
//!
//! A worker reports the overlay addresses of its containers in every
//! heartbeat, and the control plane moves the DNS records of its members
//! that changed address. Members on the control plane itself have no node
//! and the control plane sends no heartbeat, so nothing followed them:
//! after a control-plane reboot a member's name kept the address it had
//! before, which Docker may have handed to another project's container.
//!
//! [`ExternalServiceManager::follow_control_plane_member_addresses`] does
//! for the control plane what the heartbeat does for a worker, reading the
//! local Docker daemon directly. It also re-pins a stopped member whose fixed
//! overlay address another container took, so its next start succeeds.
//! Run every [`CONTROL_PLANE_MEMBER_FOLLOW_INTERVAL`] by the providers
//! plugin; most runs read and change nothing.

use crate::services::ExternalServiceManager;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;
use temps_entities::service_members;
use temps_network::static_address::{self, NetworkOccupancy};
use thiserror::Error;
use tracing::warn;

/// How often the control plane checks its cluster members' overlay
/// addresses. The same order as a worker's heartbeat. A check with nothing
/// to do is one indexed query, plus two local Docker reads when the control
/// plane hosts overlay members.
pub const CONTROL_PLANE_MEMBER_FOLLOW_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum MemberAddressError {
    #[error("could not list the control plane's cluster members on the overlay: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error(
        "could not read the containers on the control plane's overlay network '{network}': \
         {source}"
    )]
    Overlay {
        network: String,
        #[source]
        source: temps_network::NetworkError,
    },

    #[error("could not update the DNS records of the control plane's cluster members: {0}")]
    Registry(#[from] temps_dns::DnsRegistryError),

    #[error(
        "could not give the stopped cluster member(s) {members} a free address on the control \
         plane's overlay network '{network}', so they may fail to start; their DNS records \
         were still updated: {source}"
    )]
    Repin {
        network: String,
        members: String,
        /// Boxed: `NetworkError` is large and this is a rare path.
        #[source]
        source: Box<temps_network::NetworkError>,
    },
}

/// The members, by container name, that are stopped while another running
/// container holds their fixed overlay address.
fn members_to_repin(occupancy: &NetworkOccupancy, members: &HashSet<String>) -> Vec<String> {
    occupancy
        .attachments
        .iter()
        .filter(|a| members.contains(&a.container_name))
        .filter(|a| occupancy.pinned_address_taken(&a.container_id).is_some())
        .map(|a| a.container_name.clone())
        .collect()
}

impl ExternalServiceManager {
    /// Bring the DNS records of the cluster members on this host (the
    /// control plane) in line with the overlay addresses their containers
    /// hold, through the same registry call a worker's heartbeat makes
    /// (`DnsRegistry::follow_member_addresses` with no node).
    ///
    /// `Ok(None)` when there is nothing to follow: no local Docker, or no
    /// member here with an overlay address (single-host installs).
    pub async fn follow_control_plane_member_addresses(
        &self,
    ) -> Result<Option<temps_dns::MemberFollow>, MemberAddressError> {
        if !self.local_workloads_enabled {
            return Ok(None);
        }
        let Some(docker) = self.docker.get() else {
            return Ok(None);
        };
        let members: HashSet<String> = service_members::Entity::find()
            .select_only()
            .column(service_members::Column::ContainerName)
            .filter(service_members::Column::NodeId.is_null())
            .filter(service_members::Column::ComputeIp.is_not_null())
            .into_tuple::<String>()
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .collect();
        if members.is_empty() {
            return Ok(None);
        }

        let network = temps_network::overlay_name::current().docker_network;
        let overlay_error = |source| MemberAddressError::Overlay {
            network: network.clone(),
            source,
        };
        let occupancy = static_address::inspect_occupancy(docker, &network)
            .await
            .map_err(overlay_error)?;

        let stranded = members_to_repin(&occupancy, &members);
        let repair = if stranded.is_empty() {
            Ok(Vec::new())
        } else {
            static_address::repin_taken(docker, &network, |name| {
                stranded.iter().any(|member| member == name)
            })
            .await
            .map_err(|source| MemberAddressError::Repin {
                network: network.clone(),
                members: stranded.join(", "),
                source: Box::new(source),
            })
        };

        // Re-pinning only touches stopped containers, so the running ones
        // read above are still what is running.
        let observed: Vec<(String, IpAddr)> = occupancy
            .running_addresses()
            .into_iter()
            .map(|(name, address)| (name, IpAddr::V4(address)))
            .collect();
        follow_despite_repair(
            repair,
            self.dns_registry.follow_member_addresses(None, &observed),
        )
        .await
        .map(Some)
    }
}

/// Update the members' DNS records whatever the re-pin did, then report the
/// re-pin's outcome. A failed re-pin must not keep a stopped member's record
/// naming the container that now holds its address: the follow withdraws it
/// while the member is not running. When both fail the DNS error is
/// returned, since it is the one that leaves records wrong, and the re-pin
/// error is logged.
async fn follow_despite_repair<F>(
    repair: Result<Vec<static_address::Repinned>, MemberAddressError>,
    follow: F,
) -> Result<temps_dns::MemberFollow, MemberAddressError>
where
    F: std::future::Future<Output = Result<temps_dns::MemberFollow, temps_dns::DnsRegistryError>>,
{
    let followed = follow.await;
    let repinned = match (repair, &followed) {
        (Ok(repinned), _) => repinned,
        (Err(repair), Ok(_)) => return Err(repair),
        (Err(repair), Err(_)) => {
            warn!(error = %repair, "re-pinning the control plane's cluster members failed too");
            return Ok(followed?);
        }
    };
    for moved in repinned {
        warn!(
            container = %moved.container_name,
            previous = %moved.previous,
            holder = %moved.holder,
            address = %moved.address,
            "a stopped cluster member's overlay address is held by another container; \
             gave the member a new one so it can start"
        );
    }
    Ok(followed?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;
    use temps_network::static_address::Attachment;

    fn attachment(
        name: &str,
        running: bool,
        address: Option<&str>,
        pinned: Option<&str>,
    ) -> Attachment {
        Attachment {
            container_id: format!("{name}-0123456789abcdef"),
            container_name: name.to_string(),
            running,
            address: address.map(|a| a.parse().unwrap()),
            pinned: pinned.map(|a| a.parse().unwrap()),
        }
    }

    /// The reboot case: an application replica of another project started
    /// first and holds the monitor's fixed address. Only the member is
    /// re-pinned, never the replica, and never a member whose address is
    /// free or which is running.
    #[test]
    fn only_stopped_members_whose_address_is_held_are_repinned() {
        let occupancy = NetworkOccupancy {
            network: "overlay-test".into(),
            subnet: "10.20.30.0/24".parse().unwrap(),
            gateway: Some("10.20.30.1".parse().unwrap()),
            dynamic_range: None,
            attachments: vec![
                attachment("postgres-orders-monitor", false, None, Some("10.20.30.254")),
                attachment("app-replica", true, Some("10.20.30.254"), None),
                attachment("postgres-orders-1", false, None, Some("10.20.30.253")),
                attachment(
                    "postgres-orders-2",
                    true,
                    Some("10.20.30.252"),
                    Some("10.20.30.252"),
                ),
                attachment("unrelated-stopped", false, None, Some("10.20.30.2")),
                attachment("holder-of-unrelated", true, Some("10.20.30.2"), None),
            ],
        };
        let members = HashSet::from([
            "postgres-orders-monitor".to_string(),
            "postgres-orders-1".to_string(),
            "postgres-orders-2".to_string(),
        ]);
        assert_eq!(
            members_to_repin(&occupancy, &members),
            vec!["postgres-orders-monitor".to_string()]
        );
    }

    fn repin_failure() -> MemberAddressError {
        MemberAddressError::Repin {
            network: "overlay-test".into(),
            members: "postgres-orders-monitor".into(),
            source: Box::new(temps_network::NetworkError::NoFreeAddress {
                network: "overlay-test".into(),
                subnet: "10.20.30.0/29".parse().unwrap(),
                container: "postgres-orders-monitor".into(),
                reason: "every usable address is held or pinned".into(),
            }),
        }
    }

    /// A failed re-pin (a full subnet, a refused disconnect) must not stop
    /// the DNS update: the stopped member's record still names the address
    /// another container now holds until the follow withdraws it. The
    /// re-pin failure is reported afterwards, naming the member.
    #[tokio::test]
    async fn a_failed_repin_still_updates_the_dns_records() {
        let followed = std::sync::atomic::AtomicBool::new(false);
        let result = follow_despite_repair(Err(repin_failure()), async {
            followed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(temps_dns::MemberFollow {
                withdrawn: 1,
                ..Default::default()
            })
        })
        .await;
        assert!(
            followed.load(std::sync::atomic::Ordering::SeqCst),
            "the DNS follow ran despite the re-pin failure"
        );
        let error = result.expect_err("the re-pin failure is still reported");
        assert!(
            matches!(&error, MemberAddressError::Repin { members, .. } if members == "postgres-orders-monitor"),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("overlay-test"), "{message}");
        assert!(message.contains("were still updated"), "{message}");
    }

    /// When both fail, the DNS error is the one returned: it is what leaves
    /// records wrong.
    #[tokio::test]
    async fn when_both_fail_the_dns_error_is_returned() {
        let result = follow_despite_repair(Err(repin_failure()), async {
            Err(temps_dns::DnsRegistryError::Validation {
                message: "registry unavailable".into(),
            })
        })
        .await;
        assert!(
            matches!(result, Err(MemberAddressError::Registry(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_successful_repin_returns_what_the_follow_changed() {
        let change = temps_dns::MemberFollow {
            moved: 1,
            records_moved: 2,
            ..Default::default()
        };
        let result = follow_despite_repair(Ok(Vec::new()), async { Ok(change) }).await;
        assert_eq!(result.expect("both succeeded"), change);
    }

    /// A `--profile control-plane` server runs no containers: nothing to
    /// follow, and no query is made (the mock has no result to give).
    #[tokio::test]
    async fn a_control_plane_without_docker_follows_nothing() {
        let manager = control_plane_manager();
        assert!(manager
            .follow_control_plane_member_addresses()
            .await
            .expect("nothing to do is not an error")
            .is_none());
    }

    /// A single-host install has no member with an overlay address: one
    /// query, and Docker is never asked (this daemon is unreachable).
    #[tokio::test]
    async fn no_overlay_member_means_no_docker_call() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<service_members::Model>::new()])
                .into_connection(),
        );
        let manager = unreachable_docker_manager_with_db(db);
        assert!(manager
            .follow_control_plane_member_addresses()
            .await
            .expect("no member to follow is not an error")
            .is_none());
    }

    /// With a member to follow, an unreachable daemon is an error naming the
    /// overlay network, not a silent success.
    #[tokio::test]
    async fn an_unreachable_daemon_is_reported_with_the_network() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "container_name".to_string(),
                    sea_orm::Value::from("postgres-orders-monitor"),
                )])]])
                .into_connection(),
        );
        let manager = unreachable_docker_manager_with_db(db);
        let error = manager
            .follow_control_plane_member_addresses()
            .await
            .expect_err("Docker cannot be reached");
        let network = temps_network::overlay_name::current().docker_network;
        assert!(
            matches!(&error, MemberAddressError::Overlay { network: n, .. } if *n == network),
            "{error:?}"
        );
        assert!(error.to_string().contains(&network), "{error}");
    }
}
