// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A worker's volumes over several deployments, end to end: the control
//! plane's own client calls these handlers over HTTP, and they run the stack on
//! a real Docker daemon. Every test deploys a uniquely named stack and removes
//! only that stack.

use super::*;
use temps_core::sealed_request::NodeSealing;
use temps_deployer::remote::RemoteNodeDeployer;

const IMAGE: &str = "alpine:3.22";
const PROJECT_LABEL: &str = "com.docker.compose.project";

/// A worker node and the control plane's connection to it.
struct Worker {
    project: String,
    data_dir: tempfile::TempDir,
    client: RemoteNodeDeployer,
    server: tokio::task::JoinHandle<()>,
    deployments: std::cell::Cell<u32>,
}

impl Worker {
    async fn new(name: &str) -> Option<Self> {
        let docker = bollard::Docker::connect_with_defaults().ok()?;
        let compose = tokio::process::Command::new("docker")
            .args(["compose", "version"])
            .output()
            .await;
        if docker.ping().await.is_err() || !compose.is_ok_and(|output| output.status.success()) {
            println!("Docker Compose is unavailable; skipping runtime test");
            return None;
        }
        let data_dir = tempfile::tempdir().unwrap();
        let (private, public) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let state = ComposeHostState::new(
            Some(docker),
            data_dir.path().to_path_buf(),
            Arc::new(std::sync::RwLock::new("127.0.0.1".to_string())),
        );
        let app = axum::Router::new()
            .route(COMPOSE_PREPARE_PATH, axum::routing::post(prepare))
            .route("/agent/compose/deploy", axum::routing::post(deploy))
            .route("/agent/compose/teardown", axum::routing::post(teardown))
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
        })
    }

    /// The steps of the deployment job: prepare on the worker, stop what runs,
    /// start the candidate, and drop the control plane's checkout.
    async fn deploy(&self, compose: &str, files: &[(&str, &str)]) -> Vec<String> {
        self.deployments.set(self.deployments.get() + 1);
        let generation = format!("deployment-{}-a", self.deployments.get());
        let checkout = tempfile::tempdir().unwrap();
        write_files(checkout.path(), files);
        write_files(checkout.path(), &[("docker-compose.yml", compose)]);
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let request = ComposeDeployRequest {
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
            .await
            .expect("prepare");
        checkout.close().expect("remove the checkout");
        self.client
            .compose_teardown(&ComposeStackRequest {
                project_name: self.project.clone(),
                generation: Some(generation.clone()),
                compose_path: Some("docker-compose.yml".to_string()),
                remove_secrets: false,
            })
            .await
            .expect("teardown");
        self.client
            .compose_deploy(&self.project, &generation, output)
            .await
            .map_err(|failure| failure.error)
            .expect("deploy");
        let lines = lines.lock().unwrap();
        lines
            .iter()
            .filter(|line| line.starts_with("WARN "))
            .cloned()
            .collect()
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

/// Runs as this test's user, so what it writes can be removed with the test's
/// directory.
fn compose() -> String {
    use std::os::unix::fs::MetadataExt;
    let mine = tempfile::tempfile().unwrap().metadata().unwrap();
    format!(
        "services:\n  app:\n    image: {IMAGE}\n    user: \"{}:{}\"\n    command: [\"sleep\", \"600\"]\n    init: true\n    stop_grace_period: 1s\n    volumes:\n      - ./config:/config:ro\n      - ./data:/data\n",
        mine.uid(),
        mine.gid()
    )
}

const READ: &str = "cat /config/f /data/seed /data/database";

#[tokio::test]
async fn volumes_on_a_worker_outlive_each_checkout() {
    let Some(worker) = Worker::new("worker").await else {
        return;
    };
    worker
        .deploy(&compose(), &[("config/f", "c1\n"), ("data/seed", "s1\n")])
        .await;
    worker.exec("echo rows > /data/database");
    assert_eq!(worker.exec(READ), "c1\ns1\nrows");

    worker
        .deploy(&compose(), &[("config/f", "c2\n"), ("data/seed", "s2\n")])
        .await;
    for _ in 0..2 {
        assert_eq!(worker.exec(READ), "c2\ns2\nrows");
        docker(&["restart", "--time", "0", &worker.container()]);
    }
    // The first checkout is gone from the worker too.
    assert!(!worker.generation_dir("deployment-1-a").exists());
    assert!(worker.generation_dir("deployment-2-a").exists());

    // A rollback.
    worker
        .deploy(&compose(), &[("config/f", "c1\n"), ("data/seed", "s1\n")])
        .await;
    assert_eq!(worker.exec(READ), "c1\ns1\nrows");
}

/// Earlier agents let containers mount the checkout they kept.
#[tokio::test]
async fn data_in_a_checkout_an_earlier_agent_kept_is_carried_over() {
    let Some(worker) = Worker::new("worker-upgrade").await else {
        return;
    };
    let old = worker.generation_dir("deployment-0-old");
    let source = old.join("source");
    write_files(
        &source,
        &[
            ("docker-compose.yml", &compose()),
            ("config/f", "c1\n"),
            ("data/seed", "s1\n"),
        ],
    );
    write_files(old.parent().unwrap(), &[("current", "deployment-0-old")]);
    // As a checkout: written before the container is created.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let started = std::process::Command::new("docker")
        .args(["compose", "-p", &worker.project, "up", "-d"])
        .current_dir(&source)
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    worker.exec("echo rows > /data/database");

    let warnings = worker
        .deploy(&compose(), &[("config/f", "c2\n"), ("data/seed", "s2\n")])
        .await;

    assert_eq!(worker.exec(READ), "c2\ns2\nrows");
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("'./data'") && warning.contains("original")),
        "{warnings:?}"
    );
    worker
        .deploy(&compose(), &[("config/f", "c3\n"), ("data/seed", "s3\n")])
        .await;
    assert_eq!(worker.exec(READ), "c3\ns3\nrows");
    // Temps never removes the original.
    assert_eq!(
        std::fs::read_to_string(source.join("data/database")).unwrap(),
        "rows\n"
    );
}
