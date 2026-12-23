// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for [`super`] that need no Docker daemon.

use super::capture::{
    check_free_space, copy_checkout_content, measure_checkout_content, on_one_filesystem,
    require_free_space, CaptureBudget,
};
use super::fingerprint::{self, Limit, Sync};
use super::previous::{describe_within, is_checkout_path};
use super::storage::Step;
use super::*;
use crate::compose::test_support::{disabled_executor, executor_with_checks_disabled};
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
        self.prepare_file("docker-compose.yml", compose, checkout)
            .await
    }

    async fn prepare_file(
        &self,
        compose_file: &str,
        compose: &str,
        checkout: &Path,
    ) -> Result<(YamlValue, Vec<String>, String), ComposeError> {
        self.deployments.set(self.deployments.get() + 1);
        let generation = format!("deployment-{}-a", self.deployments.get());
        let (content, warnings) = self
            .executor
            .move_bind_sources_out_of_checkout(
                checkout,
                compose_file,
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

    /// The same for a Compose file in a directory of the repository.
    async fn deploy_file(
        &self,
        compose_file: &str,
        compose: &str,
        files: &[(&str, &str)],
    ) -> (YamlValue, Vec<String>) {
        let checkout = Self::checkout(files);
        let directory = checkout.path().join(compose_file);
        fs::create_dir_all(directory.parent().unwrap()).unwrap();
        let (model, mut warnings, generation) = self
            .prepare_file(compose_file, compose, checkout.path())
            .await
            .unwrap();
        let applied = self.executor.apply_bind_seeds(PROJECT, &generation).await;
        warnings.extend(applied.unwrap());
        (model, warnings)
    }

    /// Prepare, start and drop the checkout. Returns the model and warnings.
    async fn deploy(&self, compose: &str, files: &[(&str, &str)]) -> (YamlValue, Vec<String>) {
        let checkout = Self::checkout(files);
        self.start(compose, checkout.path()).await.unwrap()
    }

    /// Prepare and start what is in `checkout`.
    async fn start(
        &self,
        compose: &str,
        checkout: &Path,
    ) -> Result<(YamlValue, Vec<String>), ComposeError> {
        let (model, mut warnings, generation) = self.prepare(compose, checkout).await?;
        warnings.extend(self.executor.apply_bind_seeds(PROJECT, &generation).await?);
        Ok((model, warnings))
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

// --- Writable volumes --------------------------------------------------------

/// Everything below a path: what it is, its permission bits and its bytes.
fn snapshot(path: &Path) -> Vec<String> {
    fn walk(path: &Path, lines: &mut Vec<String>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let kind = metadata.file_type();
        let what = if kind.is_symlink() {
            format!("{:?}", fs::read_link(path).unwrap())
        } else if kind.is_file() {
            fs::read(path).map_or_else(|error| error.to_string(), |bytes| format!("{bytes:?}"))
        } else {
            format!("{kind:?}")
        };
        lines.push(format!(
            "{path:?} {} {:o} {what}",
            metadata.ino(),
            metadata.mode()
        ));
        if kind.is_dir() {
            match fs::read_dir(path) {
                Ok(entries) => {
                    let mut children: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
                    children.sort();
                    for child in children {
                        walk(&child, lines);
                    }
                }
                Err(error) => lines.push(error.to_string()),
            }
        }
    }
    let mut lines = Vec::new();
    walk(path, &mut lines);
    lines
}

/// What is in the swap directory besides what the last replacement of a volume
/// moved aside, which stays until the next deployment.
fn swap_entries(host: &Host) -> Vec<String> {
    let mut entries = all_swap_entries(host);
    entries.retain(|name| !name.ends_with(".old"));
    entries
}

fn all_swap_entries(host: &Host) -> Vec<String> {
    fs::read_dir(host.binds().join(".temps-swap"))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default()
}

/// A volume the application never touched follows the repository, also back.
#[tokio::test]
async fn an_untouched_volume_is_the_repository_at_the_deployed_commit() {
    let host = Host::new();
    let compose = volumes(&["./data:/data", "./app.conf:/etc/app.conf"]);
    let v1 = [
        ("data/a", "v1"),
        ("data/gone/b", "v1"),
        ("data/was-a-dir/c", "v1"),
        ("app.conf", "v1"),
    ];
    let v2 = [
        ("data/a", "v2"),
        ("data/new/b", "v2"),
        ("data/was-a-dir", "v2"),
        ("app.conf", "v2"),
    ];
    let (model, _) = host.deploy(&compose, &v1).await;
    let (data, file) = (source(&model, 0), source(&model, 1));
    let first = fs::read_dir(&data).unwrap().count();

    for (files, version) in [(&v2, "v2"), (&v1, "v1"), (&v2, "v2")] {
        let (model, warnings) = host.deploy(&compose, files).await;
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(
            (source(&model, 0), source(&model, 1)),
            (data.clone(), file.clone())
        );
        assert_eq!(read(data.join("a")), version);
        assert_eq!(read(file.clone()), version);
        assert_eq!(data.join("gone").exists(), version == "v1");
        assert_eq!(data.join("new").exists(), version == "v2");
        assert_eq!(data.join("was-a-dir").is_dir(), version == "v1");
        assert_eq!(fs::read_dir(&data).unwrap().count(), first);
        assert_eq!(swap_entries(&host), Vec::<String>::new());
    }
}

/// A file becomes a directory and the other way round.
#[tokio::test]
async fn an_untouched_volume_may_change_its_kind() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data", "file")]).await;
    let data = source(&model, 0);
    assert_eq!(read(data.clone()), "file");
    host.deploy(&compose, &[("data/a", "v2")]).await;
    assert_eq!(read(data.join("a")), "v2");
    host.deploy(&compose, &[("data", "again")]).await;
    assert_eq!(read(data), "again");
}

fn set_times_of(path: &Path, like: &Path) {
    let times = fs::metadata(like).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_accessed(times.accessed().unwrap())
                .set_modified(times.modified().unwrap()),
        )
        .unwrap();
}

type Change = (&'static str, fn(&Path));

/// One thing an application can do to its volume each.
const CHANGES: &[Change] = &[
    ("adds a file", |data| {
        fs::write(data.join("database"), "rows").unwrap()
    }),
    ("links a file", |data| {
        let elsewhere = data.parent().unwrap().join("elsewhere");
        fs::hard_link(data.join("a"), elsewhere).unwrap()
    }),
    ("adds an empty directory", |data| {
        fs::create_dir(data.join("new")).unwrap()
    }),
    ("adds a file deep below", |data| {
        fs::write(data.join("sub/deep/x"), "x").unwrap()
    }),
    ("changes a file", |data| {
        fs::write(data.join("sub/b"), "app data").unwrap()
    }),
    (
        "changes a file to the same length at the same time",
        |data| {
            let reference = data.parent().unwrap().join("reference");
            fs::write(&reference, "").unwrap();
            set_times_of(&reference, &data.join("a"));
            fs::write(data.join("a"), "vX").unwrap();
            set_times_of(&data.join("a"), &reference);
            fs::remove_file(reference).unwrap();
        },
    ),
    ("truncates a file", |data| {
        fs::write(data.join("a"), "").unwrap()
    }),
    ("deletes a file", |data| {
        fs::remove_file(data.join("a")).unwrap()
    }),
    ("renames a file", |data| {
        fs::rename(data.join("a"), data.join("z")).unwrap()
    }),
    ("swaps two files", |data| {
        fs::rename(data.join("a"), data.join("t")).unwrap();
        fs::rename(data.join("sub/b"), data.join("a")).unwrap();
        fs::rename(data.join("t"), data.join("sub/b")).unwrap();
    }),
    ("puts a directory in place of a file", |data| {
        fs::remove_file(data.join("a")).unwrap();
        fs::create_dir(data.join("a")).unwrap();
    }),
    (
        "puts a link to the same content in place of a file",
        |data| {
            fs::rename(data.join("a"), data.join("sub/a")).unwrap();
            symlink("sub/a", data.join("a")).unwrap();
        },
    ),
    ("changes a link", |data| {
        fs::remove_file(data.join("link")).unwrap();
        symlink("sub/b", data.join("link")).unwrap();
    }),
    ("changes a link to a target that is not UTF-8", |data| {
        let target: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"a\xff");
        fs::remove_file(data.join("link")).unwrap();
        symlink(target, data.join("link")).unwrap();
    }),
    ("makes a file executable", |data| {
        fs::set_permissions(data.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
    }),
    ("makes the volume sticky", |data| {
        fs::set_permissions(data, fs::Permissions::from_mode(0o1777)).unwrap();
    }),
    ("leaves a socket or pipe", |data| {
        nix::unistd::mkfifo(&data.join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
    }),
    ("makes a file unreadable", |data| {
        fs::set_permissions(data.join("a"), fs::Permissions::from_mode(0o000)).unwrap();
    }),
    ("makes a directory unreadable", |data| {
        fs::set_permissions(data.join("sub"), fs::Permissions::from_mode(0o000)).unwrap();
    }),
    ("leaves a database's journal", |data| {
        fs::write(data.join("app.db-wal"), "pending").unwrap();
    }),
];

const TRACKED: &[(&str, &str)] = &[
    ("data/a", "v1"),
    ("data/app.db", "v1"),
    ("data/sub/b", "v1 too"),
    ("data/sub/deep/c", "v1"),
];

fn tracked_checkout(version: &str) -> tempfile::TempDir {
    let checkout = Host::checkout(TRACKED);
    if version != "v1" {
        fs::write(checkout.path().join("data/a"), version).unwrap();
        fs::write(checkout.path().join("data/app.db"), version).unwrap();
    }
    symlink("a", checkout.path().join("data/link")).unwrap();
    checkout
}

/// All or nothing: whatever it is, the whole volume stays as it is, and the
/// deployment log names it.
#[tokio::test]
async fn any_difference_leaves_the_whole_volume_as_it_is() {
    for (what, change) in CHANGES {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let first = tracked_checkout("v1");
        let (model, warnings) = host.start(&compose, first.path()).await.unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        let data = source(&model, 0);
        change(&data);
        let before = snapshot(&data);

        for version in ["v2", "v3"] {
            let next = tracked_checkout(version);
            let (model, warnings) = host.start(&compose, next.path()).await.unwrap();

            assert_eq!(source(&model, 0), data, "{what}");
            assert_eq!(snapshot(&data), before, "{what}");
            assert_eq!(warnings.len(), 1, "{what}: {warnings:?}");
            assert!(
                warnings[0].contains("'./data'")
                    && warnings[0].contains("left as it is")
                    && warnings[0].contains(&data.display().to_string()),
                "{what}: {warnings:?}"
            );
            assert_eq!(swap_entries(&host), Vec::<String>::new(), "{what}");
        }

        // The same content again is nothing to report.
        let same = tracked_checkout("v1");
        let (_, warnings) = host.start(&compose, same.path()).await.unwrap();
        assert_eq!(warnings, Vec::<String>::new(), "{what}");
        assert_eq!(snapshot(&data), before, "{what}");
        for path in ["sub", "a"] {
            let path = data.join(path);
            if path.exists() {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
            }
        }
    }
}

#[tokio::test]
async fn a_single_file_is_all_or_nothing_too() {
    let host = Host::new();
    let compose = volumes(&["./app.conf:/etc/app.conf"]);
    let (model, _) = host.deploy(&compose, &[("app.conf", "v1")]).await;
    let file = source(&model, 0);
    fs::write(&file, "vX").unwrap();

    let (_, warnings) = host.deploy(&compose, &[("app.conf", "v2")]).await;

    assert_eq!(read(file), "vX");
    assert!(warnings[0].contains("./app.conf"), "{warnings:?}");
}

/// Two volumes of a stack are each their own.
#[tokio::test]
async fn one_volume_does_not_decide_for_another() {
    let host = Host::new();
    let compose = volumes(&["./a:/a", "./b:/b"]);
    let (model, _) = host.deploy(&compose, &[("a/f", "v1"), ("b/f", "v1")]).await;
    fs::write(source(&model, 0).join("database"), "rows").unwrap();

    let (_, warnings) = host.deploy(&compose, &[("a/f", "v2"), ("b/f", "v2")]).await;

    assert_eq!(read(source(&model, 0).join("f")), "v1");
    assert_eq!(read(source(&model, 1).join("f")), "v2");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// A stack written in Temps can mount the directory the volumes are in.
#[tokio::test]
async fn links_among_the_volumes_lead_nowhere() {
    for link in ["binds", "binds/.temps-swap"] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("x.trash-0"), "rows").unwrap();
        let project = host.executor.project_dir(PROJECT);
        let link = project.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let before = snapshot(outside.path());

        let checkout = Host::checkout(&[("data/a", "v1")]);
        let refused = match host.prepare(&compose, checkout.path()).await {
            Ok((_, _, generation)) => host.executor.apply_bind_seeds(PROJECT, &generation).await,
            Err(error) => Err(error),
        };

        let error = refused.unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");
        assert_eq!(snapshot(outside.path()), before);
        // What Temps knows about them is not there.
        assert!(!host
            .executor
            .volume_records_dir(PROJECT)
            .starts_with(project));
    }
}

/// Without knowing what Temps put there, nothing is Temps'.
#[tokio::test]
async fn a_missing_or_unreadable_record_leaves_the_volume() {
    let record_of = |host: &Host| {
        let name = ComposeExecutor::stable_bind_name("data");
        let records = host.executor.volume_records_dir(PROJECT);
        records.join(format!("{name}.json"))
    };
    let breakages: [fn(&Path); 4] = [
        |record| fs::remove_file(record).unwrap(),
        |record| fs::write(record, "{\"placed\":").unwrap(),
        |record| fs::write(record, "{}").unwrap(),
        |record| {
            // Of something else.
            let text = read(record.to_path_buf());
            let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
            value["placed"]["tree"] = serde_json::Value::String("0".repeat(64));
            fs::write(record, value.to_string()).unwrap();
        },
    ];
    for breakage in breakages {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
        breakage(&record_of(&host));
        let before = snapshot(&source(&model, 0));

        let (_, warnings) = host.deploy(&compose, &[("data/a", "v2")]).await;

        assert_eq!(snapshot(&source(&model, 0)), before);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("./data"), "{warnings:?}");
    }
}

/// Storage of a path the repository did not have, also when it is empty, and
/// what an operator copied there.
#[tokio::test]
async fn storage_temps_did_not_fill_is_never_replaced() {
    for files in [&[][..], &[("database", "rows")]] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, warnings) = host.deploy(&compose, &[]).await;
        let data = source(&model, 0);
        assert!(warnings.is_empty());
        assert!(data.is_dir());
        for (name, content) in files {
            fs::write(data.join(name), content).unwrap();
        }
        let before = snapshot(&data);

        for version in ["v1", "v2"] {
            let (model, warnings) = host.deploy(&compose, &[("data/seed", version)]).await;
            assert_eq!(source(&model, 0), data);
            assert_eq!(snapshot(&data), before);
            assert!(warnings[0].contains("./data"), "{warnings:?}");
        }

        // What the documentation says to do to start from the repository.
        fs::rename(&data, data.with_extension("saved")).unwrap();
        let (_, warnings) = host.deploy(&compose, &[("data/seed", "v3")]).await;
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(read(data.join("seed")), "v3");
        host.deploy(&compose, &[("data/seed", "v4")]).await;
        assert_eq!(read(data.join("seed")), "v4");
    }
}

#[tokio::test]
async fn a_path_that_left_the_repository_keeps_its_storage() {
    for written in [true, false] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
        let data = source(&model, 0);
        if written {
            fs::write(data.join("database"), "rows").unwrap();
        }
        let before = snapshot(&data);

        for compose in [&compose, &volumes(&["./data:/data:ro"])] {
            let (model, warnings) = host.deploy(compose, &[]).await;
            assert_eq!(source(&model, 0), data);
            assert_eq!(snapshot(&data), before);
            assert_eq!(warnings, Vec::<String>::new());
        }
    }
}

/// Making a volume read-only never takes away what is in it.
#[tokio::test]
async fn storage_stays_mounted_when_a_volume_becomes_read_only() {
    let host = Host::new();
    let writable = volumes(&["./a:/a", "./b:/b"]);
    let read_only = volumes(&["./a:/a:ro", "./b:/b:ro"]);
    let (before, _) = host
        .deploy(&writable, &[("a/f", "v1"), ("b/f", "v1")])
        .await;
    fs::write(source(&before, 1).join("database"), "rows").unwrap();

    for version in ["v2", "v3"] {
        let (after, warnings) = host
            .deploy(&read_only, &[("a/f", version), ("b/f", version)])
            .await;
        assert_eq!(source(&after, 0), source(&before, 0));
        assert_eq!(source(&after, 1), source(&before, 1));
        // Untouched: as deployed. Written to: as it was left.
        assert_eq!(read(source(&after, 0).join("f")), version);
        assert_eq!(read(source(&after, 1).join("f")), "v1");
        assert_eq!(read(source(&after, 1).join("database")), "rows");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("./b"), "{warnings:?}");
    }
    let (model, _) = host
        .deploy(&writable, &[("a/f", "v4"), ("b/f", "v4")])
        .await;
    assert_eq!(source(&model, 1), source(&before, 1));
    assert_eq!(read(source(&model, 0).join("f")), "v4");
}

/// Decided when the previous stack has stopped, not when it was prepared.
#[tokio::test]
async fn what_the_application_writes_after_preparation_counts() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
    let data = source(&model, 0);
    let checkout = Host::checkout(&[("data/a", "v2")]);
    let (_, _, generation) = host.prepare(&compose, checkout.path()).await.unwrap();
    fs::write(data.join("database"), "rows").unwrap();
    let before = snapshot(&data);

    let warnings = host
        .executor
        .apply_bind_seeds(PROJECT, &generation)
        .await
        .unwrap();

    assert_eq!(snapshot(&data), before);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// The last moments before it is replaced, and the first ones after.
#[tokio::test]
async fn what_is_written_while_a_volume_is_replaced_is_kept() {
    // Still the volume: seen, and the volume stays.
    for step in [Step::Staged, Step::Recorded] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
        let data = source(&model, 0);
        let write = data.join("late");
        crash::arm(&host.binds(), step, move || Ok(fs::write(write, "rows")?));

        let (_, warnings) = host.deploy(&compose, &[("data/a", "v2")]).await;

        assert_eq!(read(data.join("late")), "rows", "{step:?}");
        assert_eq!(read(data.join("a")), "v1", "{step:?}");
        assert_eq!(warnings.len(), 1, "{step:?}: {warnings:?}");
        assert_eq!(swap_entries(&host), Vec::<String>::new());
        // And stays after that.
        let (_, warnings) = host.deploy(&compose, &[("data/a", "v3")]).await;
        assert_eq!(read(data.join("late")), "rows", "{step:?}");
        assert_eq!(warnings.len(), 1, "{step:?}: {warnings:?}");
    }
    // Through something that had it open: kept, and the log says where.
    for step in [Step::MovedIn, Step::RecordedNew] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
        let data = source(&model, 0);
        let mut open = fs::File::options()
            .append(true)
            .open(data.join("a"))
            .unwrap();
        crash::arm(&host.binds(), step, move || {
            use std::io::Write;
            Ok(open.write_all(b" rows")?)
        });

        host.deploy(&compose, &[("data/a", "v2")]).await;
        assert_eq!(read(data.join("a")), "v2");

        let (_, warnings) = host.deploy(&compose, &[("data/a", "v3")]).await;

        assert_eq!(read(data.join("a")), "v3");
        let kept = swap_entries(&host);
        assert_eq!(kept.len(), 1, "{kept:?}");
        let kept = host.binds().join(".temps-swap").join(&kept[0]);
        assert_eq!(read(kept.join("a")), "v1 rows");
        assert!(
            warnings[0].contains(&kept.display().to_string()),
            "{warnings:?}"
        );
        // For good.
        host.deploy(&compose, &[("data/a", "v4")]).await;
        assert_eq!(read(kept.join("a")), "v1 rows");
    }
}

const STEPS: [Step; 7] = [
    Step::Staged,
    Step::Recorded,
    Step::MovedAside,
    Step::MovedIn,
    Step::RecordedNew,
    Step::Discarding,
    Step::Discarded,
];

async fn crash_during(host: &Host, compose: &str, files: &[(&str, &str)], step: Step) {
    let checkout = Host::checkout(files);
    if matches!(step, Step::Discarding | Step::Discarded) {
        // The next deployment does that.
        host.start(compose, checkout.path()).await.unwrap();
    }
    crash::at(&host.binds(), step);
    let error = host.start(compose, checkout.path()).await.unwrap_err();
    assert!(error.to_string().contains("injected crash"), "{error}");
}

/// Dying at any step costs nothing, and the next deployment finishes it.
#[tokio::test]
async fn a_replacement_interrupted_at_any_step_is_completed_or_undone() {
    for step in STEPS {
        for files in [["data/a", "data/sub/b"], ["data/z", "data/a"]] {
            let host = Host::new();
            let compose = volumes(&["./data:/data", "./app.conf:/app.conf"]);
            let at = |version: &'static str| {
                let mut all: Vec<_> = files.iter().map(|file| (*file, version)).collect();
                all.push(("app.conf", version));
                all
            };
            let (model, _) = host.deploy(&compose, &at("v1")).await;
            let data = source(&model, 0);
            // `data` is updated after `app.conf`.
            crash_during(&host, &compose, &at("v2"), step).await;
            crash_during(&host, &compose, &at("v3"), step).await;

            let (model, warnings) = host.deploy(&compose, &at("v4")).await;

            assert_eq!(source(&model, 0), data);
            for file in files {
                assert_eq!(read(data.join(&file["data/".len()..])), "v4", "{step:?}");
            }
            assert_eq!(read(source(&model, 1)), "v4", "{step:?}");
            let left = swap_entries(&host);
            if step == Step::Discarding {
                // Nobody can tell any more that it is what it was.
                assert_eq!((warnings.len(), left.is_empty()), (1, false));
                assert!(warnings[0].contains(".kept-"), "{warnings:?}");
                assert!(left.iter().all(|name| name.contains(".kept-")), "{left:?}");
            } else {
                assert_eq!(warnings, Vec::<String>::new(), "{step:?}");
                assert_eq!(left, Vec::<String>::new(), "{step:?}");
            }
        }
    }
}

/// Being interrupted does not make up for the look that was not taken.
#[tokio::test]
async fn what_is_written_before_removing_is_interrupted_is_kept() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    host.deploy(&compose, &[("data/a", "v1")]).await;
    host.deploy(&compose, &[("data/a", "v2")]).await;
    let swap = host.binds().join(".temps-swap");
    let aside = fs::read_dir(&swap).unwrap().next().unwrap().unwrap();
    let mut open = fs::OpenOptions::new()
        .append(true)
        .open(aside.path().join("a"))
        .unwrap();
    let checkout = Host::checkout(&[("data/a", "v3")]);
    crash::at(&host.binds(), Step::Discarding);
    host.start(&compose, checkout.path()).await.unwrap_err();
    std::io::Write::write_all(&mut open, b" and rows").unwrap();

    let (_, warnings) = host.deploy(&compose, &[("data/a", "v3")]).await;

    let kept = swap_entries(&host);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(read(swap.join(&kept[0]).join("a")), "v1 and rows");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(&kept[0]), "{warnings:?}");
}

/// The content a replacement moved aside is looked at once more, long after
/// anything could still have it open.
#[tokio::test]
async fn replaced_content_waits_for_the_next_deployment() {
    let host = Host::new();
    let compose = volumes(&["./data:/data", "./file:/file"]);
    let at = |version: &'static str| [("data/a", version), ("file", version)];
    let (model, _) = host.deploy(&compose, &at("v1")).await;
    let (data, file) = (source(&model, 0), source(&model, 1));
    let aside = |path: &Path| {
        let name = path.file_name().unwrap().to_str().unwrap();
        host.binds().join(".temps-swap").join(format!("{name}.old"))
    };
    assert_eq!(all_swap_entries(&host), Vec::<String>::new());

    // Only ever one, of the version before.
    for (version, before) in [("v2", "v1"), ("v3", "v2")] {
        host.deploy(&compose, &at(version)).await;
        assert_eq!(all_swap_entries(&host).len(), 2);
        assert_eq!(read(aside(&data).join("a")), before);
        assert_eq!(read(aside(&file)), before);
    }

    // Moving a volume away to start again from the repository does not bring
    // it back.
    let away = host.binds().join("moved-away");
    fs::rename(&data, &away).unwrap();
    fs::write(aside(&file), "rows").unwrap();
    let (_, warnings) = host.deploy(&compose, &at("v4")).await;
    assert_eq!(read(data.join("a")), "v4");
    assert_eq!(read(away.join("a")), "v3");
    assert!(!aside(&data).exists());

    // And what was written late is kept.
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let kept = swap_entries(&host);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(
        read(host.binds().join(".temps-swap").join(&kept[0])),
        "rows"
    );
}

/// What the stack that runs after an interrupted deployment writes is kept.
#[tokio::test]
async fn data_written_after_an_interrupted_replacement_is_kept() {
    for step in STEPS {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
        let data = source(&model, 0);
        crash_during(&host, &compose, &[("data/a", "v2")], step).await;
        // Preparing the next deployment is enough for the volume to be there
        // again: nothing can start before that.
        let checkout = Host::checkout(&[("data/a", "v3")]);
        let (_, _, generation) = host.prepare(&compose, checkout.path()).await.unwrap();
        let before = read(data.join("a"));
        assert!(before == "v1" || before == "v2", "{step:?}: {before}");
        fs::write(data.join("database"), "rows").unwrap();

        let warnings = host
            .executor
            .apply_bind_seeds(PROJECT, &generation)
            .await
            .unwrap();

        assert_eq!(read(data.join("database")), "rows", "{step:?}");
        assert_eq!(read(data.join("a")), before, "{step:?}");
        assert_eq!(warnings.len(), 1, "{step:?}: {warnings:?}");
        let left = swap_entries(&host);
        assert_eq!(left.len(), usize::from(step == Step::Discarding));
        assert!(left.iter().all(|name| name.contains(".kept-")), "{left:?}");
    }
}

#[tokio::test]
async fn a_first_placement_interrupted_at_any_step_is_completed() {
    for step in [Step::Staged, Step::Recorded, Step::MovedIn] {
        for path in ["data", "data/a"] {
            let host = Host::new();
            let compose = volumes(&["./data:/data"]);
            crash_during(&host, &compose, &[(path, "v1")], step).await;

            let (model, warnings) = host.deploy(&compose, &[(path, "v2")]).await;

            let placed = source(&model, 0);
            let placed = if path == "data" {
                placed
            } else {
                placed.join("a")
            };
            assert_eq!(read(placed), "v2", "{step:?}");
            assert_eq!(warnings, Vec::<String>::new(), "{step:?}");
            assert_eq!(swap_entries(&host), Vec::<String>::new(), "{step:?}");
        }
    }
}

/// A stack written in Temps mounts the same storage.
#[tokio::test]
async fn a_stack_without_a_checkout_recovers_the_volume_first() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
    crash_during(&host, &compose, &[("data/a", "v2")], Step::MovedAside).await;
    assert!(!source(&model, 0).exists());
    let request =
        crate::compose::test_support::secrets_test_request(PROJECT, &compose, HashMap::new());
    let dir = host.executor.project_dir(PROJECT);

    host.executor
        .write_compose_files(&dir, &request, "deployment-inline")
        .await
        .unwrap();

    assert_eq!(read(source(&model, 0).join("a")), "v1");
    let written = read(dir.join("docker-compose.yml"));
    assert!(
        written.contains(&source(&model, 0).display().to_string()),
        "{written}"
    );
}

/// Storage that is a file stays one.
#[tokio::test]
async fn a_stack_without_a_checkout_mounts_the_stored_file() {
    let host = Host::new();
    let compose = volumes(&["./app.conf:/etc/app.conf"]);
    let (model, _) = host.deploy(&compose, &[("app.conf", "v1")]).await;
    fs::write(source(&model, 0), "app").unwrap();
    let request =
        crate::compose::test_support::secrets_test_request(PROJECT, &compose, HashMap::new());
    let dir = host.executor.project_dir(PROJECT);

    host.executor
        .write_compose_files(&dir, &request, "deployment-inline")
        .await
        .unwrap();

    assert_eq!(read(source(&model, 0)), "app");
    let written = read(dir.join("docker-compose.yml"));
    assert!(
        written.contains(&source(&model, 0).display().to_string()),
        "{written}"
    );
}

/// Something else in the volume's place: both stay.
#[tokio::test]
async fn content_moved_aside_is_never_discarded_for_something_else() {
    for record in [true, false] {
        let host = Host::new();
        let compose = volumes(&["./data:/data"]);
        let (model, _) = host.deploy(&compose, &[("data/a", "v1")]).await;
        let data = source(&model, 0);
        crash_during(&host, &compose, &[("data/a", "v2")], Step::MovedAside).await;
        fs::create_dir(&data).unwrap();
        fs::write(data.join("database"), "rows").unwrap();
        if !record {
            let records = host.executor.volume_records_dir(PROJECT);
            fs::remove_dir_all(records).unwrap();
        }

        let (_, warnings) = host.deploy(&compose, &[("data/a", "v3")]).await;

        assert_eq!(read(data.join("database")), "rows");
        assert!(!data.join("a").exists());
        let kept = swap_entries(&host);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].contains(".kept-"), "{kept:?}");
        let kept = host.binds().join(".temps-swap").join(&kept[0]);
        assert_eq!(read(kept.join("a")), "v1");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains(&kept.display().to_string()),
            "{warnings:?}"
        );
    }
}

/// A deployment that started nothing is undone, and only what is exactly as
/// Temps put it there is removed by that.
#[test]
fn undoing_an_update_removes_nothing_but_what_it_put_there() {
    for changed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let binds = dir.path().join("binds");
        let volumes = Volumes::new(binds.clone(), dir.path().join("records"));
        fs::create_dir(&binds).unwrap();
        let apply = |name: &str, version: &str| {
            let staged = dir.path().join("staged");
            fs::create_dir_all(&staged).unwrap();
            fs::write(staged.join("a"), version).unwrap();
            volumes
                .apply(name, "./data", Some(&staged), &|| None)
                .unwrap()
        };
        let kept = || -> Vec<PathBuf> {
            fs::read_dir(binds.join(".temps-swap"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect()
        };
        apply("old-0", "v1");
        apply("old-0", "v2");
        apply("new-0", "v2");
        volumes.apply("empty-0", "./empty", None, &|| None).unwrap();
        if changed {
            fs::write(volumes.path("old-0").join("b"), "rows").unwrap();
            fs::write(volumes.path("new-0").join("b"), "rows").unwrap();
        }

        for _ in 0..2 {
            volumes.undo("old-0", false, &|| None).unwrap();
            volumes.undo("new-0", true, &|| None).unwrap();
            volumes.undo("empty-0", true, &|| None).unwrap();
            assert_eq!(read(volumes.path("old-0").join("a")), "v1");
            assert!(!volumes.path("old-0").join("b").exists());
            assert!(!volumes.exists("new-0").unwrap());
            assert!(!volumes.exists("empty-0").unwrap());
            let kept = kept();
            assert_eq!(kept.len(), if changed { 2 } else { 0 }, "{kept:?}");
            for kept in kept {
                assert!(kept.to_str().unwrap().contains(".kept-"), "{kept:?}");
                assert_eq!(read(kept.join("b")), "rows");
            }
        }

        // As if it had never been: both follow the repository.
        volumes.recover().unwrap();
        assert_eq!(apply("old-0", "v3"), None);
        assert_eq!(apply("new-0", "v3"), None);
        assert_eq!(read(volumes.path("old-0").join("a")), "v3");
        assert_eq!(read(volumes.path("new-0").join("a")), "v3");
    }
}

/// Where undoing cannot rename it back, the operator can.
#[test]
fn a_volume_that_stays_aside_comes_with_the_command_that_puts_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let binds = dir.path().join("it's binds");
    let volumes = Volumes::new(binds.clone(), dir.path().join("records"));
    fs::create_dir_all(binds.join(".temps-swap/data-0.old")).unwrap();
    fs::write(binds.join(".temps-swap/data-0.old/a"), "v1").unwrap();
    run(&volumes.put_back_command("data-0").unwrap());
    assert_eq!(read(volumes.path("data-0").join("a")), "v1");
    assert_eq!(volumes.put_back_command("data-0"), None);
}

/// A container that was not stopped.
#[test]
fn a_volume_in_use_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    fs::create_dir(dir.path().join("binds")).unwrap();
    let apply = |version: &str, in_use: Option<&str>| {
        let staged = dir.path().join("staged");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("a"), version).unwrap();
        volumes
            .apply("data-0", "./data", Some(&staged), &|| {
                in_use.map(str::to_string)
            })
            .unwrap()
    };
    assert_eq!(apply("v1", None), None);
    let warning = apply("v2", Some("a running container uses it")).unwrap();
    assert!(warning.contains("a running container uses it"), "{warning}");
    assert_eq!(read(volumes.path("data-0").join("a")), "v1");
    assert_eq!(apply("v2", None), None);
    assert_eq!(read(volumes.path("data-0").join("a")), "v2");
}

/// A container that is started while a volume is replaced has either content
/// mounted. The volume is what it was, and nothing is removed.
#[test]
fn a_container_started_while_a_volume_is_replaced_keeps_it() {
    use std::cell::Cell;
    // Asked before staging, before the swap and after it.
    for started_at in [2, 3] {
        let dir = tempfile::tempdir().unwrap();
        let binds = dir.path().join("binds");
        let volumes = Volumes::new(binds.clone(), dir.path().join("records"));
        fs::create_dir(&binds).unwrap();
        let apply = |version: &str, in_use: &dyn Fn() -> Option<String>| {
            let staged = dir.path().join("staged");
            fs::create_dir_all(&staged).unwrap();
            fs::write(staged.join("a"), version).unwrap();
            volumes
                .apply("data-0", "./data", Some(&staged), in_use)
                .unwrap()
        };
        apply("v1", &|| None);
        let path = volumes.path("data-0");
        // What the container has mounted, whatever it is named later.
        let mounted = fs::metadata(&path).unwrap().ino();

        let asked = Cell::new(0);
        let warning = apply("v2", &|| {
            asked.set(asked.get() + 1);
            (asked.get() >= started_at).then(|| "a running container uses it".to_string())
        })
        .unwrap();

        assert_eq!(asked.get(), started_at);
        assert!(warning.contains("a running container uses it"), "{warning}");
        assert_eq!(fs::metadata(&path).unwrap().ino(), mounted);
        assert_eq!(read(path.join("a")), "v1");
        let aside: Vec<PathBuf> = fs::read_dir(binds.join(".temps-swap"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        if started_at == 3 {
            assert_eq!(aside.len(), 1, "{aside:?}");
            assert!(warning.contains(aside[0].to_str().unwrap()), "{warning}");
            assert_eq!(read(aside[0].join("a")), "v2");
        } else {
            assert_eq!(aside, Vec::<PathBuf>::new());
        }
        // It still follows the repository once nothing uses it.
        assert_eq!(volumes.recover().unwrap(), Vec::<String>::new());
        assert_eq!(apply("v2", &|| None), None);
        assert_eq!(read(path.join("a")), "v2");
    }
}

/// What is removed was read after it got the name nothing finds it by.
#[tokio::test]
async fn what_is_written_while_replaced_content_is_removed_is_kept() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    host.deploy(&compose, &[("data/a", "v1")]).await;
    host.deploy(&compose, &[("data/a", "v2")]).await;
    let swap = host.binds().join(".temps-swap");
    let open = fs::read_dir(&swap).unwrap().next().unwrap().unwrap();
    // As a process that has had it open all along.
    let mut open = fs::OpenOptions::new()
        .append(true)
        .open(open.path().join("a"))
        .unwrap();
    crash::arm(&host.binds(), Step::Discarding, move || {
        use std::io::Write;
        Ok(open.write_all(b" and rows")?)
    });

    let (_, warnings) = host.deploy(&compose, &[("data/a", "v3")]).await;

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let kept: Vec<_> = all_swap_entries(&host)
        .into_iter()
        .filter(|name| name.contains(".kept-"))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(warnings[0].contains(&kept[0]), "{warnings:?}");
    assert_eq!(read(swap.join(&kept[0]).join("a")), "v1 and rows");
}

/// What a container uses is not removed when a deployment is undone.
#[test]
fn undoing_an_update_removes_nothing_a_container_uses() {
    let dir = tempfile::tempdir().unwrap();
    let binds = dir.path().join("binds");
    let volumes = Volumes::new(binds.clone(), dir.path().join("records"));
    fs::create_dir(&binds).unwrap();
    for version in ["v1", "v2"] {
        let staged = dir.path().join("staged");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("a"), version).unwrap();
        volumes
            .apply("data-0", "./data", Some(&staged), &|| None)
            .unwrap();
    }

    volumes
        .undo("data-0", false, &|| Some("it is used".to_string()))
        .unwrap();

    assert_eq!(read(volumes.path("data-0").join("a")), "v1");
    let aside: Vec<PathBuf> = fs::read_dir(binds.join(".temps-swap"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(read(aside[0].join("a")), "v2");
}

/// A directory of the repository keeps its storage wherever the Compose file
/// that mounts it is.
#[tokio::test]
async fn a_directory_keeps_its_storage_when_the_compose_file_moves() {
    for first_is_nested in [true, false] {
        let host = Host::new();
        let nested = ("deploy/compose.yml", volumes(&["./data:/data"]));
        let top = ("compose.yml", volumes(&["./deploy/data:/data"]));
        let files = |version: &'static str| [("deploy/data/seed", version)];
        let (first, second) = match first_is_nested {
            true => (&nested, &top),
            false => (&top, &nested),
        };
        let (model, _) = host.deploy_file(first.0, &first.1, &files("v1")).await;
        let data = source(&model, 0);
        fs::write(data.join("database"), "rows").unwrap();

        for next in [second, first, second] {
            // Also once it left the repository.
            for files in [files("v2").as_slice(), &[]] {
                let (model, _) = host.deploy_file(next.0, &next.1, files).await;
                assert_eq!(source(&model, 0), data);
                assert_eq!(read(data.join("database")), "rows");
            }
        }
    }
}

/// Storage from before directories were remembered, which is named after the
/// path as it was written.
#[tokio::test]
async fn storage_without_a_remembered_directory_is_found_by_its_name() {
    let host = Host::new();
    let stored = host.binds().join(ComposeExecutor::stable_bind_name("data"));
    fs::create_dir_all(&stored).unwrap();
    fs::write(stored.join("database"), "rows").unwrap();
    let nested = volumes(&["./data:/data"]);
    let (model, _) = host.deploy_file("deploy/compose.yml", &nested, &[]).await;
    assert_eq!(source(&model, 0), stored);

    let top = volumes(&["./deploy/data:/data"]);
    let (model, _) = host.deploy_file("compose.yml", &top, &[]).await;
    assert_eq!(source(&model, 0), stored);
    assert_eq!(read(stored.join("database")), "rows");
}

/// Two sources never share storage because one of them had it before.
#[tokio::test]
async fn storage_another_source_is_named_after_is_not_taken() {
    let host = Host::new();
    let nested = volumes(&["./data:/data"]);
    let (model, _) = host.deploy_file("deploy/compose.yml", &nested, &[]).await;
    let data = source(&model, 0);

    let both = volumes(&["./data:/data", "./deploy/data:/other"]);
    let (model, _) = host.deploy_file("compose.yml", &both, &[]).await;

    assert_eq!(source(&model, 0), data);
    assert_ne!(source(&model, 1), data);
}

/// Staged on another filesystem, where there is one.
#[test]
fn content_staged_on_another_filesystem_is_copied_first() {
    let dir = tempfile::tempdir().unwrap();
    let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
        println!("no second filesystem; skipping");
        return;
    };
    let device = |path: &Path| fs::metadata(path).unwrap().dev();
    if device(dir.path()) == device(other.path()) {
        println!("no second filesystem; skipping");
        return;
    }
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    for version in ["v1", "v2"] {
        let staged = other.path().join(version);
        fs::create_dir_all(staged.join(".git")).unwrap();
        fs::write(staged.join(".git/config"), version).unwrap();
        fs::write(staged.join("a"), version).unwrap();
        let warning = volumes
            .apply("data-0", "./data", Some(&staged), &|| None)
            .unwrap();
        assert_eq!(warning, None);
        assert_eq!(read(volumes.path("data-0").join("a")), version);
        assert_eq!(read(volumes.path("data-0").join(".git/config")), version);
    }
}

/// Telling a large volume apart reads none of it.
#[test]
fn reading_stops_at_the_first_thing_too_many() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("data")).unwrap();
    fs::write(dir.path().join("data/a"), "v1").unwrap();
    let placed = fingerprint::read(&dir.path().join("data"), Limit::NONE, Sync::No).unwrap();
    assert_eq!((placed.entries, placed.bytes), (2, 2));
    let large = fs::File::create(dir.path().join("data/b")).unwrap();
    large.set_len(1 << 50).ok();
    let error =
        fingerprint::read(&dir.path().join("data"), Limit::like(&placed), Sync::No).unwrap_err();
    assert!(error.to_string().contains("more than"), "{error}");
    fs::remove_file(dir.path().join("data/b")).unwrap();
    fs::write(dir.path().join("data/a"), "v10").unwrap();
    let error =
        fingerprint::read(&dir.path().join("data"), Limit::like(&placed), Sync::No).unwrap_err();
    assert!(error.to_string().contains("more than"), "{error}");
}

/// No two different trees have the same fingerprint because one's names run
/// into another's content.
#[test]
fn a_fingerprint_is_of_one_tree_only() {
    let dir = tempfile::tempdir().unwrap();
    let trees: [&[(&str, &str)]; 6] = [
        &[("a", "bc")],
        &[("ab", "c")],
        &[("a", "b"), ("c", "")],
        &[("a", ""), ("b", "c")],
        &[("a/b", "c")],
        &[("a/b", ""), ("c", "")],
    ];
    let mut found = std::collections::BTreeSet::new();
    for (index, files) in trees.iter().enumerate() {
        let root = dir.path().join(index.to_string());
        for (path, content) in *files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let read = || fingerprint::read(&root, Limit::NONE, Sync::Yes).unwrap();
        assert_eq!(read(), read());
        found.insert(read().content);
    }
    assert_eq!(found.len(), trees.len());
}

#[tokio::test]
async fn modes_survive() {
    let host = Host::new();
    let compose = volumes(&["./bin:/bin2", "./ro:/ro:ro"]);
    for (mode, expected) in [(0o4751, 0o751), (0o755, 0o755)] {
        let checkout = Host::checkout(&[("bin/run.sh", "v1"), ("ro/run.sh", "v1")]);
        for file in ["bin/run.sh", "ro/run.sh"] {
            fs::set_permissions(checkout.path().join(file), fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let (model, warnings) = host.start(&compose, checkout.path()).await.unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        for index in [0, 1] {
            let metadata = fs::metadata(source(&model, index).join("run.sh")).unwrap();
            assert_eq!(metadata.mode() & 0o7777, expected);
        }
    }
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
    assert!(fs::symlink_metadata(data.join("sub")).unwrap().is_symlink());
    assert!(fs::symlink_metadata(data.join("b")).unwrap().is_symlink());
    assert!(warnings[0].contains("was left as it is"), "{warnings:?}");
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
        "/srv/compose-stacks/temps/compose-stacks/temps-1-2/deployment-1-a/source",
        "/tmp/uploaded-source-web-1234/data",
    ] {
        assert!(is_checkout_path(Path::new(path)), "{path}");
    }
    for path in [
        "/srv/temps/compose/temps-1-2/binds/data-0123",
        "/srv/temps/compose-files/temps-1-2/deployment-1-a/files/config-0123",
        "/srv/data",
        "/srv/compose-stacks/shared",
        "/srv/compose-stacks/web/production/data",
        "/var/run/docker.sock",
    ] {
        assert!(!is_checkout_path(Path::new(path)), "{path}");
    }
}

/// What an earlier version left in a checkout, below a directory Temps checks
/// source out to.
fn previous_checkout(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let checkout = root.join("deployment-scratch/deployment-1/repository");
    for (path, content) in files {
        let path = checkout.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    (dir, checkout)
}

fn old_place(written: &str, path: &Path) -> OldPlace {
    serde_json::from_value(serde_json::json!({
        "written": written,
        "storage": ComposeExecutor::stable_bind_name(written),
        "path": path,
        "containers": ["app-1"],
    }))
    .unwrap()
}

fn refused(places: &[OldPlace], volumes: &Volumes) -> Option<String> {
    let refused = refuse_old_places(PROJECT, places, volumes, &StackState::Running);
    match refused {
        Ok(()) => None,
        Err(error @ ComposeError::VolumesInCheckout { .. }) => Some(error.to_string()),
        Err(error) => panic!("{error}"),
    }
}

/// The commands a refusal prints, each on its own line.
fn commands(refusal: &str) -> Vec<String> {
    refusal
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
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

#[test]
fn nothing_there_is_nothing_to_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    let (_old, old) = previous_checkout(&[("README", "x")]);
    assert_eq!(
        refused(&[old_place("data", &old.join("data"))], &volumes),
        None
    );
    fs::create_dir(old.join("data")).unwrap();
    assert_eq!(
        refused(&[old_place("data", &old.join("data"))], &volumes),
        None
    );
    assert_eq!(refused(&[], &volumes), None);
}

/// Whatever is not known to be nothing refuses.
#[test]
fn files_links_and_what_cannot_be_read_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    let (_old, old) = previous_checkout(&[
        ("full/a", "x"),
        ("file", "x"),
        ("real/data/a", "x"),
        ("locked/data/a", "x"),
        ("hidden/a", "x"),
    ]);
    fs::create_dir_all(old.join("empty-inside/sub")).unwrap();
    symlink(old.join("real"), old.join("linked")).unwrap();
    nix::unistd::mkfifo(&old.join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
    for mode in ["hidden", "locked"] {
        fs::set_permissions(old.join(mode), fs::Permissions::from_mode(0o000)).unwrap();
    }
    for (path, copied) in [
        ("full", true),
        ("file", true),
        ("empty-inside", true),
        ("linked", false),
        ("linked/data", false),
        ("pipe", false),
        ("hidden", true),
        ("locked/data", true),
    ] {
        let refusal = refused(&[old_place("data", &old.join(path))], &volumes)
            .unwrap_or_else(|| panic!("{path} was not refused"));
        // Temps proposes no copy through a link: an application that made it
        // would choose what of the host is copied.
        assert_eq!(refusal.contains("cp -a"), copied, "{path}: {refusal}");
        assert!(refusal.contains("docker stop app-1"), "{path}: {refusal}");
        assert!(refusal.contains("mv -- "), "{path}: {refusal}");
    }
    for mode in ["hidden", "locked"] {
        fs::set_permissions(old.join(mode), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Storage with something in it is what the stack gets, whatever is elsewhere.
#[test]
fn storage_that_has_something_always_wins() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    let (_old, old) = previous_checkout(&[("data/a", "x")]);
    let places = [old_place("data", &old.join("data"))];
    let storage = volumes.path(&ComposeExecutor::stable_bind_name("data"));
    assert!(refused(&places, &volumes).is_some());
    // An empty directory is not storage yet.
    fs::create_dir_all(&storage).unwrap();
    assert!(refused(&places, &volumes).is_some());
    fs::write(storage.join("b"), "y").unwrap();
    assert_eq!(refused(&places, &volumes), None);
    fs::remove_dir_all(&storage).unwrap();
    fs::write(&storage, "").unwrap();
    assert_eq!(refused(&places, &volumes), None);
}

/// What a refusal says to run works as printed, for any path, and then the
/// deployment is not refused any more.
#[test]
fn the_printed_commands_copy_everything_and_end_the_refusal() {
    let names = [
        "data",
        "it's",
        "a b",
        "$(touch pwned)",
        "-rf",
        "q\"u\\o`t",
        "new\nline",
    ];
    for name in names {
        for (existing, file) in [(false, false), (true, false), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(name);
            let volumes = Volumes::new(root.join("binds"), root.join("records"));
            fs::create_dir_all(root.join("binds")).unwrap();
            let inside = if file {
                name.to_string()
            } else {
                format!("{name}/sub/a")
            };
            let (_old, old) = previous_checkout(&[(&inside, "rows")]);
            if !file {
                symlink("sub/a", old.join(name).join("link")).unwrap();
                fs::set_permissions(old.join(&inside), fs::Permissions::from_mode(0o640)).unwrap();
            }
            let places = [old_place(name, &old.join(name))];
            let storage = volumes.path(&ComposeExecutor::stable_bind_name(name));
            if existing {
                fs::create_dir(&storage).unwrap();
            }
            let original = snapshot(&old);

            let refusal = refused(&places, &volumes).unwrap();
            let start = refusal.find("  cp -a").unwrap();
            let end = refusal.find("\n\nIf nothing in it").unwrap();
            run(refusal[start..end].trim());

            assert_eq!(snapshot(&old), original, "{name}");
            if file {
                assert_eq!(read(storage.clone()), "rows", "{name}");
            } else {
                assert_eq!(read(storage.join("sub/a")), "rows", "{name}");
                let copied = fs::metadata(storage.join("sub/a")).unwrap();
                assert_eq!(copied.mode() & 0o777, 0o640);
                assert_eq!(
                    fs::read_link(storage.join("link")).unwrap(),
                    Path::new("sub/a")
                );
            }
            assert_eq!(fs::read_dir(root.join("binds")).unwrap().count(), 1);
            assert_eq!(refused(&places, &volumes), None, "{name}");
            assert!(!Path::new("pwned").exists());
        }
    }
}

#[test]
fn files_nobody_needs_can_be_moved_away_instead() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    let (_old, old) = previous_checkout(&[("data/a", "x"), ("more/b", "y")]);
    let places = [
        old_place("data", &old.join("data")),
        old_place("more", &old.join("more")),
    ];
    let refusal = refused(&places, &volumes).unwrap();
    // One for all volumes.
    assert_eq!(refusal.matches("docker stop app-1").count(), 1, "{refusal}");
    let moves: Vec<_> = commands(&refusal)
        .into_iter()
        .filter(|command| command.starts_with("mv -- "))
        .collect();
    assert_eq!(moves.len(), 2, "{refusal}");
    for command in moves {
        run(&command);
    }
    assert_eq!(refused(&places, &volumes), None);
    let kept = fs::read_dir(&old).unwrap().count();
    assert_eq!(kept, 2);
}

/// A second copy would end up inside the first, so none is proposed until one
/// place is left.
#[test]
fn a_volume_in_several_places_is_not_combined() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    fs::create_dir(dir.path().join("binds")).unwrap();
    let (_old, old) = previous_checkout(&[("web/a", "web"), ("worker/a", "worker")]);
    let places = [
        old_place("data", &old.join("web")),
        old_place("data", &old.join("worker")),
    ];

    let refusal = refused(&places, &volumes).unwrap();
    assert!(refusal.contains("in 2 places"), "{refusal}");
    let printed = commands(&refusal);
    assert!(
        !printed.iter().any(|command| command.contains("cp -a")),
        "{refusal}"
    );
    let away = printed
        .iter()
        .find(|command| command.starts_with("mv -- ") && command.contains("/worker'"))
        .unwrap();
    run(away);

    let refusal = refused(&places, &volumes).unwrap();
    let copy = commands(&refusal)
        .into_iter()
        .find(|command| command.starts_with("cp -a"))
        .unwrap();
    run(&copy);
    assert_eq!(refused(&places, &volumes), None);
    assert_eq!(
        read(
            volumes
                .path(&ComposeExecutor::stable_bind_name("data"))
                .join("a")
        ),
        "web"
    );
}

/// A refusal has to fit into an answer of the worker.
#[test]
fn a_refusal_for_many_volumes_names_the_file_with_all_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    let (_old, old) = previous_checkout(&[]);
    let places: Vec<_> = (0..500)
        .map(|index| {
            let name = format!("{index}-{}", "x".repeat(100));
            fs::create_dir_all(old.join(&name)).unwrap();
            fs::write(old.join(&name).join("a"), "x").unwrap();
            old_place(&name, &old.join(&name))
        })
        .collect();

    let refusal = refused(&places, &volumes).unwrap();

    assert!(refusal.len() < 128 * 1024, "{}", refusal.len());
    assert!(refusal.contains("more volumes"), "{refusal}");
    let file = dir.path().join("records/volumes-to-copy.txt");
    assert!(refusal.contains(file.to_str().unwrap()), "{refusal}");
    let everything = read(file.clone());
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    assert!(everything.starts_with("docker stop "), "{everything}");
    for index in 0..500 {
        let path = format!("{}/{index}-", old.display());
        assert!(everything.contains(&path), "{index}");
    }
    // Every command it names is whole.
    for command in commands(&refusal) {
        assert!(everything.contains(&command), "{command}");
    }
}

/// Even one description that is too long is found somewhere.
#[test]
fn a_refusal_for_one_volume_in_many_places_is_bounded_too() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = Volumes::new(dir.path().join("binds"), dir.path().join("records"));
    let (_old, old) = previous_checkout(&[]);
    let places: Vec<_> = (0..500)
        .map(|index| {
            let path = old.join(format!("{index}-{}", "x".repeat(100)));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("a"), "x").unwrap();
            old_place("data", &path)
        })
        .collect();
    let refusal = refused(&places, &volumes).unwrap();
    assert!(refusal.len() < 128 * 1024, "{}", refusal.len());
    let file = dir.path().join("records/volumes-to-copy.txt");
    assert!(refusal.contains(file.to_str().unwrap()), "{refusal}");
    assert!(read(file).contains("in 500 places"));

    // Where it cannot be written, it is said here.
    let file = tempfile::NamedTempFile::new().unwrap();
    let nowhere = Volumes::new(file.path().join("binds"), file.path().join("records"));
    let refusal = describe_within("docker stop a", &["x".repeat(100_000)], &nowhere);
    assert!(refusal.contains(&"x".repeat(100_000)));
}

/// The source of an image mount is not a path.
#[tokio::test]
async fn image_mounts_are_left_alone() {
    let host = Host::new();
    let compose = "services:\n  app:\n    image: alpine\n    volumes:\n      - type: image\n        source: example/assets:1\n        target: /assets\n";
    let (model, warnings) = host.deploy(compose, &[("README", "x")]).await;
    let entry = &model["services"]["app"]["volumes"][0];
    assert_eq!(entry["source"].as_str(), Some("example/assets:1"));
    assert_eq!(warnings, Vec::<String>::new());

    let request =
        crate::compose::test_support::secrets_test_request(PROJECT, compose, HashMap::new());
    let dir = host.executor.project_dir(PROJECT);
    host.executor
        .write_compose_files(&dir, &request, "deployment-inline")
        .await
        .unwrap();
    let written = read(dir.join("docker-compose.yml"));
    assert!(written.contains("example/assets:1"), "{written}");
    assert!(
        !written.contains(&host.binds().display().to_string()),
        "{written}"
    );
}

#[test]
fn copies_on_one_filesystem_need_their_space_once() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("not/there/yet");
    assert!(on_one_filesystem(&missing, dir.path()));
    let other = Path::new("/dev/shm");
    if other.exists() {
        assert!(!on_one_filesystem(&missing, other));
    }
}

/// A stack that mounted `.` mounted the checkout itself.
#[test]
fn a_whole_checkout_can_be_copied_or_moved_away() {
    for checkout in [
        "compose-stacks/temps-1-2/deployment-1-a/source",
        "deployment-scratch/deployment-1/repository",
        "temps-deployments/deployment-1-x",
        "uploaded-source-web-1234",
    ] {
        for command in ["cp -a ", "mv -- "] {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let volumes = Volumes::new(root.join("binds"), root.join("records"));
            fs::create_dir(root.join("binds")).unwrap();
            let old = root.join(checkout);
            fs::create_dir_all(&old).unwrap();
            let places = [old_place(".", &old)];
            assert_eq!(refused(&places, &volumes), None);
            fs::write(old.join("database"), "rows").unwrap();

            let refusal = refused(&places, &volumes).unwrap();
            assert!(!refusal.contains("cannot read"), "{refusal}");
            let command = commands(&refusal)
                .into_iter()
                .find(|printed| printed.starts_with(command))
                .unwrap();
            run(&command);

            assert_eq!(refused(&places, &volumes), None, "{command}");
        }
    }
}

/// The second look, after building and pulling.
#[tokio::test]
async fn files_that_appear_while_preparing_refuse_before_the_stack_stops() {
    let host = Host::new();
    let compose = volumes(&["./data:/data"]);
    let checkout = Host::checkout(&[("data/a", "v1")]);
    let (_, _, generation) = host.prepare(&compose, checkout.path()).await.unwrap();
    let (_old, old) = previous_checkout(&[("README", "x")]);
    fs::create_dir(old.join("data")).unwrap();
    let dir = host.executor.file_generation_dir(PROJECT, &generation);
    let mut plan = read_plan(&dir).await.unwrap().unwrap();
    plan.old_places = vec![old_place("data", &old.join("data"))];
    write_plan(&dir, &plan).await.unwrap();
    let recheck = || {
        host.executor
            .recheck_old_places(PROJECT, &generation, &StackState::Running)
    };
    recheck().await.unwrap();

    fs::write(old.join("data/database"), "rows").unwrap();

    let error = recheck().await.unwrap_err();
    assert!(
        matches!(error, ComposeError::VolumesInCheckout { .. }),
        "{error}"
    );
    // Nor are they ignored by a caller that did not look.
    let error = host
        .executor
        .apply_bind_seeds(PROJECT, &generation)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ComposeError::VolumesInCheckout { .. }),
        "{error}"
    );
    assert!(!host.binds().exists() || fs::read_dir(host.binds()).unwrap().next().is_none());
    assert_eq!(read(old.join("data/database")), "rows");
}

// --- More limits -------------------------------------------------------------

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
