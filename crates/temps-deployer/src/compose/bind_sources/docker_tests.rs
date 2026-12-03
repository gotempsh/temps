// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a container sees of repository files once the deployment checkout is
//! gone, against a real Docker daemon. Every test deploys a uniquely named
//! stack and removes only that stack.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::compose::test_support::secrets_test_request;
use crate::compose::{
    ComposeDeployRequest, ComposeExecutor, ComposeOutputSink, COMPOSE_PROJECT_LABEL,
};
use bollard::Docker;
use temps_entities::compose_security::{
    ComposeSecurityCheck as PolicyCheck, ComposeSecurityPolicy,
};

const IMAGE: &str = "alpine:3.22";

async fn docker_compose_available() -> bool {
    let Ok(docker) = Docker::connect_with_defaults() else {
        return false;
    };
    docker.ping().await.is_ok()
        && tokio::process::Command::new("docker")
            .args(["compose", "version"])
            .output()
            .await
            .is_ok_and(|output| output.status.success())
}

/// One Compose project on the local daemon, removed when the test ends.
struct Stack {
    project: String,
    data_dir: tempfile::TempDir,
    disabled_checks: Vec<PolicyCheck>,
}

impl Stack {
    async fn new(name: &str) -> Option<Self> {
        if !docker_compose_available().await {
            println!("Docker Compose is unavailable; skipping runtime test");
            return None;
        }
        Some(Self {
            project: format!("temps-it-{name}-{}", uuid::Uuid::new_v4().simple()),
            data_dir: tempfile::tempdir().unwrap(),
            disabled_checks: Vec::new(),
        })
    }

    fn executor(&self) -> ComposeExecutor {
        ComposeExecutor::new(
            Arc::new(Docker::connect_with_defaults().unwrap()),
            self.data_dir.path().to_path_buf(),
        )
        .with_security_policy(ComposeSecurityPolicy {
            disabled_checks: self.disabled_checks.iter().copied().collect(),
        })
    }

    /// Deploy a checkout holding `files` exactly as the deployment job does:
    /// prepare, stop the previous stack, start the candidate, and then remove
    /// the checkout, as the workflow does when it ends. Returns the warnings
    /// shown in the deployment log.
    async fn deploy_checkout(
        &self,
        compose: &str,
        compose_file: &str,
        files: &[(&str, &str)],
    ) -> Vec<String> {
        let checkout = tempfile::tempdir().unwrap();
        write_files(checkout.path(), files);
        let executor = self.executor();
        let (request, lines) = self.request(compose, compose_file, checkout.path());
        let generation = format!("deployment-1-{}", uuid::Uuid::new_v4().simple());
        let prepared = executor
            .prepare_and_pull_for_generation(&request, &generation)
            .await
            .expect("prepare");
        executor
            .teardown_at(
                &self.project,
                Some(checkout.path()),
                Some(compose_file),
                &HashMap::new(),
                false,
            )
            .await
            .expect("teardown");
        executor
            .deploy_prepared(prepared, &request)
            .await
            .map_err(|failure| failure.error)
            .expect("deploy");
        checkout.close().expect("remove the checkout");
        let lines = lines.lock().unwrap();
        lines
            .iter()
            .filter_map(|line| line.strip_prefix("WARN "))
            .filter(|line| line.contains("volume") || line.contains("checkout"))
            .map(str::to_string)
            .collect()
    }

    fn request(
        &self,
        compose: &str,
        compose_file: &str,
        checkout: &Path,
    ) -> (ComposeDeployRequest, Arc<Mutex<Vec<String>>>) {
        let mut request = secrets_test_request(&self.project, compose, HashMap::new());
        request.compose_path = Some(compose_file.to_string());
        request.repo_dir = Some(checkout.to_path_buf());
        request.labels = HashMap::from([("sh.temps.managed".to_string(), "true".to_string())]);
        let lines = Arc::new(Mutex::new(Vec::new()));
        request.output_sink = Some(ComposeOutputSink(Arc::new({
            let lines = lines.clone();
            move |batch| {
                lines.lock().unwrap().extend(batch);
                Box::pin(async {})
            }
        })));
        (request, lines)
    }

    async fn deploy(&self, compose: &str, files: &[(&str, &str)]) -> Vec<String> {
        self.deploy_checkout(compose, "docker-compose.yml", files)
            .await
    }

    /// Per-deployment copies on disk.
    fn generations(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.executor().compose_files_dir(&self.project))
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default()
    }

    /// Start a stack the way versions before this module did: containers mount
    /// the checkout itself.
    fn start_from_checkout(&self, checkout: &Path) {
        let output = std::process::Command::new("docker")
            .args(["compose", "-p", &self.project, "up", "-d"])
            .current_dir(checkout)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn containers(&self, service: &str) -> Vec<String> {
        let output = std::process::Command::new("docker")
            .args(["ps", "--all", "--quiet", "--filter"])
            .arg(format!("label={COMPOSE_PROJECT_LABEL}={}", self.project))
            .arg("--filter")
            .arg(format!("label=com.docker.compose.service={service}"))
            .output()
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    /// Run a shell command in every replica of `service`; all must agree.
    fn exec(&self, service: &str, script: &str) -> String {
        let containers = self.containers(service);
        assert!(!containers.is_empty(), "no container for {service}");
        let mut results: Vec<String> = containers
            .iter()
            .map(|container| {
                let output = std::process::Command::new("docker")
                    .args(["exec", container, "sh", "-c", script])
                    .output()
                    .unwrap();
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
                .trim()
                .to_string()
            })
            .collect();
        results.dedup();
        assert_eq!(results.len(), 1, "replicas disagree: {results:?}");
        results.remove(0)
    }

    fn restart(&self, service: &str) -> Result<(), String> {
        for container in self.containers(service) {
            let output = std::process::Command::new("docker")
                .args(["restart", "--time", "0", &container])
                .output()
                .unwrap();
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
        }
        Ok(())
    }
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        let filter = format!("label={COMPOSE_PROJECT_LABEL}={}", self.project);
        for (list, remove) in [
            (
                vec!["ps", "--all", "--quiet"],
                vec!["rm", "--force", "--volumes"],
            ),
            (vec!["network", "ls", "--quiet"], vec!["network", "rm"]),
            (
                vec!["volume", "ls", "--quiet"],
                vec!["volume", "rm", "--force"],
            ),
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

/// A service that runs as this test's user, so the files it writes can be
/// removed with the test's directory.
fn definition(body: &str) -> String {
    format!(
        "    image: {IMAGE}\n    user: \"{}:{}\"\n    command: [\"sleep\", \"600\"]\n    init: true\n    stop_grace_period: 1s\n{body}",
        nix::unistd::getuid(),
        nix::unistd::getgid()
    )
}

fn service(body: &str) -> String {
    format!("services:\n  app:\n{}", definition(body))
}

/// Every way a running container can mount repository files, in one stack.
const EVERY_FORM: &str = r#"    environment:
      INLINE: "yes"
    env_file: app.env
    volumes:
      - ./short-dir:/short-dir
      - ./short-file.conf:/short-file.conf
      - ./short-ro-dir:/short-ro-dir:ro
      - ./short-ro-file.conf:/short-ro-file.conf:ro
      - type: bind
        source: ./long-dir
        target: /long-dir
      - type: bind
        source: ./long-ro-file.conf
        target: /long-ro-file.conf
        read_only: true
      - ./untracked:/untracked
      - named:/named
    configs:
      - source: file
        target: /config-file
      - source: inline
        target: /config-inline
    secrets:
      - file
volumes:
  named: {}
configs:
  file:
    file: ./config.txt
  inline:
    content: inline
secrets:
  file:
    file: ./secret.txt
"#;

const EVERY_FILE: &[&str] = &[
    "short-dir/f",
    "short-file.conf",
    "short-ro-dir/f",
    "short-ro-file.conf",
    "long-dir/f",
    "long-ro-file.conf",
    "config.txt",
    "secret.txt",
];

const READ_EVERY_FORM: &str = "for f in /short-dir/f /short-file.conf /short-ro-dir/f \
     /short-ro-file.conf /long-dir/f /long-ro-file.conf /config-file /run/secrets/file \
     /config-inline; do echo \"$f=$(cat $f 2>&1)\"; done; echo env=$FROM_ENV_FILE";

fn every_file(version: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut files: Vec<_> = EVERY_FILE.iter().map(|file| (*file, version)).collect();
    files.push((
        "app.env",
        if version == "v1" {
            "FROM_ENV_FILE=v1\n"
        } else {
            "FROM_ENV_FILE=v2\n"
        },
    ));
    files
}

fn every_form_reads(version: &str) -> String {
    let mut lines: Vec<String> = [
        "/short-dir/f",
        "/short-file.conf",
        "/short-ro-dir/f",
        "/short-ro-file.conf",
        "/long-dir/f",
        "/long-ro-file.conf",
        "/config-file",
        "/run/secrets/file",
    ]
    .iter()
    .map(|path| format!("{path}={version}"))
    .collect();
    lines.push("/config-inline=inline".to_string());
    lines.push(format!("env={version}"));
    lines.join("\n")
}

/// Deploy, restart, redeploy and roll back, with the checkout removed after
/// each deployment.
#[tokio::test]
async fn every_mount_form_outlives_the_checkout() {
    let Some(stack) = Stack::new("forms").await else {
        return;
    };
    let compose = service(EVERY_FORM);

    stack.deploy(&compose, &every_file("v1")).await;
    assert_eq!(stack.exec("app", READ_EVERY_FORM), every_form_reads("v1"));
    let writes = stack.exec(
        "app",
        "for d in /short-dir /long-dir /untracked; do echo kept > $d/app-data; done; \
         for d in /short-ro-dir; do touch $d/x 2>/dev/null && echo writable $d; done",
    );
    assert_eq!(writes, "");
    let app_data = "cat /short-dir/app-data /long-dir/app-data /untracked/app-data 2>&1";

    stack.restart("app").unwrap();
    assert_eq!(stack.exec("app", READ_EVERY_FORM), every_form_reads("v1"));
    assert_eq!(stack.exec("app", app_data), "kept\nkept\nkept");

    for version in ["v2", "v1"] {
        let warnings = stack.deploy(&compose, &every_file(version)).await;
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(
            stack.exec("app", READ_EVERY_FORM),
            every_form_reads(version)
        );
        stack.restart("app").unwrap();
        assert_eq!(
            stack.exec("app", READ_EVERY_FORM),
            every_form_reads(version)
        );
        assert_eq!(stack.exec("app", app_data), "kept\nkept\nkept");
        // Only the running deployment's copy is left.
        assert_eq!(stack.generations().len(), 1);
    }
}

/// Files that reach the model through `extends` and `include`, from a Compose
/// file that is not in the repository root.
#[tokio::test]
async fn merged_and_nested_compose_files_outlive_the_checkout() {
    let Some(mut stack) = Stack::new("merged").await else {
        return;
    };
    stack.disabled_checks = vec![PolicyCheck::Extends, PolicyCheck::Include];
    let compose = "include:\n  - sub/included.yml\nservices:\n  app:\n    extends:\n      file: base.yml\n      service: base\n    volumes:\n      - ./data:/data\n";
    let base = format!(
        "services:\n  base:\n{}",
        definition("    volumes:\n      - ./config:/config:ro\n")
    );
    let included = format!(
        "services:\n  other:\n{}",
        definition("    volumes:\n      - ./config:/config:ro\n")
    );
    stack
        .deploy_checkout(
            compose,
            "deploy/docker-compose.yml",
            &[
                ("deploy/docker-compose.yml", compose),
                ("deploy/base.yml", &base),
                ("deploy/config/f", "from extends"),
                ("deploy/data/f", "data"),
                ("deploy/sub/included.yml", &included),
                ("deploy/sub/config/f", "from include"),
            ],
        )
        .await;

    for _ in 0..2 {
        assert_eq!(
            stack.exec("app", "cat /config/f; echo; cat /data/f"),
            "from extends\ndata"
        );
        assert_eq!(stack.exec("other", "cat /config/f"), "from include");
        stack.restart("app").unwrap();
        stack.restart("other").unwrap();
    }
}

#[tokio::test]
async fn every_replica_sees_the_same_storage() {
    let Some(mut stack) = Stack::new("replicas").await else {
        return;
    };
    stack.disabled_checks = vec![PolicyCheck::Replicas];
    let compose = service(
        "    deploy:\n      replicas: 2\n    volumes:\n      - ./data:/data\n      - ./config:/config:ro\n",
    );
    stack
        .deploy(&compose, &[("data/f", "v1"), ("config/f", "v1")])
        .await;
    assert_eq!(stack.containers("app").len(), 2);
    for _ in 0..2 {
        // `exec` fails when the replicas disagree.
        assert_eq!(stack.exec("app", "cat /data/f /config/f"), "v1v1");
        stack.restart("app").unwrap();
    }
    stack.exec("app", "echo written > /data/shared");
    assert_eq!(stack.exec("app", "cat /data/shared"), "written");
}

/// A stopped stack can be started again, so its copy stays until its
/// containers are gone. Data outlives them.
#[tokio::test]
async fn copies_live_as_long_as_the_containers_that_mount_them() {
    let Some(stack) = Stack::new("lifetime").await else {
        return;
    };
    let executor = stack.executor();
    let compose = service("    volumes:\n      - ./data:/data\n      - ./config:/config:ro\n");
    stack
        .deploy(&compose, &[("data/f", "v1"), ("config/f", "v1")])
        .await;
    stack.exec("app", "echo kept > /data/app-data");
    for container in stack.containers("app") {
        let output = std::process::Command::new("docker")
            .args(["stop", "--time", "0", &container])
            .output()
            .unwrap();
        assert!(output.status.success());
    }

    // A candidate that is prepared and then given up changes nothing.
    let checkout = tempfile::tempdir().unwrap();
    write_files(checkout.path(), &[("data/f", "v2"), ("config/f", "v2")]);
    let (request, _) = stack.request(&compose, "docker-compose.yml", checkout.path());
    executor
        .prepare_and_pull_for_generation(&request, "deployment-2-x")
        .await
        .unwrap();
    assert_eq!(stack.generations().len(), 2);
    executor
        .cleanup_secret_generation(&stack.project, "deployment-2-x")
        .await
        .unwrap();
    let kept = stack.generations();
    assert_eq!(kept.len(), 1);

    // Nothing takes the copy from a stopped container.
    executor
        .prune_file_generations(&stack.project, None)
        .await
        .unwrap();
    let generation = kept[0].file_name().unwrap().to_str().unwrap();
    executor
        .cleanup_secret_generation(&stack.project, generation)
        .await
        .unwrap();
    assert_eq!(stack.generations(), kept);
    stack.restart("app").unwrap();
    assert_eq!(stack.exec("app", "cat /config/f /data/f"), "v1v1");

    executor
        .teardown_at(&stack.project, None, None, &HashMap::new(), true)
        .await
        .unwrap();
    assert!(stack.containers("app").is_empty());
    assert!(stack.generations().is_empty());
    let binds = executor.binds_dir(&stack.project);
    let data = std::fs::read_dir(binds).unwrap().next().unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(data.path().join("app-data")).unwrap(),
        "kept\n"
    );
}

/// The first deployment after an upgrade, with the previous checkout on disk
/// (a worker keeps it).
#[tokio::test]
async fn data_in_a_previous_checkout_is_carried_over() {
    let Some(stack) = Stack::new("upgrade").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = |uploads: &str, left: &str| {
        service(&format!(
            "    volumes:\n      - ./data:/data\n      - ./app.db:/app.db\n      - ./uploads:/uploads{uploads}\n      - ./left:{left}\n      - ./config:/config:ro\n"
        ))
    };
    let before = compose("", "/left");
    write_files(
        &old,
        &[
            ("docker-compose.yml", &before),
            ("data/seed", "v1"),
            ("app.db", "v1"),
            ("uploads/.gitkeep", ""),
            ("left/.gitkeep", ""),
            ("config/f", "v1"),
        ],
    );
    // As a checkout: written before the container is created.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    stack.start_from_checkout(&old);
    stack.exec(
        "app",
        "echo rows > /data/database; echo app > /app.db; echo file > /uploads/f; echo left > /left/f",
    );

    // The same commit makes one volume read-only, and moves another that is no
    // longer in the repository.
    let warnings = stack
        .deploy(
            &compose(":ro", "/moved"),
            &[
                ("data/seed", "v2"),
                ("app.db", "v2"),
                ("uploads/.gitkeep", ""),
                ("config/f", "v2"),
            ],
        )
        .await;

    for _ in 0..2 {
        assert_eq!(
            stack.exec(
                "app",
                "cat /data/database /app.db /data/seed; echo; cat /uploads/f /moved/f /config/f"
            ),
            "rows\napp\nv2\nfile\nleft\nv2"
        );
        stack.restart("app").unwrap();
    }
    for volume in ["'./data'", "'./uploads'", "'./left'"] {
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains(volume) && warning.contains("original")),
            "{warnings:?}"
        );
    }
    // The original is untouched.
    let read = |path: &str| std::fs::read_to_string(old.join(path)).unwrap();
    assert_eq!(read("data/database"), "rows\n");
    assert_eq!(read("app.db"), "app\n");
    assert_eq!(read("left/f"), "left\n");
}

/// The first deployment after an upgrade, when the previous checkout is gone.
#[tokio::test]
async fn a_lost_checkout_is_reported_with_the_volume_it_took() {
    let Some(stack) = Stack::new("lost").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("temps-deployments/deployment-1/repository");
    let compose = service("    volumes:\n      - ./data:/data\n");
    let managed = format!("{compose}    labels:\n      sh.temps.managed: \"true\"\n");
    write_files(
        &old,
        &[("docker-compose.yml", &managed), ("data/seed", "v1")],
    );
    stack.start_from_checkout(&old);
    let of_this_stack = |affected: Vec<(String, String, String)>| -> Vec<_> {
        affected
            .into_iter()
            .filter(|(project, _, _)| *project == stack.project)
            .collect()
    };
    let affected = || async {
        let affected = stack.executor().services_mounting_removed_checkouts().await;
        of_this_stack(affected.unwrap())
    };
    assert!(affected().await.is_empty());
    std::fs::remove_dir_all(&old).unwrap();
    assert_eq!(
        affected().await,
        vec![(
            stack.project.clone(),
            "app".to_string(),
            "/data".to_string()
        )]
    );

    let warnings = stack.deploy(&compose, &[("data/seed", "v2")]).await;

    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("'/data'") && warning.contains("lost")),
        "{warnings:?}"
    );
    assert_eq!(stack.exec("app", "cat /data/seed"), "v2");
    assert!(affected().await.is_empty());
}

/// Docker keeps using the directory a named volume was created with, whatever
/// the Compose file says later.
#[tokio::test]
async fn a_named_volume_in_a_previous_checkout_is_refused_before_the_stack_stops() {
    let Some(mut stack) = Stack::new("device").await else {
        return;
    };
    stack.disabled_checks = vec![
        PolicyCheck::VolumeDrivers,
        PolicyCheck::VolumeOptions,
        PolicyCheck::VolumeHostPaths,
        PolicyCheck::BindMounts,
    ];
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = |device: &str| {
        service(&format!(
            "    volumes:\n      - data:/data\nvolumes:\n  data:\n    driver: local\n    driver_opts:\n      type: none\n      o: bind\n      device: {device}\n"
        ))
    };
    let before = compose(old.join("data").to_str().unwrap());
    write_files(
        &old,
        &[("docker-compose.yml", &before), ("data/seed", "v1")],
    );
    stack.start_from_checkout(&old);
    stack.exec("app", "echo rows > /data/database");
    let running = stack.containers("app");

    let checkout = tempfile::tempdir().unwrap();
    write_files(checkout.path(), &[("data/seed", "v2")]);
    let after = compose("./data");
    let (request, _) = stack.request(&after, "docker-compose.yml", checkout.path());
    let error = stack
        .executor()
        .prepare_and_pull_for_generation(&request, "deployment-2-abc")
        .await
        .err()
        .expect("refused")
        .to_string();

    let volume = format!("{}_data", stack.project);
    assert!(
        error.contains(&format!("docker volume rm {volume}")),
        "{error}"
    );
    assert!(stack.generations().is_empty());
    assert_eq!(stack.containers("app"), running);
    assert_eq!(stack.exec("app", "cat /data/database"), "rows");

    // What the message says to do.
    stack
        .executor()
        .teardown_at(
            &stack.project,
            Some(&old),
            Some("docker-compose.yml"),
            &HashMap::new(),
            false,
        )
        .await
        .unwrap();
    let removed = std::process::Command::new("docker")
        .args(["volume", "rm", &volume])
        .output()
        .unwrap();
    assert!(removed.status.success(), "{removed:?}");
    assert_eq!(
        std::fs::read_to_string(old.join("data/database")).unwrap(),
        "rows\n"
    );
    let storage = stack
        .data_dir
        .path()
        .join("compose")
        .join(&stack.project)
        .join("binds")
        .join(ComposeExecutor::stable_bind_name("data"));
    assert!(error.contains(&storage.display().to_string()), "{error}");
    write_files(&storage, &[("database", "rows"), ("seed", "v1")]);
    stack.deploy(&after, &[("data/seed", "v2")]).await;
    assert_eq!(stack.exec("app", "cat /data/database"), "rows");
}
