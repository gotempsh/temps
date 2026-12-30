// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Restoring managed PostgreSQL from a `pg_dumpall` or `pg_dump` backup.
//!
//! The backup is streamed from S3 into the container's `psql` or `pg_restore`,
//! which decompresses it on the way: nothing the size of the dump is stored in
//! the host's temporary directory (often in memory), on a disk or in Docker's
//! logs. Before a service that holds data is written to, the whole backup is
//! read once and checked, so a damaged one is refused while the current
//! databases are still there. For a new service only the start of it
//! ([`HEAD_LIMIT`]) is: damage further in fails the restore that reaches it.

use super::*;
use crate::dump_filter::{is_cluster_dump, PG_DUMPALL_RESTORE_FILTER_AWK};
use crate::externalsvc::exec_util::{keep_tail, restore_tool_outcome, RESTORE_ERROR_TAIL};
use crate::externalsvc::{
    ExternalService, LoginRules, RestoreCancelled, RestoreGate, ServiceConfig, REPLAY_START_WINDOW,
};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::operation::get_object::GetObjectOutput;
use aws_sdk_s3::primitives::ByteStream;
use axum::body::Bytes;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use flate2::write::MultiGzDecoder;
use futures::StreamExt;
use std::io::Write;
use std::time::Duration;
use temps_core::retry::RetryConfig;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, warn};

/// How much of the compressed backup is held in memory and checked before the
/// target is written to. `pg_dumpall` writes every role before the first
/// database, and this holds tens of thousands of them.
const HEAD_LIMIT: usize = 4 * 1024 * 1024;
/// How much of a dump's text tells what kind it is.
const HEADER_BYTES: usize = 512;
/// Enough of a line to recognise [`names_project_login`]'s statements.
const LINE_PREFIX_BYTES: usize = 64;
/// How long S3 may send nothing while the restore waits for it.
const S3_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the replay may go on once its connection to Temps ended. It can
/// still be working on what it received, such as a large index.
const REPLAY_END_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How long Docker may fail to say whether the replay ended.
const REPLAY_UNKNOWN_TIMEOUT: Duration = Duration::from_secs(60);

/// Why a backup could not be read from S3.
#[derive(Debug, thiserror::Error)]
enum DumpReadError {
    #[error("requesting s3://{bucket}/{key} from byte {offset} failed: {reason}")]
    Request {
        bucket: String,
        key: String,
        offset: u64,
        reason: String,
        retryable: bool,
    },
    #[error("reading s3://{bucket}/{key} failed after {read} bytes: {reason}")]
    Read {
        bucket: String,
        key: String,
        read: u64,
        reason: String,
    },
    #[error("s3://{bucket}/{key} could not be continued from byte {offset}: {reason}")]
    Changed {
        bucket: String,
        key: String,
        offset: u64,
        reason: String,
    },
    #[error(
        "s3://{bucket}/{key} has {actual} bytes, but the backup was recorded with {recorded}: \
         the stored file is incomplete or was replaced"
    )]
    SizeMismatch {
        bucket: String,
        key: String,
        actual: u64,
        recorded: u64,
    },
    #[error("s3://{bucket}/{key} is not a complete gzip file: {reason}")]
    Damaged {
        bucket: String,
        key: String,
        reason: String,
    },
}

impl DumpReadError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Request { retryable, .. } => *retryable,
            Self::Read { .. } => true,
            Self::Changed { .. } | Self::SizeMismatch { .. } | Self::Damaged { .. } => false,
        }
    }
}

/// What is known of a backup's size before it is requested.
#[derive(Debug, Clone, Copy)]
enum KnownSize {
    /// As it was recorded, sometimes wrongly: it refutes another size the store
    /// sends, but does not say where a backup without one ends.
    Recorded(Option<i64>),
    /// As [`check_dump`] counted it.
    Checked(u64),
}

impl KnownSize {
    /// The size this backup should have when an object of `actual` bytes cannot be
    /// it.
    fn expected_instead_of(self, actual: u64) -> Option<u64> {
        match self {
            // Some backups are recorded with 0 for an unknown size.
            Self::Recorded(recorded) => recorded
                .filter(|recorded| *recorded > 0 && !is_recorded_size(actual, *recorded))
                .and_then(|recorded| u64::try_from(recorded).ok()),
            Self::Checked(size) => (size != actual).then_some(size),
        }
    }
}

/// A backup being read from S3. A connection that drops (a store closes
/// one that is idle while PostgreSQL builds an index) is continued from the
/// next byte, only if the object is still the same.
struct DumpObject {
    client: aws_sdk_s3::Client,
    bucket: String,
    key: String,
    etag: Option<String>,
    /// `None` when the store did not say and the backup was not read before:
    /// the response's own end is then the backup's, and gzip finds one that was
    /// cut.
    size: Option<u64>,
    read: u64,
    body: ByteStream,
}

impl DumpObject {
    /// Request the backup, and refuse one that has another size than is known,
    /// or another ETag than `etag`.
    async fn open(
        client: &aws_sdk_s3::Client,
        bucket: &str,
        key: &str,
        known: KnownSize,
        etag: Option<&str>,
    ) -> Result<Self, DumpReadError> {
        let response = get_from(client, bucket, key, 0, etag).await?;
        let sent = response
            .content_length()
            .and_then(|size| u64::try_from(size).ok());
        let refuted = sent.and_then(|actual| Some((actual, known.expected_instead_of(actual)?)));
        if let Some((actual, recorded)) = refuted {
            return Err(DumpReadError::SizeMismatch {
                bucket: bucket.to_string(),
                key: key.to_string(),
                actual,
                recorded,
            });
        }
        // A proxy that sends the object in chunks leaves its length out.
        let size = sent.or(match known {
            KnownSize::Checked(size) => Some(size),
            KnownSize::Recorded(_) => None,
        });
        Ok(Self {
            client: client.clone(),
            bucket: bucket.to_string(),
            key: key.to_string(),
            // A store may leave it out of its answer to `If-Match`.
            etag: response.e_tag().or(etag).map(str::to_string),
            size,
            read: 0,
            body: response.body,
        })
    }

    /// The next bytes, or `None` once the whole object was returned.
    async fn next(&mut self) -> Result<Option<Bytes>, DumpReadError> {
        let whole = self.size == Some(self.read);
        let chunk = match read_chunk(&mut self.body).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) if whole || self.size.is_none() => return Ok(None),
            // Not known to be the end: there may be more than was recorded.
            Err(reason) if whole => return Err(self.failed(reason)),
            interrupted => {
                let reason = interrupted.err().unwrap_or_else(ended_early);
                warn!(
                    bucket = %self.bucket, key = %self.key, read = self.read, size = ?self.size,
                    %reason, "the backup's download was interrupted; continuing it"
                );
                let (body, chunk) = resume_retries()
                    .retry_if(|| self.resume(), DumpReadError::is_retryable)
                    .await?;
                self.body = body;
                chunk
            }
        };
        let read = self.read + chunk.len() as u64;
        if self.size.is_some_and(|size| read > size) {
            return Err(self.changed("the store sent more than the object's size".to_string()));
        }
        self.read = read;
        Ok(Some(chunk))
    }

    /// Request the rest of the object, and its first bytes: a connection that
    /// delivers nothing counts as a failed attempt.
    async fn resume(&self) -> Result<(ByteStream, Bytes), DumpReadError> {
        let etag = self.etag.as_deref();
        if self.read > 0 && etag.is_none() {
            return Err(self.changed(
                "the store sent no ETag, so it could not be told from a replaced object"
                    .to_string(),
            ));
        }
        let response = get_from(&self.client, &self.bucket, &self.key, self.read, etag).await?;
        let range = response.content_range().unwrap_or_default();
        if self.read > 0 && !range.starts_with(&format!("bytes {}-", self.read)) {
            return Err(self.changed(format!("the store answered with the range '{range}'")));
        }
        let mut body = response.body;
        let chunk = read_chunk(&mut body)
            .await
            .and_then(|chunk| chunk.ok_or_else(ended_early))
            .map_err(|reason| self.failed(reason))?;
        Ok((body, chunk))
    }

    fn failed(&self, reason: String) -> DumpReadError {
        DumpReadError::Read {
            bucket: self.bucket.clone(),
            key: self.key.clone(),
            read: self.read,
            reason,
        }
    }

    fn damaged(&self, error: std::io::Error) -> DumpReadError {
        DumpReadError::Damaged {
            bucket: self.bucket.clone(),
            key: self.key.clone(),
            reason: error.to_string(),
        }
    }

    fn changed(&self, reason: String) -> DumpReadError {
        DumpReadError::Changed {
            bucket: self.bucket.clone(),
            key: self.key.clone(),
            offset: self.read,
            reason,
        }
    }
}

/// Half an hour of attempts: the old database is usually gone by now, and the
/// replay just waits, so giving up early would only leave it partly restored.
fn resume_retries() -> RetryConfig {
    RetryConfig::new(36).with_max_delay(Duration::from_secs(60))
}

/// Request the object from `offset` on, only if it still has `etag`.
async fn get_from(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    offset: u64,
    etag: Option<&str>,
) -> Result<GetObjectOutput, DumpReadError> {
    let request = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .set_if_match(etag.map(str::to_string))
        .set_range((offset > 0).then(|| format!("bytes={offset}-")));
    let failed = |reason: String, retryable: bool| DumpReadError::Request {
        bucket: bucket.to_string(),
        key: key.to_string(),
        offset,
        reason,
        retryable,
    };
    let replaced = || DumpReadError::Changed {
        bucket: bucket.to_string(),
        key: key.to_string(),
        offset,
        reason: "the object was replaced meanwhile".to_string(),
    };
    match tokio::time::timeout(S3_READ_TIMEOUT, request.send()).await {
        // Not every store honours `If-Match`, or repeats the ETag for a part.
        Ok(Ok(response)) => match (response.e_tag(), etag) {
            (Some(now), Some(before)) if now != before => Err(replaced()),
            _ => Ok(response),
        },
        Ok(Err(error)) => match error.raw_response().map(|raw| raw.status().as_u16()) {
            Some(412) => Err(replaced()),
            status => Err(failed(
                DisplayErrorContext(&error).to_string(),
                !matches!(status, Some(400..=407 | 409..=428 | 430..=499)),
            )),
        },
        Err(_) => Err(failed(
            format!("no answer within {}s", S3_READ_TIMEOUT.as_secs()),
            true,
        )),
    }
}

fn ended_early() -> String {
    "the connection ended early".to_string()
}

async fn read_chunk(body: &mut ByteStream) -> Result<Option<Bytes>, String> {
    match tokio::time::timeout(S3_READ_TIMEOUT, body.try_next()).await {
        Ok(Ok(chunk)) => Ok(chunk),
        Ok(Err(error)) => Err(DisplayErrorContext(&error).to_string()),
        Err(_) => Err(format!("no data for {}s", S3_READ_TIMEOUT.as_secs())),
    }
}

/// The start of a backup: what it says about the whole, and its compressed
/// bytes, which are sent on rather than requested again.
struct DumpHead {
    chunks: Vec<Bytes>,
    /// Whether it is a `pg_dumpall` dump.
    cluster: bool,
    /// Whether it creates project logins, or has too many roles to tell.
    project_logins: bool,
}

/// Read the whole backup, keeping none of it, and check that it is a complete
/// gzip file. Returns its size and ETag, for [`open_dump`] to open the same
/// one: a store that sends no ETag leaves only the size to tell.
async fn check_dump(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    recorded_size: Option<i64>,
) -> Result<(KnownSize, Option<String>), DumpReadError> {
    let recorded = KnownSize::Recorded(recorded_size);
    let mut object = DumpObject::open(client, bucket, key, recorded, None).await?;
    let mut decoder = MultiGzDecoder::new(std::io::sink());
    while let Some(chunk) = object.next().await? {
        decoder
            .write_all(&chunk)
            .map_err(|error| object.damaged(error))?;
    }
    decoder
        .try_finish()
        .map_err(|error| object.damaged(error))?;
    Ok((KnownSize::Checked(object.read), object.etag))
}

/// Open the backup and check its size, and that it starts as (or, when it
/// fits in [`HEAD_LIMIT`], is) a gzip file.
async fn open_dump(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    known: KnownSize,
    etag: Option<&str>,
) -> Result<(DumpObject, DumpHead), DumpReadError> {
    let mut object = DumpObject::open(client, bucket, key, known, etag).await?;
    let mut decoder = MultiGzDecoder::new(HeadScan::default());
    let mut chunks = Vec::new();
    let mut held = 0;
    while held < HEAD_LIMIT {
        let Some(chunk) = object.next().await? else {
            decoder
                .try_finish()
                .map_err(|error| object.damaged(error))?;
            decoder.get_mut().end_globals();
            break;
        };
        decoder
            .write_all(&chunk)
            .map_err(|error| object.damaged(error))?;
        held += chunk.len();
        chunks.push(chunk);
    }
    let scan = decoder.get_ref();
    let head = DumpHead {
        chunks,
        cluster: is_cluster_dump(&String::from_utf8_lossy(&scan.header)),
        project_logins: scan.project_logins || !scan.globals_ended,
    };
    Ok((object, head))
}

/// Whether an object of `actual` bytes can be the one `recorded` as a backup.
/// Early versions kept only the low 32 bits of a size.
fn is_recorded_size(actual: u64, recorded: i64) -> bool {
    u64::try_from(recorded) == Ok(actual) || recorded == i64::from(actual as i32)
}

/// Reads the text of a dump up to its first database, keeping none of it.
#[derive(Default)]
struct HeadScan {
    header: Vec<u8>,
    /// The start of the current line.
    line: Vec<u8>,
    globals_ended: bool,
    project_logins: bool,
}

impl HeadScan {
    fn end_line(&mut self) {
        self.project_logins |= names_project_login(&self.line);
        self.globals_ended |= self.line.starts_with(b"\\connect ");
        self.line.clear();
    }

    fn end_globals(&mut self) {
        if !self.globals_ended {
            self.end_line();
            self.globals_ended = true;
        }
    }
}

impl Write for HeadScan {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        let header = HEADER_BYTES - self.header.len();
        self.header.extend(text.iter().take(header));
        for (index, part) in text.split(|byte| *byte == b'\n').enumerate() {
            if self.globals_ended {
                break;
            }
            if index > 0 {
                self.end_line();
            }
            let room = LINE_PREFIX_BYTES - self.line.len();
            self.line.extend(part.iter().take(room));
        }
        Ok(text.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether `line` (or its first [`LINE_PREFIX_BYTES`]) is one of the
/// statements `pg_dumpall` recreates a project login with.
fn names_project_login(line: &[u8]) -> bool {
    let Some(name) = [&b"CREATE ROLE "[..], b"ALTER ROLE "]
        .iter()
        .find_map(|statement| line.strip_prefix(*statement))
    else {
        return false;
    };
    let name = name.strip_prefix(b"\"").unwrap_or(name);
    let Some((id, rest)) = name
        .strip_prefix(super::project_login::ROLE_PREFIX.as_bytes())
        .and_then(|id| id.split_at_checked(32))
    else {
        return false;
    };
    let rest = rest.strip_prefix(b"\"").unwrap_or(rest);
    id.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        && matches!(rest.first(), None | Some(b' ' | b';'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DumpFormat {
    /// `pg_dumpall`: goes through the filter that lets the statements a live
    /// server refuses by design succeed (see [`crate::dump_filter`]), from the
    /// `postgres` database the dump expects to start in.
    Cluster,
    /// `pg_dump` as SQL.
    Plain,
    /// `pg_dump -Fc`, from before backups were written as SQL.
    Custom,
}

impl DumpFormat {
    fn tool(self) -> &'static str {
        match self {
            Self::Cluster | Self::Plain => "psql",
            Self::Custom => "pg_restore",
        }
    }

    /// A POSIX `sh` script that applies the compressed dump on its standard
    /// input as `$TEMPS_RESTORE_USER`, storing none of it.
    ///
    /// `psql` exits 0 for a dump that was cut short, so the script succeeds
    /// only when every stage did; `sh` has no `pipefail`, so each stage writes
    /// its status to a descriptor the script captures. It exits with the
    /// tool's own failure, or 70 when only another stage failed.
    ///
    /// SQL that was cut short is followed by a line that is not SQL: `psql`
    /// runs an unfinished last statement, and half of
    /// `DROP DATABASE orders_old;` names another database.
    fn replay_script(self) -> String {
        const CUT_SHORT: &str =
            "[ $r = 0 ] || printf '\\ntemps: the backup ended before its end\\n'";
        let psql = "psql -X -v ON_ERROR_STOP=1 --no-password -U \"$TEMPS_RESTORE_USER\"";
        let filter = "{ awk \"$TEMPS_RESTORE_FILTER\"; echo \"awk=$?\" >&4; } | ";
        let (cut_short, filter, tool, complete) = match self {
            Self::Cluster => (
                CUT_SHORT,
                filter,
                format!("{psql} -d postgres -f - >&3; r=$?"),
                "gzip=0 awk=0 tool=0",
            ),
            Self::Plain => (
                CUT_SHORT,
                "",
                format!("{psql} -f - >&3; r=$?"),
                "gzip=0 tool=0",
            ),
            // It stops at the last entry it needs: read the rest, so gzip can
            // finish and check it.
            Self::Custom => (
                ":",
                "",
                "pg_restore --verbose --clean --if-exists --no-password \
                 -U \"$TEMPS_RESTORE_USER\" -d \"$TEMPS_RESTORE_USER\" >&3; r=$?; \
                 [ $r != 0 ] || cat >/dev/null"
                    .to_string(),
                "gzip=0 tool=0",
            ),
        };
        format!(
            "exec 3>&1\n\
             s=$({{ {{ gzip -dc; r=$?; echo \"gzip=$r\" >&4; {cut_short}; }} | {filter}\
             {{ {tool}; echo \"tool=$r\" >&4; }}; }} 4>&1)\n\
             s=$(echo $s)\n\
             [ \"$s\" = '{complete}' ] && exit 0\n\
             case \"$s\" in *gzip=0*|*gzip=141*) ;; \
             *) echo 'temps: the backup is damaged or did not arrive whole, so the database is \
             only partly restored; restore a complete backup before using it' >&2 ;; esac\n\
             echo \"temps: the restore did not complete: $s\" >&2\n\
             r=${{s##*tool=}}; r=${{r%%[!0-9]*}}\n\
             [ \"${{r:-0}}\" = 0 ] && exit 70\n\
             exit \"$r\""
        )
    }
}

/// Where a dump is restored to, and as whom.
struct DumpTarget<'a> {
    container: &'a str,
    username: &'a str,
    password: &'a str,
    /// Whether it is a service that already holds data, which the restore
    /// replaces.
    in_place: bool,
    /// How long Docker may fail to say whether the replay ended.
    unknown_timeout: Duration,
}

/// Returns once `gate` reports a cancellation.
async fn cancelled(gate: &dyn RestoreGate) {
    while !gate.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

impl PostgresService {
    /// Restore a logical backup (a `.sql.gz` or `.pgdump.gz` object).
    /// `recorded_size` is the size Temps stored for it, when known;
    /// `in_place` is false only for a service created for this restore.
    #[allow(
        clippy::too_many_arguments,
        reason = "one restore's own inputs, passed on once"
    )]
    pub(super) async fn restore_from_legacy(
        &self,
        s3_client: &aws_sdk_s3::Client,
        backup_location: &str,
        recorded_size: Option<i64>,
        s3_source: &temps_entities::s3_sources::Model,
        service_config: ServiceConfig,
        in_place: bool,
        gate: &dyn RestoreGate,
    ) -> Result<()> {
        info!("Restoring from legacy backup format: {}", backup_location);

        // Ensure container is running before attempting restore
        self.start().await?;

        let postgres_config = self.get_postgres_config(service_config)?;
        self.restore_dump(
            s3_client,
            &s3_source.bucket_name,
            backup_location,
            recorded_size,
            &DumpTarget {
                container: &self.get_live_container_name(&postgres_config),
                username: &postgres_config.username,
                password: &postgres_config.password,
                in_place,
                unknown_timeout: REPLAY_UNKNOWN_TIMEOUT,
            },
            gate,
        )
        .await?;

        info!("Legacy PostgreSQL restore completed successfully");
        Ok(())
    }

    async fn restore_dump(
        &self,
        s3_client: &aws_sdk_s3::Client,
        bucket: &str,
        key: &str,
        recorded_size: Option<i64>,
        target: &DumpTarget<'_>,
        gate: &dyn RestoreGate,
    ) -> Result<()> {
        let opening = async {
            if !target.in_place {
                let recorded = KnownSize::Recorded(recorded_size);
                return open_dump(s3_client, bucket, key, recorded, None).await;
            }
            info!(%bucket, %key, "Checking the whole backup before the current databases are replaced");
            let (size, etag) = check_dump(s3_client, bucket, key, recorded_size).await?;
            open_dump(s3_client, bucket, key, size, etag.as_deref()).await
        };
        let (object, head) = tokio::select! {
            biased;
            () = cancelled(gate) => {
                return Err(RestoreCancelled { target: self.name.clone() }.into());
            }
            opened = opening => {
                opened.map_err(|error| {
                    EngineError::failed(
                        &self.name,
                        format!("Cannot restore the backup: {error}. No data was changed"),
                    )
                })?
            }
        };

        // Last safe point: nothing has been written to the target yet.
        gate.begin_target_writes().await?;

        let format = match (key.ends_with(".sql.gz"), head.cluster) {
            (true, true) => DumpFormat::Cluster,
            (true, false) => DumpFormat::Plain,
            (false, _) => DumpFormat::Custom,
        };
        self.replay_dump(object, head, format, target, gate).await
    }

    /// Stream the dump into one exec that applies it, and wait for its end.
    ///
    /// `gate` still reports a cancellation here only for a restore into a new
    /// service, which is then removed: one in place can no longer be cancelled.
    async fn replay_dump(
        &self,
        mut object: DumpObject,
        head: DumpHead,
        format: DumpFormat,
        target: &DumpTarget<'_>,
        gate: &dyn RestoreGate,
    ) -> Result<()> {
        let container = target.container;
        let cluster = format == DumpFormat::Cluster;
        let mut script = format.replay_script();
        let start_by = chrono::Utc::now().timestamp() + REPLAY_START_WINDOW.as_secs() as i64;
        let mut env = vec![
            format!("PGPASSWORD={}", target.password),
            format!("TEMPS_RESTORE_USER={}", target.username),
            format!("TEMPS_RESTORE_START_BY={start_by}"),
        ];
        if cluster {
            script =
                super::project_login::ProjectLoginAccess::guarded_cluster_dump_command(&script);
            env.extend([
                format!("PGUSER={}", target.username),
                "PGHOST=".to_string(),
                "PGHOSTADDR=".to_string(),
                format!("TEMPS_RESTORE_FILTER={PG_DUMPALL_RESTORE_FILTER_AWK}"),
                format!(
                    "TEMPS_RESTORE_HAS_PROJECT_LOGINS={}",
                    i32::from(head.project_logins)
                ),
            ]);
        }
        script = super::project_login::ProjectLoginAccess::locked_dump_command(&script);
        let exec = self
            .docker
            .create_exec(
                container,
                CreateExecOptions {
                    cmd: Some(vec!["sh".to_string(), "-c".to_string(), script]),
                    env: Some(env),
                    user: cluster.then(|| "postgres".to_string()),
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                EngineError::failed(&self.name, format!("Failed to create exec: {}", e))
            })?;
        // From here on the replay may run without Temps knowing how it ends.
        if target.in_place {
            gate.record_login_rules(LoginRules::Removed)
                .await
                .map_err(|error| {
                    EngineError::failed(&self.name, format!("{error}. No data was changed"))
                })?;
        }
        let StartExecResults::Attached {
            mut output,
            mut input,
        } = self.docker.start_exec(&exec.id, None).await?
        else {
            return Err(EngineError::failed(
                &self.name,
                format!("The restore in container '{container}' started detached"),
            ));
        };

        let mut sent = 0_u64;
        let mut complete = false;
        let mut stderr_tail = String::new();
        let mut read_error = None;
        let work = async {
            let feed = async {
                let mut held = head.chunks.into_iter();
                loop {
                    let chunk = match held.next() {
                        Some(chunk) => chunk,
                        None => match object.next().await {
                            Ok(Some(chunk)) => chunk,
                            Ok(None) => {
                                complete = true;
                                break;
                            }
                            Err(error) => {
                                read_error = Some(error);
                                break;
                            }
                        },
                    };
                    if let Err(error) = input.write_all(&chunk).await {
                        // The tool stopped, or Docker did: the exit says which.
                        debug!(%container, %error, "the restore stopped reading the dump");
                        break;
                    }
                    sent += chunk.len() as u64;
                }
                // Also after a failure: the tool only stops at the end of its
                // input, and gzip then finds the dump incomplete.
                let _ = input.shutdown().await;
            };
            let drain = async {
                while let Some(Ok(frame)) = output.next().await {
                    match frame {
                        LogOutput::StdErr { message } => {
                            let stderr = String::from_utf8_lossy(&message);
                            debug!("{} stderr: {}", format.tool(), stderr);
                            keep_tail(&mut stderr_tail, &stderr, RESTORE_ERROR_TAIL);
                        }
                        LogOutput::StdOut { message } => {
                            info!(
                                "{} stdout: {}",
                                format.tool(),
                                String::from_utf8_lossy(&message)
                            );
                        }
                        LogOutput::StdIn { .. } | LogOutput::Console { .. } => {}
                    }
                }
            };
            tokio::pin!(feed, drain);
            tokio::select! {
                () = &mut feed => drain.await,
                () = &mut drain => {}
            }
            self.replay_exit_code(&exec.id, target.unknown_timeout)
                .await
        };
        let exit_code = tokio::select! {
            biased;
            exit_code = work => exit_code,
            // Not waiting for the tool, which may be busy for long: removing
            // the new service's container ends it.
            () = cancelled(gate) => {
                return Err(RestoreCancelled { target: self.name.clone() }.into());
            }
        };
        let replay = match (read_error, exit_code) {
            (Some(error), exit_code) => Err(EngineError::failed(
                &self.name,
                format!(
                    "The restore into container '{container}' had started when its backup could \
                     no longer be read: {error}. The database is only partly restored; restore it \
                     again before using it{}",
                    if exit_code.is_none() {
                        ", but first make sure that this restore ended: it may still be running"
                    } else {
                        ""
                    }
                ),
            )),
            (None, None) => Err(EngineError::failed(
                &self.name,
                format!(
                    "Could not confirm the end of the PostgreSQL dump replay in '{container}'; it \
                     may still be running{}",
                    match (target.in_place, cluster) {
                        (true, true) => {
                            ". Apps that use a project login cannot connect until it ended; Temps \
                             checks every minute and then restores their access. Until then Temps \
                             changes nothing in this service: no restore, import or deployment \
                             that uses it"
                        }
                        (true, false) => {
                            ". Temps checks every minute whether it ended. Until then it changes \
                             nothing in this service: no restore, import or deployment that uses it"
                        }
                        (false, _) => "",
                    }
                ),
            )),
            (None, exit_code) => restore_tool_outcome(
                &self.name,
                format.tool(),
                container,
                exit_code,
                &stderr_tail,
            )
            .and_then(|()| {
                if complete {
                    return Ok(());
                }
                Err(EngineError::failed(
                    &self.name,
                    format!(
                        "Only the first {sent} bytes of the backup were sent to container \
                         '{container}'; the backup was not fully restored"
                    ),
                ))
            }),
        };
        if exit_code.is_none() {
            return replay;
        }
        let rules = if cluster {
            super::project_login::ProjectLoginAccess::restore_database_rules(
                &self.docker,
                container,
                target.username,
                target.password,
                "postgres",
            )
            .await
        } else {
            Ok(())
        };
        if target.in_place {
            self.record_replay_end(container, rules.is_ok(), gate).await;
        }
        if let (Err(replay_error), Err(rules_error)) = (&replay, &rules) {
            return Err(EngineError::failed(
                &self.name,
                format!("Cluster dump replay failed: {replay_error}. Could not restore project login rules: {rules_error}"),
            ));
        }
        replay.and(rules)
    }

    /// Record that the replay ended, once nothing of it runs any more. Until that
    /// is recorded, its end is checked again and the rules are rebuilt again.
    async fn record_replay_end(&self, container: &str, rebuilt: bool, gate: &dyn RestoreGate) {
        match self.dump_replay_may_run_in(container).await {
            Ok(false) => {}
            Ok(true) => {
                warn!(%container, "a part of the restore still runs after its end");
                return;
            }
            Err(error) => {
                warn!(%container, %error, "could not tell whether all of the restore ended");
                return;
            }
        }
        let state = if rebuilt {
            LoginRules::Rebuilt
        } else {
            LoginRules::NotRebuilt
        };
        if let Err(error) = gate.record_login_rules(state).await {
            warn!(%container, %error, "the end of the restore will be checked once more");
        }
    }

    /// Wait for the replay to end and return its exit code: a broken
    /// connection to Docker looks like the end of its output. `None` when the
    /// end could not be confirmed in time.
    async fn replay_exit_code(&self, exec_id: &str, unknown_timeout: Duration) -> Option<i64> {
        let started = tokio::time::Instant::now();
        let mut last_known = started;
        loop {
            match self.docker.inspect_exec(exec_id).await {
                Ok(exec) if exec.running == Some(true) => {
                    last_known = tokio::time::Instant::now();
                }
                Ok(exec) if exec.exit_code.is_some() => return exec.exit_code,
                Ok(_) => {}
                Err(error) => debug!(%exec_id, %error, "could not inspect the restore's exec"),
            }
            if started.elapsed() > REPLAY_END_TIMEOUT || last_known.elapsed() > unknown_timeout {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Whether the replay of a dump may still be running in this service's
    /// container, whoever started it. An error means that it could
    /// not be told.
    pub async fn dump_replay_may_run(&self, service_config: ServiceConfig) -> Result<bool> {
        let config = self.get_postgres_config(service_config)?;
        self.dump_replay_may_run_in(&self.get_live_container_name(&config))
            .await
    }

    async fn dump_replay_may_run_in(&self, container: &str) -> Result<bool> {
        let options = None::<bollard::query_parameters::InspectContainerOptions>;
        let running = match self.docker.inspect_container(container, options).await {
            Ok(found) => found.state.and_then(|state| state.running),
            // Its processes went with it.
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Some(false),
            Err(error) => return Err(error.into()),
        };
        if running == Some(false) {
            return Ok(false);
        }
        super::project_login::ProjectLoginAccess::replay_holds_lock(&self.docker, container).await
    }

    /// Put the access rules of the project logins back after the replay of a
    /// whole-server dump ended.
    pub async fn rebuild_login_rules(&self, service_config: ServiceConfig) -> Result<()> {
        let config = self.get_postgres_config(service_config)?;
        super::project_login::ProjectLoginAccess::restore_database_rules(
            &self.docker,
            &self.get_live_container_name(&config),
            &config.username,
            &config.password,
            "postgres",
        )
        .await
    }
}

#[cfg(test)]
mod tests;
