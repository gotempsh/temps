// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sending a build to Docker and following its answer to the end, also when
//! the connection breaks before the answer is complete.
//!
//! Docker reports a build only through the stream that carries its output. When
//! that stream breaks, the build may have finished or not, and the image name
//! does not tell: an earlier build can have left another image under it. Two
//! things settle it. BuildKit reports the ID of the image it exported and
//! tagged, once, as its last message: when that ID arrived and is the image the
//! name points at, this build produced it. Otherwise the build runs once more,
//! which costs little when it had finished, because its layers are cached.
//!
//! The legacy builder reports an ID at the end of every stage, before the image
//! is tagged, so there an ID proves nothing and the build always runs again.
//!
//! A build whose Dockerfile mounts a secret does not come through here: its
//! gRPC solve answers with one result, not with a stream (see
//! [`super::secret_mounts`]).

use super::build_dns::BuildDnsWatch;
use super::build_failure::build_stream_error_text;
use super::build_history::SecretHistoryCleanup;
use super::build_output::{BuildOutput, StreamKey};
use super::secret_mounts::emit_buildkit_status;
use super::DockerRuntime;
use crate::build_timings::BuildStepTimer;
use crate::{BuildOutputSecrets, BuildRequest, BuilderError};
use bollard::models::{BuildInfo, BuildInfoAux};
use bollard::query_parameters::BuildImageOptions;
use bollard::Docker;
use futures::{Stream, StreamExt};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Between a broken connection and the second run, so a daemon that is
/// restarting its listener has a moment to come back.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// How Docker's answer to one build request ended.
#[derive(Debug, PartialEq, Eq)]
enum BuildEnd {
    /// The answer is complete and reports no error.
    Finished,
    /// Docker reported that the build failed.
    Failed(String),
    /// Docker refused the request, or could not be reached to send it.
    Refused(String),
    /// The connection broke while the answer was being read, so the build's
    /// result is unknown.
    Broke {
        error: String,
        /// The image BuildKit had reported exporting and tagging by then.
        image_id: Option<String>,
    },
}

/// Whether `error` means the connection broke while Docker was answering. A
/// failure Docker reports, a refused request, an unreachable daemon and a
/// timeout are answers, not broken connections.
fn is_broken_connection(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::IOError { .. } | bollard::errors::Error::HyperResponseError { .. }
    )
}

/// Write a build's output to `output` until its stream ends.
async fn follow_build<S>(
    mut stream: S,
    use_buildkit: bool,
    output: &mut BuildOutput,
    step_timer: &mut BuildStepTimer,
    dns_watch: &mut BuildDnsWatch,
) -> BuildEnd
where
    S: Stream<Item = Result<BuildInfo, bollard::errors::Error>> + Unpin,
{
    let legacy_stream: StreamKey = (String::new(), 0);
    let mut image_id = None;
    while let Some(message) = stream.next().await {
        let info = match message {
            Ok(info) => info,
            Err(error) => {
                let text = build_stream_error_text(&error);
                return if is_broken_connection(&error) {
                    BuildEnd::Broke {
                        error: text,
                        image_id,
                    }
                } else {
                    BuildEnd::Refused(text)
                };
            }
        };
        if let Some(text) = info.stream {
            dns_watch.observe_stream(&text);
            output.chunk(legacy_stream.clone(), &text).await;
        }
        if let Some(BuildInfoAux::BuildKit(ref status)) = info.aux {
            step_timer.observe_vertices(&status.vertexes);
        }
        if let Some(detail) = info.error_detail {
            return BuildEnd::Failed(
                detail
                    .message
                    .unwrap_or_else(|| "Unknown build error".to_string()),
            );
        }
        match info.aux {
            Some(BuildInfoAux::BuildKit(status)) => {
                emit_buildkit_status(&status, output, dns_watch).await;
            }
            Some(BuildInfoAux::Default(image)) if use_buildkit => image_id = image.id,
            Some(BuildInfoAux::Default(_)) | None => {}
        }
    }
    BuildEnd::Finished
}

/// Whether the image `image_name` points at now is `image_id`.
async fn names_image(docker: &Docker, image_name: &str, image_id: &str) -> bool {
    match docker.inspect_image(image_name).await {
        Ok(image) => image.id.as_deref() == Some(image_id),
        Err(error) => {
            warn!(
                image = %image_name,
                "Could not inspect the image of a build whose connection broke: {error}"
            );
            false
        }
    }
}

impl DockerRuntime {
    /// Build `request` with `options` and write the build's log, running the
    /// build once more when the connection to Docker breaks before the result is
    /// known (see the module documentation).
    ///
    /// `start_time` is the build's, for its step timings.
    pub(super) async fn run_docker_build(
        &self,
        docker: &Docker,
        options: BuildImageOptions,
        request: &BuildRequest,
        output_secrets: &BuildOutputSecrets,
        output: &mut BuildOutput,
        start_time: Instant,
    ) -> Result<(), BuilderError> {
        let build_start = self.sample_build_start();
        let memory_cap_bytes = i64::from(options.memory.unwrap_or_default());
        // Owed from the first request on, whichever way the build ends.
        let mut history_cleanup = None;
        let mut may_run_again = true;
        loop {
            let context = self
                .create_tar_context_body(
                    request.context_path.clone(),
                    request.dockerfile_path.clone(),
                )
                .await?;
            let mut options = options.clone();
            if self.use_buildkit {
                // A session ID belongs to one build request.
                options.session = Some(uuid::Uuid::new_v4().to_string());
                history_cleanup
                    .get_or_insert_with(|| SecretHistoryCleanup::new(request, output_secrets));
            }
            let mut step_timer = BuildStepTimer::redacting(output_secrets.redactor.clone());
            let mut dns_watch = BuildDnsWatch::default();
            // The configured registry's credentials, so a `FROM` image in a
            // private registry can be pulled: the daemon does not read the
            // host's `docker login` for an API build.
            let stream = docker.build_image(
                options,
                request.registry_credentials.docker_credentials(),
                Some(bollard::body_try_stream(context)),
            );
            let end = follow_build(
                stream,
                self.use_buildkit,
                output,
                &mut step_timer,
                &mut dns_watch,
            )
            .await;
            output.finish().await;

            let failure = match end {
                BuildEnd::Finished => None,
                BuildEnd::Failed(error) => Some(("ERROR: ", error)),
                BuildEnd::Refused(error) => Some(("ERROR: Build failed: ", error)),
                BuildEnd::Broke { error, image_id } => {
                    let error = output.redact(&error).into_owned();
                    let built = match image_id {
                        Some(id) => names_image(docker, &request.image_name, &id)
                            .await
                            .then_some(id),
                        None => None,
                    };
                    if let Some(id) = built {
                        warn!(
                            image = %request.image_name,
                            image_id = %id,
                            "The connection to Docker broke after the build finished: {error}"
                        );
                        output
                            .line(&format!(
                                "WARNING: The connection to Docker broke at the end of the build \
                                 ({error}). Docker had already reported this build's image, {id}, \
                                 and it is there, so the build succeeded.\n"
                            ))
                            .await;
                        None
                    } else if may_run_again {
                        may_run_again = false;
                        warn!(
                            image = %request.image_name,
                            "The connection to Docker broke before the build's result was known, \
                             running it again: {error}"
                        );
                        output
                            .line(&format!(
                                "WARNING: The connection to Docker broke before it reported the \
                                 build's result ({error}). Running the build again, once; the \
                                 layers that were finished come from the cache.\n"
                            ))
                            .await;
                        if let Some(cleanup) = &history_cleanup {
                            cleanup.remove_before_next_run(output).await;
                        }
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    } else {
                        Some(("ERROR: Build failed: ", error))
                    }
                }
            };

            let result = match failure {
                None => Ok(()),
                Some((prefix, error)) => {
                    let error = output.redact(&error).into_owned();
                    error!(image = %request.image_name, "Build failed: {error}");
                    // `BuilderError::BuildFailed` adds its own "Build failed:"
                    // prefix, so the error carries the text alone.
                    output.line(&format!("{prefix}{error}\n")).await;
                    let (error, log_notes) = self.classify_build_failure(
                        error,
                        &build_start,
                        memory_cap_bytes,
                        &dns_watch,
                    );
                    if let Some(notes) = log_notes {
                        output.line(&notes).await;
                    }
                    Err(error)
                }
            };
            if let Some(summary) = step_timer.summary(start_time.elapsed()) {
                let summary = output.redact(&summary).into_owned();
                info!(image = %request.image_name, "Build step timings\n{}", summary.trim_end());
                // One deployment log entry per line, like the build output.
                output.lines(&summary).await;
            }
            if let Some(cleanup) = history_cleanup {
                cleanup.report(output).await;
            }
            output.finish().await;
            return result;
        }
    }
}

#[cfg(test)]
mod tests;
