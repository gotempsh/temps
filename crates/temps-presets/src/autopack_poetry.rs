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

/// Apply the Poetry fix-ups to a plan autopack produced for an application
/// whose `autopack.lock`, if any, is `lock`. A plan without a `poetry` step
/// is left as it is.
pub(crate) fn carry_poetry(plan: &mut BuildPlan, lock: Option<&Lock>) -> Result<(), String> {
    if plan.step(POETRY_STEP).is_none() {
        return Ok(());
    }

    if let Some(version) = lock.and_then(|lock| lock.tool("poetry")) {
        pin_poetry(plan, version)?;
    }

    let already_carried = plan
        .deploy
        .inputs
        .iter()
        .any(|input| input.step.as_deref() == Some(POETRY_STEP));
    if !already_carried {
        plan.deploy
            .inputs
            .push(Layer::step(POETRY_STEP).including([POETRY_VENV, POETRY_LINK]));
    }
    Ok(())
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

/// A version pip accepts after `==` and `sh` passes through unchanged:
/// starts with a digit, then digits, letters, `.`, `+`, `-`, `_` or `!`.
fn is_release_version(version: &str) -> bool {
    version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-' | b'_' | b'!'))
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
        for version in ["1.8.3", "2.0.0b1", "1.8.3+local", "1!2.0", "2.1.0.post1"] {
            assert!(is_release_version(version), "{version}");
        }
        for version in ["", "latest", "v1.8.3", "1.8 3", "1.8'", "1.8;x", "1.8$(x)"] {
            assert!(!is_release_version(version), "{version}");
        }
    }
}
