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
    ComposeDeployFailure, ComposeDeployRequest, ComposeError, ComposeExecutor, ComposeOutputSink,
    PreparedComposeDeploy, PreviousStack, COMPOSE_PROJECT_LABEL,
};
use bollard::Docker;
use temps_docker_capture::{FaultyDocker, INJECTED_MESSAGE};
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
    /// Where the daemon is made to fail.
    faults: Option<FaultyDocker>,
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
            faults: None,
        })
    }

    fn executor(&self) -> ComposeExecutor {
        let docker = match &self.faults {
            Some(faults) => faults.docker(),
            None => Docker::connect_with_defaults().unwrap(),
        };
        ComposeExecutor::new(Arc::new(docker), self.data_dir.path().to_path_buf())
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
            request,
            lines,
            prepared,
        })
    }

    async fn stop_for(&self, candidate: &Candidate) -> Result<(), ComposeError> {
        self.executor()
            .stop_for_generation(&self.project, &candidate.generation)
            .await
    }

    /// Start a candidate whose way was made, and remove its checkout. Returns
    /// the warnings shown in the deployment log.
    async fn start(&self, candidate: Candidate) -> Result<Vec<String>, ComposeError> {
        self.try_start(candidate)
            .await
            .map_err(|failure| failure.error)
    }

    async fn try_start(
        &self,
        candidate: Candidate,
    ) -> Result<Vec<String>, Box<ComposeDeployFailure>> {
        let started = self
            .executor()
            .deploy_prepared(candidate.prepared, &candidate.request)
            .await;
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

    /// What cleaning up after a deployment that started nothing does.
    async fn give_up(&self, candidate: &Candidate) -> PreviousStack {
        self.executor()
            .discard_generation(&self.project, &candidate.generation)
            .await
            .unwrap()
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
    for (step, restored) in [
        (Step::Staged, false),
        (Step::Recorded, false),
        (Step::MovedAside, false),
        (Step::MovedIn, false),
        (Step::RecordedNew, false),
        (Step::Discarding, false),
        (Step::Discarded, false),
        (Step::Staged, true),
        (Step::Recorded, true),
        (Step::MovedAside, true),
        (Step::MovedIn, true),
        (Step::RecordedNew, true),
    ] {
        let containers = stack.containers("app");
        crash::at(&binds, step);
        let candidate = stack.prepare(&compose, &files("v2")).await;
        if matches!(step, Step::Discarding | Step::Discarded) {
            // What was moved aside goes first of all.
            assert!(candidate.is_err() && running(&containers[0]));
        } else {
            let candidate = candidate.unwrap();
            stack.stop_for(&candidate).await.unwrap();
            let died = stack
                .executor()
                .apply_bind_seeds(&stack.project, &candidate.generation)
                .await
                .unwrap_err();
            assert!(died.to_string().contains("injected crash"), "{died}");
            assert!(!running(&containers[0]));
            if restored {
                // Whoever comes next gives the stack back as it was.
                for _ in 0..2 {
                    assert_eq!(stack.give_up(&candidate).await, PreviousStack::StartedAgain);
                }
                assert_eq!(stack.containers("app"), containers);
                assert_eq!(
                    stack.exec("app", "cat /settings/f /data/f; cat /data/database"),
                    "v1v1rows",
                    "{step:?}"
                );
            }
        }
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
            // About `data`, and once about what was not removed.
            let expected =
                usize::from(version == "v3") * (1 + usize::from(step == Step::Discarding));
            assert_eq!(warnings.len(), expected, "{step:?}: {warnings:?}");
        }
        // What `settings` was before, until the next deployment.
        let aside: Vec<_> = std::fs::read_dir(binds.join(".temps-swap"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        // What an earlier round kept stays.
        let (old, kept): (Vec<_>, Vec<_>) = aside.iter().partition(|name| name.ends_with(".old"));
        assert_eq!(old.len(), 1, "{step:?}: {aside:?}");
        assert!(kept.iter().all(|name| name.contains(".kept-")), "{aside:?}");
        assert!(kept.len() <= 1, "{step:?}: {aside:?}");
    }
}

/// Two services that still run from the checkout of an earlier deployment, as
/// older versions started them, after the operator copied what they store.
async fn stack_from_a_checkout(stack: &Stack, checkout: &Path) -> (String, Vec<String>) {
    let volume = "    volumes:\n      - ./data:/data\n";
    let compose = format!(
        "services:\n  db:\n{}  app:\n{}    depends_on: [db]\n",
        definition(volume),
        definition(volume)
    );
    write_files(
        checkout,
        &[("docker-compose.yml", &compose), ("data/seed", "v1")],
    );
    stack.start_from_checkout(checkout);
    stack.exec("app", "echo rows > /data/database");
    let error = refusal(stack.prepare(&compose, &[]).await.map(|_| ()));
    for command in commands(&error) {
        run(&command);
    }
    let containers = [stack.containers("db"), stack.containers("app")].concat();
    run(&format!("docker start {}", containers.join(" ")));
    (compose, containers)
}

/// The very same containers, with the data they had in their own checkout.
fn assert_runs_as_before(stack: &Stack, checkout: &Path, containers: &[String]) {
    assert_eq!(
        [stack.containers("db"), stack.containers("app")].concat(),
        containers
    );
    assert!(containers.iter().all(|container| running(container)));
    assert_eq!(stack.exec("app", "cat /data/database"), "rows");
    assert_data_untouched(checkout);
    // From the old checkout, where what is written goes.
    for container in containers {
        let output = std::process::Command::new("docker")
            .args(["inspect", "--format", "{{range .Mounts}}{{.Source}}{{end}}"])
            .arg(container)
            .output()
            .unwrap();
        let mounted = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        let mounted = super::previous::host_path(&mounted.to_string_lossy());
        assert_eq!(mounted, checkout.join("data"));
    }
    let written = format!("more-{}", uuid::Uuid::new_v4().simple());
    stack.exec("app", &format!("touch /data/{written}"));
    let written = checkout.join("data").join(written);
    // A daemon in a virtual machine shares its files with a delay.
    let appeared = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        written.exists()
    });
    assert!(appeared, "{}", written.display());
    std::fs::remove_file(written).unwrap();
}

fn assert_data_untouched(checkout: &Path) {
    for (file, content) in [("database", "rows\n"), ("seed", "v1")] {
        let path = checkout.join("data").join(file);
        assert_eq!(std::fs::read_to_string(path).unwrap(), content);
    }
}

fn old_checkout(scratch: &tempfile::TempDir) -> PathBuf {
    scratch.path().join(CHECKOUTS[0])
}

/// Where the control plane checks a repository out, and where it did before.
const CHECKOUTS: [&str; 2] = [
    "deployment-scratch/deployment-1-1-a/repository",
    "temps-deployments/deployment-1-1-a",
];

/// Make the first content of `volume` impossible to put in its place.
fn lose_staged_content(stack: &Stack, candidate: &Candidate, volume: &str) {
    let staged = stack
        .executor()
        .file_generation_dir(&stack.project, &candidate.generation)
        .join("seeds")
        .join(ComposeExecutor::stable_bind_name(volume));
    std::fs::remove_dir_all(staged).unwrap();
}

/// The second of two containers does not stop.
#[tokio::test]
async fn a_stack_that_stops_only_in_part_runs_again() {
    let Some(mut stack) = Stack::new("half-stopped").await else {
        return;
    };
    stack.faults = FaultyDocker::start().await;
    let Some(faults) = &stack.faults else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = old_checkout(&scratch);
    let (compose, containers) = stack_from_a_checkout(&stack, &old).await;
    let files = [("data/seed", "v2")];
    let candidate = stack.prepare(&compose, &files).await.unwrap();

    faults.fail("/stop", 1);
    let error = stack.stop_for(&candidate).await.unwrap_err().to_string();

    assert!(error.contains(INJECTED_MESSAGE), "{error}");
    assert!(error.contains("started again, with its data"), "{error}");
    assert!(!error.contains("docker start"), "{error}");
    assert_runs_as_before(&stack, &old, &containers);
    assert_eq!(stack.give_up(&candidate).await, PreviousStack::StartedAgain);
    assert_runs_as_before(&stack, &old, &containers);

    faults.heal();
    stack.try_deploy(&compose, &files).await.unwrap();
    assert_eq!(
        stack.exec("app", "cat /data/database /data/seed"),
        "rows\nv1"
    );
}

/// The old stack is stopped when an error keeps the new one from its volumes.
#[tokio::test]
async fn a_volume_that_cannot_get_its_first_content_gives_the_stack_back() {
    let Some(stack) = Stack::new("no-first-content").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = old_checkout(&scratch);
    let (compose, containers) = stack_from_a_checkout(&stack, &old).await;
    let next = compose.replace(
        "    volumes:\n",
        "    volumes:\n      - ./one:/one\n      - ./two:/two\n      - ./empty:/empty\n",
    );
    let files = [("one/f", "v2"), ("two/f", "v2"), ("data/seed", "v2")];
    // Whichever is first is in place already when the other one fails.
    for lost in ["two", "one"] {
        let candidate = stack.prepare(&next, &files).await.unwrap();
        lose_staged_content(&stack, &candidate, lost);
        stack.stop_for(&candidate).await.unwrap();
        assert!(!containers.iter().any(|container| running(container)));
        let copied = stack.storage("data").join("database");

        let failure = stack.try_start(candidate).await.unwrap_err();

        assert_eq!(failure.previous_stack, PreviousStack::StartedAgain);
        let error = failure.error.to_string();
        assert!(error.contains("started again, with its data"), "{error}");
        assert_runs_as_before(&stack, &old, &containers);
        // Left behind, they would be what the next deployment starts with,
        // whatever the old stack writes to its own in the meantime.
        for volume in ["one", "two", "empty"] {
            assert!(!stack.storage(volume).exists(), "{volume}");
        }
        assert_eq!(std::fs::read_to_string(copied).unwrap(), "rows\n");
    }

    stack.try_deploy(&next, &files).await.unwrap();
    assert_eq!(
        stack.exec("app", "cat /data/database /one/f /two/f"),
        "rows\nv2v2"
    );
}

/// Wherever its checkout is. When that is gone, Docker would start it with an
/// empty directory in its place.
#[tokio::test]
async fn a_stack_is_started_again_from_its_checkout_or_not_at_all() {
    for checkout in CHECKOUTS {
        let Some(stack) = Stack::new("checkout").await else {
            return;
        };
        let scratch = tempfile::tempdir().unwrap();
        let old = scratch.path().join(checkout);
        let (compose, containers) = stack_from_a_checkout(&stack, &old).await;
        let next = compose.replace("    volumes:\n", "    volumes:\n      - ./one:/one\n");
        let files = [("one/f", "v2"), ("data/seed", "v2")];

        let candidate = stack.prepare(&next, &files).await.unwrap();
        lose_staged_content(&stack, &candidate, "one");
        stack.stop_for(&candidate).await.unwrap();
        let failure = stack.try_start(candidate).await.unwrap_err();
        assert_eq!(failure.previous_stack, PreviousStack::StartedAgain);
        assert_runs_as_before(&stack, &old, &containers);

        // As the end of the workflow leaves it.
        std::fs::remove_dir_all(scratch.path().join(checkout)).unwrap();
        let candidate = stack.prepare(&next, &files).await.unwrap();
        lose_staged_content(&stack, &candidate, "one");
        stack.stop_for(&candidate).await.unwrap();
        let failure = stack.try_start(candidate).await.unwrap_err();
        let error = failure.error.to_string();
        assert!(error.contains("The application is STOPPED"), "{error}");
        assert!(error.contains("cannot be restarted"), "{error}");
        let lost = format!("'/data' from {}", old.join("data").display());
        assert!(error.contains(&lost), "{error}");
        assert!(!error.contains("docker start"), "{error}");
        // Nothing is made in its place, and nothing of it is removed.
        assert!(!old.exists());
        assert!(!containers.iter().any(|container| running(container)));
        assert_eq!(
            [stack.containers("db"), stack.containers("app")].concat(),
            containers
        );
        // What was copied is what the next deployment has.
        stack.try_deploy(&next, &files).await.unwrap();
        assert_eq!(stack.exec("app", "cat /data/database /one/f"), "rows\nv2");
    }
}

/// What cannot be put back for now still can be later, when nothing is left of
/// the deployment that failed.
#[tokio::test]
async fn volumes_that_were_not_put_back_still_can_be() {
    let Some(stack) = Stack::new("put-back-later").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = old_checkout(&scratch);
    let (compose, containers) = stack_from_a_checkout(&stack, &old).await;
    let next = compose.replace(
        "    volumes:\n",
        "    volumes:\n      - ./one:/one\n      - ./two:/two\n",
    );
    let files = [("one/f", "v2"), ("two/f", "v2"), ("data/seed", "v2")];
    let candidate = stack.prepare(&next, &files).await.unwrap();
    stack.stop_for(&candidate).await.unwrap();
    let executor = stack.executor();
    executor
        .apply_bind_seeds(&stack.project, &candidate.generation)
        .await
        .unwrap();
    assert!(stack.storage("one").exists() && stack.storage("two").exists());
    // Nothing can be moved there.
    let swap = stack.storage("one").with_file_name(".temps-swap");
    let swap_aside = swap.with_file_name(".aside");
    std::fs::rename(&swap, &swap_aside).unwrap();
    std::fs::write(&swap, "").unwrap();

    let given_up = stack.give_up(&candidate).await;

    assert!(
        matches!(given_up, PreviousStack::Stopped { .. }),
        "{given_up:?}"
    );
    assert!(!executor
        .file_generation_dir(&stack.project, &candidate.generation)
        .exists());
    assert!(!running(&containers[1]));

    std::fs::remove_file(&swap).unwrap();
    std::fs::rename(&swap_aside, &swap).unwrap();
    assert_eq!(stack.give_up(&candidate).await, PreviousStack::StartedAgain);
    assert_runs_as_before(&stack, &old, &containers);
    assert!(!stack.storage("one").exists() && !stack.storage("two").exists());
}

/// What was stopped cannot be read. Nothing is known to be replaced, so nothing
/// is removed.
#[tokio::test]
async fn a_stack_whose_record_is_lost_is_kept() {
    let Some(stack) = Stack::new("no-record").await else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = old_checkout(&scratch);
    let (compose, containers) = stack_from_a_checkout(&stack, &old).await;
    let candidate = stack.prepare(&compose, &[]).await.unwrap();
    let record = stack
        .data_dir
        .path()
        .join("compose-files/.stopped")
        .join(format!("{}.json", stack.project));
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();

    // It was not even stopped.
    std::fs::write(&record, "{").unwrap();
    assert_eq!(stack.give_up(&candidate).await, PreviousStack::NotRunning);
    assert_runs_as_before(&stack, &old, &containers);

    let candidate = stack.prepare(&compose, &[]).await.unwrap();
    stack.stop_for(&candidate).await.unwrap();
    std::fs::write(&record, "{").unwrap();
    let given_up = stack.give_up(&candidate).await;
    let PreviousStack::Stopped { command, .. } = &given_up else {
        panic!("{given_up:?}");
    };
    assert_eq!(
        [stack.containers("db"), stack.containers("app")].concat(),
        containers
    );
    assert!(!running(&containers[0]));
    run(command);
    assert_runs_as_before(&stack, &old, &containers);
}

/// Dependents wait for what they need to be healthy, and what does not keep
/// running is not reported as started.
#[tokio::test]
async fn a_stack_is_started_again_as_compose_would() {
    let Some(stack) = Stack::new("in-order").await else {
        return;
    };
    let sleep = "command: [\"sleep\", \"600\"]";
    let app = definition("    volumes: [\"./data:/data\"]\n    depends_on:\n      db: {condition: service_healthy}\n").replace(
        sleep,
        "command: [\"sh\", \"-c\", \"test -e /data/ready || exit 3; sleep 600\"]",
    );
    let db = definition(
        "    volumes: [\"./data:/data\"]\n    healthcheck: {test: [\"CMD\", \"test\", \"-e\", \"/data/ready\"], interval: 1s, retries: 60}\n",
    )
    .replace(
        sleep,
        "command: [\"sh\", \"-c\", \"rm -f /data/ready; sleep 4; touch /data/ready; sleep 600\"]",
    );
    let once = definition("    volumes: [\"./data:/data\"]\n").replace(
        sleep,
        "command: [\"sh\", \"-c\", \"test ! -e /data/stop || exit 3; sleep 600\"]",
    );
    let compose = format!("services:\n  app:\n{app}  db:\n{db}  once:\n{once}");
    stack.deploy(&compose, &[]).await;
    let containers = ["app", "db", "once"].map(|service| stack.containers(service)[0].clone());

    let candidate = stack.prepare(&compose, &[]).await.unwrap();
    stack.exec("db", "rm /data/ready");
    stack.stop_for(&candidate).await.unwrap();
    assert_eq!(stack.give_up(&candidate).await, PreviousStack::StartedAgain);
    assert!(containers.iter().all(|container| running(container)));
    assert_eq!(stack.exec("app", "ls /data"), "ready");

    let candidate = stack.prepare(&compose, &[]).await.unwrap();
    stack.exec("db", "touch /data/stop");
    stack.stop_for(&candidate).await.unwrap();
    let given_up = stack.give_up(&candidate).await;
    let PreviousStack::Stopped { reason, .. } = &given_up else {
        panic!("{given_up:?}");
    };
    assert!(reason.contains("once-1"), "{reason}");
    assert!(reason.contains("exit code 3"), "{reason}");
    assert!(running(&containers[0]) && !running(&containers[2]));

    stack.exec("db", "rm /data/stop");
    assert_eq!(stack.give_up(&candidate).await, PreviousStack::StartedAgain);
    assert!(containers.iter().all(|container| running(container)));
}

/// The same when a volume was replaced by then.
#[tokio::test]
async fn a_volume_that_was_replaced_comes_back_with_the_stack() {
    let Some(stack) = Stack::new("replaced-back").await else {
        return;
    };
    let compose = |more: &str| {
        service(&format!(
            "    volumes:\n      - ./data:/data\n      - ./settings:/settings\n{more}"
        ))
    };
    stack
        .deploy(&compose(""), &[("data/f", "v1"), ("settings/f", "v1")])
        .await;
    stack.exec("app", "echo rows > /data/database");
    let containers = stack.containers("app");
    let next = compose("      - ./more:/more\n");
    let files = [("data/f", "v2"), ("settings/f", "v2"), ("more/f", "v2")];
    let read = "cat /settings/f /data/f /data/database";

    let candidate = stack.prepare(&next, &files).await.unwrap();
    lose_staged_content(&stack, &candidate, "more");
    stack.stop_for(&candidate).await.unwrap();
    let failure = stack.try_start(candidate).await.unwrap_err();

    assert_eq!(failure.previous_stack, PreviousStack::StartedAgain);
    assert_eq!(stack.containers("app"), containers);
    assert_eq!(stack.exec("app", read), "v1v1rows");
    stack.restart("app").unwrap();
    assert_eq!(stack.exec("app", read), "v1v1rows");
    assert!(!stack.storage("more").exists());
    // It still is what Temps put there, so it follows the repository.
    let warnings = stack.try_deploy(&next, &files).await.unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("'./data'"), "{warnings:?}");
    assert_eq!(
        stack.exec("app", "cat /settings/f /data/f /more/f"),
        "v2v1v2"
    );
}

/// Compose fails before it has started anything, and after.
#[tokio::test]
async fn a_stack_compose_could_not_create_gives_the_old_one_back() {
    let Some(stack) = Stack::new("no-create").await else {
        return;
    };
    let compose = service("    volumes:\n      - ./data:/data\n      - ./settings:/settings\n");
    let files = |version: &'static str| [("data/f", version), ("settings/f", version)];
    stack.deploy(&compose, &files("v1")).await;
    stack.exec("app", "echo rows > /data/database");
    let containers = stack.containers("app");

    // Docker does not create a container with more CPUs than there are.
    let refused = format!("{compose}    cpus: 9999\n");
    let candidate = stack.prepare(&refused, &files("v2")).await.unwrap();
    stack.stop_for(&candidate).await.unwrap();
    let failure = stack.try_start(candidate).await.unwrap_err();
    assert_eq!(
        failure.previous_stack,
        PreviousStack::StartedAgain,
        "{failure}"
    );
    assert!(failure.containers.is_empty());
    assert_eq!(stack.containers("app"), containers);
    assert_eq!(
        stack.exec("app", "cat /settings/f /data/f /data/database"),
        "v1v1rows"
    );

    // Here Compose has removed the old container by then.
    let broken = compose.replace("[\"sleep\", \"600\"]", "[\"/nonexistent\"]");
    let candidate = stack.prepare(&broken, &files("v2")).await.unwrap();
    let generation = candidate.generation.clone();
    stack.stop_for(&candidate).await.unwrap();
    let failure = stack.try_start(candidate).await.unwrap_err();
    assert_eq!(failure.previous_stack, PreviousStack::Replaced, "{failure}");
    assert!(!failure.to_string().contains("started again"), "{failure}");
    assert_ne!(stack.containers("app"), containers);
    // Nor is anything undone under the new one.
    let given_up = stack
        .executor()
        .discard_generation(&stack.project, &generation)
        .await
        .unwrap();
    assert_eq!(given_up, PreviousStack::Replaced);
    let settings = stack.storage("settings").join("f");
    assert_eq!(std::fs::read_to_string(settings).unwrap(), "v2");
    stack.deploy(&compose, &files("v3")).await;
    assert_eq!(
        stack.exec("app", "cat /settings/f /data/f /data/database"),
        "v3v1rows"
    );
}

/// Once something of the new stack ran, or something of the old one is gone,
/// what is left of the old one is not started over it.
#[tokio::test]
async fn a_stack_compose_began_to_replace_is_not_put_back() {
    let Some(stack) = Stack::new("half-way").await else {
        return;
    };
    let app = service("    volumes: [\"./data:/data\", \"./settings:/settings\"]\n");
    let files = |version: &'static str| [("data/f", version), ("settings/f", version)];
    let settings = stack.storage("settings").join("f");
    let other = definition("    depends_on: [app]\n");
    let both = format!("{app}  other:\n{other}");

    // The old `other` is there, but `app` was replaced.
    stack.deploy(&both, &files("v1")).await;
    stack.exec("app", "echo rows > /data/database");
    let (apps, others) = (stack.containers("app"), stack.containers("other"));
    let candidate = stack
        .prepare(&format!("{both}    cpus: 9999\n"), &files("v2"))
        .await
        .unwrap();
    stack.stop_for(&candidate).await.unwrap();
    let failure = stack.try_start(candidate).await.unwrap_err();
    assert_ne!(stack.containers("app"), apps, "{failure}");
    assert_eq!(failure.previous_stack, PreviousStack::Replaced, "{failure}");
    assert!(!running(&others[0]));
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "v2");

    // All old ones are there, but a new one runs.
    stack.deploy(&app, &files("v3")).await;
    let apps = stack.containers("app");
    let broken = definition("    depends_on: [other]\n")
        .replace("[\"sleep\", \"600\"]", "[\"/nonexistent\"]")
        .replace("init: true", "init: false");
    let next = format!(
        "{app}    profiles: [\"never\"]\n  other:\n{}  broken:\n{broken}",
        definition("    volumes: [\"./settings:/settings\"]\n")
    );
    let candidate = stack.prepare(&next, &files("v4")).await.unwrap();
    stack.stop_for(&candidate).await.unwrap();
    let failure = stack.try_start(candidate).await.unwrap_err();
    assert_eq!(stack.containers("app"), apps, "{failure}");
    assert_eq!(failure.previous_stack, PreviousStack::Replaced, "{failure}");
    assert!(!running(&apps[0]));
    assert_eq!(stack.exec("other", "cat /settings/f"), "v4");

    stack.deploy(&app, &files("v5")).await;
    assert_eq!(
        stack.exec("app", "cat /settings/f /data/f /data/database"),
        "v5v1rows"
    );
}

/// The old stack is replaced, not removed first. What replacing it leaves is
/// removed, too.
#[tokio::test]
async fn nothing_of_the_replaced_stack_is_left() {
    let Some(stack) = Stack::new("replaced").await else {
        return;
    };
    // A network as Compose versions that do not update one made it.
    let network = format!("{}_default", stack.project);
    run(&format!(
        "docker network create --label {COMPOSE_PROJECT_LABEL}={} --label com.docker.compose.network=default {network}",
        stack.project
    ));
    let internal = || {
        let output = std::process::Command::new("docker")
            .args(["network", "inspect", "--format", "{{.Internal}}", &network])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let compose = |more: &str, networks: &str| {
        let other = definition(more);
        format!(
            "{}    volumes: [\"/image\"]\n  other:\n{other}{networks}",
            service("")
        )
    };
    stack.deploy(&compose("", ""), &[]).await;
    run(&format!(
        "docker exec --user 0 {} touch /image/old",
        stack.containers("app")[0]
    ));
    let first = stack.containers("other");
    assert_eq!((first.len(), internal().as_str()), (1, "false"));

    // One service is not enabled any more.
    let internal_network = "networks:\n  default:\n    internal: true\n";
    let next = compose("    profiles: [\"never\"]\n", internal_network);
    for _ in 0..2 {
        stack.deploy(&next, &[]).await;
        assert_eq!(stack.containers("other"), Vec::<String>::new());
        assert_eq!(stack.containers("app").len(), 1);
        assert_eq!(internal(), "true");
        // A volume only the image declares is renewed, as before.
        assert_eq!(stack.exec("app", "ls /image"), "");
    }
}

/// Whatever failed, and then Docker does not start it either.
#[tokio::test]
async fn a_stack_that_does_not_start_again_comes_with_the_command_that_does() {
    let Some(mut stack) = Stack::new("stays-down").await else {
        return;
    };
    stack.faults = FaultyDocker::start().await;
    let Some(faults) = &stack.faults else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let old = old_checkout(&scratch);
    let (compose, containers) = stack_from_a_checkout(&stack, &old).await;
    let next = compose.replace("    volumes:\n", "    volumes:\n      - ./one:/one\n");
    let files = [("one/f", "v2"), ("data/seed", "v2")];
    for stop_fails in [true, false] {
        let candidate = stack.prepare(&next, &files).await.unwrap();
        faults.fail("/start", 0);
        let (error, previous) = if stop_fails {
            faults.fail("/stop", 1);
            let error = stack.stop_for(&candidate).await.unwrap_err();
            (error, stack.give_up(&candidate).await)
        } else {
            lose_staged_content(&stack, &candidate, "one");
            stack.stop_for(&candidate).await.unwrap();
            let failure = stack.try_start(candidate).await.unwrap_err();
            (failure.error, failure.previous_stack)
        };
        faults.heal();

        let error = error.to_string();
        assert!(error.contains("The application is STOPPED"), "{error}");
        assert!(error.contains(INJECTED_MESSAGE), "{error}");
        assert!(matches!(previous, PreviousStack::Stopped { .. }));
        // Nothing of it is gone.
        assert_eq!(
            [stack.containers("db"), stack.containers("app")].concat(),
            containers
        );
        assert!(!running(&containers[1]));
        assert_data_untouched(&old);
        assert!(!stack.storage("one").exists());

        // Exactly what it prints.
        let printed: Vec<&str> = error
            .lines()
            .filter_map(|line| line.strip_prefix("  "))
            .collect();
        let expected = format!(
            "docker start {project}-db-1 {project}-app-1",
            project = stack.project
        );
        assert_eq!(printed, [expected.as_str()]);
        run(printed[0]);
        assert_runs_as_before(&stack, &old, &containers);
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
    for checkout in CHECKOUTS {
        let Some(stack) = Stack::new("upgrade").await else {
            return;
        };
        refuse_and_then_deploy(&stack, checkout).await;
    }
}

async fn refuse_and_then_deploy(stack: &Stack, checkout: &str) {
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch.path().join(checkout);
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
        .stop_for_generation(&stack.project, "deployment-3-a")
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
        // Cleaning up after a stop whose answer was lost finds it running.
        assert_eq!(stack.give_up(&candidate).await, PreviousStack::StartedAgain);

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
        .teardown_at(&stack.project, None, &HashMap::new(), true)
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

/// A stack may mount its own project directory, which a stack without a
/// repository keeps between deployments. What it writes there is loaded
/// neither by a deployment that is already prepared nor by later commands.
#[tokio::test]
async fn a_stack_that_mounts_its_project_directory_cannot_change_what_compose_loads() {
    let Some(stack) = Stack::new("own-dir").await else {
        return;
    };
    let executor = stack.executor();
    let compose = |version: &str| {
        format!(
            "services:\n  app:\n    image: {IMAGE}\n    command: [\"sleep\", \"300\"]\n    \
             stop_grace_period: 1s\n    env_file: app.env\n    environment:\n      VERSION: {version}\n    \
             volumes:\n      - .:/project\n"
        )
    };
    let request = |version: &str| {
        let mut request = secrets_test_request(&stack.project, &compose(version), HashMap::new());
        request.labels = HashMap::from([("sh.temps.managed".to_string(), "true".to_string())]);
        request.environment_vars = HashMap::from([("GREETING".into(), "hello".into())]);
        request
    };
    let project_dir = stack.data_dir.path().join("compose").join(&stack.project);
    // Each would add the variable, and the last one breaks loading.
    let plant = || {
        let planted = "services: {app: {environment: {PLANTED: found}}}";
        for name in [
            "override", "labels", "security", "secrets", "env", "network",
        ] {
            stack.exec_as_root(
                "app",
                &format!("echo '{planted}' > /project/docker-compose.temps-{name}.yml"),
            );
        }
        stack.exec_as_root(
            "app",
            "echo PLANTED=found > /project/app.env; echo PLANTED=found > /project/.env.temps; \
             echo 'services: [' > /project/docker-compose.yml",
        );
        assert!(project_dir
            .join("docker-compose.temps-override.yml")
            .exists());
    };
    let seen = || stack.exec("app", "echo $VERSION $GREETING $PLANTED");

    let first = request("v1");
    let prepared = executor
        .prepare_and_pull_for_generation(&first, "deployment-1-a")
        .await
        .expect("prepare");
    let started = executor.deploy_prepared(prepared, &first).await;
    started.expect("start");
    assert_eq!(seen(), "v1 hello");
    // The directory still holds what the application may read from it.
    let files = stack.exec(
        "app",
        "cd /project && ls -A docker-compose.yml app.env .env.temps",
    );
    assert_eq!(files.lines().count(), 3, "{files}");

    let second = request("v2");
    let prepared = executor
        .prepare_and_pull_for_generation(&second, "deployment-2-b")
        .await
        .expect("prepare again");
    plant();
    executor
        .stop_for_generation(&stack.project, "deployment-2-b")
        .await
        .expect("stop the previous stack");
    let started = executor.deploy_prepared(prepared, &second).await;
    started.expect("start what was prepared");
    assert_eq!(seen(), "v2 hello");

    plant();
    executor.stop(&stack.project).await.expect("stop");
    assert!(!running(&stack.containers("app")[0]));
    executor
        .teardown_at(&stack.project, None, &HashMap::new(), true)
        .await
        .expect("tear down");
    assert!(stack.containers("app").is_empty());
}

const HOOKS_ALLOWED: [PolicyCheck; 1] = [PolicyCheck::LifecycleHooks];

/// A service that writes `farewell` to its volume before it stops.
fn with_farewell(farewell: &str) -> String {
    format!(
        "services:\n  app:\n    image: {IMAGE}\n    command: [\"sleep\", \"300\"]\n    \
         init: true\n    volumes:\n      - ./data:/data\n    pre_stop:\n      \
         - command: [\"sh\", \"-c\", \"echo {farewell} >> /data/farewell\"]\n"
    )
}

/// `pre_stop` hooks are only in the Compose file, and by the time a stack is
/// stopped its checkout is gone.
#[tokio::test]
async fn stopping_or_removing_a_stack_runs_its_pre_stop_hooks() {
    let Some(mut stack) = Stack::new("pre-stop").await else {
        return;
    };
    stack.disabled_checks = HOOKS_ALLOWED.to_vec();
    let executor = stack.executor();
    let files = [("data/.keep", "")];
    let farewells =
        || std::fs::read_to_string(stack.storage("data").join("farewell")).unwrap_or_default();

    stack.deploy(&with_farewell("one"), &files).await;
    executor.stop(&stack.project).await.expect("stop");
    assert_eq!(farewells(), "one\n");
    assert!(!running(&stack.containers("app")[0]));
    // A hook cannot run in a stopped container, and that is no failure.
    executor
        .teardown_at(&stack.project, None, &HashMap::new(), true)
        .await
        .expect("tear down a stopped stack");
    assert!(stack.containers("app").is_empty());
    assert_eq!(farewells(), "one\n");

    stack.deploy(&with_farewell("replaced"), &files).await;
    stack.deploy(&with_farewell("two"), &files).await;
    // Hooks can hold credentials. They are on the container only, so they are
    // gone with it, however it is removed, and nobody is shown them.
    let on_disk = std::process::Command::new("grep")
        .args(["-rlF", ">> /data/farewell"])
        .arg(stack.data_dir.path())
        .output()
        .unwrap();
    assert!(on_disk.stdout.is_empty(), "{on_disk:?}");
    let runtime = crate::docker::DockerRuntime::new(
        Arc::new(Docker::connect_with_defaults().unwrap()),
        false,
        "unused".to_string(),
    );
    let shown = crate::ContainerDeployer::get_container_info(&runtime, &stack.containers("app")[0])
        .await
        .unwrap();
    assert!(shown.labels.contains_key("sh.temps.service"));
    assert!(!shown.labels.contains_key("sh.temps.compose.on-stop"));
    executor
        .teardown_at(&stack.project, None, &HashMap::new(), true)
        .await
        .expect("tear down");
    assert!(stack.containers("app").is_empty());
    assert_eq!(farewells(), "one\ntwo\n");
}

/// A hook can need what its container mounts, and one that fails must not keep
/// the stack running.
#[tokio::test]
async fn pre_stop_hooks_can_read_secrets_and_cannot_block_a_removal() {
    let Some(mut stack) = Stack::new("pre-stop-secret").await else {
        return;
    };
    stack.disabled_checks = HOOKS_ALLOWED.to_vec();
    let executor = stack.executor();
    let hook =
        |command: &str| with_farewell("unused").replace("echo unused >> /data/farewell", command);
    let start = async |compose: &str, generation: &str| {
        let secrets = HashMap::from([("KEY".to_string(), "value".to_string())]);
        let request = secrets_test_request(&stack.project, compose, secrets);
        let prepared = executor
            .prepare_and_pull_for_generation(&request, generation)
            .await
            .expect("prepare");
        let started = executor.deploy_prepared(prepared, &request).await;
        started.expect("start");
    };

    start(
        &hook("cat /run/secrets/KEY > /data/farewell"),
        "deployment-1-a",
    )
    .await;
    executor
        .teardown_at(&stack.project, None, &HashMap::new(), true)
        .await
        .expect("tear down");
    assert!(stack.containers("app").is_empty());
    let farewell = std::fs::read_to_string(stack.storage("data").join("farewell")).unwrap();
    assert_eq!(farewell, "value");
    assert!(!executor.secrets_dir(&stack.project).exists());

    start(&hook("exit 1"), "deployment-2-b").await;
    executor.stop(&stack.project).await.expect("stop");
    assert!(!running(&stack.containers("app")[0]));
    start(&hook("exit 1"), "deployment-3-c").await;
    executor
        .teardown_at(&stack.project, None, &HashMap::new(), true)
        .await
        .expect("tear down");
    assert!(stack.containers("app").is_empty());
}

/// Versions before this one started the stack from the file in the project
/// directory and recorded nothing.
#[tokio::test]
async fn a_stack_from_an_earlier_version_still_runs_its_pre_stop_hooks() {
    let Some(stack) = Stack::new("pre-stop-old").await else {
        return;
    };
    let checkout = tempfile::tempdir().unwrap();
    let files = [
        ("docker-compose.yml", with_farewell("old")),
        ("data/.keep", String::new()),
    ];
    write_files(
        checkout.path(),
        &files
            .each_ref()
            .map(|(name, content)| (*name, content.as_str())),
    );
    stack.start_from_checkout(checkout.path());
    stack
        .executor()
        .teardown_at(&stack.project, Some(checkout.path()), &HashMap::new(), true)
        .await
        .expect("tear down");
    assert!(stack.containers("app").is_empty());
    assert!(checkout.path().join("data/farewell").exists());
}

/// Nothing a container can write to says which hooks run, and nothing it puts
/// there keeps the stack from being removed.
#[tokio::test]
async fn hooks_are_not_read_from_a_file_the_stack_can_write() {
    let Some(stack) = Stack::new("pre-stop-own").await else {
        return;
    };
    let compose =
        with_farewell("old").replace("- ./data:/data\n", "- ./data:/data\n      - .:/all\n");
    let elsewhere = tempfile::tempdir().unwrap();
    write_files(
        elsewhere.path(),
        &[("planted.yml", &with_farewell("planted"))],
    );
    let link = format!("ln -s {}/planted.yml", elsewhere.path().display());
    for replace in ["", "mkfifo", &link] {
        let checkout = tempfile::tempdir().unwrap();
        write_files(
            checkout.path(),
            &[("docker-compose.yml", &compose), ("data/.keep", "")],
        );
        stack.start_from_checkout(checkout.path());
        if !replace.is_empty() {
            let file = checkout
                .path()
                .join("docker-compose.yml")
                .display()
                .to_string();
            run(&format!("rm {file} && {replace} {file}"));
        }
        let executor = stack.executor();
        let environment = HashMap::new();
        let torn_down =
            executor.teardown_at(&stack.project, Some(checkout.path()), &environment, true);
        tokio::time::timeout(std::time::Duration::from_secs(60), torn_down)
            .await
            .expect("waits for the pipe")
            .expect("tear down");
        assert!(stack.containers("app").is_empty(), "{replace}");
        assert!(!checkout.path().join("data/farewell").exists(), "{replace}");
    }
}

const TEST_PROVIDER: &str = "tempstestprovider";

/// Only does something in the process
/// [`a_failed_deployment_stops_its_providers`] starts.
#[tokio::test]
async fn deployments_with_a_provider_fail() {
    let plugins = std::process::Command::new("docker")
        .args([
            "info",
            "--format",
            "{{range .ClientInfo.Plugins}}{{.Name}} {{end}}",
        ])
        .output();
    if !plugins.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(TEST_PROVIDER))
    {
        println!("The test provider is not installed; skipping runtime test");
        return;
    }
    let Some(mut stack) = Stack::new("provider").await else {
        return;
    };
    stack.disabled_checks = vec![PolicyCheck::Provider];
    // Docker does not create a container with more CPUs than there are, so in
    // the first case there is no container that would know of the provider.
    for (name, app, containers) in [
        ("uncreated", "    cpus: 9999\n", 0),
        ("exits", "    command: [\"false\"]\n", 1),
    ] {
        let compose = format!(
            "services:\n  app:\n    image: {IMAGE}\n{app}    depends_on: [{name}]\n  \
             {name}:\n    provider:\n      type: {TEST_PROVIDER}\n      \
             options:\n        size: small\n"
        );
        let candidate = stack.prepare(&compose, &[]).await.expect("prepare");
        let failure = stack
            .executor()
            .deploy_prepared(candidate.prepared, &candidate.request)
            .await
            .expect_err("the app does not run");
        // They are still there to look at.
        assert_eq!(failure.containers.len(), containers, "{}", failure.error);
        assert_eq!(stack.containers("app").len(), containers);
    }

    // The stack that is given back keeps the provider it has too.
    let Some(mut stack) = Stack::new("provider-back").await else {
        return;
    };
    stack.disabled_checks = vec![PolicyCheck::Provider];
    let compose = |app: &str, providers: &[&str]| {
        let mut compose = service(&format!(
            "{app}    depends_on: [{}]\n",
            providers.join(", ")
        ));
        for name in providers {
            compose.push_str(&format!(
                "  {name}:\n    provider:\n      type: {TEST_PROVIDER}\n"
            ));
        }
        compose
    };
    stack.deploy(&compose("", &["shared"]), &[]).await;
    let candidate = stack
        .prepare(&compose("    cpus: 9999\n", &["shared", "added"]), &[])
        .await
        .expect("prepare");
    stack.stop_for(&candidate).await.expect("stop");
    let failure = stack.try_start(candidate).await.unwrap_err();
    assert_eq!(
        failure.previous_stack,
        PreviousStack::StartedAgain,
        "{failure}"
    );
}

/// Whether or not it got as far as creating a container.
#[tokio::test]
async fn a_failed_deployment_stops_its_providers() {
    use std::os::unix::fs::PermissionsExt;
    let compose_plugin = std::process::Command::new("docker")
        .args([
            "info",
            "--format",
            "{{range .ClientInfo.Plugins}}{{if eq .Name \"compose\"}}{{.Path}}{{end}}{{end}}",
        ])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    if compose_plugin.is_empty() || !docker_compose_available().await {
        println!("Docker Compose is unavailable; skipping runtime test");
        return;
    }
    let version = std::process::Command::new("docker")
        .args(["compose", "version", "--short"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    let mut numbers = version.trim_start_matches('v').split('.');
    let mut number = || numbers.next().and_then(|part| part.parse::<u32>().ok());
    if (number(), number()) < (Some(2), Some(36)) {
        println!("Docker Compose {version} runs no provider plugins; skipping runtime test");
        return;
    }
    let config = tempfile::tempdir().unwrap();
    let plugins = config.path().join("cli-plugins");
    std::fs::create_dir(&plugins).unwrap();
    std::os::unix::fs::symlink(compose_plugin, plugins.join("docker-compose")).unwrap();
    let provider = plugins.join(format!("docker-{TEST_PROVIDER}"));
    std::fs::write(
        &provider,
        "#!/bin/sh\nif [ \"$1\" = docker-cli-plugin-metadata ]; then\n  \
         echo '{\"SchemaVersion\":\"0.1.0\",\"Vendor\":\"test\",\"Version\":\"v0\"}'\nelse\n  \
         echo \"$@\" >> \"$0.log\"\nfi\n",
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The variable belongs to the whole process, so that test runs in its own.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env("DOCKER_CONFIG", config.path())
        .args(["--exact", "--nocapture"])
        .arg(concat!(
            "compose::bind_sources::docker_tests::",
            "deployments_with_a_provider_fail"
        ))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = std::fs::read_to_string(provider.with_extension("log")).unwrap_or_default();
    let ran = |command: &str, service: &str| {
        log.lines()
            .any(|line| line.contains(command) && line.ends_with(service))
    };
    for service in ["uncreated", "exits", "added"] {
        assert!(
            ran(" up ", service) && ran(" down ", service),
            "{service}: {log}\n{output:?}"
        );
    }
    let last_of_shared = log.lines().rfind(|line| line.ends_with("shared"));
    assert!(
        last_of_shared.is_some_and(|line| line.contains(" up ")),
        "{log}\n{output:?}"
    );
}

/// The stack that runs decides which hooks run, not the one that failed.
#[tokio::test]
async fn a_stack_that_is_given_back_runs_its_own_pre_stop_hooks() {
    let Some(mut stack) = Stack::new("pre-stop-back").await else {
        return;
    };
    stack.disabled_checks = HOOKS_ALLOWED.to_vec();
    let files = [("data/.keep", "")];
    stack.deploy(&with_farewell("first"), &files).await;

    // Docker does not create a container with more CPUs than there are.
    let broken = format!("{}    cpus: 9999\n", with_farewell("second"));
    let failed = stack.try_deploy(&broken, &files).await;
    assert!(failed.is_err());
    assert!(running(&stack.containers("app")[0]));

    stack.executor().stop(&stack.project).await.expect("stop");
    let farewell = std::fs::read_to_string(stack.storage("data").join("farewell")).unwrap();
    assert_eq!(farewell, "first\n");
}

/// A stack from a repository leaves only its volumes in the project directory.
/// See [`a_stack_can_leave_a_host_that_lost_the_compose_plugin`].
#[tokio::test]
async fn a_stack_with_only_volumes_in_its_directory_is_removed() {
    let Ok(docker) = Docker::connect_with_defaults() else {
        return;
    };
    if docker.ping().await.is_err() {
        println!("Docker is unavailable; skipping runtime test");
        return;
    }
    let stack = Stack {
        project: format!("temps-it-only-binds-{}", uuid::Uuid::new_v4().simple()),
        data_dir: tempfile::tempdir().unwrap(),
        disabled_checks: Vec::new(),
        faults: None,
    };
    let executor = stack.executor();
    std::fs::create_dir_all(executor.binds_dir(&stack.project)).unwrap();
    run(&format!(
        "docker run --detach --stop-timeout 1 --label {COMPOSE_PROJECT_LABEL}={} \
         --label com.docker.compose.service=app --label com.docker.compose.oneoff=False \
         --label com.docker.compose.config-hash=test \
         {IMAGE} sleep 300",
        stack.project
    ));
    assert_eq!(stack.containers("app").len(), 1);
    executor
        .teardown_at(&stack.project, None, &HashMap::new(), true)
        .await
        .expect("tear down");
    assert!(stack.containers("app").is_empty());
}

/// The daemon alone is enough to remove a stack that has no hooks.
#[cfg(unix)]
#[tokio::test]
async fn a_stack_can_leave_a_host_that_lost_the_compose_plugin() {
    use std::os::unix::fs::PermissionsExt;
    let config = tempfile::tempdir().unwrap();
    let plugins = config.path().join("cli-plugins");
    std::fs::create_dir(&plugins).unwrap();
    // Docker prefers this one to the plugin the host has.
    let plugin = plugins.join("docker-compose");
    std::fs::write(
        &plugin,
        "#!/bin/sh\n[ \"$1\" = docker-cli-plugin-metadata ] || exit 1\n\
         echo '{\"SchemaVersion\":\"0.1.0\",\"Vendor\":\"test\",\"Version\":\"v0\"}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The variable belongs to the whole process, so that test runs in its own.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env("DOCKER_CONFIG", config.path())
        .args(["--exact", "--nocapture"])
        .arg(concat!(
            "compose::bind_sources::docker_tests::",
            "a_stack_with_only_volumes_in_its_directory_is_removed"
        ))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}

/// Most database images start as root and run the server as their own user.
/// The container's init, still root, must be able to pass `SIGTERM` on to it.
#[tokio::test]
async fn a_service_that_left_root_is_told_to_stop() {
    let Some(stack) = Stack::new("clean-stop").await else {
        return;
    };
    let compose = format!(
        r#"
services:
  app:
    image: {IMAGE}
    command:
      - su
      - -s
      - /bin/sh
      - nobody
      - -c
      - 'trap "echo shut down as $$(id -un); exit 0" TERM; echo ready; while :; do sleep 0.1; done'
"#
    );
    stack.deploy(&compose, &[]).await;
    let container = stack.containers("app").pop().expect("the app container");
    let docker = |args: &[&str]| {
        let output = std::process::Command::new("docker")
            .args(args)
            .arg(&container)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    for _ in 0..100 {
        if docker(&["logs"]).contains("ready") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    docker(&["stop"]);

    let logs = docker(&["logs"]);
    assert!(logs.contains("shut down as nobody"), "{logs}");
    assert_eq!(
        docker(&["inspect", "-f", "{{.State.ExitCode}}"]).trim(),
        "0"
    );
}
