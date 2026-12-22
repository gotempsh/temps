// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a stack asked to be run when it is stopped.
//!
//! `docker compose stop` and `down` find a project's containers by their
//! labels, but `pre_stop` hooks and `provider` services are only in the Compose
//! file, which by then may be gone or have been changed by the stack itself.
//! So the part of the validated model they need is recorded when the stack is
//! started, outside anything a container mounts.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bollard::models::ContainerSummaryStateEnum as State;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::warn;
use yaml_serde::Value as YamlValue;

use super::bind_sources::{storage_error, COMPOSE_FILES_DIR};
use super::inputs::ComposeInputs;
use super::{ComposeError, ComposeExecutor};

const RECORDS_DIR: &str = ".stop-hooks";
const SERVICE_LABEL: &str = "com.docker.compose.service";
const HOOKS: &str = "pre_stop";
const PROVIDER: &str = "provider";

/// A Compose model with only what stopping its services takes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopModel(Value);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StopRecord {
    /// The deployment `model` belongs to.
    generation: String,
    model: Option<StopModel>,
    /// The one before it, for when that deployment gives its stack back.
    previous: Option<StopModel>,
}

impl StopModel {
    /// From the output of `docker compose config`, which has every override
    /// applied and every dependency spelled out. `None` when stopping the stack
    /// runs nothing.
    pub(super) fn from_resolved(resolved: &YamlValue) -> Result<Option<Self>, ComposeError> {
        let mut services = Map::new();
        for (name, definition) in resolved
            .get("services")
            .and_then(YamlValue::as_mapping)
            .into_iter()
            .flatten()
        {
            let Some(name) = name.as_str() else { continue };
            let mut service = Map::new();
            for key in ["depends_on", HOOKS, PROVIDER] {
                if let Some(value) = definition.get(key) {
                    let value = serde_json::to_value(value).map_err(|error| {
                        ComposeError::InvalidComposeYaml {
                            compose_source: "resolved Compose config".to_string(),
                            reason: format!("'{key}' of service '{name}': {error}"),
                        }
                    })?;
                    service.insert(key.to_string(), value);
                }
            }
            if !service.contains_key(PROVIDER) {
                // Compose requires one, and never uses it to stop a service.
                service.insert("image".to_string(), Value::from("unused"));
            }
            services.insert(name.to_string(), Value::Object(service));
        }
        let model = Self(serde_json::json!({ "services": services }));
        Ok(model.runs_something().then_some(model))
    }

    fn services(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.0
            .get("services")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
    }

    fn runs_something(&self) -> bool {
        self.services()
            .any(|(_, service)| service.get(HOOKS).is_some() || service.get(PROVIDER).is_some())
    }

    /// Without the hooks of services that do not run: a hook runs inside the
    /// container, and some Compose versions fail when they cannot.
    fn for_running(mut self, running: &BTreeSet<String>) -> Option<Self> {
        let services = self.0.get_mut("services").and_then(Value::as_object_mut);
        for (name, service) in services.into_iter().flatten() {
            if !running.contains(name) {
                if let Some(service) = service.as_object_mut() {
                    service.remove(HOOKS);
                }
            }
        }
        self.runs_something().then_some(self)
    }
}

impl ComposeExecutor {
    /// `generation` is about to be started with `model`.
    pub(super) async fn record_stop_model(
        &self,
        project_name: &str,
        generation: &str,
        model: Option<StopModel>,
    ) -> Result<(), ComposeError> {
        let previous = match self.read_stop_record(project_name).await {
            Ok(Some(record)) if record.generation == generation => record.previous,
            Ok(record) => record.and_then(|record| record.model),
            Err(error) => {
                warn!(project = %project_name, %error, "Cannot read the pre_stop hooks of the previous Compose stack");
                None
            }
        };
        self.write_stop_record(
            project_name,
            &StopRecord {
                generation: generation.to_string(),
                model,
                previous,
            },
        )
        .await
    }

    /// Whether the stack `generation` was to replace is kept, or `generation`
    /// took its place, is decided. Only the hooks of the one that stays are
    /// kept.
    pub(super) async fn settle_stop_model(
        &self,
        project_name: &str,
        generation: &str,
        previous_kept: bool,
    ) {
        let settle = async {
            match self.read_stop_record(project_name).await? {
                Some(record) if record.generation == generation => {
                    let record = if previous_kept {
                        // No longer this deployment's, so repeating it is safe.
                        StopRecord {
                            generation: String::new(),
                            model: record.previous,
                            previous: None,
                        }
                    } else {
                        StopRecord {
                            previous: None,
                            ..record
                        }
                    };
                    self.write_stop_record(project_name, &record).await
                }
                _ => Ok(()),
            }
        };
        let settled: Result<(), ComposeError> = settle.await;
        if let Err(error) = settled {
            warn!(project = %project_name, %error, "Could not update the recorded pre_stop hooks of a Compose stack");
        }
    }

    pub(super) async fn has_stop_model(&self, project_name: &str) -> Result<bool, ComposeError> {
        let record = self.read_stop_record(project_name).await?;
        Ok(record.is_some_and(|record| record.model.is_some()))
    }

    /// Run `docker compose` with `args`, a `stop` or `down`, on the recorded
    /// model, so that Compose runs the hooks as it stops each service. Does
    /// nothing when there are none to run. What the model does not know, such
    /// as networks and volumes, is left to the same command without it.
    pub(super) async fn run_stop_hooks(
        &self,
        project_name: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<(), ComposeError> {
        let record = self.read_stop_record(project_name).await?;
        let Some(model) = record.and_then(|record| record.model) else {
            return Ok(());
        };
        let running = self
            .project_containers(project_name)
            .await?
            .into_iter()
            .filter(|container| container.state == Some(State::RUNNING))
            .filter_map(|container| container.labels?.remove(SERVICE_LABEL))
            .collect();
        let Some(model) = model.for_running(&running) else {
            return Ok(());
        };
        self.require_compose_v2().await?;
        let inputs = ComposeInputs::new(Path::new("/"), "docker-compose.yml")?;
        inputs.set_compose_file(&model.0.to_string()).await?;
        inputs.set_repository_env("").await?;
        let mut command = inputs.command(project_name);
        command.args(args);
        let operation = format!(
            "docker compose {} with pre_stop hooks",
            args.first().copied().unwrap_or_default()
        );
        let output =
            Self::bounded_command_output(command, timeout, project_name, &operation).await?;
        if output.status.success() {
            return Ok(());
        }
        Err(ComposeError::CommandFailed {
            project: project_name.to_string(),
            reason: format!("{operation} failed with status {}", output.status),
        })
    }

    fn stop_record_path(&self, project_name: &str) -> PathBuf {
        self.data_dir
            .join(COMPOSE_FILES_DIR)
            .join(RECORDS_DIR)
            .join(format!("{project_name}.json"))
    }

    async fn read_stop_record(
        &self,
        project_name: &str,
    ) -> Result<Option<StopRecord>, ComposeError> {
        let path = self.stop_record_path(project_name);
        match tokio::fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| storage_error(&path, error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage_error(&path, error)),
        }
    }

    async fn write_stop_record(
        &self,
        project_name: &str,
        record: &StopRecord,
    ) -> Result<(), ComposeError> {
        if record.model.is_none() && record.previous.is_none() {
            return self.forget_stop_model(project_name).await;
        }
        let path = self.stop_record_path(project_name);
        let bytes = serde_json::to_vec(record).map_err(|error| storage_error(&path, error))?;
        let root = self.data_dir.join(COMPOSE_FILES_DIR);
        tokio::fs::create_dir_all(root.join(RECORDS_DIR))
            .await
            .map_err(|error| storage_error(&path, error))?;
        // Before there is anything to read: hooks can hold credentials.
        Self::set_mode(&root, 0o700).await?;
        let temporary = path.with_extension("json.new");
        let write = async {
            tokio::fs::write(&temporary, &bytes).await?;
            tokio::fs::rename(&temporary, &path).await
        };
        write.await.map_err(|error| storage_error(&path, error))
    }

    /// The stack is gone.
    pub(super) async fn forget_stop_model(&self, project_name: &str) -> Result<(), ComposeError> {
        let path = self.stop_record_path(project_name);
        match tokio::fs::remove_file(&path).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(storage_error(&path, error))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::disabled_executor;

    const PROJECT: &str = "temps-1-2";

    fn model(yaml: &str) -> Option<StopModel> {
        StopModel::from_resolved(&yaml_serde::from_str(yaml).unwrap()).unwrap()
    }

    fn hook(command: &str) -> Option<StopModel> {
        model(&format!(
            "services: {{app: {{image: app, pre_stop: [{{command: [{command}]}}]}}}}"
        ))
    }

    #[test]
    fn a_stop_model_holds_what_stopping_takes_and_nothing_else() {
        let model = model(
            "services:\n  app:\n    image: app\n    environment: {TOKEN: secret}\n    \
             profiles: [x]\n    depends_on: {db: {condition: service_started, required: true}}\n    \
             pre_stop:\n      - command: [sh, -c, 'echo $$HOME']\n        environment: {A: 'b$$c'}\n  \
             db: {image: db}\n  model: {provider: {type: model, options: {model: small}}}\n",
        )
        .unwrap();
        assert_eq!(
            model.0,
            serde_json::json!({"services": {
                "app": {
                    "image": "unused",
                    "depends_on": {"db": {"condition": "service_started", "required": true}},
                    "pre_stop": [{"command": ["sh", "-c", "echo $$HOME"], "environment": {"A": "b$$c"}}],
                },
                "db": {"image": "unused"},
                "model": {"provider": {"type": "model", "options": {"model": "small"}}},
            }})
        );
    }

    #[test]
    fn a_stack_without_hooks_has_no_stop_model() {
        assert_eq!(
            model("services: {app: {image: app, depends_on: {db: {}}}}"),
            None
        );
    }

    #[test]
    fn hooks_only_run_in_running_services() {
        let hooks = hook("bye").unwrap();
        let running = BTreeSet::from(["app".to_string()]);
        assert_eq!(hooks.clone().for_running(&running), Some(hooks.clone()));
        assert_eq!(hooks.for_running(&BTreeSet::new()), None);
        // A provider is not a container.
        let provider = model("services: {db: {provider: {type: model}}}").unwrap();
        assert!(provider.for_running(&BTreeSet::new()).is_some());
    }

    async fn current(executor: &ComposeExecutor) -> Option<StopModel> {
        let record = executor.read_stop_record(PROJECT).await.unwrap();
        record.and_then(|record| record.model)
    }

    #[tokio::test]
    async fn a_stack_that_is_given_back_keeps_its_own_hooks() {
        let data_dir = tempfile::tempdir().unwrap();
        let executor = disabled_executor(data_dir.path().to_path_buf());
        executor
            .record_stop_model(PROJECT, "one", hook("first"))
            .await
            .unwrap();
        // The next one has none; it still knows those it replaces.
        executor
            .record_stop_model(PROJECT, "two", None)
            .await
            .unwrap();
        assert_eq!(current(&executor).await, None);
        // Another deployment's failure changes nothing.
        executor.settle_stop_model(PROJECT, "one", true).await;
        assert_eq!(current(&executor).await, None);
        for _ in 0..2 {
            executor.settle_stop_model(PROJECT, "two", true).await;
            assert_eq!(current(&executor).await, hook("first"));
        }

        executor
            .record_stop_model(PROJECT, "three", hook("third"))
            .await
            .unwrap();
        assert_eq!(current(&executor).await, hook("third"));
        executor.forget_stop_model(PROJECT).await.unwrap();
        assert!(!executor.has_stop_model(PROJECT).await.unwrap());
    }

    #[tokio::test]
    async fn the_hooks_of_a_replaced_stack_are_deleted() {
        let data_dir = tempfile::tempdir().unwrap();
        let executor = disabled_executor(data_dir.path().to_path_buf());
        let path = executor.stop_record_path(PROJECT);
        for (generation, model) in [("one", hook("first")), ("two", hook("second"))] {
            executor
                .record_stop_model(PROJECT, generation, model)
                .await
                .unwrap();
        }
        assert!(std::fs::read_to_string(&path).unwrap().contains("first"));
        executor.settle_stop_model(PROJECT, "two", false).await;
        assert!(!std::fs::read_to_string(&path).unwrap().contains("first"));
        assert_eq!(current(&executor).await, hook("second"));

        executor
            .record_stop_model(PROJECT, "three", None)
            .await
            .unwrap();
        executor.settle_stop_model(PROJECT, "three", false).await;
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_temps_user_can_read_recorded_hooks() {
        use std::os::unix::fs::PermissionsExt;
        let data_dir = tempfile::tempdir().unwrap();
        let executor = disabled_executor(data_dir.path().to_path_buf());
        executor
            .record_stop_model(PROJECT, "one", hook("first"))
            .await
            .unwrap();
        let root = data_dir.path().join(COMPOSE_FILES_DIR);
        let mode = std::fs::metadata(root).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// Stopping without them would skip hooks nobody then hears about.
    #[tokio::test]
    async fn hooks_that_cannot_be_read_are_an_error_that_names_the_file() {
        let data_dir = tempfile::tempdir().unwrap();
        let executor = disabled_executor(data_dir.path().to_path_buf());
        let path = executor.stop_record_path(PROJECT);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let error = executor
            .run_stop_hooks(PROJECT, &["stop"], Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
        // A deployment replaces it.
        executor
            .record_stop_model(PROJECT, "two", hook("second"))
            .await
            .unwrap();
        assert_eq!(current(&executor).await, hook("second"));
    }
}
