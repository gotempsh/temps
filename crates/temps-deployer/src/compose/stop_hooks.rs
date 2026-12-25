// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a stack asked to be run when it is stopped.
//!
//! `docker compose stop` and `down` find a project's containers by their
//! labels, but `pre_stop` hooks and `provider` services are only in the Compose
//! file, which by then may be gone or have been changed by the stack itself.
//! So every container is started with a label that holds the part of the
//! validated model they need. It cannot be changed afterwards, always belongs
//! to the container it is on, and is gone when that is removed.
//!
//! Containers from versions without the label are stopped with the file they
//! were started from, if nothing in the stack can have written to it.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

use bollard::models::{ContainerSummary, ContainerSummaryStateEnum as State};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::warn;
use yaml_serde::Value as YamlValue;

use super::bind_sources::previous::read_regular_file;
use super::bind_sources::storage_error;
use super::files::USER_OVERRIDE;
use super::inputs::ComposeInputs;
use super::{ComposeError, ComposeExecutor, MAX_RESOLVED_COMPOSE_CONFIG_BYTES};

/// Set by Temps on every container of a stack, over whatever the user's file
/// says. It can hold credentials, like the container's environment.
pub(crate) const ON_STOP_LABEL: &str = "sh.temps.compose.on-stop";

const SERVICE_LABEL: &str = "com.docker.compose.service";
const ONEOFF_LABEL: &str = "com.docker.compose.oneoff";
const CONFIG_FILES_LABEL: &str = "com.docker.compose.project.config_files";
const WORKING_DIR_LABEL: &str = "com.docker.compose.project.working_dir";

const DEPENDS_ON: &str = "depends_on";
const HOOKS: &str = "pre_stop";
const PROVIDER: &str = "provider";

const COMMAND_TIMEOUT: Duration = Duration::from_secs(35);

/// What stopping one service takes, and the services that are no containers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct OnStop {
    service: Map<String, Value>,
    providers: Map<String, Value>,
}

type Services = BTreeMap<String, Map<String, Value>>;

/// What stopping each service takes: those that are containers, then those that
/// are providers.
fn split_services(model: &YamlValue) -> Result<(Services, Map<String, Value>), ComposeError> {
    let mut services = BTreeMap::new();
    let mut providers = Map::new();
    for (name, definition) in model
        .get("services")
        .and_then(YamlValue::as_mapping)
        .into_iter()
        .flatten()
    {
        let Some(name) = name.as_str() else { continue };
        let mut service = Map::new();
        for key in [DEPENDS_ON, HOOKS, PROVIDER] {
            if let Some(value) = definition.get(key) {
                let value = serde_json::to_value(value).map_err(|error| {
                    ComposeError::InvalidComposeYaml {
                        compose_source: "Compose file".to_string(),
                        reason: format!("'{key}' of service '{name}': {error}"),
                    }
                })?;
                service.insert(key.to_string(), value);
            }
        }
        if service.contains_key(PROVIDER) {
            providers.insert(name.to_string(), Value::Object(service));
        } else {
            services.insert(name.to_string(), service);
        }
    }
    Ok((services, providers))
}

/// The services of a resolved model that Compose runs a provider for.
pub(super) fn providers(resolved: &YamlValue) -> Result<Map<String, Value>, ComposeError> {
    split_services(resolved).map(|(_, providers)| providers)
}

/// By service. Empty when stopping the stack runs nothing.
fn on_stop(model: &YamlValue) -> Result<BTreeMap<String, OnStop>, ComposeError> {
    let (services, providers) = split_services(model)?;
    if providers.is_empty() && !services.values().any(|service| service.contains_key(HOOKS)) {
        return Ok(BTreeMap::new());
    }
    Ok(services
        .into_iter()
        .map(|(name, service)| {
            let providers = providers.clone();
            (name, OnStop { service, providers })
        })
        .collect())
}

/// The value of [`ON_STOP_LABEL`] for every service that needs one, from the
/// output of `docker compose config`, which has every override applied and
/// every dependency spelled out.
pub(super) fn on_stop_labels(
    resolved: &YamlValue,
) -> Result<HashMap<String, String>, ComposeError> {
    on_stop(resolved)?
        .into_iter()
        .map(|(name, on_stop)| match serde_json::to_string(&on_stop) {
            Ok(value) => Ok((name, value)),
            Err(error) => Err(ComposeError::InvalidComposeYaml {
                compose_source: "resolved Compose config".to_string(),
                reason: format!("what stopping service '{name}' runs: {error}"),
            }),
        })
        .collect()
}

/// A Compose model with only what stopping these containers takes. `None` when
/// that runs nothing.
fn stop_model(
    containers: Vec<(String, bool, OnStop)>,
    mut providers: Map<String, Value>,
) -> Option<Value> {
    let mut services = Map::new();
    for (name, running, on_stop) in containers {
        providers.extend(on_stop.providers);
        let mut service = on_stop.service;
        if !running {
            // A hook runs inside its container, and some Compose versions
            // fail when it cannot.
            service.remove(HOOKS);
            if services.contains_key(&name) {
                continue;
            }
        }
        // Compose requires one, and never uses it to stop a service.
        service.insert("image".to_string(), Value::from("unused"));
        services.insert(name, Value::Object(service));
    }
    services.extend(providers);
    // Compose refuses a dependency it does not know.
    let known: Vec<String> = services.keys().cloned().collect();
    for service in services.values_mut() {
        match service.get_mut(DEPENDS_ON) {
            Some(Value::Object(all)) => all.retain(|name, _| known.contains(name)),
            Some(Value::Array(all)) => {
                all.retain(|name| known.iter().any(|known| name.as_str() == Some(known)))
            }
            _ => {}
        }
    }
    let runs_something = services
        .values()
        .any(|service| service.get(HOOKS).is_some() || service.get(PROVIDER).is_some());
    runs_something.then(|| serde_json::json!({ "services": services }))
}

/// Where Compose found the file a container was started from.
enum StartedFrom<'a> {
    /// The files of a preparation, which are never in the project directory.
    Prepared,
    /// A version that ran Compose on the project directory itself.
    ProjectFile {
        file: &'a Path,
        /// With a separate override, which may change the hooks.
        overridden: bool,
    },
    Unknown,
}

/// Compose sets these labels itself, whatever the Compose file says. That
/// matters because [`ON_STOP_LABEL`] says nothing on a container from a version
/// that did not set it.
fn started_from(labels: &HashMap<String, String>) -> StartedFrom<'_> {
    let (Some(files), Some(working_dir)) = (
        labels.get(CONFIG_FILES_LABEL),
        labels.get(WORKING_DIR_LABEL),
    ) else {
        return StartedFrom::Unknown;
    };
    if Path::new(files).starts_with(working_dir) {
        StartedFrom::ProjectFile {
            // The user's Compose file comes first.
            file: Path::new(files.split(',').next().unwrap_or_default()),
            overridden: files.contains(USER_OVERRIDE),
        }
    } else {
        StartedFrom::Prepared
    }
}

impl ComposeExecutor {
    /// Run `docker compose` with `args`, a `stop` or `down`, on what the
    /// project's containers want run when they stop, so that Compose runs it as
    /// it stops each service. Does nothing when there is nothing to run.
    ///
    /// The caller runs the same command without the model afterwards, for the
    /// networks and volumes this does not know, and because a hook that fails
    /// must not keep a stack running: that is only reported.
    pub(super) async fn run_stop_hooks(&self, project_name: &str, args: &[&str]) {
        if let Err(error) = self.try_run_stop_hooks(project_name, args).await {
            warn!(project = %project_name, %error, "Not every pre_stop hook of a Compose stack ran; stopping it without them");
        }
    }

    async fn try_run_stop_hooks(
        &self,
        project_name: &str,
        args: &[&str],
    ) -> Result<(), ComposeError> {
        let mut containers = Vec::new();
        for container in self.project_containers(project_name).await? {
            containers.extend(self.on_stop_of(project_name, container).await?);
        }
        let Some(model) = stop_model(containers, Map::new()) else {
            return Ok(());
        };
        self.compose_on_model(project_name, args, &model).await
    }

    /// Stop the providers of a stack and nothing else of it.
    pub(super) async fn stop_providers(&self, project_name: &str, providers: Map<String, Value>) {
        let Some(model) = stop_model(Vec::new(), providers) else {
            return;
        };
        if let Err(error) = self.compose_on_model(project_name, &["down"], &model).await {
            warn!(project = %project_name, %error, "Could not stop the providers of a Compose stack");
        }
    }

    /// Stop the `providers` a failed deployment may have started, except those
    /// the stack it did not replace has too: Compose knows a provider by its
    /// project and service, so stopping one takes it from both. When that stack
    /// does not say which it has, none is stopped.
    pub(super) async fn stop_added_providers(
        &self,
        project_name: &str,
        generation: &str,
        mut providers: Map<String, Value>,
    ) {
        if providers.is_empty() {
            return;
        }
        match self.providers_in_use(project_name, generation).await {
            Ok(Some(in_use)) => providers.retain(|name, _| !in_use.contains_key(name)),
            Ok(None) => {
                warn!(project = %project_name, "The previous Compose stack is from an earlier version and does not say which providers it uses; those of the failed deployment were not stopped");
                return;
            }
            Err(error) => {
                warn!(project = %project_name, %error, "Cannot tell which providers the previous Compose stack uses; those of the failed deployment were not stopped");
                return;
            }
        }
        self.stop_providers(project_name, providers).await;
    }

    /// The providers of the stack that `generation` did not replace. `None` when
    /// a container of it was started by a version that did not record them.
    pub(super) async fn providers_in_use(
        &self,
        project_name: &str,
        generation: &str,
    ) -> Result<Option<Map<String, Value>>, ComposeError> {
        let mut in_use = Map::new();
        let previous = self
            .containers_of_previous_stack(project_name, generation)
            .await?;
        for container in previous {
            let recorded = container
                .labels
                .as_ref()
                .is_some_and(|labels| matches!(started_from(labels), StartedFrom::Prepared));
            if !recorded {
                return Ok(None);
            }
            if let Some((_, _, on_stop)) = self.on_stop_of(project_name, container).await? {
                in_use.extend(on_stop.providers);
            }
        }
        Ok(Some(in_use))
    }

    async fn compose_on_model(
        &self,
        project_name: &str,
        args: &[&str],
        model: &Value,
    ) -> Result<(), ComposeError> {
        self.require_compose_v2().await?;
        let inputs = ComposeInputs::new(Path::new("/"), "docker-compose.yml")?;
        inputs.set_compose_file(&model.to_string()).await?;
        inputs.set_repository_env("").await?;
        let mut command = inputs.command(project_name);
        command.args(args);
        let operation = format!(
            "docker compose {} with pre_stop hooks",
            args.first().copied().unwrap_or_default()
        );
        let output =
            Self::bounded_command_output(command, COMMAND_TIMEOUT, project_name, &operation)
                .await?;
        if output.status.success() {
            return Ok(());
        }
        Err(ComposeError::CommandFailed {
            project: project_name.to_string(),
            reason: format!("{operation} failed with status {}", output.status),
        })
    }

    /// The service a container belongs to, whether it runs, and what stopping
    /// it takes.
    async fn on_stop_of(
        &self,
        project_name: &str,
        container: ContainerSummary,
    ) -> Result<Option<(String, bool, OnStop)>, ComposeError> {
        let labels = container.labels.unwrap_or_default();
        let Some(service) = labels.get(SERVICE_LABEL) else {
            return Ok(None);
        };
        if labels.get(ONEOFF_LABEL).map(String::as_str) == Some("True") {
            return Ok(None);
        }
        let on_stop = match started_from(&labels) {
            StartedFrom::Prepared => match labels.get(ON_STOP_LABEL).map(String::as_str) {
                None | Some("") => OnStop::default(),
                Some(value) => serde_json::from_str(value).map_err(|error| {
                    ComposeError::Docker(format!(
                        "label '{ON_STOP_LABEL}' of service '{service}' of '{project_name}': \
                         {error}"
                    ))
                })?,
            },
            StartedFrom::ProjectFile { file, overridden } => self
                .on_stop_in_project_file(project_name, file, overridden)
                .await?
                .remove(service)
                .unwrap_or_default(),
            StartedFrom::Unknown => OnStop::default(),
        };
        let running = container.state == Some(State::RUNNING);
        Ok(Some((service.clone(), running, on_stop)))
    }

    /// From the file an earlier version validated and started the stack from.
    /// It is not used when a container can write to it.
    async fn on_stop_in_project_file(
        &self,
        project_name: &str,
        file: &Path,
        overridden: bool,
    ) -> Result<BTreeMap<String, OnStop>, ComposeError> {
        let refused = |reason: &str| ComposeError::CommandFailed {
            project: project_name.to_string(),
            reason: format!(
                "pre_stop hooks in {}, which an earlier version of Temps started the stack from, \
                 are not run: {reason}. They run again after the next deployment",
                file.display()
            ),
        };
        // A checkout is deleted when its deployment ends.
        if !file.exists() {
            return Ok(BTreeMap::new());
        }
        // Before it is opened: it could be anything.
        if self.a_container_can_write(file).await? {
            return Err(refused("a container can write to the file"));
        }
        if overridden {
            return Err(refused("they may be changed by an override"));
        }
        let content = read_regular_file(file, MAX_RESOLVED_COMPOSE_CONFIG_BYTES as u64)
            .map_err(|error| storage_error(file, error))?;
        let mut model: YamlValue =
            yaml_serde::from_slice(&content).map_err(|error| storage_error(file, error))?;
        model
            .apply_merge()
            .map_err(|error| storage_error(file, error))?;
        let services = on_stop(&model)?;
        // It was resolved before it was written, so a variable is not expected,
        // and its value is not known here.
        let unresolved = |value: &Value| value.to_string().replace("$$", "").contains('$');
        if services.values().any(|on_stop| {
            on_stop.service.get(HOOKS).is_some_and(unresolved)
                || on_stop.providers.values().any(unresolved)
        }) {
            return Err(refused("they use variables"));
        }
        Ok(services)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(yaml: &str) -> BTreeMap<String, OnStop> {
        on_stop_labels(&yaml_serde::from_str(yaml).unwrap())
            .unwrap()
            .into_iter()
            .map(|(name, value)| (name, serde_json::from_str(&value).unwrap()))
            .collect()
    }

    fn model(containers: &[(&str, bool)], labels: &BTreeMap<String, OnStop>) -> Option<Value> {
        stop_model(
            containers
                .iter()
                .map(|(name, running)| (name.to_string(), *running, labels[*name].clone()))
                .collect(),
            Map::new(),
        )
    }

    const STACK: &str = "services:\n  app:\n    image: app\n    environment: {TOKEN: secret}\n    \
        profiles: [x]\n    depends_on: {db: {condition: service_started, required: true}}\n    \
        pre_stop:\n      - command: [sh, -c, 'echo $$HOME']\n        environment: {A: 'b$$c'}\n  \
        db: {image: db}\n  small: {provider: {type: model, options: {model: small}}}\n";

    #[test]
    fn a_stop_model_holds_what_stopping_takes_and_nothing_else() {
        assert_eq!(
            model(&[("app", true), ("db", true)], &labels(STACK)),
            Some(serde_json::json!({"services": {
                "app": {
                    "image": "unused",
                    "depends_on": {"db": {"condition": "service_started", "required": true}},
                    "pre_stop": [{"command": ["sh", "-c", "echo $$HOME"], "environment": {"A": "b$$c"}}],
                },
                "db": {"image": "unused"},
                "small": {"provider": {"type": "model", "options": {"model": "small"}}},
            }}))
        );
    }

    #[test]
    fn a_stack_without_hooks_runs_nothing() {
        assert!(labels("services: {app: {image: app, depends_on: {db: {}}}, db: {}}").is_empty());
    }

    #[test]
    fn hooks_only_run_in_running_containers() {
        let hooks = labels("services: {app: {image: app, pre_stop: [{command: [bye]}]}}");
        assert_eq!(model(&[("app", false)], &hooks), None);
        // One replica that stopped does not take the hook from the others.
        for order in [[true, false], [false, true]] {
            let containers = order.map(|running| ("app", running));
            let model = model(&containers, &hooks).unwrap();
            assert!(model["services"]["app"]["pre_stop"].is_array(), "{model}");
        }
    }

    #[test]
    fn dependencies_without_a_container_are_left_out() {
        let app = model(&[("app", true)], &labels(STACK)).unwrap();
        assert_eq!(app["services"]["app"]["depends_on"], serde_json::json!({}));
        let short =
            labels("services: {app: {depends_on: [db, gone], pre_stop: []}, db: {}, gone: {}}");
        let short = model(&[("app", true), ("db", true)], &short).unwrap();
        assert_eq!(
            short["services"]["app"]["depends_on"],
            serde_json::json!(["db"])
        );
    }

    /// A user can give a container the label, but only Compose says which
    /// files it started from.
    #[test]
    fn the_label_only_counts_when_temps_set_it() {
        let labels = |files: &str| {
            HashMap::from([
                (CONFIG_FILES_LABEL.to_string(), files.to_string()),
                (WORKING_DIR_LABEL.to_string(), "/data/app".to_string()),
            ])
        };
        assert!(matches!(
            started_from(&labels(
                "/tmp/inputs/docker-compose.yml,/tmp/inputs/more.yml"
            )),
            StartedFrom::Prepared
        ));
        match started_from(&labels("/data/app/compose.yml,/data/app/more.yml")) {
            StartedFrom::ProjectFile { file, overridden } => {
                assert_eq!(file, Path::new("/data/app/compose.yml"));
                assert!(!overridden);
            }
            _ => panic!("started from the project directory"),
        }
        assert!(matches!(
            started_from(&labels(
                "/data/app/compose.yml,/data/app/docker-compose.temps-override.yml"
            )),
            StartedFrom::ProjectFile {
                overridden: true,
                ..
            }
        ));
        assert!(matches!(
            started_from(&HashMap::new()),
            StartedFrom::Unknown
        ));
    }
}
