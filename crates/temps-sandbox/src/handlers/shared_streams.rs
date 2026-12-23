// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Streams a project member opened on a workspace shared with them end when
//! their access does.
//!
//! A log tail or a command's result stream is authorized when it opens. For
//! the workspace's creator that is the whole story; for a project member it
//! is not, because their grant can be revoked while the stream is open, and
//! command output can carry secrets. [`until_access_ends`] races the stream
//! against [`SandboxService::access_ended`], which re-checks the grant every
//! [`SHARED_STREAM_RECHECK`]: one row read and one grant lookup per open
//! stream per interval, and at most that long of output after a revocation.
//!
//! [`SandboxService::access_ended`]: crate::services::sandbox_service::SandboxService::access_ended

use std::future::Future;
use std::time::Duration;

use futures::{Stream, StreamExt};

use crate::error::SandboxError;

/// How often an open stream re-checks the caller's access to a workspace
/// shared with them.
pub(crate) const SHARED_STREAM_RECHECK: Duration = Duration::from_secs(30);

/// `live`, until `ended` resolves; then `on_end(error)` as the last item.
/// When `live` finishes first, `on_close` (if any) is its last item.
pub(crate) fn until_access_ends<T, S, F>(
    live: S,
    ended: F,
    on_end: impl FnOnce(SandboxError) -> T + Send + 'static,
    on_close: Option<T>,
) -> impl Stream<Item = T> + Send + 'static
where
    T: Send + 'static,
    S: Stream<Item = T> + Send + 'static,
    F: Future<Output = SandboxError> + Send + 'static,
{
    enum Step<T> {
        Item(Option<T>),
        Ended(SandboxError),
    }
    async_stream::stream! {
        let mut live = std::pin::pin!(live);
        let mut ended = std::pin::pin!(ended);
        loop {
            // The access check first, on every turn: polled after `live`,
            // a stream that always has another line buffered (a command
            // writing faster than the client reads) would never let it run,
            // and a revoked member would keep reading. Polling it is cheap
            // while it waits for its next recheck; once it resolves, lines
            // still buffered are not delivered.
            let step = tokio::select! {
                biased;
                error = &mut ended => Step::Ended(error),
                item = live.next() => Step::Item(item),
            };
            match step {
                Step::Item(Some(item)) => yield item,
                Step::Item(None) => {
                    if let Some(last) = on_close {
                        yield last;
                    }
                    break;
                }
                Step::Ended(error) => {
                    yield on_end(error);
                    break;
                }
            }
        }
    }
}

/// A machine-readable code and a caller-safe message for a stream that
/// ended because a lookup failed. Never carries a database or checker
/// error's own text; those stay in the server log.
pub(crate) fn stream_end_reason(sandbox_id: &str, error: &SandboxError) -> (&'static str, String) {
    match error {
        SandboxError::NotFound { .. } | SandboxError::ActionNotGranted { .. } => (
            "access_ended",
            format!("sandbox {sandbox_id} is gone or no longer shared with you"),
        ),
        SandboxError::AccessCheckFailed { .. } => (
            "access_check_failed",
            format!("could not confirm your access to sandbox {sandbox_id}; reconnect to retry"),
        ),
        SandboxError::JobNotFound { job_id, .. } => (
            "command_not_found",
            format!("command {job_id} is no longer tracked in sandbox {sandbox_id}"),
        ),
        other => {
            tracing::warn!(
                sandbox_id,
                error = %other,
                "sandbox stream: ending a stream on a failed lookup"
            );
            (
                "unavailable",
                format!("could not read the state of sandbox {sandbox_id}; reconnect to retry"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    fn gone() -> SandboxError {
        SandboxError::NotFound {
            sandbox_id: "sbx_0123456789abcdef".into(),
        }
    }

    #[tokio::test]
    async fn a_finished_stream_closes_with_its_last_item() {
        let out: Vec<String> = until_access_ends(
            stream::iter(["a".to_string(), "b".to_string()]),
            std::future::pending(),
            |_| "ended".to_string(),
            Some("done".to_string()),
        )
        .collect()
        .await;
        assert_eq!(out, ["a", "b", "done"]);
    }

    #[tokio::test]
    async fn ended_access_stops_a_live_stream_without_the_close_item() {
        let (tx, rx) = tokio::sync::mpsc::channel::<String>(4);
        tx.send("before".into()).await.expect("send");
        let (end_tx, end_rx) = tokio::sync::oneshot::channel::<()>();
        let ended = async move {
            let _ = end_rx.await;
            gone()
        };
        let mut out = Box::pin(until_access_ends(
            tokio_stream::wrappers::ReceiverStream::new(rx),
            ended,
            |error| format!("ended: {error}"),
            Some("done".to_string()),
        ));
        assert_eq!(out.next().await.as_deref(), Some("before"));
        end_tx.send(()).expect("end");
        let last = out.next().await.expect("an end item");
        assert!(last.starts_with("ended: "), "{last}");
        // The sender is still open: the stream stopped because access did.
        assert!(out.next().await.is_none());
        drop(tx);
    }

    #[tokio::test]
    async fn ended_access_stops_a_stream_that_always_has_output_ready() {
        // A command writing faster than the client reads: `live` is never
        // pending. The check still has to get its turn and end the stream.
        let ended = async {
            tokio::task::yield_now().await;
            gone()
        };
        let out: Vec<String> = until_access_ends(
            stream::repeat("line".to_string()),
            ended,
            |error| format!("ended: {error}"),
            Some("done".to_string()),
        )
        .take(1_000)
        .collect()
        .await;
        let last = out.last().expect("at least one item");
        assert!(last.starts_with("ended: "), "{last}");
        assert!(
            out.len() < 1_000,
            "the check never ran: {} items",
            out.len()
        );
    }

    #[tokio::test]
    async fn ended_access_drops_output_still_buffered() {
        let out: Vec<String> = until_access_ends(
            stream::iter(["buffered".to_string()]),
            std::future::ready(gone()),
            |error| format!("ended: {error}"),
            Some("done".to_string()),
        )
        .collect()
        .await;
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].starts_with("ended: "), "{out:?}");
    }

    #[test]
    fn a_failed_check_never_hands_its_cause_to_the_caller() {
        let (code, message) = stream_end_reason(
            "sbx_0123456789abcdef",
            &SandboxError::AccessCheckFailed {
                sandbox_id: "sbx_0123456789abcdef".into(),
                project_id: 3,
                reason: "connection refused to an internal database".into(),
            },
        );
        assert_eq!(code, "access_check_failed");
        assert!(!message.contains("internal database"), "{message}");
        let (code, _) = stream_end_reason("sbx_0123456789abcdef", &gone());
        assert_eq!(code, "access_ended");
    }
}
