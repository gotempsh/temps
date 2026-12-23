// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stream the output of a dump container straight into an S3 object.
//!
//! Nothing the size of the dump is stored on the way: not in the container's
//! filesystem, not in Docker's logs, and not in the host's temporary
//! directory, which is often in memory. One upload part is held in memory at
//! a time, and a slow upload slows the dump down through the pipe.

use bollard::container::LogOutput;
use bollard::models::{ContainerCreateBody, HostConfigLogConfig};
use bollard::query_parameters::{
    AttachContainerOptionsBuilder, CreateContainerOptionsBuilder, RemoveContainerOptionsBuilder,
    StartContainerOptions, WaitContainerOptions,
};
use bollard::Docker;
use bytes::Bytes;
use futures::StreamExt;
use temps_docker_util::dump_script::DUMP_SIZE_MARKER;
use temps_docker_util::helper_limits::killed_helper_hint;
use temps_docker_util::RingBuffer;
use tokio::sync::mpsc::Sender;
use tracing::warn;

use super::s3_multipart::{
    upload_produced, MultipartUploadError, ProducedUploadError, UploadTarget,
};

/// Chunks (at most 32 KiB each) waiting for the upload.
const CHANNEL_CAPACITY: usize = 16;
/// How much of the container's stderr an error carries: the end of it.
const STDERR_TAIL_BYTES: usize = 4 * 1024;
/// How long a container may take to exit once its output ended.
const EXIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Tries per S3 request. A dump cannot be rewound, so a request that is given
/// up on costs the whole dump: worth waiting out a storage outage of minutes.
const S3_ATTEMPTS: u32 = 8;
const S3_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);
/// Part size for a dump, and so the memory a large one buffers. A dump's size
/// is unknown until it ends.
///
/// shortcut: a compressed dump may reach 625 GiB (10,000 parts), size the parts
/// from the database's size when one needs more.
pub const DUMP_PART_SIZE: usize = 64 * 1024 * 1024;

/// Why a dump was not stored. No variant leaves an object behind.
#[derive(Debug, thiserror::Error)]
pub enum ContainerDumpError {
    #[error("could not {step} dump container '{container}': {source}")]
    Docker {
        container: String,
        step: &'static str,
        /// Boxed: a bollard error would make every `Result` here large.
        #[source]
        source: Box<bollard::errors::Error>,
    },

    #[error("the dump in container '{container}' failed with exit code {exit_code}: {stderr}")]
    Failed {
        container: String,
        exit_code: i64,
        stderr: String,
    },

    #[error("the output of dump container '{container}' ended after {received} bytes, but it was still running {}s later", EXIT_TIMEOUT.as_secs())]
    StillRunning { container: String, received: u64 },

    /// The connection to Docker ended early, or the script is not
    /// [`temps_docker_util::dump_script::gzip_stdout_script`].
    #[error(
        "only {received} bytes of the dump in container '{container}' were received, of {}",
        .expected.map_or_else(|| "an unreported number".to_string(), |bytes| bytes.to_string())
    )]
    Incomplete {
        container: String,
        received: u64,
        expected: Option<u64>,
    },

    #[error("the upload stopped reading the dump of container '{container}'")]
    UploadStopped { container: String },

    #[error(transparent)]
    Upload(MultipartUploadError),
}

/// Run `body` as container `name` and store its standard output as `target`;
/// return the size. `name` must be new: whatever holds it is removed. The
/// container's command must be a
/// [`gzip_stdout_script`](temps_docker_util::dump_script::gzip_stdout_script).
///
/// The object only appears once the dump succeeded and every byte of it was
/// received. The container is removed and an unfinished upload aborted on
/// every path, including when this future is dropped to cancel it.
pub async fn upload_container_dump(
    docker: &Docker,
    client: &aws_sdk_s3::Client,
    target: UploadTarget<'_>,
    name: &str,
    body: ContainerCreateBody,
) -> Result<u64, ContainerDumpError> {
    let client = aws_sdk_s3::Client::from_conf(
        client
            .config()
            .to_builder()
            .retry_config(
                aws_sdk_s3::config::retry::RetryConfig::standard()
                    .with_max_attempts(S3_ATTEMPTS)
                    .with_max_backoff(S3_MAX_BACKOFF),
            )
            .build(),
    );
    let (chunks, received) = tokio::sync::mpsc::channel(CHANNEL_CAPACITY);
    upload_produced(
        &client,
        target,
        DUMP_PART_SIZE,
        received,
        stream_container_dump(docker, name, body, chunks),
    )
    .await
    .map_err(|error| match error {
        ProducedUploadError::Produce(error) => error,
        ProducedUploadError::Upload(error) => ContainerDumpError::Upload(error),
    })
}

/// The dump half of [`upload_container_dump`]: send the container's standard
/// output to `chunks`, and return its size once it is known to be complete.
pub async fn stream_container_dump(
    docker: &Docker,
    name: &str,
    mut body: ContainerCreateBody,
    chunks: Sender<Bytes>,
) -> Result<u64, ContainerDumpError> {
    let docker_error = |step: &'static str| {
        move |source| ContainerDumpError::Docker {
            container: name.to_string(),
            step,
            source: Box::new(source),
        }
    };
    body.attach_stdout = Some(true);
    body.attach_stderr = Some(true);
    // A TTY would merge stderr into the dump.
    body.tty = Some(false);
    let host_config = body.host_config.get_or_insert_default();
    // Read after it exited, then removed by the guard.
    host_config.auto_remove = Some(false);
    // Docker's default driver would write the whole dump to the host's disk.
    host_config.log_config = Some(HostConfigLogConfig {
        typ: Some("none".to_string()),
        config: None,
    });

    // Before the request: Docker may create the container after a cancellation.
    let guard = ContainerGuard(Some((docker.clone(), name.to_string())));
    docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(name).build()),
            body,
        )
        .await
        .map_err(docker_error("create"))?;

    // Before the start, so no output is missed.
    let mut output = docker
        .attach_container(
            name,
            Some(
                AttachContainerOptionsBuilder::new()
                    .stream(true)
                    .stdout(true)
                    .stderr(true)
                    .build(),
            ),
        )
        .await
        .map_err(docker_error("attach to"))?
        .output;
    docker
        .start_container(name, None::<StartContainerOptions>)
        .await
        .map_err(docker_error("start"))?;

    let mut received = 0_u64;
    let mut stderr = RingBuffer::with_capacity(STDERR_TAIL_BYTES);
    while let Some(frame) = output.next().await {
        match frame.map_err(docker_error("read the output of"))? {
            LogOutput::StdOut { message } => {
                received += message.len() as u64;
                if chunks.send(message).await.is_err() {
                    return Err(ContainerDumpError::UploadStopped {
                        container: name.to_string(),
                    });
                }
            }
            LogOutput::StdErr { message } => stderr.append(&message),
            LogOutput::StdIn { .. } | LogOutput::Console { .. } => {}
        }
    }

    let mut exit = docker.wait_container(name, None::<WaitContainerOptions>);
    let exit_code = match tokio::time::timeout(EXIT_TIMEOUT, exit.next()).await {
        Ok(Some(Ok(response))) => response.status_code,
        // How bollard reports a non-zero exit.
        Ok(Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. }))) => code,
        Ok(Some(Err(source))) => return Err(docker_error("wait for")(source)),
        Ok(None) => -1,
        Err(_) => {
            return Err(ContainerDumpError::StillRunning {
                container: name.to_string(),
                received,
            })
        }
    };
    guard.remove().await;
    completed_size(name, received, exit_code, &stderr.into_string_lossy())
}

/// The size of a dump that succeeded and arrived whole, or why it did not.
fn completed_size(
    container: &str,
    received: u64,
    exit_code: i64,
    stderr: &str,
) -> Result<u64, ContainerDumpError> {
    if exit_code != 0 {
        let hint = killed_helper_hint(exit_code).map(|hint| format!("\n{hint}"));
        return Err(ContainerDumpError::Failed {
            container: container.to_string(),
            exit_code,
            stderr: format!("{}{}", stderr.trim(), hint.unwrap_or_default()),
        });
    }
    let expected = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(DUMP_SIZE_MARKER)?.trim().parse().ok());
    if expected != Some(received) {
        return Err(ContainerDumpError::Incomplete {
            container: container.to_string(),
            received,
            expected,
        });
    }
    Ok(received)
}

/// Removes the dump container, in the background when dropped.
struct ContainerGuard(Option<(Docker, String)>);

impl ContainerGuard {
    async fn remove(mut self) {
        if let Some((docker, name)) = self.0.take() {
            remove_container(&docker, &name).await;
        }
    }
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let Some((docker, name)) = self.0.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move { remove_container(&docker, &name).await });
            }
            Err(_) => warn!(container = %name, "dump container left behind: no runtime"),
        }
    }
}

async fn remove_container(docker: &Docker, name: &str) {
    let options = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    match docker.remove_container(name, Some(options)).await {
        Ok(())
        | Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {}
        Err(error) => warn!(container = %name, %error, "removing the dump container failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_dump_received_whole_has_a_size() {
        let whole = completed_size("c", 42, 0, "pg_dumpall: a warning\ntemps-dump-bytes: 42\n");
        assert_eq!(whole.expect("whole"), 42);

        // The connection broke, and the container still exited with 0.
        for stderr in ["temps-dump-bytes: 43\n", "", "temps-dump-bytes: \n"] {
            let error = completed_size("c", 42, 0, stderr).expect_err(stderr);
            assert!(
                matches!(error, ContainerDumpError::Incomplete { received: 42, .. }),
                "{error}"
            );
        }
    }

    #[test]
    fn a_failed_dump_names_its_container_exit_code_and_stderr() {
        let error = completed_size("dump-7", 42, 1, "could not connect\n").expect_err("failed");
        let message = error.to_string();
        for detail in ["'dump-7'", "exit code 1", "could not connect"] {
            assert!(message.contains(detail), "{message}");
        }
        let killed = completed_size("dump-7", 42, 137, "").expect_err("killed");
        assert!(killed.to_string().contains("memory limit"), "{killed}");
    }
}
