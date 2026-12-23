// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Live tail service for real-time log streaming via SSE
//!
//! Reads from the in-memory ingest buffer broadcast channel.
//! Filters are applied server-side before streaming to the client.

use std::sync::{Arc, OnceLock};

use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use crate::types::{LogLine, TailFilter};

/// Hands every collected line to whoever is tailing live.
///
/// Lines are shared, not copied: a channel slot is sized by what it holds and
/// all of them are allocated up front, so holding whole lines cost 5 MB
/// before anyone tailed.
///
/// The channel itself is made by the first tail, for the same reason: its
/// slots are half a megabyte at the collector's capacity, on every server,
/// and most never have anyone tailing. Once made it is kept.
#[derive(Clone)]
pub struct TailSender(Arc<TailChannel>);

struct TailChannel {
    capacity: usize,
    sender: OnceLock<broadcast::Sender<Arc<LogLine>>>,
}

impl TailSender {
    /// A sender that keeps the last `capacity` lines for a slow subscriber.
    pub fn new(capacity: usize) -> Self {
        Self(Arc::new(TailChannel {
            capacity,
            sender: OnceLock::new(),
        }))
    }

    /// Sends `line` to everyone tailing. Does not copy it when nobody is.
    pub fn publish(&self, line: &LogLine) {
        if let Some(sender) = self.tailed() {
            // Fails only when the last subscriber has just left.
            let _ = sender.send(Arc::new(line.clone()));
        }
    }

    pub fn has_subscribers(&self) -> bool {
        self.tailed().is_some()
    }

    /// The channel, while somebody is tailing.
    fn tailed(&self) -> Option<&broadcast::Sender<Arc<LogLine>>> {
        self.0
            .sender
            .get()
            .filter(|sender| sender.receiver_count() > 0)
    }

    /// Lines held for subscribers that have not read them yet.
    #[cfg(test)]
    fn queued(&self) -> usize {
        self.0.sender.get().map_or(0, broadcast::Sender::len)
    }

    fn subscriber_count(&self) -> usize {
        self.0
            .sender
            .get()
            .map_or(0, broadcast::Sender::receiver_count)
    }

    fn subscribe(&self) -> broadcast::Receiver<Arc<LogLine>> {
        self.0
            .sender
            .get_or_init(|| broadcast::channel(self.0.capacity).0)
            .subscribe()
    }
}

/// Service for live-tailing logs via Server-Sent Events.
///
/// The tail endpoint does not store or re-index lines — it reads directly from
/// the in-memory ingest buffer's broadcast channel.
pub struct TailService {
    tail_tx: TailSender,
}

impl TailService {
    /// Create a new TailService from the collector's broadcast sender.
    pub fn new(tail_tx: TailSender) -> Self {
        Self { tail_tx }
    }

    /// Create a filtered stream of log lines matching the given filter.
    ///
    /// The returned stream applies level and text filters server-side before
    /// yielding lines. The stream will complete when the underlying broadcast
    /// channel is dropped.
    pub fn subscribe(
        &self,
        filter: TailFilter,
    ) -> impl tokio_stream::Stream<Item = LogLine> + Send + 'static {
        let rx = self.tail_tx.subscribe();
        let stream = BroadcastStream::new(rx);

        stream.filter_map(move |result| {
            match result {
                Ok(line) => {
                    if matches_tail_filter(&line, &filter) {
                        Some(Arc::unwrap_or_clone(line))
                    } else {
                        None
                    }
                }
                Err(_) => None, // Lag or closed channel
            }
        })
    }

    /// Get the current number of active subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.tail_tx.subscriber_count()
    }
}

/// Check if a log line matches the tail filter.
fn matches_tail_filter(line: &LogLine, filter: &TailFilter) -> bool {
    // External-service tail: match on the service dimension, not project_id
    // (external-service lines carry the sentinel project_id = 0).
    if let Some(svc_id) = filter.external_service_id {
        if line.external_service_id != Some(svc_id) {
            return false;
        }
    } else {
        // Deployment/application tail: project ID must match.
        if line.project_id != filter.project_id {
            return false;
        }
    }

    // Service must match
    if line.service != filter.service {
        return false;
    }

    // Environment must match
    if line.env != filter.env {
        return false;
    }

    // Level filter
    if !filter.levels.is_empty() && !filter.levels.contains(&line.level) {
        return false;
    }

    // Text filter (substring match, case-insensitive)
    if let Some(ref text) = filter.text {
        if !line.msg.to_lowercase().contains(&text.to_lowercase()) {
            return false;
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{LogLevel, LogStream};

    fn make_line(service: &str, level: LogLevel, msg: &str) -> LogLine {
        LogLine {
            ts: chrono::Utc::now(),
            stream: LogStream::Stdout,
            level,
            msg: msg.to_string(),
            fields: None,
            container_id: "cnt1".to_string(),
            service: service.to_string(),
            env: "1".to_string(),
            project_id: 42,
            external_service_id: None,
            deploy_id: None,
            node_id: None,
            node_name: None,
        }
    }

    fn make_filter(service: &str) -> TailFilter {
        TailFilter {
            project_id: 42,
            external_service_id: None,
            service: service.to_string(),
            env: "1".to_string(),
            levels: vec![],
            text: None,
        }
    }

    #[test]
    fn test_matches_tail_filter_basic() {
        let line = make_line("web", LogLevel::Info, "hello");
        let filter = make_filter("web");
        assert!(matches_tail_filter(&line, &filter));
    }

    #[test]
    fn test_matches_tail_filter_wrong_service() {
        let line = make_line("api", LogLevel::Info, "hello");
        let filter = make_filter("web");
        assert!(!matches_tail_filter(&line, &filter));
    }

    #[test]
    fn test_matches_tail_filter_level() {
        let line = make_line("web", LogLevel::Info, "hello");
        let mut filter = make_filter("web");
        filter.levels = vec![LogLevel::Error];
        assert!(!matches_tail_filter(&line, &filter));
    }

    #[test]
    fn test_matches_tail_filter_text() {
        let line = make_line("web", LogLevel::Error, "database timeout");
        let mut filter = make_filter("web");
        filter.text = Some("timeout".to_string());
        assert!(matches_tail_filter(&line, &filter));

        filter.text = Some("connection".to_string());
        assert!(!matches_tail_filter(&line, &filter));
    }

    #[test]
    fn test_matches_tail_filter_wrong_project() {
        let mut line = make_line("web", LogLevel::Info, "hello");
        line.project_id = 999; // Different project
        let filter = make_filter("web");
        assert!(!matches_tail_filter(&line, &filter));
    }

    #[tokio::test]
    async fn test_subscribe_receives_matching_lines() {
        let tx = TailSender::new(100);
        let service = TailService::new(tx.clone());

        let filter = make_filter("web");
        let mut stream = Box::pin(service.subscribe(filter));

        // Send a matching line
        let line = make_line("web", LogLevel::Info, "test");
        tx.publish(&line);

        // Send a non-matching line (different service)
        tx.publish(&make_line("api", LogLevel::Info, "other"));

        tx.publish(&make_line("web", LogLevel::Info, "second"));

        assert_eq!(stream.next().await.unwrap().msg, "test");
        assert_eq!(stream.next().await.unwrap().msg, "second");
    }

    /// The channel's slots are allocated when it is made, so a server nobody
    /// tails must not make it: not at startup and not for the lines it
    /// collects meanwhile.
    #[tokio::test]
    async fn the_channel_is_made_by_the_first_tail_and_kept() {
        let tx = TailSender::new(16_384);
        let service = TailService::new(tx.clone());
        tx.publish(&make_line("web", LogLevel::Info, "before anyone tails"));
        assert!(tx.0.sender.get().is_none());
        assert!(!tx.has_subscribers());
        assert_eq!(service.subscriber_count(), 0);

        let mut stream = Box::pin(service.subscribe(make_filter("web")));
        assert!(tx.0.sender.get().is_some());
        assert!(tx.has_subscribers());
        assert_eq!(service.subscriber_count(), 1);
        tx.publish(&make_line("web", LogLevel::Info, "tailed"));
        assert_eq!(stream.next().await.unwrap().msg, "tailed");

        // The next tail finds the same channel, and gets only what follows.
        drop(stream);
        assert!(!tx.has_subscribers());
        tx.publish(&make_line("web", LogLevel::Info, "between tails"));
        assert_eq!(tx.queued(), 0);
        let mut again = Box::pin(service.subscribe(make_filter("web")));
        tx.publish(&make_line("web", LogLevel::Info, "tailed again"));
        assert_eq!(again.next().await.unwrap().msg, "tailed again");
    }

    #[tokio::test]
    async fn every_subscriber_gets_the_line() {
        let tx = TailSender::new(16);
        let service = TailService::new(tx.clone());
        let mut first = Box::pin(service.subscribe(make_filter("web")));
        let mut second = Box::pin(service.subscribe(make_filter("web")));

        tx.publish(&make_line("web", LogLevel::Info, "shared"));

        assert_eq!(first.next().await.unwrap().msg, "shared");
        assert_eq!(second.next().await.unwrap().msg, "shared");
    }

    #[tokio::test]
    async fn a_line_published_while_nobody_tails_is_not_kept() {
        let tx = TailSender::new(16);
        tx.publish(&make_line("web", LogLevel::Info, "before"));
        assert!(!tx.has_subscribers());
        assert_eq!(tx.queued(), 0);

        let service = TailService::new(tx.clone());
        let mut stream = Box::pin(service.subscribe(make_filter("web")));
        assert!(tx.has_subscribers());
        tx.publish(&make_line("web", LogLevel::Info, "after"));
        assert_eq!(stream.next().await.unwrap().msg, "after");

        drop(stream);
        assert!(!tx.has_subscribers());
    }

    #[test]
    fn a_channel_slot_does_not_hold_a_whole_line() {
        assert!(std::mem::size_of::<Arc<LogLine>>() * 10 < std::mem::size_of::<LogLine>());
    }
}
