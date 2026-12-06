// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Saving a repository archive a provider answered with to disk, shared by
//! every provider's `download_archive`.

use std::path::Path;

use futures::{Stream, StreamExt};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::services::git_provider::{ArchiveProgress, ArchiveProgressSender, GitProviderError};

/// The largest archive saved. The client's timeout bounds a stalled
/// download but not the size of a steady one, so an unexpectedly huge (or
/// hostile) archive could otherwise fill the control plane's volume.
pub(crate) const MAX_ARCHIVE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Progress is reported at most every 512 KiB, so a slow link still shows
/// steady movement without flooding the log.
const PROGRESS_STEP: u64 = 512 * 1024;

/// Streams the archive in `response` to `target_path`, reporting progress
/// to `progress`. When it returns `Ok`, the whole archive is in the file:
/// callers read it straight away. On an error the partial file is removed.
pub(crate) async fn save_archive(
    response: reqwest::Response,
    target_path: &Path,
    progress: Option<&ArchiveProgressSender>,
) -> Result<(), GitProviderError> {
    let total_bytes = response.content_length();
    save_stream(
        response.bytes_stream(),
        total_bytes,
        target_path,
        MAX_ARCHIVE_BYTES,
        progress,
    )
    .await
}

/// [`save_archive`] for any body `stream`, of `total_bytes` if announced,
/// refused past `limit` bytes.
async fn save_stream<S, E>(
    stream: S,
    total_bytes: Option<u64>,
    target_path: &Path,
    limit: u64,
    progress: Option<&ArchiveProgressSender>,
) -> Result<(), GitProviderError>
where
    S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    // Reject an oversized `Content-Length` up front; the same ceiling is
    // enforced while streaming in case the header lies or is absent.
    if let Some(len) = total_bytes {
        if len > limit {
            return Err(GitProviderError::ApiError(format!(
                "Archive too large: Content-Length {} exceeds limit {} bytes",
                len, limit
            )));
        }
    }

    let file = tokio::fs::File::create(target_path).await.map_err(|e| {
        GitProviderError::Other(format!(
            "Failed to create archive file {}: {}",
            target_path.display(),
            e
        ))
    })?;
    tracing::debug!(
        "Archive: streaming body to {} (content_length={:?})",
        target_path.display(),
        total_bytes
    );

    match write_archive(stream, file, total_bytes, limit, progress).await {
        Ok(bytes) => {
            tracing::debug!(
                "Archive: wrote {} bytes to {}",
                bytes,
                target_path.display()
            );
            Ok(())
        }
        Err(error) => {
            // Best effort: the error is what the caller needs to see.
            let _ = tokio::fs::remove_file(target_path).await;
            Err(error)
        }
    }
}

/// Writes every chunk of `stream` to `writer`, up to `limit` bytes, and
/// returns how many it wrote once they are all written.
///
/// It flushes before returning: a `tokio::fs::File` reports a write done as
/// soon as the chunk is handed to the blocking pool, so without the flush a
/// caller opening the file next can find it empty or short.
async fn write_archive<S, E, W>(
    mut stream: S,
    mut writer: W,
    total_bytes: Option<u64>,
    limit: u64,
    progress: Option<&ArchiveProgressSender>,
) -> Result<u64, GitProviderError>
where
    S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: std::fmt::Display,
    W: AsyncWrite + Unpin,
{
    let mut next_progress_at: u64 = PROGRESS_STEP;
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|e| GitProviderError::ApiError(format!("Failed to read chunk: {}", e)))?;
        written = written.saturating_add(chunk.len() as u64);
        if written > limit {
            return Err(GitProviderError::ApiError(format!(
                "Archive exceeded maximum size of {} bytes mid-stream",
                limit
            )));
        }
        if let Some(tx) = progress {
            if written >= next_progress_at {
                // A full or closed channel drops the update: progress never
                // holds the download back.
                let _ = tx.try_send(ArchiveProgress {
                    downloaded_bytes: written,
                    total_bytes,
                });
                next_progress_at = written.saturating_add(PROGRESS_STEP);
            }
        }
        writer
            .write_all(&chunk)
            .await
            .map_err(|e| GitProviderError::Other(format!("Failed to write chunk: {}", e)))?;
    }
    writer.flush().await.map_err(|e| {
        GitProviderError::Other(format!(
            "Failed to finish writing the archive after {} bytes: {}",
            written, e
        ))
    })?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// A writer like a `tokio::fs::File` under load: a write is accepted at
    /// once but only lands when the writer is flushed.
    #[derive(Default)]
    struct LandsOnFlush {
        accepted: Vec<u8>,
        landed: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl AsyncWrite for LandsOnFlush {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.accepted.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let accepted = std::mem::take(&mut self.accepted);
            self.landed.lock().unwrap().extend(accepted);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    fn chunks(parts: &[&'static [u8]]) -> impl Stream<Item = Result<bytes::Bytes, String>> + Unpin {
        futures::stream::iter(
            parts
                .iter()
                .map(|part| Ok(bytes::Bytes::from_static(part)))
                .collect::<Vec<_>>(),
        )
    }

    /// The archive is whole when the write returns, even through a writer
    /// that only lands data on flush: callers extract it straight away.
    #[tokio::test]
    async fn the_whole_archive_has_landed_when_the_write_returns() {
        let writer = LandsOnFlush::default();
        let landed = writer.landed.clone();

        let written = write_archive(
            chunks(&[b"first ", b"second ", b"last"]),
            writer,
            None,
            MAX_ARCHIVE_BYTES,
            None,
        )
        .await
        .expect("written");

        assert_eq!(written, 17);
        assert_eq!(landed.lock().unwrap().as_slice(), b"first second last");
    }

    /// A body longer than the limit is refused once it passes it, whatever
    /// the server announced.
    #[tokio::test]
    async fn a_body_past_the_limit_is_refused() {
        let error = write_archive(
            chunks(&[b"12345", b"67890"]),
            LandsOnFlush::default(),
            Some(5),
            8,
            None,
        )
        .await
        .expect_err("past the limit");
        assert_eq!(
            error.to_string(),
            GitProviderError::ApiError(
                "Archive exceeded maximum size of 8 bytes mid-stream".to_string()
            )
            .to_string()
        );
    }

    /// A body that breaks off is an error naming the cause, not a short
    /// archive reported as downloaded.
    #[tokio::test]
    async fn a_broken_body_is_an_error() {
        let stream = futures::stream::iter(vec![
            Ok(bytes::Bytes::from_static(b"start")),
            Err("connection reset".to_string()),
        ]);
        let error = write_archive(stream, LandsOnFlush::default(), None, 100, None)
            .await
            .expect_err("broken body");
        assert!(error.to_string().contains("connection reset"), "{error}");
    }

    /// Through a real file and a real response: the file holds the whole
    /// body as soon as the save returns.
    #[tokio::test]
    async fn a_saved_archive_is_complete_on_disk() {
        let mut server = mockito::Server::new_async().await;
        let body = vec![b'x'; 3 * 1024 * 1024 + 7];
        let _archive = server
            .mock("GET", "/archive.tar.gz")
            .with_status(200)
            .with_body(body.clone())
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("archive.tar.gz");
        let response = reqwest::Client::new()
            .get(format!("{}/archive.tar.gz", server.url()))
            .send()
            .await
            .unwrap();

        save_archive(response, &target, None).await.expect("saved");

        assert_eq!(std::fs::read(&target).unwrap(), body);
    }

    /// A save that fails part-way leaves no partial file behind for a
    /// caller to mistake for an archive.
    #[tokio::test]
    async fn a_failed_save_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("archive.tar.gz");
        let broken = futures::stream::iter(vec![
            Ok(bytes::Bytes::from_static(b"start")),
            Err("connection reset".to_string()),
        ]);
        let error = save_stream(broken, None, &target, 100, None)
            .await
            .expect_err("broken body");
        assert!(error.to_string().contains("connection reset"), "{error}");
        assert!(!target.exists(), "the partial file is removed");

        save_stream(chunks(&[b"12345", b"67890"]), None, &target, 8, None)
            .await
            .expect_err("past the limit");
        assert!(!target.exists(), "the partial file is removed");

        let error = save_stream(chunks(&[b"12345"]), Some(9), &target, 8, None)
            .await
            .expect_err("announced past the limit");
        assert!(error.to_string().contains("Archive too large"), "{error}");
        assert!(!target.exists(), "nothing is created");
    }
}
