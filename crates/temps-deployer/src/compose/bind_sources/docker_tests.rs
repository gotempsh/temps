// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a container sees of repository files once the deployment checkout is
//! gone, against a real Docker daemon. Every test deploys a uniquely named
//! stack and removes only that stack.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::crash;
use super::storage::Step;
use crate::compose::test_support::secrets_test_request;
use crate::compose::{
    ComposeDeployRequest, ComposeError, ComposeExecutor, ComposeOutputSink, PreparedComposeDeploy,
    COMPOSE_PROJECT_LABEL,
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
        let candidate = self
            .prepare_checkout(compose, compose_file, checkout)
            .await
            .expect("prepare");
        self.stop_for(&candidate).await.expect("stop");
        self.start(candidate).await.expect("start")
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

    fn exec_as_root(&self, service: &str, script: &str) {
        for container in self.containers(service) {
            let output = std::process::Command::new("docker")
                .args(["exec", "--user", "0", &container, "sh", "-c", script])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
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

/// A deployment that is prepared but was not started.
struct Candidate {
    checkout: tempfile::TempDir,
    generation: String,
    compose_file: String,
    request: ComposeDeployRequest,
    lines: Arc<Mutex<Vec<String>>>,
    prepared: PreparedComposeDeploy,
}

impl Stack {
    async fn prepare(
        &self,
        compose: &str,
        files: &[(&str, &str)],
    ) -> Result<Candidate, ComposeError> {
        let checkout = tempfile::tempdir().unwrap();
        write_files(checkout.path(), files);
        self.prepare_checkout(compose, "docker-compose.yml", checkout)
            .await
    }

    async fn prepare_checkout(
        &self,
        compose: &str,
        compose_file: &str,
        checkout: tempfile::TempDir,
    ) -> Result<Candidate, ComposeError> {
        let (request, lines) = self.request(compose, compose_file, checkout.path());
        let generation = format!("deployment-1-{}", uuid::Uuid::new_v4().simple());
        let prepared = self
            .executor()
            .prepare_and_pull_for_generation(&request, &generation)
            .await?;
        Ok(Candidate {
            checkout,
            generation,
            compose_file: compose_file.to_string(),
            request,
            lines,
            prepared,
        })
    }

    async fn stop_for(&self, candidate: &Candidate) -> Result<(), ComposeError> {
        self.executor()
            .teardown_for_generation(
                &self.project,
                Some(candidate.checkout.path()),
                Some(&candidate.compose_file),
                false,
                &candidate.generation,
            )
            .await
    }

    /// Start a candidate whose way was made, and remove its checkout. Returns
    /// the warnings shown in the deployment log.
    async fn start(&self, candidate: Candidate) -> Result<Vec<String>, ComposeError> {
        let started = self
            .executor()
            .deploy_prepared(candidate.prepared, &candidate.request)
            .await
            .map_err(|failure| failure.error);
        candidate.checkout.close().expect("remove the checkout");
        started?;
        let lines = candidate.lines.lock().unwrap();
        Ok(lines
            .iter()
            .filter_map(|line| line.strip_prefix("WARN "))
            .filter(|line| line.contains("volume") || line.contains("checkout"))
            .map(str::to_string)
            .collect())
    }

    /// The whole deployment, as the deployment job does it.
    async fn try_deploy(
        &self,
        compose: &str,
        files: &[(&str, &str)],
    ) -> Result<Vec<String>, ComposeError> {
        let candidate = self.prepare(compose, files).await?;
        self.stop_for(&candidate).await?;
        self.start(candidate).await
    }

    fn storage(&self, source: &str) -> PathBuf {
        self.executor()
            .binds_dir(&self.project)
            .join(ComposeExecutor::stable_bind_name(source))
    }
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

fn refusal(result: Result<impl Sized, ComposeError>) -> String {
    match result {
        Ok(_) => panic!("not refused"),
        Err(error @ ComposeError::VolumesInCheckout { .. }) => error.to_string(),
        Err(error) => panic!("{error}"),
    }
}

fn running(container: &str) -> bool {
    let output = std::process::Command::new("docker")
        .args(["inspect", "--format", "{{.State.Running}}", container])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim() == "true"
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
/// each deployment. The application writes to what has no repository content,
/// so what has follows the repository.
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
        "for d in /untracked; do echo kept > $d/app-data; done; \
         for d in /short-ro-dir; do touch $d/x 2>/dev/null && echo writable $d; done",
    );
    assert_eq!(writes, "");
    stack.exec_as_root("app", "echo kept > /named/app-data");
    let app_data = "cat /untracked/app-data /named/app-data 2>&1";

    stack.restart("app").unwrap();
    assert_eq!(stack.exec("app", READ_EVERY_FORM), every_form_reads("v1"));
    assert_eq!(stack.exec("app", app_data), "kept\nkept");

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
        assert_eq!(stack.exec("app", app_data), "kept\nkept");
        // Only the running deployment's copy is left.
        assert_eq!(stack.generations().len(), 1);
    }
}

/// The rule, seen from containers: a volume the application wrote to stays
/// whole, next to one that follows the repository, through a restart, a new
/// version and a rollback.
#[tokio::test]
async fn a_volume_the_application_wrote_to_stays_whole() {
    let Some(stack) = Stack::new("whole").await else {
        return;
    };
    let compose = service(
        "    volumes:\n      - ./mixed:/mixed\n      - ./settings:/settings\n      - ./one.conf:/one.conf\n",
    );
    let files = |version: &'static str| {
        [
            ("mixed/app.conf", version),
            ("mixed/schema.sql", version),
            ("settings/app.conf", version),
            ("one.conf", version),
        ]
    };
    let read = "cat /mixed/app.conf /mixed/schema.sql /settings/app.conf /one.conf";
    stack.deploy(&compose, &files("v1")).await;
    assert_eq!(stack.exec("app", read), "v1v1v1v1");
    stack.exec("app", "echo rows > /mixed/database");

    stack.restart("app").unwrap();
    assert_eq!(stack.exec("app", read), "v1v1v1v1");
    assert_eq!(stack.exec("app", "cat /mixed/database"), "rows");

    for (version, expected) in [("v2", "v1v1v2v2"), ("v3", "v1v1v3v3")] {
        let warnings = stack.deploy(&compose, &files(version)).await;
        assert_eq!(stack.exec("app", read), expected);
        assert_eq!(stack.exec("app", "cat /mixed/database"), "rows");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("'./mixed'"), "{warnings:?}");
        stack.restart("app").unwrap();
        assert_eq!(stack.exec("app", read), expected);
    }

    // Rolled back to what it was made from: nothing is withheld.
    let warnings = stack.deploy(&compose, &files("v1")).await;
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(stack.exec("app", read), "v1v1v1v1");
    assert_eq!(stack.exec("app", "cat /mixed/database"), "rows");

    // The application changes a file within the second it was written in, to
    // the same length, and puts its time back.
    stack.exec(
        "app",
        "touch -r /settings/app.conf /tmp/t && printf vX > /settings/app.conf && touch -r /tmp/t /settings/app.conf",
    );
    let warnings = stack.deploy(&compose, &files("v2")).await;
    assert_eq!(stack.exec("app", read), "v1v1vXv2");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
}

/// A database and the journal its last changes are in belong together: the
/// main file alone looks as if nothing was written.
#[tokio::test]
async fn a_database_and_its_journal_stay_together() {
    let Some(stack) = Stack::new("sqlite").await else {
        return;
    };
    let compose = service("    volumes:\n      - ./data:/data\n      - ./work:/work\n")
        .replace(IMAGE, "python:3.13-alpine");
    let sql = |database: &str, sql: &str| {
        format!(
            "import sqlite3; db = sqlite3.connect('{database}', isolation_level=None); print([row for row in db.execute('{sql}')])"
        )
    };
    let python = |script: &str| stack.exec("app", &format!("python3 -c \"{script}\""));
    let count = "SELECT COUNT(*) FROM t";

    // The repository comes with a database in write-ahead mode.
    stack.deploy(&compose, &[]).await;
    python(&sql("/work/app.db", "CREATE TABLE t (v TEXT)"));
    python(&sql("/work/app.db", "PRAGMA journal_mode=WAL"));
    python(&sql("/work/app.db", "INSERT INTO t VALUES (1)"));
    let initial = std::fs::read(stack.storage("work").join("app.db")).unwrap();
    let deploy = |version: &'static str| {
        let checkout = tempfile::tempdir().unwrap();
        write_files(checkout.path(), &[("tracked/version", version)]);
        std::fs::write(checkout.path().join("tracked/app.db"), &initial).unwrap();
        let compose = compose.replace("./data:", "./tracked:");
        let stack = &stack;
        async move {
            let candidate = stack
                .prepare_checkout(&compose, "docker-compose.yml", checkout)
                .await
                .unwrap();
            stack.stop_for(&candidate).await.unwrap();
            stack.start(candidate).await.unwrap()
        }
    };
    deploy("v1").await;
    assert_eq!(python(&sql("/data/app.db", count)), "[(1,)]");

    // The application is killed with its database open, so the last row only is
    // in the journal and the main file is byte for byte as it was deployed.
    python(
        "import sqlite3, os; db = sqlite3.connect('/data/app.db', isolation_level=None); \
         db.execute('PRAGMA wal_autocheckpoint=0'); db.execute('INSERT INTO t VALUES (2)'); \
         os._exit(0)",
    );
    let data = stack.storage("tracked");
    let journal = std::fs::read(data.join("app.db-wal")).unwrap();
    assert!(!journal.is_empty());
    assert_eq!(std::fs::read(data.join("app.db")).unwrap(), initial);

    for (version, withheld) in [("v2", 1), ("v3", 1), ("v1", 0)] {
        let warnings = deploy(version).await;
        assert_eq!(warnings.len(), withheld, "{warnings:?}");
        assert_eq!(stack.exec("app", "cat /data/version"), "v1");
        assert_eq!(std::fs::read(data.join("app.db")).unwrap(), initial);
        assert_eq!(std::fs::read(data.join("app.db-wal")).unwrap(), journal);
    }
    assert_eq!(python(&sql("/data/app.db", count)), "[(2,)]");
}

/// Temps dies at any step of replacing a volume, and the next deployment has
/// everything: the new content, and what the application wrote elsewhere.
#[tokio::test]
async fn a_deployment_killed_while_it_replaces_a_volume_loses_nothing() {
    let Some(stack) = Stack::new("killed").await else {
        return;
    };
    let compose = service("    volumes:\n      - ./data:/data\n      - ./settings:/settings\n");
    let files = |version: &'static str| [("data/f", version), ("settings/f", version)];
    let binds = stack.executor().binds_dir(&stack.project);
    stack.deploy(&compose, &files("v1")).await;
    stack.exec("app", "echo rows > /data/database");
    for step in [
        Step::Staged,
        Step::Recorded,
        Step::MovedAside,
        Step::MovedIn,
        Step::RecordedNew,
        Step::Discarding,
    ] {
        // It has stopped the old stack by then.
        crash::at(&binds, step);
        let error = stack.try_deploy(&compose, &files("v2")).await.unwrap_err();
        assert!(error.to_string().contains("injected crash"), "{error}");
        // Except that what was moved aside goes first of all.
        assert_eq!(stack.containers("app").is_empty(), step != Step::Discarding);
        assert_eq!(
            std::fs::read_to_string(stack.storage("data").join("database")).unwrap(),
            "rows\n"
        );

        for version in ["v3", "v1"] {
            let warnings = stack.deploy(&compose, &files(version)).await;
            assert_eq!(
                stack.exec("app", "cat /settings/f /data/f; cat /data/database"),
                format!("{version}v1rows"),
                "{step:?}"
            );
            assert_eq!(warnings.len(), usize::from(version == "v3"), "{warnings:?}");
        }
        // What `settings` was before, until the next deployment.
        let aside: Vec<_> = std::fs::read_dir(binds.join(".temps-swap"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(aside.len(), 1, "{step:?}: {aside:?}");
        assert!(aside[0].ends_with(".old"), "{step:?}: {aside:?}");
    }
}

/// A volume that becomes read-only, or leaves the repository, stays mounted.
#[tokio::test]
async fn storage_stays_mounted_when_the_compose_file_changes_its_mind() {
    let Some(stack) = Stack::new("readonly").await else {
        return;
    };
    let compose = |options: &str| {
        service(&format!(
            "    volumes:\n      - ./data:/data{options}\n      - ./settings:/settings{options}\n"
        ))
    };
    let files = |version: &'static str| [("data/f", version), ("settings/f", version)];
    stack.deploy(&compose(""), &files("v1")).await;
    stack.exec("app", "echo rows > /data/database");
    let read = "cat /data/f /settings/f; cat /data/database";

    let warnings = stack.deploy(&compose(":ro"), &files("v2")).await;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(stack.exec("app", read), "v1v2rows");
    assert_eq!(
        stack.exec("app", "touch /data/x 2>/dev/null; ls /data"),
        "database\nf"
    );
    stack.restart("app").unwrap();
    assert_eq!(stack.exec("app", read), "v1v2rows");

    // Out of the repository, read-only and writable.
    for options in [":ro", ""] {
        stack.deploy(&compose(options), &[]).await;
        assert_eq!(stack.exec("app", read), "v1v2rows");
    }
}

/// A container of something else has the volume.
#[tokio::test]
async fn a_volume_a_running_container_uses_is_not_replaced() {
    let Some(stack) = Stack::new("inuse").await else {
        return;
    };
    let compose = service("    volumes:\n      - ./data:/data\n");
    stack.deploy(&compose, &[("data/f", "v1")]).await;
    let mount = format!("{}:/data", stack.storage("data").display());
    let label = format!("{COMPOSE_PROJECT_LABEL}={}", stack.project);
    // Of the same project, so it is removed with it, but not of the stack.
    let other = std::process::Command::new("docker")
        .args([
            "run", "--detach", "--init", "--volume", &mount, "--label", &label,
        ])
        .args([IMAGE, "sleep", "600"])
        .output()
        .unwrap();
    assert!(other.status.success(), "{other:?}");
    let other = String::from_utf8(other.stdout).unwrap().trim().to_string();

    let candidate = stack.prepare(&compose, &[("data/f", "v2")]).await.unwrap();
    // `down` removes containers of services only.
    let warnings = stack.start(candidate).await.unwrap();

    assert_eq!(stack.exec("app", "cat /data/f"), "v1");
    assert!(
        warnings
            .iter()
            .any(|line| line.contains("running container")),
        "{warnings:?}"
    );
    run(&format!("docker rm --force {other}"));
    stack.deploy(&compose, &[("data/f", "v2")]).await;
    assert_eq!(stack.exec("app", "cat /data/f"), "v2");

    // Docker does not report the directory of a named volume as its source.
    let volume = format!("{}-shared", stack.project);
    run(&format!(
        "docker volume create --label {label} --opt type=none --opt o=bind --opt device={} {volume}",
        stack.storage("data").display()
    ));
    let name = format!("{}-other", stack.project);
    run(&format!(
        "docker run --detach --init --name {name} --label {label} --volume {volume}:/data {IMAGE} sleep 600"
    ));
    let candidate = stack.prepare(&compose, &[("data/f", "v3")]).await.unwrap();
    for container in stack.containers("app") {
        run(&format!("docker rm --force {container}"));
    }
    let warnings = stack.start(candidate).await.unwrap();
    assert!(
        warnings
            .iter()
            .any(|line| line.contains("running container")),
        "{warnings:?}"
    );
    run(&format!("docker exec {name} test -f /data/f"));
    assert_eq!(stack.exec("app", "cat /data/f"), "v2");
}

/// The first deployment after an upgrade, with the previous checkout on disk (a
/// worker keeps it): refused while the stack runs, and deployed once the
/// printed commands were run.
#[tokio::test]
async fn data_in_a_previous_checkout_is_refused_and_then_deployed() {
    let Some(stack) = Stack::new("upgrade").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = |uploads: &str, left: &str| {
        service(&format!(
            "    volumes:\n      - ./data:/data\n      - ./app.db:/app.db\n      - ./uploads:/uploads{uploads}\n      - ./left:{left}\n      - ./config:/config:ro\n      - ./empty:/empty\n"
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
    std::fs::create_dir(old.join("empty")).unwrap();
    stack.start_from_checkout(&old);
    stack.exec(
        "app",
        "echo rows > /data/database; echo app > /app.db; echo file > /uploads/f; echo left > /left/f",
    );
    let containers = stack.containers("app");

    // The new commit makes one volume read-only, and moves another that is no
    // longer in the repository.
    let next = compose(":ro", "/moved");
    let files = [
        ("data/seed", "v2"),
        ("app.db", "v2"),
        ("uploads/.gitkeep", ""),
        ("config/f", "v2"),
        ("empty/f", "v2"),
    ];
    let mut error = String::new();
    for _ in 0..2 {
        error = refusal(stack.try_deploy(&next, &files).await);
        // It runs as before, and nothing was created for the new one.
        assert_eq!(stack.containers("app"), containers);
        assert!(running(&containers[0]));
        assert_eq!(stack.exec("app", "cat /data/database"), "rows");
        assert!(stack.generations().is_empty());
        assert!(!stack.storage("data").exists());
    }
    for volume in ["'./data'", "'./app.db'", "'./uploads'", "'./left'"] {
        assert!(error.contains(volume), "{error}");
    }
    for volume in ["'./config'", "'./empty'"] {
        assert!(!error.contains(volume), "{error}");
    }
    assert!(error.contains("docker stop"), "{error}");
    assert!(error.contains("above all of a database"), "{error}");

    // Exactly what it prints.
    for command in commands(&error) {
        run(&command);
    }
    assert!(!running(&containers[0]));
    let warnings = stack.try_deploy(&next, &files).await.unwrap();

    let read = "cat /data/database /app.db /data/seed; echo; cat /uploads/f /moved/f /config/f; echo; cat /empty/f";
    for _ in 0..2 {
        assert_eq!(stack.exec("app", read), "rows\napp\nv1\nfile\nleft\nv2\nv2");
        stack.restart("app").unwrap();
    }
    // What was copied is the application's, and every later deployment works.
    assert!(
        warnings.iter().any(|line| line.contains("'./data'")),
        "{warnings:?}"
    );
    stack.exec("app", "echo more >> /data/database");
    stack.try_deploy(&next, &files).await.unwrap();
    assert_eq!(stack.exec("app", "cat /data/database"), "rows\nmore");
    // The originals are untouched.
    let read = |path: &str| std::fs::read_to_string(old.join(path)).unwrap();
    assert_eq!(read("data/database"), "rows\n");
    assert_eq!(read("data/seed"), "v1");
    assert_eq!(read("app.db"), "app\n");
    assert_eq!(read("left/f"), "left\n");
}

/// The other way out: nothing in it is needed.
#[tokio::test]
async fn unneeded_data_in_a_previous_checkout_can_be_moved_away() {
    let Some(stack) = Stack::new("unneeded").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = service("    volumes:\n      - ./data:/data\n");
    write_files(
        &old,
        &[("docker-compose.yml", &compose), ("data/seed", "v1")],
    );
    stack.start_from_checkout(&old);
    let error = refusal(stack.try_deploy(&compose, &[("data/seed", "v2")]).await);
    let line = error.lines().find(|line| line.starts_with("  mv -- "));
    run(line.unwrap());

    stack
        .try_deploy(&compose, &[("data/seed", "v2")])
        .await
        .unwrap();

    assert_eq!(stack.exec("app", "cat /data/seed"), "v2");
    stack.deploy(&compose, &[("data/seed", "v3")]).await;
    assert_eq!(stack.exec("app", "cat /data/seed"), "v3");
    // Moved, not gone.
    let names: Vec<_> = std::fs::read_dir(&old)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("data.unused-"))
        .collect();
    assert_eq!(names.len(), 1);
    assert_eq!(
        std::fs::read_to_string(old.join(&names[0]).join("seed")).unwrap(),
        "v1"
    );
}

/// A stack without a repository takes the place of one that had one.
#[tokio::test]
async fn an_inline_stack_does_not_hide_data_in_a_previous_checkout() {
    let Some(stack) = Stack::new("inline").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = service("    volumes:\n      - ./data:/data\n");
    write_files(
        &old,
        &[("docker-compose.yml", &compose), ("data/seed", "v1")],
    );
    stack.start_from_checkout(&old);
    stack.exec("app", "echo rows > /data/database");
    let mut request = secrets_test_request(&stack.project, &compose, HashMap::new());
    request.labels = HashMap::from([("sh.temps.managed".to_string(), "true".to_string())]);
    let executor = stack.executor();
    let prepare = |generation: &'static str| {
        let (executor, request) = (&executor, &request);
        async move {
            executor
                .prepare_and_pull_for_generation(request, generation)
                .await
        }
    };
    let error = refusal(prepare("deployment-2-a").await);
    assert_eq!(stack.exec("app", "cat /data/database"), "rows");
    for command in commands(&error) {
        run(&command);
    }

    let prepared = prepare("deployment-3-a").await.unwrap();
    executor
        .teardown_for_generation(&stack.project, None, None, false, "deployment-3-a")
        .await
        .unwrap();
    executor
        .deploy_prepared(prepared, &request)
        .await
        .map_err(|failure| failure.error)
        .unwrap();

    assert_eq!(
        stack.exec("app", "cat /data/database /data/seed"),
        "rows\nv1"
    );
}

/// There was nothing when the deployment was prepared, and the application
/// wrote before it was stopped.
#[tokio::test]
async fn data_written_after_preparation_refuses_and_the_stack_runs_again() {
    let Some(stack) = Stack::new("race").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    for (index, (next_options, gone)) in [("", false), (":ro", false), ("", true)]
        .into_iter()
        .enumerate()
    {
        let old = scratch
            .path()
            .join(format!("deployment-scratch/deployment-{index}/repository"));
        let volume = format!("v{index}");
        let compose = |options: &str| {
            service(&format!(
                "    volumes:\n      - ./{volume}:/data{options}\n"
            ))
        };
        let before = compose("");
        write_files(&old, &[("docker-compose.yml", &before)]);
        std::fs::create_dir(old.join(&volume)).unwrap();
        stack.start_from_checkout(&old);
        let containers = stack.containers("app");
        if gone {
            // As on the control plane: removed under the running container.
            std::fs::remove_dir(old.join(&volume)).unwrap();
        }

        let next = compose(next_options);
        let seed = format!("{volume}/seed");
        let files = [(seed.as_str(), "v2")];
        let candidate = stack.prepare(&next, &files).await.unwrap();
        if gone {
            // A restart finds the directory Docker made.
            stack.restart("app").unwrap();
        }
        // Docker made it as root.
        stack.exec_as_root(
            "app",
            &format!(
                "echo rows > /data/database; chown -R {}:{} /data",
                nix::unistd::getuid(),
                nix::unistd::getgid()
            ),
        );
        let error = refusal(stack.stop_for(&candidate).await);
        assert!(error.contains("started again"), "{error}");
        // Nor does cleaning up after a stop whose answer was lost.
        let cleanup = stack
            .executor()
            .teardown_for_generation(&stack.project, None, None, true, &candidate.generation)
            .await;
        refusal(cleanup);
        stack
            .executor()
            .cleanup_secret_generation(&stack.project, &candidate.generation)
            .await
            .unwrap();

        // The same containers, with their data, and nothing in its new place.
        assert_eq!(stack.containers("app"), containers);
        assert!(running(&containers[0]));
        assert_eq!(stack.exec("app", "cat /data/database"), "rows");
        assert!(!stack.storage(&volume).exists());
        let discarded = Path::new(&candidate.generation).file_name();
        assert!(stack
            .generations()
            .iter()
            .all(|generation| generation.file_name() != discarded));

        // The next one is refused before anything stops, until it is copied.
        let error = refusal(stack.try_deploy(&next, &files).await);
        assert!(error.contains("left as it is"), "{error}");
        for command in commands(&error) {
            run(&command);
        }
        stack.try_deploy(&next, &files).await.unwrap();
        assert_eq!(stack.exec("app", "cat /data/database"), "rows");
    }
}

/// Another service can write there through what is above it.
#[tokio::test]
async fn a_service_that_mounts_the_directory_above_is_stopped_too() {
    let Some(stack) = Stack::new("overlap").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = format!(
        "services:\n  app:\n{}  other:\n{}",
        definition("    volumes:\n      - ./data/db:/db\n"),
        definition("    volumes:\n      - ./data:/data\n")
    );
    let next = service("    volumes:\n      - ./data/db:/db\n");
    write_files(&old, &[("docker-compose.yml", &compose)]);
    std::fs::create_dir_all(old.join("data/db")).unwrap();
    stack.start_from_checkout(&old);
    let containers = [stack.containers("app"), stack.containers("other")].concat();
    let started = || -> Vec<String> {
        containers
            .iter()
            .map(|container| {
                let output = std::process::Command::new("docker")
                    .args(["inspect", "--format", "{{.State.StartedAt}}", container])
                    .output()
                    .unwrap();
                String::from_utf8(output.stdout).unwrap()
            })
            .collect()
    };
    let before = started();

    let candidate = stack
        .prepare(&next, &[("data/db/seed", "v2")])
        .await
        .unwrap();
    stack.exec("other", "echo rows > /data/db/database");
    let error = refusal(stack.stop_for(&candidate).await);

    for container in &containers {
        assert!(running(container));
    }
    // Both were stopped before it was decided.
    assert!(started().iter().zip(&before).all(|(now, then)| now != then));
    let stop = error
        .lines()
        .find(|line| line.contains("docker stop"))
        .unwrap();
    assert!(
        stop.contains("-app-1") && stop.contains("-other-1"),
        "{stop}"
    );
}

/// Nothing was written: the deployment goes on, and its volumes follow the
/// repository.
#[tokio::test]
async fn an_empty_previous_directory_refuses_nothing() {
    let Some(stack) = Stack::new("empty").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = service("    volumes:\n      - ./data:/data\n      - ./ro:/ro:ro\n");
    write_files(&old, &[("docker-compose.yml", &compose), ("ro/seed", "v1")]);
    std::fs::create_dir(old.join("data")).unwrap();
    stack.start_from_checkout(&old);
    for version in ["v2", "v3"] {
        let files = [("data/seed", version), ("ro/seed", version)];
        stack.try_deploy(&compose, &files).await.unwrap();
        let expected = format!("{version}{version}");
        assert_eq!(stack.exec("app", "cat /data/seed /ro/seed"), expected);
    }
}

/// A link in place of the directory, left by a container that could write to
/// the one above it.
#[tokio::test]
async fn a_link_in_a_previous_checkout_is_never_followed() {
    let Some(stack) = Stack::new("link").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let victim = tempfile::tempdir().unwrap();
    write_files(victim.path(), &[("key", "host")]);
    let old = scratch
        .path()
        .join("deployment-scratch/deployment-1/repository");
    let compose = service("    volumes:\n      - ./data:/data\n");
    write_files(
        &old,
        &[("docker-compose.yml", &compose), ("data/seed", "v1")],
    );
    stack.start_from_checkout(&old);
    std::fs::rename(old.join("data"), old.join("moved")).unwrap();
    std::os::unix::fs::symlink(victim.path(), old.join("data")).unwrap();

    let error = refusal(stack.try_deploy(&compose, &[("data/seed", "v2")]).await);

    assert!(error.contains("symbolic link"), "{error}");
    assert!(!error.contains("cp -a"), "{error}");
    assert!(!stack.storage("data").exists());
    assert!(running(&stack.containers("app")[0]));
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
    assert_eq!(
        std::fs::read_to_string(stack.storage("data").join("app-data")).unwrap(),
        "kept\n"
    );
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
        error.contains(&format!("docker volume rm '{volume}'")),
        "{error}"
    );
    assert!(stack.generations().is_empty());
    assert_eq!(stack.containers("app"), running);
    assert_eq!(stack.exec("app", "cat /data/database"), "rows");

    // What the message says to do, as printed.
    for command in commands(&error) {
        run(&command);
    }
    assert_eq!(
        std::fs::read_to_string(old.join("data/database")).unwrap(),
        "rows\n"
    );
    assert!(stack.storage("data").join("database").exists());
    stack.deploy(&after, &[("data/seed", "v2")]).await;
    assert_eq!(stack.exec("app", "cat /data/database"), "rows");
}
