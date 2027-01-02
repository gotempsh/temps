// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The drive service against a real database: every query it makes runs
//! against the migrated schema. Skipped when no database can be started.

use std::sync::Mutex as StdMutex;

use async_trait::async_trait;
use temps_entities::s3_sources::S3SourceCredentials;
use temps_test_utils::TestDatabase;

use super::*;
use crate::adapter::WorkloadPlacement;
use crate::spec::DriveSyncReport;

const SECRET: &str = "s3cr3t-access-key-value";

/// Sandboxes as a test knows them: id -> (node, live).
#[derive(Default)]
struct Workloads(StdMutex<HashMap<i64, (Option<i32>, bool)>>);

impl Workloads {
    fn place(&self, id: i64, node: Option<i32>, live: bool) {
        self.0.lock().unwrap().insert(id, (node, live));
    }
}

#[async_trait]
impl DriveWorkloadAdapter for Workloads {
    fn kind(&self) -> WorkloadKind {
        WorkloadKind::Sandbox
    }

    async fn placements(&self, ids: &[i64]) -> Result<Vec<WorkloadPlacement>, DriveError> {
        let known = self.0.lock().unwrap();
        Ok(ids
            .iter()
            .filter_map(|id| {
                known.get(id).map(|(node_id, live)| WorkloadPlacement {
                    workload: sandbox(*id),
                    public_id: format!("sbx_{id}"),
                    node_id: *node_id,
                    live: *live,
                })
            })
            .collect())
    }

    async fn attached_on(&self, node: Option<i32>) -> Result<Vec<i64>, DriveError> {
        let known = self.0.lock().unwrap();
        Ok(known
            .iter()
            .filter(|(_, (on, live))| *live && *on == node)
            .map(|(id, _)| *id)
            .collect())
    }
}

/// Nodes that record what they were asked to hold.
#[derive(Default)]
struct Nodes {
    syncs: StdMutex<Vec<(Option<i32>, Vec<DriveSpec>)>>,
    /// Drives that "fail to mount", with the reason a node would give.
    failing: StdMutex<HashMap<i64, String>>,
    /// Drives each node says it could not unmount.
    stuck: StdMutex<HashMap<Option<i32>, Vec<i64>>>,
    /// Nodes that do not answer.
    silent: StdMutex<HashSet<i32>>,
}

impl Nodes {
    fn times_asked(&self, node: Option<i32>) -> usize {
        let syncs = self.syncs.lock().unwrap();
        syncs.iter().filter(|(asked, _)| *asked == node).count()
    }

    fn last(&self, node: Option<i32>) -> Option<Vec<DriveSpec>> {
        let syncs = self.syncs.lock().unwrap();
        syncs
            .iter()
            .rev()
            .find(|(n, _)| *n == node)
            .map(|(_, s)| s.clone())
    }
}

#[async_trait]
impl DriveNodes for Nodes {
    async fn sync(
        &self,
        node: Option<i32>,
        drives: &[DriveSpec],
    ) -> Result<DriveSyncReport, DriveError> {
        self.syncs.lock().unwrap().push((node, drives.to_vec()));
        if node.is_some_and(|id| self.silent.lock().unwrap().contains(&id)) {
            return Err(DriveError::NodeSync {
                node: node_label(node),
                reason: "no route".to_string(),
            });
        }
        let failing = self.failing.lock().unwrap();
        let unreleased = self.stuck.lock().unwrap().get(&node).cloned();
        let drives = drives
            .iter()
            .map(|spec| DriveMountStatus {
                drive_id: spec.drive_id,
                name: spec.name.clone(),
                mounted: !failing.contains_key(&spec.drive_id),
                error: failing.get(&spec.drive_id).cloned(),
            })
            .collect();
        Ok(DriveSyncReport {
            drives,
            unreleased: unreleased.unwrap_or_default(),
        })
    }

    async fn capability(&self, node: Option<i32>) -> DriveHostCapability {
        match node {
            None => DriveHostCapability {
                available: true,
                reason: None,
                setup_command: None,
                mounter_version: Some("v-test".to_string()),
            },
            Some(id) => DriveHostCapability::unavailable(format!("node {id} is a test"), None),
        }
    }
}

struct Rig {
    _database: TestDatabase,
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    service: Arc<DriveService>,
    workloads: Arc<Workloads>,
    nodes: Arc<Nodes>,
}

fn sandbox(id: i64) -> WorkloadRef {
    WorkloadRef::new(WorkloadKind::Sandbox, id)
}

fn owner(user_id: i32) -> DriveViewer {
    DriveViewer {
        user_id,
        sees_all: false,
    }
}

fn wants(drive: &str) -> RequestedAttachment {
    RequestedAttachment {
        drive: drive.to_string(),
        mount_path: None,
        read_only: false,
    }
}

/// `None` when no database can be started here; the test then passes
/// without running, as every database test in this workspace does.
async fn rig() -> Option<Rig> {
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) => {
            assert!(
                temps_test_utils::is_container_runtime_unavailable(&error.to_string()),
                "the test database could not be set up: {error}"
            );
            println!("Database not available, skipping test: {error}");
            return None;
        }
    };
    let db = database.connection_arc();
    for id in [1, 2] {
        database
            .execute_sql(&format!(
                "INSERT INTO users (id, name, email, email_verified, created_at, updated_at) VALUES \
                 ({id}, 'User {id}', 'user{id}@example.com', true, now(), now())"
            ))
            .await
            .unwrap();
    }
    let encryption = Arc::new(EncryptionService::new_from_password("drive-tests"));
    let service = Arc::new(DriveService::new(db.clone(), encryption.clone()));
    let workloads = Arc::new(Workloads::default());
    let nodes = Arc::new(Nodes::default());
    service.register_adapter(workloads.clone());
    service.set_nodes(nodes.clone());
    Some(Rig {
        _database: database,
        db,
        encryption,
        service,
        workloads,
        nodes,
    })
}

impl Rig {
    async fn source(&self, name: &str, bucket_path: &str, is_default: bool) -> s3_sources::Model {
        temps_entities::s3_sources::insert_encrypted(
            self.db.as_ref(),
            &self.encryption,
            S3SourceCredentials {
                name: name.to_string(),
                bucket_name: "bucket".to_string(),
                bucket_path: bucket_path.to_string(),
                access_key_id: "access-key".to_string(),
                secret_key: SECRET.to_string(),
                session_token: None,
                credentials_expire_at: None,
                region: "us-east-1".to_string(),
                endpoint: Some("http://store.internal:9000".to_string()),
                force_path_style: Some(true),
            },
            is_default,
            false,
            None,
        )
        .await
        .unwrap()
    }

    async fn set_source(&self, id: i32, assignment: &str) {
        self._database
            .execute_sql(&format!(
                "UPDATE s3_sources SET {assignment} WHERE id = {id}"
            ))
            .await
            .unwrap();
    }

    async fn attachment_count(&self) -> u64 {
        drive_attachments::Entity::find()
            .count(self.db.as_ref())
            .await
            .unwrap()
    }

    /// Attach `drive` to sandbox `id` on `node`, as a create does.
    async fn attach(&self, id: i64, node: Option<i32>, drive: &str) -> Result<(), DriveError> {
        self.workloads.place(id, node, true);
        let resolved = self.service.resolve(owner(1), &[wants(drive)]).await?;
        self.service.attach(sandbox(id), node, &resolved).await
    }
}

#[tokio::test]
async fn a_drive_is_created_under_its_source_with_a_prefix_of_its_own() {
    let Some(rig) = rig().await else { return };
    let source = rig.source("store", "/team/a/", true).await;

    let drive = rig.service.create(1, "datasets", None).await.unwrap();

    assert!(drive.public_id.starts_with(PUBLIC_ID_PREFIX));
    assert_eq!(drive.prefix, format!("team/a/drives/{}", drive.public_id));
    assert_eq!(
        (drive.s3_source_id, drive.bucket.as_str()),
        (source.id, "bucket")
    );
    assert_eq!((drive.user_id, drive.attachments), (Some(1), 0));
    // Found by name and by public id, with nothing using it yet.
    for reference in ["datasets", drive.public_id.as_str()] {
        let (found, uses) = rig.service.get(owner(1), reference).await.unwrap();
        assert_eq!((found.id, uses.len()), (drive.id, 0));
    }
}

#[tokio::test]
async fn names_are_validated_and_unique_per_owner() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;

    for bad in [
        "",
        "A",
        "Bad Name",
        "-x",
        "drv_looks-like-an-id",
        "capability",
    ] {
        assert!(
            matches!(
                rig.service.create(1, bad, None).await,
                Err(DriveError::InvalidName { name }) if name == bad
            ),
            "{bad:?}"
        );
    }
    rig.service.create(1, "shared", None).await.unwrap();
    assert!(matches!(
        rig.service.create(1, "shared", None).await,
        Err(DriveError::NameTaken { user_id: 1, name }) if name == "shared"
    ));
    // Another user's drive of the same name is another drive.
    let theirs = rig.service.create(2, "shared", None).await.unwrap();
    assert_eq!(theirs.user_id, Some(2));
}

#[tokio::test]
async fn the_source_must_exist_be_chosen_and_hold_a_lasting_credential() {
    let Some(rig) = rig().await else { return };
    assert!(matches!(
        rig.service.create(1, "d1", None).await,
        Err(DriveError::NoSource)
    ));
    assert!(matches!(
        rig.service.create(1, "d1", Some(999_999)).await,
        Err(DriveError::SourceNotFound {
            s3_source_id: 999_999
        })
    ));

    // Two usable sources and no default: the caller must say which.
    let first = rig.source("first", "", false).await;
    let second = rig.source("second", "", false).await;
    rig.set_source(first.id, "is_default = false").await;
    rig.set_source(second.id, "is_default = false").await;
    assert!(matches!(
        rig.service.create(1, "d1", None).await,
        Err(DriveError::AmbiguousSource)
    ));
    let chosen = rig.service.create(1, "d1", Some(second.id)).await.unwrap();
    assert_eq!(chosen.s3_source_id, second.id);

    // One managed elsewhere cannot hold a drive, even when named.
    rig.set_source(first.id, "managed_by_cloud = true").await;
    assert!(matches!(
        rig.service.create(1, "d2", Some(first.id)).await,
        Err(DriveError::UnsupportedSource { s3_source_id, .. }) if s3_source_id == first.id
    ));
    // ...and is not a candidate: the other one is now the only choice.
    let only = rig.service.create(1, "d2", None).await.unwrap();
    assert_eq!(only.s3_source_id, second.id);

    // With none left that can, the caller is not told to add a first one.
    rig.set_source(second.id, "managed_by_cloud = true").await;
    assert!(matches!(
        rig.service.create(1, "d3", None).await,
        Err(DriveError::NoUsableSource)
    ));
}

#[tokio::test]
async fn a_drive_is_its_owners_and_an_administrator_sees_all() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let mine = rig.service.create(1, "mine", None).await.unwrap();
    let theirs = rig.service.create(2, "theirs", None).await.unwrap();

    let (listed, total) = rig.service.list(owner(1), None, None).await.unwrap();
    assert_eq!((total, listed.len(), listed[0].id), (1, 1, mine.id));
    for reference in ["theirs", theirs.public_id.as_str()] {
        assert!(
            matches!(
                rig.service.get(owner(1), reference).await,
                Err(DriveError::NotFound { drive }) if drive == reference
            ),
            "{reference}"
        );
        assert!(matches!(
            rig.service.delete(owner(1), reference).await,
            Err(DriveError::NotFound { .. })
        ));
    }

    let admin = DriveViewer {
        user_id: 1,
        sees_all: true,
    };
    let (all, total) = rig.service.list(admin, Some(1), Some(1)).await.unwrap();
    assert_eq!((total, all.len()), (2, 1));
    let (found, _) = rig.service.get(admin, &theirs.public_id).await.unwrap();
    assert_eq!(found.id, theirs.id);
}

#[tokio::test]
async fn attachments_get_a_default_path_and_may_not_repeat_or_overlap() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let a = rig.service.create(1, "a-drive", None).await.unwrap();
    rig.service.create(1, "b-drive", None).await.unwrap();

    let resolved = rig
        .service
        .resolve(
            owner(1),
            &[
                wants("a-drive"),
                RequestedAttachment {
                    drive: "b-drive".to_string(),
                    mount_path: Some("/data/in/".to_string()),
                    read_only: true,
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            resolved[0].drive_id,
            resolved[0].mount_path.as_str(),
            resolved[0].read_only
        ),
        (a.id, "/mnt/drives/a-drive", false)
    );
    assert_eq!(
        (resolved[1].mount_path.as_str(), resolved[1].read_only),
        ("/data/in", true)
    );

    assert!(rig.service.resolve(owner(1), &[]).await.unwrap().is_empty());
    assert!(matches!(
        rig.service.resolve(owner(1), &[wants("nope")]).await,
        Err(DriveError::NotFound { drive }) if drive == "nope"
    ));
    // The other user cannot attach a drive that is not theirs.
    assert!(matches!(
        rig.service.resolve(owner(2), &[wants("a-drive")]).await,
        Err(DriveError::NotFound { .. })
    ));
    assert!(matches!(
        rig.service
            .resolve(owner(1), &[wants("a-drive"), wants(&a.public_id)])
            .await,
        Err(DriveError::DuplicateDrive { .. })
    ));
    let nested = RequestedAttachment {
        drive: "b-drive".to_string(),
        mount_path: Some("/mnt/drives/a-drive/inner".to_string()),
        read_only: false,
    };
    assert!(matches!(
        rig.service
            .resolve(owner(1), &[wants("a-drive"), nested])
            .await,
        Err(DriveError::OverlappingMountPaths { .. })
    ));
    let many = vec![wants("a-drive"); MAX_ATTACHMENTS + 1];
    assert!(matches!(
        rig.service.resolve(owner(1), &many).await,
        Err(DriveError::TooManyAttachments { requested, max })
            if requested == MAX_ATTACHMENTS + 1 && max == MAX_ATTACHMENTS
    ));
}

#[tokio::test]
async fn attaching_on_the_control_plane_sends_it_the_drive_with_the_credential() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "base", true).await;
    let drive = rig.service.create(1, "shared", None).await.unwrap();

    rig.attach(10, None, "shared").await.unwrap();

    let sent = rig.nodes.last(None).unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (sent[0].drive_id, sent[0].name.as_str()),
        (drive.id, "shared")
    );
    let source = &sent[0].source;
    assert_eq!(source.bucket, "bucket");
    assert_eq!(source.prefix, drive.prefix);
    assert_eq!(
        source.endpoint.as_deref(),
        Some("http://store.internal:9000")
    );
    // Decrypted for the node; stored encrypted.
    assert_eq!(
        (
            source.access_key_id.as_str(),
            source.secret_access_key.as_str()
        ),
        ("access-key", SECRET)
    );

    let (found, uses) = rig.service.get(owner(1), "shared").await.unwrap();
    assert_eq!(found.attachments, 1);
    assert_eq!(uses[0].workload_public_id.as_deref(), Some("sbx_10"));
    assert_eq!(
        (uses[0].node_id, uses[0].mount_path.as_str()),
        (None, "/mnt/drives/shared")
    );
    let held = rig.service.attachments_of(sandbox(10)).await.unwrap();
    assert_eq!((held.len(), held[0].drive_id), (1, drive.id));
    assert!(rig
        .service
        .attachments_of(sandbox(11))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_worker_gets_the_credential_only_when_the_source_allows_it() {
    let Some(rig) = rig().await else { return };
    let source = rig.source("store", "", true).await;
    rig.service.create(1, "shared", None).await.unwrap();

    // Scoped, the default: refused as itself, nothing recorded, nothing sent.
    let refused = rig.attach(20, Some(3), "shared").await.unwrap_err();
    assert!(
        matches!(&refused, DriveError::WorkerCredentialRefused { drive, source_name, node }
            if drive == "shared" && source_name == "store" && node == "node 3"),
        "{refused}"
    );
    assert_eq!(rig.attachment_count().await, 0);
    assert!(rig.nodes.last(Some(3)).is_none());

    rig.set_source(source.id, "worker_credentials = 'allow_full'")
        .await;
    rig.attach(20, Some(3), "shared").await.unwrap();
    let sent = rig.nodes.last(Some(3)).unwrap();
    assert_eq!(sent[0].source.secret_access_key, SECRET);
    // The control plane holds nothing for a sandbox that is on node 3.
    assert!(rig.nodes.last(None).is_none());
}

#[tokio::test]
async fn a_drive_the_node_cannot_mount_is_not_left_attached() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let drive = rig.service.create(1, "shared", None).await.unwrap();
    rig.nodes
        .failing
        .lock()
        .unwrap()
        .insert(drive.id, "the mounter exited".to_string());

    let error = rig.attach(30, None, "shared").await.unwrap_err();

    assert!(
        matches!(&error, DriveError::MountFailed { drive_id, name, reason }
            if *drive_id == drive.id && name == "shared"
                && reason == "on the control plane: the mounter exited"),
        "{error}"
    );
    assert_eq!(rig.attachment_count().await, 0);
}

#[tokio::test]
async fn a_workload_kind_without_an_adapter_cannot_attach() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    rig.service.create(1, "shared", None).await.unwrap();
    let resolved = rig
        .service
        .resolve(owner(1), &[wants("shared")])
        .await
        .unwrap();

    let job = WorkloadRef::new(WorkloadKind::Job, 1);
    assert!(matches!(
        rig.service.attach(job, None, &resolved).await,
        Err(DriveError::UnsupportedWorkload { kind }) if kind == "job"
    ));
    assert_eq!(rig.attachment_count().await, 0);
}

#[tokio::test]
async fn an_attached_drive_cannot_be_deleted_and_deleting_one_leaves_the_others() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let used = rig.service.create(1, "used", None).await.unwrap();
    let other = rig.service.create(1, "other", None).await.unwrap();
    rig.attach(40, None, "used").await.unwrap();

    assert!(matches!(
        rig.service.delete(owner(1), "used").await,
        Err(DriveError::InUse { drive_id, attachments: 1, .. }) if drive_id == used.id
    ));

    // Deleting the unused drive removes that row and nothing else: the
    // used drive and its attachment are untouched.
    let deleted = rig.service.delete(owner(1), "other").await.unwrap();
    assert_eq!(deleted.id, other.id);
    assert!(matches!(
        rig.service.get(owner(1), "other").await,
        Err(DriveError::NotFound { .. })
    ));
    let (kept, uses) = rig.service.get(owner(1), "used").await.unwrap();
    assert_eq!((kept.id, uses.len()), (used.id, 1));
}

#[tokio::test]
async fn detaching_releases_the_drive_on_the_workloads_node_only() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let drive = rig.service.create(1, "shared", None).await.unwrap();
    rig.attach(50, None, "shared").await.unwrap();
    rig.attach(51, None, "shared").await.unwrap();

    // One of two users on the node goes: the node keeps the drive.
    assert_eq!(rig.service.detach(sandbox(50)).await.unwrap(), 1);
    assert!(rig
        .service
        .attachments_of(sandbox(50))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        rig.service.attachments_of(sandbox(51)).await.unwrap().len(),
        1
    );
    let kept = rig.service.sync_node(None).await.unwrap();
    assert_eq!((kept.len(), kept[0].drive_id), (1, drive.id));

    // The last one goes: the node is told to hold nothing.
    assert_eq!(rig.service.detach(sandbox(51)).await.unwrap(), 1);
    assert!(rig.service.sync_node(None).await.unwrap().is_empty());
    assert_eq!(rig.nodes.last(None).unwrap(), Vec::new());
    // Repeating it is harmless.
    assert_eq!(rig.service.detach(sandbox(51)).await.unwrap(), 0);
}

#[tokio::test]
async fn reconcile_forgets_destroyed_workloads_and_keeps_the_living() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let drive = rig.service.create(1, "shared", None).await.unwrap();
    rig.attach(60, None, "shared").await.unwrap();
    rig.attach(61, None, "shared").await.unwrap();

    // Sandbox 60 is destroyed without a detach (its control plane stopped).
    rig.workloads.place(60, None, false);
    assert_eq!(rig.service.reconcile().await.unwrap(), 0);

    assert!(rig
        .service
        .attachments_of(sandbox(60))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        rig.service.attachments_of(sandbox(61)).await.unwrap().len(),
        1
    );
    let held = rig.nodes.last(None).unwrap();
    assert_eq!((held.len(), held[0].drive_id), (1, drive.id));

    // A stopped sandbox is still live: it keeps its drive.
    rig.workloads.place(61, None, true);
    rig.service.reconcile().await.unwrap();
    assert_eq!(rig.attachment_count().await, 1);

    // The last one goes: the node ends up holding nothing.
    rig.workloads.place(61, None, false);
    rig.service.reconcile().await.unwrap();
    assert_eq!(rig.attachment_count().await, 0);
    assert_eq!(rig.nodes.last(None).unwrap(), Vec::new());
}

#[tokio::test]
async fn capability_says_what_is_missing_and_where_to_fix_it() {
    let Some(rig) = rig().await else { return };

    let none = rig.service.capability(None).await.unwrap();
    assert!(!none.configured);
    assert_eq!(none.setup_path.as_deref(), Some(SOURCES_SETUP_PATH));
    assert!(none.reason.unwrap().contains("no S3 source"));

    let source = rig.source("store", "", true).await;
    // Node 0 is the control plane, like `None`.
    for node in [None, Some(0)] {
        let ready = rig.service.capability(node).await.unwrap();
        assert!(ready.configured && ready.host.available, "{node:?}");
        assert_eq!((ready.reason, ready.setup_path), (None, None));
    }
    // A worker needs a source that may be sent to it, which none is at first.
    let scoped = rig.service.capability(Some(4)).await.unwrap();
    assert!(!scoped.configured);
    let reason = scoped.reason.unwrap();
    assert!(
        reason.contains("allow_full") && reason.contains("node 4"),
        "{reason}"
    );
    assert_eq!(scoped.setup_path.as_deref(), Some(SOURCES_SETUP_PATH));
    rig.set_source(source.id, "worker_credentials = 'allow_full'")
        .await;
    let worker = rig.service.capability(Some(4)).await.unwrap();
    assert!(!worker.configured);
    assert_eq!(worker.reason.as_deref(), Some("node 4 is a test"));
    assert_eq!(worker.setup_path, None);
}

#[tokio::test]
async fn a_workload_starts_again_only_with_its_drives_mounted() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let drive = rig.service.create(1, "shared", None).await.unwrap();
    rig.attach(7, None, "shared").await.unwrap();

    rig.service.ready_to_start(sandbox(7), None).await.unwrap();

    rig.nodes
        .failing
        .lock()
        .unwrap()
        .insert(drive.id, "the credential was revoked".to_string());
    let error = rig
        .service
        .ready_to_start(sandbox(7), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, DriveError::MountFailed { drive_id, reason, .. }
            if *drive_id == drive.id && reason.contains("revoked")),
        "{error}"
    );
    // It stays attached: the next start tries again.
    assert_eq!(rig.attachment_count().await, 1);

    // A workload without drives costs its node nothing.
    let syncs = rig.nodes.syncs.lock().unwrap().len();
    rig.service.ready_to_start(sandbox(8), None).await.unwrap();
    assert_eq!(rig.nodes.syncs.lock().unwrap().len(), syncs);
}

impl Rig {
    async fn worker(&self, id: i32, status: &str) {
        self._database
            .execute_sql(&format!(
                "INSERT INTO nodes (id, name, token_hash, address, private_address, role, status, \
                 labels, capacity) VALUES ({id}, 'worker-{id}', 'hash-{id}', '127.0.0.{id}', \
                 '10.0.0.{id}', 'worker', '{status}', '{{}}', '{{}}')"
            ))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_node_that_cannot_unmount_a_drive_is_told_again_until_it_did() {
    let Some(rig) = rig().await else { return };
    let source = rig.source("store", "", true).await;
    rig.set_source(source.id, "worker_credentials = 'allow_full'")
        .await;
    let drive = rig.service.create(1, "shared", None).await.unwrap();
    rig.attach(70, Some(3), "shared").await.unwrap();

    // The last sandbox goes, and the node's unmount fails.
    rig.nodes
        .stuck
        .lock()
        .unwrap()
        .insert(Some(3), vec![drive.id]);
    rig.workloads.place(70, Some(3), false);
    rig.service.reconcile().await.unwrap();
    assert_eq!(rig.attachment_count().await, 0);
    let asked = rig.nodes.times_asked(Some(3));
    rig.service.reconcile().await.unwrap();
    assert_eq!(rig.nodes.times_asked(Some(3)), asked + 1);

    // It let go: that pass hears so, and the node is left alone after it.
    rig.nodes.stuck.lock().unwrap().clear();
    rig.service.reconcile().await.unwrap();
    rig.service.reconcile().await.unwrap();
    assert_eq!(rig.nodes.times_asked(Some(3)), asked + 2);
}

#[tokio::test]
async fn every_worker_is_checked_once_for_drives_an_earlier_run_left_on_it() {
    let Some(rig) = rig().await else { return };
    for (id, status) in [(3, "active"), (4, "offline"), (5, "active")] {
        rig.worker(id, status).await;
    }
    rig.nodes.silent.lock().unwrap().insert(5);

    // No attachment names any of them: this process never saw the detach.
    // One that does not answer held nothing as far as anyone knows.
    assert_eq!(rig.service.reconcile().await.unwrap(), 0);
    assert_eq!(rig.nodes.last(Some(3)), Some(Vec::new()));
    assert_eq!(rig.nodes.times_asked(Some(4)), 0);

    // The offline one is asked when it is back, the silent one again, and
    // the one that answered no more.
    rig.nodes.silent.lock().unwrap().clear();
    rig._database
        .execute_sql("UPDATE nodes SET status = 'active' WHERE id = 4")
        .await
        .unwrap();
    for _ in 0..2 {
        rig.service.reconcile().await.unwrap();
    }
    assert_eq!(
        [3, 4, 5].map(|id| rig.nodes.times_asked(Some(id))),
        [1, 1, 2]
    );
}

#[tokio::test]
async fn reconcile_reads_every_page_of_attachments() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    let drive = rig.service.create(1, "shared", None).await.unwrap();
    // More than two pages, every third one of a sandbox that is gone.
    let count = 2 * RECONCILE_PAGE_SIZE as i64 + 7;
    rig._database
        .execute_sql(&format!(
            "INSERT INTO drive_attachments (drive_id, workload_kind, workload_id, mount_path, read_only) \
             SELECT {}, 'sandbox', n, '/mnt/drives/shared', false FROM generate_series(1, {count}) n",
            drive.id
        ))
        .await
        .unwrap();
    for id in 1..=count {
        rig.workloads.place(id, None, id % 3 != 0);
    }
    rig.service.reconcile().await.unwrap();
    assert_eq!(rig.attachment_count().await, (count - count / 3) as u64);
}

#[tokio::test]
async fn the_default_source_is_found_however_many_there_are() {
    let Some(rig) = rig().await else { return };
    let first = rig.source("first", "", false).await;
    rig.set_source(first.id, "managed_by_cloud = true").await;
    rig._database
        .execute_sql(
            "INSERT INTO s3_sources (name, bucket_name, access_key_id, secret_key, region, \
             bucket_path, managed_by_cloud, created_at, updated_at) \
             SELECT 'store-' || n, 'bucket', 'key', 'secret', 'us-east-1', '', true, now(), now() \
             FROM generate_series(1, 120) n",
        )
        .await
        .unwrap();
    let last = rig.source("last", "", false).await;
    assert!(rig.service.capability(None).await.unwrap().configured);
    let drive = rig.service.create(1, "shared", None).await.unwrap();
    assert_eq!(drive.s3_source_id, last.id);
}

#[tokio::test]
async fn a_node_whose_drives_did_not_mount_counts_as_failed_once() {
    let Some(rig) = rig().await else { return };
    rig.source("store", "", true).await;
    for (id, name) in [(80, "one"), (81, "two")] {
        let drive = rig.service.create(1, name, None).await.unwrap();
        rig.attach(id, None, name).await.unwrap();
        rig.nodes
            .failing
            .lock()
            .unwrap()
            .insert(drive.id, "no route to the store".to_string());
    }
    assert_eq!(rig.service.reconcile().await.unwrap(), 1);
}
