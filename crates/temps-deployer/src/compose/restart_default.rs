// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The restart policy Temps gives a service whose Compose files set none.
//!
//! Compose's own default is `no`, so such a service stays down after the host
//! reboots or the Docker daemon restarts. What each policy does instead:
//!
//! | policy           | exit 0       | exit 1       | daemon restart or reboot              |
//! |------------------|--------------|--------------|---------------------------------------|
//! | `on-failure`     | stays exited | starts again | only if stopping it gave a failure    |
//! | `unless-stopped` | starts again | starts again | starts again, unless it was stopped   |
//! | `always`         | starts again | starts again | starts again, even if it was stopped  |
//!
//! `on-failure` is not enough for a long-running service: the many servers that
//! exit 0 on `SIGTERM` would stay down after a reboot, and Docker documents that
//! it does not cover daemon restarts at all. `unless-stopped` is, but it would run
//! a finished migration again and again. So it goes only to the services
//! [`ComposeExecutor::readiness_expectations`] already requires to keep running: a
//! clean exit of one of those fails the deployment with or without a policy, so
//! no task that used to complete can start looping. A plain database counts
//! because of its image, see [`super::database_server`].
//!
//! The rest keep Compose's default. Nothing in the file tells a worker from a
//! task that takes a while, so the ones still running once the stack is ready
//! are named in the deployment log, with the setting that decides it.

use std::collections::{BTreeMap, BTreeSet};

use yaml_serde::Value as YamlValue;

use super::ComposeExecutor;

/// The policy given to a long-running service that sets none, as Compose and
/// `docker update` spell it.
pub(crate) const DEFAULT_RESTART_POLICY: &str = "unless-stopped";

/// What Temps does about the services whose Compose files set no restart policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RestartDefaults {
    /// Long-running services, which get [`DEFAULT_RESTART_POLICY`].
    pub(crate) applied: BTreeSet<String>,
    /// Services that may be workers or one-shot tasks, left as they are.
    pub(crate) undecided: BTreeSet<String>,
}

impl RestartDefaults {
    /// Tell the user which of the `running` services will not come back after a
    /// reboot, and what to write so they do.
    pub(super) fn undecided_warning<'a>(
        &self,
        running: impl IntoIterator<Item = &'a str>,
    ) -> Option<String> {
        let services: BTreeSet<&str> = running
            .into_iter()
            .filter(|service| self.undecided.contains(*service))
            .collect();
        if services.is_empty() {
            return None;
        }
        let names = services
            .iter()
            .map(|service| format!("'{service}'"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "No restart policy is set for Compose service(s) {names}, and Temps cannot tell \
             whether they are long-running or one-shot tasks, so Docker will not start them again \
             after a crash or a host reboot. Add `restart: {DEFAULT_RESTART_POLICY}` to each one \
             that must keep running, or `restart: \"no\"` to a one-shot task to remove this message."
        ))
    }
}

impl ComposeExecutor {
    /// Sort the services that set no restart policy, in the Compose file or the
    /// inline override, into those that get the default and those left alone. A
    /// document that cannot be read gets no defaults.
    pub(crate) fn restart_defaults(
        compose_content: &str,
        compose_override: Option<&str>,
        routed_services: &[String],
    ) -> RestartDefaults {
        let Some(documents) = Self::merged_documents(compose_content, compose_override) else {
            return RestartDefaults::default();
        };
        // Tasks others wait on to complete, whatever else they declare.
        let mut decided = completion_dependencies(&documents);
        let mut names = BTreeSet::new();
        for (name, definition) in services_of(&documents) {
            names.insert(name.to_string());
            if sets_restart_policy(definition) {
                decided.insert(name.to_string());
            }
        }

        let expectations =
            Self::readiness_expectations(compose_content, compose_override, routed_services);
        let (applied, undecided) = names
            .into_iter()
            .filter(|name| !decided.contains(name))
            .partition(|name| expectations.why_long_running(name).is_some());
        RestartDefaults { applied, undecided }
    }

    /// The Compose file and the inline override with their YAML merge keys
    /// expanded, or `None` when one cannot be read.
    pub(super) fn merged_documents(
        compose_content: &str,
        compose_override: Option<&str>,
    ) -> Option<Vec<YamlValue>> {
        std::iter::once(compose_content)
            .chain(compose_override)
            .map(|document| {
                let mut root = yaml_serde::from_str::<YamlValue>(document).ok()?;
                root.apply_merge().ok()?;
                Some(root)
            })
            .collect()
    }
}

/// Every service definition, in document order.
pub(super) fn services_of(documents: &[YamlValue]) -> impl Iterator<Item = (&str, &YamlValue)> {
    documents
        .iter()
        .filter_map(|root| root.get("services").and_then(YamlValue::as_mapping))
        .flatten()
        .filter_map(|(name, definition)| Some((name.as_str()?, definition)))
}

/// Services another one waits on with `service_completed_successfully`. A later
/// document replaces the condition of the same pair, if it gives one: the short
/// list form means `service_started`.
pub(super) fn completion_dependencies(documents: &[YamlValue]) -> BTreeSet<String> {
    let mut completes: BTreeMap<(&str, &str), bool> = BTreeMap::new();
    for (name, definition) in services_of(documents) {
        let depends_on = definition.get("depends_on");
        let started = depends_on.and_then(YamlValue::as_sequence);
        for dependency in started.into_iter().flatten().filter_map(YamlValue::as_str) {
            completes.insert((name, dependency), false);
        }
        let dependencies = depends_on.and_then(YamlValue::as_mapping);
        for (dependency, settings) in dependencies.into_iter().flatten() {
            let condition = settings.get("condition").and_then(YamlValue::as_str);
            if let (Some(dependency), Some(condition)) = (dependency.as_str(), condition) {
                completes.insert(
                    (name, dependency),
                    condition == "service_completed_successfully",
                );
            }
        }
    }
    completes
        .into_iter()
        .filter(|(_, completes)| *completes)
        .map(|((_, dependency), _)| dependency.to_string())
        .collect()
}

/// Whether a service definition says anything about restarts. Compose reads
/// `deploy.restart_policy` only when `restart` is absent, so adding `restart`
/// would override it.
fn sets_restart_policy(definition: &YamlValue) -> bool {
    let restart = definition
        .get("restart")
        // Compose treats an empty string as not set.
        .is_some_and(|value| !value.is_null() && value.as_str() != Some(""));
    let deploy = definition
        .get("deploy")
        .and_then(|deploy| deploy.get("restart_policy"))
        .is_some_and(|policy| !policy.is_null());
    restart || deploy
}

#[cfg(test)]
mod tests;
