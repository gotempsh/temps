// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The opt-in flow, for every workload kind: whether a workload records,
//! whether it can, and turning it on or off.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};
use tokio::sync::OwnedSemaphorePermit;

use async_trait::async_trait;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use serde::Serialize;
use temps_entities::{egress_recording_changes, nodes, projects};
use temps_network_policy::NodeRecordingStatus;
use temps_otel::types::{LogDestination, LogDestinationQuery, LogQuery, LogRecord};
use temps_otel::OtelError;
use temps_workload::{WorkloadKind, WorkloadRef};
use utoipa::ToSchema;

use crate::adapter::{RecordedWorkload, WorkloadEgressAdapter};
use crate::error::EgressRecordingError;
use crate::local::LocalServing;

/// The node id the control plane uses for itself.
pub const CONTROL_PLANE_NODE_ID: i32 = 0;

/// Where the console fixes a node that cannot record.
pub const NODES_SETUP_PATH: &str = "/settings/nodes";

/// Whether each node can record, as it reported about itself.
pub trait NodeRecordingCapabilities: Send + Sync {
    fn status(&self, node_id: i32) -> NodeRecordingStatus;
}

impl NodeRecordingCapabilities for temps_network_policy::NetworkPolicyService {
    fn status(&self, node_id: i32) -> NodeRecordingStatus {
        self.egress_recording_status(node_id)
    }
}

/// Where records are stored and read. [`temps_otel::OtelService`] in
/// production.
#[async_trait]
pub trait EgressLogStore: Send + Sync {
    async fn store(&self, records: Vec<LogRecord>) -> Result<u64, OtelError>;
    /// Whether `project_id` may store more telemetry: false once its storage
    /// quota is used up, as for its own OTLP logs. Yes by default.
    async fn admits(&self, _project_id: i32) -> Result<bool, OtelError> {
        Ok(true)
    }
    async fn query(&self, query: LogQuery) -> Result<Vec<LogRecord>, OtelError>;
    async fn count(&self, query: LogQuery) -> Result<u64, OtelError>;
    /// Where a workload's recorded, allowed connections went, grouped by the
    /// store.
    async fn destinations(
        &self,
        query: LogDestinationQuery,
    ) -> Result<Vec<LogDestination>, OtelError>;
    /// A slot of the process-wide telemetry ingest limit, held while a
    /// node's batch is read and stored, as OTLP ingest holds one: a burst
    /// of batches is refused rather than buffered. None when the store has
    /// no such limit.
    fn try_acquire_ingest_permit(&self) -> Result<Option<OwnedSemaphorePermit>, OtelError> {
        Ok(None)
    }
}

#[async_trait]
impl EgressLogStore for temps_otel::OtelService {
    async fn store(&self, records: Vec<LogRecord>) -> Result<u64, OtelError> {
        self.ingest_platform_logs(records).await
    }

    fn try_acquire_ingest_permit(&self) -> Result<Option<OwnedSemaphorePermit>, OtelError> {
        temps_otel::OtelService::try_acquire_ingest_permit(self).map(Some)
    }

    /// The same cached quota check OTLP log ingest makes.
    async fn admits(&self, project_id: i32) -> Result<bool, OtelError> {
        match self.check_quota(project_id).await {
            Ok(()) => Ok(true),
            Err(OtelError::QuotaExceeded { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn query(&self, query: LogQuery) -> Result<Vec<LogRecord>, OtelError> {
        self.query_logs(query).await
    }

    async fn count(&self, query: LogQuery) -> Result<u64, OtelError> {
        self.count_logs(query).await
    }

    async fn destinations(
        &self,
        query: LogDestinationQuery,
    ) -> Result<Vec<LogDestination>, OtelError> {
        self.log_destinations(query).await
    }
}

/// Whether one node the workload runs on can record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct EgressRecordingNode {
    /// `0` is the control plane.
    pub node_id: i32,
    pub node_name: String,
    /// The node reports that it can record.
    pub recording: bool,
    /// Why it cannot, when `recording` is false: one of
    /// `unsupported_platform`, `proxy_not_serving`, `node_not_reporting`,
    /// `agent_predates_recording`, or `kind_not_served` when the node
    /// records but not this kind of workload.
    pub reason_code: Option<String>,
    /// The same, in a sentence that names what is missing.
    pub reason: Option<String>,
    /// Console path that fixes it, when one does.
    pub setup_path: Option<String>,
}

/// Whether a workload records its outbound connections, and whether it can.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct EgressRecordingStatus {
    /// What the workload is: `sandbox`, or `deployment` for an
    /// environment's deployments.
    pub workload_kind: String,
    /// The workload's id in its own API (`sbx_...`, an environment id).
    pub workload_id: String,
    /// The owner turned recording on.
    pub enabled: bool,
    /// Recording can work for this workload now: OTel storage is enabled
    /// and a node it runs on reports that it can record. When `enabled` is
    /// true and this is false, nothing is being recorded.
    pub configured: bool,
    /// Why recording cannot work, when `configured` is false:
    /// `otel_unavailable`; `not_recordable` when nothing routes this
    /// workload's traffic to a recorder (a backend or deployment kind it
    /// has no route for); `not_applied` when it is on but the workload's
    /// traffic could not be switched to the recorder yet (retried); or the
    /// `reason_code` of the node that cannot record.
    pub reason_code: Option<String>,
    /// The same, in a sentence that names what is missing.
    pub reason: Option<String>,
    /// Console path that fixes it, when one does.
    pub setup_path: Option<String>,
    /// The nodes the workload runs on, and whether each can record. Empty
    /// when nothing of it is running.
    pub nodes: Vec<EgressRecordingNode>,
    /// The project that owns the workload, when one does.
    pub project_id: Option<i32>,
    /// Console path of the project's logs, filtered to this workload's
    /// records. `None` without a project: the records are then read only
    /// from the workload itself.
    pub logs_path: Option<String>,
}

/// `reason_code` of a node that records, but not this workload kind on
/// this host.
pub const KIND_NOT_SERVED: &str = "kind_not_served";

/// `reason_code` of a workload whose traffic the recorder has no way to see.
pub const NOT_RECORDABLE: &str = "not_recordable";

/// What one node answered for one workload, with its stable code.
struct NodeAnswer {
    node: EgressRecordingNode,
    /// `None` when the node records this workload.
    code: Option<&'static str>,
}

/// What stops recording.
enum BlockedOn {
    /// No OpenTelemetry storage on this control plane.
    Storage,
    /// The workload itself: nothing routes its traffic to a recorder.
    Workload,
    /// The node (id and name) the workload runs on.
    Node(i32, String),
}

/// Why recording cannot work for a workload.
struct Blocker {
    code: &'static str,
    reason: String,
    setup_path: Option<String>,
    on: BlockedOn,
}

pub struct EgressRecordingService {
    pub(crate) db: Arc<DatabaseConnection>,
    capabilities: Arc<dyn NodeRecordingCapabilities>,
    /// `None` when this control plane runs without OTel storage: recording
    /// then reports itself unavailable, saying so.
    pub(crate) store: Option<Arc<dyn EgressLogStore>>,
    /// One adapter per workload kind that records, registered at startup.
    adapters: RwLock<HashMap<WorkloadKind, Arc<dyn WorkloadEgressAdapter>>>,
    /// Which kinds this host's recorder serves, once one runs here.
    local: OnceLock<Arc<LocalServing>>,
    /// Record counts the activity pages reuse for a short while.
    pub(crate) totals: crate::activity::RecentTotals,
}

impl EgressRecordingService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        capabilities: Arc<dyn NodeRecordingCapabilities>,
        store: Option<Arc<dyn EgressLogStore>>,
    ) -> Self {
        Self {
            db,
            capabilities,
            store,
            adapters: RwLock::new(HashMap::new()),
            local: OnceLock::new(),
            totals: Default::default(),
        }
    }

    /// Tells the service which kinds this host's recorder serves, so node 0
    /// is reported able to record only those. Set once.
    pub fn set_local_serving(&self, serving: Arc<LocalServing>) {
        let _ = self.local.set(serving);
    }

    /// Makes a workload kind recordable. Called once per kind at startup;
    /// a second adapter for the same kind replaces the first.
    pub fn register(&self, adapter: Arc<dyn WorkloadEgressAdapter>) {
        let kind = adapter.kind();
        let replaced = self
            .adapters
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(kind, adapter)
            .is_some();
        tracing::debug!(%kind, replaced, "egress recording adapter registered");
    }

    /// The adapter of `kind`, or that this control plane records none.
    pub(crate) fn adapter(
        &self,
        kind: WorkloadKind,
    ) -> Result<Arc<dyn WorkloadEgressAdapter>, EgressRecordingError> {
        self.adapters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&kind)
            .cloned()
            .ok_or(EgressRecordingError::KindNotRecorded { kind })
    }

    /// The names of `node_ids`, in one query. A node that is gone reads as
    /// `node-<id>`.
    pub(crate) async fn node_names(
        &self,
        node_ids: &[i32],
    ) -> Result<HashMap<i32, String>, EgressRecordingError> {
        let mut names = HashMap::with_capacity(node_ids.len());
        let workers: Vec<i32> = node_ids
            .iter()
            .copied()
            .filter(|id| *id != CONTROL_PLANE_NODE_ID)
            .collect();
        if !workers.is_empty() {
            let rows = nodes::Entity::find()
                .filter(nodes::Column::Id.is_in(workers))
                .all(self.db.as_ref())
                .await
                .map_err(EgressRecordingError::db("looking up a workload's nodes"))?;
            names.extend(rows.into_iter().map(|node| (node.id, node.name)));
        }
        for id in node_ids {
            names.entry(*id).or_insert_with(|| {
                if *id == CONTROL_PLANE_NODE_ID {
                    "control-plane".to_string()
                } else {
                    format!("node-{id}")
                }
            });
        }
        Ok(names)
    }

    /// What `node_id` says about recording `kind`. Node 0 is this host: it
    /// can record only the kinds its recorder actually serves, which a
    /// node-wide capability does not say (one kind's listener may be up
    /// while another's could not start).
    fn node_answer(
        &self,
        kind: WorkloadKind,
        noun: &str,
        node_id: i32,
        node_name: String,
    ) -> NodeAnswer {
        let status = self.capabilities.status(node_id);
        // The node's page fixes only an agent that is not reporting or is
        // too old; nothing in the console fixes a platform, a proxy that is
        // not serving or a kind this host does not serve, so those get no
        // link.
        let fixable_on_the_node = matches!(
            status,
            NodeRecordingStatus::NotReporting { .. } | NodeRecordingStatus::AgentPredatesRecording
        );
        let setup_path = || {
            if node_id == CONTROL_PLANE_NODE_ID {
                NODES_SETUP_PATH.to_string()
            } else {
                format!("{NODES_SETUP_PATH}/{node_id}")
            }
        };
        let (code, reason, setup_path) = match status.describe() {
            Some(reason) => (
                Some(status.code()),
                Some(reason),
                fixable_on_the_node.then(setup_path),
            ),
            None => {
                let not_served = if node_id == CONTROL_PLANE_NODE_ID {
                    self.local.get().and_then(|local| local.not_serving(kind))
                } else {
                    None
                };
                match not_served {
                    Some(why) => (
                        Some(KIND_NOT_SERVED),
                        Some(format!(
                            "this host's egress recorder does not serve {noun}s: {why}"
                        )),
                        None,
                    ),
                    None => (None, None, None),
                }
            }
        };
        NodeAnswer {
            node: EgressRecordingNode {
                node_id,
                node_name,
                recording: code.is_none(),
                reason_code: code.map(str::to_string),
                reason,
                setup_path,
            },
            code,
        }
    }

    /// Each node the workload runs on, and whether it can record it.
    async fn nodes_of(
        &self,
        adapter: &dyn WorkloadEgressAdapter,
        workload: &RecordedWorkload,
    ) -> Result<Vec<NodeAnswer>, EgressRecordingError> {
        let mut names = self.node_names(&workload.nodes).await?;
        Ok(workload
            .nodes
            .iter()
            .map(|node_id| {
                let name = names.remove(node_id).unwrap_or_default();
                self.node_answer(workload.workload.kind, adapter.noun(), *node_id, name)
            })
            .collect())
    }

    /// Why recording cannot work now. A workload that runs nowhere yet is
    /// not blocked: it records wherever it starts, if that node can. One
    /// that runs on several nodes is blocked only when none of them can.
    fn blocker(&self, workload: &RecordedWorkload, nodes: &[NodeAnswer]) -> Option<Blocker> {
        if self.store.is_none() {
            return Some(Blocker {
                code: "otel_unavailable",
                reason: "OpenTelemetry storage is not enabled on this control plane".to_string(),
                setup_path: None,
                on: BlockedOn::Storage,
            });
        }
        if let Some(reason) = &workload.unrecordable {
            return Some(Blocker {
                code: NOT_RECORDABLE,
                reason: reason.clone(),
                setup_path: None,
                on: BlockedOn::Workload,
            });
        }
        if nodes.is_empty() || nodes.iter().any(|answer| answer.code.is_none()) {
            return None;
        }
        let answer = nodes.first()?;
        Some(Blocker {
            code: answer.code?,
            reason: answer.node.reason.clone().unwrap_or_default(),
            setup_path: answer.node.setup_path.clone(),
            on: BlockedOn::Node(answer.node.node_id, answer.node.node_name.clone()),
        })
    }

    /// The status of `workload`, given what its nodes answered.
    async fn status_of(
        &self,
        workload: &RecordedWorkload,
        nodes: Vec<NodeAnswer>,
    ) -> Result<EgressRecordingStatus, EgressRecordingError> {
        let logs_path = match workload.project_id {
            Some(project_id) => projects::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await
                .map_err(EgressRecordingError::db("looking up a workload's project"))?
                .filter(|project| project.deleted_at.is_none())
                .map(|project| logs_path(&project.slug, workload.workload)),
            None => None,
        };
        let blocker = self.blocker(workload, &nodes);
        Ok(EgressRecordingStatus {
            workload_kind: workload.workload.kind.as_str().to_string(),
            workload_id: workload.public_id.clone(),
            enabled: workload.enabled,
            configured: blocker.is_none(),
            reason_code: blocker.as_ref().map(|b| b.code.to_string()),
            reason: blocker.as_ref().map(|b| b.reason.clone()),
            setup_path: blocker.and_then(|b| b.setup_path),
            nodes: nodes.into_iter().map(|answer| answer.node).collect(),
            project_id: workload.project_id,
            logs_path,
        })
    }

    /// Whether `workload` records its connections, and whether it can. The
    /// caller has resolved it and checked the user may see it.
    pub async fn status(
        &self,
        workload: &RecordedWorkload,
    ) -> Result<EgressRecordingStatus, EgressRecordingError> {
        let adapter = self.adapter(workload.workload.kind)?;
        let nodes = self.nodes_of(adapter.as_ref(), workload).await?;
        let mut status = self.status_of(workload, nodes).await?;
        not_applied(&mut status, adapter.not_applied(workload));
        Ok(status)
    }

    /// Turns recording on or off for `workload`, which the caller has
    /// resolved and may change. Turning it off always succeeds; turning it
    /// on is refused when it could not work. Returns the value before and
    /// the status after, for the audit log.
    ///
    /// Everything the answer needs is read before anything is written, so
    /// a failed read leaves recording as it was and the caller's error is
    /// true: a change is never committed behind an error the audit log
    /// never sees.
    pub async fn set_enabled(
        &self,
        workload: &RecordedWorkload,
        enabled: bool,
    ) -> Result<(bool, EgressRecordingStatus), EgressRecordingError> {
        let adapter = self.adapter(workload.workload.kind)?;
        let nodes = self.nodes_of(adapter.as_ref(), workload).await?;
        if enabled {
            if let Some(blocker) = self.blocker(workload, &nodes) {
                let noun = adapter.noun();
                let id = workload.public_id.clone();
                return Err(match blocker.on {
                    BlockedOn::Node(node_id, node_name) => EgressRecordingError::Unavailable {
                        noun,
                        id,
                        node_id,
                        node_name,
                        code: blocker.code,
                        reason: blocker.reason,
                    },
                    BlockedOn::Workload => EgressRecordingError::NotRecordable {
                        noun,
                        id,
                        reason: blocker.reason,
                    },
                    BlockedOn::Storage => EgressRecordingError::OtelUnavailable { noun, id },
                });
            }
        }
        let now = RecordedWorkload {
            enabled,
            ..workload.clone()
        };
        let mut status = self.status_of(&now, nodes).await?;
        // What the row held before is what this write found, not what the
        // caller read earlier: a request racing another to the same value
        // changes nothing, and is audited as no change.
        let changed = adapter.set_enabled(workload.workload, enabled).await?;
        let previous = if changed { !enabled } else { enabled };
        if changed {
            self.note_change(workload.workload, enabled).await;
        }
        not_applied(&mut status, adapter.changed(&now).await);
        tracing::info!(
            workload = %workload.workload,
            id = %workload.public_id,
            nodes = ?workload.nodes,
            from = previous,
            to = enabled,
            "egress recording updated"
        );
        Ok((previous, status))
    }
}

impl EgressRecordingService {
    /// Remembers when recording of `workload` changed. The change itself is
    /// stored: a failure here only leaves its time unknown, which a proposal
    /// says, so it is logged and not returned.
    async fn note_change(&self, workload: WorkloadRef, enabled: bool) {
        let row = egress_recording_changes::ActiveModel {
            workload_kind: Set(workload.kind.as_str().to_string()),
            workload_id: Set(workload.id),
            enabled: Set(enabled),
            changed_at: Set(chrono::Utc::now()),
        };
        let stored = egress_recording_changes::Entity::insert(row)
            .on_conflict(
                OnConflict::columns([
                    egress_recording_changes::Column::WorkloadKind,
                    egress_recording_changes::Column::WorkloadId,
                ])
                .update_columns([
                    egress_recording_changes::Column::Enabled,
                    egress_recording_changes::Column::ChangedAt,
                ])
                .to_owned(),
            )
            .exec_without_returning(self.db.as_ref())
            .await;
        if let Err(error) = stored {
            tracing::warn!(
                %workload,
                enabled,
                %error,
                "could not store when egress recording changed; its start will read as unknown"
            );
        }
    }

    /// Since when `workload` has been recording, or `None` when it is not or
    /// nothing says: it was turned on before changes were kept, or by a
    /// release that does not keep them.
    pub(crate) async fn recording_since(
        &self,
        workload: &RecordedWorkload,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, EgressRecordingError> {
        if !workload.enabled {
            return Ok(None);
        }
        let change = egress_recording_changes::Entity::find_by_id((
            workload.workload.kind.as_str().to_string(),
            workload.workload.id,
        ))
        .one(self.db.as_ref())
        .await
        .map_err(EgressRecordingError::db(
            "reading when a workload started recording",
        ))?;
        Ok(change
            .filter(|change| change.enabled)
            .map(|change| change.changed_at))
    }
}

/// Marks `status` as not recording when the workload's traffic does not
/// follow its opt-in yet (`reason`, from its adapter): recording is on, but
/// nothing goes through the recorder, which the status says rather than
/// reporting it working. A status that already cannot record keeps its
/// own reason.
fn not_applied(status: &mut EgressRecordingStatus, reason: Option<String>) {
    let Some(reason) = reason else { return };
    if status.enabled && status.configured {
        status.configured = false;
        status.reason_code = Some(NOT_APPLIED.to_string());
        status.reason = Some(reason);
    }
}

/// The `reason_code` of a workload whose opt-in is stored but whose
/// traffic does not follow it yet.
pub const NOT_APPLIED: &str = "not_applied";

/// The console path of a project's logs filtered to one workload's
/// recorded connections: by the workload columns, which only the platform
/// fills, so no log the project sent (before or after an upgrade, whatever
/// attributes it carried) is ever among them.
pub fn logs_path(project_slug: &str, workload: temps_workload::WorkloadRef) -> String {
    format!(
        "/projects/{project_slug}/telemetry-logs?workload_kind={}&workload_id={}",
        workload.kind.as_str(),
        workload.id
    )
}
