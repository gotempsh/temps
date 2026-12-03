// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for [`super`] that need no Docker daemon.

use super::capture::{
    check_free_space, copy_checkout_content, measure_checkout_content, require_free_space,
    CaptureBudget,
};
use super::nofollow::Dir;
use super::previous::is_checkout_path;
use super::storage::{
    apply_seed, disposition, read_pending, staged_content, write_leaf, write_pending,
};
use super::*;
use crate::compose::test_support::{disabled_executor, executor_with_checks_disabled};
use sha2::Digest;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use temps_entities::compose_security::ComposeSecurityCheck;

const PROJECT: &str = "temps-1-2";

/// One project on a host: its data directory and the checkout of the
/// deployment being prepared.
struct Host {
    data: tempfile::TempDir,
    executor: ComposeExecutor,
    deployments: std::cell::Cell<u32>,
}

impl Host {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let executor = disabled_executor(data.path().to_path_buf());
        Self {
            data,
            executor,
            deployments: std::cell::Cell::new(0),
        }
    }

    fn checkout(files: &[(&str, &str)]) -> tempfile::TempDir {
        let checkout = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let path = checkout.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        checkout
    }

    fn request(compose: &str, checkout: &Path) -> ComposeDeployRequest {
        let mut request =
            crate::compose::test_support::secrets_test_request(PROJECT, compose, HashMap::new());
        request.repo_dir = Some(checkout.to_path_buf());
        request
    }

    async fn prepare(
        &self,
        compose: &str,
        checkout: &Path,
    ) -> Result<(YamlValue, Vec<String>, String), ComposeError> {
        self.deployments.set(self.deployments.get() + 1);
        let generation = format!("deployment-{}-a", self.deployments.get());
        let (content, warnings) = self
            .executor
            .move_bind_sources_out_of_checkout(
                checkout,
                "docker-compose.yml",
                &Self::request(compose, checkout),
                compose,
                &generation,
            )
            .await?;
        Ok((
            yaml_serde::from_str(&content).unwrap(),
            warnings,
            generation,
        ))
    }

    /// Prepare, start and drop the checkout. Returns the model and warnings.
    async fn deploy(&self, compose: &str, files: &[(&str, &str)]) -> (YamlValue, Vec<String>) {
        let checkout = Self::checkout(files);
        let (model, mut warnings, generation) =
            self.prepare(compose, checkout.path()).await.unwrap();
        warnings.extend(
            self.executor
                .apply_bind_seeds(PROJECT, &generation)
                .await
                .unwrap(),
        );
        checkout.close().unwrap();
        (model, warnings)
    }

    fn binds(&self) -> PathBuf {
        self.executor.binds_dir(PROJECT)
    }
}

fn volumes(entries: &[&str]) -> String {
    let mut compose = "services:\n  app:\n    image: alpine\n    volumes:\n".to_string();
    for entry in entries {
        compose.push_str(&format!("      - {entry}\n"));
    }
    compose
}

/// The host path the first volume of `app` is mounted from.
fn source(model: &YamlValue, index: usize) -> PathBuf {
    let entry = &model["services"]["app"]["volumes"][index];
    let source = ComposeExecutor::volume_source(entry).unwrap();
    PathBuf::from(source)
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

#[tokio::test]
async fn read_only_content_is_copied_for_each_deployment() {
    let host = Host::new();
    let compose = volumes(&["./config:/etc/app:ro", "./app.conf:/etc/app.conf:ro,z"]);

    let (first, warnings) = host
        .deploy(&compose, &[("config/sub/a", "v1"), ("app.conf", "v1")])
        .await;
    let (second, _) = host
        .deploy(&compose, &[("config/sub/a", "v2"), ("app.conf", "v2")])
        .await;

    assert_eq!(warnings, Vec::<String>::new());
    // Both deployments' containers see their own content, with the options
    // the author wrote.
    assert_eq!(read(source(&first, 0).join("sub/a")), "v1");
    assert_eq!(read(source(&second, 0).join("sub/a")), "v2");
    assert_eq!(read(source(&first, 1)), "v1");
    assert_eq!(read(source(&second, 1)), "v2");
    let entry = second["services"]["app"]["volumes"][1].as_str().unwrap();
    assert!(entry.ends_with(":/etc/app.conf:ro,z"), "{entry}");
    assert!(source(&first, 0).starts_with(host.data.path().join(COMPOSE_FILES_DIR)));
    assert!(!host.binds().exists());
}

#[tokio::test]
async fn long_syntax_and_every_service_decide_what_is_writable() {
    let host = Host::new();
    let compose = "services:\n  app:\n    image: alpine\n    volumes:\n      - type: bind\n        source: ./shared\n        target: /shared\n        read_only: true\n      - type: bind\n        source: ./static\n        target: /static\n        read_only: true\n  writer:\n    image: alpine\n    volumes:\n      - ./shared/:/out\n";

    let (model, _) = host
        .deploy(compose, &[("shared/a", "v1"), ("static/b", "v1")])
        .await;

    let shared = model["services"]["app"]["volumes"][0]["source"]
        .as_str()
        .unwrap();
    // One service writes to it, so both mount the same persistent storage.
    assert!(
        model["services"]["writer"]["volumes"][0]
            .as_str()
            .unwrap()
            .starts_with(&format!("{shared}:")),
        "{model:?}"
    );
    assert!(Path::new(shared).starts_with(host.binds()));
    assert_eq!(read(Path::new(shared).join("a")), "v1");
    let read_only = model["services"]["app"]["volumes"][1]["source"]
        .as_str()
        .unwrap();
    assert!(Path::new(read_only).starts_with(host.data.path().join(COMPOSE_FILES_DIR)));
}

#[tokio::test]
async fn configs_and_secrets_follow_the_deployment() {
    let host = Host::new();
    let compose = "services:\n  app:\n    image: alpine\n    configs: [c]\n    secrets: [s]\nconfigs:\n  c:\n    file: ./c.conf\n  inline:\n    content: text\nsecrets:\n  s:\n    file: keys/s.txt\n";

    let (first, _) = host
        .deploy(compose, &[("c.conf", "v1"), ("keys/s.txt", "s1")])
        .await;
    let (second, _) = host
        .deploy(compose, &[("c.conf", "v2"), ("keys/s.txt", "s2")])
        .await;

    let file = |model: &YamlValue, section: &str, name: &str| {
        read(PathBuf::from(
            model[section][name]["file"].as_str().unwrap().to_string(),
        ))
    };
    assert_eq!(file(&first, "configs", "c"), "v1");
    assert_eq!(file(&second, "configs", "c"), "v2");
    assert_eq!(file(&first, "secrets", "s"), "s1");
    assert_eq!(file(&second, "secrets", "s"), "s2");
    assert_eq!(
        second["configs"]["inline"]["content"].as_str(),
        Some("text")
    );
}

/// The rule for writable volumes, file by file.
#[tokio::test]
async fn repository_content_never_replaces_what_the_application_wrote() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host
        .deploy(
            &compose,
            &[
                ("data/unchanged", "v1"),
                ("data/modified", "v1"),
                ("data/deleted", "v1"),
                ("data/left-the-repository", "v1"),
                ("data/sub/nested", "v1"),
            ],
        )
        .await;
    let data = source(&model, 0);
    fs::write(data.join("created"), "app").unwrap();
    fs::write(data.join("modified"), "app").unwrap();
    fs::write(data.join("sub/created"), "app").unwrap();
    fs::remove_file(data.join("deleted")).unwrap();

    let (model, warnings) = host
        .deploy(
            &compose,
            &[
                ("data/unchanged", "v2"),
                ("data/modified", "v2"),
                ("data/deleted", "v2"),
                ("data/new", "v2"),
                ("data/created", "v2"),
                ("data/sub/nested", "v2"),
            ],
        )
        .await;

    assert_eq!(source(&model, 0), data);
    assert_eq!(read(data.join("unchanged")), "v2");
    assert_eq!(read(data.join("new")), "v2");
    assert_eq!(read(data.join("sub/nested")), "v2");
    assert_eq!(read(data.join("modified")), "app");
    assert_eq!(read(data.join("created")), "app");
    assert_eq!(read(data.join("sub/created")), "app");
    assert_eq!(read(data.join("left-the-repository")), "v1");
    assert!(!data.join("deleted").exists());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for name in ["modified", "deleted", "created"] {
        assert!(warnings[0].contains(name), "{warnings:?}");
    }
    assert!(!warnings[0].contains("unchanged"), "{warnings:?}");
}

#[tokio::test]
async fn rolling_back_restores_repository_files_and_keeps_application_data() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data/app.conf", "v1")]).await;
    let data = source(&model, 0);
    fs::write(data.join("database"), "rows").unwrap();
    host.deploy(&compose, &[("data/app.conf", "v2")]).await;
    assert_eq!(read(data.join("app.conf")), "v2");

    let (_, warnings) = host.deploy(&compose, &[("data/app.conf", "v1")]).await;

    assert_eq!(read(data.join("app.conf")), "v1");
    assert_eq!(read(data.join("database")), "rows");
    assert_eq!(warnings, Vec::<String>::new());
}

/// Preparing happens while the previous stack still serves, and may fail.
#[tokio::test]
async fn preparing_changes_nothing_the_running_stack_mounts() {
    let host = Host::new();
    let compose = volumes(&["./data:/data", "./config:/config:ro"]);
    let (model, _) = host
        .deploy(&compose, &[("data/a", "v1"), ("config/a", "v1")])
        .await;

    let checkout = Host::checkout(&[("data/a", "v2"), ("config/a", "v2"), ("data/b", "v2")]);
    let (_, _, generation) = host.prepare(&compose, checkout.path()).await.unwrap();

    assert_eq!(read(source(&model, 0).join("a")), "v1");
    assert!(!source(&model, 0).join("b").exists());
    assert_eq!(read(source(&model, 1).join("a")), "v1");

    // A candidate that never starts leaves nothing but its own directory.
    host.executor
        .apply_bind_seeds(PROJECT, "deployment-without-mounts")
        .await
        .unwrap();
    assert_eq!(read(source(&model, 0).join("a")), "v1");
    assert!(host
        .executor
        .file_generation_dir(PROJECT, &generation)
        .exists());
}

#[tokio::test]
async fn a_single_writable_file_follows_the_same_rule() {
    let host = Host::new();
    let compose = volumes(&["./app.conf:/etc/app.conf"]);
    let (model, _) = host.deploy(&compose, &[("app.conf", "v1")]).await;
    let file = source(&model, 0);
    assert_eq!(read(file.clone()), "v1");

    let (model, _) = host.deploy(&compose, &[("app.conf", "v2")]).await;
    assert_eq!(source(&model, 0), file);
    assert_eq!(read(file.clone()), "v2");

    fs::write(&file, "app").unwrap();
    let (_, warnings) = host.deploy(&compose, &[("app.conf", "v3")]).await;
    assert_eq!(read(file), "app");
    assert!(warnings[0].contains("./app.conf"), "{warnings:?}");
}

/// A path the repository does not have keeps the storage earlier versions gave
/// it, and gaining one later never mixes repository files into the data.
#[tokio::test]
async fn storage_of_untracked_paths_is_kept_and_not_seeded() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, warnings) = host.deploy(&compose, &[]).await;
    let data = source(&model, 0);
    assert!(warnings.is_empty());
    assert!(data.is_dir());
    fs::write(data.join("database"), "rows").unwrap();

    let (model, warnings) = host.deploy(&compose, &[("data/seed", "v1")]).await;

    assert_eq!(source(&model, 0), data);
    assert_eq!(read(data.join("database")), "rows");
    assert!(!data.join("seed").exists());
    assert!(warnings[0].contains("./data"), "{warnings:?}");
}

#[tokio::test]
async fn an_empty_untracked_directory_takes_the_repository_content() {
    let host = Host::new();
    let compose = volumes(&["./app.conf:/etc/app.conf"]);
    let (model, _) = host.deploy(&compose, &[]).await;
    assert!(source(&model, 0).is_dir());

    let (model, _) = host.deploy(&compose, &[("app.conf", "v1")]).await;

    assert_eq!(read(source(&model, 0)), "v1");
}

#[tokio::test]
async fn a_path_that_left_the_repository_keeps_its_storage() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data/.gitkeep", "")]).await;
    let data = source(&model, 0);
    fs::write(data.join("database"), "rows").unwrap();

    let (model, _) = host.deploy(&compose, &[]).await;

    assert_eq!(source(&model, 0), data);
    assert_eq!(read(data.join("database")), "rows");
}

/// The stack that could write to it runs until the read-only one starts, so
/// only the deployment after that can know there is nothing to keep.
#[tokio::test]
async fn a_volume_made_read_only_is_exact_unless_the_application_wrote_to_it() {
    let host = Host::new();
    let writable = volumes(&["./a:/a", "./b:/b"]);
    let read_only = volumes(&["./a:/a:ro", "./b:/b:ro"]);
    let (before, _) = host
        .deploy(&writable, &[("a/f", "v1"), ("b/f", "v1")])
        .await;
    let checkout = Host::checkout(&[("a/f", "v2"), ("b/f", "v2")]);
    let (_, _, generation) = host.prepare(&read_only, checkout.path()).await.unwrap();
    // After the candidate was prepared, before the old stack stopped.
    fs::write(source(&before, 1).join("database"), "rows").unwrap();
    host.executor
        .apply_bind_seeds(PROJECT, &generation)
        .await
        .unwrap();
    for index in [0, 1] {
        assert_eq!(read(source(&before, index).join("f")), "v2");
    }

    let (after, warnings) = host
        .deploy(&read_only, &[("a/f", "v3"), ("b/f", "v3")])
        .await;

    assert!(source(&after, 0).starts_with(host.data.path().join(COMPOSE_FILES_DIR)));
    assert_eq!(read(source(&after, 0).join("f")), "v3");
    assert_eq!(source(&after, 1), source(&before, 1));
    assert_eq!(read(source(&after, 1).join("database")), "rows");
    assert_eq!(read(source(&after, 1).join("f")), "v3");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("./b"), "{warnings:?}");

    // Writable again: the same storage.
    let (model, _) = host
        .deploy(&writable, &[("a/f", "v4"), ("b/f", "v4")])
        .await;
    assert_eq!(source(&model, 1), source(&before, 1));
    assert_eq!(read(source(&model, 0).join("f")), "v4");
}

#[tokio::test]
async fn a_config_is_the_repository_file_even_when_a_volume_writes_to_that_path() {
    let host = Host::new();
    let compose = "services:\n  app:\n    image: alpine\n    configs: [c]\n    volumes:\n      - ./app.conf:/app.conf\nconfigs:\n  c:\n    file: ./app.conf\n";
    let (model, _) = host.deploy(compose, &[("app.conf", "v1")]).await;
    fs::write(source(&model, 0), "app").unwrap();

    let (model, _) = host.deploy(compose, &[("app.conf", "v2")]).await;

    assert_eq!(read(source(&model, 0)), "app");
    let config = model["configs"]["c"]["file"].as_str().unwrap();
    assert_eq!(read(PathBuf::from(config)), "v2");
}

/// Equal content is not proof that Temps wrote it.
#[tokio::test]
async fn a_file_the_application_wrote_first_stays_its_own() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data/seed", "v1")]).await;
    let data = source(&model, 0);
    fs::write(data.join("settings"), "same").unwrap();
    fs::write(data.join("seed"), "changed").unwrap();

    let same = [("data/settings", "same"), ("data/seed", "changed")];
    let (_, warnings) = host.deploy(&compose, &same).await;
    assert_eq!(warnings, Vec::<String>::new());
    let newer = [("data/settings", "newer"), ("data/seed", "newer")];
    let (_, warnings) = host.deploy(&compose, &newer).await;

    assert_eq!(read(data.join("settings")), "same");
    assert_eq!(read(data.join("seed")), "changed");
    assert!(warnings[0].contains("settings"), "{warnings:?}");
}

/// A database file that only looks unchanged because its changes are still in
/// its journal.
#[tokio::test]
async fn a_database_with_a_journal_is_not_replaced() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data/app.db", "v1")]).await;
    let data = source(&model, 0);
    fs::write(data.join("app.db-wal"), "pending").unwrap();

    let (_, warnings) = host.deploy(&compose, &[("data/app.db", "v2")]).await;

    assert_eq!(read(data.join("app.db")), "v1");
    assert!(warnings[0].contains("app.db"), "{warnings:?}");
}

#[tokio::test]
async fn modes_and_owners_survive() {
    let host = Host::new();
    let compose = volumes(&["./bin:/bin2", "./ro:/ro:ro"]);
    let checkout = Host::checkout(&[("bin/run.sh", "v1"), ("ro/run.sh", "v1")]);
    for file in ["bin/run.sh", "ro/run.sh"] {
        fs::set_permissions(
            checkout.path().join(file),
            fs::Permissions::from_mode(0o4751),
        )
        .unwrap();
    }
    let (model, _, generation) = host.prepare(&compose, checkout.path()).await.unwrap();
    host.executor
        .apply_bind_seeds(PROJECT, &generation)
        .await
        .unwrap();

    for index in [0, 1] {
        let metadata = fs::metadata(source(&model, index).join("run.sh")).unwrap();
        assert_eq!(metadata.mode() & 0o7777, 0o751);
    }

    // The application's own mode survives a content update from the
    // repository only through its owner; the repository's mode follows.
    fs::write(checkout.path().join("bin/run.sh"), "v2").unwrap();
    fs::set_permissions(
        checkout.path().join("bin/run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let (model, _, generation) = host.prepare(&compose, checkout.path()).await.unwrap();
    host.executor
        .apply_bind_seeds(PROJECT, &generation)
        .await
        .unwrap();
    let metadata = fs::metadata(source(&model, 0).join("run.sh")).unwrap();
    assert_eq!(metadata.mode() & 0o7777, 0o755);
}

/// Other users of the host cannot read the copies through the data directory.
#[tokio::test]
async fn copies_are_private_to_temps_on_the_host() {
    let host = Host::new();
    host.deploy(&volumes(&["./c:/c:ro"]), &[("c/a", "v1")])
        .await;
    for dir in [
        host.data.path().join(COMPOSE_FILES_DIR),
        host.executor.compose_files_dir(PROJECT),
    ] {
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
    }
}

#[tokio::test]
async fn mounting_the_whole_checkout_leaves_out_git_and_temps_files() {
    let host = Host::new();
    let (model, _) = host
        .deploy(
            &volumes(&[".:/app"]),
            &[
                (".git/config", "credentials"),
                (".env.temps", "SECRET=1"),
                ("docker-compose.temps-env.yml", "services: {}"),
                (".temps-compose-sources-x/a", "x"),
                ("docker-compose.yml", "services: {}"),
                ("src/.git", "gitdir: elsewhere"),
                ("src/main", "v1"),
            ],
        )
        .await;
    let app = source(&model, 0);
    let mut names: Vec<_> = fs::read_dir(&app)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, vec!["docker-compose.yml", "src"]);
    assert_eq!(read(app.join("src/main")), "v1");
}

// --- Confinement -----------------------------------------------------------

#[tokio::test]
async fn a_source_that_leaves_the_checkout_is_refused() {
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("host-file"), "host").unwrap();
    for entry in ["./link:/a", "./link:/a:ro", "./link/host-file:/a:ro"] {
        let host = Host::new();
        let checkout = Host::checkout(&[("README", "x")]);
        symlink(outside.path(), checkout.path().join("link")).unwrap();

        let error = host
            .prepare(&volumes(&[entry]), checkout.path())
            .await
            .unwrap_err();

        assert!(
            matches!(error, ComposeError::SecurityPolicyViolation { .. }),
            "{error}"
        );
        assert!(!host.data.path().join(COMPOSE_FILES_DIR).exists());
    }
    for section in ["configs", "secrets"] {
        let host = Host::new();
        let checkout = Host::checkout(&[("README", "x")]);
        symlink(
            outside.path().join("host-file"),
            checkout.path().join("link"),
        )
        .unwrap();
        let compose = format!("services: {{}}\n{section}:\n  c:\n    file: ./link\n");
        let error = host.prepare(&compose, checkout.path()).await.unwrap_err();
        assert!(
            matches!(error, ComposeError::SecurityPolicyViolation { .. }),
            "{error}"
        );
    }
}

/// Links inside a mounted directory are resolved by the container, so the host
/// never reads what they point to.
#[tokio::test]
async fn links_inside_a_source_are_copied_as_links() {
    let host = Host::new();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("host-file"), "host").unwrap();
    for (entry, dir) in [("./a:/a:ro", "a"), ("./b:/b", "b")] {
        let checkout = Host::checkout(&[("a/x", "v1"), ("b/x", "v1")]);
        symlink(
            outside.path().join("host-file"),
            checkout.path().join(dir).join("link"),
        )
        .unwrap();
        let (model, _, generation) = host
            .prepare(&volumes(&[entry]), checkout.path())
            .await
            .unwrap();
        host.executor
            .apply_bind_seeds(PROJECT, &generation)
            .await
            .unwrap();
        let link = source(&model, 0).join("link");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    }
}

/// A container owns everything in its volume, so it can leave a link to a host
/// path where Temps is about to write.
#[tokio::test]
async fn a_link_left_by_a_container_is_never_followed() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host
        .deploy(&compose, &[("data/sub/a", "v1"), ("data/b", "v1")])
        .await;
    let data = source(&model, 0);
    let victim = tempfile::tempdir().unwrap();
    fs::write(victim.path().join("a"), "host").unwrap();
    fs::remove_dir_all(data.join("sub")).unwrap();
    symlink(victim.path(), data.join("sub")).unwrap();
    fs::remove_file(data.join("b")).unwrap();
    symlink(victim.path().join("a"), data.join("b")).unwrap();

    let (_, warnings) = host
        .deploy(
            &compose,
            &[
                ("data/sub/a", "v2"),
                ("data/sub/new", "v2"),
                ("data/b", "v2"),
            ],
        )
        .await;

    assert_eq!(read(victim.path().join("a")), "host");
    assert!(!victim.path().join("new").exists());
    assert_eq!(fs::read_dir(victim.path()).unwrap().count(), 1);
    assert!(warnings[0].contains("sub"), "{warnings:?}");
}

/// Sources inside one another never share storage: Docker follows a link a
/// container left in place of another service's mount source.
#[tokio::test]
async fn nested_sources_have_separate_storage_and_say_so() {
    let host = Host::new();
    let compose = "services:\n  app:\n    image: alpine\n    volumes:\n      - ./public:/public\n  web:\n    image: alpine\n    volumes:\n      - ./public/uploads:/uploads\n";
    let (model, warnings) = host.deploy(compose, &[("public/uploads/a", "v1")]).await;
    let outer = source(&model, 0);
    let inner = model["services"]["web"]["volumes"][0].as_str().unwrap();
    assert!(!inner.starts_with(&*outer.to_string_lossy()));
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("./public/uploads")),
        "{warnings:?}"
    );

    // Nor does one service see its own writes at the outer path.
    let host = Host::new();
    let (_, warnings) = host
        .deploy(
            &volumes(&["./public:/public", "./public/uploads:/uploads"]),
            &[("public/uploads/a", "v1")],
        )
        .await;
    assert_eq!(warnings.len(), 1, "{warnings:?}");

    // Mounting the inner path over its place in the outer one hides that copy.
    let host = Host::new();
    let (_, warnings) = host
        .deploy(
            &volumes(&[".:/app", "./data:/app/data"]),
            &[("data/a", "v1")],
        )
        .await;
    assert_eq!(warnings, Vec::<String>::new());
}

#[tokio::test]
async fn host_paths_an_administrator_allowed_are_left_alone() {
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let checkout = Host::checkout(&[("deploy/docker-compose.yml", ""), ("config/a", "v1")]);
    symlink(outside.path(), checkout.path().join("link")).unwrap();
    let executor = ComposeExecutor {
        data_dir: data.path().to_path_buf(),
        ..executor_with_checks_disabled(&[
            ComposeSecurityCheck::BindMounts,
            ComposeSecurityCheck::VolumeHostPaths,
        ])
    };
    let compose = "services:\n  app:\n    image: alpine\n    volumes:\n      - /srv/data:/a\n      - ../link:/b\n      - ../config:/c:ro\n      - named:/d\nvolumes:\n  named:\n    driver_opts:\n      type: none\n      o: bind\n      device: ../config\n";
    let mut request = Host::request(compose, checkout.path());
    request.compose_path = Some("deploy/docker-compose.yml".to_string());

    let (content, _) = executor
        .move_bind_sources_out_of_checkout(
            checkout.path(),
            "deploy/docker-compose.yml",
            &request,
            compose,
            "deployment-1-a",
        )
        .await
        .unwrap();
    executor
        .apply_bind_seeds(PROJECT, "deployment-1-a")
        .await
        .unwrap();

    let model: YamlValue = yaml_serde::from_str(&content).unwrap();
    let entry = |index: usize| model["services"]["app"]["volumes"][index].as_str().unwrap();
    assert_eq!(entry(0), "/srv/data:/a");
    assert_eq!(entry(1), "../link:/b");
    assert_eq!(entry(3), "named:/d");
    // Inside the checkout, although outside the Compose file's directory: it
    // would vanish with the checkout, so it is moved like any other. The named
    // volume can write to it, so both use its persistent storage.
    let device = model["volumes"]["named"]["driver_opts"]["device"]
        .as_str()
        .unwrap();
    assert!(Path::new(device).starts_with(executor.binds_dir(PROJECT)));
    assert_eq!(entry(2), format!("{device}:/c:ro"));
    assert_eq!(read(Path::new(device).join("a")), "v1");
}

// --- Limits ----------------------------------------------------------------

#[test]
fn copies_are_bounded() {
    let checkout = Host::checkout(&[("data/a", "0123456789"), ("data/b", "0123456789")]);
    let to = tempfile::tempdir().unwrap();
    for (bytes, entries, expected) in [(15, 100, "MiB"), (1000, 2, "more than 2 files")] {
        let error = copy_checkout_content(
            checkout.path(),
            &checkout.path().join("data"),
            &to.path().join(format!("{bytes}")),
            "volume './data' of service 'app'",
            &mut CaptureBudget::new(bytes, entries),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(expected), "{error}");
        assert!(error.contains("./data"), "{error}");
    }
    let mut budget = CaptureBudget::new(1000, 100);
    let data = checkout.path().join("data");
    assert_eq!(
        measure_checkout_content(checkout.path(), &data, "label", &mut budget).unwrap(),
        20
    );
    assert!(measure_checkout_content(
        checkout.path(),
        &data,
        "label",
        &mut CaptureBudget::new(15, 100)
    )
    .is_err());
    let mib = 1024 * 1024;
    assert!(check_free_space(to.path(), mib, 65 * mib).is_ok());
    assert!(check_free_space(to.path(), mib, 65 * mib - 1).is_err());
    assert!(require_free_space(&to.path().join("absent/dir"), 0).is_ok());
    let error = require_free_space(&to.path().join("absent/dir"), u64::MAX / 2)
        .unwrap_err()
        .to_string();
    assert!(error.contains("disk space"), "{error}");
}

#[tokio::test]
async fn special_files_refuse_the_deployment_before_anything_is_replaced() {
    let host = Host::new();
    let checkout = Host::checkout(&[("data/a", "v1")]);
    nix::unistd::mkfifo(
        &checkout.path().join("data/pipe"),
        nix::sys::stat::Mode::S_IRWXU,
    )
    .unwrap();
    let error = host
        .prepare(&volumes(&["./data:/data"]), checkout.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("data/pipe"), "{error}");
    assert!(!host.binds().exists());
    assert!(!host
        .executor
        .file_generation_dir(PROJECT, "deployment-1-a")
        .exists());
}

// --- Stacks from before volumes moved out of the checkout --------------------

#[test]
fn only_paths_in_a_checkout_count_as_previous() {
    for path in [
        "/tmp/temps-deployments/deployment-1-x/repository/data",
        "/srv/temps/deployment-scratch/deployment-1-x/repository/data",
        "/srv/temps/compose-stacks/temps-1-2/deployment-1-a/source/data",
        "/tmp/uploaded-source-web-1234/data",
    ] {
        assert!(is_checkout_path(Path::new(path)), "{path}");
    }
    for path in [
        "/srv/temps/compose/temps-1-2/binds/data-0123",
        "/srv/temps/compose-files/temps-1-2/deployment-1-a/files/config-0123",
        "/srv/data",
        "/var/run/docker.sock",
    ] {
        assert!(!is_checkout_path(Path::new(path)), "{path}");
    }
}

/// What an earlier version left in a checkout, below a directory Temps checks
/// source out to.
fn previous_checkout(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir
        .path()
        .join("deployment-scratch/deployment-1/repository");
    for (path, content) in files {
        let path = checkout.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    (dir, checkout)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A container created after everything written so far, and before anything
/// written from now on.
fn created_now() -> i64 {
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    now()
}

fn seed_from(previous: &Path, created: i64) -> Seed {
    let previous = serde_json::from_value(serde_json::json!({
        "path": previous,
        "created": created,
    }))
    .unwrap();
    Seed {
        written: "./data".to_string(),
        storage: "data-0123".to_string(),
        read_only: false,
        previous: Some(previous),
    }
}

fn set_modified(path: PathBuf, seconds: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
        .unwrap();
}

/// What the running stack's checkout still holds is carried over: everything
/// the application wrote, and nothing it merely got from the repository.
#[test]
fn data_left_in_a_previous_checkout_is_copied_and_never_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (_old, old) = previous_checkout(&[
        ("data/seed", "v1"),
        ("data/edited", "v1"),
        ("data/restored", "v1"),
        ("data/current", "v1"),
        ("data/same", "v2"),
    ]);
    let created = created_now();
    for (name, content) in [
        ("database", "rows"),
        ("edited", "app"),
        ("restored", "backup"),
        (".env.temps", "the application's own file"),
    ] {
        fs::write(old.join("data").join(name), content).unwrap();
    }
    fs::create_dir(old.join("data/sub")).unwrap();
    fs::write(old.join("data/sub/upload"), "file").unwrap();
    fs::write(old.join("data/same"), "v2").unwrap();
    // A restored backup keeps its old modification time.
    set_modified(old.join("data/restored"), 1_000);
    symlink("database", old.join("data/link")).unwrap();
    fs::remove_file(old.join("data/current")).unwrap();
    symlink("database", old.join("data/current")).unwrap();
    let staged = Host::checkout(&[
        ("data-0123/seed", "v2"),
        ("data-0123/edited", "v2"),
        ("data-0123/restored", "v2"),
        ("data-0123/current", "v2"),
        ("data-0123/same", "v2"),
        ("data-0123/new", "v2"),
    ]);
    let binds = dir.path().join("binds");
    let records = dir.path().join("records");
    let seed = seed_from(&old.join("data"), created);
    let apply = || {
        apply_seed(
            &binds,
            &records,
            staged.path(),
            &seed,
            &mut CaptureBudget::for_previous_copy(),
        )
        .unwrap()
    };

    let warnings = apply();

    let data = binds.join("data-0123");
    assert_eq!(read(data.join("database")), "rows");
    assert_eq!(read(data.join("sub/upload")), "file");
    assert_eq!(read(data.join("edited")), "app");
    assert_eq!(read(data.join("restored")), "backup");
    assert_eq!(read(data.join("seed")), "v2");
    assert_eq!(read(data.join("new")), "v2");
    assert_eq!(read(data.join(".env.temps")), "the application's own file");
    for link in ["link", "current"] {
        assert_eq!(
            fs::read_link(data.join(link)).unwrap(),
            Path::new("database")
        );
    }
    for name in ["edited", "restored", "current"] {
        assert!(warnings[0].contains(name), "{warnings:?}");
    }
    assert_eq!(read(old.join("data/database")), "rows");
    assert_eq!(read(old.join("data/seed")), "v1");

    // What is the repository's keeps following it.
    for name in ["same", "seed"] {
        fs::write(staged.path().join("data-0123").join(name), "v3").unwrap();
    }
    apply();
    assert_eq!(read(data.join("same")), "v3");
    assert_eq!(read(data.join("seed")), "v3");
}

/// A container that mounted the whole checkout can put a link to a host
/// directory above another service's volume.
#[test]
fn links_on_the_way_to_previous_data_are_never_followed() {
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(outside.path().join("app/data")).unwrap();
    fs::write(outside.path().join("app/data/host"), "host").unwrap();
    for (link, volume) in [("config", "config/app/data"), ("data", "data")] {
        let (_old, old) = previous_checkout(&[("README", "x")]);
        symlink(outside.path(), old.join(link)).unwrap();
        let previous = seed_from(&old.join(volume), 0).previous.unwrap();

        // Not mistaken for lost: the operator decides.
        assert!(previous.is_on_disk());
        let error = previous
            .check_readable(
                "./volume",
                Path::new("/srv/binds/data-0123"),
                false,
                &mut CaptureBudget::for_previous_stack(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("./volume"), "{error}");
    }
    // Nor is what cannot be reached.
    if !nix::unistd::Uid::effective().is_root() {
        let (_old, old) = previous_checkout(&[("config/app/data/database", "rows")]);
        let previous = seed_from(&old.join("config/app/data"), 0).previous.unwrap();
        fs::set_permissions(old.join("config"), fs::Permissions::from_mode(0o000)).unwrap();
        let on_disk = previous.is_on_disk();
        let readable = previous.check_readable(
            "./volume",
            Path::new("/srv/binds/data-0123"),
            false,
            &mut CaptureBudget::for_previous_stack(),
        );
        fs::set_permissions(old.join("config"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(on_disk);
        assert!(readable.is_err());
    }
    let (_old, old) = previous_checkout(&[("README", "x")]);
    let gone = seed_from(&old.join("data"), 0).previous.unwrap();
    assert!(!gone.is_on_disk());
}

/// The candidate is refused while the running stack still serves, rather than
/// started without data that is right there.
#[test]
fn previous_data_that_cannot_be_copied_refuses_the_deployment() {
    let (_old, old) = previous_checkout(&[("data/database", "0123456789")]);
    let seed = seed_from(&old.join("data"), 0);
    let previous = seed.previous.unwrap();
    let error = previous
        .check_readable(
            "./data",
            Path::new("/srv/binds/data-0123"),
            false,
            &mut CaptureBudget::new(5, 100),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("./data"), "{error}");
    assert!(error.contains("/srv/binds/data-0123"), "{error}");

    if !nix::unistd::Uid::effective().is_root() {
        fs::set_permissions(old.join("data/database"), fs::Permissions::from_mode(0o000)).unwrap();
        let error = previous
            .check_readable(
                "./data",
                Path::new("/srv/binds/data-0123"),
                false,
                &mut CaptureBudget::for_previous_stack(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("database"), "{error}");
    }
    assert!(
        previous
            .check_readable(
                "./data",
                Path::new("/srv/binds/data-0123"),
                false,
                &mut CaptureBudget::new(u64::MAX, 100),
            )
            .is_ok()
            == nix::unistd::Uid::effective().is_root()
    );
}

/// An interrupted first write is recognized as Temps' own on the next attempt.
#[test]
fn an_interrupted_first_write_is_completed() {
    let dir = tempfile::tempdir().unwrap();
    let staged = Host::checkout(&[("data-0123/a", "v1"), ("data-0123/b", "v1")]);
    let binds = dir.path().join("binds");
    let records = dir.path().join("records");
    let seed = Seed {
        written: "./data".to_string(),
        storage: "data-0123".to_string(),
        read_only: false,
        previous: None,
    };
    fs::create_dir_all(binds.join("data-0123")).unwrap();
    fs::create_dir_all(&records).unwrap();
    fs::write(binds.join("data-0123/a"), "v1").unwrap();
    fs::write(records.join("data-0123.json"), "{}").unwrap();
    intend(&records, "data-0123", "a", &binds.join("data-0123/a"), "v1");

    let warnings = apply_seed(
        &binds,
        &records,
        staged.path(),
        &seed,
        &mut CaptureBudget::for_previous_copy(),
    )
    .unwrap();

    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(read(binds.join("data-0123/b")), "v1");
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(records.join("data-0123.json")).unwrap()).unwrap();
    assert_eq!(record["files"].as_object().unwrap().len(), 2, "{record}");
    let decide = || {
        disposition(&binds, &records, "data-0123", true, true, false, "volume")
            .unwrap()
            .0
    };
    // The running deployment can still write to it.
    assert_eq!(decide(), Disposition::Seeded);
    let read_only = Seed {
        read_only: true,
        ..seed
    };
    apply_seed(
        &binds,
        &records,
        staged.path(),
        &read_only,
        &mut CaptureBudget::for_previous_copy(),
    )
    .unwrap();
    assert_eq!(decide(), Disposition::Generation);
    // The application deleted a file before its volume became read-only.
    fs::remove_file(binds.join("data-0123/a")).unwrap();
    assert_eq!(decide(), Disposition::Seeded);
}

/// The process can die after the previous stack stopped. Its containers are
/// gone by then, so the retry learns from the record where their files are, and
/// never takes half a copy for the whole.
#[tokio::test]
async fn an_interrupted_copy_of_previous_data_starts_over() {
    let host = Host::new();
    let (_old, old) = previous_checkout(&[("data/a", "app"), ("data/b", "app")]);
    let seed = seed_from(&old.join("data"), 0);
    let name = ComposeExecutor::stable_bind_name("data");
    let records = host.executor.bind_records_dir(PROJECT);
    write_pending(&records, &name, &seed.previous.unwrap()).unwrap();
    let partial = host.binds().join(format!("{name}.incomplete"));
    fs::create_dir_all(&partial).unwrap();
    fs::write(partial.join("a"), "ap").unwrap();

    let (model, warnings) = host
        .deploy(&volumes(&["./data:/data"]), &[("data/a", "v2")])
        .await;

    let data = source(&model, 0);
    assert_eq!(read(data.join("a")), "app");
    assert_eq!(read(data.join("b")), "app");
    assert!(!partial.exists());
    assert!(warnings[0].contains("original"), "{warnings:?}");
    assert!(read_pending(&records, &name).unwrap().is_none());

    // Copied once: what the application removes afterwards stays removed.
    fs::remove_file(data.join("b")).unwrap();
    host.deploy(&volumes(&["./data:/data"]), &[("data/a", "v3")])
        .await;
    assert!(!data.join("b").exists());
    assert_eq!(read(old.join("data/b")), "app");
}

/// SQLite keeps recent writes in the journal, so the database file itself can
/// look unchanged since the container started.
#[tokio::test]
async fn a_previous_database_is_copied_together_with_its_journal() {
    let host = Host::new();
    let (_old, old) = previous_checkout(&[("data/app.db", "old"), ("data/other", "old")]);
    let created = created_now();
    fs::write(old.join("data/app.db-wal"), "pending").unwrap();
    let name = ComposeExecutor::stable_bind_name("data");
    let records = host.executor.bind_records_dir(PROJECT);
    let seed = seed_from(&old.join("data"), created);
    write_pending(&records, &name, &seed.previous.unwrap()).unwrap();

    let (model, _) = host
        .deploy(
            &volumes(&["./data:/data"]),
            &[("data/app.db", "repository"), ("data/other", "repository")],
        )
        .await;

    let data = source(&model, 0);
    assert_eq!(read(data.join("app.db")), "old");
    assert_eq!(read(data.join("app.db-wal")), "pending");
    assert_eq!(read(data.join("other")), "repository");
}

#[tokio::test]
async fn previous_data_of_a_path_that_left_the_repository_is_copied() {
    let host = Host::new();
    let (_old, old) = previous_checkout(&[("data/database", "rows"), ("app.db", "rows")]);
    let records = host.executor.bind_records_dir(PROJECT);
    for source in ["data", "app.db"] {
        // Nothing here is newer than the container.
        let seed = seed_from(&old.join(source), i64::MAX);
        let name = ComposeExecutor::stable_bind_name(source);
        write_pending(&records, &name, &seed.previous.unwrap()).unwrap();
    }
    let compose = volumes(&["./data:/data", "./app.db:/app.db"]);

    for _ in 0..2 {
        let (model, _) = host.deploy(&compose, &[("README", "x")]).await;
        assert_eq!(read(source(&model, 0).join("database")), "rows");
        assert_eq!(read(source(&model, 1)), "rows");
    }
    assert_eq!(read(old.join("data/database")), "rows");

    // Like any storage from before the path was in the repository.
    let (model, warnings) = host.deploy(&compose, &[("data/database", "v1")]).await;
    assert_eq!(read(source(&model, 0).join("database")), "rows");
    assert!(warnings[0].contains("./data"), "{warnings:?}");
}

/// Files are replaced before the record says so. A process that dies in
/// between must not turn repository files into the application's.
#[tokio::test]
async fn files_follow_the_repository_after_an_interrupted_update() {
    for (next, expected) in [("v3", "v3"), ("v2", "v2"), ("v1", "v1")] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
        let file = source(&model, 0).join("a");
        replace(&file, "v2");
        intend_data(&host, "a", &file, "v2");

        let (_, warnings) = host.deploy(&compose, &[("data/a", next)]).await;

        assert_eq!(read(file.clone()), expected);
        assert_eq!(warnings, Vec::<String>::new());
        // What the application changes afterwards is its own again.
        fs::write(&file, "app").unwrap();
        host.deploy(&compose, &[("data/a", "v4")]).await;
        assert_eq!(read(file), "app");
    }
}

fn digest(content: &str) -> String {
    let digest: String = sha2::Sha256::digest(content.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("file:{digest}")
}

/// Note that `content` was about to be moved to `path` as the file `as_file`
/// is, as a process does before it moves it.
fn intend(records: &Path, storage: &str, path: &str, as_file: &Path, content: &str) {
    use std::io::Write;
    let intent = serde_json::json!({
        "path": path,
        "inode": fs::symlink_metadata(as_file).unwrap().ino(),
        "written": { "content": digest(content), "mode": 0o644 },
    });
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(records.join(format!("{storage}.writing.jsonl")))
        .unwrap();
    writeln!(file, "{intent}").unwrap();
}

fn intend_data(host: &Host, path: &str, as_file: &Path, content: &str) {
    let name = ComposeExecutor::stable_bind_name("data");
    let records = host.executor.bind_records_dir(PROJECT);
    intend(&records, &name, path, as_file, content);
}

/// Move a new file into place, as Temps does.
fn replace(file: &Path, content: &str) {
    let temporary = file.with_extension("new");
    fs::write(&temporary, content).unwrap();
    fs::rename(temporary, file).unwrap();
}

/// What makes that possible is saved before a file is put in place.
#[test]
fn a_file_is_noted_before_it_is_put_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let staged = Host::checkout(&[("a", "v2")]);
    fs::write(dir.path().join("a"), "v1").unwrap();
    let target = Dir::open(dir.path()).unwrap();
    let write = |before_move: &mut dyn FnMut(u64) -> std::io::Result<()>| {
        let metadata = fs::symlink_metadata(staged.path().join("a")).unwrap();
        let written = staged_content(&staged.path().join("a"), &metadata).unwrap();
        let name = std::ffi::OsStr::new("a");
        let staged = staged.path().join("a");
        write_leaf(&target, name, &staged, &written, None, before_move)
    };
    let mut noted = 0;
    let failed = write(&mut |inode| {
        noted = inode;
        Err(std::io::Error::other("not noted"))
    });
    assert!(failed.is_err());
    assert_ne!(noted, 0);
    assert_eq!(read(dir.path().join("a")), "v1");
    // Nor is what was prepared left there.
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    write(&mut |inode| {
        assert_eq!(read(dir.path().join("a")), "v1");
        noted = inode;
        Ok(())
    })
    .unwrap();
    assert_eq!(read(dir.path().join("a")), "v2");
    assert_eq!(fs::metadata(dir.path().join("a")).unwrap().ino(), noted);
}

/// The record says it once everything is in place.
#[tokio::test]
async fn notes_are_kept_only_while_they_are_needed() {
    let host = Host::new();
    let name = ComposeExecutor::stable_bind_name("data");
    let records = host.executor.bind_records_dir(PROJECT);
    host.deploy(&volumes(&["./data:/data"]), &[("data/a", "v1")])
        .await;
    assert!(records.join(format!("{name}.json")).exists());
    assert!(!records.join(format!("{name}.writing.jsonl")).exists());
}

/// Neither a file that was not reached nor one the application wrote is
/// Temps' own, even with exactly the content that was being written.
#[tokio::test]
async fn an_interrupted_update_claims_nothing_it_did_not_write() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host
        .deploy(&compose, &[("data/a", "v1"), ("data/b", "v1")])
        .await;
    let data = source(&model, 0);
    for file in ["a", "b"] {
        replace(&data.join(file), "v2");
    }
    // Deploying v2 was interrupted before it moved its "a" into place, and
    // before it got to "b".
    fs::write(data.join("prepared"), "v2").unwrap();
    intend_data(&host, "a", &data.join("prepared"), "v2");

    let (_, warnings) = host
        .deploy(&compose, &[("data/a", "v3"), ("data/b", "v3")])
        .await;

    assert_eq!(read(data.join("a")), "v2");
    assert_eq!(read(data.join("b")), "v2");
    assert!(warnings[0].contains("a, b"), "{warnings:?}");
}

/// Half a line, from a process that died while writing it, says nothing.
#[tokio::test]
async fn a_torn_note_is_ignored() {
    use std::io::Write;
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
    let file = source(&model, 0).join("a");
    replace(&file, "v2");
    intend_data(&host, "a", &file, "v2");
    let name = ComposeExecutor::stable_bind_name("data");
    let records = host.executor.bind_records_dir(PROJECT);
    fs::OpenOptions::new()
        .append(true)
        .open(records.join(format!("{name}.writing.jsonl")))
        .unwrap()
        .write_all(b"{\"path\":\"a\",\"ino")
        .unwrap();
    host.deploy(&compose, &[("data/a", "v3")]).await;
    assert_eq!(read(file), "v3");
}

/// A directory closed to Temps for one deployment does not make what an
/// interrupted one wrote there the application's.
#[tokio::test]
async fn an_interrupted_update_is_remembered_while_it_cannot_be_completed() {
    if nix::unistd::Uid::effective().is_root() {
        return;
    }
    for mode in [0o500, 0o000] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/sub/a", "v1")]).await;
        let sub = source(&model, 0).join("sub");
        replace(&sub.join("a"), "v2");
        intend_data(&host, "sub/a", &sub.join("a"), "v2");

        fs::set_permissions(&sub, fs::Permissions::from_mode(mode)).unwrap();
        let (_, warnings) = host.deploy(&compose, &[("data/sub/a", "v3")]).await;
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(read(sub.join("a")), "v2");
        assert!(warnings[0].contains("not updated"), "{warnings:?}");

        host.deploy(&compose, &[("data/sub/a", "v4")]).await;
        assert_eq!(read(sub.join("a")), "v4", "{mode:o}");
    }
}

/// The volume became read-only, and the deployment was interrupted after it
/// stopped the containers that say where the data is.
#[tokio::test]
async fn data_still_to_be_copied_is_not_replaced_by_a_read_only_copy() {
    let host = Host::new();
    let (_old, old) = previous_checkout(&[("data/database", "rows"), ("data/seed", "v1")]);
    let created = created_now();
    let name = ComposeExecutor::stable_bind_name("data");
    let records = host.executor.bind_records_dir(PROJECT);
    let pending = seed_from(&old.join("data"), created).previous.unwrap();
    write_pending(&records, &name, &pending).unwrap();
    let compose = volumes(&["./data:/data:ro"]);

    for version in ["v2", "v3"] {
        let (model, _) = host.deploy(&compose, &[("data/seed", version)]).await;
        assert_eq!(read(source(&model, 0).join("database")), "rows");
        assert_eq!(read(source(&model, 0).join("seed")), version);
        assert!(read_pending(&records, &name).unwrap().is_none());
    }

    // Nothing is left to copy.
    let host = Host::new();
    let records = host.executor.bind_records_dir(PROJECT);
    write_pending(&records, &name, &pending).unwrap();
    fs::remove_dir_all(&old).unwrap();
    let (model, _) = host.deploy(&compose, &[("data/seed", "v2")]).await;
    assert!(source(&model, 0).starts_with(host.data.path().join(COMPOSE_FILES_DIR)));
}

#[test]
fn a_previous_copy_that_grew_too_large_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (_old, old) = previous_checkout(&[("data/a", "0123456789"), ("data/b", "0123456789")]);
    let staged = Host::checkout(&[("data-0123/c", "v1")]);
    let binds = dir.path().join("binds");

    let error = apply_seed(
        &binds,
        &dir.path().join("records"),
        staged.path(),
        &seed_from(&old.join("data"), 0),
        &mut CaptureBudget::new(15, 100),
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("MiB"), "{error}");
    assert!(!binds.join("data-0123").exists());
    assert_eq!(read(old.join("data/b")), "0123456789");
}

/// Space is measured before anything is copied, so a deployment that does not
/// fit leaves no partial copy behind.
#[tokio::test]
async fn too_much_content_is_refused_before_anything_is_copied() {
    let host = Host::new();
    for mount in ["./data:/data", "./data:/data:ro"] {
        let checkout = Host::checkout(&[("data/a", "v1")]);
        let large = fs::File::create(checkout.path().join("data/large")).unwrap();
        large.set_len(2 * 1024 * 1024 * 1024).unwrap();
        let error = host
            .prepare(&volumes(&[mount]), checkout.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("1024 MiB"), "{error}");
        assert_eq!(
            fs::read_dir(host.executor.compose_files_dir(PROJECT))
                .unwrap()
                .count(),
            0
        );
        assert!(!host.binds().exists());
    }
}

/// The application keeps writing while images are built and pulled.
#[tokio::test]
async fn the_limits_are_checked_again_before_the_previous_stack_stops() {
    let host = Host::new();
    let (_old, old) = previous_checkout(&[("data/a", "app")]);
    let name = ComposeExecutor::stable_bind_name("data");
    let seed = seed_from(&old.join("data"), 0);
    let records = host.executor.bind_records_dir(PROJECT);
    write_pending(&records, &name, &seed.previous.unwrap()).unwrap();
    let compose = volumes(&["./data:/data"]);
    let checkout = Host::checkout(&[("data/b", "12345678")]);
    let (_, _, generation) = host.prepare(&compose, checkout.path()).await.unwrap();
    let recheck = || host.executor.recheck_bind_seeds(PROJECT, &generation);
    recheck().await.unwrap();

    let grown = fs::File::create(old.join("data/grown")).unwrap();
    // Sparse: past every limit without using the space.
    grown.set_len(12 * 1024 * 1024 * 1024).unwrap();

    let error = recheck().await.unwrap_err().to_string();
    assert!(error.contains("MiB"), "{error}");
    // Nor is it copied when the application grew it after that.
    let error = host
        .executor
        .apply_bind_seeds(PROJECT, &generation)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("MiB"), "{error}");
    assert!(!host.binds().join(&name).exists());

    // What the retry needs is still there.
    fs::remove_file(old.join("data/grown")).unwrap();
    assert!(read_pending(&records, &name).unwrap().is_some());
    assert_eq!(
        measure_seeds(
            &host.binds(),
            &host
                .executor
                .file_generation_dir(PROJECT, &generation)
                .join("seeds"),
            &[Seed {
                storage: name.clone(),
                ..seed_from(&old.join("data"), 0)
            }],
            &mut CaptureBudget::for_previous_stack(),
        )
        .unwrap(),
        // "app" and the staged "12345678".
        11
    );
}

/// Names that are valid, although a journal's next to them could not be.
#[tokio::test]
async fn a_file_with_the_longest_possible_name_is_not_refused() {
    let host = Host::new();
    let name = "n".repeat(250);
    let path = format!("data/{name}");
    let compose = volumes(&["./data:/data"]);
    host.deploy(&compose, &[(&path, "v1")]).await;
    let (model, _) = host.deploy(&compose, &[(&path, "v2")]).await;
    assert_eq!(read(source(&model, 0).join(&name)), "v2");
}

/// What cannot be copied is found before anything else is.
#[test]
fn unsupported_entries_are_refused_while_measuring() {
    let measure = |checkout: &Path| {
        measure_checkout_content(
            checkout,
            &checkout.join("data"),
            "volume './data'",
            &mut CaptureBudget::for_checkout(),
        )
    };
    let checkout = Host::checkout(&[("data/a", "12345")]);
    symlink("missing", checkout.path().join("data/link")).unwrap();
    assert_eq!(measure(checkout.path()).unwrap(), 5);
    nix::unistd::mkfifo(
        &checkout.path().join("data/pipe"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    let error = measure(checkout.path()).unwrap_err().to_string();
    assert!(error.contains("data/pipe"), "{error}");

    // Only some filesystems can hold such a name.
    let checkout = Host::checkout(&[("data/a", "12345")]);
    let name = std::os::unix::ffi::OsStrExt::from_bytes(b"bad-\xff");
    let name: &std::ffi::OsStr = name;
    if fs::write(checkout.path().join("data").join(name), "x").is_ok() {
        let error = measure(checkout.path()).unwrap_err().to_string();
        assert!(error.contains("UTF-8"), "{error}");
    }
}

/// The limit is on what the stack mounts, and is the same both times.
#[test]
fn staged_content_is_measured_like_the_checkout_it_came_from() {
    let dir = tempfile::tempdir().unwrap();
    let staged = Host::checkout(&[("data-0123/a", "12345")]);
    let seed = Seed {
        previous: None,
        ..seed_from(&dir.path().join("data"), 0)
    };
    let mut budget = CaptureBudget::new(u64::MAX, 2);
    measure_checkout_content(
        staged.path(),
        &staged.path().join("data-0123"),
        "volume './data'",
        &mut budget,
    )
    .unwrap();
    let mut budget = CaptureBudget::new(u64::MAX, 2);
    assert_eq!(
        measure_staged(staged.path(), &[seed], &mut budget).unwrap(),
        5
    );
}

/// The repository's `.git` is not copied, so it counts toward no limit.
#[test]
fn a_previous_checkout_is_measured_without_what_is_not_copied() {
    let (_old, old) = previous_checkout(&[
        (".git/objects/pack", "0123456789"),
        ("data/.git/app", "01234"),
    ]);
    let previous = seed_from(&old, 0).previous.unwrap();
    let check = |is_root: bool, bytes: u64| {
        previous.check_readable(
            ".",
            Path::new("/srv/binds/data-0123"),
            is_root,
            &mut CaptureBudget::new(bytes, 100),
        )
    };
    assert!(check(true, 5).is_ok());
    assert!(check(true, 4).is_err());
    assert!(check(false, 14).is_err());
    assert!(check(false, 15).is_ok());
}

/// What the running stack writes until it stops is never left behind in the
/// storage of a volume that became read-only, whichever deployment last made
/// it writable.
#[tokio::test]
async fn storage_mounted_writable_again_is_not_taken_for_read_only() {
    let writable = volumes(&["./data:/data"]);
    let read_only = volumes(&["./data:/data:ro"]);
    let name = ComposeExecutor::stable_bind_name("data");
    // Without its repository content, or from a stack without a repository,
    // which has no plan to apply.
    for has_checkout in [true, false] {
        let host = Host::new();
        host.deploy(&writable, &[("data/seed", "v1")]).await;
        for _ in 0..2 {
            host.deploy(&read_only, &[("data/seed", "v1")]).await;
        }
        if has_checkout {
            host.deploy(&writable, &[("README", "x")]).await;
        } else {
            host.executor
                .apply_bind_seeds(PROJECT, "deployment-9-inline")
                .await
                .unwrap();
        }

        let checkout = Host::checkout(&[("data/seed", "v1")]);
        let (model, _, generation) = host.prepare(&read_only, checkout.path()).await.unwrap();
        fs::write(host.binds().join(&name).join("late"), "rows").unwrap();
        host.executor
            .apply_bind_seeds(PROJECT, &generation)
            .await
            .unwrap();

        assert_eq!(read(source(&model, 0).join("late")), "rows");
    }
}

/// A read-only deployment while the repository lacks the path lets nothing
/// write to its storage either.
#[tokio::test]
async fn storage_mounted_read_only_without_its_content_becomes_exact_again() {
    let host = Host::new();
    let read_only = volumes(&["./data:/data:ro"]);
    host.deploy(&volumes(&["./data:/data"]), &[("data/seed", "v1")])
        .await;
    host.deploy(&read_only, &[("README", "x")]).await;
    let (model, _) = host.deploy(&read_only, &[("data/seed", "v2")]).await;
    assert!(source(&model, 0).starts_with(host.data.path().join(COMPOSE_FILES_DIR)));
    assert_eq!(read(source(&model, 0).join("seed")), "v2");
}
