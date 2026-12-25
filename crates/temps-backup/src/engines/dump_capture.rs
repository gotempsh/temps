// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Running a logical dump and storing it in S3.
//!
//! A dump that runs in a one-shot container is streamed: its command writes
//! the compressed dump to standard output, which goes straight into the
//! object one upload part at a time ([`stream_dump_to_s3`]). The dump is
//! never a file, neither in the container nor on the Temps host, so its size
//! costs no disk and no memory, and Docker may run in a VM or on another
//! host.
//!
//! A dump that runs as host processes, on a server without Docker, still
//! goes through files in a [`DumpAttempt`]: a [`tempfile::TempDir`] owned by
//! exactly one attempt and deleted on drop.
//!
//! Every attempt gets a fresh random id, so two attempts of the same backup
//! never share a container name or a host path, and nothing left behind by an
//! earlier attempt can collide with a new one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::execution::engine_v2::BackupError;
use bollard::Docker;
use temps_providers::externalsvc::container_dump::{upload_container_dump, ContainerDumpError};
use temps_providers::externalsvc::s3_multipart::UploadTarget;
use tokio_util::sync::CancellationToken;

use super::oneshot::{container_body, OneShotSpec};

/// Failure of a logical dump that runs in a one-shot sidecar.
///
/// The variants separate *where* the failure happened, because each has a
/// different fix: the database tool failing ([`Self::Export`]), the dump not
/// reaching Temps whole ([`Self::Stream`]), and the object-storage upload
/// failing ([`Self::Upload`]).
#[derive(Debug, thiserror::Error)]
pub enum DumpCaptureError {
    /// The backup was cancelled while the dump ran.
    #[error("{tool} backup cancelled")]
    Cancelled { tool: &'static str },

    /// The attempt-scoped host working directory could not be created.
    #[error(
        "Could not create a working directory for {tool} backup {backup_uuid} under \
         '{parent}' on the Temps host: {reason}"
    )]
    HostWorkdir {
        tool: &'static str,
        backup_uuid: String,
        parent: String,
        reason: String,
    },

    /// A dump that runs through `docker exec` in the service's own container
    /// (rather than in a one-shot sidecar) could not be run or streamed out:
    /// the exec could not be created, started or inspected, the output stream
    /// broke, or writing it to the attempt's host file failed.
    #[error("{tool} dump could not be streamed out of container '{container}' through docker exec: {reason}")]
    Exec {
        tool: &'static str,
        container: String,
        reason: String,
        /// Mirrors [`BackupError::is_permanent`] of the underlying failure,
        /// so wrapping the error never changes the executor's retry policy.
        permanent: bool,
    },

    /// The dump tool itself failed (bad credentials, unreachable target,
    /// tool error). Retrying usually needs a configuration change.
    #[error("{tool} export failed in backup container '{container}' with exit code {exit_code}: {stderr}")]
    Export {
        tool: &'static str,
        container: String,
        exit_code: i64,
        stderr: String,
    },

    /// Docker could not run the sidecar, or its output did not arrive whole.
    #[error("{tool} backup could not be streamed out of its container: {source}")]
    Stream {
        tool: &'static str,
        #[source]
        source: ContainerDumpError,
    },

    /// Uploading the dump to object storage failed.
    #[error("{tool} backup failed: uploading it to s3://{bucket}/{key} failed: {reason}")]
    Upload {
        tool: &'static str,
        bucket: String,
        key: String,
        reason: String,
        /// Mirrors [`BackupError::is_permanent`] of the underlying failure,
        /// so wrapping the error never changes the executor's retry policy.
        permanent: bool,
    },
}

impl DumpCaptureError {
    /// Classify a failure from [`super::v2_common::upload_file`] as an
    /// upload failure, preserving cancellation and permanence.
    pub fn upload(tool: &'static str, bucket: &str, key: &str, error: BackupError) -> Self {
        let permanent = error.is_permanent();
        let reason = match error {
            BackupError::Cancelled => return Self::Cancelled { tool },
            BackupError::Failed { reason }
            | BackupError::PermanentFailure { reason }
            | BackupError::Timeout { reason } => reason,
        };
        Self::Upload {
            tool,
            bucket: bucket.to_string(),
            key: key.to_string(),
            reason,
            permanent,
        }
    }

    /// Classify a failure of a `docker exec` that streams a dump
    /// as an exec-stream failure, preserving cancellation and permanence.
    pub fn exec(tool: &'static str, container: &str, error: BackupError) -> Self {
        let permanent = error.is_permanent();
        let reason = match error {
            BackupError::Cancelled => return Self::Cancelled { tool },
            BackupError::Failed { reason }
            | BackupError::PermanentFailure { reason }
            | BackupError::Timeout { reason } => reason,
        };
        Self::Exec {
            tool,
            container: container.to_string(),
            reason,
            permanent,
        }
    }
}

impl From<DumpCaptureError> for BackupError {
    fn from(error: DumpCaptureError) -> Self {
        match error {
            DumpCaptureError::Cancelled { .. } => BackupError::Cancelled,
            DumpCaptureError::Upload {
                permanent: true, ..
            }
            | DumpCaptureError::Exec {
                permanent: true, ..
            } => BackupError::PermanentFailure {
                reason: error.to_string(),
            },
            DumpCaptureError::Upload {
                permanent: false, ..
            }
            | DumpCaptureError::Exec {
                permanent: false, ..
            }
            | DumpCaptureError::HostWorkdir { .. }
            | DumpCaptureError::Export { .. }
            | DumpCaptureError::Stream { .. } => BackupError::Failed {
                reason: error.to_string(),
            },
        }
    }
}

/// One attempt of one backup: a random attempt id plus a host working
/// directory that belongs to this attempt alone.
///
/// Dropping the attempt deletes its host directory and everything in it,
/// and nothing else: files from earlier attempts, other backups or older
/// binaries are never touched. A [`WorkdirGuard`] taken from the attempt
/// postpones that deletion until the guard drops too.
#[derive(Debug)]
pub struct DumpAttempt {
    host_dir: Arc<tempfile::TempDir>,
}

/// Shared ownership of a [`DumpAttempt`]'s host directory.
///
/// Held by blocking work that writes into the directory (which keeps running
/// after the future that started it is dropped), so the directory is
/// deleted only once both the attempt and that work are done with it, never
/// underneath open files.
#[derive(Debug, Clone)]
pub struct WorkdirGuard {
    /// Never read: holding it is the point.
    _dir: Arc<tempfile::TempDir>,
}

impl DumpAttempt {
    /// Start an attempt with its host directory under `parent`.
    pub fn new_in(
        parent: &Path,
        tool: &'static str,
        engine: &str,
        backup_uuid: &str,
    ) -> Result<Self, DumpCaptureError> {
        let attempt_id = new_attempt_id();
        let host_dir = tempfile::Builder::new()
            .prefix(&format!(
                "temps-{engine}-backup-{backup_uuid}-{attempt_id}-"
            ))
            .tempdir_in(parent)
            .map_err(|e| DumpCaptureError::HostWorkdir {
                tool,
                backup_uuid: backup_uuid.to_string(),
                parent: parent.display().to_string(),
                reason: e.to_string(),
            })?;
        Ok(Self {
            host_dir: Arc::new(host_dir),
        })
    }

    /// This attempt's host working directory.
    pub fn host_dir(&self) -> &Path {
        self.host_dir.path()
    }

    /// Keep this attempt's host directory alive while the guard lives.
    pub fn workdir_guard(&self) -> WorkdirGuard {
        WorkdirGuard {
            _dir: Arc::clone(&self.host_dir),
        }
    }

    /// Whether a [`WorkdirGuard`] of this attempt is still alive.
    #[cfg(test)]
    pub(crate) fn workdir_shared(&self) -> bool {
        Arc::strong_count(&self.host_dir) > 1
    }

    /// Path of `file_name` inside [`Self::host_dir`].
    pub fn host_path(&self, file_name: &str) -> PathBuf {
        self.host_dir.path().join(file_name)
    }
}

fn new_attempt_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// Container name for one attempt of a backup: unique per attempt, so a
/// container left over from a crashed attempt can never block the next one
/// with a "name already in use" conflict.
pub fn attempt_container_name(prefix: &str, backup_uuid: &str) -> String {
    format!("{prefix}-{backup_uuid}-{}", new_attempt_id())
}

/// Run `spec` and stream its standard output into `bucket`/`key`; return the
/// size. Its command must be a
/// [`gzip_stdout_script`](temps_docker_util::dump_script::gzip_stdout_script).
///
/// A dump that fails, is cut short or is cancelled leaves no object, and the
/// container is removed on every path.
pub async fn stream_dump_to_s3(
    docker: &Docker,
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    tool: &'static str,
    spec: OneShotSpec,
    cancel: &CancellationToken,
) -> Result<u64, DumpCaptureError> {
    let target = UploadTarget {
        bucket,
        key,
        service: tool,
        content_type: "application/x-gzip",
    };
    // Dropping the upload aborts it and removes the container.
    tokio::select! {
        _ = cancel.cancelled() => Err(DumpCaptureError::Cancelled { tool }),
        stored = upload_container_dump(docker, client, target, &spec.name, container_body(&spec), None) => {
            stored.map_err(|error| dump_error(tool, error))
        }
    }
}

/// Run `spec` as [`stream_dump_to_s3`] does, keeping the dump in memory.
#[cfg(test)]
pub(super) async fn collect_dump(
    docker: &Docker,
    tool: &'static str,
    spec: OneShotSpec,
) -> Result<Vec<u8>, DumpCaptureError> {
    use temps_providers::externalsvc::container_dump::stream_container_dump;
    let (chunks, mut received) = tokio::sync::mpsc::channel(4);
    let body = container_body(&spec);
    let database_bytes = std::sync::atomic::AtomicU64::new(0);
    let stream = stream_container_dump(docker, &spec.name, body, chunks, &database_bytes);
    let collect = async {
        let mut dump = Vec::new();
        while let Some(chunk) = received.recv().await {
            dump.extend_from_slice(&chunk);
        }
        dump
    };
    let (size, dump) = tokio::join!(stream, collect);
    let size = size.map_err(|error| dump_error(tool, error))?;
    assert_eq!(size, dump.len() as u64);
    Ok(dump)
}

fn dump_error(tool: &'static str, error: ContainerDumpError) -> DumpCaptureError {
    match error {
        ContainerDumpError::Failed {
            container,
            exit_code,
            stderr,
        } => DumpCaptureError::Export {
            tool,
            container,
            exit_code,
            stderr,
        },
        ContainerDumpError::Upload(error) => DumpCaptureError::Upload {
            tool,
            bucket: error.bucket,
            key: error.key,
            reason: error.reason,
            permanent: false,
        },
        source => DumpCaptureError::Stream { tool, source },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Attempt scoping ──────────────────────────────────────────────────

    #[test]
    fn a_workdir_guard_keeps_the_directory_until_it_drops_too() {
        let parent = tempfile::tempdir().expect("parent");
        let attempt =
            DumpAttempt::new_in(parent.path(), "PostgreSQL", "test", "b-uuid").expect("attempt");
        let dir = attempt.host_dir().to_path_buf();
        std::fs::write(attempt.host_path("dump"), b"in use").expect("write");
        let guard = attempt.workdir_guard();
        assert!(attempt.workdir_shared());

        // Blocking work still holds files in the directory.
        drop(attempt);
        assert!(dir.exists(), "deleted underneath a live guard");
        assert_eq!(std::fs::read(dir.join("dump")).expect("kept"), b"in use");

        drop(guard);
        assert!(!dir.exists(), "the last holder deletes the directory");
    }

    #[test]
    fn two_attempts_of_one_backup_never_share_names_or_paths() {
        let parent = tempfile::tempdir().expect("parent dir");
        let first = DumpAttempt::new_in(parent.path(), "Redis", "redis", "b-uuid").expect("first");
        let second =
            DumpAttempt::new_in(parent.path(), "Redis", "redis", "b-uuid").expect("second");

        assert_ne!(
            attempt_container_name("temps-pgdump", "b-uuid"),
            attempt_container_name("temps-pgdump", "b-uuid")
        );
        assert_ne!(first.host_dir(), second.host_dir());
        assert_ne!(
            first.host_path("dump.rdb.gz"),
            second.host_path("dump.rdb.gz")
        );

        let name = attempt_container_name("temps-pgdump", "b-uuid");
        assert!(name.starts_with("temps-pgdump-b-uuid-"), "{name}");
        assert!(first.host_dir().starts_with(parent.path()));
    }

    #[test]
    fn leftovers_from_earlier_attempts_neither_block_nor_get_deleted() {
        let parent = tempfile::tempdir().expect("parent dir");
        // The layout an older binary left behind on a failed bind-mount run.
        let legacy = parent.path().join("b-uuid.rdb.gz");
        std::fs::write(&legacy, b"stale").expect("legacy leftover");
        // An earlier attempt of this binary that still holds its file.
        let earlier =
            DumpAttempt::new_in(parent.path(), "Redis", "redis", "b-uuid").expect("earlier");
        std::fs::write(earlier.host_path("dump.rdb.gz"), b"earlier").expect("earlier dump");

        let retry = DumpAttempt::new_in(parent.path(), "Redis", "redis", "b-uuid").expect("retry");
        let retry_dump = retry.host_path("dump.rdb.gz");
        assert!(
            !retry_dump.exists(),
            "a new attempt starts from a clean path"
        );
        std::fs::write(&retry_dump, b"retry").expect("retry dump");
        let retry_dir = retry.host_dir().to_path_buf();
        drop(retry);

        assert!(!retry_dir.exists(), "the attempt removes its own directory");
        assert_eq!(std::fs::read(&legacy).expect("legacy kept"), b"stale");
        assert_eq!(
            std::fs::read(earlier.host_path("dump.rdb.gz")).expect("earlier kept"),
            b"earlier"
        );
    }

    #[test]
    fn attempt_reports_an_unusable_parent_as_a_host_workdir_error() {
        let parent = tempfile::tempdir().expect("parent dir");
        let not_a_dir = parent.path().join("file");
        std::fs::write(&not_a_dir, b"x").expect("file");

        let error = DumpAttempt::new_in(&not_a_dir, "Redis", "redis", "b-uuid")
            .expect_err("a file cannot hold the attempt directory");
        assert!(matches!(
            error,
            DumpCaptureError::HostWorkdir { ref backup_uuid, .. } if backup_uuid == "b-uuid"
        ));
        assert!(error.to_string().contains(&not_a_dir.display().to_string()));
    }

    // ── Error classification ─────────────────────────────────────────────

    #[test]
    fn a_dump_cut_short_is_a_retryable_stream_failure() {
        let error = dump_error(
            "PostgreSQL",
            ContainerDumpError::Incomplete {
                container: "temps-pgdump-b-a".into(),
                received: 42,
                expected: Some(100),
            },
        );
        let message = error.to_string();
        for detail in ["PostgreSQL", "temps-pgdump-b-a", "only 42 bytes", "of 100"] {
            assert!(message.contains(detail), "missing {detail}: {message}");
        }
        assert!(matches!(
            BackupError::from(error),
            BackupError::Failed { .. }
        ));
    }

    #[test]
    fn export_failure_names_the_tool_container_and_exit_code() {
        let error = DumpCaptureError::Export {
            tool: "Redis",
            container: "temps-redis-backup-b-a".into(),
            exit_code: 1,
            stderr: "Could not connect to Redis at redis-x:6379".into(),
        };
        let message = error.to_string();
        assert!(message.starts_with("Redis export failed"), "{message}");
        assert!(message.contains("exit code 1"));
        assert!(message.contains("Could not connect"));
        assert!(matches!(
            BackupError::from(error),
            BackupError::Failed { .. }
        ));
    }

    #[test]
    fn upload_failures_keep_their_retry_policy_and_are_labelled_as_uploads() {
        let transient = DumpCaptureError::upload(
            "Redis",
            "bucket",
            "key.rdb.gz",
            BackupError::Failed {
                reason: "503 Slow Down".into(),
            },
        );
        assert!(matches!(
            transient,
            DumpCaptureError::Upload {
                permanent: false,
                ..
            }
        ));
        let message = transient.to_string();
        assert!(message.contains("uploading it to s3://bucket/key.rdb.gz failed: 503 Slow Down"));
        assert!(matches!(
            BackupError::from(transient),
            BackupError::Failed { .. }
        ));

        let permanent = DumpCaptureError::upload(
            "Redis",
            "bucket",
            "key",
            BackupError::PermanentFailure {
                reason: "AccessDenied".into(),
            },
        );
        assert!(matches!(
            BackupError::from(permanent),
            BackupError::PermanentFailure { reason } if reason.contains("AccessDenied")
        ));

        let cancelled = DumpCaptureError::upload("Redis", "bucket", "key", BackupError::Cancelled);
        assert!(matches!(cancelled, DumpCaptureError::Cancelled { .. }));
        assert!(matches!(
            BackupError::from(cancelled),
            BackupError::Cancelled
        ));
    }

    // ── Streaming into a real S3 server ──────────────────────────────────

    const TEST_IMAGE: &str = "gotempsh/postgres-walg:18-bookworm";
    const BUCKET: &str = "dumps";

    fn streamed_spec(image: &str, command: &str) -> OneShotSpec {
        OneShotSpec {
            image: image.to_string(),
            name: attempt_container_name("temps-test-dump", "stream"),
            engine: "test",
            backup_id: 0,
            entrypoint: vec!["sh".to_string(), "-c".to_string()],
            cmd: vec![temps_docker_util::dump_script::gzip_stdout_script(command)],
            env: vec![],
            binds: vec![],
            network_mode: None,
            user: Some("root".to_string()),
            stderr_watch: None,
        }
    }

    /// What `key` left in the bucket: its object, and any unfinished upload.
    async fn stored(client: &aws_sdk_s3::Client, key: &str) -> (Option<Vec<u8>>, usize) {
        let object = match client.get_object().bucket(BUCKET).key(key).send().await {
            Ok(object) => Some(object.body.collect().await.expect("body").to_vec()),
            Err(error) => {
                assert!(
                    error.as_service_error().is_some_and(|e| e.is_no_such_key()),
                    "{error:?}"
                );
                None
            }
        };
        let uploads = client
            .list_multipart_uploads()
            .bucket(BUCKET)
            .prefix(key)
            .send()
            .await
            .expect("list uploads");
        (object, uploads.uploads().len())
    }

    /// Only Docker's 404 proves that the container is gone.
    async fn container_exists(docker: &Docker, name: &str) -> bool {
        let inspected = docker
            .inspect_container(
                name,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await;
        match inspected {
            Ok(_) => true,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => false,
            Err(error) => panic!("inspecting container '{name}' failed: {error}"),
        }
    }

    /// A dump larger than all the disk its container has is stored whole, and
    /// one that fails or is cancelled part-way leaves nothing. Skips without
    /// Docker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dump_streams_to_s3_without_touching_a_disk() {
        use temps_providers::externalsvc::container_dump::DUMP_PART_SIZE;

        use crate::test_rustfs::{
            rustfs_container_request, wait_for_rustfs_ready, RUSTFS_ACCESS_KEY, RUSTFS_S3_PORT,
            RUSTFS_SECRET_KEY,
        };
        use testcontainers::runners::AsyncRunner;

        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) if docker.ping().await.is_ok() => docker,
            _ => {
                println!("Docker not available, skipping");
                return;
            }
        };
        let image = super::super::image_pull::ensure_image_pulled_v2(TEST_IMAGE, "test")
            .await
            .expect("pull")
            .into_reference();
        let server = rustfs_container_request().start().await.expect("RustFS");
        let port = server
            .get_host_port_ipv4(RUSTFS_S3_PORT)
            .await
            .expect("port");
        wait_for_rustfs_ready(port).await.expect("ready");
        let client = aws_sdk_s3::Client::from_conf(
            super::super::v2_common::s3_config_builder(
                "us-east-1",
                true,
                aws_sdk_s3::config::Credentials::new(
                    RUSTFS_ACCESS_KEY,
                    RUSTFS_SECRET_KEY,
                    None,
                    None,
                    "test",
                ),
                Some(&format!("http://127.0.0.1:{port}")),
            )
            .build(),
        );
        client
            .create_bucket()
            .bucket(BUCKET)
            .send()
            .await
            .expect("bucket");

        // More than two upload parts of data that does not compress, in a
        // container that can store 1 MiB.
        const DUMP_BYTES: usize = 2 * DUMP_PART_SIZE + 5_000_000;
        let spec = streamed_spec(&image, &format!("head -c {DUMP_BYTES} /dev/urandom"));
        let mut body = container_body(&spec);
        let host_config = body.host_config.as_mut().expect("host config");
        host_config.readonly_rootfs = Some(true);
        host_config.tmpfs = Some(std::collections::HashMap::from([(
            "/tmp".to_string(),
            "size=1m".to_string(),
        )]));
        let target = UploadTarget {
            bucket: BUCKET,
            key: "whole",
            service: "test",
            content_type: "application/x-gzip",
        };
        let size = upload_container_dump(&docker, &client, target, &spec.name, body, None)
            .await
            .expect("a dump needs no disk");
        let (object, uploads) = stored(&client, "whole").await;
        let object = object.expect("stored");
        assert_eq!(object.len() as u64, size);
        assert_eq!(uploads, 0);
        let mut dump = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(object.as_slice()),
            &mut dump,
        )
        .expect("a whole gzip stream");
        assert_eq!(dump.len(), DUMP_BYTES);
        assert!(!container_exists(&docker, &spec.name).await);

        // Fails after parts of it were uploaded.
        let spec = streamed_spec(
            &image,
            &format!(
                "{{ head -c {DUMP_BYTES} /dev/urandom; echo 'server went away' >&2; (exit 3); }}"
            ),
        );
        let name = spec.name.clone();
        let cancel = CancellationToken::new();
        let error = stream_dump_to_s3(&docker, &client, BUCKET, "failed", "Test", spec, &cancel)
            .await
            .expect_err("the dump failed");
        assert!(
            matches!(&error, DumpCaptureError::Export { exit_code: 3, stderr, .. }
                if stderr.contains("server went away")),
            "{error}"
        );
        assert_eq!(stored(&client, "failed").await, (None, 0));
        assert!(!container_exists(&docker, &name).await);

        // Cancelled while it runs: a dump that never ends on its own.
        let spec = streamed_spec(&image, "cat /dev/urandom");
        let name = spec.name.clone();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            stop.cancel();
        });
        let error = stream_dump_to_s3(&docker, &client, BUCKET, "cancelled", "Test", spec, &cancel)
            .await
            .expect_err("cancelled");
        assert!(
            matches!(error, DumpCaptureError::Cancelled { .. }),
            "{error}"
        );
        // Both are cleaned up in the background.
        for _ in 0..40 {
            if !container_exists(&docker, &name).await
                && stored(&client, "cancelled").await == (None, 0)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        panic!("a cancelled dump left its container or its upload behind");
    }
}
