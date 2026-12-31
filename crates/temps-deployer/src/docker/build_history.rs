// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing a build's BuildKit history record when it holds a secret.
//!
//! BuildKit keeps a history record of every build (`docker buildx history`),
//! and the record lists every build argument with its value, plus a
//! provenance attestation that repeats them. A secret passed as a build
//! argument (declared with `ARG` only in an earlier stage, or opted in through
//! `.temps.yaml`) would stay readable there until BuildKit expires the record.
//! After such a build, finished, failed or cancelled, Temps deletes that build's
//! record through BuildKit's control API, the same call as `docker buildx history
//! rm`.
//!
//! A record is this build's only when an exporter names this build's image
//! and it holds every secret build argument with exactly the value this build
//! passed. BuildKit gives no closer link, so builds of one image with the same
//! values are not told apart: either removes every such record. A deployment's
//! image name contains its ID, which keeps deployments apart. Image names are
//! compared as Docker resolves them, because the daemon records the name it was
//! given fully qualified (`app:1` as `docker.io/library/app:1`).

use super::build_output::BuildOutput;
use super::image_builder::docker_build_args;
use super::secret_mounts::{connect_buildkit_control, docker_unix_socket};
use crate::{BuildOutputSecrets, BuildRequest};
use bollard::grpc::build::moby::buildkit::v1::{
    control_client::ControlClient, BuildHistoryRecord, BuildHistoryRequest,
    UpdateBuildHistoryRequest,
};
use std::time::Duration;
use temps_docker_util::image_reference::canonical_image_reference;
use tracing::{info, warn};

/// How long to look for a build's record before giving up.
#[derive(Debug, Clone, Copy)]
struct HistoryLookup {
    /// The whole removal, connecting included.
    timeout: Duration,
    /// How many times to look: BuildKit writes the record as the solve ends,
    /// so it may not be there yet.
    attempts: u32,
    delay: Duration,
}

/// The build ended, so its record is there or about to be.
const AFTER_BUILD: HistoryLookup = HistoryLookup {
    timeout: Duration::from_secs(20),
    attempts: 5,
    delay: Duration::from_millis(500),
};
/// The build was abandoned: BuildKit first has to notice and stop its running
/// step, which can take its whole stop timeout.
const AFTER_CANCEL: HistoryLookup = HistoryLookup {
    timeout: Duration::from_secs(60),
    attempts: 25,
    delay: Duration::from_secs(2),
};

/// What happened to the build's history record.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HistoryCleanup {
    /// These records were deleted.
    Removed(Vec<String>),
    /// No record matched (BuildKit may keep no history on this daemon).
    NotFound,
    /// The removal could not run or failed, for this reason.
    Failed(String),
}

/// Whether `record` is the record of the build that exported `image_name`
/// with these secret build arguments, complete: BuildKit writes a record again
/// when its build ends, so deleting one earlier would not last.
pub(super) fn is_this_builds_record(
    record: &BuildHistoryRecord,
    image_name: &str,
    secret_args: &[(String, String)],
) -> bool {
    let image_name = canonical_image_reference(image_name);
    let exports_image = record.exporters.iter().any(|exporter| {
        exporter.attrs.get("name").is_some_and(|names| {
            names
                .split(',')
                .any(|name| canonical_image_reference(name.trim()) == image_name)
        })
    });
    !secret_args.is_empty()
        && record.completed_at.is_some()
        && exports_image
        && secret_args.iter().all(|(name, value)| {
            record.frontend_attrs.get(&format!("build-arg:{name}")) == Some(value)
        })
}

/// Delete the history record of the build that exported `image_name` with
/// `secret_args` (name and value of each secret build argument passed).
async fn remove_secret_build_history(
    image_name: &str,
    secret_args: &[(String, String)],
    lookup: HistoryLookup,
) -> HistoryCleanup {
    let Some(socket) = docker_unix_socket() else {
        return HistoryCleanup::Failed(
            "the Docker daemon is not reached through a Unix socket, the only way Temps reaches \
             BuildKit's history"
                .to_string(),
        );
    };
    let removal = async {
        let channel = connect_buildkit_control(socket)
            .await
            .map_err(|error| format!("could not connect to BuildKit: {error}"))?;
        let mut control = ControlClient::new(channel);
        for attempt in 1..=lookup.attempts {
            let refs = matching_records(&mut control, image_name, secret_args).await?;
            if !refs.is_empty() {
                for reference in &refs {
                    control
                        .update_build_history(UpdateBuildHistoryRequest {
                            r#ref: reference.clone(),
                            delete: true,
                            ..Default::default()
                        })
                        .await
                        .map_err(|status| {
                            format!(
                                "BuildKit refused to delete history record {reference}: {}",
                                status.message()
                            )
                        })?;
                }
                return Ok(HistoryCleanup::Removed(refs));
            }
            if attempt < lookup.attempts {
                tokio::time::sleep(lookup.delay).await;
            }
        }
        Ok(HistoryCleanup::NotFound)
    };
    match tokio::time::timeout(lookup.timeout, removal).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(reason)) => HistoryCleanup::Failed(reason),
        Err(_) => HistoryCleanup::Failed(format!(
            "BuildKit did not answer within {} seconds",
            lookup.timeout.as_secs()
        )),
    }
}

/// The refs of the records this build left, read from BuildKit's history
/// (bounded by its own retention, 50 records by default).
async fn matching_records(
    control: &mut ControlClient<tonic::transport::Channel>,
    image_name: &str,
    secret_args: &[(String, String)],
) -> Result<Vec<String>, String> {
    let mut events = control
        .listen_build_history(BuildHistoryRequest {
            early_exit: true,
            ..Default::default()
        })
        .await
        .map_err(|status| format!("could not list BuildKit's history: {}", status.message()))?
        .into_inner();
    let mut refs = std::collections::BTreeSet::new();
    loop {
        match events.message().await {
            Ok(Some(event)) => {
                if let Some(record) = event.record {
                    if is_this_builds_record(&record, image_name, secret_args) {
                        refs.insert(record.r#ref);
                    }
                }
            }
            Ok(None) => break,
            Err(status) => {
                return Err(format!(
                    "could not read BuildKit's history: {}",
                    status.message()
                ))
            }
        }
    }
    Ok(refs.into_iter().collect())
}

/// The secret build arguments `request` passes to BuildKit, with the values
/// BuildKit gets, and so records.
fn passed_secret_args(
    request: &BuildRequest,
    secrets: &BuildOutputSecrets,
) -> Vec<(String, String)> {
    let passed = docker_build_args(request, true);
    secrets
        .history_secret_args
        .iter()
        .filter_map(|name| passed.get(name).map(|value| (name.clone(), value.clone())))
        .collect()
}

/// Owes a BuildKit build the removal of its history record, when it passes
/// secret build arguments. Create it before the build starts.
///
/// [`report`](Self::report) does it once the build ended. Cancelling a
/// deployment drops the build future instead, so dropping this without
/// reporting does it from a task of its own.
pub(super) struct SecretHistoryCleanup {
    image_name: String,
    /// Empty when there is nothing to remove.
    secret_args: Vec<(String, String)>,
}

impl SecretHistoryCleanup {
    pub(super) fn new(request: &BuildRequest, secrets: &BuildOutputSecrets) -> Self {
        Self {
            image_name: request.image_name.clone(),
            secret_args: passed_secret_args(request, secrets),
        }
    }

    /// Remove the record a build left when its connection broke, before the
    /// same build runs again. BuildKit may only now be stopping the first run, so
    /// this waits for its record as long as after a cancelled build. What it
    /// cannot remove is left to the removal after the second run, which finds the
    /// records of both and says in the build log when it fails.
    pub(super) async fn remove_before_next_run(&self, output: &mut BuildOutput) {
        if self.secret_args.is_empty() {
            return;
        }
        match remove_secret_build_history(&self.image_name, &self.secret_args, AFTER_CANCEL).await {
            removed @ HistoryCleanup::Removed(_) => {
                report_outcome(&self.image_name, &self.secret_args, removed, output).await;
            }
            HistoryCleanup::NotFound => info!(
                image = %self.image_name,
                "Found no BuildKit history record to remove before running a build again"
            ),
            HistoryCleanup::Failed(reason) => warn!(
                image = %self.image_name,
                reason = %reason,
                "Could not remove a BuildKit history record before running a build again"
            ),
        }
    }

    /// Remove the record and say in the build log what happened and, when it
    /// could not be removed, how to remove it.
    pub(super) async fn report(mut self, output: &mut BuildOutput) {
        if self.secret_args.is_empty() {
            return;
        }
        let outcome =
            remove_secret_build_history(&self.image_name, &self.secret_args, AFTER_BUILD).await;
        // Done: from here on, dropping this has nothing left to do.
        let secret_args = std::mem::take(&mut self.secret_args);
        report_outcome(&self.image_name, &secret_args, outcome, output).await;
    }
}

impl Drop for SecretHistoryCleanup {
    fn drop(&mut self) {
        let secret_args = std::mem::take(&mut self.secret_args);
        if secret_args.is_empty() {
            return;
        }
        let image_name = std::mem::take(&mut self.image_name);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(
                image = %image_name,
                "Could not remove the BuildKit history record of a cancelled build that passed \
                 secret build arguments: the server is stopping"
            );
            return;
        };
        // Bounded by `AFTER_CANCEL`; the build's own log is closed by now.
        runtime.spawn(async move {
            match remove_secret_build_history(&image_name, &secret_args, AFTER_CANCEL).await {
                HistoryCleanup::Removed(refs) => info!(
                    image = %image_name,
                    records = %refs.join(", "),
                    "Removed the BuildKit history record of a cancelled build that passed secret \
                     build arguments"
                ),
                // Cancelled before BuildKit started it, or no history is kept.
                HistoryCleanup::NotFound => info!(
                    image = %image_name,
                    "Found no BuildKit history record to remove for a cancelled build that passed \
                     secret build arguments"
                ),
                HistoryCleanup::Failed(reason) => warn!(
                    image = %image_name,
                    reason = %reason,
                    "Could not remove the BuildKit history record of a cancelled build that \
                     passed secret build arguments; remove it with `docker buildx history rm`"
                ),
            }
        });
    }
}

/// Say in the build log and the server log what happened to the record.
async fn report_outcome(
    image_name: &str,
    secret_args: &[(String, String)],
    outcome: HistoryCleanup,
    output: &mut BuildOutput,
) {
    let names = secret_args
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    match outcome {
        HistoryCleanup::Removed(refs) => {
            info!(
                image = %image_name,
                records = %refs.join(", "),
                "Removed the BuildKit history record of a build that passed secret build arguments"
            );
            output
                .line(&format!(
                    "Removed this build's BuildKit history record ({}), which listed the values \
                     of the secret build arguments {names}. Temps removes it after every build \
                     it passes a secret build argument to.\n",
                    refs.join(", ")
                ))
                .await;
        }
        HistoryCleanup::NotFound => {
            warn!(
                image = %image_name,
                "Found no BuildKit history record to remove for a build that passed secret build arguments"
            );
            output
                .line(&format!(
                    "WARNING: Found no BuildKit history record of this build to remove. If the \
                     build host keeps build history, a record there may list the values of the \
                     secret build arguments {names}: list them with `docker buildx history ls` \
                     and remove one with `docker buildx history rm <ref>`. Reading secrets with \
                     RUN --mount=type=secret keeps them out of the history.\n"
                ))
                .await;
        }
        HistoryCleanup::Failed(reason) => {
            let reason = output.redact(&reason).into_owned();
            warn!(
                image = %image_name,
                reason = %reason,
                "Could not remove the BuildKit history record of a build that passed secret build arguments"
            );
            output
                .line(&format!(
                    "WARNING: Could not remove this build's BuildKit history record, which lists \
                     the values of the secret build arguments {names}: {reason}. On the build \
                     host, list records with `docker buildx history ls` and remove this one with \
                     `docker buildx history rm <ref>`. Reading secrets with RUN \
                     --mount=type=secret keeps them out of the history.\n"
                ))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::grpc::build::moby::buildkit::v1::Exporter;
    use std::collections::HashMap;

    fn record(image: &str, args: &[(&str, &str)]) -> BuildHistoryRecord {
        BuildHistoryRecord {
            r#ref: "ref-1".to_string(),
            frontend_attrs: args
                .iter()
                .map(|(name, value)| (format!("build-arg:{name}"), value.to_string()))
                .chain([("label:built-by".to_string(), "temps".to_string())])
                .collect(),
            exporters: vec![Exporter {
                r#type: "moby".to_string(),
                attrs: HashMap::from([("name".to_string(), image.to_string())]),
            }],
            completed_at: Some(Default::default()),
            ..Default::default()
        }
    }

    fn secret(name: &str, value: &str) -> (String, String) {
        (name.to_string(), value.to_string())
    }

    #[test]
    fn only_secret_arguments_passed_with_a_value_are_looked_for() {
        let request = BuildRequest {
            pull_base_images: false,
            cache_from: Vec::new(),
            image_name: "app:1".to_string(),
            context_path: "/tmp".into(),
            dockerfile_path: None,
            build_args: HashMap::from([
                ("API_KEY".to_string(), "value-one-123456".to_string()),
                ("EMPTY".to_string(), String::new()),
                ("PUBLIC".to_string(), "public".to_string()),
                ("OVERRIDDEN".to_string(), "value-replaced".to_string()),
            ]),
            build_args_buildkit: HashMap::from([
                ("ONLY_BUILDKIT".to_string(), "value-three-99999".to_string()),
                ("OVERRIDDEN".to_string(), "value-buildkit-gets".to_string()),
            ]),
            platform: None,
            log_path: "/tmp/build.log".into(),
            labels: HashMap::new(),
            build_secrets: Default::default(),
            registry_credentials: Default::default(),
        };
        let secrets = BuildOutputSecrets {
            history_secret_args: vec![
                "API_KEY".to_string(),
                "EMPTY".to_string(),
                "WITHHELD".to_string(),
                "ONLY_BUILDKIT".to_string(),
                "OVERRIDDEN".to_string(),
            ],
            ..Default::default()
        };
        assert_eq!(
            passed_secret_args(&request, &secrets),
            vec![
                secret("API_KEY", "value-one-123456"),
                secret("ONLY_BUILDKIT", "value-three-99999"),
                secret("OVERRIDDEN", "value-buildkit-gets"),
            ]
        );
        assert!(passed_secret_args(&request, &BuildOutputSecrets::default()).is_empty());
    }

    #[test]
    fn only_the_record_of_this_image_with_these_secret_values_is_this_builds() {
        let image = "temps-project-7:deployment-42";
        let args = [secret("API_KEY", "value-one-123456")];
        assert!(is_this_builds_record(
            &record(image, &[("API_KEY", "value-one-123456"), ("PUBLIC", "x")]),
            image,
            &args
        ));
        // Several tags in one exporter.
        assert!(is_this_builds_record(
            &record(
                &format!("other:tag,{image}"),
                &[("API_KEY", "value-one-123456")]
            ),
            image,
            &args
        ));
        // The daemon records the name fully qualified.
        assert!(is_this_builds_record(
            &record(
                &format!("docker.io/library/{image}"),
                &[("API_KEY", "value-one-123456")]
            ),
            image,
            &args
        ));
        assert!(is_this_builds_record(
            &record(
                "docker.io/library/temps-project-7:latest",
                &[("API_KEY", "value-one-123456")]
            ),
            "temps-project-7",
            &args
        ));
        // Another build of another image, even with the same secret.
        assert!(!is_this_builds_record(
            &record(
                "temps-project-7:deployment-41",
                &[("API_KEY", "value-one-123456")]
            ),
            image,
            &args
        ));
        // The same image name built with another value: not this build.
        assert!(!is_this_builds_record(
            &record(image, &[("API_KEY", "value-two-654321")]),
            image,
            &args
        ));
        // A record without the secret argument.
        assert!(!is_this_builds_record(&record(image, &[]), image, &args));
        // Still running: BuildKit would write the record again.
        let mut running = record(image, &[("API_KEY", "value-one-123456")]);
        running.completed_at = None;
        assert!(!is_this_builds_record(&running, image, &args));
        // Nothing to look for: never a match.
        assert!(!is_this_builds_record(&record(image, &[]), image, &[]));
    }
}
