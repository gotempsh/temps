// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Drives as the control plane knows them: the records, which workload
//! attaches which drive, and which drives each node must hold.
//!
//! A node holds a drive while a live workload placed on it attaches it. The
//! set is always computed from the database, under one lock per node, and
//! sent whole ([`DriveNodes::sync`]): two requests racing for the same node
//! cannot leave it holding an older answer.
//!
//! The S3 credential leaves this service only towards a node that mounts
//! the drive, and towards a worker only when the source's
//! `worker_credentials` is `allow_full` (ADR-102). A drive needs to write,
//! rename and delete for as long as it is mounted, which the job-scoped
//! credentials of that decision do not grant, so a source left at `scoped`
//! keeps its drives on the control plane.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rand::Rng;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, SqlErr, TransactionTrait,
};
use temps_core::EncryptionService;
use temps_entities::{drive_attachments, drives, nodes, s3_sources};
use temps_workload::{WorkloadKind, WorkloadRef};
use tracing::{debug, info, warn};

use crate::adapter::{node_label, DriveNodes, DriveWorkloadAdapter, WorkloadPlacement};
use crate::error::DriveError;
use crate::spec::{
    default_mount_path, validate_attachments, validate_drive_name, validate_mount_path,
    DriveAttachment, DriveHostCapability, DriveMountStatus, DriveSource, DriveSpec,
};

/// Prefix of a drive's public id, and of no drive's name.
pub const PUBLIC_ID_PREFIX: &str = "drv_";
/// How many drives one workload may attach.
pub const MAX_ATTACHMENTS: usize = 8;
pub const DEFAULT_PAGE_SIZE: u64 = 20;
pub const MAX_PAGE_SIZE: u64 = 100;
/// How many attachments a reconcile reads at a time.
const RECONCILE_PAGE_SIZE: u64 = 500;
/// Where the console lists S3 sources.
pub const SOURCES_SETUP_PATH: &str = "/backups/s3-sources/new";

/// Who is asking. A drive is its owner's; `sees_all` (an administrator)
/// reaches every drive by its public id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveViewer {
    pub user_id: i32,
    pub sees_all: bool,
}

/// A drive with the source that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    pub id: i64,
    pub public_id: String,
    pub name: String,
    pub user_id: Option<i32>,
    pub s3_source_id: i32,
    pub s3_source_name: String,
    pub bucket: String,
    pub prefix: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// How many workloads attach it.
    pub attachments: u64,
}

/// One workload's hold on a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveUse {
    pub workload_kind: String,
    /// The workload's own public id; `None` when its kind has no adapter
    /// here or its row is gone.
    pub workload_public_id: Option<String>,
    pub node_id: Option<i32>,
    pub mount_path: String,
    pub read_only: bool,
}

/// What a workload asks for when it attaches a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestedAttachment {
    /// The drive's name or public id.
    pub drive: String,
    /// Where to mount it; `/mnt/drives/<name>` when absent.
    pub mount_path: Option<String>,
    pub read_only: bool,
}

/// Whether drives can be used on this server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrivesCapability {
    pub configured: bool,
    pub reason: Option<String>,
    /// Console path that fixes a missing S3 source.
    pub setup_path: Option<String>,
    /// The node asked about (the control plane by default).
    pub host: DriveHostCapability,
}

pub struct DriveService {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    adapters: RwLock<HashMap<WorkloadKind, Arc<dyn DriveWorkloadAdapter>>>,
    nodes: OnceLock<Arc<dyn DriveNodes>>,
    /// One sync per node at a time, so the last set sent is the newest.
    node_locks: Mutex<HashMap<Option<i32>, Arc<tokio::sync::Mutex<()>>>>,
    /// Nodes that held a drive, or may still: each is synced until a sync
    /// with nothing to hold succeeds. The control plane starts in it, so
    /// mounts left by an earlier run are removed.
    held: Mutex<HashSet<Option<i32>>>,
    /// Workers not heard from since this process started. Which of them
    /// still hold a drive nothing uses is recorded nowhere, so each is asked
    /// once. `None` until the first reconcile lists them.
    unvisited: Mutex<Option<BTreeSet<i32>>>,
}

impl DriveService {
    pub fn new(db: Arc<DatabaseConnection>, encryption: Arc<EncryptionService>) -> Self {
        Self {
            db,
            encryption,
            adapters: RwLock::new(HashMap::new()),
            nodes: OnceLock::new(),
            node_locks: Mutex::new(HashMap::new()),
            held: Mutex::new(HashSet::from([None])),
            unvisited: Mutex::new(None),
        }
    }

    /// A workload kind says how its workloads are found. Once per kind.
    pub fn register_adapter(&self, adapter: Arc<dyn DriveWorkloadAdapter>) {
        if let Ok(mut adapters) = self.adapters.write() {
            adapters.insert(adapter.kind(), adapter);
        }
    }

    /// Whoever runs workloads on nodes says how a node receives its drives.
    /// The first registration stays.
    pub fn set_nodes(&self, nodes: Arc<dyn DriveNodes>) {
        let _ = self.nodes.set(nodes);
    }

    fn adapter(&self, kind: WorkloadKind) -> Option<Arc<dyn DriveWorkloadAdapter>> {
        self.adapters.read().ok()?.get(&kind).cloned()
    }

    fn node_lock(&self, node: Option<i32>) -> Arc<tokio::sync::Mutex<()>> {
        match self.node_locks.lock() {
            Ok(mut locks) => locks.entry(node).or_default().clone(),
            // A poisoned map only loses the sharing of one lock.
            Err(_) => Arc::default(),
        }
    }

    fn mark_held(&self, node: Option<i32>, held: bool) {
        if let Ok(mut nodes) = self.held.lock() {
            if held {
                nodes.insert(node);
            } else {
                nodes.remove(&node);
            }
        }
    }

    // ── Records ─────────────────────────────────────────────────────────

    pub async fn create(
        &self,
        owner: i32,
        name: &str,
        s3_source_id: Option<i32>,
    ) -> Result<Drive, DriveError> {
        validate_drive_name(name)?;
        if name.starts_with(PUBLIC_ID_PREFIX) {
            return Err(DriveError::InvalidName {
                name: name.to_string(),
            });
        }
        let source = self.pick_source(s3_source_id).await?;
        usable_source(&source)?;
        let public_id = generate_public_id();
        let now = chrono::Utc::now();
        let row = drives::ActiveModel {
            public_id: Set(public_id.clone()),
            name: Set(name.to_string()),
            user_id: Set(Some(owner)),
            s3_source_id: Set(source.id),
            prefix: Set(drive_prefix(&source.bucket_path, &public_id)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .map_err(|error| match error.sql_err() {
            Some(SqlErr::UniqueConstraintViolation(_)) => DriveError::NameTaken {
                user_id: owner,
                name: name.to_string(),
            },
            _ => DriveError::Database {
                operation: "creating a drive",
                source: error,
            },
        })?;
        info!(drive_id = row.id, drive = %row.name, user_id = owner, s3_source_id = source.id, "drive created");
        Ok(drive_of(row, &source, 0))
    }

    /// Every S3 source: a page of them could leave out the default one, or
    /// the only one that can hold a drive. An operator adds each by hand.
    async fn sources(&self) -> Result<Vec<s3_sources::Model>, DriveError> {
        s3_sources::Entity::find()
            .order_by_asc(s3_sources::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("listing S3 sources"))
    }

    async fn pick_source(&self, requested: Option<i32>) -> Result<s3_sources::Model, DriveError> {
        if let Some(id) = requested {
            return s3_sources::Entity::find_by_id(id)
                .one(self.db.as_ref())
                .await
                .map_err(DriveError::db("loading the drive's S3 source"))?
                .ok_or(DriveError::SourceNotFound { s3_source_id: id });
        }
        let mut sources = self.sources().await?;
        if sources.is_empty() {
            return Err(DriveError::NoSource);
        }
        sources.retain(|source| usable_source(source).is_ok());
        if sources.len() > 1 {
            sources.retain(|source| source.is_default);
            if sources.len() != 1 {
                return Err(DriveError::AmbiguousSource);
            }
        }
        sources.pop().ok_or(DriveError::NoUsableSource)
    }

    pub async fn list(
        &self,
        viewer: DriveViewer,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<Drive>, u64), DriveError> {
        let (page, page_size) = normalize_pagination(page, page_size);
        let mut query = drives::Entity::find();
        if !viewer.sees_all {
            query = query.filter(drives::Column::UserId.eq(viewer.user_id));
        }
        let paginator = query
            .order_by_desc(drives::Column::CreatedAt)
            .order_by_desc(drives::Column::Id)
            .find_also_related(s3_sources::Entity)
            .paginate(self.db.as_ref(), page_size);
        let total = paginator
            .num_items()
            .await
            .map_err(DriveError::db("counting drives"))?;
        let rows = paginator
            .fetch_page(page - 1)
            .await
            .map_err(DriveError::db("listing drives"))?;
        let ids: Vec<i64> = rows.iter().map(|(drive, _)| drive.id).collect();
        let counts = self.attachment_counts(&ids).await?;
        let mut listed = Vec::with_capacity(rows.len());
        for (drive, source) in rows {
            let source = source.ok_or(DriveError::SourceNotFound {
                s3_source_id: drive.s3_source_id,
            })?;
            let attachments = counts.get(&drive.id).copied().unwrap_or(0);
            listed.push(drive_of(drive, &source, attachments));
        }
        Ok((listed, total))
    }

    async fn attachment_counts(&self, drive_ids: &[i64]) -> Result<HashMap<i64, u64>, DriveError> {
        if drive_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(i64, i64)> = drive_attachments::Entity::find()
            .select_only()
            .column(drive_attachments::Column::DriveId)
            .column_as(drive_attachments::Column::Id.count(), "attachments")
            .filter(drive_attachments::Column::DriveId.is_in(drive_ids.iter().copied()))
            .group_by(drive_attachments::Column::DriveId)
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("counting drive attachments"))?;
        Ok(rows
            .into_iter()
            .map(|(drive, count)| (drive, u64::try_from(count).unwrap_or(0)))
            .collect())
    }

    /// The row `reference` names for `viewer`: a public id of a drive the
    /// viewer may see, else the name of one of the viewer's own drives.
    async fn find(
        &self,
        viewer: DriveViewer,
        reference: &str,
    ) -> Result<(drives::Model, s3_sources::Model), DriveError> {
        let mut by_public_id = Condition::all().add(drives::Column::PublicId.eq(reference));
        if !viewer.sees_all {
            by_public_id = by_public_id.add(drives::Column::UserId.eq(viewer.user_id));
        }
        let by_name = Condition::all()
            .add(drives::Column::Name.eq(reference))
            .add(drives::Column::UserId.eq(viewer.user_id));
        let mut rows = drives::Entity::find()
            .filter(Condition::any().add(by_public_id).add(by_name))
            .find_also_related(s3_sources::Entity)
            .limit(2)
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("loading a drive"))?;
        // A public id wins over a name; names never start with its prefix.
        rows.sort_by_key(|(drive, _)| drive.public_id != reference);
        let (drive, source) = rows
            .into_iter()
            .next()
            .ok_or_else(|| DriveError::NotFound {
                drive: reference.to_string(),
            })?;
        let source = source.ok_or(DriveError::SourceNotFound {
            s3_source_id: drive.s3_source_id,
        })?;
        Ok((drive, source))
    }

    pub async fn get(
        &self,
        viewer: DriveViewer,
        reference: &str,
    ) -> Result<(Drive, Vec<DriveUse>), DriveError> {
        let (drive, source) = self.find(viewer, reference).await?;
        let rows = drive_attachments::Entity::find()
            .filter(drive_attachments::Column::DriveId.eq(drive.id))
            .order_by_asc(drive_attachments::Column::Id)
            .limit(MAX_PAGE_SIZE)
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("loading a drive's attachments"))?;
        let count = self
            .attachment_counts(&[drive.id])
            .await?
            .get(&drive.id)
            .copied()
            .unwrap_or(0);
        let placements = self.placements_of(&rows).await?;
        let uses = rows
            .into_iter()
            .map(|row| {
                let placement = workload_of(&row).and_then(|workload| placements.get(&workload));
                DriveUse {
                    workload_public_id: placement.map(|p| p.public_id.clone()),
                    node_id: placement.and_then(|p| p.node_id),
                    workload_kind: row.workload_kind,
                    mount_path: row.mount_path,
                    read_only: row.read_only,
                }
            })
            .collect();
        Ok((drive_of(drive, &source, count), uses))
    }

    /// Removes the record. The files stay in the bucket, under the prefix
    /// the returned drive names: only their owner deletes those.
    pub async fn delete(&self, viewer: DriveViewer, reference: &str) -> Result<Drive, DriveError> {
        let (drive, source) = self.find(viewer, reference).await?;
        let in_use = |attachments: u64| DriveError::InUse {
            drive_id: drive.id,
            name: drive.name.clone(),
            attachments,
        };
        let attachments = self
            .attachment_counts(&[drive.id])
            .await?
            .get(&drive.id)
            .copied()
            .unwrap_or(0);
        if attachments > 0 {
            return Err(in_use(attachments));
        }
        drives::Entity::delete_by_id(drive.id)
            .exec(self.db.as_ref())
            .await
            .map_err(|error| match error.sql_err() {
                // Attached between the count and the delete.
                Some(SqlErr::ForeignKeyConstraintViolation(_)) => in_use(1),
                _ => DriveError::Database {
                    operation: "deleting a drive",
                    source: error,
                },
            })?;
        info!(drive_id = drive.id, drive = %drive.name, "drive deleted; its files stay in the bucket");
        Ok(drive_of(drive, &source, 0))
    }

    // ── Attachments ─────────────────────────────────────────────────────

    /// Checks what a workload asks to attach, without storing anything:
    /// every drive exists and is the viewer's, and the paths are valid and
    /// apart. Run before the workload's own row exists.
    pub async fn resolve(
        &self,
        viewer: DriveViewer,
        requested: &[RequestedAttachment],
    ) -> Result<Vec<DriveAttachment>, DriveError> {
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        if requested.len() > MAX_ATTACHMENTS {
            return Err(DriveError::TooManyAttachments {
                requested: requested.len(),
                max: MAX_ATTACHMENTS,
            });
        }
        let references: Vec<&str> = requested.iter().map(|r| r.drive.as_str()).collect();
        let mut by_public_id =
            Condition::all().add(drives::Column::PublicId.is_in(references.iter().copied()));
        if !viewer.sees_all {
            by_public_id = by_public_id.add(drives::Column::UserId.eq(viewer.user_id));
        }
        let by_name = Condition::all()
            .add(drives::Column::Name.is_in(references.iter().copied()))
            .add(drives::Column::UserId.eq(viewer.user_id));
        let rows = drives::Entity::find()
            .filter(Condition::any().add(by_public_id).add(by_name))
            .limit(2 * MAX_ATTACHMENTS as u64)
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("loading the drives to attach"))?;
        let mut attachments = Vec::with_capacity(requested.len());
        for request in requested {
            let drive = rows
                .iter()
                .find(|drive| drive.public_id == request.drive)
                .or_else(|| {
                    rows.iter().find(|drive| {
                        drive.name == request.drive && drive.user_id == Some(viewer.user_id)
                    })
                })
                .ok_or_else(|| DriveError::NotFound {
                    drive: request.drive.clone(),
                })?;
            let mount_path = match &request.mount_path {
                Some(path) => validate_mount_path(path)?,
                None => default_mount_path(&drive.name),
            };
            attachments.push(DriveAttachment {
                drive_id: drive.id,
                name: drive.name.clone(),
                mount_path,
                read_only: request.read_only,
            });
        }
        validate_attachments(&attachments)?;
        Ok(attachments)
    }

    /// Records that `workload` attaches `attachments` (from
    /// [`Self::resolve`]), then makes its node hold them. On any failure
    /// nothing stays attached.
    pub async fn attach(
        self: &Arc<Self>,
        workload: WorkloadRef,
        node: Option<i32>,
        attachments: &[DriveAttachment],
    ) -> Result<(), DriveError> {
        if attachments.is_empty() {
            return Ok(());
        }
        if self.adapter(workload.kind).is_none() {
            return Err(DriveError::UnsupportedWorkload {
                kind: workload.kind.to_string(),
            });
        }
        self.check_placement(node, attachments).await?;
        let now = chrono::Utc::now();
        let rows = attachments
            .iter()
            .map(|attachment| drive_attachments::ActiveModel {
                drive_id: Set(attachment.drive_id),
                workload_kind: Set(workload.kind.as_str().to_string()),
                workload_id: Set(workload.id),
                mount_path: Set(attachment.mount_path.clone()),
                read_only: Set(attachment.read_only),
                created_at: Set(now),
                ..Default::default()
            });
        let txn = self
            .db
            .begin()
            .await
            .map_err(DriveError::db("attaching drives"))?;
        drive_attachments::Entity::insert_many(rows)
            .exec(&txn)
            .await
            .map_err(|error| match error.sql_err() {
                Some(SqlErr::UniqueConstraintViolation(_)) => DriveError::DuplicateDrive {
                    name: attachments
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                },
                Some(SqlErr::ForeignKeyConstraintViolation(_)) => DriveError::NotFound {
                    drive: attachments
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                },
                _ => DriveError::Database {
                    operation: "attaching drives",
                    source: error,
                },
            })?;
        txn.commit()
            .await
            .map_err(DriveError::db("attaching drives"))?;

        if let Err(error) = self.mount_all(node, attachments).await {
            if let Err(cleanup) = self.detach(workload).await {
                warn!(%workload, %cleanup, "drives left attached after a failed mount; the next reconcile removes them with the workload");
            }
            return Err(error);
        }
        Ok(())
    }

    /// Makes `node` hold its drives, and fails unless every one of
    /// `attachments` is mounted there.
    async fn mount_all(
        &self,
        node: Option<i32>,
        attachments: &[DriveAttachment],
    ) -> Result<(), DriveError> {
        let statuses = self.sync_node(node).await?;
        for attachment in attachments {
            let status = statuses.iter().find(|s| s.drive_id == attachment.drive_id);
            let reason = match status {
                Some(status) if status.mounted => continue,
                Some(status) => format!(
                    "on {}: {}",
                    node_label(node),
                    status.error.as_deref().unwrap_or("it did not say why")
                ),
                None => format!("{} did not report it", node_label(node)),
            };
            return Err(DriveError::MountFailed {
                drive_id: attachment.drive_id,
                name: attachment.name.clone(),
                reason,
            });
        }
        Ok(())
    }

    /// Before a stopped `workload` starts again on `node`: its drives are
    /// mounted there, or it is told why not. Started without them it would
    /// find empty directories that look like its drives.
    pub async fn ready_to_start(
        &self,
        workload: WorkloadRef,
        node: Option<i32>,
    ) -> Result<(), DriveError> {
        let attachments = self.attachments_of(workload).await?;
        if attachments.is_empty() {
            return Ok(());
        }
        self.mount_all(node, &attachments).await
    }

    /// Forgets everything `workload` attaches. Its node drops the drives
    /// nothing else there uses in the background: an unmount first lets
    /// queued uploads finish, which the caller (a destroy) does not wait
    /// for. Safe to repeat.
    ///
    /// The node is the one the workload's own adapter names. Should the
    /// control plane stop before that background sync ran, the control
    /// plane's own mounts and every worker's are dropped by a reconcile
    /// after it starts again.
    pub async fn detach(self: &Arc<Self>, workload: WorkloadRef) -> Result<u64, DriveError> {
        let node = match self.adapter(workload.kind) {
            Some(adapter) => adapter
                .placements(&[workload.id])
                .await?
                .into_iter()
                .next()
                .map(|placement| placement.node_id),
            None => None,
        };
        let removed = drive_attachments::Entity::delete_many()
            .filter(drive_attachments::Column::WorkloadKind.eq(workload.kind.as_str()))
            .filter(drive_attachments::Column::WorkloadId.eq(workload.id))
            .exec(self.db.as_ref())
            .await
            .map_err(DriveError::db("detaching drives"))?
            .rows_affected;
        if let (true, Some(node)) = (removed > 0, node) {
            let service = Arc::clone(self);
            tokio::spawn(async move {
                if let Err(error) = service.sync_node(node).await {
                    warn!(node = %node_label(node), %error, "drives not released after a detach; the next reconcile retries");
                }
            });
        }
        Ok(removed)
    }

    /// What `workload` attaches.
    pub async fn attachments_of(
        &self,
        workload: WorkloadRef,
    ) -> Result<Vec<DriveAttachment>, DriveError> {
        let rows = drive_attachments::Entity::find()
            .filter(drive_attachments::Column::WorkloadKind.eq(workload.kind.as_str()))
            .filter(drive_attachments::Column::WorkloadId.eq(workload.id))
            .find_also_related(drives::Entity)
            .order_by_asc(drive_attachments::Column::Id)
            .limit(MAX_ATTACHMENTS as u64)
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("loading a workload's drives"))?;
        Ok(rows
            .into_iter()
            .filter_map(|(attachment, drive)| {
                drive.map(|drive| DriveAttachment {
                    drive_id: drive.id,
                    name: drive.name,
                    mount_path: attachment.mount_path,
                    read_only: attachment.read_only,
                })
            })
            .collect())
    }

    // ── Nodes ───────────────────────────────────────────────────────────

    async fn placements_of(
        &self,
        rows: &[drive_attachments::Model],
    ) -> Result<HashMap<WorkloadRef, WorkloadPlacement>, DriveError> {
        let mut by_kind: BTreeMap<WorkloadKind, BTreeSet<i64>> = BTreeMap::new();
        for row in rows {
            if let Some(workload) = workload_of(row) {
                by_kind
                    .entry(workload.kind)
                    .or_default()
                    .insert(workload.id);
            }
        }
        let mut placements = HashMap::new();
        for (kind, ids) in by_kind {
            let Some(adapter) = self.adapter(kind) else {
                continue;
            };
            let ids: Vec<i64> = ids.into_iter().collect();
            for placement in adapter.placements(&ids).await? {
                placements.insert(placement.workload, placement);
            }
        }
        Ok(placements)
    }

    /// The drives live workloads on `node` attach.
    async fn drives_wanted_on(&self, node: Option<i32>) -> Result<BTreeSet<i64>, DriveError> {
        let adapters: Vec<_> = match self.adapters.read() {
            Ok(adapters) => adapters.values().cloned().collect(),
            Err(poisoned) => poisoned.into_inner().values().cloned().collect(),
        };
        let mut wanted = BTreeSet::new();
        for adapter in adapters {
            let workloads = adapter.attached_on(node).await?;
            if workloads.is_empty() {
                continue;
            }
            let drive_ids: Vec<i64> = drive_attachments::Entity::find()
                .select_only()
                .column(drive_attachments::Column::DriveId)
                .distinct()
                .filter(drive_attachments::Column::WorkloadKind.eq(adapter.kind().as_str()))
                .filter(drive_attachments::Column::WorkloadId.is_in(workloads))
                .into_tuple()
                .all(self.db.as_ref())
                .await
                .map_err(DriveError::db("loading the drives attached on a node"))?;
            wanted.extend(drive_ids);
        }
        Ok(wanted)
    }

    /// Forgets the attachments of workloads that are gone, and says which
    /// nodes have live ones. Reads the attachments a page at a time.
    async fn review_attachments(&self) -> Result<BTreeSet<Option<i32>>, DriveError> {
        let mut nodes = BTreeSet::new();
        let mut removed = 0;
        let mut after = 0;
        loop {
            let rows = drive_attachments::Entity::find()
                .filter(drive_attachments::Column::Id.gt(after))
                .order_by_asc(drive_attachments::Column::Id)
                .limit(RECONCILE_PAGE_SIZE)
                .all(self.db.as_ref())
                .await
                .map_err(DriveError::db("loading drive attachments"))?;
            let Some(last) = rows.last() else { break };
            after = last.id;
            let placements = self.placements_of(&rows).await?;
            let mut gone = Vec::new();
            for row in &rows {
                let workload = workload_of(row);
                match workload.and_then(|w| placements.get(&w)) {
                    Some(placement) if placement.live => {
                        nodes.insert(placement.node_id);
                    }
                    Some(_) => gone.push(row.id),
                    // No row of that workload at all, as its own adapter says.
                    None if workload.is_some_and(|w| self.adapter(w.kind).is_some()) => {
                        gone.push(row.id)
                    }
                    None => {}
                }
            }
            if !gone.is_empty() {
                removed += drive_attachments::Entity::delete_many()
                    .filter(drive_attachments::Column::Id.is_in(gone))
                    .exec(self.db.as_ref())
                    .await
                    .map_err(DriveError::db(
                        "removing the attachments of removed workloads",
                    ))?
                    .rows_affected;
            }
        }
        if removed > 0 {
            info!(
                removed,
                "removed drive attachments of workloads that no longer exist"
            );
        }
        Ok(nodes)
    }

    /// Active workers this process has not exchanged drives with yet.
    async fn unvisited_workers(&self) -> Result<Vec<i32>, DriveError> {
        let known = self.unvisited.lock().ok().and_then(|set| set.clone());
        if known.as_ref().is_some_and(BTreeSet::is_empty) {
            return Ok(Vec::new());
        }
        let mut query = nodes::Entity::find()
            .select_only()
            .columns([nodes::Column::Id, nodes::Column::Status]);
        if let Some(known) = known {
            query = query.filter(nodes::Column::Id.is_in(known));
        }
        let rows: Vec<(i32, String)> = query
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("listing the workers to check for drives"))?;
        if let Ok(mut unvisited) = self.unvisited.lock() {
            *unvisited = Some(rows.iter().map(|(id, _)| *id).collect());
        }
        // One that is offline is asked when it is back.
        Ok(rows
            .into_iter()
            .filter(|(_, status)| status != "offline")
            .map(|(id, _)| id)
            .collect())
    }

    fn mark_visited(&self, node: Option<i32>) {
        if let (Some(id), Ok(mut unvisited)) = (node, self.unvisited.lock()) {
            if let Some(unvisited) = unvisited.as_mut() {
                unvisited.remove(&id);
            }
        }
    }

    /// Refuses what no mount attempt could fix, as its own error and before
    /// anything is recorded: a source that may not go to `node`, or one that
    /// cannot hold a drive.
    async fn check_placement(
        &self,
        node: Option<i32>,
        attachments: &[DriveAttachment],
    ) -> Result<(), DriveError> {
        let rows = drives::Entity::find()
            .filter(drives::Column::Id.is_in(attachments.iter().map(|a| a.drive_id)))
            .find_also_related(s3_sources::Entity)
            .order_by_asc(drives::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("checking the drives to attach"))?;
        for (drive, source) in rows {
            let source = source.ok_or(DriveError::SourceNotFound {
                s3_source_id: drive.s3_source_id,
            })?;
            usable_source(&source)?;
            worker_may_mount(&drive, &source, node)?;
            if let Some(node_id) = node {
                info!(
                    node_id,
                    drive_id = drive.id,
                    drive = %drive.name,
                    s3_source_id = source.id,
                    s3_source = %source.name,
                    "a worker node receives the full credential of an S3 source to mount a drive (worker credentials: allow_full)"
                );
            }
        }
        Ok(())
    }

    async fn specs(
        &self,
        node: Option<i32>,
        drive_ids: &BTreeSet<i64>,
    ) -> Result<(Vec<DriveSpec>, Vec<DriveMountStatus>), DriveError> {
        if drive_ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let rows = drives::Entity::find()
            .filter(drives::Column::Id.is_in(drive_ids.iter().copied()))
            .find_also_related(s3_sources::Entity)
            .order_by_asc(drives::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(DriveError::db("loading the drives of a node"))?;
        let mut specs = Vec::with_capacity(rows.len());
        let mut refused = Vec::new();
        for (drive, source) in rows {
            let spec = source
                .ok_or(DriveError::SourceNotFound {
                    s3_source_id: drive.s3_source_id,
                })
                .and_then(|source| self.spec(&drive, &source, node));
            match spec {
                Ok(spec) => specs.push(spec),
                Err(error) => refused.push(DriveMountStatus {
                    drive_id: drive.id,
                    name: drive.name,
                    mounted: false,
                    error: Some(error.into_reason()),
                }),
            }
        }
        Ok((specs, refused))
    }

    /// What a node needs to mount `drive`, credential included.
    fn spec(
        &self,
        drive: &drives::Model,
        source: &s3_sources::Model,
        node: Option<i32>,
    ) -> Result<DriveSpec, DriveError> {
        usable_source(source)?;
        worker_may_mount(drive, source, node)?;
        let decrypt = |field: &'static str, value: &str| {
            self.encryption
                .decrypt_string(value)
                .map_err(|error| DriveError::Credential {
                    s3_source_id: source.id,
                    field,
                    reason: error.to_string(),
                })
        };
        let endpoint = source.endpoint_url();
        Ok(DriveSpec {
            drive_id: drive.id,
            name: drive.name.clone(),
            source: DriveSource {
                force_path_style: source
                    .effective_path_style(endpoint.is_some())
                    .force_path_style,
                endpoint,
                region: source.region.clone(),
                bucket: source.bucket_name.clone(),
                prefix: drive.prefix.clone(),
                access_key_id: decrypt("access key id", &source.access_key_id)?,
                secret_access_key: decrypt("secret key", &source.secret_key)?,
                session_token: None,
            },
        })
    }

    /// Make `node` hold exactly the drives its live workloads attach. One
    /// status per drive it should hold.
    pub async fn sync_node(&self, node: Option<i32>) -> Result<Vec<DriveMountStatus>, DriveError> {
        let nodes = self.nodes.get().ok_or(DriveError::NoNodeRuntime)?.clone();
        let lock = self.node_lock(node);
        let _guard = lock.lock().await;
        let wanted = self.drives_wanted_on(node).await?;
        self.sync_locked(nodes.as_ref(), node, &wanted).await
    }

    async fn sync_locked(
        &self,
        nodes: &dyn DriveNodes,
        node: Option<i32>,
        wanted: &BTreeSet<i64>,
    ) -> Result<Vec<DriveMountStatus>, DriveError> {
        let (specs, mut statuses) = self.specs(node, wanted).await?;
        if !specs.is_empty() {
            self.mark_held(node, true);
        }
        let report = nodes.sync(node, &specs).await?;
        self.mark_visited(node);
        if !report.unreleased.is_empty() {
            warn!(
                node = %node_label(node),
                drive_ids = ?report.unreleased,
                "a node could not let go of drives nothing uses there; the next reconcile tells it again"
            );
        }
        self.mark_held(node, !specs.is_empty() || !report.unreleased.is_empty());
        statuses.extend(report.drives);
        Ok(statuses)
    }

    /// One pass over every node that holds, or should hold, a drive:
    /// remounts what died, unmounts what nothing uses any more, and forgets
    /// the attachments of workloads that are gone. Returns how many nodes
    /// could not be brought in line.
    pub async fn reconcile(&self) -> Result<usize, DriveError> {
        if self.nodes.get().is_none() {
            return Ok(0);
        }
        let mut targets = self.review_attachments().await?;
        if let Ok(held) = self.held.lock() {
            targets.extend(held.iter().copied());
        }
        for worker in self.unvisited_workers().await? {
            if targets.contains(&Some(worker)) {
                continue;
            }
            // Nothing says it holds a drive, so a worker that cannot answer
            // (an agent from before drives) is no failure.
            if let Err(error) = self.sync_node(Some(worker)).await {
                debug!(node_id = worker, %error, "worker not checked for unused drives yet");
            }
        }
        let mut failed = 0;
        for node in targets {
            // The set is read again under the node's lock: a create that
            // attached meanwhile is not undone by this pass.
            match self.sync_node(node).await {
                Ok(statuses) => {
                    for status in statuses.iter().filter(|s| !s.mounted) {
                        warn!(
                            node = %node_label(node),
                            drive_id = status.drive_id,
                            drive = %status.name,
                            reason = status.error.as_deref().unwrap_or("unknown"),
                            "drive is not mounted"
                        );
                    }
                    failed += usize::from(statuses.iter().any(|status| !status.mounted));
                }
                Err(error) => {
                    failed += 1;
                    warn!(node = %node_label(node), %error, "drives of a node could not be brought in line");
                }
            }
        }
        Ok(failed)
    }

    /// Whether drives can be used, and what is missing when not.
    pub async fn capability(&self, node: Option<i32>) -> Result<DrivesCapability, DriveError> {
        // Node 0 is the control plane, as everywhere a node id is typed in.
        let node = node.filter(|id| *id != 0);
        let host = match self.nodes.get() {
            Some(nodes) => nodes.capability(node).await,
            None => DriveHostCapability::unavailable(DriveError::NoNodeRuntime.to_string(), None),
        };
        let sources = self.sources().await?;
        let (reason, setup_path) = if sources.is_empty() {
            (
                Some(DriveError::NoSource.to_string()),
                Some(SOURCES_SETUP_PATH.to_string()),
            )
        } else if !sources.iter().any(|source| usable_source(source).is_ok()) {
            (
                Some(DriveError::NoUsableSource.to_string()),
                Some(SOURCES_SETUP_PATH.to_string()),
            )
        } else if let (Some(_), false) = (
            node,
            sources
                .iter()
                .any(|source| usable_source(source).is_ok() && allows_workers(source)),
        ) {
            (
                Some(
                    DriveError::NoWorkerSource {
                        node: node_label(node),
                    }
                    .to_string(),
                ),
                Some(SOURCES_SETUP_PATH.to_string()),
            )
        } else if !host.available {
            (host.reason.clone(), None)
        } else {
            (None, None)
        };
        Ok(DrivesCapability {
            configured: reason.is_none(),
            reason,
            setup_path,
            host,
        })
    }
}

fn allows_workers(source: &s3_sources::Model) -> bool {
    source.worker_credentials == s3_sources::WORKER_CREDENTIALS_ALLOW_FULL
}

/// A worker mounts a drive with the source's own credential, which it only
/// receives when the operator allowed that for the source (ADR-102).
fn worker_may_mount(
    drive: &drives::Model,
    source: &s3_sources::Model,
    node: Option<i32>,
) -> Result<(), DriveError> {
    if node.is_some() && !allows_workers(source) {
        return Err(DriveError::WorkerCredentialRefused {
            drive: drive.name.clone(),
            source_name: source.name.clone(),
            node: node_label(node),
        });
    }
    Ok(())
}

/// A drive is mounted for hours and needs a credential that lasts as long.
fn usable_source(source: &s3_sources::Model) -> Result<(), DriveError> {
    let reason = if source.managed_by_cloud {
        "it is managed by Temps Cloud, whose credentials are temporary"
    } else if source
        .session_token
        .as_deref()
        .is_some_and(|t| !t.is_empty())
        || source.credentials_expire_at.is_some()
    {
        "its credential is temporary, and a drive stays mounted longer than it lasts"
    } else {
        return Ok(());
    };
    Err(DriveError::UnsupportedSource {
        s3_source_id: source.id,
        name: source.name.clone(),
        reason: reason.to_string(),
    })
}

fn workload_of(row: &drive_attachments::Model) -> Option<WorkloadRef> {
    let kind = row.workload_kind.parse().ok()?;
    Some(WorkloadRef::new(kind, row.workload_id))
}

fn drive_of(drive: drives::Model, source: &s3_sources::Model, attachments: u64) -> Drive {
    Drive {
        id: drive.id,
        public_id: drive.public_id,
        name: drive.name,
        user_id: drive.user_id,
        s3_source_id: drive.s3_source_id,
        s3_source_name: source.name.clone(),
        bucket: source.bucket_name.clone(),
        prefix: drive.prefix,
        created_at: drive.created_at,
        attachments,
    }
}

pub fn generate_public_id() -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    format!("{PUBLIC_ID_PREFIX}{}", hex::encode(bytes))
}

/// `<the source's own path>/drives/<public id>`: a drive never reaches the
/// rest of what the source stores in its bucket (backups, other drives).
pub fn drive_prefix(bucket_path: &str, public_id: &str) -> String {
    let base: Vec<&str> = bucket_path
        .split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect();
    if base.is_empty() {
        format!("drives/{public_id}")
    } else {
        format!("{}/drives/{public_id}", base.join("/"))
    }
}

pub fn normalize_pagination(page: Option<u64>, page_size: Option<u64>) -> (u64, u64) {
    let page = temps_core::pagination::clamp_page(page);
    let page_size = page_size
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE);
    (page, page_size)
}

#[cfg(test)]
mod tests;
