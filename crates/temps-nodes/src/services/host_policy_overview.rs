// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What each machine's host policy file refuses (ADR-135), for the console
//! and the CLI, and the audit event when the control plane's own file
//! changed.
//!
//! Read-only. The control plane's policy comes from the file it loaded at
//! startup; a worker's from the advertisement in its heartbeat `capacity`.
//! An advertisement is information, never enforcement: each worker enforces
//! its own file.

use std::sync::Arc;

use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryFilter, QueryOrder,
    QuerySelect,
};
use temps_core::{AuditContext, AuditLogger};
use temps_entities::{audit_logs, nodes};
use temps_host_policy::{
    HostCapability, HostPolicyAdvertisement, HostPolicyDiff, LocalHostPolicy,
    HOST_POLICY_CHANGE_INSTRUCTIONS,
};

use crate::handlers::audit::{
    ControlPlaneHostPolicyChangedAudit, CONTROL_PLANE_HOST_POLICY_AGENT,
    CONTROL_PLANE_HOST_POLICY_CHANGED,
};

#[derive(Debug, thiserror::Error)]
pub enum HostPolicyOverviewError {
    #[error("Could not {operation} for the host policy overview: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error("Could not record the control plane's host policy change in the audit log: {reason}")]
    Audit { reason: String },
}

fn database(operation: &'static str) -> impl FnOnce(DbErr) -> HostPolicyOverviewError {
    move |source| HostPolicyOverviewError::Database { operation, source }
}

/// One machine's policy as the control plane knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineHostPolicy {
    /// `None` for the control plane, which is not a row in `nodes`.
    pub node_id: Option<i32>,
    pub node: String,
    /// `false` for a worker whose agent advertises no host policy (older
    /// than the file): what it refuses is unknown, not "nothing".
    pub reported: bool,
    pub policy: HostPolicyAdvertisement,
}

/// One catalog capability across every machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityStatus {
    pub capability: HostCapability,
    /// Whether this binary checks it; a file that denies one it does not
    /// check is refused at startup, so this says which lines a file may hold.
    pub enforced: bool,
    /// Whether the control plane's own file denies it.
    pub denied: bool,
    /// Every machine that denies it, the control plane first.
    pub nodes: Vec<String>,
    /// Why it is unavailable or restricted, and how to change it.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPolicyOverview {
    pub control_plane: MachineHostPolicy,
    pub nodes: Vec<MachineHostPolicy>,
    pub capabilities: Vec<CapabilityStatus>,
}

/// The per-capability view of a set of machines. Pure, so the rules are
/// testable without a database.
pub fn capability_statuses(
    control_plane: &LocalHostPolicy,
    workers: &[MachineHostPolicy],
) -> Vec<CapabilityStatus> {
    HostCapability::ALL
        .into_iter()
        .map(|capability| {
            let denied = control_plane.denies(capability);
            let mut nodes = Vec::new();
            if denied {
                nodes.push(control_plane.node().to_string());
            }
            nodes.extend(
                workers
                    .iter()
                    .filter(|worker| worker.policy.denies(capability))
                    .map(|worker| worker.node.clone()),
            );
            let reason = if denied {
                control_plane
                    .ensure_allowed(capability)
                    .err()
                    .map(|refusal| refusal.to_string())
            } else if !nodes.is_empty() {
                Some(format!(
                    "Disabled by host policy on {}. {}",
                    nodes.join(", "),
                    HOST_POLICY_CHANGE_INSTRUCTIONS
                ))
            } else {
                None
            };
            CapabilityStatus {
                capability,
                enforced: capability.is_enforced(),
                denied,
                nodes,
                reason,
            }
        })
        .collect()
}

pub struct HostPolicyOverviewService {
    db: Arc<DatabaseConnection>,
    host_policy: LocalHostPolicy,
    audit: Arc<dyn AuditLogger>,
}

impl HostPolicyOverviewService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        host_policy: LocalHostPolicy,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        Self {
            db,
            host_policy,
            audit,
        }
    }

    /// The control plane's policy, each worker's advertisement, and the
    /// per-capability view. Reads each node's name and the host policy in
    /// its capacity only: the rest of a capacity document (Docker and GPU
    /// details, sidecar versions) is not read for a page that shows none of
    /// it.
    pub async fn overview(&self) -> Result<HostPolicyOverview, HostPolicyOverviewError> {
        #[derive(FromQueryResult)]
        struct NodeAdvertisement {
            id: i32,
            name: String,
            /// SQL `NULL` when the capacity has no such key.
            host_policy: Option<serde_json::Value>,
        }
        let rows = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .column(nodes::Column::Name)
            .column_as(
                Expr::cust_with_values(
                    "capacity -> $1::text",
                    [temps_host_policy::NODE_CAPACITY_KEY],
                ),
                "host_policy",
            )
            .order_by_asc(nodes::Column::Name)
            .into_model::<NodeAdvertisement>()
            .all(self.db.as_ref())
            .await
            .map_err(database("read the nodes' advertised host policies"))?;
        let workers: Vec<MachineHostPolicy> = rows
            .into_iter()
            .map(|row| {
                let NodeAdvertisement {
                    id,
                    name,
                    host_policy,
                } = row;
                let advertised = host_policy
                    .as_ref()
                    .and_then(HostPolicyAdvertisement::from_reported);
                MachineHostPolicy {
                    node_id: Some(id),
                    node: name,
                    reported: advertised.is_some(),
                    policy: advertised.unwrap_or_default(),
                }
            })
            .collect();
        Ok(HostPolicyOverview {
            control_plane: MachineHostPolicy {
                node_id: None,
                node: self.host_policy.node().to_string(),
                reported: true,
                policy: HostPolicyAdvertisement::of(self.host_policy.policy()),
            },
            capabilities: capability_statuses(&self.host_policy, &workers),
            nodes: workers,
        })
    }

    /// Compare the control plane's policy with the one last recorded for it
    /// and, when they differ, write the audit event (ADR-135 §9). Returns
    /// what changed; an empty diff writes nothing. With nothing recorded yet,
    /// the previous policy is "denies nothing", so an install without a file
    /// never writes an event.
    pub async fn record_control_plane_policy(
        &self,
    ) -> Result<HostPolicyDiff, HostPolicyOverviewError> {
        #[derive(serde::Deserialize)]
        struct Recorded {
            current: HostPolicyAdvertisement,
        }
        let last: Option<String> = audit_logs::Entity::find()
            .select_only()
            .column(audit_logs::Column::Data)
            .filter(audit_logs::Column::OperationType.eq(CONTROL_PLANE_HOST_POLICY_CHANGED))
            .order_by_desc(audit_logs::Column::Id)
            .limit(1)
            .into_tuple()
            .one(self.db.as_ref())
            .await
            .map_err(database(
                "read the control plane's last recorded host policy",
            ))?;
        // An unreadable record counts as "nothing recorded": the event is
        // written again, which is the safe direction for a notification.
        let previous = last
            .and_then(|data| serde_json::from_str::<Recorded>(&data).ok())
            .map(|recorded| recorded.current)
            .unwrap_or_default();
        let current = HostPolicyAdvertisement::of(self.host_policy.policy());
        let changes = current.changes_since(&previous);
        if changes.is_empty() {
            return Ok(changes);
        }
        let event = ControlPlaneHostPolicyChangedAudit {
            context: AuditContext {
                user_id: 0,
                ip_address: None,
                user_agent: CONTROL_PLANE_HOST_POLICY_AGENT.to_string(),
            },
            node: self.host_policy.node().to_string(),
            current,
            changes: changes.clone(),
        };
        self.audit.create_audit_log(&event).await.map_err(|error| {
            HostPolicyOverviewError::Audit {
                reason: error.to_string(),
            }
        })?;
        Ok(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use temps_host_policy::{ComposePins, HostPolicy};

    #[derive(Default)]
    struct Recording(Mutex<Vec<(String, String)>>);

    #[async_trait::async_trait]
    impl AuditLogger for Recording {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0
                .lock()
                .unwrap()
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    fn control_plane(capabilities: &[HostCapability]) -> LocalHostPolicy {
        LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
            capabilities.iter().copied(),
            ComposePins::default(),
        )))
    }

    fn worker(name: &str, denied: &[&str], reported: bool) -> MachineHostPolicy {
        MachineHostPolicy {
            node_id: Some(1),
            node: name.to_string(),
            reported,
            policy: HostPolicyAdvertisement {
                denied_capabilities: denied.iter().map(|s| s.to_string()).collect(),
                pinned_compose_checks: Vec::new(),
            },
        }
    }

    fn status(statuses: &[CapabilityStatus], capability: HostCapability) -> &CapabilityStatus {
        statuses
            .iter()
            .find(|status| status.capability == capability)
            .unwrap()
    }

    #[test]
    fn a_capability_denied_by_the_control_plane_names_it_and_the_workers() {
        let statuses = capability_statuses(
            &control_plane(&[HostCapability::ContainerExec]),
            &[
                worker("worker-1", &["container_exec"], true),
                worker("worker-2", &[], true),
            ],
        );
        let exec = status(&statuses, HostCapability::ContainerExec);
        assert!(exec.denied);
        assert!(exec.enforced);
        assert_eq!(exec.nodes, vec!["control-plane", "worker-1"]);
        assert!(exec.reason.as_deref().unwrap().contains("control-plane"));

        let update = status(&statuses, HostCapability::SelfUpdate);
        assert!(!update.denied);
        assert!(update.nodes.is_empty());
        assert_eq!(update.reason, None);
    }

    #[test]
    fn a_capability_only_a_worker_denies_is_not_denied_here_but_says_where() {
        let statuses = capability_statuses(
            &control_plane(&[]),
            &[worker("worker-1", &["container_exec"], true)],
        );
        let exec = status(&statuses, HostCapability::ContainerExec);
        assert!(!exec.denied);
        assert_eq!(exec.nodes, vec!["worker-1"]);
        assert!(exec.reason.as_deref().unwrap().contains("worker-1"));
    }

    #[test]
    fn the_catalog_says_which_capabilities_this_binary_enforces() {
        let statuses = capability_statuses(&control_plane(&[]), &[]);
        assert_eq!(statuses.len(), HostCapability::ALL.len());
        for status in &statuses {
            assert_eq!(status.enforced, status.capability.is_enforced());
        }
    }

    /// A row as the overview selects it: the host policy part of a
    /// `capacity`, SQL `NULL` without one.
    fn node_row(
        id: i32,
        name: &str,
        capacity: serde_json::Value,
    ) -> BTreeMap<String, sea_orm::Value> {
        let host_policy = capacity.get("host_policy").cloned().map(Box::new);
        BTreeMap::from([
            ("id".to_string(), sea_orm::Value::Int(Some(id))),
            (
                "name".to_string(),
                sea_orm::Value::String(Some(Box::new(name.to_string()))),
            ),
            ("host_policy".to_string(), sea_orm::Value::Json(host_policy)),
        ])
    }

    #[tokio::test]
    async fn the_overview_reads_each_workers_advertisement_and_marks_silent_ones_unknown() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![
                    node_row(
                        1,
                        "worker-1",
                        serde_json::json!({"host_policy": {
                            "denied_capabilities": ["container_exec"],
                            "pinned_compose_checks": []
                        }}),
                    ),
                    node_row(2, "worker-2", serde_json::json!({"cpu_cores": 2})),
                ]])
                .into_connection(),
        );
        let service = HostPolicyOverviewService::new(
            db.clone(),
            control_plane(&[HostCapability::SelfUpdate]),
            Arc::new(Recording::default()),
        );
        let overview = service.overview().await.unwrap();
        // Only the host policy of each capacity is read, never the document.
        drop(service);
        let statements = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("the service is gone")
                .into_transaction_log()
        );
        assert!(
            statements.contains(r#"capacity -> $1::text AS \"host_policy\""#),
            "{statements}"
        );
        assert!(!statements.contains(r#"\"capacity\""#), "{statements}");
        assert_eq!(overview.control_plane.node, "control-plane");
        assert_eq!(
            overview.control_plane.policy.denied_capabilities,
            vec!["self_update"]
        );
        assert_eq!(overview.nodes.len(), 2);
        assert!(overview.nodes[0].reported);
        assert!(overview.nodes[0]
            .policy
            .denies(HostCapability::ContainerExec));
        assert!(!overview.nodes[1].reported);
        let exec = status(&overview.capabilities, HostCapability::ContainerExec);
        assert_eq!(exec.nodes, vec!["worker-1"]);
    }

    fn recorded(data: serde_json::Value) -> BTreeMap<String, sea_orm::Value> {
        BTreeMap::from([(
            "data".to_string(),
            sea_orm::Value::String(Some(Box::new(data.to_string()))),
        )])
    }

    #[tokio::test]
    async fn a_changed_control_plane_policy_is_audited_with_what_changed() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![recorded(serde_json::json!({
                "node": "control-plane",
                "current": {"denied_capabilities": ["container_exec"], "pinned_compose_checks": []}
            }))]])
            .into_connection();
        let audit = Arc::new(Recording::default());
        let service = HostPolicyOverviewService::new(
            Arc::new(db),
            control_plane(&[HostCapability::SelfUpdate]),
            audit.clone(),
        );
        let changes = service.record_control_plane_policy().await.unwrap();
        assert_eq!(changes.added_capabilities, vec!["self_update"]);
        assert_eq!(changes.removed_capabilities, vec!["container_exec"]);
        let events = audit.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, CONTROL_PLANE_HOST_POLICY_CHANGED);
        let data: serde_json::Value = serde_json::from_str(&events[0].1).unwrap();
        assert_eq!(
            data["current"]["denied_capabilities"],
            serde_json::json!(["self_update"])
        );
        assert_eq!(
            data["added_capabilities"],
            serde_json::json!(["self_update"])
        );
        assert_eq!(
            data["removed_capabilities"],
            serde_json::json!(["container_exec"])
        );
    }

    #[tokio::test]
    async fn an_unchanged_policy_or_an_install_without_a_file_writes_nothing() {
        // The same policy as recorded.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![recorded(serde_json::json!({
                "current": {"denied_capabilities": ["self_update"], "pinned_compose_checks": []}
            }))]])
            .into_connection();
        let audit = Arc::new(Recording::default());
        let service = HostPolicyOverviewService::new(
            Arc::new(db),
            control_plane(&[HostCapability::SelfUpdate]),
            audit.clone(),
        );
        assert!(service
            .record_control_plane_policy()
            .await
            .unwrap()
            .is_empty());

        // Nothing recorded and no file: nothing to say.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, sea_orm::Value>>::new()])
            .into_connection();
        let service = HostPolicyOverviewService::new(
            Arc::new(db),
            LocalHostPolicy::unrestricted(),
            audit.clone(),
        );
        assert!(service
            .record_control_plane_policy()
            .await
            .unwrap()
            .is_empty());
        assert!(audit.0.lock().unwrap().is_empty());
    }
}
