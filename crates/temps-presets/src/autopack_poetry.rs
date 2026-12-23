// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Poetry in autopack's Python plans.
//!
//! Autopack installs Poetry with pip into a virtualenv of its own, in a build
//! step named `poetry`, because mise could not install it next to Python. Two
//! things that worked while Poetry was a mise tool need restoring here:
//!
//! - the runtime image only receives `/app` and `/mise`, so a start command
//!   such as `poetry run gunicorn app:app` would build and then fail with
//!   `poetry: not found`. The Poetry virtualenv and its link are copied in.
//! - `autopack.lock` pins only mise tools, so a committed `tools.poetry`
//!   version stopped reaching the install. The pin is applied to the pip
//!   install of Poetry itself.

use autopack_core::plan::{BuildPlan, Command, Layer};
use autopack_core::Lock;

/// The build step autopack installs Poetry in.
const POETRY_STEP: &str = "poetry";

/// The virtualenv Poetry lives in, outside `/app`.
const POETRY_VENV: &str = "/opt/poetry";

/// The link that lets `poetry` run by name.
const POETRY_LINK: &str = "/usr/local/bin/poetry";

/// The unpinned install autopack plans.
const UNPINNED_INSTALL: &str = "/opt/poetry/bin/pip install poetry";

/// The commands that create [`POETRY_VENV`] and [`POETRY_LINK`]. A step
/// named `poetry` without both (one an `autopack.json` defines for itself)
/// provides neither path, so nothing is copied from it.
const CREATES_VENV: &str = "python -m venv /opt/poetry";
const CREATES_LINK: &str = "ln -sf /opt/poetry/bin/poetry /usr/local/bin/poetry";

/// Apply the Poetry fix-ups to a plan autopack produced for an application
/// whose `autopack.lock`, if any, is `lock`. A plan without autopack's Poetry
/// install step is left as it is.
pub(crate) fn carry_poetry(plan: &mut BuildPlan, lock: Option<&Lock>) -> Result<(), String> {
    let installs_poetry = plan.step(POETRY_STEP).is_some_and(|step| {
        let runs = |wanted: &str| {
            step.commands.iter().any(|command| {
                matches!(
                    command,
                    Command::Exec(exec)
                        if exec.custom_name.as_deref() == Some(wanted) || exec.cmd == wanted
                )
            })
        };
        runs(CREATES_VENV) && runs(CREATES_LINK)
    });
    if !installs_poetry {
        return Ok(());
    }

    if let Some(version) = lock.and_then(|lock| lock.tool("poetry")) {
        pin_poetry(plan, version)?;
    }

    // Each path is checked on its own: an `autopack.json` that already copies
    // the virtualenv still needs the link, and the other way round. A path a
    // deploy input explicitly excludes is the project's choice to keep it out
    // of the runtime image, and is not copied back.
    let missing: Vec<&str> = [POETRY_VENV, POETRY_LINK]
        .into_iter()
        .filter(|path| {
            !plan
                .deploy
                .inputs
                .iter()
                .any(|input| copies_from_poetry(input, path) || excludes(input, path))
        })
        .collect();
    if !missing.is_empty() {
        plan.deploy
            .inputs
            .push(Layer::step(POETRY_STEP).including(missing));
    }
    Ok(())
}

/// Whether `input` copies `path` from the Poetry step: it reads that step,
/// its include list is empty or holds `path` or a directory above it, and
/// nothing it excludes is `path` or a directory above it.
fn copies_from_poetry(input: &Layer, path: &str) -> bool {
    let within = |dir: &String| is_within(path, dir);
    input.step.as_deref() == Some(POETRY_STEP)
        && (input.filter.include.is_empty() || input.filter.include.iter().any(within))
        && !excludes(input, path)
}

/// Whether `input` excludes `path` or a directory above it.
fn excludes(input: &Layer, path: &str) -> bool {
    input.filter.exclude.iter().any(|dir| is_within(path, dir))
}

/// Whether `path` is `dir` or lies below it.
fn is_within(path: &str, dir: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    dir.is_empty()
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Replace the unpinned `pip install poetry` with `poetry==<version>`.
fn pin_poetry(plan: &mut BuildPlan, version: &str) -> Result<(), String> {
    if !is_release_version(version) {
        return Err(format!(
            "autopack.lock pins tools.poetry to '{}', which is not a Poetry release \
             version such as 1.8.3; refusing to install an unpinned Poetry instead. \
             Fix the pin or regenerate the lock with `autopack lock`.",
            version.escape_debug()
        ));
    }
    let Some(step) = plan
        .steps
        .iter_mut()
        .find(|step| step.name == POETRY_STEP)
    else {
        return Ok(());
    };
    for command in &mut step.commands {
        let unpinned = matches!(
            command,
            Command::Exec(exec)
                if exec.custom_name.as_deref() == Some(UNPINNED_INSTALL)
                    || exec.cmd == UNPINNED_INSTALL
        );
        if unpinned {
            // The version holds only characters `sh` treats literally, so it
            // needs no quoting of its own.
            *command = Command::shell(format!("{UNPINNED_INSTALL}=={version}"));
        }
    }
    Ok(())
}

/// A PEP 440 version in its normalized form, which is what a lock records:
/// `[N!]N(.N)*[{a|b|rc}N][.postN][.devN][+local]`, the local label being
/// lowercase letters and digits separated by dots. Every character it allows
/// is one `sh` passes through unchanged.
fn is_release_version(version: &str) -> bool {
    /// Consume one or more ASCII digits.
    fn number(rest: &mut &str) -> bool {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        *rest = &rest[digits..];
        digits > 0
    }
    /// Consume `prefix` followed by a number, if `rest` starts with it.
    fn tagged(rest: &mut &str, prefix: &str) -> Result<bool, ()> {
        let Some(after) = rest.strip_prefix(prefix) else {
            return Ok(false);
        };
        *rest = after;
        if number(rest) {
            Ok(true)
        } else {
            Err(())
        }
    }

    let (public, local) = match version.split_once('+') {
        Some((public, local)) => (public, Some(local)),
        None => (version, None),
    };
    if let Some(local) = local {
        let valid_label = |label: &str| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        };
        if !local.split('.').all(valid_label) {
            return false;
        }
    }

    let mut rest = public;
    // Epoch.
    if let Some((epoch, after)) = rest.split_once('!') {
        if epoch.is_empty() || !epoch.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        rest = after;
    }
    // Release: N(.N)*
    if !number(&mut rest) {
        return false;
    }
    while let Some(after) = rest.strip_prefix('.') {
        if !after.starts_with(|c: char| c.is_ascii_digit()) {
            break;
        }
        rest = after;
        number(&mut rest);
    }
    // Pre-release: aN, bN or rcN.
    for prefix in ["rc", "a", "b"] {
        match tagged(&mut rest, prefix) {
            Ok(true) => break,
            Ok(false) => continue,
            Err(()) => return false,
        }
    }
    for prefix in [".post", ".dev"] {
        if tagged(&mut rest, prefix).is_err() {
            return false;
        }
    }
    rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DockerfileConfig;
    use std::fs;
    use std::path::Path;

    const PYPROJECT: &str = "[tool.poetry]\nname = \"api\"\nversion = \"0.1.0\"\n\n\
        [tool.poetry.dependencies]\npython = \"^3.11\"\nflask = \"^3.0\"\ngunicorn = \"^22.0\"\n";

    fn poetry_app(extra: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut files = vec![
            ("pyproject.toml", PYPROJECT),
            ("poetry.lock", ""),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ];
        files.extend_from_slice(extra);
        for (path, contents) in files {
            fs::write(dir.path().join(path), contents).unwrap();
        }
        dir
    }

    fn render(path: &Path) -> String {
        let mut config = DockerfileConfig::new(path, path, "app");
        config.use_buildkit = true;
        super::super::autopack_preset::render(&config, Some("python"))
            .unwrap()
            .content
    }

    /// The runtime stage: everything after its `FROM`.
    fn runtime_stage(dockerfile: &str) -> &str {
        let start = dockerfile
            .find("AS autopack-runtime")
            .unwrap_or_else(|| panic!("no runtime stage:\n{dockerfile}"));
        &dockerfile[start..]
    }

    #[test]
    fn a_poetry_run_start_command_finds_poetry_at_runtime() {
        let dir = poetry_app(&[("Procfile", "web: poetry run gunicorn app:app\n")]);
        let dockerfile = render(dir.path());
        let runtime = runtime_stage(&dockerfile);

        assert!(
            runtime.contains("poetry run gunicorn app:app"),
            "the Procfile command is the start command:\n{dockerfile}"
        );
        let copies_poetry = |path: &str| {
            runtime
                .lines()
                .any(|line| {
                    line.starts_with("COPY ")
                        && line.contains("--from=autopack-poetry ")
                        && line.ends_with(&format!(" {path} {path}"))
                })
        };
        assert!(
            copies_poetry("/opt/poetry"),
            "the runtime image has no Poetry virtualenv:\n{dockerfile}"
        );
        assert!(
            copies_poetry("/usr/local/bin/poetry"),
            "the runtime image cannot run `poetry` by name:\n{dockerfile}"
        );
    }

    #[test]
    fn a_locked_poetry_version_is_installed_exactly() {
        let dir = poetry_app(&[(
            "autopack.lock",
            r#"{"version":1,"tools":{"poetry":"1.8.3"}}"#,
        )]);
        let dockerfile = render(dir.path());

        assert!(
            dockerfile.contains("/opt/poetry/bin/pip install poetry==1.8.3"),
            "the locked Poetry version is not installed:\n{dockerfile}"
        );
        assert!(
            !dockerfile
                .lines()
                .any(|line| line.trim_end().ends_with("pip install poetry'")),
            "an unpinned Poetry install remains:\n{dockerfile}"
        );
    }

    #[test]
    fn without_a_lock_poetry_stays_unpinned() {
        let dir = poetry_app(&[]);
        let dockerfile = render(dir.path());
        assert!(
            dockerfile.contains("/opt/poetry/bin/pip install poetry'"),
            "{dockerfile}"
        );
        assert!(!dockerfile.contains("poetry=="), "{dockerfile}");
    }

    #[test]
    fn a_pin_that_is_not_a_version_fails_the_plan_by_name() {
        let dir = poetry_app(&[(
            "autopack.lock",
            r#"{"version":1,"tools":{"poetry":"1.8; rm -rf /"}}"#,
        )]);
        let mut config = DockerfileConfig::new(dir.path(), dir.path(), "app");
        config.use_buildkit = true;
        let error = super::super::autopack_preset::render(&config, Some("python")).unwrap_err();
        assert!(error.contains("tools.poetry"), "{error}");
        assert!(error.contains("1.8; rm -rf /"), "{error}");
    }

    /// An `autopack.json` that copies only the virtualenv still gets the
    /// `poetry` link, so `poetry run` resolves by name.
    #[test]
    fn a_partial_poetry_copy_is_completed() {
        let dir = poetry_app(&[
            ("Procfile", "web: poetry run gunicorn app:app\n"),
            (
                "autopack.json",
                r#"{"deploy":{"inputs":[
                    {"step":"build","include":["/app"]},
                    {"step":"poetry","include":["/opt/poetry"]}
                ]}}"#,
            ),
        ]);
        let dockerfile = render(dir.path());
        let runtime = runtime_stage(&dockerfile);
        let copies = |path: &str| {
            runtime
                .lines()
                .filter(|line| {
                    line.starts_with("COPY ")
                        && line.contains("--from=autopack-poetry ")
                        && line.ends_with(&format!(" {path} {path}"))
                })
                .count()
        };
        assert_eq!(copies("/opt/poetry"), 1, "{dockerfile}");
        assert_eq!(copies("/usr/local/bin/poetry"), 1, "{dockerfile}");
    }

    /// A project that keeps Poetry out of its runtime image on purpose, by
    /// excluding its paths from a deploy input, does not get them back.
    #[test]
    fn an_explicit_runtime_exclusion_of_poetry_is_respected() {
        let dir = poetry_app(&[
            ("Procfile", "web: gunicorn app:app\n"),
            (
                "autopack.json",
                r#"{"deploy":{"inputs":[
                    {"step":"build","exclude":["/opt/poetry","/usr/local/bin/poetry"]}
                ]}}"#,
            ),
        ]);
        let dockerfile = render(dir.path());
        let runtime = runtime_stage(&dockerfile);
        assert!(
            !runtime
                .lines()
                .any(|line| line.starts_with("COPY ") && line.contains("--from=autopack-poetry ")),
            "Poetry is copied back after the project excluded it:\n{dockerfile}"
        );
        assert!(runtime.contains("gunicorn app:app"), "{dockerfile}");
    }

    /// Excluding only the link keeps the virtualenv carried, and the other way
    /// round.
    #[test]
    fn an_exclusion_of_one_poetry_path_keeps_the_other() {
        let dir = poetry_app(&[(
            "autopack.json",
            r#"{"deploy":{"inputs":[
                {"step":"build","include":["/app"]},
                {"step":"build","exclude":["/usr/local/bin/"]}
            ]}}"#,
        )]);
        let dockerfile = render(dir.path());
        let runtime = runtime_stage(&dockerfile);
        let poetry_copies: Vec<&str> = runtime
            .lines()
            .filter(|line| line.starts_with("COPY ") && line.contains("--from=autopack-poetry "))
            .collect();
        assert_eq!(poetry_copies.len(), 1, "{dockerfile}");
        assert!(
            poetry_copies[0].ends_with(" /opt/poetry /opt/poetry"),
            "{dockerfile}"
        );
    }

    #[test]
    fn copies_from_poetry_reads_include_and_exclude() {
        let poetry = |include: &[&str], exclude: &[&str]| {
            let mut layer = Layer::step(POETRY_STEP).including(include.iter().copied());
            layer.filter.exclude = exclude.iter().map(|path| path.to_string()).collect();
            layer
        };
        assert!(copies_from_poetry(&poetry(&[], &[]), POETRY_LINK));
        assert!(copies_from_poetry(&poetry(&["/"], &[]), POETRY_LINK));
        assert!(copies_from_poetry(&poetry(&["/usr/local/"], &[]), POETRY_LINK));
        assert!(copies_from_poetry(&poetry(&["/opt/poetry"], &[]), POETRY_VENV));
        assert!(!copies_from_poetry(&poetry(&["/opt/poetry"], &[]), POETRY_LINK));
        assert!(!copies_from_poetry(&poetry(&["/opt/poet"], &[]), POETRY_VENV));
        assert!(!copies_from_poetry(&poetry(&[], &["/usr/local/bin"]), POETRY_LINK));
        assert!(!copies_from_poetry(
            &Layer::step("build").including(["/"]),
            POETRY_VENV
        ));
    }

    /// A step an `autopack.json` names `poetry` for an app that is not a
    /// Poetry project installs nothing at /opt/poetry, so nothing is copied.
    #[test]
    fn a_user_step_named_poetry_is_not_carried_into_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "flask\ngunicorn\n").unwrap();
        fs::write(dir.path().join("app.py"), "").unwrap();
        fs::write(
            dir.path().join("autopack.json"),
            r#"{"steps":{
                "poetry":{"inputs":[{"step":"install"}],"commands":[{"cmd":"echo hello"}]},
                "build":{"inputs":[{"step":"poetry"},{"local":true}]}
            }}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("autopack.lock"),
            r#"{"version":1,"tools":{"poetry":"not a version"}}"#,
        )
        .unwrap();
        let dockerfile = render(dir.path());
        assert!(
            dockerfile.contains("echo hello"),
            "the user's step is planned:\n{dockerfile}"
        );
        assert!(!dockerfile.contains("/opt/poetry"), "{dockerfile}");
    }

    #[test]
    fn a_plan_without_poetry_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "flask\ngunicorn\n").unwrap();
        fs::write(dir.path().join("app.py"), "").unwrap();
        fs::write(
            dir.path().join("autopack.lock"),
            r#"{"version":1,"tools":{"poetry":"1.8.3"}}"#,
        )
        .unwrap();
        let dockerfile = render(dir.path());
        assert!(!dockerfile.contains("/opt/poetry"), "{dockerfile}");
    }

    #[test]
    fn release_versions_are_recognised() {
        for version in [
            "1.8.3",
            "2",
            "2.0.0b1",
            "2.0.0rc2",
            "1.8.3+local.7",
            "1!2.0",
            "2.1.0.post1",
            "2.1.0.dev3",
            "2.0.0a1.post2.dev3",
        ] {
            assert!(is_release_version(version), "{version}");
        }
        for version in [
            "", "latest", "v1.8.3", "1garbage", "1.8.3garbage", "1.8.", "1..8", "1.8b",
            "1.8.post", "1.8+", "1.8+a..b", "1.8+Local", "!1.8", "x!1.8", "1_8", "1.8-1",
            "1.8 3", "1.8'", "1.8;x", "1.8$(x)",
        ] {
            assert!(!is_release_version(version), "{version}");
        }
    }
}
