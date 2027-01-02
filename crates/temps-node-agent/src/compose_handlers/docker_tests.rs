// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A worker's volumes over several deployments, end to end: the control
//! plane's own client calls these handlers over HTTP, and they run the stack on
//! a real Docker daemon. Every test deploys a uniquely named stack and removes
//! only that stack.

use super::*;
use temps_core::sealed_request::NodeSealing;
use temps_deployer::remote::RemoteNodeDeployer;
use temps_docker_capture::{FaultyDocker, INJECTED_MESSAGE};

const IMAGE: &str = "alpine:3.22";
const PROJECT_LABEL: &str = "com.docker.compose.project";

/// A worker node and the control plane's connection to it.
struct Worker {
    project: String,
    data_dir: tempfile::TempDir,
    client: RemoteNodeDeployer,
    server: tokio::task::JoinHandle<()>,
    deployments: std::cell::Cell<u32>,
    /// What became of the stack the last failed deployment was to replace.
    previous: std::cell::RefCell<PreviousStack>,
}

impl Worker {
    async fn new(name: &str) -> Option<Self> {
        Self::with_docker(name, bollard::Docker::connect_with_defaults().ok()?).await
    }

    async fn with_docker(name: &str, docker: bollard::Docker) -> Option<Self> {
        let compose = tokio::process::Command::new("docker")
            .args(["compose", "version"])
            .output()
            .await;
        if docker.ping().await.is_err() || !compose.is_ok_and(|output| output.status.success()) {
            println!("Docker Compose is unavailable; skipping runtime test");
            return None;
        }
        let Some(root) = daemon_visible_root() else {
            println!(
                "The Docker daemon cannot see this host's temporary or home directory, so a \
                 worker's bind-mounted volumes cannot be tested; skipping runtime test"
            );
            return None;
        };
        let data_dir = tempfile::Builder::new()
            .prefix("temps-compose-it-")
            .tempdir_in(root)
            .unwrap();
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let state = ComposeHostState::new(
            Some(docker),
            data_dir.path().to_path_buf(),
            Arc::new(std::sync::RwLock::new("127.0.0.1".to_string())),
            temps_host_policy::LocalHostPolicy::unrestricted(),
        );
        let app = axum::Router::new()
            .route(COMPOSE_PREPARE_PATH, axum::routing::post(prepare))
            .route("/agent/compose/deploy", axum::routing::post(deploy))
            .route("/agent/compose/teardown", axum::routing::post(teardown))
            .route("/agent/compose/discard", axum::routing::post(discard))
            .layer(axum::extract::DefaultBodyLimit::disable())
            .layer(Extension(Arc::new(crate::auth::AgentAuth::new("token"))))
            .layer(Extension(Arc::new(state)))
            .layer(Extension(Arc::new(AgentResourceLimits::new())))
            .layer(Extension(Arc::new(SealedRequestState {
                key: crate::sealed_requests::NodeRequestKey::fixed(Some(private)),
                node_name: "worker-a".to_string(),
            })));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = RemoteNodeDeployer::new(url, "token".to_string(), "worker-a".to_string())
            .unwrap()
            .with_sealing(NodeSealing::Key(public));
        Some(Self {
            project: format!("temps-it-{name}-{}", uuid::Uuid::new_v4().simple()),
            data_dir,
            client,
            server,
            deployments: std::cell::Cell::new(0),
            previous: Default::default(),
        })
    }

    /// The steps of the deployment job: prepare on the worker, stop what runs,
    /// start the candidate, and drop the control plane's checkout.
    async fn deploy(&self, compose: &str, files: &[(&str, &str)]) -> Vec<String> {
        self.try_deploy(compose, files, || ()).await.unwrap()
    }

    /// The same, doing something once it is prepared.
    async fn try_deploy(
        &self,
        compose: &str,
        files: &[(&str, &str)],
        prepared: impl FnOnce(),
    ) -> Result<Vec<String>, ComposeError> {
        self.deployments.set(self.deployments.get() + 1);
        let generation = format!("deployment-{}-a", self.deployments.get());
        let checkout = tempfile::tempdir().unwrap();
        write_files(checkout.path(), files);
        write_files(checkout.path(), &[("docker-compose.yml", compose)]);
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let request = ComposeDeployRequest {
            public_ports: Default::default(),
            output_sink: Some(ComposeOutputSink(Arc::new({
                let lines = lines.clone();
                move |batch| {
                    lines.lock().unwrap().extend(batch);
                    Box::pin(async {})
                }
            }))),
            project_name: self.project.clone(),
            compose_content: compose.to_string(),
            env_content: None,
            work_dir: std::env::temp_dir(),
            compose_path: Some("docker-compose.yml".to_string()),
            environment_vars: HashMap::new(),
            secrets: HashMap::new(),
            secret_compose_services: HashMap::new(),
            build_args: HashMap::new(),
            labels: HashMap::from([("sh.temps.managed".to_string(), "true".to_string())]),
            repo_dir: Some(checkout.path().to_path_buf()),
            compose_override: None,
            relaxed_capability_services: Vec::new(),
            unsandboxed_services: Vec::new(),
            ready_timeout: None,
            routed_services: Vec::new(),
        };
        let spec = ComposePrepareSpec::from_request(&request, &generation, Default::default());
        let output = request.output_sink.as_ref();
        self.client
            .compose_prepare(&spec, Some(checkout.path()), output)
            .await?;
        checkout.close().expect("remove the checkout");
        prepared();
        let stopped = self
            .client
            .compose_teardown(&ComposeStackRequest {
                project_name: self.project.clone(),
                generation: Some(generation.clone()),
                compose_path: Some("docker-compose.yml".to_string()),
                remove_secrets: false,
            })
            .await;
        if let Err(error) = stopped {
            let previous = self
                .client
                .compose_discard_generation(&self.project, &generation)
                .await
                .expect("discard");
            self.previous.replace(previous);
            return Err(error);
        }
        self.client
            .compose_deploy(&self.project, &generation, output)
            .await
            .map_err(|failure| {
                self.previous.replace(failure.previous_stack);
                failure.error
            })?;
        let lines = lines.lock().unwrap();
        Ok(lines
            .iter()
            .filter(|line| line.starts_with("WARN "))
            .cloned()
            .collect())
    }

    fn generation_dir(&self, generation: &str) -> PathBuf {
        self.data_dir
            .path()
            .join("compose-stacks")
            .join(&self.project)
            .join(generation)
    }

    fn container(&self) -> String {
        let listed = docker(&[
            "ps",
            "--quiet",
            "--filter",
            &format!("label={PROJECT_LABEL}={}", self.project),
        ]);
        assert_eq!(listed.lines().count(), 1, "{listed}");
        listed
    }

    fn exec(&self, script: &str) -> String {
        docker(&["exec", &self.container(), "sh", "-c", script])
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.server.abort();
        let filter = format!("label={PROJECT_LABEL}={}", self.project);
        for (list, remove) in [
            (["ps", "--all", "--quiet"].as_slice(), ["rm", "--force"]),
            (&["network", "ls", "--quiet"], ["network", "rm"]),
        ] {
            let Ok(listed) = std::process::Command::new("docker")
                .args(list)
                .args(["--filter", &filter])
                .output()
            else {
                continue;
            };
            let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
            let ids: Vec<&str> = listed.split_whitespace().collect();
            if !ids.is_empty() {
                let _ = std::process::Command::new("docker")
                    .args(remove)
                    .args(ids)
                    .output();
            }
        }
    }
}

fn docker(args: &[&str]) -> String {
    let output = std::process::Command::new("docker")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "docker {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
}

/// A directory on this host that the Docker daemon sees at the same path, to
/// hold the worker's data directory: its volumes are bind mounts.
///
/// The host's temporary directory first, which is the daemon's own on Linux.
/// A daemon in a VM (Colima, a remote context) shares only some host paths:
/// Colima shares the home directory but not macOS's `/var/folders`, where the
/// daemon then creates an empty, root-owned directory for every bind mount
/// and the stack's user cannot write its volume. So when the daemon does not
/// see a file written under the temporary directory, a directory under the
/// home directory is tried. `None` when the daemon sees neither.
fn daemon_visible_root() -> Option<&'static Path> {
    static ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        // Docker answers (the caller checked), so a probe that cannot run is
        // a failure to report, not a reason to skip every test.
        if let Err(error) = ensure_image() {
            panic!("preparing the bind-mount probe: {error}");
        }
        let home = std::env::home_dir().map(|home| home.join(".cache").join("temps-tests"));
        [Some(std::env::temp_dir()), home]
            .into_iter()
            .flatten()
            .find(|root| match daemon_sees(root) {
                Ok(seen) => seen,
                Err(error) => panic!(
                    "probing whether the Docker daemon sees {}: {error}",
                    root.display()
                ),
            })
    })
    .as_deref()
}

/// How long pulling the probe's image may take, and one probe.
const PULL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Pulls [`IMAGE`] unless the daemon has it, so a probe never pulls and a
/// failed pull is reported as one.
fn ensure_image() -> Result<(), String> {
    let inspect = run_within(
        std::process::Command::new("docker").args(["image", "inspect", IMAGE]),
        PROBE_TIMEOUT,
    )?;
    if inspect.status.success() {
        return Ok(());
    }
    let pull = run_within(
        std::process::Command::new("docker").args(["pull", IMAGE]),
        PULL_TIMEOUT,
    )?;
    if pull.status.success() {
        Ok(())
    } else {
        Err(format!(
            "docker pull {IMAGE} exited with {}: {}",
            pull.status,
            String::from_utf8_lossy(&pull.stderr).trim()
        ))
    }
}

/// Whether a file written under `root` shows up in a container that
/// bind-mounts its directory. `Ok(false)` when it does not, or when the
/// daemon refuses to mount it; `Err` when the probe itself fails.
fn daemon_sees(root: &Path) -> Result<bool, String> {
    if std::fs::create_dir_all(root).is_err() {
        return Ok(false);
    }
    let Ok(probe) = tempfile::Builder::new()
        .prefix("temps-bind-probe-")
        .tempdir_in(root)
    else {
        return Ok(false);
    };
    if std::fs::write(probe.path().join("marker"), b"seen").is_err() {
        return Ok(false);
    }
    let mount = format!("{}:/probe:ro", probe.path().display());
    let output = run_within(
        std::process::Command::new("docker").args([
            "run",
            "--rm",
            "--pull",
            "never",
            "-v",
            &mount,
            IMAGE,
            "test",
            "-f",
            "/probe/marker",
        ]),
        PROBE_TIMEOUT,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => Ok(true),
        // `test -f` found no file: the daemon mounted a directory of its own.
        Some(1) => Ok(false),
        // The daemon refused this path: Docker's own wording when a VM does
        // not share it. Any other daemon error (exit 125) is reported.
        Some(125) if refuses_the_path(&stderr) => Ok(false),
        _ => Err(format!(
            "docker run exited with {}: {}",
            output.status,
            stderr.trim()
        )),
    }
}

/// Whether `docker run` failed because the daemon will not mount a host
/// path it does not share, as Docker Desktop reports it.
fn refuses_the_path(stderr: &str) -> bool {
    stderr.contains("Mounts denied") || stderr.contains("is not shared from the host")
}

#[test]
fn only_a_refused_path_counts_as_unseen() {
    assert!(refuses_the_path(
        "docker: Error response from daemon: Mounts denied: \nThe path /var/folders/x \
         is not shared from the host and is not known to Docker."
    ));
    assert!(!refuses_the_path(
        "docker: Error response from daemon: error while mounting volume: no space left on device"
    ));
    assert!(!refuses_the_path(
        "docker: Error response from daemon: failed to create task: mount propagation failed"
    ));
}

/// Runs `command` to completion, killing it if it takes longer than
/// `timeout`. Its output is small (an image pull's progress at most), so
/// the pipes are read once it exits.
fn run_within(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Result<std::process::Output, String> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("starting {command:?}: {error}"))?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{command:?} did not finish within {timeout:?}"));
            }
            Err(error) => return Err(format!("waiting for {command:?}: {error}")),
        }
    }
    child
        .wait_with_output()
        .map_err(|error| format!("reading the output of {command:?}: {error}"))
}

/// Runs as this test's user, so what it writes can be removed with the test's
/// directory.
fn compose() -> String {
    use std::os::unix::fs::MetadataExt;
    let mine = tempfile::tempfile().unwrap().metadata().unwrap();
    format!(
        "services:\n  app:\n    image: {IMAGE}\n    user: \"{}:{}\"\n    command: [\"sleep\", \"600\"]\n    init: true\n    restart: \"no\"\n    stop_grace_period: 1s\n    volumes:\n      - ./config:/config:ro\n      - ./data:/data\n",
        mine.uid(),
        mine.gid()
    )
}

const READ: &str = "cat /config/f /data/seed; cat /data/database 2>/dev/null || true";

#[tokio::test]
async fn volumes_on_a_worker_outlive_each_checkout() {
    let Some(worker) = Worker::new("worker").await else {
        return;
    };
    let files = |version: &'static str| [("config/f", version), ("data/seed", version)];
    worker.deploy(&compose(), &files("v1\n")).await;
    // Nothing written: both follow the repository.
    let warnings = worker.deploy(&compose(), &files("v2\n")).await;
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(worker.exec(READ), "v2\nv2");
    worker.exec("echo rows > /data/database");

    let warnings = worker.deploy(&compose(), &files("v3\n")).await;
    for _ in 0..2 {
        assert_eq!(worker.exec(READ), "v3\nv2\nrows");
        docker(&["restart", "--time", "0", &worker.container()]);
    }
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("'./data'"), "{warnings:?}");
    // The earlier checkouts are gone from the worker too.
    assert!(!worker.generation_dir("deployment-1-a").exists());
    assert!(!worker.generation_dir("deployment-2-a").exists());
    assert!(worker.generation_dir("deployment-3-a").exists());

    // A rollback.
    worker.deploy(&compose(), &files("v1\n")).await;
    assert_eq!(worker.exec(READ), "v1\nv2\nrows");
}

/// The commands a refusal prints that keep the data, in order.
fn commands(refusal: &str) -> Vec<String> {
    refusal
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .filter(|line| !line.starts_with("mv -- "))
        .map(str::to_string)
        .collect()
}

fn run(command: &str) {
    let output = std::process::Command::new("sh")
        .args(["-c", command])
        .output()
        .unwrap();
    assert!(output.status.success(), "{command}: {output:?}");
}

/// A stack an earlier agent started: containers mount the checkout it kept.
fn start_earlier_stack(worker: &Worker, files: &[(&str, &str)]) -> PathBuf {
    let old = worker.generation_dir("deployment-0-old");
    let source = old.join("source");
    write_files(&source, &[("docker-compose.yml", &compose())]);
    write_files(&source, files);
    // Docker would make it root's.
    std::fs::create_dir_all(source.join("data")).unwrap();
    write_files(old.parent().unwrap(), &[("current", "deployment-0-old")]);
    let started = std::process::Command::new("docker")
        .args(["compose", "-p", &worker.project, "up", "-d"])
        .current_dir(&source)
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    source
}

/// Refused with commands that work as printed, and then deployed.
#[tokio::test]
async fn data_in_a_checkout_an_earlier_agent_kept_is_refused_and_then_deployed() {
    let Some(worker) = Worker::new("worker-upgrade").await else {
        return;
    };
    let source = start_earlier_stack(&worker, &[("config/f", "c1\n"), ("data/seed", "s1\n")]);
    worker.exec("echo rows > /data/database");
    let container = worker.container();
    let files = [("config/f", "c2\n"), ("data/seed", "s2\n")];

    let error = worker
        .try_deploy(&compose(), &files, || ())
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("must be copied first"), "{error}");
    assert!(error.contains("worker-a"), "{error}");
    assert_eq!(worker.container(), container);
    assert_eq!(worker.exec(READ), "c1\ns1\nrows");
    for command in commands(&error) {
        run(&command);
    }
    worker.deploy(&compose(), &files).await;
    assert_eq!(worker.exec(READ), "c2\ns1\nrows");
    worker
        .deploy(&compose(), &[("config/f", "c3\n"), ("data/seed", "s3\n")])
        .await;
    assert_eq!(worker.exec(READ), "c3\ns1\nrows");
    // Temps never removes the original.
    assert_eq!(
        std::fs::read_to_string(source.join("data/database")).unwrap(),
        "rows\n"
    );
}

/// Written between preparing and stopping: the stack runs again, and the
/// control plane gets the same typed refusal.
#[tokio::test]
async fn data_written_after_preparation_is_refused_by_the_worker() {
    let Some(worker) = Worker::new("worker-race").await else {
        return;
    };
    let source = start_earlier_stack(&worker, &[("config/f", "c1\n")]);
    let container = worker.container();
    let files = [("config/f", "c2\n"), ("data/seed", "s2\n")];

    let error = worker
        .try_deploy(&compose(), &files, || {
            worker.exec("echo rows > /data/database");
        })
        .await
        .unwrap_err();

    let ComposeError::VolumesInCheckout { project, details } = error else {
        panic!("{error}");
    };
    assert_eq!(project, worker.project);
    assert!(details.contains("started again"), "{details}");
    assert_eq!(worker.container(), container);
    assert_eq!(worker.exec("cat /config/f /data/database"), "c1\nrows");
    assert!(source.exists());
    assert!(!worker.generation_dir("deployment-1-a").exists());

    // Nor is it stopped for a generation that is not there any more.
    let error = worker
        .client
        .compose_teardown(&ComposeStackRequest {
            project_name: worker.project.clone(),
            generation: Some("deployment-9-gone".to_string()),
            compose_path: Some("docker-compose.yml".to_string()),
            remove_secrets: true,
        })
        .await
        .unwrap_err();
    assert!(!matches!(error, ComposeError::VolumesInCheckout { .. }));
    assert!(error.to_string().contains("not prepared"), "{error}");
    assert_eq!(worker.container(), container);

    for command in commands(&details) {
        run(&command);
    }
    worker.deploy(&compose(), &files).await;
    assert_eq!(worker.exec("cat /config/f /data/database"), "c2\nrows");
}

/// Runs from the checkout an earlier agent kept, after the operator copied what
/// it stores: what the deployments below must give back.
async fn earlier_stack_with_copied_data(worker: &Worker) -> (PathBuf, String) {
    let source = start_earlier_stack(worker, &[("config/f", "c1\n"), ("data/seed", "s1\n")]);
    worker.exec("echo rows > /data/database");
    let error = worker
        .try_deploy(&compose(), &[("config/f", "c2\n")], || ())
        .await
        .unwrap_err()
        .to_string();
    let container = worker.container();
    for command in commands(&error) {
        run(&command);
    }
    docker(&["start", &container]);
    (source, container)
}

fn assert_runs_as_before(worker: &Worker, source: &Path, container: &str) {
    assert_eq!(worker.container(), container);
    assert_eq!(worker.exec(READ), "c1\ns1\nrows");
    assert_data_untouched(source);
    let written = format!("more-{}", uuid::Uuid::new_v4().simple());
    worker.exec(&format!("touch /data/{written}"));
    // A daemon in a virtual machine shares its files with a delay.
    let written = source.join("data").join(written);
    let removed = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::fs::remove_file(&written).is_ok()
    });
    assert!(removed, "it writes to its own checkout");
    // And it is what stopping or removing the stack acts on.
    let current = worker.generation_dir("current");
    assert_eq!(
        std::fs::read_to_string(current).unwrap(),
        "deployment-0-old"
    );
}

fn assert_data_untouched(source: &Path) {
    for (file, content) in [("database", "rows\n"), ("seed", "s1\n")] {
        let path = source.join("data").join(file);
        assert_eq!(std::fs::read_to_string(path).unwrap(), content);
    }
}

/// One more volume, with a copy of its content that is lost before the start.
fn compose_with_lost_volume() -> (String, [(&'static str, &'static str); 3]) {
    let compose = compose().replace(
        "      - ./data:/data\n",
        "      - ./data:/data\n      - ./one:/one\n      - ./two:/two\n",
    );
    (
        compose,
        [("config/f", "c2\n"), ("one/f", "v2"), ("two/f", "v2")],
    )
}

impl Worker {
    fn lose_staged_content(&self, volume: &str) {
        let generation = format!("deployment-{}-a", self.deployments.get());
        let seeds = self
            .data_dir
            .path()
            .join("compose-files")
            .join(&self.project)
            .join(generation)
            .join("seeds");
        let staged = std::fs::read_dir(&seeds)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                name.starts_with(volume)
            })
            .unwrap_or_else(|| panic!("no staged '{volume}' in {}", seeds.display()));
        std::fs::remove_dir_all(staged).unwrap();
    }

    /// The storage the failed deployment made for it is gone again.
    fn has_storage(&self, volume: &str) -> bool {
        let binds = self
            .data_dir
            .path()
            .join("compose")
            .join(&self.project)
            .join("binds");
        std::fs::read_dir(binds).unwrap().any(|entry| {
            let name = entry.unwrap().file_name();
            name.to_str().unwrap().starts_with(volume)
        })
    }
}

/// Docker does not stop the stack: it runs, and the control plane is told so.
#[tokio::test]
async fn a_stack_the_worker_cannot_stop_runs_again() {
    let Some(faults) = FaultyDocker::start().await else {
        return;
    };
    let Some(worker) = Worker::with_docker("worker-half-stopped", faults.docker()).await else {
        return;
    };
    let (source, container) = earlier_stack_with_copied_data(&worker).await;
    // The second of two is the one that does not stop.
    let second = format!("{}-second", worker.project);
    docker(&[
        "run",
        "--detach",
        "--init",
        "--name",
        &second,
        "--label",
        &format!("{PROJECT_LABEL}={}", worker.project),
        "--label",
        "com.docker.compose.service=second",
        "--label",
        "com.docker.compose.depends_on=app:service_started:false",
        IMAGE,
        "sleep",
        "600",
    ]);
    let files = [("config/f", "c2\n"), ("data/seed", "s2\n")];

    faults.fail("/stop", 1);
    let error = worker
        .try_deploy(&compose(), &files, || ())
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains(INJECTED_MESSAGE), "{error}");
    assert!(error.contains("started again, with its data"), "{error}");
    assert!(error.contains("worker-a"), "{error}");
    assert_eq!(*worker.previous.borrow(), PreviousStack::StartedAgain);
    let state = docker(&["inspect", "--format", "{{.State.Running}}", &second]);
    assert_eq!(state, "true");
    docker(&["rm", "--force", &second]);
    assert_runs_as_before(&worker, &source, &container);

    faults.heal();
    worker.deploy(&compose(), &files).await;
    assert_eq!(worker.exec(READ), "c2\ns1\nrows");
}

/// The stack was stopped, and an error keeps the new one from its volumes.
#[tokio::test]
async fn a_volume_the_worker_cannot_fill_gives_the_stack_back() {
    let Some(worker) = Worker::new("worker-no-content").await else {
        return;
    };
    let (source, container) = earlier_stack_with_copied_data(&worker).await;
    let (compose, files) = compose_with_lost_volume();
    for lost in ["two", "one"] {
        let error = worker
            .try_deploy(&compose, &files, || worker.lose_staged_content(lost))
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("started again, with its data"), "{error}");
        assert_eq!(*worker.previous.borrow(), PreviousStack::StartedAgain);
        assert_runs_as_before(&worker, &source, &container);
        assert!(!worker.has_storage("one") && !worker.has_storage("two"));
    }

    worker.deploy(&compose, &files).await;
    assert_eq!(
        worker.exec("cat /config/f /data/database /one/f /two/f"),
        "c2\nrows\nv2v2"
    );
}

/// And then Docker does not start it either.
#[tokio::test]
async fn a_stack_the_worker_cannot_start_again_comes_with_the_command_that_does() {
    let Some(faults) = FaultyDocker::start().await else {
        return;
    };
    let Some(worker) = Worker::with_docker("worker-stays-down", faults.docker()).await else {
        return;
    };
    let (source, container) = earlier_stack_with_copied_data(&worker).await;
    let (compose, files) = compose_with_lost_volume();

    faults.fail("/start", 0);
    let error = worker
        .try_deploy(&compose, &files, || worker.lose_staged_content("one"))
        .await
        .unwrap_err()
        .to_string();
    faults.heal();

    assert!(error.contains("The application is STOPPED"), "{error}");
    assert!(error.contains(INJECTED_MESSAGE), "{error}");
    assert!(error.contains("worker-a"), "{error}");
    assert!(matches!(
        *worker.previous.borrow(),
        PreviousStack::Stopped { .. }
    ));
    assert_data_untouched(&source);
    assert!(!worker.has_storage("one") && !worker.has_storage("two"));
    // Exactly what it prints.
    let printed = commands(&error);
    assert_eq!(printed, [format!("docker start {}-app-1", worker.project)]);
    run(&printed[0]);
    assert_runs_as_before(&worker, &source, &container);
}
