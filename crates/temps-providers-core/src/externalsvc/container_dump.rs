// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Stream the output of a dump container straight into an S3 object.
//!
//! Nothing the size of the dump is stored on the way: not in the container's
//! filesystem, not in Docker's logs, and not in the host's temporary
//! directory, which is often in memory. One upload part is held in memory at
//! a time, and a slow upload slows the dump down through the pipe.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bollard::container::LogOutput;
use bollard::models::{ContainerCreateBody, HostConfigLogConfig};
use bollard::query_parameters::{
    AttachContainerOptionsBuilder, CreateContainerOptionsBuilder, RemoveContainerOptionsBuilder,
    StartContainerOptions, WaitContainerOptions,
};
use bollard::Docker;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use temps_docker_util::dump_script::{DATABASE_SIZE_MARKER, DUMP_SIZE_MARKER};
use temps_docker_util::helper_limits::killed_helper_hint;
use temps_docker_util::RingBuffer;
use tokio::sync::mpsc::{Receiver, Sender};
use tracing::warn;

use super::s3_multipart::{
    upload_produced, MultipartUploadError, ProducedUploadError, UploadTarget, MAX_PARTS,
};

/// Chunks (at most 32 KiB each) waiting for the upload.
const CHANNEL_CAPACITY: usize = 16;
/// How much of the container's stderr an error carries: the end of it.
const STDERR_TAIL_BYTES: usize = 4 * 1024;
/// How long a container may take to exit once its output ended.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Tries per S3 request. A dump cannot be rewound, so a request that is given
/// up on costs the whole dump: worth waiting out a storage outage of minutes.
const S3_ATTEMPTS: u32 = 8;
const S3_MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Smallest part size for a dump, and so the memory a large one buffers. Enough
/// for a compressed dump of 625 GiB (10,000 parts).
pub const DUMP_PART_SIZE: usize = 64 * 1024 * 1024;
/// Largest part size for a dump: 10,000 of them are the largest object S3
/// stores, about 5 TiB.
const MAX_DUMP_PART_SIZE: usize = 512 * 1024 * 1024;
/// How long the storage may take, once a dump with a time limit ended, to store
/// the last part and complete the object.
const STORE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Part size for the dump of a server whose databases take `database_bytes`,
/// 0 when that is unknown.
///
/// The size of a dump is unknown until it ended, and all of its parts must have
/// the same size. A compressed dump is smaller than its database; the quarter
/// on top covers data that does not compress, which a dump writes as text, and
/// rows added while it runs.
fn dump_part_size(database_bytes: u64) -> usize {
    const MIB: u64 = 1024 * 1024;
    let expected = database_bytes.saturating_add(database_bytes / 4);
    let part = expected
        .div_ceil(u64::from(MAX_PARTS.unsigned_abs()))
        .div_ceil(MIB)
        .saturating_mul(MIB);
    usize::try_from(part)
        .unwrap_or(MAX_DUMP_PART_SIZE)
        .clamp(DUMP_PART_SIZE, MAX_DUMP_PART_SIZE)
}

/// Why a dump was not stored. Only [`Self::StoreTimedOut`] can leave an object
/// behind.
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

    #[error("the dump in container '{container}' did not finish within {} minutes", .limit.as_secs() / 60)]
    TimedOut { container: String, limit: Duration },

    /// The storage never answered the last request, so it may have stored the
    /// object or not.
    #[error("the storage did not confirm '{key}', the dump in container '{container}', within {} minutes of its time limit", STORE_TIMEOUT.as_secs() / 60)]
    StoreTimedOut { container: String, key: String },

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
///
/// `limit` bounds the dump, not what follows it: a slow container removal does
/// not lose a finished dump, and giving up on the request that completes the
/// object could leave one nobody knows of. Parts are sized
/// for the database when the command starts with a
/// [`report_cluster_size`](temps_docker_util::dump_script::report_cluster_size).
pub async fn upload_container_dump(
    docker: &Docker,
    client: &aws_sdk_s3::Client,
    target: UploadTarget<'_>,
    name: &str,
    body: ContainerCreateBody,
    limit: Option<Duration>,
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
    let database_bytes = AtomicU64::new(0);
    let dump = run_container_dump(docker, name, body, chunks, &database_bytes);
    let part_size = || dump_part_size(database_bytes.load(Ordering::Relaxed));
    let finish = |ended: EndedDump| ended.finish(name);
    store_dump(
        &client, target, part_size, received, dump, finish, name, limit,
    )
    .await
}

/// Store what `dump` sends to `received`, as [`upload_container_dump`] says.
/// `finish` turns what a dump that ended in time left behind into its size.
#[allow(
    clippy::too_many_arguments,
    reason = "one private caller; a struct would only rename its arguments"
)]
async fn store_dump<Ended, Finished>(
    client: &aws_sdk_s3::Client,
    target: UploadTarget<'_>,
    part_size: impl Fn() -> usize,
    received: Receiver<Bytes>,
    dump: impl Future<Output = Result<Ended, ContainerDumpError>>,
    finish: impl FnOnce(Ended) -> Finished,
    container: &str,
    limit: Option<Duration>,
) -> Result<u64, ContainerDumpError>
where
    Finished: Future<Output = Result<u64, ContainerDumpError>>,
{
    let dump = async {
        let ended = match limit {
            None => dump.await?,
            Some(limit) => tokio::time::timeout(limit, dump).await.map_err(|_| {
                ContainerDumpError::TimedOut {
                    container: container.to_string(),
                    limit,
                }
            })??,
        };
        finish(ended).await
    };
    let stored = match limit {
        None => upload_produced(client, target, part_size, received, dump).await,
        Some(limit) => {
            let upload = upload_produced(client, target, part_size, received, dump);
            tokio::time::timeout(limit.saturating_add(STORE_TIMEOUT), upload)
                .await
                .map_err(|_| ContainerDumpError::StoreTimedOut {
                    container: container.to_string(),
                    key: target.key.to_string(),
                })?
        }
    };
    stored.map_err(|error| match error {
        ProducedUploadError::Produce(error) => error,
        ProducedUploadError::Upload(error) => ContainerDumpError::Upload(error),
    })
}

/// The dump half of [`upload_container_dump`]: send the container's standard
/// output to `chunks`, and return its size once it is known to be complete.
/// `database_bytes` is set as soon as the container reports it.
pub async fn stream_container_dump(
    docker: &Docker,
    name: &str,
    body: ContainerCreateBody,
    chunks: Sender<Bytes>,
    database_bytes: &AtomicU64,
) -> Result<u64, ContainerDumpError> {
    run_container_dump(docker, name, body, chunks, database_bytes)
        .await?
        .finish(name)
        .await
}

/// A dump container that exited, which still has to be removed.
struct EndedDump {
    guard: ContainerGuard,
    received: u64,
    exit_code: i64,
    stderr: String,
}

impl EndedDump {
    /// Remove the container and say whether its dump is complete.
    async fn finish(self, name: &str) -> Result<u64, ContainerDumpError> {
        self.guard.remove().await;
        completed_size(name, self.received, self.exit_code, &self.stderr)
    }
}

/// Run the container until it exited and its whole output went to `chunks`.
async fn run_container_dump(
    docker: &Docker,
    name: &str,
    mut body: ContainerCreateBody,
    chunks: Sender<Bytes>,
    database_bytes: &AtomicU64,
) -> Result<EndedDump, ContainerDumpError> {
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

    let (received, stderr) = forward_output(name, &mut output, &chunks, database_bytes).await?;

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
    Ok(EndedDump {
        guard,
        received,
        exit_code,
        stderr: stderr.into_string_lossy(),
    })
}

/// Send what the container writes to stdout to `chunks` until its output
/// ends; return how much that was, and the end of its stderr.
async fn forward_output(
    container: &str,
    mut output: impl Stream<Item = Result<LogOutput, bollard::errors::Error>> + Unpin,
    chunks: &Sender<Bytes>,
    database_bytes: &AtomicU64,
) -> Result<(u64, RingBuffer), ContainerDumpError> {
    let upload_stopped = || ContainerDumpError::UploadStopped {
        container: container.to_string(),
    };
    let mut received = 0_u64;
    let mut stderr = RingBuffer::with_capacity(STDERR_TAIL_BYTES);
    // The size comes first, before the dump can write anything.
    let mut head = Some(Vec::new());
    loop {
        let frame = tokio::select! {
            frame = output.next() => frame,
            // A dump may be silent for hours, waiting for a lock.
            () = chunks.closed() => return Err(upload_stopped()),
        };
        let Some(frame) = frame else {
            return Ok((received, stderr));
        };
        match frame.map_err(|source| ContainerDumpError::Docker {
            container: container.to_string(),
            step: "read the output of",
            source: Box::new(source),
        })? {
            LogOutput::StdOut { message } => {
                received += message.len() as u64;
                chunks.send(message).await.map_err(|_| upload_stopped())?;
            }
            LogOutput::StdErr { message } => {
                stderr.append(&message);
                if let Some(mut read) = head.take() {
                    read.extend_from_slice(&message);
                    match reported_database_size(&read) {
                        Some(bytes) => database_bytes.store(bytes, Ordering::Relaxed),
                        None if read.len() < STDERR_TAIL_BYTES => head = Some(read),
                        None => {}
                    }
                }
            }
            LogOutput::StdIn { .. } | LogOutput::Console { .. } => {}
        }
    }
}

/// The number after [`DATABASE_SIZE_MARKER`], once its line is complete.
fn reported_database_size(stderr: &[u8]) -> Option<u64> {
    String::from_utf8_lossy(stderr)
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .find_map(|line| line.strip_prefix(DATABASE_SIZE_MARKER)?.trim().parse().ok())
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
        let stderr: Vec<&str> = stderr
            .lines()
            .filter(|line| !line.starts_with(DATABASE_SIZE_MARKER))
            .collect();
        return Err(ContainerDumpError::Failed {
            container: container.to_string(),
            exit_code,
            stderr: format!("{}{}", stderr.join("\n").trim(), hint.unwrap_or_default()),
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

/// Removes the dump container. It stays responsible until Docker confirmed,
/// so dropping it while the request is in flight, or after it failed, tries
/// once more in the background.
struct ContainerGuard(Option<(Docker, String)>);

impl ContainerGuard {
    async fn remove(mut self) {
        if let Some((docker, name)) = &self.0 {
            if remove_container(docker, name).await {
                self.0 = None;
            }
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
                runtime.spawn(async move {
                    remove_container(&docker, &name).await;
                });
            }
            Err(_) => warn!(container = %name, "dump container left behind: no runtime"),
        }
    }
}

/// Returns whether the container is gone.
async fn remove_container(docker: &Docker, name: &str) -> bool {
    let options = RemoveContainerOptionsBuilder::new()
        .force(true)
        .v(true)
        .build();
    match docker.remove_container(name, Some(options)).await {
        Ok(())
        | Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => true,
        Err(error) => {
            warn!(container = %name, %error, "removing the dump container failed");
            false
        }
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
        // The database's size is for the upload, not for whoever reads the error.
        let sized = completed_size("c", 42, 1, "temps-database-bytes: 7\nno space\n");
        let sized = sized.expect_err("failed").to_string();
        assert!(sized.ends_with("exit code 1: no space"), "{sized}");
        let killed = completed_size("dump-7", 42, 137, "").expect_err("killed");
        assert!(killed.to_string().contains("memory limit"), "{killed}");
    }

    #[test]
    fn the_parts_of_a_dump_fit_its_database() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // Unknown, and what almost every database needs.
        for small in [0, 1, 100 * GIB, 499 * GIB] {
            assert_eq!(dump_part_size(small), DUMP_PART_SIZE, "{small}");
        }
        for large in [600 * GIB, 1024 * GIB, 3 * 1024 * GIB] {
            let part = dump_part_size(large);
            assert_eq!(part % (1024 * 1024), 0);
            assert!(part > DUMP_PART_SIZE, "{large}");
            // A dump as large as the database itself still fits.
            let parts = large.div_ceil(part as u64);
            assert!(parts <= u64::from(MAX_PARTS.unsigned_abs()), "{large}");
        }
        assert_eq!(dump_part_size(u64::MAX), MAX_DUMP_PART_SIZE);
    }

    #[tokio::test]
    async fn the_size_of_the_database_is_read_however_it_arrives() {
        for (frames, expected) in [
            (vec!["temps-database-bytes: 700123\n"], 700_123),
            // Cut in the middle of the number, and behind a warning.
            (
                vec!["a warning\ntemps-database-bytes: 700", "123\n"],
                700_123,
            ),
            (vec!["temps-database-bytes: 700"], 0),
            (vec!["temps-database-bytes: \n"], 0),
            (vec![], 0),
        ] {
            let (chunks, mut received) = tokio::sync::mpsc::channel(4);
            let size = AtomicU64::new(0);
            let output = frames
                .iter()
                .map(|frame| LogOutput::StdErr {
                    message: Bytes::from_static(frame.as_bytes()),
                })
                .chain([LogOutput::StdOut {
                    message: Bytes::from_static(b"dump"),
                }])
                .map(Ok);

            let (bytes, _) = forward_output("c", futures::stream::iter(output), &chunks, &size)
                .await
                .expect("forwarded");

            assert_eq!(size.load(Ordering::Relaxed), expected, "{frames:?}");
            assert_eq!(bytes, 4);
            assert_eq!(received.recv().await.expect("dump"), "dump");
        }
    }

    /// The limit ends a dump, but never the request that stores a finished one.
    #[tokio::test]
    async fn a_finished_dump_is_stored_even_when_its_limit_passes_meanwhile() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        let limit = Duration::from_millis(300);
        let stored = Arc::new(AtomicUsize::new(0));
        let seen = stored.clone();
        // Storage that answers long after the limit.
        let app = axum::Router::new().fallback(move || {
            let seen = seen.clone();
            async move {
                tokio::time::sleep(4 * limit).await;
                seen.fetch_add(1, Ordering::SeqCst);
                [("etag", "\"e\"")]
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind S3 stub");
        let address = listener.local_addr().expect("stub address");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve stub") });
        let client = aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
                .region(aws_sdk_s3::config::Region::new("us-east-1"))
                .force_path_style(true)
                .endpoint_url(format!("http://{address}"))
                .credentials_provider(aws_sdk_s3::config::Credentials::new(
                    "test", "test", None, None, "test",
                ))
                .build(),
        );
        let target = UploadTarget {
            bucket: "backups",
            key: "dump.sql.gz",
            service: "orders",
            content_type: "application/x-gzip",
        };

        for finishes in [true, false] {
            let (chunks, received) = tokio::sync::mpsc::channel(1);
            let dump = async move {
                chunks
                    .send(Bytes::from_static(b"dump"))
                    .await
                    .expect("sent");
                if !finishes {
                    std::future::pending::<()>().await;
                }
                Ok(4)
            };
            // Docker takes longer than the limit to remove the container.
            let finish = |size| async move {
                tokio::time::sleep(2 * limit).await;
                Ok(size)
            };
            stored.store(0, Ordering::SeqCst);
            let result = store_dump(
                &client,
                target,
                || DUMP_PART_SIZE,
                received,
                dump,
                finish,
                "dump-7",
                Some(limit),
            )
            .await;
            if finishes {
                assert_eq!(result.expect("stored"), 4);
                assert_eq!(stored.load(Ordering::SeqCst), 1);
            } else {
                assert!(
                    matches!(&result, Err(ContainerDumpError::TimedOut { container, .. })
                        if container == "dump-7"),
                    "{result:?}"
                );
                assert_eq!(stored.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test]
    async fn a_silent_dump_ends_as_soon_as_its_upload_did() {
        let (chunks, received) = tokio::sync::mpsc::channel(1);
        drop(received);
        let silent = futures::stream::pending();

        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            forward_output("dump-7", silent, &chunks, &AtomicU64::new(0)),
        )
        .await
        .expect("must not wait for the dump's next output");

        assert!(matches!(
            ended,
            Err(ContainerDumpError::UploadStopped { container }) if container == "dump-7"
        ));
    }

    /// The first removal is cancelled in flight or refused; either way the
    /// container must not be left behind.
    #[tokio::test]
    async fn a_removal_that_did_not_finish_is_tried_again() {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let wait = std::time::Duration::from_secs(10);
        for hangs in [true, false] {
            let removals = Arc::new(AtomicUsize::new(0));
            let seen = removals.clone();
            let app = axum::Router::new().fallback(move || {
                let first = seen.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    if first && hangs {
                        std::future::pending::<()>().await;
                    }
                    if first {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind Docker stub");
            let address = listener.local_addr().expect("stub address");
            tokio::spawn(async move { axum::serve(listener, app).await.expect("serve stub") });
            let docker = Docker::connect_with_http(
                &format!("http://{address}"),
                30,
                bollard::API_DEFAULT_VERSION,
            )
            .expect("Docker client");

            let guard = ContainerGuard(Some((docker, "dump-7".to_string())));
            let removal = tokio::spawn(guard.remove());
            tokio::time::timeout(wait, async {
                while removals.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("first removal");
            if hangs {
                removal.abort();
            }
            let _ = removal.await;

            tokio::time::timeout(wait, async {
                while removals.load(Ordering::SeqCst) < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the container must be removed by a second request");
        }
    }
}
