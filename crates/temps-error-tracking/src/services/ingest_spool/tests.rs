// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;

/// A writer that records what it stored and fails on command.
#[derive(Default)]
struct RecordingWriter {
    stored: Mutex<Vec<String>>,
    down: AtomicBool,
    /// Messages refused every time (poison).
    poison: Mutex<Vec<String>>,
    calls: AtomicUsize,
    /// Go down once this many events are stored.
    down_after: Mutex<Option<usize>>,
    /// Refuse every event, as a store with a full disk does under a code
    /// the classifier does not know.
    refuse_all: AtomicBool,
    /// Messages whose next write loses a race (deadlock) once.
    contend_once: Mutex<Vec<String>>,
}

impl RecordingWriter {
    fn stored(&self) -> Vec<String> {
        self.stored.lock().unwrap().clone()
    }
}

fn message_of(event: &SpooledEvent) -> String {
    event.event.exception_value.clone().unwrap_or_default()
}

#[async_trait::async_trait]
impl ErrorEventWriter for RecordingWriter {
    async fn write_batch(
        &self,
        events: &[SpooledEvent],
    ) -> Vec<Result<WriteOutcome, EventWriteError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        events
            .iter()
            .map(|event| {
                let project_id = event.event.project_id;
                if self.down.load(Ordering::SeqCst) {
                    return Err(EventWriteError::Unavailable {
                        project_id,
                        reason: "connection refused".into(),
                    });
                }
                if let Some(limit) = *self.down_after.lock().unwrap() {
                    if self.stored.lock().unwrap().len() >= limit {
                        self.down.store(true, Ordering::SeqCst);
                        return Err(EventWriteError::Unavailable {
                            project_id,
                            reason: "connection refused".into(),
                        });
                    }
                }
                let message = message_of(event);
                if self.refuse_all.load(Ordering::SeqCst) {
                    return Err(EventWriteError::Rejected {
                        project_id,
                        reason: "could not extend file: No space left on device".into(),
                    });
                }
                {
                    let mut contend = self.contend_once.lock().unwrap();
                    if let Some(at) = contend.iter().position(|m| m == &message) {
                        contend.remove(at);
                        return Err(EventWriteError::Contended {
                            project_id,
                            reason: "deadlock detected".into(),
                        });
                    }
                }
                if self.poison.lock().unwrap().contains(&message) {
                    return Err(EventWriteError::Rejected {
                        project_id,
                        reason: "value too long".into(),
                    });
                }
                let mut stored = self.stored.lock().unwrap();
                if stored.contains(&message) {
                    return Ok(WriteOutcome::Duplicate);
                }
                stored.push(message);
                Ok(WriteOutcome::Stored)
            })
            .collect()
    }

    async fn is_available(&self) -> bool {
        !self.down.load(Ordering::SeqCst)
    }
}

fn event(project_id: i32, message: &str) -> CreateErrorEventData {
    CreateErrorEventData {
        project_id,
        source: Some("sentry".into()),
        exception_type: Some("Error".into()),
        exception_value: Some(message.into()),
        ..Default::default()
    }
}

fn record(messages: &[&str]) -> SpoolRecord {
    SpoolRecord::new(
        1,
        Some("192.0.2.10".into()),
        messages.iter().map(|m| event(1, m)).collect(),
    )
}

fn fast() -> DigesterOptions {
    DigesterOptions {
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(5),
        idle_poll: Duration::from_millis(5),
        disk_check_interval: Duration::from_secs(3600),
    }
}

fn limits() -> SpoolLimits {
    SpoolLimits {
        min_free_disk_bytes: 0,
        ..SpoolLimits::default()
    }
}

#[tokio::test]
async fn appended_events_are_digested_in_order_and_the_segment_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());

    spool.append(&record(&["a", "b"])).await.unwrap();
    spool.append(&record(&["c"])).await.unwrap();
    // Nothing is written before the segment is sealed: the handler did no
    // database write.
    assert!(writer.stored().is_empty());
    spool.seal().await;

    let report = digester.drain_once().await;
    assert_eq!(report.written, 3);
    assert_eq!(report.segments, 1);
    assert_eq!(writer.stored(), vec!["a", "b", "c"]);
    let status = spool.status();
    assert_eq!(status.accepted_events, 3);
    assert_eq!(status.written_events, 3);
    assert_eq!(status.spool_bytes, 0);
    assert!(segment::list_segments(dir.path()).unwrap().is_empty());
}

#[tokio::test]
async fn a_full_spool_refuses_the_append() {
    let dir = tempfile::tempdir().unwrap();
    let small = SpoolLimits {
        max_spool_bytes: 2000,
        ..limits()
    };
    let (spool, _digester) = ErrorSpool::open(dir.path(), small).unwrap();
    spool.append(&record(&["first"])).await.unwrap();
    let rejection = spool
        .append(&record(&["second", "third"]))
        .await
        .unwrap_err();
    match &rejection {
        SpoolRejection::SpoolFull {
            project_id,
            limit_bytes,
            ..
        } => {
            assert_eq!(*project_id, 1);
            assert_eq!(*limit_bytes, 2000);
        }
        other => panic!("expected SpoolFull, got {other:?}"),
    }
    assert!(rejection.retry_after_secs() > 0);
    assert_eq!(spool.status().rejected_spool_full, 1);
}

/// A burst of concurrent appends never takes the spool past its cap: each
/// append reserves its bytes before it is queued, so appends waiting for
/// the writer cannot all pass against the same free space.
#[tokio::test]
async fn a_concurrent_burst_stays_within_the_spool_cap() {
    let dir = tempfile::tempdir().unwrap();
    let sample = record(&["event 00"]);
    let record_bytes =
        serde_json::to_vec(&sample).unwrap().len() as u64 + segment::FRAME_HEADER_BYTES;
    let cap = record_bytes * 3;
    let small = SpoolLimits {
        max_spool_bytes: cap,
        ..limits()
    };
    let (spool, digester) = ErrorSpool::open(dir.path(), small).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    let mut tasks = Vec::new();
    for index in 0..64 {
        let spool = spool.clone();
        tasks.push(tokio::spawn(async move {
            spool.append(&record(&[&format!("event {index:02}")])).await
        }));
    }
    let mut accepted = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(()) => accepted += 1,
            Err(SpoolRejection::SpoolFull { .. }) => {}
            Err(other) => panic!("expected SpoolFull, got {other:?}"),
        }
    }
    let status = spool.status();
    assert!(
        status.spool_bytes <= cap,
        "{} bytes on disk with a cap of {cap}",
        status.spool_bytes
    );
    assert_eq!(accepted, 3);
    assert_eq!(status.rejected_spool_full, 61);
    // Every reservation was returned: once the spool drains, appends fit
    // again.
    spool.seal().await;
    assert_eq!(digester.drain_once().await.written, 3);
    spool.append(&record(&["after"])).await.unwrap();
}

/// An append that is cancelled (or times out) while its record waits for
/// the writer keeps its share of the caps until the writer handles the
/// record: a retry cannot reuse the space while the original is still
/// queued, and the share comes back once the writer is done with it.
#[tokio::test]
async fn a_cancelled_append_keeps_its_reservation_while_its_record_is_queued() {
    let dir = tempfile::tempdir().unwrap();
    let sample = record(&["event 00"]);
    let record_bytes =
        serde_json::to_vec(&sample).unwrap().len() as u64 + segment::FRAME_HEADER_BYTES;
    let small = SpoolLimits {
        max_spool_bytes: record_bytes,
        ..limits()
    };
    let (spool, _digester) = ErrorSpool::open(dir.path(), small).unwrap();
    // A handle whose writer queue nobody reads: the writer is stalled.
    let (sender, stalled) = std::sync::mpsc::sync_channel(8);
    let stuck = ErrorSpool {
        shared: spool.shared.clone(),
        sender,
    };

    let cancelled = tokio::time::timeout(
        Duration::from_millis(50),
        stuck.append(&record(&["event 00"])),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "the append waits for the stalled writer"
    );
    assert_eq!(
        spool.shared.reserved_disk_bytes.load(Ordering::Acquire),
        record_bytes,
        "the queued record still holds its disk reservation"
    );
    assert!(spool.shared.inflight_bytes.load(Ordering::Acquire) > 0);

    // A retry does not fit while the original is queued.
    let retry = stuck.append(&record(&["event 00"])).await.unwrap_err();
    assert!(
        matches!(retry, SpoolRejection::SpoolFull { .. }),
        "{retry:?}"
    );

    // Once the writer has handled the record, the share comes back.
    drop(stalled.recv().unwrap());
    assert_eq!(spool.shared.reserved_disk_bytes.load(Ordering::Acquire), 0);
    assert_eq!(spool.shared.inflight_bytes.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn an_exhausted_inflight_budget_refuses_the_append() {
    let dir = tempfile::tempdir().unwrap();
    let tiny = SpoolLimits {
        max_inflight_bytes: 16,
        ..limits()
    };
    let (spool, _digester) = ErrorSpool::open(dir.path(), tiny).unwrap();
    let rejection = spool.append(&record(&["too big"])).await.unwrap_err();
    assert!(matches!(
        rejection,
        SpoolRejection::Saturated {
            limit_bytes: 16,
            ..
        }
    ));
    assert_eq!(spool.status().rejected_saturated, 1);
}

/// A store outage is what the spool is for: appends keep being accepted
/// (up to the spool's own caps) while the digester waits, and everything
/// lands once the store is back.
#[tokio::test]
async fn an_unreachable_database_still_accepts_appends_into_the_spool() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    writer.down.store(true, Ordering::SeqCst);

    spool.append(&record(&["during outage"])).await.unwrap();
    spool.seal().await;
    let report = digester.drain_once().await;
    assert!(report.stalled);
    assert_eq!(report.dead_lettered, 0, "an outage never dead-letters");
    assert!(!spool.status().database_available);

    spool
        .append(&record(&["still accepted"]))
        .await
        .expect("the spool absorbs an outage");
    spool.seal().await;
    assert!(digester.drain_once().await.stalled);

    // Both acknowledged events are on disk and land once the store is back.
    writer.down.store(false, Ordering::SeqCst);
    let report = digester.drain_once().await;
    assert!(!report.stalled);
    assert_eq!(writer.stored(), vec!["during outage", "still accepted"]);
    assert!(spool.status().database_available);
}

#[tokio::test]
async fn a_probe_reopens_ingest_when_nothing_is_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    writer.down.store(true, Ordering::SeqCst);
    spool.append(&record(&["x"])).await.unwrap();
    spool.seal().await;
    assert!(digester.drain_once().await.stalled);
    writer.down.store(false, Ordering::SeqCst);
    assert!(digester.probe().await);
    assert!(spool.status().database_available);
}

#[tokio::test]
async fn acknowledged_events_are_replayed_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (spool, _digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
        spool.append(&record(&["before crash 1"])).await.unwrap();
        spool.append(&record(&["before crash 2"])).await.unwrap();
        // The process dies here: the segment is still open, never sealed,
        // never digested.
    }
    // Give the old writer thread time to notice its handle is gone.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    assert!(spool.status().replayed_segments >= 1);
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    let report = digester.drain_once().await;
    assert_eq!(report.written, 2);
    assert_eq!(writer.stored(), vec!["before crash 1", "before crash 2"]);
}

#[tokio::test]
async fn an_open_segment_left_by_a_crash_is_sealed_and_replayed() {
    let dir = tempfile::tempdir().unwrap();
    // Simulate a crash mid-write: an open segment with one whole record and
    // a torn second one.
    let payload = serde_json::to_vec(&record(&["survivor"])).unwrap();
    let mut file = segment::open_for_append(dir.path(), 3).unwrap();
    segment::write_frame(&mut file, &payload).unwrap();
    use std::io::Write;
    file.write_all(&[9, 0, 0, 0, 1, 2]).unwrap();
    drop(file);

    let (_spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    let report = digester.drain_once().await;
    assert_eq!(report.written, 1);
    assert_eq!(writer.stored(), vec!["survivor"]);
    assert_eq!(digester.status().torn_bytes, 6);
}

#[tokio::test]
async fn a_poison_event_moves_to_the_dead_letter_area() {
    let dir = tempfile::tempdir().unwrap();
    let poison_limits = SpoolLimits {
        max_attempts: 3,
        ..limits()
    };
    let (spool, digester) = ErrorSpool::open(dir.path(), poison_limits).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    writer.poison.lock().unwrap().push("poison".into());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());

    spool
        .append(&record(&["good", "poison", "also good"]))
        .await
        .unwrap();
    spool.seal().await;
    let report = digester.drain_once().await;
    assert_eq!(report.written, 2);
    assert_eq!(report.dead_lettered, 1);
    assert_eq!(writer.stored(), vec!["good", "also good"]);
    // Three attempts, then dead letter: the healthy events are not held back.
    assert_eq!(writer.calls.load(Ordering::SeqCst), 3);
    let letters: Vec<_> = std::fs::read_dir(dir.path().join(segment::DEAD_LETTER_DIR))
        .unwrap()
        .collect();
    assert_eq!(letters.len(), 1);
    let letter = std::fs::read_to_string(letters[0].as_ref().unwrap().path()).unwrap();
    assert!(letter.contains("value too long"));
    assert!(letter.contains("poison"));
    assert_eq!(spool.status().dead_lettered, 1);
    // The segment is done: it does not come back on the next pass.
    assert_eq!(digester.drain_once().await, DrainReport::default());
}

#[tokio::test]
async fn an_undecodable_record_is_dead_lettered_and_the_rest_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut file = segment::open_for_append(dir.path(), 1).unwrap();
    segment::write_frame(&mut file, b"{not json").unwrap();
    segment::write_frame(&mut file, &serde_json::to_vec(&record(&["fine"])).unwrap()).unwrap();
    drop(file);
    segment::seal(dir.path(), 1).unwrap();
    let (_spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    let report = digester.drain_once().await;
    assert_eq!(report.dead_lettered, 1);
    assert_eq!(writer.stored(), vec!["fine"]);
}

#[tokio::test]
async fn a_resumed_segment_skips_records_already_written() {
    let dir = tempfile::tempdir().unwrap();
    let small_batches = SpoolLimits {
        batch_events: 1,
        ..limits()
    };
    let (spool, digester) = ErrorSpool::open(dir.path(), small_batches).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    spool.append(&record(&["one"])).await.unwrap();
    spool.append(&record(&["two"])).await.unwrap();
    spool.seal().await;
    // The first record is written, then the store goes away.
    *writer.down_after.lock().unwrap() = Some(1);
    let first = digester.drain_once().await;
    assert!(first.stalled);
    assert_eq!(writer.stored(), vec!["one"]);
    *writer.down_after.lock().unwrap() = None;
    writer.down.store(false, Ordering::SeqCst);
    let second = digester.drain_once().await;
    assert_eq!(second.written, 1);
    assert_eq!(
        second.duplicates, 0,
        "the cursor skipped the written record"
    );
    assert_eq!(writer.stored(), vec!["one", "two"]);
}

#[tokio::test]
async fn low_disk_refuses_appends() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    spool.shared.disk_low.store(true, Ordering::SeqCst);
    let rejection = spool.append(&record(&["x"])).await.unwrap_err();
    assert!(matches!(rejection, SpoolRejection::DiskLow { .. }));
    assert_eq!(rejection.retry_after_secs(), 60);
    assert!(digester::disk_is_low(10, 11));
    assert!(!digester::disk_is_low(11, 11));
}

#[tokio::test]
async fn concurrent_appends_share_fsyncs_and_all_land() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    let mut tasks = Vec::new();
    for index in 0..200 {
        let spool = spool.clone();
        tasks.push(tokio::spawn(async move {
            spool.append(&record(&[&format!("event {index}")])).await
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    spool.seal().await;
    let report = digester.drain_once().await;
    assert_eq!(report.written, 200);
    assert_eq!(spool.status().inflight_bytes, 0);
}

#[tokio::test]
async fn a_cursor_left_without_its_segment_never_skips_a_new_record() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
        let writer = Arc::new(RecordingWriter::default());
        let mut digester = digester.with_writer(writer.clone()).with_options(fast());
        spool.append(&record(&["old 1"])).await.unwrap();
        spool.append(&record(&["old 2"])).await.unwrap();
        spool.seal().await;
        assert_eq!(digester.drain_once().await.written, 2);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    // The crash state of the old delete order: segment 1 is gone, but its
    // cursor, two records in, survived.
    let orphan = digester::cursor_path(dir.path(), 1);
    std::fs::write(&orphan, "2").unwrap();

    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    assert!(!orphan.exists(), "the orphan cursor is removed at startup");
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    spool.append(&record(&["new 1"])).await.unwrap();
    spool.append(&record(&["new 2"])).await.unwrap();
    spool.append(&record(&["new 3"])).await.unwrap();
    spool.seal().await;
    let report = digester.drain_once().await;
    assert_eq!(report.written, 3);
    assert_eq!(writer.stored(), vec!["new 1", "new 2", "new 3"]);
}

#[tokio::test]
async fn segment_numbers_are_not_reused_once_the_spool_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let used = {
        let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
        let writer = Arc::new(RecordingWriter::default());
        let mut digester = digester.with_writer(writer).with_options(fast());
        spool.append(&record(&["first"])).await.unwrap();
        let used = segment::list_segments(dir.path()).unwrap()[0].0;
        spool.seal().await;
        digester.drain_once().await;
        assert!(segment::list_segments(dir.path()).unwrap().is_empty());
        used
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (spool, _digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    spool.append(&record(&["second"])).await.unwrap();
    let next = segment::list_segments(dir.path()).unwrap()[0].0;
    assert!(
        next > used,
        "segment {next} reuses a number at or below {used}"
    );
}

#[tokio::test]
async fn a_dead_letter_is_never_overwritten_by_a_later_segment() {
    let dir = tempfile::tempdir().unwrap();
    // A dead letter of segment 7 from a previous run, the spool otherwise
    // empty and without a high-water file.
    let letters = dir.path().join(segment::DEAD_LETTER_DIR);
    std::fs::create_dir_all(&letters).unwrap();
    std::fs::write(letters.join("0000000000000007-000000-0.json"), "{}").unwrap();

    let (spool, _digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    spool.append(&record(&["after"])).await.unwrap();
    assert_eq!(segment::list_segments(dir.path()).unwrap()[0].0, 8);
}

#[tokio::test]
async fn a_batch_refused_whole_waits_for_the_store_instead_of_dead_lettering() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    writer.refuse_all.store(true, Ordering::SeqCst);
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    spool.append(&record(&["a", "b", "c"])).await.unwrap();
    spool.seal().await;

    // Several passes while the store refuses everything: nothing is lost.
    for _ in 0..3 {
        let report = digester.drain_once().await;
        assert!(report.stalled);
        assert_eq!(report.dead_lettered, 0);
    }
    assert_eq!(spool.status().dead_lettered, 0);
    assert_eq!(segment::list_segments(dir.path()).unwrap().len(), 1);

    writer.refuse_all.store(false, Ordering::SeqCst);
    let report = digester.drain_once().await;
    assert_eq!(report.written, 3);
    assert_eq!(writer.stored(), vec!["a", "b", "c"]);
}

#[tokio::test]
async fn a_batch_that_stays_refused_is_dead_lettered_in_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let poison_limits = SpoolLimits {
        max_attempts: 2,
        ..limits()
    };
    let (spool, digester) = ErrorSpool::open(dir.path(), poison_limits).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    writer.refuse_all.store(true, Ordering::SeqCst);
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    spool.append(&record(&["x", "y"])).await.unwrap();
    spool.seal().await;
    for _ in 0..digester::WHOLE_BATCH_REFUSAL_STALLS {
        assert!(digester.drain_once().await.stalled);
    }
    let report = digester.drain_once().await;
    assert_eq!(report.dead_lettered, 2);
    assert!(!report.stalled);
}

#[tokio::test]
async fn a_deadlock_retries_the_batch_without_stopping_ingest() {
    let dir = tempfile::tempdir().unwrap();
    let strict = SpoolLimits {
        max_attempts: 1,
        ..limits()
    };
    let (spool, digester) = ErrorSpool::open(dir.path(), strict).unwrap();
    let writer = Arc::new(RecordingWriter::default());
    writer.contend_once.lock().unwrap().push("b".into());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    spool.append(&record(&["a", "b"])).await.unwrap();
    spool.seal().await;
    let report = digester.drain_once().await;
    // One attempt allowed, yet the lost race neither dead-letters the event
    // nor marks the store unavailable.
    assert_eq!(report.written, 2);
    assert_eq!(report.dead_lettered, 0);
    assert!(spool.status().database_available);
    assert_eq!(writer.stored(), vec!["a", "b"]);
}

/// The bytes a record is stored as, as the digester reads them back.
fn frame_of(record: &SpoolRecord) -> Vec<u8> {
    serde_json::to_vec(record).unwrap()
}

#[test]
fn an_event_without_an_sdk_identity_gets_a_stable_replay_key() {
    let mut with_id = event(1, "with id");
    with_id.raw_sentry_event = Some(serde_json::json!({
        "event_id": "0123456789abcdef0123456789abcdef"
    }));
    let mut stored = record(&["first", "second"]);
    stored.events.push(with_id);
    let frame = frame_of(&stored);

    let first = super::digester::spooled_events(stored.clone(), &frame);
    let replay = super::digester::spooled_events(stored.clone(), &frame);
    let keys = |events: &[SpooledEvent]| -> Vec<Option<String>> {
        events.iter().map(|e| e.event.dedup_key.clone()).collect()
    };
    assert_eq!(
        keys(&first),
        keys(&replay),
        "a replay derives the same keys"
    );
    assert!(first[0].event.dedup_key.is_some());
    assert_ne!(
        first[0].event.dedup_key, first[1].event.dedup_key,
        "two events of one record are two occurrences"
    );
    assert_eq!(
        first[2].event.dedup_key, None,
        "a valid SDK event id stays the identity"
    );

    // The same payload accepted again is another occurrence, not a replay.
    let mut resent = stored.clone();
    resent.received_at += chrono::Duration::milliseconds(1);
    let again = super::digester::spooled_events(resent.clone(), &frame_of(&resent));
    assert_ne!(first[0].event.dedup_key, again[0].event.dedup_key);
}

#[test]
fn spooled_events_carry_the_time_the_server_accepted_them() {
    let mut stored = record(&["late"]);
    stored.received_at = Utc::now() - chrono::Duration::hours(2);
    let events = super::digester::spooled_events(stored.clone(), &frame_of(&stored));
    assert_eq!(events[0].event.received_at, Some(stored.received_at));
    // Never taken from a payload: the field does not serialize.
    let wire = serde_json::to_value(&events[0].event).unwrap();
    assert!(wire.get("received_at").is_none());
}

/// A segment replayed after a crash, before its cursor or deletion was
/// durable, stores each event without an SDK id once, at the time the
/// server accepted it rather than the time the backlog drained.
#[tokio::test]
#[serial_test::serial]
async fn a_replayed_record_is_stored_once_at_its_receive_time() {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    let test_db = temps_test_utils::setup_test_db().await;
    let db = test_db.connection_arc();
    let project_id = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
    let ingestion =
        crate::services::error_ingestion_service::ErrorIngestionService::new(db.clone());

    let accepted = Utc::now() - chrono::Duration::hours(3);
    let mut stored = SpoolRecord::new(
        project_id,
        None,
        vec![event(project_id, "replayed"), event(project_id, "replayed")],
    );
    stored.received_at = accepted;
    let frame = frame_of(&stored);

    for pass in 0..2 {
        for spooled in super::digester::spooled_events(stored.clone(), &frame) {
            let outcome = ingestion
                .process_with_outcome(spooled.event)
                .await
                .expect("store a spooled event");
            assert_eq!(outcome.inserted, pass == 0, "pass {pass}");
        }
    }

    let row = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS events, MIN(e.timestamp) AS first_at, MAX(e.timestamp) AS last_at, \
                    MAX(g.last_seen) AS last_seen, MAX(g.total_count) AS total \
             FROM error_events e JOIN error_groups g ON g.id = e.error_group_id \
             WHERE e.project_id = $1",
            [project_id.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    let events: i64 = row.try_get("", "events").unwrap();
    let total: i32 = row.try_get("", "total").unwrap();
    assert_eq!(events, 2, "two occurrences, each stored once");
    assert_eq!(total, 2);
    let close = |at: chrono::DateTime<Utc>| (at - accepted).num_milliseconds().abs() < 1;
    for column in ["first_at", "last_at", "last_seen"] {
        let at: chrono::DateTime<Utc> = row.try_get("", column).unwrap();
        assert!(close(at), "{column} is {at}, accepted at {accepted}");
    }
}

/// A backlog digested concurrently stores events out of order: an older
/// one counted after a newer one moves the group's first sighting back and
/// leaves its last sighting alone.
#[tokio::test]
#[serial_test::serial]
async fn an_older_event_counted_late_moves_first_seen_back() {
    use sea_orm::EntityTrait;
    let test_db = temps_test_utils::setup_test_db().await;
    let db = test_db.connection_arc();
    let project_id = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
    let ingestion =
        crate::services::error_ingestion_service::ErrorIngestionService::new(db.clone());
    let accepted = |hours: i64, message: &str| {
        let mut stored = SpoolRecord::new(project_id, None, vec![event(project_id, message)]);
        stored.received_at = Utc::now() - chrono::Duration::hours(hours);
        let frame = frame_of(&stored);
        (
            stored.received_at,
            super::digester::spooled_events(stored, &frame),
        )
    };
    let (newer_at, newer) = accepted(1, "out of order");
    let (older_at, older) = accepted(2, "out of order");
    let mut group_id = 0;
    for spooled in newer.into_iter().chain(older) {
        group_id = ingestion
            .process_with_outcome(spooled.event)
            .await
            .expect("store a spooled event")
            .group_id;
    }
    let group = temps_entities::error_groups::Entity::find_by_id(group_id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let close =
        |a: chrono::DateTime<Utc>, b: chrono::DateTime<Utc>| (a - b).num_milliseconds().abs() < 1;
    assert_eq!(group.total_count, 2);
    assert!(
        close(group.first_seen, older_at),
        "first_seen {}",
        group.first_seen
    );
    assert!(
        close(group.last_seen, newer_at),
        "last_seen {}",
        group.last_seen
    );
}

/// A segment is sealed once it is full or old enough, whichever comes
/// first, also when the writer never runs out of appends to take.
#[test]
fn a_segment_is_due_when_full_or_old_enough() {
    let max = 1024;
    let age = Duration::from_millis(500);
    assert!(!super::segment_due(10, Duration::from_millis(10), max, age));
    assert!(super::segment_due(
        1024,
        Duration::from_millis(10),
        max,
        age
    ));
    assert!(super::segment_due(10, Duration::from_millis(500), max, age));
    assert!(super::segment_due(10, Duration::from_secs(5), max, age));
}

/// The mark taken after an append is digested only once the segment
/// holding that append is: a stalled digester or a segment still open keeps
/// it pending, and a restart keeps the replayed segments pending.
#[tokio::test]
async fn a_mark_is_digested_once_every_event_before_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    assert!(spool.digested(spool.appended_mark()), "nothing to wait for");
    let writer = Arc::new(RecordingWriter::default());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());

    spool.append(&record(&["owner"])).await.unwrap();
    let mark = spool.appended_mark();
    assert!(!spool.digested(mark), "still in the open segment");
    writer.down.store(true, Ordering::SeqCst);
    spool.seal().await;
    assert!(digester.drain_once().await.stalled);
    assert!(!spool.digested(mark), "the digester is stalled");
    writer.down.store(false, Ordering::SeqCst);
    assert!(!digester.drain_once().await.stalled);
    assert!(spool.digested(mark));

    spool.append(&record(&["later"])).await.unwrap();
    let later = spool.appended_mark();
    assert!(later > mark);
    assert!(!spool.digested(later));
    // Sealed, as shutdown leaves it, so the restart only replays it.
    spool.seal().await;
    drop((spool, digester));

    // After a restart the replayed segment is still pending.
    let (spool, digester) = ErrorSpool::open(dir.path(), limits()).unwrap();
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    let restarted = spool.appended_mark();
    assert!(!spool.digested(restarted));
    digester.drain_once().await;
    assert!(spool.digested(restarted));
}

#[test]
fn a_segment_that_could_not_be_sealed_is_sealed_once_the_cause_clears() {
    let dir = tempfile::tempdir().unwrap();
    for seq in [1, 2] {
        let mut file = segment::open_for_append(dir.path(), seq).unwrap();
        segment::write_frame(&mut file, b"accepted").unwrap();
    }
    // A directory where the sealed file goes makes the rename fail, as a
    // full disk would.
    let blocker = segment::segment_path(dir.path(), 1, segment::SEALED_SUFFIX);
    std::fs::create_dir(&blocker).unwrap();
    std::fs::write(blocker.join("x"), b"x").unwrap();
    let sealed = Notify::new();
    let mut pending = PendingSeals::default();
    pending.seqs.extend([1, 2]);

    seal_pending(dir.path(), &sealed, &mut pending);
    // Nothing is sealed past the segment that failed.
    assert_eq!(pending.seqs, [1, 2]);
    assert!(pending.failing_since.is_some());
    let open = |seq| segment::segment_path(dir.path(), seq, segment::OPEN_SUFFIX);
    assert!(open(1).exists() && open(2).exists());

    std::fs::remove_dir_all(&blocker).unwrap();
    seal_pending(dir.path(), &sealed, &mut pending);
    assert!(pending.is_empty());
    assert!(pending.failing_since.is_none());
    let mut segments: Vec<(u64, String)> = segment::list_segments(dir.path())
        .unwrap()
        .into_iter()
        .map(|(seq, suffix, _)| (seq, suffix))
        .collect();
    segments.sort();
    assert_eq!(
        segments,
        vec![
            (1, segment::SEALED_SUFFIX.to_string()),
            (2, segment::SEALED_SUFFIX.to_string())
        ]
    );
}

#[test]
fn a_segment_stored_before_its_seal_was_retried_does_not_hold_back_later_ones() {
    let dir = tempfile::tempdir().unwrap();
    // Segment 1 was renamed, its directory sync failed, and the digester
    // has stored and removed it since; segment 2 is waiting to be sealed.
    let mut file = segment::open_for_append(dir.path(), 2).unwrap();
    segment::write_frame(&mut file, b"accepted").unwrap();
    let sealed = Notify::new();
    let mut pending = PendingSeals::default();
    pending.seqs.extend([1, 2]);

    seal_pending(dir.path(), &sealed, &mut pending);
    assert!(pending.is_empty(), "{:?}", pending.seqs);
    let segments: Vec<(u64, String)> = segment::list_segments(dir.path())
        .unwrap()
        .into_iter()
        .map(|(seq, suffix, _)| (seq, suffix))
        .collect();
    assert_eq!(segments, vec![(2, segment::SEALED_SUFFIX.to_string())]);
}

#[cfg(unix)]
#[tokio::test]
async fn spooled_events_are_readable_by_the_server_account_only() {
    use std::os::unix::fs::PermissionsExt;
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("spool");
    let letters = dir.join(segment::DEAD_LETTER_DIR);
    // As an older version left it under umask 022: everyone may list the
    // spool and read its files.
    std::fs::create_dir_all(&letters).unwrap();
    let old_letter = letters.join("0000000000000001-000000-0.json");
    std::fs::write(&old_letter, "{}").unwrap();
    for (path, old) in [(&dir, 0o755), (&letters, 0o755), (&old_letter, 0o644)] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(old)).unwrap();
    }

    let poison_limits = SpoolLimits {
        max_attempts: 1,
        ..limits()
    };
    let (spool, digester) = ErrorSpool::open(&dir, poison_limits).unwrap();
    assert_eq!(mode(&dir), 0o700, "the spool is tightened at startup");
    assert_eq!(mode(&letters), 0o700, "so is its dead-letter area");
    assert_eq!(
        mode(&old_letter),
        0o600,
        "and the files an older version left"
    );

    let writer = Arc::new(RecordingWriter::default());
    writer.poison.lock().unwrap().push("poison".into());
    let mut digester = digester.with_writer(writer.clone()).with_options(fast());
    spool.append(&record(&["good", "poison"])).await.unwrap();
    spool.seal().await;
    digester.drain_once().await;
    spool.append(&record(&["waiting"])).await.unwrap();

    let mut files = 0;
    for folder in [&dir, &letters] {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                files += 1;
                assert_eq!(mode(&path), 0o600, "{} is private", path.display());
            }
        }
    }
    // The open segment, the high-water mark and both dead letters.
    assert!(files >= 4, "only {files} spool files were checked");
}
