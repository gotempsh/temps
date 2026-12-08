// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Get a file out of a container through the Docker archive API.
//!
//! The counterpart of [`super::container_upload`]. A helper container that
//! writes its output to a bind-mounted host directory only works when the
//! Docker daemon sees the host's filesystem; with Docker in a VM (Colima,
//! Docker Desktop, Lima) or on a remote host the bind source is created
//! inside the VM, the helper writes there, and the Temps host finds nothing
//! at the path. Writing into the container's own filesystem and copying the
//! file out with `GET /containers/{id}/archive` works wherever the daemon is.
//!
//! Memory stays constant regardless of the file's size: the tar stream is fed
//! through a bounded channel into a blocking tar reader that copies the single
//! entry straight to disk.

use std::io::{Read, Write};
use std::path::Path;

use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::query_parameters::DownloadFromContainerOptionsBuilder;
use bollard::Docker;
use bytes::{Buf, Bytes};
use futures::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Chunks buffered between the Docker download and the tar extractor.
/// Bollard yields chunks of at most a few tens of KiB, so this bounds the
/// in-flight memory to well under a MiB regardless of the file's size.
const DOWNLOAD_CHANNEL_CAPACITY: usize = 8;

/// Read at most the last `max_bytes` (plus a few bytes of slack so a UTF-8
/// character cut by the seek can be dropped cleanly) of the file at `path`.
/// A failing tool can write an arbitrarily large diagnostics file; only its
/// tail is ever shown, so only its tail is loaded into memory.
pub async fn read_file_tail(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    let window = (max_bytes as u64).saturating_add(4);
    if len > window {
        file.seek(std::io::SeekFrom::Start(len - window)).await?;
    }
    let mut tail = Vec::with_capacity(len.min(window) as usize);
    file.take(window).read_to_end(&mut tail).await?;
    Ok(tail)
}

/// Why [`copy_file_out_of_container`] did not produce the file.
#[derive(Debug, PartialEq, Eq)]
pub enum CopyOutFailure {
    Cancelled,
    Failed(String),
}

/// Stream one regular file out of a container (running or exited) into
/// `host_path`, which must not exist yet. Returns the bytes written.
///
/// The Docker archive API returns a tar stream; it is fed through a bounded
/// channel into a blocking tar reader that copies the single entry straight
/// to disk, so memory use does not depend on the file size. A partial host
/// file is deleted on failure.
pub async fn copy_file_out_of_container(
    docker: &Docker,
    container: &str,
    container_path: &str,
    host_path: &Path,
    cancel: &CancellationToken,
) -> Result<u64, CopyOutFailure> {
    let expected_name = Path::new(container_path)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            CopyOutFailure::Failed(format!(
                "'{container_path}' does not name a file inside the container"
            ))
        })?
        .to_string();

    let (tx, rx) = tokio::sync::mpsc::channel(DOWNLOAD_CHANNEL_CAPACITY);
    let dest = host_path.to_path_buf();
    let extractor = tokio::task::spawn_blocking(move || {
        extract_single_file(ChannelReader::new(rx), &expected_name, &dest)
    });

    let mut stream = docker.download_from_container(
        container,
        Some(
            DownloadFromContainerOptionsBuilder::new()
                .path(container_path)
                .build(),
        ),
    );
    let mut download_error: Option<String> = None;
    let mut cancelled = false;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            next = stream.next() => match next {
                Some(Ok(chunk)) => {
                    // The extractor stops reading once it has the file (or
                    // has failed); its error is reported below.
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                Some(Err(e)) => {
                    let message = e.to_string();
                    let _ = tx.send(Err(std::io::Error::other(message.clone()))).await;
                    download_error = Some(message);
                    break;
                }
                None => break,
            }
        }
    }
    // Closing the channel ends the extractor's input, so it always returns.
    drop(tx);
    drop(stream);
    let (extracted, created) = match extractor.await {
        Ok(Extracted { result, created }) => (result, created),
        Err(join_error) => (
            Err(format!("the tar extraction task failed: {join_error}")),
            false,
        ),
    };

    let failure = if cancelled {
        CopyOutFailure::Cancelled
    } else if let Some(message) = download_error {
        CopyOutFailure::Failed(format!("the Docker archive download failed: {message}"))
    } else {
        match extracted {
            Ok(size) => return Ok(size),
            Err(reason) => CopyOutFailure::Failed(reason),
        }
    };
    // Only a file this call created is deleted: `create_new` refuses to open
    // a path that already exists, so a pre-existing file is never touched.
    if created {
        remove_if_present(host_path).await;
    }
    Err(failure)
}

/// Size of one compressed chunk [`gzip_file_out_of_container`] sends.
const GZIP_CHUNK_BYTES: usize = 64 * 1024;
/// How much of the reading command's stderr an error quotes.
const MAX_STDERR_BYTES: usize = 4 * 1024;

/// Stream one regular file out of a running container, gzipped, into `out`.
/// `expected_bytes` is the file's size; a read of any other length fails.
///
/// Nothing is written to the host and memory use does not depend on the
/// file's size: every stage is a bounded channel, so a slow receiver slows the
/// read down. That is why this reads with `cat` in the container instead of
/// the archive API [`copy_file_out_of_container`] uses: Docker keeps the
/// container locked until an archive response was read to its end, which would
/// block operations on the container, `docker inspect` included, for as long
/// as the receiver takes. An exec holds no such lock.
///
/// Compression runs on the blocking pool. `out` is closed when this returns;
/// the receiver must treat its chunks as a complete file only if this returned
/// `Ok`.
pub async fn gzip_file_out_of_container(
    docker: &Docker,
    container: &str,
    container_path: &str,
    expected_bytes: u64,
    out: tokio::sync::mpsc::Sender<Bytes>,
) -> Result<(), CopyOutFailure> {
    let failed = |step: &str, error: bollard::errors::Error| {
        CopyOutFailure::Failed(format!("{step} in container '{container}' failed: {error}"))
    };
    let exec = docker
        .create_exec(
            container,
            CreateExecOptions {
                cmd: Some(vec!["cat", "--", container_path]),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
        )
        .await
        .map_err(|error| failed("creating the read", error))?;
    let started = docker
        .start_exec(&exec.id, None)
        .await
        .map_err(|error| failed("starting the read", error))?;
    let StartExecResults::Attached { output, .. } = started else {
        return Err(CopyOutFailure::Failed(format!(
            "the read in container '{container}' started without its output attached"
        )));
    };
    let read = gzip_exec_output(output, out).await?;
    let exit_code = docker
        .inspect_exec(&exec.id)
        .await
        .map_err(|error| failed("checking the read", error))?
        .exit_code;
    read.verify(container_path, exit_code, expected_bytes)
        .map_err(CopyOutFailure::Failed)
}

/// What [`gzip_exec_output`] read.
#[derive(Debug, PartialEq, Eq)]
struct ExecRead {
    bytes: u64,
    /// The start of what the command wrote to stderr.
    stderr: String,
}

impl ExecRead {
    /// Whether this is the whole file: an output stream that ended early looks
    /// like a complete one, so both the exit code and the size must agree.
    fn verify(
        &self,
        path: &str,
        exit_code: Option<i64>,
        expected_bytes: u64,
    ) -> Result<(), String> {
        if exit_code != Some(0) {
            let code =
                exit_code.map_or_else(|| "no exit code".to_string(), |code| code.to_string());
            return Err(format!(
                "reading '{path}' ended with {code}: {}",
                self.stderr.trim()
            ));
        }
        if self.bytes != expected_bytes {
            return Err(format!(
                "reading '{path}' returned {} of {expected_bytes} bytes",
                self.bytes
            ));
        }
        Ok(())
    }
}

/// Gzip the stdout of an attached exec into `out`.
async fn gzip_exec_output<E: std::fmt::Display>(
    output: impl futures::Stream<Item = Result<LogOutput, E>>,
    out: tokio::sync::mpsc::Sender<Bytes>,
) -> Result<ExecRead, CopyOutFailure> {
    let (tx, rx) = tokio::sync::mpsc::channel(DOWNLOAD_CHANNEL_CAPACITY);
    let receiver = out.clone();
    let compressor = tokio::task::spawn_blocking(move || gzip_all(ChannelReader::new(rx), out));
    let mut failure: Option<String> = None;
    let mut stderr = Vec::new();
    let mut output = std::pin::pin!(output);
    loop {
        // A receiver that gave up ends the read now, also while the command
        // sends nothing.
        let next = tokio::select! {
            biased;
            _ = receiver.closed() => {
                failure = Some("the upload stopped".to_string());
                break;
            }
            next = output.next() => next,
        };
        match next {
            Some(Ok(LogOutput::StdErr { message })) => {
                let room = MAX_STDERR_BYTES - stderr.len();
                stderr.extend_from_slice(&message[..message.len().min(room)]);
            }
            Some(Ok(LogOutput::StdOut { message })) => {
                // Only a compressor that failed stops reading; its own error
                // is reported below.
                if tx.send(Ok(message)).await.is_err() {
                    break;
                }
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                let message = format!("the Docker exec stream failed: {error}");
                let _ = tx.send(Err(std::io::Error::other(message.clone()))).await;
                failure = Some(message);
                break;
            }
            None => break,
        }
    }
    // Closing the channel ends the compressor's input, so it always returns.
    drop(tx);
    let compressed = compressor.await.map_err(|join_error| {
        CopyOutFailure::Failed(format!("the compression task failed: {join_error}"))
    })?;
    if let Some(message) = failure {
        return Err(CopyOutFailure::Failed(message));
    }
    Ok(ExecRead {
        bytes: compressed.map_err(CopyOutFailure::Failed)?,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Gzip everything `reader` yields into `out`; returns the uncompressed size.
fn gzip_all<R: Read>(mut reader: R, out: tokio::sync::mpsc::Sender<Bytes>) -> Result<u64, String> {
    let sink = std::io::BufWriter::with_capacity(GZIP_CHUNK_BYTES, ChannelWriter { tx: out });
    let mut encoder = flate2::write::GzEncoder::new(sink, flate2::Compression::default());
    let copied = std::io::copy(&mut reader, &mut encoder)
        .map_err(|e| format!("compressing the file failed: {e}"))?;
    encoder
        .finish()
        .and_then(|mut sink| sink.flush())
        .map_err(|e| format!("compressing the file failed: {e}"))?;
    Ok(copied)
}

/// Blocking `Write` into a bounded channel of chunks. Fails once the receiver
/// is gone, which ends the writer.
struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<Bytes>,
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !buf.is_empty() {
            self.tx
                .blocking_send(Bytes::copy_from_slice(buf))
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the upload stopped")
                })?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Result of [`extract_single_file`], plus whether it created `dest` (and
/// so owns any partial file left there on failure).
struct Extracted {
    result: Result<u64, String>,
    created: bool,
}

async fn remove_if_present(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await {
        if e.kind() != std::io::ErrorKind::NotFound {
            warn!(path = %path.display(), error = %e, "container_download: could not delete partial copy");
        }
    }
}

/// Read the single regular file `expected_name` from a tar stream into a new
/// file at `dest`. Fails, rather than returning a short count, when the
/// stream ends before the entry's declared size.
fn extract_single_file<R: Read>(reader: R, expected_name: &str, dest: &Path) -> Extracted {
    let mut created = false;
    let result = extract_single_file_inner(reader, expected_name, dest, &mut created);
    Extracted { result, created }
}

fn extract_single_file_inner<R: Read>(
    reader: R,
    expected_name: &str,
    dest: &Path,
    created: &mut bool,
) -> Result<u64, String> {
    let mut archive = tar::Archive::new(reader);
    let (mut entry, declared) = single_file_entry(&mut archive, expected_name)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| {
            format!(
                "could not create '{}' on the Temps host: {e}",
                dest.display()
            )
        })?;
    *created = true;
    let copied = std::io::copy(&mut entry, &mut file).map_err(|e| {
        format!(
            "copying '{expected_name}' into '{}' failed: {e}",
            dest.display()
        )
    })?;
    if copied != declared {
        return Err(format!(
            "the tar stream for '{expected_name}' ended after {copied} of {declared} bytes"
        ));
    }
    file.flush()
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("could not flush '{}' to disk: {e}", dest.display()))?;
    Ok(copied)
}

/// The first regular file of `archive`, which must be `expected_name`, and its
/// declared size.
fn single_file_entry<'a, R: Read>(
    archive: &'a mut tar::Archive<R>,
    expected_name: &str,
) -> Result<(tar::Entry<'a, R>, u64), String> {
    let entries = archive
        .entries()
        .map_err(|e| format!("could not read the tar archive returned by Docker: {e}"))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("could not read the tar archive returned by Docker: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let entry_path = entry
            .path()
            .map_err(|e| format!("the tar archive returned by Docker has an unreadable path: {e}"))?
            .into_owned();
        let entry_name = entry_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if entry_name != expected_name {
            return Err(format!(
                "the tar archive returned by Docker contained '{}' instead of '{expected_name}'",
                entry_path.display()
            ));
        }
        let declared = entry
            .header()
            .size()
            .map_err(|e| format!("the tar entry for '{expected_name}' has an invalid size: {e}"))?;
        return Ok((entry, declared));
    }
    Err(format!(
        "the tar archive returned by Docker contained no regular file named '{expected_name}'"
    ))
}

/// Blocking `Read` over a bounded channel of chunks: the bridge between the
/// async Docker download and the synchronous `tar` reader. Ends (EOF) when
/// the sender is dropped; an `Err` chunk surfaces as a read error.
struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
    current: Bytes,
}

impl ChannelReader {
    fn new(rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>) -> Self {
        Self {
            rx,
            current: Bytes::new(),
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.current.is_empty() {
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => self.current = chunk,
                Some(Err(e)) => return Err(e),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current[..n]);
        self.current.advance(n);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn tar_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder
                .append_data(&mut header, name, *data)
                .expect("append tar entry");
        }
        builder.into_inner().expect("finish tar")
    }

    // ── Tar extraction ───────────────────────────────────────────────────

    #[test]
    fn extracts_the_single_expected_file() {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("out.gz");
        let archive = tar_with(&[("dump.rdb.gz", b"payload-bytes")]);

        let extracted = extract_single_file(Cursor::new(archive), "dump.rdb.gz", &dest);

        assert_eq!(extracted.result, Ok(13));
        assert!(extracted.created);
        assert_eq!(std::fs::read(&dest).expect("dest"), b"payload-bytes");
    }

    #[test]
    fn rejects_an_archive_holding_a_different_file() {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("out.gz");
        let archive = tar_with(&[("other.bin", b"x")]);

        let extracted = extract_single_file(Cursor::new(archive), "dump.rdb.gz", &dest);

        let reason = extracted.result.expect_err("wrong entry");
        assert!(reason.contains("other.bin"), "{reason}");
        assert!(!extracted.created);
        assert!(!dest.exists());
    }

    #[test]
    fn rejects_an_archive_without_a_regular_file() {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("out.gz");
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "dump.rdb.gz/", std::io::empty())
            .expect("dir entry");
        let archive = builder.into_inner().expect("finish");

        let extracted = extract_single_file(Cursor::new(archive), "dump.rdb.gz", &dest);

        assert!(extracted
            .result
            .expect_err("no file")
            .contains("no regular file named 'dump.rdb.gz'"));
    }

    #[test]
    fn a_truncated_stream_fails_instead_of_returning_a_short_file() {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("out.gz");
        let payload = vec![7_u8; 4096];
        let mut archive = tar_with(&[("dump.rdb.gz", payload.as_slice())]);
        // Header (512) plus half the payload: the stream ends mid-entry.
        archive.truncate(512 + 2048);

        let extracted = extract_single_file(Cursor::new(archive), "dump.rdb.gz", &dest);

        assert!(extracted.result.is_err(), "{:?}", extracted.result);
        assert!(extracted.created, "the partial file is ours to delete");
    }

    #[test]
    fn never_overwrites_or_claims_a_pre_existing_destination() {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("out.gz");
        std::fs::write(&dest, b"not ours").expect("pre-existing");
        let archive = tar_with(&[("dump.rdb.gz", b"new")]);

        let extracted = extract_single_file(Cursor::new(archive), "dump.rdb.gz", &dest);

        assert!(extracted.result.is_err());
        assert!(
            !extracted.created,
            "a file this call did not create must not be cleaned up by it"
        );
        assert_eq!(std::fs::read(&dest).expect("kept"), b"not ours");
    }

    // ── Channel bridge ───────────────────────────────────────────────────

    #[tokio::test]
    async fn channel_reader_streams_chunks_into_the_tar_reader() {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("out.gz");
        let payload: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
        let archive = tar_with(&[("dump.rdb.gz", payload.as_slice())]);

        let (tx, rx) = tokio::sync::mpsc::channel(DOWNLOAD_CHANNEL_CAPACITY);
        let dest_for_task = dest.clone();
        let extractor = tokio::task::spawn_blocking(move || {
            extract_single_file(ChannelReader::new(rx), "dump.rdb.gz", &dest_for_task)
        });
        // Odd-sized chunks, so tar headers straddle chunk boundaries.
        for chunk in archive.chunks(1_337) {
            if tx.send(Ok(Bytes::copy_from_slice(chunk))).await.is_err() {
                break;
            }
        }
        drop(tx);

        let extracted = extractor.await.expect("join");
        assert_eq!(extracted.result, Ok(payload.len() as u64));
        assert_eq!(std::fs::read(&dest).expect("dest"), payload);
    }

    #[tokio::test]
    async fn channel_reader_surfaces_a_download_error() {
        let dir = tempfile::tempdir().expect("dir");
        let dest = dir.path().join("out.gz");
        let archive = tar_with(&[("dump.rdb.gz", vec![1_u8; 8192].as_slice())]);

        let (tx, rx) = tokio::sync::mpsc::channel(DOWNLOAD_CHANNEL_CAPACITY);
        let dest_for_task = dest.clone();
        let extractor = tokio::task::spawn_blocking(move || {
            extract_single_file(ChannelReader::new(rx), "dump.rdb.gz", &dest_for_task)
        });
        tx.send(Ok(Bytes::copy_from_slice(&archive[..1024])))
            .await
            .expect("first chunk");
        tx.send(Err(std::io::Error::other("connection reset by daemon")))
            .await
            .expect("error chunk");
        drop(tx);

        let extracted = extractor.await.expect("join");
        let reason = extracted.result.expect_err("download broke");
        assert!(reason.contains("connection reset by daemon"), "{reason}");
    }

    // ── Gzip streaming ───────────────────────────────────────────────────

    fn gunzip(compressed: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .read_to_end(&mut out)
            .expect("valid gzip");
        out
    }

    fn stdout(bytes: &[u8]) -> Result<LogOutput, String> {
        Ok(LogOutput::StdOut {
            message: Bytes::copy_from_slice(bytes),
        })
    }

    async fn gzip_collected(
        output: Vec<Result<LogOutput, String>>,
    ) -> (Result<ExecRead, CopyOutFailure>, Vec<u8>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(2);
        let collect = async {
            let mut all = Vec::new();
            while let Some(chunk) = rx.recv().await {
                all.extend_from_slice(&chunk);
            }
            all
        };
        tokio::join!(gzip_exec_output(futures::stream::iter(output), tx), collect)
    }

    #[tokio::test]
    async fn gzips_the_file_byte_for_byte_and_keeps_stderr_apart() {
        let payload: Vec<u8> = (0..300_000_u32).flat_map(u32::to_le_bytes).collect();
        let mut output: Vec<_> = payload.chunks(4096).map(stdout).collect();
        output.insert(
            3,
            Ok(LogOutput::StdErr {
                message: Bytes::from(vec![b'w'; 2 * MAX_STDERR_BYTES]),
            }),
        );

        let (read, compressed) = gzip_collected(output).await;

        let read = read.expect("read");
        assert_eq!(read.bytes, payload.len() as u64);
        assert_eq!(read.stderr.len(), MAX_STDERR_BYTES);
        assert_eq!(gunzip(&compressed), payload);
    }

    #[test]
    fn only_a_read_of_the_whole_file_is_accepted() {
        let read = ExecRead {
            bytes: 100,
            stderr: "cat: /f: Permission denied\n".to_string(),
        };

        assert_eq!(read.verify("/f", Some(0), 100), Ok(()));
        let short = read.verify("/f", Some(0), 101).expect_err("short");
        assert!(short.contains("100 of 101"), "{short}");
        let refused = read.verify("/f", Some(1), 100).expect_err("exit code");
        assert!(refused.contains("Permission denied"), "{refused}");
        assert!(read.verify("/f", None, 100).is_err());
    }

    #[tokio::test]
    async fn a_failed_exec_stream_is_reported_even_after_the_last_byte() {
        let (read, _) = gzip_collected(vec![
            stdout(&[7; 4096]),
            Err("connection reset".to_string()),
        ])
        .await;

        let Err(CopyOutFailure::Failed(reason)) = read else {
            panic!("a failed stream must fail the read");
        };
        assert!(reason.contains("connection reset"), "{reason}");
    }

    /// The read must wait for the upload: with nothing reading the output,
    /// only a bounded part of a large file may ever be pulled from Docker.
    #[tokio::test]
    async fn gzipping_pulls_only_a_bounded_amount_ahead_of_the_receiver() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        const FILE_BYTES: usize = 64 * 1024 * 1024;
        let pulled = Arc::new(AtomicUsize::new(0));
        let counter = pulled.clone();
        // Incompressible, so the output backs up instead of shrinking away.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let output = futures::stream::iter((0..FILE_BYTES / 65_536).map(move |_| {
            counter.fetch_add(65_536, Ordering::SeqCst);
            let mut chunk = Vec::with_capacity(65_536);
            while chunk.len() < 65_536 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                chunk.extend_from_slice(&state.to_le_bytes());
            }
            stdout(&chunk)
        }));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let task = tokio::spawn(gzip_exec_output(output, tx));

        // Wait until the pipeline is full: it stops pulling.
        let mut before = usize::MAX;
        while before != pulled.load(Ordering::SeqCst) || before == 0 {
            before = pulled.load(Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        assert!(
            before <= 4 * 1024 * 1024,
            "{before} bytes pulled with nothing read"
        );

        while rx.recv().await.is_some() {}
        let read = task.await.expect("task").expect("read");
        assert_eq!(read.bytes, FILE_BYTES as u64);
    }

    #[tokio::test]
    async fn a_receiver_that_gives_up_ends_a_read_that_sends_nothing() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(gzip_exec_output(
            futures::stream::pending::<Result<LogOutput, String>>(),
            tx,
        ));
        drop(rx);

        let read = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("the read must not wait for the container")
            .expect("task");

        assert!(matches!(read, Err(CopyOutFailure::Failed(_))), "{read:?}");
    }

    /// Reads a file larger than one pipe buffer from a real container.
    #[tokio::test]
    async fn reads_a_file_from_a_running_container() {
        let Ok(docker) = Docker::connect_with_defaults() else {
            eprintln!("Docker is not available; skipping");
            return;
        };
        if docker.ping().await.is_err() {
            eprintln!("Docker is not available; skipping");
            return;
        }
        let Some(container) = start_test_container(&docker).await else {
            eprintln!("could not start a test container; skipping");
            return;
        };
        let read = |path: &'static str, expected: u64| {
            let docker = docker.clone();
            let container = container.clone();
            async move {
                let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(4);
                let collect = async {
                    let mut all = Vec::new();
                    while let Some(chunk) = rx.recv().await {
                        all.extend_from_slice(&chunk);
                    }
                    all
                };
                tokio::join!(
                    gzip_file_out_of_container(&docker, &container, path, expected, tx),
                    collect
                )
            }
        };

        // The container writes the file after it started.
        let mut attempts = 0;
        let (whole, compressed) = loop {
            let answer = read("/data.bin", 3_000_000).await;
            attempts += 1;
            if answer.0.is_ok() || attempts == 40 {
                break answer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };
        let (wrong_size, _) = read("/data.bin", 3_000_001).await;
        let (missing, _) = read("/missing.bin", 1).await;
        let _ = docker
            .remove_container(
                &container,
                Some(
                    bollard::query_parameters::RemoveContainerOptionsBuilder::new()
                        .force(true)
                        .build(),
                ),
            )
            .await;

        assert_eq!(whole, Ok(()));
        assert_eq!(gunzip(&compressed), vec![0_u8; 3_000_000]);
        assert!(wrong_size.is_err());
        let Err(CopyOutFailure::Failed(reason)) = missing else {
            panic!("a missing file must fail the read");
        };
        assert!(reason.contains("No such file"), "{reason}");
    }

    /// A running container holding `/data.bin`, 3,000,000 zero bytes.
    async fn start_test_container(docker: &Docker) -> Option<String> {
        const IMAGE: &str = "alpine:3.20";
        if docker.inspect_image(IMAGE).await.is_err() {
            let mut pull = docker.create_image(
                Some(
                    bollard::query_parameters::CreateImageOptionsBuilder::new()
                        .from_image(IMAGE)
                        .build(),
                ),
                None,
                None,
            );
            while let Some(step) = pull.next().await {
                step.ok()?;
            }
        }
        let created = docker
            .create_container(
                None::<bollard::query_parameters::CreateContainerOptions>,
                bollard::models::ContainerCreateBody {
                    image: Some(IMAGE.to_string()),
                    cmd: Some(vec![
                        "sh".to_string(),
                        "-c".to_string(),
                        "head -c 3000000 /dev/zero > /data.bin; sleep 60".to_string(),
                    ]),
                    host_config: Some(bollard::models::HostConfig {
                        auto_remove: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .ok()?;
        docker
            .start_container(
                &created.id,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .ok()?;
        Some(created.id)
    }
}
