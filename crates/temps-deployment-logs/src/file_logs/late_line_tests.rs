// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Logs that are still written to after they were archived.
//!
//! A deploy job ends when its container is healthy, which archives its log,
//! while the container's start-up output keeps arriving for some seconds.

use super::*;
use futures::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use tempfile::TempDir;
use tokio::sync::Semaphore;

/// Shaped like a real `deployment_jobs.log_id`.
const LOG_ID: &str = "proj/prod/2026/01/01/12/00/deployment-1-job-deploy_container.log";

/// Holds an upload back until the test lets it go.
struct UploadGate {
    reached: Semaphore,
    release: Semaphore,
}

/// An in-memory object store that counts requests and can be cut off.
#[derive(Default)]
struct TestArchive {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    chunks: Mutex<BTreeMap<(String, u64), Vec<u8>>>,
    unreachable: AtomicBool,
    /// Accepts a download and never answers it.
    stalled: AtomicBool,
    object_gets: AtomicUsize,
    object_puts: AtomicUsize,
    chunk_reads: AtomicUsize,
    gate: Mutex<Option<Arc<UploadGate>>>,
}

impl TestArchive {
    fn hold_next_upload(&self) -> Arc<UploadGate> {
        let gate = Arc::new(UploadGate {
            reached: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        *self.gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::SeqCst);
    }

    fn requests(&self) -> (usize, usize, usize) {
        (
            self.object_puts.load(Ordering::SeqCst),
            self.object_gets.load(Ordering::SeqCst),
            self.chunk_reads.load(Ordering::SeqCst),
        )
    }

    fn object(&self, key: &str) -> Option<String> {
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
    }

    fn get(&self, key: &str) -> Result<Vec<u8>, LogArchiveStorageError> {
        self.object_gets.fetch_add(1, Ordering::SeqCst);
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(LogArchiveStorageError::Download {
                bucket: "test".into(),
                key: key.into(),
                reason: "connection refused".into(),
            });
        }
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or_else(|| LogArchiveStorageError::NotFound {
                bucket: "test".into(),
                key: key.into(),
            })
    }

    fn chunks_of(&self, log_id: &str) -> Vec<DurableLogChunk> {
        self.chunk_reads.fetch_add(1, Ordering::SeqCst);
        self.chunks
            .lock()
            .unwrap()
            .iter()
            .filter(|((id, _), _)| id == log_id)
            .map(|((_, line), data)| DurableLogChunk {
                line: *line,
                data: data.clone(),
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl LogArchiveStorage for TestArchive {
    async fn upload_log(&self, key: &str, data: Vec<u8>) -> Result<(), LogArchiveStorageError> {
        self.object_puts.fetch_add(1, Ordering::SeqCst);
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(LogArchiveStorageError::Upload {
                bucket: "test".into(),
                key: key.into(),
                reason: "connection refused".into(),
                retryable: true,
            });
        }
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.reached.add_permits(1);
            gate.release.acquire().await.unwrap().forget();
        }
        self.objects.lock().unwrap().insert(key.into(), data);
        Ok(())
    }

    async fn download_log(&self, key: &str) -> Result<Vec<u8>, LogArchiveStorageError> {
        if self.stalled.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.get(key)
    }

    async fn download_log_suffix(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool), LogArchiveStorageError> {
        let data = self.get(key)?;
        let start = data.len().saturating_sub(max_bytes);
        Ok((data[start..].to_vec(), start > 0))
    }

    async fn upload_log_chunk(
        &self,
        log_id: &str,
        line: u64,
        data: Vec<u8>,
    ) -> Result<(), LogArchiveStorageError> {
        self.chunks
            .lock()
            .unwrap()
            .insert((log_id.into(), line), data);
        Ok(())
    }

    async fn download_log_chunks(
        &self,
        log_id: &str,
        after_line: u64,
        limit: usize,
    ) -> Result<Vec<DurableLogChunk>, LogArchiveStorageError> {
        let mut chunks = self.chunks_of(log_id);
        chunks.retain(|chunk| chunk.line > after_line);
        chunks.truncate(limit);
        Ok(chunks)
    }

    async fn download_recent_log_chunks(
        &self,
        log_id: &str,
        limit: usize,
    ) -> Result<Vec<DurableLogChunk>, LogArchiveStorageError> {
        let mut chunks = self.chunks_of(log_id);
        chunks.drain(..chunks.len().saturating_sub(limit));
        Ok(chunks)
    }

    async fn download_recent_log_chunks_bounded(
        &self,
        log_id: &str,
        limit: usize,
        _max_bytes: usize,
    ) -> Result<Vec<DurableLogChunk>, LogArchiveStorageError> {
        self.download_recent_log_chunks(log_id, limit).await
    }
}

struct Fixture {
    dir: TempDir,
    archive: Arc<TestArchive>,
    service: Arc<LogService>,
    durable_chunks: bool,
}

impl Fixture {
    fn new(durable_chunks: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let archive = Arc::new(TestArchive::default());
        let service = Self::start(&dir, &archive, durable_chunks);
        Self {
            dir,
            archive,
            service,
            durable_chunks,
        }
    }

    fn start(dir: &TempDir, archive: &Arc<TestArchive>, durable_chunks: bool) -> Arc<LogService> {
        Arc::new(LogService::with_archive_mode(
            dir.path().to_path_buf(),
            Some(archive.clone()),
            durable_chunks,
        ))
    }

    /// The server stops and starts again on the same disk.
    fn restart(&mut self) {
        self.service = Self::start(&self.dir, &self.archive, self.durable_chunks);
    }

    /// Releases before this one left no marker when they archived a log.
    fn forget_marker(&self) {
        let path = self.service.get_log_path(LOG_ID);
        std::fs::remove_file(late_lines::archived_marker(&path)).unwrap();
    }

    async fn read(&self) -> Vec<(u64, String)> {
        entries(&self.service.get_log_content(LOG_ID).await.unwrap())
    }

    async fn tail(&self, max_lines: usize) -> Vec<(u64, String)> {
        entries(&self.service.get_log_tail(LOG_ID, max_lines).await.unwrap())
    }

    /// What a stream replays before it waits for new lines or ends.
    async fn replay(&self, lines: usize) -> Vec<(u64, String)> {
        let mut stream = self
            .service
            .tail_log_with_replay(LOG_ID, lines)
            .await
            .unwrap();
        let mut received = String::new();
        while let Ok(Some(line)) =
            tokio::time::timeout(Duration::from_millis(300), stream.next()).await
        {
            received.push_str(&line.unwrap());
            received.push('\n');
        }
        entries(&received)
    }

    /// A log that was archived with two lines and then given two more.
    async fn with_late_lines() -> Self {
        let fixture = Self::new(false);
        fixture.write(&WHOLE[..2]).await;
        fixture.service.archive_log(LOG_ID).await.unwrap();
        fixture.write(&WHOLE[2..]).await;
        fixture
    }

    async fn write(&self, messages: &[&str]) {
        for message in messages {
            self.service.log_info(LOG_ID, *message).await.unwrap();
        }
    }

    fn archived(&self) -> Option<String> {
        self.archive.object(&self.service.archive_key(LOG_ID))
    }
}

const WHOLE: [&str; 4] = [
    "pulling image",
    "container healthy",
    "listening on 3000",
    "ready",
];

fn entries(content: &str) -> Vec<(u64, String)> {
    content
        .lines()
        .map(|line| {
            let entry = LogEntry::from_jsonl(line).unwrap();
            (entry.line, entry.message)
        })
        .collect()
}

fn numbered(messages: &[&str]) -> Vec<(u64, String)> {
    (1..).zip(messages.iter().map(|m| m.to_string())).collect()
}

#[tokio::test]
async fn late_lines_follow_the_archived_output() {
    let fixture = Fixture::with_late_lines().await;
    let whole = numbered(&WHOLE);

    assert_eq!(fixture.read().await, whole);
    assert_eq!(fixture.tail(100).await, whole);
    assert_eq!(fixture.replay(100).await, whole);
    for limit in 1..=4 {
        assert_eq!(fixture.tail(limit).await, whole[4 - limit..]);
        assert_eq!(fixture.replay(limit).await, whole[4 - limit..]);
    }
    assert!(fixture.tail(0).await.is_empty());
    assert!(fixture.replay(0).await.is_empty());
}

#[tokio::test]
async fn a_stream_numbers_live_late_lines_after_the_archived_output() {
    let fixture = Fixture::with_late_lines().await;
    let mut stream = fixture.service.tail_log(LOG_ID).await.unwrap();
    for _ in 0..4 {
        stream.next().await.unwrap().unwrap();
    }
    fixture.write(&["first request"]).await;
    let line = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(entries(&line), [(5, "first request".to_string())]);
}

#[tokio::test]
async fn a_second_archive_keeps_the_archived_output() {
    let mut fixture = Fixture::with_late_lines().await;
    let first = fixture.archived().unwrap();

    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(fixture.archived().unwrap(), first);
    assert_eq!(fixture.read().await, numbered(&WHOLE));

    // The same after a restart, and for a log split by an earlier release.
    fixture.restart();
    fixture.service.archive_log(LOG_ID).await.unwrap();
    fixture.forget_marker();
    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(fixture.archived().unwrap(), first);
    assert_eq!(fixture.read().await, numbered(&WHOLE));
}

#[tokio::test]
async fn late_lines_after_a_restart_follow_the_archived_output() {
    let mut fixture = Fixture::new(false);
    fixture.write(&WHOLE[..2]).await;
    fixture.service.archive_log(LOG_ID).await.unwrap();
    fixture.restart();
    fixture.write(&WHOLE[2..]).await;

    assert_eq!(fixture.read().await, numbered(&WHOLE));
    assert_eq!(fixture.tail(3).await, numbered(&WHOLE)[1..]);
    assert_eq!(fixture.replay(3).await, numbered(&WHOLE)[1..]);
}

#[tokio::test]
async fn a_log_split_by_an_earlier_release_reads_whole() {
    let mut fixture = Fixture::with_late_lines().await;
    fixture.forget_marker();
    fixture.restart();

    assert_eq!(fixture.read().await, numbered(&WHOLE));
    assert_eq!(fixture.tail(3).await, numbered(&WHOLE)[1..]);
    assert_eq!(fixture.replay(3).await, numbered(&WHOLE)[1..]);
}

#[tokio::test(start_paused = true)]
async fn late_lines_are_not_passed_off_as_the_log_while_the_archive_is_unreachable() {
    let fixture = Fixture::with_late_lines().await;
    fixture.archive.set_unreachable(true);

    for error in [
        fixture.service.get_log_content(LOG_ID).await.unwrap_err(),
        fixture.service.get_log_tail(LOG_ID, 9).await.unwrap_err(),
        fixture.service.tail_log(LOG_ID).await.err().unwrap(),
        fixture.service.archive_log(LOG_ID).await.unwrap_err(),
    ] {
        // Not `NotFound`: callers show that as an empty log.
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(error.to_string().contains("connection refused"), "{error}");
        assert!(error.to_string().contains(LOG_ID), "{error}");
    }

    fixture.archive.set_unreachable(false);
    assert_eq!(fixture.read().await, numbered(&WHOLE));
}

#[tokio::test]
async fn a_log_that_may_have_been_split_says_so_while_the_archive_is_unreachable() {
    let mut fixture = Fixture::with_late_lines().await;
    fixture.forget_marker();
    fixture.restart();
    fixture.archive.set_unreachable(true);

    let mut expected = vec![(0, ARCHIVE_UNCHECKED_NOTICE.to_string())];
    expected.extend(numbered(&WHOLE[2..]));
    assert_eq!(fixture.read().await, expected);
    assert_eq!(fixture.tail(9).await, expected);
    assert_eq!(fixture.replay(9).await, expected);
    // The last lines asked for are all here, so there is nothing to say.
    assert_eq!(fixture.tail(2).await, expected[1..]);
    let first = fixture.archived().unwrap();
    assert!(fixture.service.archive_log(LOG_ID).await.is_err());
    assert_eq!(fixture.archived().unwrap(), first);
}

#[tokio::test(start_paused = true)]
async fn a_full_read_does_not_wait_for_a_stalled_archive_forever() {
    let mut fixture = Fixture::with_late_lines().await;
    fixture.archive.stalled.store(true, Ordering::SeqCst);
    let error = fixture.service.get_log_content(LOG_ID).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);

    // Without a marker the local lines are shown, with the notice.
    fixture.forget_marker();
    fixture.restart();
    assert_eq!(
        fixture.read().await[0],
        (0, ARCHIVE_UNCHECKED_NOTICE.to_string())
    );

    std::fs::remove_file(fixture.service.get_log_path(LOG_ID)).unwrap();
    let error = fixture.service.get_log_content(LOG_ID).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn late_lines_say_when_the_archived_output_is_gone() {
    let fixture = Fixture::with_late_lines().await;
    fixture.archive.objects.lock().unwrap().clear();

    let mut expected = vec![(0, ARCHIVE_GONE_NOTICE.to_string())];
    expected.extend(numbered(&WHOLE[2..]));
    assert_eq!(fixture.read().await, expected);
    assert_eq!(fixture.tail(9).await, expected);
}

#[tokio::test(start_paused = true)]
async fn a_log_whose_upload_failed_stays_whole_and_is_archived_later() {
    let mut fixture = Fixture::new(false);
    fixture.write(&WHOLE[..2]).await;
    fixture.archive.set_unreachable(true);
    assert!(fixture.service.archive_log(LOG_ID).await.is_err());
    fixture.write(&WHOLE[2..]).await;
    assert_eq!(fixture.read().await, numbered(&WHOLE));
    assert_eq!(fixture.tail(9).await, numbered(&WHOLE));

    // Also by a later process, which has to ask the archive first.
    fixture.archive.set_unreachable(false);
    fixture.restart();
    assert_eq!(fixture.read().await, numbered(&WHOLE));
    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(entries(&fixture.archived().unwrap()), numbered(&WHOLE));
    assert!(!fixture.service.get_log_path(LOG_ID).exists());
    assert_eq!(fixture.read().await, numbered(&WHOLE));
}

#[tokio::test(start_paused = true)]
async fn lines_written_during_the_upload_are_archived_too() {
    let fixture = Fixture::new(false);
    fixture.write(&WHOLE[..2]).await;
    let gate = fixture.archive.hold_next_upload();
    let service = fixture.service.clone();
    let archiving = tokio::spawn(async move { service.archive_log(LOG_ID).await });
    gate.reached.acquire().await.unwrap().forget();
    fixture.write(&WHOLE[2..]).await;
    // A second call while the first one uploads leaves the log to it.
    fixture.service.archive_log(LOG_ID).await.unwrap();
    gate.release.add_permits(1);
    archiving.await.unwrap().unwrap();

    assert_eq!(entries(&fixture.archived().unwrap()), numbered(&WHOLE));
    assert!(!fixture.service.get_log_path(LOG_ID).exists());
    assert_eq!(fixture.archive.requests().0, 2);
    assert_eq!(fixture.read().await, numbered(&WHOLE));
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_archive_can_be_run_again() {
    let fixture = Fixture::new(false);
    fixture.write(&WHOLE).await;
    let gate = fixture.archive.hold_next_upload();
    let service = fixture.service.clone();
    let archiving = tokio::spawn(async move { service.archive_log(LOG_ID).await });
    gate.reached.acquire().await.unwrap().forget();
    archiving.abort();
    assert!(archiving.await.unwrap_err().is_cancelled());

    assert_eq!(fixture.read().await, numbered(&WHOLE));
    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(entries(&fixture.archived().unwrap()), numbered(&WHOLE));
    assert!(!fixture.service.get_log_path(LOG_ID).exists());
}

#[tokio::test]
async fn an_archived_file_left_on_disk_is_not_shown_twice() {
    let mut fixture = Fixture::new(false);
    fixture.write(&WHOLE[..2]).await;
    let path = fixture.service.get_log_path(LOG_ID);
    let local = std::fs::read(&path).unwrap();
    fixture.service.archive_log(LOG_ID).await.unwrap();
    std::fs::write(&path, local).unwrap();
    fixture.write(&WHOLE[2..]).await;
    assert_eq!(fixture.read().await, numbered(&WHOLE));

    // The process stopped after the upload, before it left the marker.
    fixture.forget_marker();
    fixture.restart();
    assert_eq!(fixture.read().await, numbered(&WHOLE));
    assert_eq!(fixture.tail(9).await, numbered(&WHOLE));
    assert_eq!(fixture.replay(9).await, numbered(&WHOLE));
    // It contains the archived output, so it may take its place.
    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(entries(&fixture.archived().unwrap()), numbered(&WHOLE));
}

#[tokio::test]
async fn a_log_without_late_lines_costs_no_extra_request() {
    let fixture = Fixture::new(false);
    fixture.write(&WHOLE).await;
    fixture.read().await;
    fixture.tail(9).await;
    fixture.replay(9).await;
    assert_eq!(fixture.archive.requests(), (0, 0, 0));

    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(fixture.archive.requests(), (1, 0, 0));
    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(fixture.archive.requests(), (1, 0, 0));

    fixture.read().await;
    assert_eq!(fixture.archive.requests(), (1, 1, 0));
    fixture.tail(9).await;
    assert_eq!(fixture.archive.requests(), (1, 2, 0));
    assert_eq!(fixture.replay(9).await, numbered(&WHOLE));
    assert_eq!(fixture.archive.requests(), (1, 3, 0));
}

#[tokio::test(start_paused = true)]
async fn reads_during_appends_and_archiving_see_an_unbroken_log() {
    let fixture = Fixture::new(false);
    fixture.write(&["line 1"]).await;
    let writer = {
        let service = fixture.service.clone();
        tokio::spawn(async move {
            for n in 2..=150 {
                service.log_info(LOG_ID, format!("line {n}")).await.unwrap();
                if n % 40 == 0 {
                    service.archive_log(LOG_ID).await.unwrap();
                }
            }
        })
    };
    // A second writer of the same log must not reuse a line number.
    let second = {
        let service = fixture.service.clone();
        tokio::spawn(async move {
            for _ in 0..50 {
                service.log_info(LOG_ID, "other").await.unwrap();
            }
        })
    };
    let mut seen = 0;
    while !(writer.is_finished() && second.is_finished()) {
        for read in [fixture.read().await, fixture.tail(10_000).await] {
            let numbers: Vec<u64> = read.iter().map(|(line, _)| *line).collect();
            assert_eq!(numbers, (1..=read.len() as u64).collect::<Vec<_>>());
            assert!(read.len() >= seen, "lines disappeared from the log");
            seen = read.len();
        }
        // Lets the paused clock move on to the next archive round.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    writer.await.unwrap();
    second.await.unwrap();
    assert_eq!(fixture.read().await.len(), 200);
}

#[tokio::test]
async fn the_tail_of_a_split_log_keeps_its_bounds() {
    let fixture = Fixture::new(false);
    let big = "x".repeat(1024 * 1024);
    for _ in 0..9 {
        fixture.write(&[&big]).await;
    }
    fixture.service.archive_log(LOG_ID).await.unwrap();
    fixture.write(&["listening on 3000", "ready"]).await;

    let tail = fixture.service.get_log_tail(LOG_ID, 100_000).await.unwrap();
    assert!(tail.len() <= MAX_LOG_TAIL_BYTES);
    let numbers: Vec<u64> = entries(&tail).iter().map(|(line, _)| *line).collect();
    assert_eq!(numbers, (3..=11).collect::<Vec<_>>());
    assert_eq!(fixture.tail(1).await, [(11, "ready".to_string())]);

    // More late output than fits leaves no room for what came before it.
    for _ in 0..9 {
        fixture.write(&[&big]).await;
    }
    let tail = fixture.service.get_log_tail(LOG_ID, 100_000).await.unwrap();
    assert!(tail.len() <= MAX_LOG_TAIL_BYTES);
    let numbers: Vec<u64> = entries(&tail).iter().map(|(line, _)| *line).collect();
    assert_eq!(numbers, (14..=20).collect::<Vec<_>>());
}

#[tokio::test]
async fn an_empty_archived_log_adds_nothing() {
    let fixture = Fixture::new(false);
    let path = fixture.service.get_log_path(LOG_ID);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "").unwrap();
    fixture.service.archive_log(LOG_ID).await.unwrap();
    fixture.write(&WHOLE).await;

    assert_eq!(fixture.read().await, numbered(&WHOLE));
    fixture.service.archive_log(LOG_ID).await.unwrap();
    assert_eq!(entries(&fixture.archived().unwrap()), numbered(&WHOLE));
}

#[tokio::test]
async fn chunked_tail_includes_lines_written_after_compaction() {
    let fixture = Fixture::new(true);
    fixture.write(&WHOLE[..2]).await;
    fixture.service.archive_log(LOG_ID).await.unwrap();
    // One list request tells that nothing was written since.
    let (_, _, before) = fixture.archive.requests();
    assert_eq!(fixture.tail(9).await, numbered(&WHOLE[..2]));
    assert_eq!(fixture.archive.requests().2, before + 1);

    fixture.write(&WHOLE[2..]).await;
    assert_eq!(fixture.read().await, numbered(&WHOLE));
    for limit in 1..=4 {
        assert_eq!(fixture.tail(limit).await, numbered(&WHOLE)[4 - limit..]);
    }

    // More than one page of them.
    for n in 5..=60 {
        fixture.write(&[&format!("line {n}")]).await;
    }
    let numbers: Vec<u64> = fixture.tail(99).await.iter().map(|(n, _)| *n).collect();
    assert_eq!(numbers, (1..=60).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_second_chunked_archive_keeps_the_compacted_output() {
    let mut fixture = Fixture::new(true);
    fixture.write(&WHOLE[..2]).await;
    fixture.service.archive_log(LOG_ID).await.unwrap();
    let compacted = fixture.archived().unwrap();
    fixture.restart();
    fixture.write(&WHOLE[2..]).await;
    fixture.service.archive_log(LOG_ID).await.unwrap();

    assert_eq!(fixture.archived().unwrap(), compacted);
    assert!(!fixture.service.get_log_path(LOG_ID).exists());
    assert_eq!(fixture.read().await, numbered(&WHOLE));
    assert_eq!(fixture.tail(9).await, numbered(&WHOLE));
}

#[tokio::test]
async fn a_chunked_tail_ignores_a_compacted_copy_without_the_beginning() {
    let fixture = Fixture::new(true);
    fixture.write(&WHOLE).await;
    // What a second archive left behind in earlier releases.
    let content = fixture.service.get_log_content(LOG_ID).await.unwrap();
    let late = last_lines(&content, 2).as_bytes().to_vec();
    fixture
        .archive
        .upload_log(&fixture.service.archive_key(LOG_ID), late)
        .await
        .unwrap();
    assert_eq!(fixture.tail(9).await, numbered(&WHOLE));
}
