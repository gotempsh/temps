// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How the control plane and its nodes authenticate each other, as an
//! operator needs to see it before tightening it (ADR-020, rollout phase B):
//! which nodes are not on mutual TLS, whether a node may still register
//! without a certificate, and whether the shared join token is still
//! accepted. Each finding names the setting that closes it.
//!
//! Nothing here changes a node or a setting: the settings are written through
//! the settings API, which audits them.

use serde::Serialize;
use temps_config::{ConfigService, ConfigServiceError, MultiNodeSettings};
use temps_entities::nodes;
use thiserror::Error;
use utoipa::ToSchema;

use crate::services::{NodeError, NodeService, NODE_SETUP_PATH};

/// The setting that refuses a node registering without a certificate.
pub const REQUIRE_MTLS_SETTING: &str = "multi_node.require_mtls";

/// The setting that keeps the shared join token accepted.
pub const LEGACY_SHARED_TOKEN_SETTING: &str = "multi_node.legacy_shared_token_enabled";

/// How many node names a reason spells out before it counts the rest.
const NAMED_NODES: usize = 5;

#[derive(Debug, Error)]
pub enum NodeTransportError {
    #[error("could not list the nodes to report how each one is reached: {source}")]
    Nodes {
        #[source]
        source: NodeError,
    },
    #[error("could not read the multi-node settings to report node transport: {source}")]
    Settings {
        #[source]
        source: ConfigServiceError,
    },
}

/// One thing about node transport that is either in its hardened state or
/// not, and the setting that decides it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct NodeTransportCheck {
    /// Whether this is in its hardened state.
    pub configured: bool,
    /// What is still open and what closes it, when `configured` is false.
    pub reason: Option<String>,
    /// Console path where it is fixed, when `configured` is false.
    pub setup_path: Option<String>,
    /// The setting that decides it, as the settings API names it.
    #[schema(example = "multi_node.require_mtls")]
    pub setting: String,
    /// The setting's current value.
    pub value: bool,
    /// The value that hardens it.
    pub hardened_value: bool,
}

/// How one node is reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct NodeTransportNode {
    pub node_id: i32,
    pub name: String,
    /// `worker` or `control`.
    pub role: String,
    pub status: String,
    /// Whether the control plane reaches this node over mutual TLS. A node
    /// that is not was registered without a certificate and is reached over
    /// plain HTTP with a bearer token.
    pub mtls: bool,
}

/// Node transport, for the Worker Nodes page and the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct NodeTransportStatus {
    /// Every node is on mutual TLS and none can register without it.
    pub mtls: NodeTransportCheck,
    /// The shared join token is no longer accepted.
    pub shared_join_token: NodeTransportCheck,
    /// Whether a shared join token is stored at all.
    pub has_shared_join_token: bool,
    /// Every registered node, ordered by name.
    pub nodes: Vec<NodeTransportNode>,
}

/// `a, b and 3 more`: at most [`NAMED_NODES`] names.
fn name_list(names: &[&str]) -> String {
    let shown = names
        .iter()
        .take(NAMED_NODES)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    match names.len().saturating_sub(NAMED_NODES) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn check(
    setting: &str,
    value: bool,
    hardened_value: bool,
    open: Option<String>,
) -> NodeTransportCheck {
    NodeTransportCheck {
        configured: open.is_none(),
        setup_path: open.as_ref().map(|_| NODE_SETUP_PATH.to_string()),
        reason: open,
        setting: setting.to_string(),
        value,
        hardened_value,
    }
}

/// What the stored nodes and settings say about node transport. Pure, so the
/// wording and every combination are tested without a database.
pub fn assess(nodes: &[nodes::Model], settings: &MultiNodeSettings) -> NodeTransportStatus {
    let mut entries: Vec<NodeTransportNode> = nodes
        .iter()
        .map(|node| NodeTransportNode {
            node_id: node.id,
            name: node.name.clone(),
            role: node.role.clone(),
            status: node.status.clone(),
            mtls: temps_config::node_client::is_https_address(&node.address),
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name).then(a.node_id.cmp(&b.node_id)));

    let plain: Vec<&str> = entries
        .iter()
        .filter(|node| !node.mtls)
        .map(|node| node.name.as_str())
        .collect();
    let mtls_open = if !plain.is_empty() {
        let then = if settings.require_mtls {
            format!("{REQUIRE_MTLS_SETTING} is already on, so each one gets a certificate when it joins again")
        } else {
            format!(
                "Then turn on {REQUIRE_MTLS_SETTING}, so no node can register without a certificate"
            )
        };
        Some(format!(
            "{} of {} nodes {} not on mutual TLS: {}. The control plane reaches {} over plain \
             HTTP with a bearer token. Join each one again with a current agent, which requests \
             a certificate. {then}.",
            plain.len(),
            entries.len(),
            if plain.len() == 1 { "is" } else { "are" },
            name_list(&plain),
            if plain.len() == 1 { "it" } else { "them" },
        ))
    } else if !settings.require_mtls {
        Some(if entries.is_empty() {
            format!(
                "{REQUIRE_MTLS_SETTING} is off: a node could register without a certificate and \
                 be reached over plain HTTP. Turn it on before joining a node."
            )
        } else {
            format!(
                "Every node is on mutual TLS, but {REQUIRE_MTLS_SETTING} is off: another node \
                 could still register without a certificate. Turn it on."
            )
        })
    } else {
        None
    };

    let has_shared_join_token = settings.join_token_hash.is_some();
    let token_open = settings.legacy_shared_token_enabled.then(|| {
        if has_shared_join_token {
            format!(
                "The shared join token is still accepted: it never expires and whoever holds it \
                 can register a node. Join nodes with single-use enrollment tokens and turn off \
                 {LEGACY_SHARED_TOKEN_SETTING}."
            )
        } else {
            format!(
                "No shared join token is stored, but one would be accepted as soon as it is \
                 created. Turn off {LEGACY_SHARED_TOKEN_SETTING}; enrollment tokens keep working."
            )
        }
    });

    NodeTransportStatus {
        mtls: check(REQUIRE_MTLS_SETTING, settings.require_mtls, true, mtls_open),
        shared_join_token: check(
            LEGACY_SHARED_TOKEN_SETTING,
            settings.legacy_shared_token_enabled,
            false,
            token_open,
        ),
        has_shared_join_token,
        nodes: entries,
    }
}

/// Node transport as stored now. The settings are read from the database,
/// not the cache, so a change made a moment ago is what this reports.
pub async fn node_transport_status(
    nodes: &NodeService,
    config: &ConfigService,
) -> Result<NodeTransportStatus, NodeTransportError> {
    let nodes = nodes
        .list_all()
        .await
        .map_err(|source| NodeTransportError::Nodes { source })?;
    let settings = config
        .get_settings_uncached()
        .await
        .map_err(|source| NodeTransportError::Settings { source })?;
    Ok(assess(&nodes, &settings.multi_node))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::wireguard_mesh::admin_test_support::node;

    fn plain(id: i32, name: &str) -> nodes::Model {
        nodes::Model {
            address: format!("http://10.100.0.{id}:3100"),
            ..node(id, name, "token")
        }
    }

    fn settings(require_mtls: bool, legacy_token: bool, has_token: bool) -> MultiNodeSettings {
        MultiNodeSettings {
            require_mtls,
            legacy_shared_token_enabled: legacy_token,
            join_token_hash: has_token.then(|| "hash".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn a_hardened_cluster_has_nothing_to_fix() {
        let status = assess(
            &[node(2, "worker-b", "t"), node(1, "worker-a", "t")],
            &settings(true, false, false),
        );
        assert!(status.mtls.configured);
        assert_eq!(status.mtls.reason, None);
        assert_eq!(status.mtls.setup_path, None);
        assert!(status.shared_join_token.configured);
        assert_eq!(status.shared_join_token.reason, None);
        assert_eq!(status.shared_join_token.setup_path, None);
        assert_eq!(
            status
                .nodes
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>(),
            ["worker-a", "worker-b"],
            "ordered by name"
        );
        assert!(status.nodes.iter().all(|n| n.mtls));
    }

    #[test]
    fn nodes_not_on_mutual_tls_are_named_with_the_setting_that_follows() {
        let status = assess(
            &[
                node(1, "worker-a", "t"),
                plain(2, "worker-b"),
                plain(3, "worker-c"),
            ],
            &settings(false, false, false),
        );
        assert!(!status.mtls.configured);
        assert_eq!(status.mtls.setting, "multi_node.require_mtls");
        assert!(!status.mtls.value);
        assert!(status.mtls.hardened_value);
        assert_eq!(status.mtls.setup_path.as_deref(), Some("/settings/nodes"));
        let reason = status.mtls.reason.expect("reason");
        assert!(
            reason.starts_with("2 of 3 nodes are not on mutual TLS: worker-b, worker-c."),
            "{reason}"
        );
        assert!(
            reason.contains("Then turn on multi_node.require_mtls"),
            "{reason}"
        );
        assert_eq!(
            status
                .nodes
                .iter()
                .map(|n| (n.name.as_str(), n.mtls))
                .collect::<Vec<_>>(),
            [("worker-a", true), ("worker-b", false), ("worker-c", false)]
        );
    }

    #[test]
    fn requiring_mutual_tls_does_not_hide_a_node_that_joined_before_it() {
        let status = assess(&[plain(4, "worker-old")], &settings(true, false, false));
        assert!(
            !status.mtls.configured,
            "the setting alone is not the state"
        );
        assert!(status.mtls.value);
        let reason = status.mtls.reason.expect("reason");
        assert!(
            reason.starts_with("1 of 1 nodes is not on mutual TLS: worker-old."),
            "{reason}"
        );
        assert!(reason.contains("is already on"), "{reason}");
    }

    #[test]
    fn mutual_tls_everywhere_but_not_required_is_still_open() {
        let status = assess(&[node(1, "worker-a", "t")], &settings(false, false, false));
        assert!(!status.mtls.configured);
        assert!(status
            .mtls
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("Every node is on mutual TLS, but")));

        let none = assess(&[], &settings(false, false, false));
        assert!(!none.mtls.configured);
        assert!(none
            .mtls
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("before joining a node")));
        assert!(assess(&[], &settings(true, false, false)).mtls.configured);
    }

    #[test]
    fn a_long_list_of_nodes_is_counted_not_spelled_out() {
        let nodes: Vec<nodes::Model> = (1..=8).map(|i| plain(i, &format!("w{i}"))).collect();
        let reason = assess(&nodes, &settings(false, false, false))
            .mtls
            .reason
            .expect("reason");
        assert!(
            reason.contains("8 of 8 nodes are not on mutual TLS: w1, w2, w3, w4, w5 and 3 more."),
            "{reason}"
        );
    }

    #[test]
    fn the_shared_join_token_is_reported_while_it_is_accepted() {
        let stored = assess(&[], &settings(true, true, true));
        assert!(!stored.shared_join_token.configured);
        assert!(stored.has_shared_join_token);
        assert!(stored.shared_join_token.value);
        assert!(!stored.shared_join_token.hardened_value);
        assert_eq!(
            stored.shared_join_token.setting,
            "multi_node.legacy_shared_token_enabled"
        );
        assert_eq!(
            stored.shared_join_token.setup_path.as_deref(),
            Some("/settings/nodes")
        );
        assert!(stored
            .shared_join_token
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("The shared join token is still accepted")));

        // Enabled with no token stored: nothing is accepted today, but it
        // would be the moment one is created.
        let unset = assess(&[], &settings(true, true, false));
        assert!(!unset.shared_join_token.configured);
        assert!(!unset.has_shared_join_token);
        assert!(unset
            .shared_join_token
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("No shared join token is stored")));

        // Turned off: a stored token no longer opens anything.
        let off = assess(&[], &settings(true, false, true));
        assert!(off.shared_join_token.configured);
        assert!(off.has_shared_join_token);
        assert_eq!(off.shared_join_token.reason, None);
    }

    #[test]
    fn settings_written_before_these_fields_existed_read_as_open() {
        // An upgraded install: neither field is in the stored document.
        let upgraded: MultiNodeSettings = serde_json::from_str("{}").expect("settings");
        let status = assess(&[], &upgraded);
        assert!(!status.mtls.configured);
        assert!(!status.shared_join_token.configured);
    }
}
