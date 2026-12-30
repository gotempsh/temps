// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting the WAL-G backups of databases on worker nodes, with the real
//! cleanup helper of each engine, a real S3 store and a real database.
//!
//! The repositories hold the objects WAL-G writes: their sentinels have the
//! fields of real ones, taken with the images named below. No database
//! container exists on this host, as on a control plane whose databases are on
//! workers.

use super::super::test_support::*;
use super::*;
use crate::test_rustfs::*;
use sea_orm::ActiveValue::Set;
use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;
use testcontainers::{runners::AsyncRunner, ContainerAsync, GenericImage, ImageExt};

const ENCRYPTION_KEY: &str = "test_encryption_key_1234567890ab";
const BUCKET: &str = "worker-backups";

/// One of the three backups every repository starts with.
struct Taken {
    uuid: String,
    /// The object keys of this backup alone.
    keys: Vec<String>,
}

struct Fixture {
    // Dropped last to first: the containers go with them.
    _store: ContainerAsync<GenericImage>,
    db: TestDatabase,
    service: BackupService,
    source: S3Source,
    s3: S3Client,
    root: String,
    /// Left in `deleting` by a release that could not delete it.
    stuck: Taken,
    /// Past its schedule's retention.
    expired: Taken,
    /// Of the same service, schedule and repository, and not expired.
    kept: Taken,
    schedule_id: i32,
}

/// The objects of one backup as this engine's WAL-G stores them.
fn objects(engine: WalgDeletionEngine, uuid: &str, number: u8) -> Vec<(String, String)> {
    let user_data = json!({ "temps_backup_id": uuid });
    let at = format!("2026-12-0{number}T10:00:00.5Z");
    if engine.deletes_by_user_data() {
        let name = format!("base_00000001000000000000000{number}");
        let lsn = u64::from(number) << 24;
        let sentinel = json!({
            "LSN": lsn + 40, "FinishLSN": lsn + 288, "PgVersion": 180002,
            "SystemIdentifier": 7724752719949467695_u64, "UncompressedSize": 24003214,
            "CompressedSize": 4387367, "DataCatalogSize": 24105498, "UserData": user_data,
            "ChkpNum": null, "Version": 2, "StartTime": at, "FinishTime": at,
            "DateFmt": "%Y-%m-%dT%H:%M:%S.%fZ", "Hostname": "db",
            "DataDir": "/var/lib/postgresql/18/docker", "IsPermanent": false,
        });
        let metadata = json!({
            "start_time": at, "finish_time": at, "date_fmt": "%Y-%m-%dT%H:%M:%S.%fZ",
            "hostname": "db", "data_dir": "/var/lib/postgresql/18/docker", "pg_version": 180002,
            "start_lsn": lsn + 40, "finish_lsn": lsn + 288, "is_permanent": false,
            "system_identifier": 7724752719949467695_u64, "uncompressed_size": 24003214,
            "compressed_size": 4387367, "user_data": user_data,
        });
        return vec![
            (
                format!("basebackups_005/{name}_backup_stop_sentinel.json"),
                sentinel.to_string(),
            ),
            (
                format!("basebackups_005/{name}/metadata.json"),
                metadata.to_string(),
            ),
            (
                format!("basebackups_005/{name}/tar_partitions/part_001.tar.lz4"),
                "data".to_string(),
            ),
        ];
    }
    let name = format!("stream_2026120{number}T100000Z");
    let sentinel = match engine {
        WalgDeletionEngine::Redis => json!({
            "BackupName": name, "StartLocalTime": at, "FinishLocalTime": at,
            "UserData": user_data, "Permanent": false, "DataSize": 182, "BackupSize": 201,
            "BackupType": "rdb", "UsedMemory": 1683456, "UsedMemoryRss": 24920064,
            "MaxDBNumber": 0,
        }),
        WalgDeletionEngine::MongoDb => {
            let none = json!({"LastTS": {"TS": 0, "Inc": 0}, "LastMajTS": {"TS": 0, "Inc": 0}});
            json!({
                "BackupName": name, "BackupType": "logical", "StartLocalTime": at,
                "FinishLocalTime": at, "UserData": user_data, "Permanent": false, "DataSize": 435,
                "MongoMeta": {"Before": none, "After": none, "BackupLastTS": {"T": 0, "I": 0}},
            })
        }
        _ => json!({
            "Tool": "WALG_UNSPECIFIED_STREAM_BACKUP_TOOL", "StartLocalTime": at,
            "StopLocalTime": at, "UncompressedSize": 55344082, "CompressedSize": 2996544,
            "Hostname": "db", "ServerVersion": "11.4.12-MariaDB-log", "IsPermanent": false,
            "IsIncremental": false, "UserData": user_data, "LSN": null, "DeltaCount": 0,
        }),
    };
    vec![
        (
            format!("basebackups_005/{name}_backup_stop_sentinel.json"),
            sentinel.to_string(),
        ),
        (
            format!("basebackups_005/{name}/stream.lz4"),
            "data".to_string(),
        ),
    ]
}

/// The app network the helper joins. One that a Temps on this host already
/// uses is left as it is; one created here stays for the next test.
async fn ensure_app_network(docker: &bollard::Docker) {
    let name = temps_core::NETWORK_NAME.as_str();
    let exists = docker
        .inspect_network(
            name,
            None::<bollard::query_parameters::InspectNetworkOptions>,
        )
        .await
        .is_ok();
    if !exists {
        let created = docker
            .create_network(bollard::models::NetworkCreateRequest {
                name: name.to_string(),
                ..Default::default()
            })
            .await;
        // Another test process may have created it in between.
        if let Err(error) = created {
            println!("creating the app network: {error}");
        }
    }
}

impl Fixture {
    /// A database of `engine` on a worker, with three backups in one repository.
    async fn new(engine: WalgDeletionEngine) -> Option<Self> {
        if !temps_test_utils::docker_available().await {
            println!("Docker not available, skipping test");
            return None;
        }
        let docker = bollard::Docker::connect_with_local_defaults().expect("docker client");
        ensure_app_network(&docker).await;
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("TestDatabase unavailable, skipping: {error}");
                return None;
            }
            Err(error) => panic!("set up the test database: {error}"),
        };
        let db = test_db.db.clone();
        let store = rustfs_container_request()
            .with_network(temps_core::NETWORK_NAME.as_str())
            .with_mapped_port(0, testcontainers::core::ContainerPort::Tcp(RUSTFS_S3_PORT))
            .start()
            .await
            .expect("start the S3 store");
        let port = store
            .get_host_port_ipv4(RUSTFS_S3_PORT)
            .await
            .expect("published port");
        wait_for_rustfs_ready(port).await.expect("S3 store ready");

        let encryption = Arc::new(EncryptionService::new(ENCRYPTION_KEY).expect("test key"));
        let service = BackupService::new(
            db.clone(),
            create_mock_external_service_manager(db.clone()),
            create_mock_alarm_service(),
            create_mock_config_service(),
            encryption.clone(),
            Arc::new(NoopJobQueue),
        );
        let source = temps_entities::s3_sources::ActiveModel {
            name: Set("offsite".to_string()),
            bucket_name: Set(BUCKET.to_string()),
            bucket_path: Set("tenant".to_string()),
            access_key_id: Set(encryption
                .encrypt_string(RUSTFS_ACCESS_KEY)
                .expect("encrypt")),
            secret_key: Set(encryption
                .encrypt_string(RUSTFS_SECRET_KEY)
                .expect("encrypt")),
            region: Set("us-east-1".to_string()),
            endpoint: Set(Some(format!("http://127.0.0.1:{port}"))),
            force_path_style: Set(Some(true)),
            is_default: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert the S3 source");
        let s3 = service.create_s3_client(&source).await.expect("S3 client");
        s3.create_bucket()
            .bucket(BUCKET)
            .send()
            .await
            .expect("create the bucket");

        let worker = temps_entities::nodes::ActiveModel {
            name: Set("worker-1".to_string()),
            token_hash: Set("unused".to_string()),
            address: Set("https://192.0.2.10:3100".to_string()),
            private_address: Set("192.0.2.10".to_string()),
            role: Set("worker".to_string()),
            status: Set("active".to_string()),
            labels: Set(json!({})),
            capacity: Set(json!({})),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert the node");
        let cluster = engine == WalgDeletionEngine::PostgresCluster;
        let database = temps_entities::external_services::ActiveModel {
            name: Set("orders".to_string()),
            service_type: Set(engine.namespace().to_string()),
            status: Set("running".to_string()),
            topology: Set(if cluster { "cluster" } else { "standalone" }.to_string()),
            node_id: Set((!cluster).then_some(worker.id)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert the database");
        if cluster {
            // Only the monitor is on the control plane.
            for (ordinal, role, node_id) in [
                (0, "monitor", None),
                (1, "replica", Some(worker.id)),
                (2, "replica", Some(worker.id)),
            ] {
                temps_entities::service_members::ActiveModel {
                    service_id: Set(database.id),
                    node_id: Set(node_id),
                    role: Set(role.to_string()),
                    container_name: Set(format!("temps-test-absent-orders-{ordinal}")),
                    status: Set("running".to_string()),
                    ordinal: Set(ordinal),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("insert a member");
            }
        }

        let owner = temps_entities::users::ActiveModel {
            name: Set("Backup Owner".to_string()),
            email: Set("owner@example.com".to_string()),
            password_hash: Set(Some("test_hash".to_string())),
            email_verified: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert the owner");
        let mut schedule = make_test_schedule(1, source.id);
        schedule.retention_period = 7;
        let schedule = schedule
            .into_active_model()
            .insert(db.as_ref())
            .await
            .expect("insert the schedule");

        let root = format!(
            "tenant/external_services/{}/orders/walg",
            engine.namespace()
        );
        let engine_key = match engine {
            WalgDeletionEngine::Postgres => "postgres_walg",
            WalgDeletionEngine::PostgresCluster => "postgres_cluster",
            WalgDeletionEngine::Redis => "redis",
            WalgDeletionEngine::MongoDb => "mongodb",
            WalgDeletionEngine::MariaDb => "mariadb_physical",
        };
        let mut taken = Vec::new();
        for (number, state, days_old, scheduled) in [
            (3, "deleting", 1, false),
            (4, "completed", 30, true),
            (5, "completed", 1, true),
        ] {
            let uuid = Uuid::new_v4().to_string();
            let mut keys = Vec::new();
            for (key, body) in objects(engine, &uuid, number) {
                let key = format!("{root}/{key}");
                put(&s3, &key, &body).await;
                keys.push(key);
            }
            let started_at = Utc::now() - chrono::Duration::days(days_old);
            let mut row = make_test_backup_model(0).into_active_model();
            row.id = sea_orm::NotSet;
            row.backup_id = Set(uuid.clone());
            row.state = Set(state.to_string());
            row.started_at = Set(started_at);
            row.schedule_id = Set(scheduled.then_some(schedule.id));
            row.s3_source_id = Set(source.id);
            row.created_by = Set(owner.id);
            row.s3_location = Set(format!("s3://{BUCKET}/{root}"));
            row.metadata = Set(json!({
                "engine": engine_key,
                "external_service_id": database.id,
                "walg_identity_version": 1,
                "walg_target_user_data": { "temps_backup_id": uuid },
                "walg_full_backup": true,
            })
            .to_string());
            let row = row.insert(db.as_ref()).await.expect("insert a backup");
            let mut child = make_external_service_backup(0, row.id, database.id);
            child.service_name_snapshot = Some("orders".to_string());
            child.service_type_snapshot = Some(engine.namespace().to_string());
            child.s3_location = format!("s3://{BUCKET}/{root}");
            child.created_by = owner.id;
            let mut child = child.into_active_model();
            child.id = sea_orm::NotSet;
            child.insert(db.as_ref()).await.expect("insert its child");
            taken.push(Taken { uuid, keys });
        }
        let kept = taken.pop().expect("three backups");
        let expired = taken.pop().expect("three backups");
        let stuck = taken.pop().expect("three backups");
        Some(Self {
            _store: store,
            db: test_db,
            service,
            source,
            s3,
            root,
            stuck,
            expired,
            kept,
            schedule_id: schedule.id,
        })
    }

    async fn stored_keys(&self) -> Vec<String> {
        let listed = self
            .s3
            .list_objects_v2()
            .bucket(BUCKET)
            .send()
            .await
            .expect("list the store");
        let mut keys: Vec<String> = listed
            .contents()
            .iter()
            .filter_map(|object| object.key().map(str::to_string))
            .collect();
        keys.sort();
        keys
    }

    async fn assert_stored(&self, backup: &Taken, stored: bool) {
        let keys = self.stored_keys().await;
        for key in &backup.keys {
            assert_eq!(keys.contains(key), stored, "{key} in {keys:?}");
        }
        let row = self.row(&backup.uuid).await;
        assert_eq!(row.is_some(), stored, "row of {}", backup.uuid);
    }

    async fn row(&self, uuid: &str) -> Option<temps_entities::backups::Model> {
        temps_entities::backups::Entity::find()
            .filter(temps_entities::backups::Column::BackupId.eq(uuid))
            .one(self.db.db.as_ref())
            .await
            .expect("read a backup")
    }
}

async fn put(s3: &S3Client, key: &str, body: &str) {
    s3.put_object()
        .bucket(BUCKET)
        .key(key)
        .body(body.as_bytes().to_vec().into())
        .send()
        .await
        .expect("store an object");
}

/// By hand (a backup an older release left in `deleting`) and by retention: each
/// removes exactly its own backup, though all three share one repository.
async fn deletes_only_its_own_backup(engine: WalgDeletionEngine) {
    let Some(fixture) = Fixture::new(engine).await else {
        return;
    };
    fixture
        .service
        .delete_backup(&fixture.stuck.uuid)
        .await
        .expect("delete by hand");
    fixture.assert_stored(&fixture.stuck, false).await;
    fixture.assert_stored(&fixture.expired, true).await;
    fixture.assert_stored(&fixture.kept, true).await;

    let report = fixture
        .service
        .enforce_retention(Some(fixture.schedule_id), None)
        .await
        .expect("retention runs");
    assert_eq!(report.failed, 0, "{:?}", report.failures);
    assert_eq!(
        report.deleted_backup_ids,
        std::slice::from_ref(&fixture.expired.uuid)
    );
    fixture.assert_stored(&fixture.expired, false).await;
    fixture.assert_stored(&fixture.kept, true).await;
}

#[tokio::test]
async fn deletes_a_postgres_backup_of_a_worker() {
    deletes_only_its_own_backup(WalgDeletionEngine::Postgres).await;
}

#[tokio::test]
async fn deletes_a_postgres_cluster_backup_of_a_worker() {
    deletes_only_its_own_backup(WalgDeletionEngine::PostgresCluster).await;
}

#[tokio::test]
async fn deletes_a_redis_backup_of_a_worker() {
    deletes_only_its_own_backup(WalgDeletionEngine::Redis).await;
}

#[tokio::test]
async fn deletes_a_mongodb_backup_of_a_worker() {
    deletes_only_its_own_backup(WalgDeletionEngine::MongoDb).await;
}

#[tokio::test]
async fn deletes_a_mariadb_backup_of_a_worker() {
    deletes_only_its_own_backup(WalgDeletionEngine::MariaDb).await;
}

/// Storage the control plane cannot read keeps the backup and says so; once it
/// can be read, the same deletion works.
#[tokio::test]
async fn unreadable_storage_keeps_the_backup_until_it_can_be_read() {
    let Some(fixture) = Fixture::new(WalgDeletionEngine::Postgres).await else {
        return;
    };
    let encryption = EncryptionService::new(ENCRYPTION_KEY).expect("test key");
    let right_key = fixture.source.secret_key.clone();
    let mut source = fixture.source.clone().into_active_model();
    source.secret_key = Set(encryption
        .encrypt_string("not-the-secret")
        .expect("encrypt"));
    let source = source
        .update(fixture.db.db.as_ref())
        .await
        .expect("break the key");

    let error = fixture
        .service
        .delete_backup(&fixture.kept.uuid)
        .await
        .expect_err("the storage refuses the key");
    let message = error.to_string();
    assert!(
        matches!(error, BackupError::BackupStorageUnreadable { .. }),
        "{message}"
    );
    assert!(message.contains(&fixture.kept.uuid), "{message}");
    assert!(message.contains("'offsite'"), "{message}");
    assert!(message.contains("control plane"), "{message}");
    fixture.assert_stored(&fixture.kept, true).await;

    let mut source = source.into_active_model();
    source.secret_key = Set(right_key);
    source
        .update(fixture.db.db.as_ref())
        .await
        .expect("repair the key");
    fixture
        .service
        .delete_backup(&fixture.kept.uuid)
        .await
        .expect("the same deletion works now");
    fixture.assert_stored(&fixture.kept, false).await;
    fixture.assert_stored(&fixture.expired, true).await;
}

/// `wal-g delete target` takes the deltas of a backup with it.
#[tokio::test]
async fn a_backup_with_a_delta_is_kept() {
    let Some(fixture) = Fixture::new(WalgDeletionEngine::Postgres).await else {
        return;
    };
    let delta = "base_000000010000000000000006_D_000000010000000000000005";
    for (key, body) in objects(WalgDeletionEngine::Postgres, &Uuid::new_v4().to_string(), 6) {
        let key = key.replace("base_000000010000000000000006", delta);
        put(&fixture.s3, &format!("{}/{key}", fixture.root), &body).await;
    }
    let before = fixture.stored_keys().await;
    let error = fixture
        .service
        .delete_backup(&fixture.kept.uuid)
        .await
        .expect_err("another backup needs it");
    assert!(matches!(error, BackupError::Unsupported(_)), "{error}");
    assert!(error.to_string().contains(delta), "{error}");
    assert_eq!(fixture.stored_keys().await, before);
}

/// The list of a repository is read whole, however many backups it holds: more
/// than the end of the output that is kept for a failure.
#[tokio::test]
async fn a_repository_with_a_long_list_can_be_cleaned_up() {
    let Some(fixture) = Fixture::new(WalgDeletionEngine::Postgres).await else {
        return;
    };
    let hostname = format!("\"{}\"", "h".repeat(900));
    for number in 0x10..0x6a {
        for (key, body) in objects(WalgDeletionEngine::Postgres, &Uuid::new_v4().to_string(), 6) {
            let name = format!("base_0000000100000000000000{number:02X}");
            let key = key.replace("base_000000010000000000000006", &name);
            let body = body.replace("\"db\"", &hostname);
            put(&fixture.s3, &format!("{}/{key}", fixture.root), &body).await;
        }
    }
    let before = fixture.stored_keys().await.len();
    fixture
        .service
        .delete_backup(&fixture.kept.uuid)
        .await
        .expect("a long list is no obstacle");
    fixture.assert_stored(&fixture.kept, false).await;
    fixture.assert_stored(&fixture.expired, true).await;
    let after = fixture.stored_keys().await.len();
    assert_eq!(after, before - fixture.kept.keys.len());
}

/// A second network, with the store on it under a name that means nothing on the
/// first: what the overlay is to a store on another node.
struct OtherNetwork {
    docker: bollard::Docker,
    name: String,
    joined: std::sync::Mutex<Vec<&'static str>>,
}

const OTHER_NODE_STORE: &str = "store-on-another-node";

impl OtherNetwork {
    async fn with_store(store: &str) -> Arc<Self> {
        let docker = bollard::Docker::connect_with_local_defaults().expect("docker client");
        let name = format!("temps-test-overlay-{}", Uuid::new_v4().simple());
        docker
            .create_network(bollard::models::NetworkCreateRequest {
                name: name.clone(),
                ..Default::default()
            })
            .await
            .expect("create the other network");
        let network = Arc::new(Self {
            docker,
            name,
            joined: Default::default(),
        });
        network
            .join(store, vec![OTHER_NODE_STORE.to_string()])
            .await;
        network
    }

    async fn join(&self, container: &str, aliases: Vec<String>) {
        let request = bollard::models::NetworkConnectRequest {
            container: container.to_string(),
            endpoint_config: Some(bollard::models::EndpointSettings {
                aliases: Some(aliases),
                ..Default::default()
            }),
        };
        self.docker
            .connect_network(&self.name, request)
            .await
            .expect("join the other network");
    }

    async fn remove(&self, store: &str) {
        let request = bollard::models::NetworkDisconnectRequest {
            container: store.to_string(),
            force: Some(true),
        };
        let left = self.docker.disconnect_network(&self.name, request).await;
        let removed = self.docker.remove_network(&self.name).await;
        assert!(left.is_ok() && removed.is_ok(), "{left:?} {removed:?}");
    }
}

#[async_trait::async_trait]
impl temps_providers::externalsvc::RestoreContainerNetwork for OtherNetwork {
    async fn attach(
        &self,
        container: &str,
    ) -> Result<(), temps_providers::externalsvc::RestoreNetworkError> {
        self.join(container, Vec::new()).await;
        self.joined.lock().expect("joined").push("attached");
        Ok(())
    }

    async fn await_routes(
        &self,
        _: &str,
    ) -> Result<(), temps_providers::externalsvc::RestoreNetworkError> {
        self.joined.lock().expect("joined").push("routed");
        Ok(())
    }
}

/// The helper joins the cluster network before it reads a store that is only
/// reached over it.
#[tokio::test]
async fn a_store_on_another_node_is_read_over_the_cluster_network() {
    let Some(fixture) = Fixture::new(WalgDeletionEngine::Postgres).await else {
        return;
    };
    let store = fixture._store.id().to_string();
    let network = OtherNetwork::with_store(&store).await;
    let mut source = fixture.source.clone();
    source.endpoint = Some(format!("http://{OTHER_NODE_STORE}:{RUSTFS_S3_PORT}"));
    let backup = fixture.row(&fixture.kept.uuid).await.expect("the backup");
    let deleted = fixture
        .service
        .delete_walg_target_with_helper(
            network.docker.clone(),
            &backup,
            &source,
            "orders",
            &WalgTargetUserData {
                temps_backup_id: fixture.kept.uuid.clone(),
            },
            WalgDeletionEngine::Postgres,
            HelperNetwork::Overlay {
                dns: vec!["192.0.2.53".to_string()],
                overlay: network.clone(),
            },
        )
        .await;
    network.remove(&store).await;
    deleted.expect("deleted over the other network");
    assert_eq!(
        *network.joined.lock().expect("joined"),
        ["attached", "routed"]
    );
    let keys = fixture.stored_keys().await;
    assert!(fixture.kept.keys.iter().all(|key| !keys.contains(key)));
    assert!(fixture.expired.keys.iter().all(|key| keys.contains(key)));
}

/// Storage in a managed store on a worker, and a control plane that is not on the
/// cluster network: the backup is kept, and the message says so.
#[tokio::test]
async fn a_store_on_another_node_out_of_reach_keeps_the_backup() {
    let Some(fixture) = Fixture::new(WalgDeletionEngine::Postgres).await else {
        return;
    };
    let db = fixture.db.db.as_ref();
    let node = temps_entities::nodes::Entity::find()
        .one(db)
        .await
        .expect("read the node")
        .expect("the worker");
    let encryption = EncryptionService::new(MANAGER_KEY).expect("test key");
    let config = json!({ "container_name": "rustfs-archive", "port": "9400" });
    let store = temps_entities::external_services::ActiveModel {
        name: Set("archive".to_string()),
        service_type: Set("rustfs".to_string()),
        status: Set("running".to_string()),
        topology: Set("standalone".to_string()),
        node_id: Set(Some(node.id)),
        config: Set(Some(
            encryption
                .encrypt_string(&config.to_string())
                .expect("encrypt"),
        )),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert the store");
    temps_entities::service_endpoints::ActiveModel {
        fqdn: Set("archive.temps.local".to_string()),
        record_type: Set("A".to_string()),
        target_ip: Set(Some("10.210.9.9".to_string())),
        owner_kind: Set("service_role".to_string()),
        owner_id: Set(i64::from(store.id)),
        generation: Set(1),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("publish its name");
    temps_entities::settings::ActiveModel {
        id: Set(1),
        data: Set(json!({ "cluster_dns": { "enabled": true } })),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("enable cluster DNS");
    let mut source = fixture.source.clone().into_active_model();
    source.endpoint = Set(Some("http://192.0.2.10:9400".to_string()));
    source.backing_service_id = Set(Some(store.id));
    source.update(db).await.expect("point the source at it");

    // Without the resolver of the cluster its name means nothing here.
    let error = fixture.service.delete_backup(&fixture.kept.uuid).await;
    let message = error.expect_err("no resolver").to_string();
    assert!(message.contains("cluster DNS is not running"), "{message}");

    // Process-wide; no other test of this crate reaches a store by its name.
    let resolver = Some(std::net::IpAddr::from([192, 0, 2, 53]));
    temps_providers::cluster_dns::register(Arc::new(std::sync::RwLock::new(resolver)));
    let error = fixture.service.delete_backup(&fixture.kept.uuid).await;
    temps_providers::cluster_dns::register(Arc::new(std::sync::RwLock::new(None)));
    let error = error.expect_err("this host is not on the cluster network");
    let message = error.to_string();
    assert!(
        matches!(error, BackupError::BackupCleanupUnavailable { .. }),
        "{message}"
    );
    assert!(message.contains("on another node"), "{message}");
    assert!(message.contains("The backup is kept"), "{message}");
    fixture.assert_stored(&fixture.kept, true).await;
}
