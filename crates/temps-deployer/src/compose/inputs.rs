// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The files one preparation hands to `docker compose`.
//!
//! They are written to a directory of their own instead of the project
//! directory. A stack may mount its project directory (`.:/app`), an inline
//! stack keeps that directory between deployments, and a repository can ship
//! any file name, so nothing found there says who wrote it. Compose is given
//! exactly the files recorded here, by absolute path, and
//! `--project-directory` keeps relative paths in them resolving against the
//! project as before.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::exec::isolated_docker_command;
use super::files::RESERVED_GENERATED_COMPOSE_FILES;
use super::{ComposeError, ComposeExecutor};

const COMPOSE_FILE: &str = "docker-compose.yml";
const REPOSITORY_ENV: &str = ".env";
const TEMPS_ENV: &str = ".env.temps";

/// The Compose files, overrides and env files of one preparation. The
/// directory is private to the Temps user and removed when this is dropped.
#[derive(Debug)]
pub struct ComposeInputs {
    dir: tempfile::TempDir,
    /// Where `docker compose` runs.
    project_dir: PathBuf,
    /// Where Compose resolves relative paths: the user's Compose file's
    /// directory, as when that file is passed itself.
    base_dir: PathBuf,
    /// The generated overrides this preparation has content for.
    overrides: BTreeMap<&'static str, PathBuf>,
    has_temps_env: bool,
    env_files: usize,
    /// The services of the resolved model that are no containers.
    pub(super) providers: Map<String, Value>,
}

impl ComposeInputs {
    /// An empty set of inputs for the project in `project_dir` whose Compose
    /// file is at `compose_file`, relative to it.
    pub fn new(project_dir: &Path, compose_file: &str) -> Result<Self, ComposeError> {
        ComposeExecutor::validate_relative_path(compose_file, "compose_path")?;
        let failed = |path: &Path, error: std::io::Error| ComposeError::FileWriteFailed {
            path: path.display().to_string(),
            reason: format!("failed to prepare the files for docker compose: {error}"),
        };
        let project_dir =
            std::path::absolute(project_dir).map_err(|error| failed(project_dir, error))?;
        let base_dir = match Path::new(compose_file).parent() {
            Some(parent) if !parent.as_os_str().is_empty() => project_dir.join(parent),
            _ => project_dir.clone(),
        };
        let mut builder = tempfile::Builder::new();
        builder.prefix("temps-compose-inputs-");
        // They hold the project's variables.
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let dir = builder
            .tempdir()
            .map_err(|error| failed(&std::env::temp_dir(), error))?;
        Ok(Self {
            dir,
            project_dir,
            base_dir,
            overrides: BTreeMap::new(),
            has_temps_env: false,
            env_files: 0,
            providers: Map::new(),
        })
    }

    async fn write(&self, name: &str, content: &str) -> Result<PathBuf, ComposeError> {
        let path = self.dir.path().join(name);
        tokio::fs::write(&path, content)
            .await
            .map_err(|error| ComposeError::FileWriteFailed {
                path: path.display().to_string(),
                reason: error.to_string(),
            })?;
        Ok(path)
    }

    pub(super) async fn set_compose_file(&self, content: &str) -> Result<(), ComposeError> {
        self.write(COMPOSE_FILE, content).await.map(|_| ())
    }

    /// Set one of [`RESERVED_GENERATED_COMPOSE_FILES`]. Without content it is
    /// not passed to Compose.
    pub(super) async fn set_override(
        &mut self,
        name: &'static str,
        content: &str,
    ) -> Result<(), ComposeError> {
        if content.is_empty() {
            self.overrides.remove(name);
        } else {
            let path = self.write(name, content).await?;
            self.overrides.insert(name, path);
        }
        Ok(())
    }

    pub(super) async fn set_repository_env(&self, content: &str) -> Result<(), ComposeError> {
        self.write(REPOSITORY_ENV, content).await.map(|_| ())
    }

    pub(super) async fn set_temps_env(&mut self, content: &str) -> Result<PathBuf, ComposeError> {
        let path = self.write(TEMPS_ENV, content).await?;
        self.has_temps_env = true;
        Ok(path)
    }

    /// Keep the content a service's `env_file:` was resolved to, and return
    /// where Compose reads it.
    pub(super) async fn add_env_file(&mut self, content: &str) -> Result<PathBuf, ComposeError> {
        let path = self
            .write(&format!("service-{}.env", self.env_files), content)
            .await?;
        self.env_files += 1;
        Ok(path)
    }

    /// The input arguments shared by every `docker compose` command that loads
    /// the model (`build`, `pull`, `config`, `up`), so each sees the same one.
    ///
    /// Generated overrides follow the user's compose file; the secrets
    /// override is last so a repository cannot redirect where secrets land.
    /// Env files are passed repository `.env` first and Temps' `.env.temps`
    /// second: Compose lets a later `--env-file` override an earlier one, and
    /// project variables configured in Temps must win over repository
    /// defaults, the same order configuration resolution uses. The first one
    /// is passed even when there is no repository `.env`: without any
    /// `--env-file` Compose would read whatever `.env` the project directory
    /// holds.
    pub(crate) fn args(&self) -> Vec<String> {
        let input = |name: &str| self.dir.path().join(name).to_string_lossy().into_owned();
        let mut args = vec![
            "--project-directory".to_string(),
            self.base_dir.to_string_lossy().into_owned(),
            "-f".to_string(),
            input(COMPOSE_FILE),
        ];
        for path in RESERVED_GENERATED_COMPOSE_FILES
            .iter()
            .filter_map(|name| self.overrides.get(name))
        {
            args.push("-f".to_string());
            args.push(path.to_string_lossy().into_owned());
        }
        args.push("--env-file".to_string());
        args.push(input(REPOSITORY_ENV));
        if self.has_temps_env {
            args.push("--env-file".to_string());
            args.push(input(TEMPS_ENV));
        }
        args
    }

    /// `docker compose` on these inputs, without the subcommand.
    pub(super) fn command(&self, project_name: &str) -> tokio::process::Command {
        let mut command = isolated_docker_command();
        command
            .args(["compose", "-p", project_name])
            .args(self.args())
            .current_dir(&self.project_dir)
            // Set PWD so compose files using ${PWD} resolve correctly
            .env("PWD", &self.project_dir);
        command
    }

    /// The content passed under `name`, if this preparation has it.
    #[cfg(test)]
    pub(crate) fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join(name)).ok()
    }
}
