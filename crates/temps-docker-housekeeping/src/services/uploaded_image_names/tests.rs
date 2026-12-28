// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;

use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, QueryFilter};
use temps_entities::deployments::{self, DeploymentMetadata};
use temps_entities::{environments, projects};
use temps_test_utils::TestDatabase;

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const KEY: &str = "0123456789abcdef0123456789abcdef";
const UPLOAD: &str = "temps.internal/project-1/environment-1/upload-0ab1:immutable";

fn own_name(image_id: &str, project_id: i32, environment_id: i32) -> String {
    let id = image_id.trim_start_matches("sha256:");
    format!(
        "temps.internal/project-{project_id}/environment-{environment_id}/upload-{id}:immutable"
    )
}

/// A Docker daemon that knows names, as far as this service asks for them.
#[derive(Default)]
struct Daemon {
    images: Mutex<Vec<NamedImage>>,
    /// Names a container was created from.
    used: HashMap<String, String>,
    /// Names Docker does not remove now.
    refused: Mutex<HashSet<String>>,
    /// Docker gives no names now.
    unnamed: Mutex<bool>,
    /// The connection is lost once the names are removed, before the answer.
    loses_answers: Mutex<bool>,
    /// The images cannot be listed now.
    unlisted: Mutex<bool>,
}

fn unreachable_docker() -> ImageNameHostError {
    ImageNameHostError::Offline {
        node: "Docker".to_string(),
    }
}

impl Daemon {
    fn with(images: &[(&str, &[&str])]) -> Self {
        Self {
            images: Mutex::new(
                images
                    .iter()
                    .map(|(id, names)| NamedImage {
                        image_id: id.to_string(),
                        names: names.iter().map(ToString::to_string).collect(),
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn names(&self, image: &str) -> Vec<String> {
        let images = self.images.lock().unwrap();
        let image = images.iter().find(|listed| listed.image_id == image);
        image.expect("the image is still there").names.clone()
    }
}

#[async_trait::async_trait]
impl ImageNameHost for Daemon {
    async fn names_of_uploads(
        &self,
        image_ids: &[String],
    ) -> Result<Vec<NamedImage>, ImageNameHostError> {
        if *self.unlisted.lock().unwrap() {
            return Err(unreachable_docker());
        }
        let images = self.images.lock().unwrap();
        Ok(images
            .iter()
            .filter(|image| {
                image_ids.contains(&image.image_id)
                    || image.names.iter().any(|name| name.contains("/upload-"))
            })
            .cloned()
            .collect())
    }

    async fn give_upload_name(
        &self,
        image_id: &str,
        project_id: i32,
        environment_id: i32,
    ) -> Result<String, ImageNameHostError> {
        if *self.unnamed.lock().unwrap() {
            return Err(unreachable_docker());
        }
        let name = own_name(image_id, project_id, environment_id);
        let mut images = self.images.lock().unwrap();
        for image in images.iter_mut() {
            if image.image_id == image_id && !image.names.contains(&name) {
                image.names.push(name.clone());
            }
        }
        Ok(name)
    }

    async fn remove_names(
        &self,
        names: &[ImageName],
    ) -> Result<Vec<NameRemoval>, ImageNameHostError> {
        let mut images = self.images.lock().unwrap();
        let refused = self.refused.lock().unwrap();
        let answers = names
            .iter()
            .map(|name| {
                if let Some(container) = self.used.get(&name.name) {
                    return NameRemoval::InUse {
                        container: container.clone(),
                    };
                }
                if refused.contains(&name.name) {
                    return NameRemoval::Failed {
                        reason: "Docker is busy".to_string(),
                    };
                }
                for image in images.iter_mut() {
                    if image.image_id == name.image_id {
                        image.names.retain(|other| *other != name.name);
                    }
                }
                NameRemoval::Removed
            })
            .collect();
        if *self.loses_answers.lock().unwrap() {
            return Err(unreachable_docker());
        }
        Ok(answers)
    }
}

pub(crate) fn server_config(data_dir: &std::path::Path) -> temps_config::ServerConfig {
    temps_config::ServerConfig {
        address: "127.0.0.1:3000".to_string(),
        database_url: "postgres://localhost/test".to_string(),
        tls_address: None,
        console_address: "127.0.0.1:3001".to_string(),
        console_admin_address: None,
        console_ingress_address: None,
        admin_allowed_ips: Vec::new(),
        admin_allowed_hosts: Vec::new(),
        admin_trust_forwarded_for: false,
        data_dir: data_dir.to_path_buf(),
        auth_secret: "test-auth-secret".to_string(),
        encryption_key: KEY.to_string(),
        api_base_url: "/api".to_string(),
        postgres_max_connections: Some(1),
        postgres_min_connections: Some(0),
        postgres_connect_timeout_secs: Some(1),
        postgres_acquire_timeout_secs: Some(1),
        postgres_idle_timeout_secs: Some(1),
        postgres_max_lifetime_secs: Some(1),
        clickhouse_url: None,
        clickhouse_database: None,
        clickhouse_user: None,
        clickhouse_password: None,
        docker_extra_networks: Vec::new(),
    }
}

/// A worker's ID, and its daemon unless it is offline.
type Worker = (i32, Option<Arc<Daemon>>);

#[derive(Default)]
struct Workers(Mutex<Vec<Worker>>);

#[async_trait::async_trait]
impl WorkerImageNameHosts for Workers {
    async fn worker_image_name_hosts(&self) -> Result<Vec<ImageNameServer>, ImageNameHostError> {
        let workers = self.0.lock().unwrap();
        Ok(workers
            .iter()
            .map(|(node_id, daemon)| ImageNameServer {
                node_id: *node_id,
                name: format!("worker-{node_id}"),
                host: match daemon {
                    Some(daemon) => Ok(daemon.clone() as Arc<dyn ImageNameHost>),
                    None => Err(ImageNameHostError::Offline {
                        node: format!("worker-{node_id}"),
                    }),
                },
            })
            .collect())
    }
}

struct Setup {
    db: TestDatabase,
    workers: Arc<Workers>,
    project: i32,
    environment: i32,
    _data: tempfile::TempDir,
    config: Arc<temps_config::ConfigService>,
}

impl Setup {
    /// `None` without a test database.
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Database unavailable; skipping: {error}");
                return Ok(None);
            }
        };
        let data = tempfile::tempdir()?;
        let config = Arc::new(temps_config::ConfigService::new(
            Arc::new(server_config(data.path())),
            db.connection_arc(),
        ));
        let (project, environment) = project(&db, "shop").await?;
        Ok(Some(Self {
            workers: Arc::new(Workers::default()),
            project,
            environment,
            _data: data,
            config,
            db,
        }))
    }

    fn service(&self, local: &Arc<Daemon>) -> UploadedImageNamesService {
        self.service_on(local.clone())
    }

    fn service_on(&self, local: Arc<dyn ImageNameHost>) -> UploadedImageNamesService {
        UploadedImageNamesService::new(
            self.db.connection_arc(),
            Arc::new(EncryptionService::new(KEY).expect("a key")),
            self.config.clone(),
            Some(local),
            self.workers.clone(),
        )
    }

    async fn deploy(&self, image_name: &str, metadata: DeploymentMetadata) -> TestResult {
        deploy(
            &self.db,
            (self.project, self.environment),
            image_name,
            metadata,
        )
        .await
    }

    fn own_name(&self, image_id: &str) -> String {
        own_name(image_id, self.project, self.environment)
    }

    /// The image name and the reference each deployment has, by its state.
    async fn references(
        &self,
        project: i32,
    ) -> Result<Vec<(String, String, String)>, Box<dyn std::error::Error>> {
        let mut references: Vec<_> = deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(project))
            .all(self.db.connection_arc().as_ref())
            .await?
            .into_iter()
            .map(|deployment| {
                let metadata = deployment.metadata.unwrap_or_default();
                (
                    deployment.state,
                    deployment.image_name.unwrap_or_default(),
                    metadata.external_image_ref.unwrap_or_default(),
                )
            })
            .collect();
        references.sort();
        Ok(references)
    }

    async fn managed_service(&self, config: &str) -> TestResult {
        let now = chrono::Utc::now();
        external_services::ActiveModel {
            name: Set("db".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            config: Set(Some(config.to_string())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db.connection_arc().as_ref())
        .await?;
        Ok(())
    }

    async fn worker(&self, id: i32) -> TestResult {
        self.db
            .connection_arc()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO nodes (id, name, token_hash, address, private_address, role, status)
                 VALUES ($1, $2, 'x', 'https://192.0.2.1:3100', '192.0.2.1', 'worker', 'active')",
                [id.into(), format!("worker-{id}").into()],
            ))
            .await?;
        Ok(())
    }
}

async fn project(db: &TestDatabase, slug: &str) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    let now = chrono::Utc::now();
    let db = db.connection_arc();
    let project = projects::ActiveModel {
        name: Set(slug.to_string()),
        slug: Set(slug.to_string()),
        repo_owner: Set("o".to_string()),
        repo_name: Set("r".to_string()),
        preset: Set(temps_entities::preset::Preset::Dockerfile),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Production".to_string()),
        slug: Set("production".to_string()),
        host: Set(format!("{slug}.example.test")),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
        subdomain: Set(format!("{slug}.example.test")),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    Ok((project.id, environment.id))
}

async fn deploy(
    db: &TestDatabase,
    (project_id, environment_id): (i32, i32),
    image_name: &str,
    metadata: DeploymentMetadata,
) -> TestResult {
    let now = chrono::Utc::now();
    deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set(format!("d-{}", uuid::Uuid::new_v4().simple())),
        state: Set("deployed".to_string()),
        image_name: Set(Some(image_name.to_string())),
        metadata: Set(Some(metadata)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.connection_arc().as_ref())
    .await?;
    Ok(())
}

fn uploaded(reference: &str, image_id: &str) -> DeploymentMetadata {
    DeploymentMetadata {
        external_image_ref: Some(reference.to_string()),
        image_uploaded_locally: true,
        uploaded_image_id: Some(image_id.to_string()),
        ..Default::default()
    }
}

fn encrypted(config: &str) -> String {
    EncryptionService::new(KEY)
        .expect("a key")
        .encrypt_string(config)
        .expect("encrypt")
}

fn kept(server: &ServerImageNames) -> Vec<(&str, KeptReason)> {
    let kept = &server.cleanup.kept.0;
    let mut kept: Vec<_> = kept
        .iter()
        .map(|name| (name.name.as_str(), name.reason))
        .collect();
    kept.sort_by_key(|(name, _)| *name);
    kept
}

/// Every name Temps did not give goes from an uploaded image, except the ones
/// something may use. Images that were not uploaded keep all their names.
#[tokio::test]
async fn an_uploaded_image_keeps_only_names_in_use() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup.deploy(UPLOAD, uploaded(UPLOAD, "sha256:aa")).await?;
    // Uploads of older versions: under a name of the user's, and under one
    // Temps made from the project's name.
    setup
        .deploy("shop/web:3", uploaded("shop/web:3", "sha256:bb"))
        .await?;
    let older = "temps-shop-production:upload-1754900000";
    setup.deploy(older, uploaded(older, "sha256:cc")).await?;
    // Built by Temps, and an image a plugin handed over.
    setup
        .deploy("shop-12:latest", DeploymentMetadata::default())
        .await?;
    let claim = "temps.internal/project-1/environment-1/claim-0ab1:immutable";
    setup.deploy(claim, uploaded(claim, "sha256:dd")).await?;
    // Fetched from a registry whenever it is deployed.
    setup
        .deploy(
            "registry.example.com/api:1",
            DeploymentMetadata {
                external_image_ref: Some("registry.example.com/api:1".to_string()),
                ..Default::default()
            },
        )
        .await?;
    setup
        .managed_service(&encrypted(
            r#"{"port":"5432","docker_image":"docker.io/library/postgres:18"}"#,
        ))
        .await?;
    let daemon = Arc::new(Daemon {
        used: HashMap::from([("tool:1".to_string(), "helper".to_string())]),
        ..Daemon::with(&[
            (
                "sha256:aa",
                &[
                    UPLOAD,
                    "node:22",
                    "registry.example.com/api:1",
                    "postgres:18",
                    "shop-12:latest",
                    // Of the same build, for another architecture.
                    "shop-12:latest-arm64",
                    "node:22-slim",
                    "ghcr.io/gotempsh/gateway:1",
                    "tool:1",
                ],
            ),
            ("sha256:bb", &["shop/web:3", "alpine:3"]),
            ("sha256:cc", &[older]),
            ("sha256:dd", &[claim, "plugin/app:1"]),
            ("sha256:ee", &["python:3"]),
        ])
    });
    let service = setup.service(&daemon);

    // The chosen names go once nothing can have read them just before.
    assert!(!service.look_at_servers().await?);
    assert_eq!(
        daemon.names("sha256:bb"),
        ["shop/web:3".to_string(), setup.own_name("sha256:bb")]
    );
    assert!(service.look_at_servers().await?);

    assert_eq!(
        daemon.names("sha256:aa"),
        [
            UPLOAD,
            "postgres:18",
            "shop-12:latest",
            "shop-12:latest-arm64",
            "ghcr.io/gotempsh/gateway:1",
            "tool:1"
        ]
    );
    // Their deployments refer to the image by Temps' own name now.
    assert_eq!(daemon.names("sha256:bb"), [setup.own_name("sha256:bb")]);
    assert_eq!(daemon.names("sha256:cc"), [setup.own_name("sha256:cc")]);
    assert_eq!(daemon.names("sha256:dd"), [claim, "plugin/app:1"]);
    assert_eq!(daemon.names("sha256:ee"), ["python:3"]);

    let results = service.results(None).await?;
    let [result] = results.as_slice() else {
        panic!("one server: {results:?}");
    };
    assert_eq!(result.node_name, None);
    assert!(result.cleanup.completed_at.is_some());
    assert_eq!(result.cleanup.last_error, None);
    let mut removed: Vec<_> = result.cleanup.removed.0.clone();
    removed.sort_by(|a, b| a.name.cmp(&b.name));
    let name = |name: &str, image_id: &str| RemovedName {
        name: name.to_string(),
        image_id: image_id.to_string(),
    };
    assert_eq!(
        removed,
        [
            name("alpine:3", "sha256:bb"),
            name("node:22", "sha256:aa"),
            name("node:22-slim", "sha256:aa"),
            name("registry.example.com/api:1", "sha256:aa"),
            name("shop/web:3", "sha256:bb"),
            name(older, "sha256:cc"),
        ]
    );
    assert_eq!(result.cleanup.removed_count, 6);
    assert_eq!(
        kept(result),
        [
            ("ghcr.io/gotempsh/gateway:1", KeptReason::Temps),
            ("postgres:18", KeptReason::Service),
            ("shop-12:latest", KeptReason::Build),
            ("shop-12:latest-arm64", KeptReason::Build),
            ("tool:1", KeptReason::Container),
        ]
    );
    assert_eq!(result.cleanup.kept_count, 5);
    Ok(())
}

/// Two projects that uploaded the same image under the same name each get a
/// name of their own for it. A deployment that has the same name for another
/// image, or refers to this one after pulling it, is not touched.
#[tokio::test]
async fn the_images_of_other_projects_keep_their_names() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    let other = project(&setup.db, "other").await?;
    for owner in [(setup.project, setup.environment), other] {
        deploy(
            &setup.db,
            owner,
            "node:22",
            uploaded("node:22", "sha256:aa"),
        )
        .await?;
    }
    let pulled = |name: &str, image_id: &str| DeploymentMetadata {
        external_image_ref: Some(name.to_string()),
        pulled_image_id: Some(image_id.to_string()),
        ..Default::default()
    };
    let gone = uploaded("node:22", "sha256:gone");
    deploy(&setup.db, other, "node:22", gone).await?;
    deploy(&setup.db, other, "node:22", pulled("node:22", "sha256:bb")).await?;
    let registry = "registry.example.com/web:1";
    deploy(&setup.db, other, registry, pulled(registry, "sha256:aa")).await?;
    let daemon = Arc::new(Daemon::with(&[
        ("sha256:aa", &["node:22", registry]),
        ("sha256:bb", &["python:3"]),
    ]));

    let service = setup.service(&daemon);
    assert!(!service.look_at_servers().await?);
    assert!(service.look_at_servers().await?);

    let mine = setup.own_name("sha256:aa");
    let theirs = own_name("sha256:aa", other.0, other.1);
    let mut left = daemon.names("sha256:aa");
    left.sort();
    let mut expected = vec![mine.clone(), theirs.clone(), registry.to_string()];
    expected.sort();
    assert_eq!(left, expected);
    assert_eq!(daemon.names("sha256:bb"), ["python:3"]);
    let deployed = |name: &str| ("deployed".to_string(), name.to_string(), name.to_string());
    assert_eq!(setup.references(setup.project).await?, [deployed(&mine)]);
    let mut others = vec![
        deployed("node:22"),
        deployed("node:22"),
        deployed(registry),
        deployed(&theirs),
    ];
    others.sort();
    assert_eq!(setup.references(other.0).await?, others);
    let results = service.results(None).await?;
    assert_eq!(kept(&results[0]), [(registry, KeptReason::Deployment)]);
    Ok(())
}

/// A deployment that has not finished still works with the name it started
/// with. The name goes once it has.
#[tokio::test]
async fn an_unfinished_deployment_keeps_the_name_it_started_with() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup
        .deploy("web:1", uploaded("web:1", "sha256:aa"))
        .await?;
    let db = setup.db.connection_arc();
    db.execute_unprepared("UPDATE deployments SET state = 'running'")
        .await?;
    let daemon = Arc::new(Daemon::with(&[("sha256:aa", &["web:1", "node:22"])]));
    let service = setup.service(&daemon);

    assert!(!service.look_at_servers().await?);
    let own = setup.own_name("sha256:aa");
    assert_eq!(
        daemon.names("sha256:aa"),
        ["web:1".to_string(), own.clone()]
    );
    let row = |state: &str, name: &str| (state.to_string(), name.to_string(), name.to_string());
    let references = setup.references(setup.project).await?;
    assert_eq!(references, [row("running", "web:1")]);
    let first = service.results(None).await?.remove(0).cleanup;
    assert_eq!(first.completed_at, None);
    let error = first.last_error.expect("why it is not done");
    assert!(error.contains("has not finished"), "{error}");

    db.execute_unprepared("UPDATE deployments SET state = 'deployed'")
        .await?;
    assert!(!service.look_at_servers().await?);
    assert!(service.look_at_servers().await?);
    assert_eq!(daemon.names("sha256:aa"), std::slice::from_ref(&own));
    let references = setup.references(setup.project).await?;
    assert_eq!(references, [row("deployed", &own)]);
    Ok(())
}

/// A worker keeps a chosen name as long as the control plane can still free
/// it, because the deployment has not finished or the control plane could not
/// name the image, and loses it afterwards.
#[tokio::test]
async fn a_worker_waits_for_the_control_plane() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup
        .deploy("web:1", uploaded("web:1", "sha256:aa"))
        .await?;
    setup.worker(3).await?;
    let db = setup.db.connection_arc();
    let [local, worker] =
        [(); 2].map(|()| Arc::new(Daemon::with(&[("sha256:aa", &["web:1", "node:22"])])));
    *setup.workers.0.lock().unwrap() = vec![(3, Some(worker.clone()))];
    let service = setup.service(&local);
    let of_worker = || async {
        let mut results = service.results(None).await?;
        Ok::<_, UploadedImageNamesError>(results.remove(1).cleanup)
    };

    db.execute_unprepared("UPDATE deployments SET state = 'running'")
        .await?;
    assert!(!service.look_at_servers().await?);
    assert_eq!(worker.names("sha256:aa"), ["web:1"]);
    let waiting = of_worker().await?;
    assert_eq!(waiting.completed_at, None);
    let error = waiting.last_error.expect("why it is not done");
    assert!(error.contains("has not finished"), "{error}");

    db.execute_unprepared("UPDATE deployments SET state = 'deployed'")
        .await?;
    *local.unnamed.lock().unwrap() = true;
    assert!(!service.look_at_servers().await?);
    assert_eq!(worker.names("sha256:aa"), ["web:1"]);
    let waiting = of_worker().await?;
    assert_eq!(waiting.completed_at, None);
    let error = waiting.last_error.expect("why it is not done");
    assert!(error.contains("the control plane is not done"), "{error}");

    // Its deployments leave the name in this attempt, so it stays everywhere.
    *local.unnamed.lock().unwrap() = false;
    assert!(!service.look_at_servers().await?);
    assert_eq!(worker.names("sha256:aa"), ["web:1"]);
    assert_eq!(of_worker().await?.completed_at, None);

    assert!(service.look_at_servers().await?);
    let own = setup.own_name("sha256:aa");
    assert_eq!(local.names("sha256:aa"), std::slice::from_ref(&own));
    // The daemon in this test drops the last name; Docker gives the image one
    // of Temps' names first.
    assert!(worker.names("sha256:aa").is_empty());
    assert!(of_worker().await?.completed_at.is_some());
    Ok(())
}

/// A control plane that does not have the image cannot free its name. The
/// worker keeps the name and is done, instead of waiting forever.
#[tokio::test]
async fn a_worker_does_not_wait_for_an_image_only_it_has() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup
        .deploy("web:1", uploaded("web:1", "sha256:aa"))
        .await?;
    setup.worker(3).await?;
    let local = Arc::new(Daemon::default());
    let worker = Arc::new(Daemon::with(&[("sha256:aa", &["web:1"])]));
    *setup.workers.0.lock().unwrap() = vec![(3, Some(worker.clone()))];
    let service = setup.service(&local);

    assert!(service.look_at_servers().await?);

    assert_eq!(worker.names("sha256:aa"), ["web:1"]);
    let results = service.results(None).await?;
    assert_eq!(kept(&results[1]), [("web:1", KeptReason::Deployment)]);
    Ok(())
}

/// A server that is done is not looked at again, also after a restart: an
/// operator can give an uploaded image a name of their own then.
#[tokio::test]
async fn a_server_is_looked_at_once() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup.deploy(UPLOAD, uploaded(UPLOAD, "sha256:aa")).await?;
    let daemon = Arc::new(Daemon::with(&[("sha256:aa", &[UPLOAD, "web:1"])]));
    assert!(setup.service(&daemon).look_at_servers().await?);
    assert_eq!(daemon.names("sha256:aa"), [UPLOAD]);

    daemon.images.lock().unwrap()[0].names.push("mine:1".into());
    let service = setup.service(&daemon);
    assert!(service.look_at_servers().await?);

    assert_eq!(daemon.names("sha256:aa"), [UPLOAD, "mine:1"]);
    assert_eq!(service.results(None).await?[0].cleanup.removed_count, 1);
    Ok(())
}

/// What could not be removed is tried again; what was removed stays listed.
#[tokio::test]
async fn a_failed_removal_is_tried_again() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup.deploy(UPLOAD, uploaded(UPLOAD, "sha256:aa")).await?;
    let daemon = Arc::new(Daemon::with(&[("sha256:aa", &[UPLOAD, "a:1", "b:1"])]));
    daemon.refused.lock().unwrap().insert("b:1".to_string());
    let service = setup.service(&daemon);

    assert!(!service.look_at_servers().await?);
    let first = service.results(None).await?.remove(0).cleanup;
    assert_eq!(first.completed_at, None);
    let error = first.last_error.expect("why it is not done");
    assert!(
        error.contains("b:1") && error.contains("Docker is busy"),
        "{error}"
    );
    assert_eq!(first.removed_count, 1);

    daemon.refused.lock().unwrap().clear();
    assert!(service.look_at_servers().await?);
    let second = service.results(None).await?.remove(0).cleanup;
    assert!(second.completed_at.is_some());
    assert_eq!(second.last_error, None);
    assert_eq!(second.removed_count, 2);
    let removed: Vec<_> = second.removed.0.iter().map(|name| &name.name).collect();
    assert_eq!(removed, ["a:1", "b:1"]);
    assert_eq!(daemon.names("sha256:aa"), [UPLOAD]);
    Ok(())
}

/// A rollback reads the name of its target, and creates its own deployment a
/// moment later. The name it read is still there for it, on every server.
#[tokio::test]
async fn a_rollback_that_read_the_chosen_name_still_finds_it() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup
        .deploy("web:1", uploaded("web:1", "sha256:aa"))
        .await?;
    setup.worker(3).await?;
    let [local, worker] =
        [(); 2].map(|()| Arc::new(Daemon::with(&[("sha256:aa", &["web:1", "node:22"])])));
    *setup.workers.0.lock().unwrap() = vec![(3, Some(worker.clone()))];
    let service = setup.service(&local);
    let own = setup.own_name("sha256:aa");
    let has_chosen_name =
        || [&local, &worker].map(|daemon| daemon.names("sha256:aa").contains(&"web:1".to_string()));

    // It read `web:1` before this, and stores its deployment after it.
    assert!(!service.look_at_servers().await?);
    assert_eq!(has_chosen_name(), [true, true]);
    let error = service.results(None).await?.remove(0).cleanup.last_error;
    let error = error.expect("why it is not done");
    assert!(error.contains("just now"), "{error}");
    setup
        .deploy("web:1", uploaded("web:1", "sha256:aa"))
        .await?;
    let db = setup.db.connection_arc();
    db.execute_unprepared("UPDATE deployments SET state = 'pending' WHERE image_name = 'web:1'")
        .await?;

    assert!(!service.look_at_servers().await?);
    assert_eq!(has_chosen_name(), [true, true]);

    db.execute_unprepared("UPDATE deployments SET state = 'deployed'")
        .await?;
    assert!(!service.look_at_servers().await?);
    assert!(service.look_at_servers().await?);
    assert_eq!(has_chosen_name(), [false, false]);
    let row = ("deployed".to_string(), own.clone(), own);
    assert_eq!(setup.references(setup.project).await?, [row.clone(), row]);
    Ok(())
}

/// A server can remove names and be gone before it answers. They are listed
/// once it can be asked again, and one it did not get to is removed then.
#[tokio::test]
async fn names_are_listed_although_the_answer_was_lost() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup.deploy(UPLOAD, uploaded(UPLOAD, "sha256:aa")).await?;
    let daemon = Arc::new(Daemon::with(&[("sha256:aa", &[UPLOAD, "a:1", "b:1"])]));
    daemon.refused.lock().unwrap().insert("b:1".to_string());
    *daemon.loses_answers.lock().unwrap() = true;
    let service = setup.service(&daemon);
    let cleanup = || async {
        let mut results = service.results(None).await?;
        Ok::<_, UploadedImageNamesError>(results.remove(0).cleanup)
    };
    let name = |name: &str| RemovedName {
        name: name.to_string(),
        image_id: "sha256:aa".to_string(),
    };

    assert!(!service.look_at_servers().await?);
    assert_eq!(daemon.names("sha256:aa"), [UPLOAD, "b:1"]);
    let lost = cleanup().await?;
    assert_eq!((lost.completed_at, lost.removed_count), (None, 0));
    assert_eq!(lost.pending.0, [name("a:1"), name("b:1")]);

    // Still away: what was asked for stays noted.
    *daemon.unlisted.lock().unwrap() = true;
    assert!(!service.look_at_servers().await?);
    assert_eq!(cleanup().await?.pending, lost.pending);

    *daemon.unlisted.lock().unwrap() = false;
    *daemon.loses_answers.lock().unwrap() = false;
    daemon.refused.lock().unwrap().clear();
    assert!(service.look_at_servers().await?);
    let done = cleanup().await?;
    assert!(done.completed_at.is_some());
    assert_eq!(done.removed.0, [name("a:1"), name("b:1")]);
    assert_eq!(done.removed_count, 2);
    assert_eq!(done.pending.0, []);
    assert_eq!(daemon.names("sha256:aa"), [UPLOAD]);
    Ok(())
}

/// The list has a limit over all attempts; the count has every name.
#[tokio::test]
async fn the_list_of_removed_names_has_a_limit() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup.deploy(UPLOAD, uploaded(UPLOAD, "sha256:aa")).await?;
    let half = MAX_STORED_NAMES / 2 + 10;
    let names: Vec<String> = (0..2 * half).map(|name| format!("web:{name}")).collect();
    let all: Vec<&str> = std::iter::once(UPLOAD)
        .chain(names.iter().map(String::as_str))
        .collect();
    let daemon = Arc::new(Daemon::with(&[("sha256:aa", &all)]));
    *daemon.refused.lock().unwrap() = names[half..].iter().cloned().collect();
    let service = setup.service(&daemon);

    assert!(!service.look_at_servers().await?);
    daemon.refused.lock().unwrap().clear();
    assert!(service.look_at_servers().await?);

    let result = service.results(None).await?.remove(0).cleanup;
    assert_eq!(result.removed_count, i32::try_from(names.len())?);
    let listed: Vec<_> = result.removed.0.iter().map(|name| &name.name).collect();
    assert_eq!(listed, names[..MAX_STORED_NAMES].iter().collect::<Vec<_>>());
    Ok(())
}

/// A worker that is away does not hold up the others and is looked at once it
/// is back. A worker can have another ID for an image than the control plane
/// recorded; Temps' own name says which one it is.
#[tokio::test]
async fn every_worker_is_looked_at_when_it_can_be_reached() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup.deploy(UPLOAD, uploaded(UPLOAD, "sha256:aa")).await?;
    setup
        .deploy("shop/web:3", uploaded("shop/web:3", "sha256:aa"))
        .await?;
    setup.worker(3).await?;
    setup.worker(4).await?;
    let [local, near, away] = ["sha256:aa", "sha256:other-id", "sha256:aa"]
        .map(|id| Arc::new(Daemon::with(&[(id, &[UPLOAD, "shop/web:3", "node:22"])])));
    *setup.workers.0.lock().unwrap() = vec![(3, None), (4, Some(near.clone()))];
    let service = setup.service(&local);

    assert!(!service.look_at_servers().await?);
    assert!(!service.look_at_servers().await?);
    assert_eq!(
        local.names("sha256:aa"),
        [UPLOAD.to_string(), setup.own_name("sha256:aa")]
    );
    assert_eq!(near.names("sha256:other-id"), [UPLOAD]);
    let results = service.results(None).await?;
    let of = |node_id: i32| {
        let result = results.iter().find(|row| row.cleanup.node_id == node_id);
        result.expect("a result")
    };
    assert_eq!(of(3).node_name.as_deref(), Some("worker-3"));
    assert_eq!(of(3).cleanup.completed_at, None);
    assert_eq!(
        of(3).cleanup.last_error.as_deref(),
        Some("worker-3 is offline")
    );
    assert_eq!(
        of(4).cleanup.removed.0,
        ["node:22", "shop/web:3"].map(|name| RemovedName {
            name: name.to_string(),
            image_id: "sha256:other-id".to_string()
        })
    );
    assert!(of(4).cleanup.completed_at.is_some());

    setup.workers.0.lock().unwrap()[0].1 = Some(away.clone());
    assert!(service.look_at_servers().await?);
    assert_eq!(away.names("sha256:aa"), [UPLOAD]);
    Ok(())
}

/// Without knowing which image each managed service uses, nothing goes. The
/// reason is recorded, without any of the configuration.
#[tokio::test]
async fn nothing_goes_while_a_service_configuration_cannot_be_read() -> TestResult {
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    setup.deploy(UPLOAD, uploaded(UPLOAD, "sha256:aa")).await?;
    setup
        .managed_service(&encrypted("password=hidden-value"))
        .await?;
    let daemon = Arc::new(Daemon::with(&[("sha256:aa", &[UPLOAD, "node:22"])]));
    let service = setup.service(&daemon);

    let error = service.look_at_servers().await.expect_err("nothing goes");

    assert!(matches!(
        error,
        UploadedImageNamesError::ServiceConfig { .. }
    ));
    assert_eq!(daemon.names("sha256:aa"), [UPLOAD, "node:22"]);
    let result = service.results(None).await?.remove(0).cleanup;
    assert_eq!(result.completed_at, None);
    let recorded = result.last_error.expect("why it is not done");
    assert!(recorded.contains("'db'"), "{recorded}");
    assert!(!recorded.contains("hidden"), "{recorded}");
    Ok(())
}

#[test]
fn every_configured_image_is_found() {
    let config = serde_json::json!({
        "docker_image": "postgres:18@sha256:aa",
        "Image": " redis:8 ",
        "members": [{ "image": "ghcr.io/x/y:1", "port": 1 }],
        "password": "image",
        "empty_image": ""
    });
    let mut found = HashSet::new();
    configured_images(&config, &mut |image| {
        found.insert(without_digest(image));
    });
    assert_eq!(
        found,
        ["postgres:18", "redis:8", "ghcr.io/x/y:1"]
            .map(canonical_image_reference)
            .into()
    );
}

/// The whole way on a real daemon: an uploaded image under a name the user
/// chose, which the container of its deployment was created from, with names
/// of its archive, one of which another container uses. Skips without Docker.
#[tokio::test]
async fn names_go_from_a_real_docker_daemon() -> TestResult {
    use bollard::models::ContainerCreateBody;
    use bollard::query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, RemoveContainerOptionsBuilder,
        RemoveImageOptionsBuilder, TagImageOptionsBuilder,
    };
    use futures_util::{StreamExt, TryStreamExt};

    struct Real(bollard::Docker);
    #[async_trait::async_trait]
    impl ImageNameHost for Real {
        async fn names_of_uploads(
            &self,
            ids: &[String],
        ) -> Result<Vec<NamedImage>, ImageNameHostError> {
            let names = temps_docker_util::image_names::names_of_uploads(&self.0, ids);
            Ok(names.await?)
        }
        async fn give_upload_name(
            &self,
            id: &str,
            p: i32,
            e: i32,
        ) -> Result<String, ImageNameHostError> {
            let name = temps_docker_util::image_names::give_upload_name(&self.0, id, p, e);
            Ok(name.await?)
        }
        async fn remove_names(
            &self,
            names: &[ImageName],
        ) -> Result<Vec<NameRemoval>, ImageNameHostError> {
            let answers = temps_docker_util::image_names::remove_names(&self.0, names);
            Ok(answers.await?)
        }
    }

    let docker = match bollard::Docker::connect_with_defaults() {
        Ok(docker) if docker.ping().await.is_ok() => docker,
        _ => {
            println!("Docker unavailable; skipping names_go_from_a_real_docker_daemon");
            return Ok(());
        }
    };
    let Some(setup) = Setup::new().await? else {
        return Ok(());
    };
    // An image nobody else has: it consists of one file with a random name.
    let unique = format!("temps-names-test-{}", uuid::Uuid::new_v4().simple());
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(0);
    header.set_mode(0o644);
    archive.append_data(&mut header, &unique, std::io::empty())?;
    let archive = bytes::Bytes::from(archive.into_inner()?);
    let chosen = format!("{unique}-node:22");
    let (repository, tag) = chosen.rsplit_once(':').expect("a tag");
    docker
        .create_image(
            Some(
                CreateImageOptionsBuilder::new()
                    .from_src("-")
                    .repo(repository)
                    .tag(tag)
                    .build(),
            ),
            Some(bollard::body_full(archive)),
            None,
        )
        .boxed()
        .try_collect::<Vec<_>>()
        .await?;
    let [spare, used] = ["spare", "used"].map(|name| format!("{unique}-{name}:1"));
    for name in [&spare, &used] {
        let (repository, tag) = name.rsplit_once(':').expect("a tag");
        let options = TagImageOptionsBuilder::new().repo(repository).tag(tag);
        docker.tag_image(&chosen, Some(options.build())).await?;
    }
    let image_id = docker
        .inspect_image(&chosen)
        .await?
        .id
        .expect("an image ID");
    setup.deploy(&chosen, uploaded(&chosen, &image_id)).await?;
    let db = setup.db.connection_arc();
    let deployment = deployments::Entity::find()
        .one(db.as_ref())
        .await?
        .expect("the deployment")
        .id;
    db.execute_unprepared(&format!(
        "INSERT INTO deployment_containers
             (deployment_id, container_id, container_name, health_state, created_at, deployed_at)
         VALUES ({deployment}, 'c', 'c', 'healthy', now(), now())"
    ))
    .await?;
    let deployed = format!("{unique}-deployed");
    let create = |name: String, image: String, labels: HashMap<String, String>| {
        docker.create_container(
            Some(CreateContainerOptionsBuilder::new().name(&name).build()),
            ContainerCreateBody {
                image: Some(image),
                cmd: Some(vec!["/never-started".to_string()]),
                labels: Some(labels),
                ..Default::default()
            },
        )
    };
    create(unique.clone(), used.clone(), HashMap::new()).await?;
    let label = temps_docker_util::image_names::DEPLOYMENT_CONTAINER_LABEL.to_string();
    let labels = HashMap::from([(label, deployment.to_string())]);
    create(deployed.clone(), chosen.clone(), labels).await?;

    let service = setup.service_on(Arc::new(Real(docker.clone())));
    let first = service.look_at_servers().await;
    let done = service.look_at_servers().await;
    let left = docker.inspect_image(&image_id).await;
    let own = setup.own_name(&image_id);
    let container = docker.inspect_container(&deployed, None).await;

    for name in [&unique, &deployed] {
        let options = RemoveContainerOptionsBuilder::new().force(true).build();
        docker.remove_container(name, Some(options)).await?;
    }
    for name in [&spare, &used, &chosen, &own] {
        let options = RemoveImageOptionsBuilder::new().force(true).build();
        let _ = docker.remove_image(name, Some(options), None).await;
    }

    assert!(!first?, "the chosen name waits for the next attempt");
    assert!(done?);
    let mut left = left?.repo_tags.unwrap_or_default();
    left.sort();
    let mut expected = vec![used.clone(), own.clone()];
    expected.sort();
    assert_eq!(left, expected);
    assert_eq!(container?.image.as_deref(), Some(image_id.as_str()));
    let refers = ("deployed".to_string(), own.clone(), own);
    assert_eq!(setup.references(setup.project).await?, [refers]);
    let result = service.results(None).await?.remove(0);
    let mut removed = result.cleanup.removed.0.clone();
    removed.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(
        removed,
        [chosen, spare].map(|name| RemovedName {
            name,
            image_id: image_id.clone()
        })
    );
    assert_eq!(kept(&result), [(used.as_str(), KeptReason::Container)]);
    assert_eq!(
        result.cleanup.kept.0[0].container.as_deref(),
        Some(unique.as_str())
    );
    Ok(())
}
