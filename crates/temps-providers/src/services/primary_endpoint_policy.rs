// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The control plane's PostgreSQL HA primary endpoints step aside while it
//! enforces network policy: a connection its forwarder opens from the host
//! would bypass the policy of the app that opened it. Workers are told the
//! same by the node API, from their own mode.
//!
//! Load: one single-row read every [`POLICY_CHECK_INTERVAL`].

use std::sync::Arc;
use std::time::Duration;

use sea_orm::{DatabaseConnection, DbErr, EntityTrait};
use temps_entities::control_plane_node_settings;
use temps_network::primary_endpoint::PrimaryEndpointTable;
use tracing::{info, warn};

/// How often the control plane re-reads its own network policy mode.
pub(crate) const POLICY_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// The control plane's row in `control_plane_node_settings`.
const CONTROL_PLANE_SETTINGS_ID: i16 = 0;

/// `network_policy_mode` of a node whose packet filter applies the policy
/// (`NodeMode::Enforce` in `temps-workload-netpol`).
const ENFORCE: &str = "enforce";

/// Whether the control plane enforces network policy now. No settings row
/// reads as the default mode, which does not.
pub(crate) async fn control_plane_enforces_network_policy(
    db: &DatabaseConnection,
) -> Result<bool, DbErr> {
    Ok(
        control_plane_node_settings::Entity::find_by_id(CONTROL_PLANE_SETTINGS_ID)
            .one(db)
            .await?
            .is_some_and(|settings| settings.network_policy_mode == ENFORCE),
    )
}

/// Apply the control plane's mode to `table` now, then follow it every
/// [`POLICY_CHECK_INTERVAL`]. A read that fails keeps the last mode.
pub(crate) async fn follow_control_plane_policy(
    db: Arc<DatabaseConnection>,
    table: Arc<PrimaryEndpointTable>,
) {
    let apply = |enforced: bool| table.set_control_plane_policy_enforced(enforced);
    let mut last = match control_plane_enforces_network_policy(&db).await {
        Ok(enforced) => {
            apply(enforced);
            Some(enforced)
        }
        Err(error) => {
            // Until the mode is known, serve nothing: a bypass is worse than
            // apps keeping the members' addresses.
            warn!(error = %error, "Could not read the control plane's network policy mode; its PostgreSQL HA primary endpoints wait for it");
            apply(true);
            None
        }
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(POLICY_CHECK_INTERVAL).await;
            match control_plane_enforces_network_policy(&db).await {
                Ok(enforced) => {
                    if last != Some(enforced) {
                        info!(
                            enforced,
                            "The control plane's network policy mode changed; its PostgreSQL HA \
                             primary endpoints follow"
                        );
                    }
                    table.set_control_plane_policy_enforced(enforced);
                    last = Some(enforced);
                }
                Err(error) => warn!(
                    error = %error,
                    "Could not read the control plane's network policy mode; its PostgreSQL HA \
                     primary endpoints keep the last one"
                ),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_network::primary_endpoint::{ClusterPrimary, Upstream};

    fn settings(mode: &str) -> control_plane_node_settings::Model {
        control_plane_node_settings::Model {
            id: CONTROL_PLANE_SETTINGS_ID,
            network_policy_mode: mode.to_string(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn db(rows: Vec<control_plane_node_settings::Model>) -> DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([rows])
            .into_connection()
    }

    #[tokio::test]
    async fn only_the_enforce_mode_enforces() {
        assert!(
            control_plane_enforces_network_policy(&db(vec![settings("enforce")]))
                .await
                .unwrap()
        );
        for mode in ["legacy", "off", "shadow"] {
            assert!(
                !control_plane_enforces_network_policy(&db(vec![settings(mode)]))
                    .await
                    .unwrap()
            );
        }
        assert!(!control_plane_enforces_network_policy(&db(Vec::new()))
            .await
            .unwrap());
    }

    /// While the control plane enforces policy its forwarder is given no
    /// endpoints (every listener and connection closes), and apps it runs
    /// keep the members' addresses.
    #[tokio::test]
    async fn an_enforcing_control_plane_serves_no_endpoints() {
        let table = Arc::new(PrimaryEndpointTable::new());
        table.set(
            7,
            ClusterPrimary {
                listen_port: 6040,
                control_plane: Some(Upstream {
                    member: "orders-node-1".into(),
                    host: "127.0.0.1".into(),
                    port: 6041,
                }),
                workers: None,
            },
        );
        let slot = temps_network::primary_endpoint::NodeEndpointSlot::new();
        slot.publish(temps_network::primary_endpoint::EndpointState::Served(
            "172.18.0.1".parse().unwrap(),
        ));
        slot.set_listening([6040]);
        table.serve_control_plane(slot);
        let forwarder = table.control_plane();
        assert_eq!(forwarder.borrow().len(), 1);
        assert!(table.served_everywhere(&[], 6040));

        follow_control_plane_policy(Arc::new(db(vec![settings("enforce")])), table.clone()).await;
        assert!(forwarder.borrow().is_empty());
        assert!(!table.served_everywhere(&[], 6040));

        table.set_control_plane_policy_enforced(false);
        assert_eq!(forwarder.borrow().len(), 1);
        assert!(table.served_everywhere(&[], 6040));
    }

    #[tokio::test]
    async fn an_unreadable_mode_serves_nothing_until_it_is_known() {
        let table = Arc::new(PrimaryEndpointTable::new());
        let failing = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection lost".into())])
            .into_connection();
        follow_control_plane_policy(Arc::new(failing), table.clone()).await;
        let slot = temps_network::primary_endpoint::NodeEndpointSlot::new();
        slot.publish(temps_network::primary_endpoint::EndpointState::Served(
            "172.18.0.1".parse().unwrap(),
        ));
        slot.set_listening([6040]);
        table.serve_control_plane(slot);
        assert!(!table.served_everywhere(&[], 6040));
    }
}
