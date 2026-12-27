// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use temps_deployer::{BuilderError, ImageBuilder, ImageConfig, ImageImportStream, ImageInfo};
use temps_docker_util::image_user::ImageUserError;

use super::*;
use crate::jobs::deploy_image::tests::{spawn_sequenced_agent, TrackingMockContainerDeployer};
use crate::jobs::{DeployImageJobBuilder, DeploymentTarget};
use crate::workflow::{LogWriter, WorkflowError};

/// An image store holding one image: its `USER` and the files under it.
struct FakeImageStore {
    /// `None`: an agent that does not report the image configuration.
    config: Option<ImageConfig>,
    /// Images whose configuration differs from `config`, by tag.
    per_image: HashMap<&'static str, ImageConfig>,
    files: HashMap<&'static str, Vec<u8>>,
    exported: Mutex<Vec<String>>,
    /// The image reference each export named.
    exported_from: Mutex<Vec<String>>,
    /// The image is not here until it is pulled, as after image retention.
    absent: Mutex<bool>,
    /// The id every tag names once the user of an image was read: another
    /// deployment pulled a newer version of it in between.
    moves_to: Option<&'static str>,
    inspections: Mutex<usize>,
}

impl FakeImageStore {
    fn with_user(user: Option<&str>) -> Self {
        Self {
            config: Some(ImageConfig::from_raw(&[], user, &[], &[])),
            per_image: HashMap::new(),
            files: HashMap::new(),
            exported: Mutex::new(Vec::new()),
            exported_from: Mutex::new(Vec::new()),
            absent: Mutex::new(false),
            moves_to: None,
            inspections: Mutex::new(0),
        }
    }

    fn image_with_user(mut self, image: &'static str, user: Option<&str>) -> Self {
        self.per_image
            .insert(image, ImageConfig::from_raw(&[], user, &[], &[]));
        self
    }

    fn file(mut self, path: &'static str, contents: &str) -> Self {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        let name = path.rsplit('/').next().unwrap();
        builder
            .append_data(&mut header, name, contents.as_bytes())
            .unwrap();
        self.files.insert(path, builder.into_inner().unwrap());
        self
    }
}

#[async_trait]
impl ImageBuilder for FakeImageStore {
    async fn build_image(
        &self,
        _request: temps_deployer::BuildRequest,
    ) -> Result<temps_deployer::BuildResult, BuilderError> {
        unimplemented!("not used")
    }

    async fn build_image_with_callback(
        &self,
        _request: temps_deployer::BuildRequestWithCallback,
    ) -> Result<temps_deployer::BuildResult, BuilderError> {
        unimplemented!("not used")
    }

    async fn fetch_registry_image(
        &self,
        _reference: &str,
        _tag: &str,
        _credentials: Option<temps_deployer::remote::RemotePullCredentials>,
    ) -> Result<(), BuilderError> {
        *self.absent.lock().unwrap() = false;
        Ok(())
    }

    async fn import_image(&self, _image_path: PathBuf, _tag: &str) -> Result<String, BuilderError> {
        unimplemented!("not used")
    }

    async fn save_image(&self, _image_name: &str, _output_path: &Path) -> Result<(), BuilderError> {
        unimplemented!("not used")
    }

    async fn export_path_stream(
        &self,
        image_name: &str,
        source_path: &str,
    ) -> Result<ImageImportStream, BuilderError> {
        self.exported.lock().unwrap().push(source_path.to_string());
        self.exported_from
            .lock()
            .unwrap()
            .push(image_name.to_string());
        let Some(archive) = self.files.get(source_path).cloned() else {
            return Err(BuilderError::Other(format!(
                "no {source_path} in {image_name}"
            )));
        };
        Ok(Box::pin(futures::stream::iter(vec![Ok(
            bytes::Bytes::from(archive),
        )])))
    }

    async fn extract_from_image(
        &self,
        _image_name: &str,
        _source_path: &str,
        _destination_path: &Path,
    ) -> Result<(), BuilderError> {
        unimplemented!("not used")
    }

    async fn list_images(&self) -> Result<Vec<String>, BuilderError> {
        unimplemented!("not used")
    }

    async fn remove_image(&self, _image_name: &str) -> Result<(), BuilderError> {
        unimplemented!("not used")
    }

    async fn inspect_image(&self, image_name: &str) -> Result<ImageInfo, BuilderError> {
        if image_name.ends_with("-stalled") {
            // A node that never answers.
            return std::future::pending().await;
        }
        if image_name == "missing:1" || *self.absent.lock().unwrap() {
            return Err(BuilderError::ImageNotFound(image_name.to_string()));
        }
        let mut inspections = self.inspections.lock().unwrap();
        *inspections += 1;
        let id = match self.moves_to {
            Some(other) if *inspections > 1 => other.to_string(),
            _ => format!("sha256:{image_name}"),
        };
        Ok(ImageInfo {
            id,
            architecture: "amd64".to_string(),
            os: "linux".to_string(),
            platform: "linux/amd64".to_string(),
            size_bytes: 1,
            tags: vec![image_name.to_string()],
            created: None,
            working_dir: None,
            config: self
                .per_image
                .get(image_name)
                .cloned()
                .or_else(|| self.config.clone()),
            repo_digests: Vec::new(),
        })
    }

    fn get_native_platform(&self) -> String {
        "linux/amd64".to_string()
    }
}

const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
nodejs:x:1001:1001::/home/nodejs:/bin/sh\n\
toor:x:0:0::/root:/bin/sh\n";

#[tokio::test]
async fn an_image_without_a_user_is_root_and_reads_no_files() {
    let store = FakeImageStore::with_user(None);
    assert_eq!(
        check_image_user(&store, "my-app:1").await,
        ImageUserCheck::Checked {
            declared: None,
            verdict: ImageUserVerdict::Root
        }
    );
    assert!(store.exported.lock().unwrap().is_empty());
}

#[tokio::test]
async fn root_zero_and_uid_zero_with_any_group_are_root() {
    for user in ["root", "0", "0:0", "0:staff", "root:staff"] {
        // `root` is looked up in the image's passwd, like any name.
        let store = FakeImageStore::with_user(Some(user))
            .file("/etc/passwd", PASSWD)
            .file("/etc/group", "root:x:0:\n");
        let check = check_image_user(&store, "my-app:1").await;
        assert_eq!(
            check,
            ImageUserCheck::Checked {
                declared: Some(user.to_string()),
                verdict: ImageUserVerdict::Root
            },
            "USER {user}"
        );
    }
}

#[tokio::test]
async fn a_named_user_resolves_against_the_images_own_passwd() {
    let store = FakeImageStore::with_user(Some("nodejs")).file("/etc/passwd", PASSWD);
    assert_eq!(
        check_image_user(&store, "my-app:1").await,
        ImageUserCheck::Checked {
            declared: Some("nodejs".to_string()),
            verdict: ImageUserVerdict::NonRoot { uid: 1001 }
        }
    );
    assert_eq!(*store.exported.lock().unwrap(), vec!["/etc/passwd"]);

    // A name the image maps to uid 0 is root.
    let store = FakeImageStore::with_user(Some("toor")).file("/etc/passwd", PASSWD);
    assert!(matches!(
        check_image_user(&store, "my-app:1").await,
        ImageUserCheck::Checked {
            verdict: ImageUserVerdict::Root,
            ..
        }
    ));
}

#[tokio::test]
async fn a_numeric_uid_and_gid_needs_no_files() {
    let store = FakeImageStore::with_user(Some("10001:10001"));
    assert_eq!(
        check_image_user(&store, "my-app:1").await,
        ImageUserCheck::Checked {
            declared: Some("10001:10001".to_string()),
            verdict: ImageUserVerdict::NonRoot { uid: 10001 }
        }
    );
    assert!(store.exported.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_unresolvable_named_user_is_unknown_not_root() {
    let store = FakeImageStore::with_user(Some("ghost")).file("/etc/passwd", PASSWD);
    let check = check_image_user(&store, "my-app:1").await;
    assert!(
        matches!(
            &check,
            ImageUserCheck::Checked {
                verdict: ImageUserVerdict::Unresolved(ImageUserError::UserNotFound { .. }),
                ..
            }
        ),
        "{check:?}"
    );
    let note = image_user_note(&check).expect("an unresolved user is a note, not the warning");
    assert!(note.contains("not reported as root"), "{note}");
    assert!(note.contains("ghost"), "{note}");

    // An image with no passwd to look the name up in cannot be checked.
    let store = FakeImageStore::with_user(Some("ghost"));
    let check = check_image_user(&store, "my-app:1").await;
    assert!(
        matches!(&check, ImageUserCheck::NotChecked { reason } if reason.contains("/etc/passwd")),
        "{check:?}"
    );
}

/// The image's files are read from the image that was inspected, by id,
/// never by re-resolving a tag that may have moved since.
#[tokio::test]
async fn identity_files_are_read_from_the_inspected_image_id() {
    let store = FakeImageStore::with_user(Some("nodejs")).file("/etc/passwd", PASSWD);
    check_image_user(&store, "my-app:1").await;
    assert_eq!(
        *store.exported_from.lock().unwrap(),
        vec!["sha256:my-app:1"]
    );
}

#[tokio::test]
async fn a_user_too_long_to_be_reported_is_unknown_not_root() {
    let long = format!(
        "app:{}",
        "g".repeat(temps_deployer::MAX_IMAGE_CONFIG_USER_BYTES)
    );
    let store = FakeImageStore::with_user(Some(&long));
    let check = check_image_user(&store, "my-app:1").await;
    assert!(
        matches!(&check, ImageUserCheck::NotChecked { reason } if reason.contains("longer than")),
        "{check:?}"
    );
    assert!(store.exported.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_image_that_cannot_be_inspected_or_described_is_not_checked() {
    let store = FakeImageStore::with_user(None);
    let check = check_image_user(&store, "missing:1").await;
    assert!(
        matches!(&check, ImageUserCheck::NotChecked { reason } if reason.contains("missing:1")),
        "{check:?}"
    );

    let older_agent = FakeImageStore {
        config: None,
        ..FakeImageStore::with_user(None)
    };
    let check = check_image_user(&older_agent, "my-app:1").await;
    assert!(
        matches!(&check, ImageUserCheck::NotChecked { reason } if reason.contains("did not report")),
        "{check:?}"
    );
}

#[test]
fn the_root_warning_names_the_fix_for_each_origin() {
    let preset = root_user_warning(&ImageOrigin::Preset("python".to_string()), None);
    assert!(
        preset.starts_with("⚠️ This image runs as root (uid 0)."),
        "{preset}"
    );
    assert!(preset.contains("'python' preset"), "{preset}");
    assert!(!preset.contains("your Dockerfile"), "{preset}");

    let dockerfile = root_user_warning(&ImageOrigin::RepositoryDockerfile, None);
    assert!(
        dockerfile.contains(
            "Add a non-root USER to your Dockerfile, e.g. `RUN useradd -r -u 10001 app` and \
             `USER app`"
        ),
        "{dockerfile}"
    );

    let prebuilt = root_user_warning(&ImageOrigin::PrebuiltImage, None);
    assert!(prebuilt.contains("Rebuild the image"), "{prebuilt}");

    for message in [preset, dockerfile, prebuilt] {
        assert!(message.contains(NON_ROOT_USER_DOCS_URL), "{message}");
        assert!(message.contains("The deployment continues"), "{message}");
    }
}

#[test]
fn a_non_root_user_is_noted_with_its_uid() {
    let note = image_user_note(&ImageUserCheck::Checked {
        declared: Some("nodejs".to_string()),
        verdict: ImageUserVerdict::NonRoot { uid: 1001 },
    })
    .unwrap();
    assert_eq!(note, "Image runs as user 'nodejs' (uid 1001)");
    assert_eq!(
        image_user_note(&ImageUserCheck::Checked {
            declared: None,
            verdict: ImageUserVerdict::Root
        }),
        None,
        "root gets the warning instead"
    );
}

#[test]
fn the_recorded_user_is_bounded() {
    assert_eq!(recorded_image_user(None), None);
    assert_eq!(recorded_image_user(Some("app")).as_deref(), Some("app"));
    let long = "a".repeat(MAX_RECORDED_IMAGE_USER_CHARS + 10);
    assert_eq!(
        recorded_image_user(Some(&long)).map(|user| user.chars().count()),
        Some(MAX_RECORDED_IMAGE_USER_CHARS)
    );
}

/// Every line the job writes, with nothing else.
#[derive(Default)]
struct CapturedLog(Mutex<Vec<String>>);

#[async_trait]
impl LogWriter for CapturedLog {
    async fn write_log(&self, message: String) -> Result<(), WorkflowError> {
        self.0.lock().unwrap().push(message);
        Ok(())
    }

    fn stage_id(&self) -> i32 {
        1
    }
}

fn job(
    store: FakeImageStore,
    db: Option<Arc<temps_database::DbConnection>>,
    external_image: bool,
) -> DeployImageJob {
    let mut builder = DeployImageJobBuilder::new(
        "my-app",
        temps_core::docker_socket_grant::DeployCaller::Platform,
    )
    .job_id("deploy".to_string())
    .build_job_id("build".to_string())
    .target(DeploymentTarget::Docker {
        registry_url: "local".to_string(),
        network: None,
    })
    .service_name("my-app".to_string())
    .image_builder(Arc::new(store));
    if let Some(db) = db {
        builder = builder.failed_container_retention(db, 42);
    }
    if external_image {
        builder = builder.external_image_tag("example.com/my-app:1".to_string());
    }
    builder
        .build(Arc::new(TrackingMockContainerDeployer::new()))
        .expect("valid deploy job")
}

fn image_output() -> BuildImageOutput {
    BuildImageOutput {
        image_tag: "my-app:1".to_string(),
        image_id: "sha256:my-app".to_string(),
        size_bytes: 1,
        build_context: PathBuf::from("."),
        dockerfile_path: PathBuf::from("Dockerfile"),
        image_tags_by_platform: HashMap::new(),
        builder_node_id: None,
        builder_node_ids_by_platform: HashMap::new(),
        image_ids_by_platform: HashMap::new(),
    }
}

fn mock_db() -> Arc<temps_database::DbConnection> {
    Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    )
}

fn deployment_updates(db: Arc<temps_database::DbConnection>) -> Vec<String> {
    let db = Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    db.into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .filter(|statement| statement.sql.contains("UPDATE \"deployments\""))
        .map(|statement| format!("{statement:?}"))
        .collect()
}

#[tokio::test]
async fn a_root_image_is_warned_about_once_and_recorded_on_the_row() {
    let db = mock_db();
    let job = job(FakeImageStore::with_user(None), Some(db.clone()), false);
    let log = Arc::new(CapturedLog::default());
    let mut context = WorkflowContext::new("run-42".to_string(), 42, 3, 4, log.clone());
    context
        .set_output("build", DOCKERFILE_PRESET_OUTPUT, "python")
        .unwrap();

    job.check_and_record_image_user(&image_output(), &context)
        .await
        .unwrap();

    let lines = log.0.lock().unwrap().clone();
    let warnings: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("runs as root"))
        .collect();
    assert_eq!(warnings.len(), 1, "{lines:?}");
    assert!(warnings[0].contains("'python' preset"), "{}", warnings[0]);

    drop(job);
    let updates = deployment_updates(db);
    assert_eq!(updates.len(), 1, "{updates:?}");
    let update = &updates[0];
    assert!(update.contains("runs_as_root"), "{update}");
    assert!(update.contains("image_user"), "{update}");
    assert!(update.contains("Bool(Some(true))"), "{update}");
    assert!(update.contains("42"), "{update}");
}

#[tokio::test]
async fn a_non_root_image_is_recorded_with_its_user_and_not_warned_about() {
    let db = mock_db();
    let store = FakeImageStore::with_user(Some("nodejs")).file("/etc/passwd", PASSWD);
    let job = job(store, Some(db.clone()), true);
    let log = Arc::new(CapturedLog::default());
    let context = WorkflowContext::new("run-42".to_string(), 42, 3, 4, log.clone());

    job.check_and_record_image_user(&image_output(), &context)
        .await
        .unwrap();

    let lines = log.0.lock().unwrap().clone();
    assert!(
        lines.iter().all(|line| !line.contains("runs as root")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "Image runs as user 'nodejs' (uid 1001)"),
        "{lines:?}"
    );
    drop(job);
    let updates = deployment_updates(db);
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert!(updates[0].contains("Bool(Some(false))"), "{}", updates[0]);
    assert!(updates[0].contains("\"nodejs\""), "{}", updates[0]);
}

#[tokio::test]
async fn an_image_that_was_not_checked_leaves_the_row_alone() {
    let db = mock_db();
    let older_agent = FakeImageStore {
        config: None,
        ..FakeImageStore::with_user(None)
    };
    let job = job(older_agent, Some(db.clone()), true);
    let log = Arc::new(CapturedLog::default());
    let context = WorkflowContext::new("run-42".to_string(), 42, 3, 4, log.clone());

    job.check_and_record_image_user(&image_output(), &context)
        .await
        .unwrap();

    assert!(log
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.starts_with("Could not check which user the image runs as")));
    drop(job);
    assert!(deployment_updates(db).is_empty());
}

/// A multi-architecture build is checked per architecture: one image that
/// runs as root is warned about, by name, even when the primary is not.
#[tokio::test]
async fn a_root_image_for_another_architecture_is_warned_about() {
    let db = mock_db();
    let store = FakeImageStore::with_user(Some("nodejs"))
        .file("/etc/passwd", PASSWD)
        .image_with_user("my-app:1-arm64", None);
    let job = job(store, Some(db.clone()), false);
    let log = Arc::new(CapturedLog::default());
    let context = WorkflowContext::new("run-42".to_string(), 42, 3, 4, log.clone());
    let mut output = image_output();
    output.image_tags_by_platform = HashMap::from([
        ("linux/amd64".to_string(), "my-app:1".to_string()),
        ("linux/arm64".to_string(), "my-app:1-arm64".to_string()),
    ]);

    job.check_and_record_image_user(&output, &context)
        .await
        .unwrap();

    let lines = log.0.lock().unwrap().clone();
    let warnings: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("runs as root"))
        .collect();
    assert_eq!(warnings.len(), 1, "{lines:?}");
    assert!(warnings[0].contains("my-app:1-arm64"), "{}", warnings[0]);
    drop(job);
    let updates = deployment_updates(db);
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert!(updates[0].contains("Bool(Some(true))"), "{}", updates[0]);
}

/// One image still pending at the deadline does not discard another's
/// verdict: the root primary is warned about and recorded, and only the
/// stalled image is reported as not checked.
#[tokio::test]
async fn a_root_verdict_survives_another_image_timing_out() {
    let db = mock_db();
    let job = job(FakeImageStore::with_user(None), Some(db.clone()), false);
    let log = Arc::new(CapturedLog::default());
    let context = WorkflowContext::new("run-42".to_string(), 42, 3, 4, log.clone());
    let mut output = image_output();
    output.image_tags_by_platform = HashMap::from([
        ("linux/amd64".to_string(), "my-app:1".to_string()),
        ("linux/arm64".to_string(), "my-app:1-stalled".to_string()),
    ]);

    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        job.check_and_record_image_user_within(
            &output,
            &context,
            std::time::Duration::from_millis(400),
        ),
    )
    .await;
    let finished = finished.expect("the step ends at its deadline");
    finished.expect("without the project setting nothing is refused");

    let lines = log.0.lock().unwrap().clone();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("my-app:1 runs as root")),
        "{lines:?}"
    );
    drop(job);
    let updates = deployment_updates(db);
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert!(updates[0].contains("Bool(Some(true))"), "{}", updates[0]);
}

/// A log writer that never returns, like a stalled log store.
struct StalledLog;

#[async_trait]
impl LogWriter for StalledLog {
    async fn write_log(&self, _message: String) -> Result<(), WorkflowError> {
        std::future::pending().await
    }

    fn stage_id(&self) -> i32 {
        1
    }
}

/// One deadline covers the whole step, the log line and the row update
/// included, so a stalled write cannot keep the replicas from starting.
#[tokio::test]
async fn the_whole_advisory_step_is_bounded_by_one_deadline() {
    let job = job(FakeImageStore::with_user(None), Some(mock_db()), false);
    let context = WorkflowContext::new("run-42".to_string(), 42, 3, 4, Arc::new(StalledLog));
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        job.check_and_record_image_user_within(
            &image_output(),
            &context,
            std::time::Duration::from_millis(100),
        ),
    )
    .await;
    let finished = finished.expect("the step ends at its deadline");
    finished.expect("without the project setting nothing is refused");
}

#[test]
fn the_origin_follows_what_built_the_image() {
    let context = WorkflowContext::new(
        "run-1".to_string(),
        1,
        1,
        1,
        Arc::new(CapturedLog::default()),
    );
    let built = job(FakeImageStore::with_user(None), None, false);
    assert_eq!(
        built.image_origin(&context),
        ImageOrigin::RepositoryDockerfile
    );
    let prebuilt = job(FakeImageStore::with_user(None), None, true);
    assert_eq!(prebuilt.image_origin(&context), ImageOrigin::PrebuiltImage);

    let mut context = context;
    context
        .set_output("build", DOCKERFILE_PRESET_OUTPUT, "go")
        .unwrap();
    assert_eq!(
        built.image_origin(&context),
        ImageOrigin::Preset("go".to_string())
    );
}

fn refusing(mut job: DeployImageJob) -> DeployImageJob {
    job.config.refuse_root_images = true;
    job
}

fn context_with(log: Arc<dyn LogWriter>) -> WorkflowContext {
    WorkflowContext::new("run-42".to_string(), 42, 3, 4, log)
}

/// A project that refuses root images: the deployment fails, says why in its
/// log instead of the warning, and still records the user.
#[tokio::test]
async fn a_project_can_refuse_an_image_that_runs_as_root() {
    let db = mock_db();
    let job = refusing(job(
        FakeImageStore::with_user(None),
        Some(db.clone()),
        false,
    ));
    let log = Arc::new(CapturedLog::default());

    let error = job
        .check_and_record_image_user(&image_output(), &context_with(log.clone()))
        .await
        .expect_err("refused");
    assert!(
        matches!(error, WorkflowError::ImageRefused { .. }),
        "{error:?}"
    );
    let error = error.to_string();

    for part in ["'my-app:1' runs as root", "USER app", "Container security"] {
        assert!(error.contains(part), "{error}");
    }
    let lines = log.0.lock().unwrap().clone();
    assert!(
        lines.iter().all(|line| !line.contains("continues")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.starts_with("ERROR: ")),
        "{lines:?}"
    );
    drop(job);
    let updates = deployment_updates(db);
    assert!(updates[0].contains("Bool(Some(true))"), "{updates:?}");
}

#[tokio::test]
async fn a_project_that_refuses_root_deploys_an_image_with_a_user() {
    let store = FakeImageStore::with_user(Some("nodejs")).file("/etc/passwd", PASSWD);
    refusing(job(store, Some(mock_db()), true))
        .check_and_record_image_user(
            &image_output(),
            &context_with(Arc::new(CapturedLog::default())),
        )
        .await
        .expect("uid 1001 is accepted");
}

/// What the first check cannot tell does not decide: the control plane may
/// hold no copy of the image, or none that any node will run.
#[tokio::test]
async fn a_project_that_refuses_root_leaves_what_the_first_check_cannot_tell_to_the_nodes() {
    let older_agent = FakeImageStore {
        config: None,
        ..FakeImageStore::with_user(None)
    };
    let absent = FakeImageStore {
        absent: Mutex::new(true),
        ..FakeImageStore::with_user(None)
    };
    for store in [older_agent, absent] {
        let log = Arc::new(CapturedLog::default());
        refusing(job(store, Some(mock_db()), true))
            .check_and_record_image_user(&image_output(), &context_with(log.clone()))
            .await
            .expect("each node decides on its own copy");
        let lines = log.0.lock().unwrap().clone();
        assert!(
            lines.iter().any(|line| line.contains("its own copy")),
            "{lines:?}"
        );
    }
}

/// A slow write after the check does not lose a refusal.
#[tokio::test(start_paused = true)]
async fn a_stalled_log_does_not_hide_that_an_image_runs_as_root() {
    let step = std::time::Duration::from_secs(2);
    for (user, refused) in [(None, true), (Some("1000"), false)] {
        let result = refusing(job(FakeImageStore::with_user(user), None, false))
            .check_and_record_image_user_within(
                &image_output(),
                &context_with(Arc::new(StalledLog)),
                step,
            )
            .await;
        assert_eq!(result.is_err(), refused, "{user:?}: {result:?}");
    }
}

/// How one replica ended: why it failed (an accepted one waits in vain for
/// an app no test runs), and whether its container may be kept for its logs.
struct Replica {
    error: String,
    may_be_kept: bool,
    deployer: Arc<TrackingMockContainerDeployer>,
}

impl Replica {
    fn created(&self) -> usize {
        self.deployer.deployed_containers.lock().unwrap().len()
    }
}

/// Deploy one replica on a node whose image store is `store`, with a job
/// whose control plane holds a version of the image that runs as uid 1000.
async fn deploy_replica(refuse: bool, store: Option<FakeImageStore>) -> Replica {
    let mut job = job(FakeImageStore::with_user(Some("1000")), None, true);
    job.config.refuse_root_images = refuse;
    deploy_replica_of(job, store).await
}

/// Deploy one replica of `job` on a node whose image store is `store`.
async fn deploy_replica_of(mut job: DeployImageJob, store: Option<FakeImageStore>) -> Replica {
    let deployer = Arc::new(TrackingMockContainerDeployer::new());
    job.config.health_check_timeout_secs = 1;
    let created: Arc<dyn temps_deployer::ContainerDeployer> = deployer.clone();
    let context = context_with(Arc::new(CapturedLog::default()));
    let error = job
        .deploy_single_replica(
            "my-app:1",
            &context,
            0,
            None,
            &created,
            crate::jobs::deploy_image::ReplicaTarget {
                assignment: &crate::services::NodeAssignment::Local,
                docker_socket_required: false,
                image_store: store.map(|store| Arc::new(store) as Arc<dyn ImageBuilder>),
            },
        )
        .await
        .expect_err("no app answers")
        .to_string();
    Replica {
        error,
        may_be_kept: !job.retention_forbidden.load(Ordering::Acquire),
        deployer,
    }
}

/// The copy on the node that creates the replica decides, not the one the
/// control plane holds: the node may have another version of the tag.
#[tokio::test]
async fn a_replica_is_refused_over_its_own_nodes_copy_before_it_is_created() {
    let unlisted = FakeImageStore::with_user(Some("ghost")).file("/etc/passwd", PASSWD);
    let older_agent = FakeImageStore {
        config: None,
        ..FakeImageStore::with_user(None)
    };
    for (store, reason) in [
        (Some(FakeImageStore::with_user(None)), "runs as root"),
        (Some(unlisted), "could not tell which user"),
        (Some(older_agent), "could not tell which user"),
        (None, "no image store"),
    ] {
        let replica = deploy_replica(true, store).await;
        assert!(replica.error.contains(reason), "{}", replica.error);
        assert!(replica.error.contains("Container security"), "{reason}");
        assert_eq!(replica.created(), 0, "{reason}");
    }

    // Off, nothing is inspected and the same image starts.
    assert_eq!(deploy_replica(false, None).await.created(), 1);
    // On, an image with a user starts.
    let store = FakeImageStore::with_user(Some("nodejs")).file("/etc/passwd", PASSWD);
    let replica = deploy_replica(true, Some(store)).await;
    assert_eq!(replica.created(), 1, "{}", replica.error);
    assert!(replica.may_be_kept);
}

/// Lets every image through, as a plugin whose rule the image meets does.
struct Admits;

#[async_trait]
impl temps_deployer::image_admission::ImageAdmission for Admits {
    async fn admit(
        &self,
        _request: &temps_deployer::image_admission::ImageAdmissionRequest,
    ) -> Result<
        temps_deployer::image_admission::ImageAdmissionDecision,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Ok(temps_deployer::image_admission::ImageAdmissionDecision::Admit)
    }
}

/// A replica whose image was admitted is created from the image ID that was
/// checked, not from its tag. The user that counts is that image's: what the
/// tag names by then says nothing about the container.
#[tokio::test]
async fn an_admitted_replica_is_refused_over_the_image_it_is_created_from() {
    // The ID the control plane's store gives the tag, which is admitted.
    const ADMITTED: &str = "sha256:my-app:1";
    let admitted_job = || {
        let mut job = refusing(job(FakeImageStore::with_user(Some("1000")), None, true));
        job.image_admission = Some(Arc::new(Admits));
        job
    };

    // The admitted image runs as root; the tag has come to name one that
    // does not.
    let node = FakeImageStore::with_user(Some("nodejs"))
        .file("/etc/passwd", PASSWD)
        .image_with_user(ADMITTED, None);
    let replica = deploy_replica_of(admitted_job(), Some(node)).await;
    assert!(replica.error.contains("runs as root"), "{}", replica.error);
    assert!(replica.error.contains(ADMITTED), "{}", replica.error);
    assert_eq!(replica.created(), 0);

    // The other way round, the admitted image is the one that starts.
    let node = FakeImageStore::with_user(None)
        .file("/etc/passwd", PASSWD)
        .image_with_user(ADMITTED, Some("nodejs"));
    let replica = deploy_replica_of(admitted_job(), Some(node)).await;
    assert_eq!(replica.created(), 1, "{}", replica.error);
    assert!(replica.may_be_kept);
}

/// A worker answers for its own copy through its agent, whatever this
/// control plane holds, if anything.
#[tokio::test]
async fn a_workers_agent_answers_for_its_own_copy() {
    for (user, refused) in [("0", true), ("1000", false)] {
        let answer = serde_json::to_string(&ImageInfo {
            id: "sha256:on-the-worker".to_string(),
            architecture: "arm64".to_string(),
            os: "linux".to_string(),
            platform: "linux/arm64".to_string(),
            size_bytes: 1,
            tags: vec!["my-app:1".to_string()],
            created: None,
            working_dir: None,
            config: Some(ImageConfig::from_raw(&[], Some(user), &[], &[])),
            repo_digests: Vec::new(),
        })
        .expect("image info is JSON");
        let url = spawn_sequenced_agent(1, move |request| {
            assert!(
                request.starts_with("GET /agent/images/inspect?"),
                "{request}"
            );
            ("200 OK", answer.clone())
        })
        .await;
        let worker: Arc<dyn ImageBuilder> = Arc::new(
            temps_deployer::remote::RemoteNodeDeployer::new(
                url,
                "token".to_string(),
                "worker-1".to_string(),
            )
            .expect("agent client"),
        );
        let result = refusing(job(FakeImageStore::with_user(Some("1000")), None, true))
            .require_non_root_image(
                Some(worker),
                "my-app:1",
                "worker-1",
                &context_with(Arc::new(CapturedLog::default())),
            )
            .await;
        match result {
            Ok(Some(checked)) => {
                assert!(!refused, "USER {user}");
                assert_eq!(checked.id, "sha256:on-the-worker");
            }
            Ok(None) => panic!("the project refuses root images"),
            Err(error) => assert!(refused, "USER {user}: {error}"),
        }
    }
}

/// A node that never answers does not hold the deployment up for ever, and
/// is not taken for a yes.
#[tokio::test(start_paused = true)]
async fn a_node_that_does_not_answer_is_refused_at_the_deadline() {
    let node: Arc<dyn ImageBuilder> = Arc::new(FakeImageStore::with_user(Some("1000")));
    let result = refusing(job(FakeImageStore::with_user(Some("1000")), None, true))
        .require_non_root_image(
            Some(node),
            "my-app:1-stalled",
            "worker-1",
            &context_with(Arc::new(CapturedLog::default())),
        )
        .await;
    let Err(error) = result else {
        panic!("nothing is known about this image");
    };
    let error = error.to_string();
    assert!(error.contains("took longer than"), "{error}");
    assert!(error.contains("worker-1"), "{error}");
}

/// A container is created by tag: when the tag moved after the check, the
/// container may run something else, so it is not kept for its logs.
#[tokio::test]
async fn a_replica_of_a_tag_that_moved_after_the_check_is_not_kept() {
    let store = FakeImageStore {
        moves_to: Some("sha256:another"),
        ..FakeImageStore::with_user(Some("1000"))
    };
    let replica = deploy_replica(true, Some(store)).await;
    assert!(
        replica.error.contains("sha256:another"),
        "{}",
        replica.error
    );
    assert_eq!(replica.created(), 1);
    assert!(!replica.may_be_kept);
}

/// A project's job that refuses root images, deploying a registry image here.
fn executed_job(
    store: FakeImageStore,
    deployer: Arc<TrackingMockContainerDeployer>,
) -> DeployImageJob {
    DeployImageJobBuilder::new(
        "my-app",
        temps_core::docker_socket_grant::DeployCaller::Platform,
    )
    .job_id("deploy".to_string())
    .build_job_id("build".to_string())
    .target(DeploymentTarget::Docker {
        registry_url: "local".to_string(),
        network: None,
    })
    .service_name("my-app".to_string())
    .image_builder(Arc::new(store))
    .external_image_tag("example.com/my-app:1".to_string())
    .refuse_root_images(true)
    .health_check_timeout_secs(1)
    .build(deployer)
    .expect("valid deploy job")
}

/// An image that image retention removed is pulled again before it is judged.
#[tokio::test]
async fn an_image_pulled_again_for_the_deployment_is_checked_after_the_pull() {
    use crate::workflow::WorkflowTask;

    for (user, refused) in [(None, true), (Some("1000"), false)] {
        let deployer = Arc::new(TrackingMockContainerDeployer::new());
        let store = FakeImageStore {
            absent: Mutex::new(true),
            ..FakeImageStore::with_user(user)
        };
        let Err(error) = executed_job(store, deployer.clone())
            .execute(context_with(Arc::new(CapturedLog::default())))
            .await
        else {
            panic!("no app answers");
        };
        let error = error.to_string();
        assert_eq!(error.contains("runs as root"), refused, "{error}");
        let created = deployer.deployed_containers.lock().unwrap().len();
        assert_eq!(created, usize::from(!refused), "{error}");
    }
}

/// The refusal comes before the job starts any container.
#[tokio::test]
async fn a_refused_image_starts_no_container() {
    use crate::workflow::WorkflowTask;

    let deployer = Arc::new(TrackingMockContainerDeployer::new());
    let job = executed_job(FakeImageStore::with_user(None), deployer.clone());

    let error = match job
        .execute(context_with(Arc::new(CapturedLog::default())))
        .await
    {
        Ok(_) => panic!("the image must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("runs as root"), "{error}");
    assert!(deployer.deployed_containers.lock().unwrap().is_empty());
}
