// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of the compactor: merging, the swap of a merged chunk for its
//! sources, withdrawal, and GC.

use super::*;
use crate::chunk::cache::ChunkCache;
use crate::chunk::ChunkLabels;
use crate::index::IndexOutcome;
use crate::types::LogLevel;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use std::collections::HashSet;
use std::sync::Mutex;
use temps_test_containers::TestContainerExt;
use testcontainers::{core::WaitFor, runners::AsyncRunner, ContainerAsync, GenericImage, ImageExt};

mod provenance;

/// Records what the compactor tells the index, in order, and can be
/// told to reject the next `index_chunk`.
#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<String>>,
    reject: Mutex<bool>,
}

#[async_trait::async_trait]
impl LineIndexSink for RecordingSink {
    async fn index_chunk(
        &self,
        seq: i64,
        _labels: &ChunkLabels,
        segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        if *self.reject.lock().unwrap() {
            return Err(LogAggregatorError::LineIndex {
                reason: "test rejection".into(),
            });
        }
        let lines: usize = segments.iter().map(|s| s.len()).sum();
        self.events
            .lock()
            .unwrap()
            .push(format!("index {seq} ({lines} lines)"));
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
        let mut sorted = seqs.to_vec();
        sorted.sort_unstable();
        self.events
            .lock()
            .unwrap()
            .push(format!("forget {sorted:?}"));
        Ok(())
    }
}

fn line(container: &str, ts: DateTime<Utc>, i: usize) -> LogLine {
    LogLine {
        ts,
        stream: LogStream::Stdout,
        level: if i.is_multiple_of(10) {
            LogLevel::Error
        } else {
            LogLevel::Info
        },
        msg: format!("line {i}"),
        fields: Some(serde_json::json!({"n": i})),
        container_id: container.to_string(),
        service: "svc".into(),
        env: "prod".into(),
        project_id: 7,
        external_service_id: None,
        deploy_id: Some(1),
        node_id: None,
        node_name: None,
    }
}

/// Compaction must hand the merged chunk to the index — and have it
/// accepted — before the sources are forgotten, so analytics never lose
/// the window; and when the index rejects the merged chunk, nothing
/// changes for the sources.
#[tokio::test]
#[serial_test::serial]
async fn compaction_indexes_replacement_before_forgetting_sources() {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(_) => {
            println!("Docker/DB not available, skipping test");
            return;
        }
    };
    let tmp = tempfile::tempdir().unwrap();
    let storage: Arc<dyn LogStorage> =
        Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
    let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
    let cache = ChunkCache::open(Some(tmp.path().join("cache")), 8 * 1024 * 1024)
        .await
        .unwrap();
    let sink = Arc::new(RecordingSink::default());
    let writer = crate::services::ChunkWriterService::open_with_index(
        storage.clone(),
        manifests.clone(),
        Some(tmp.path().join("wal")),
        Some(cache.clone()),
        sink.clone(),
    )
    .await
    .unwrap();

    // Six small sealed chunks of one container inside yesterday's window.
    let container = "compact-me-000000000001";
    let (start, end) = CompactorService::previous_day(Utc::now());
    let mut ts = start + chrono::Duration::hours(1);
    let mut n = 0usize;
    for _ in 0..6 {
        for _ in 0..50 {
            ts += chrono::Duration::milliseconds(3);
            n += 1;
            writer.write_line(line(container, ts, n)).await.unwrap();
        }
        writer.flush_all().await;
    }
    let sources = manifests
        .for_container_window(container, start, end)
        .await
        .unwrap();
    assert_eq!(sources.len(), 6);
    let source_seqs: Vec<i64> = sources.iter().map(|m| m.seq).collect();
    let (live, indexed) = manifests.index_coverage().await.unwrap();
    assert_eq!((live, indexed), (6, 6), "writer indexed every seal");
    sink.events.lock().unwrap().clear();

    let compactor = CompactorService::new(manifests.clone(), storage.clone(), Some(cache.clone()))
        .with_line_index(sink.clone());

    // 1. Rejection: atomic no-op for the sources.
    *sink.reject.lock().unwrap() = true;
    let report = compactor.compact_window(start, end).await;
    assert_eq!(report.failed, 1, "{report:?}");
    assert_eq!(report.chunks_out, 0);
    let after = manifests
        .for_container_window(container, start, end)
        .await
        .unwrap();
    assert_eq!(
        after.iter().map(|m| m.seq).collect::<Vec<_>>(),
        source_seqs,
        "sources stay live when the index rejects the merged chunk"
    );
    let events = std::mem::take(&mut *sink.events.lock().unwrap());
    assert_eq!(
        events.len(),
        1,
        "only the withdrawn replacement is forgotten on rejection: {events:?}"
    );
    let forgotten: Option<i64> = events[0]
        .strip_prefix("forget [")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|seq| seq.parse().ok());
    assert!(
        forgotten.is_some_and(|seq| !source_seqs.contains(&seq)),
        "one chunk, the withdrawn replacement and no source, is forgotten on rejection: {events:?}"
    );
    let (live, indexed) = manifests.index_coverage().await.unwrap();
    assert_eq!(
        (live, indexed),
        (6, 6),
        "the abandoned replacement is withdrawn"
    );

    // A search result's key from a source chunk, taken before compaction.
    let store = crate::store::chunk_store::ChunkStore::new(
        ManifestRepo::new(db.connection_arc()),
        storage.clone(),
        cache.clone(),
        writer.clone(),
    );
    let scope = crate::store::LogAccessScope::All;
    let mut q = crate::store::LogQuery::for_scope(scope.clone());
    q.start_time = start;
    q.end_time = end;
    q.limit = 10;
    q.text = Some("line 123".into());
    let page = crate::store::LogLineStore::search(&store, &q)
        .await
        .unwrap();
    let stale_key = page.lines[0].key();
    assert_eq!(page.lines[0].message, "line 123");
    assert!(stale_key.chunk_position().is_some());

    // 2. Success: index the replacement, then forget the sources.
    *sink.reject.lock().unwrap() = false;
    let report = compactor.compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (6, 1, 0)
    );
    let merged = manifests
        .for_container_window(container, start, end)
        .await
        .unwrap();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].line_count, 300);
    let events = sink.events.lock().unwrap().clone();
    let mut sorted_sources = source_seqs.clone();
    sorted_sources.sort_unstable();
    assert_eq!(
        events,
        vec![
            format!("index {} (300 lines)", merged[0].seq),
            format!("forget {sorted_sources:?}"),
        ],
        "replacement indexed strictly before sources are forgotten"
    );
    let (live, indexed) = manifests.index_coverage().await.unwrap();
    assert_eq!((live, indexed), (1, 1), "merged chunk is marked indexed");

    // 3. The pre-compaction key still resolves: its chunk is gone, so
    //    context relocates the line by (container, timestamp).
    let ctx = crate::store::LogLineStore::context(&store, &scope, &stale_key, 2, 2)
        .await
        .unwrap();
    let messages: Vec<&str> = ctx.iter().map(|l| l.message.as_str()).collect();
    assert_eq!(
        messages,
        ["line 121", "line 122", "line 123", "line 124", "line 125"],
        "context around a compacted-away line id"
    );
    assert_eq!(ctx[2].timestamp, stale_key.timestamp);
    assert!(
        ctx[2].key().chunk_position().map(|(s, _)| s) == Some(merged[0].seq),
        "relocated into the merged chunk"
    );
}

/// The cap also bounds the merged chunk's uncompressed size, so a line's
/// fields must count at least what the encoder writes for them. Control
/// characters serialize to six bytes each; counting their decoded length
/// let fields that expand on serialization exceed the cap.
#[test]
fn value_bytes_covers_the_serialized_length_of_fields() {
    let control = "\u{1}".repeat(256);
    let cases = [
        serde_json::json!({ "attr": control }),
        serde_json::json!({ "quote\"key": "back\\slash \"quoted\"\n\t\r" }),
        serde_json::json!({ "n": -1.797_693_134_862_315_7e308, "i": i64::MIN, "b": true }),
        serde_json::json!([null, "\u{0}\u{8}\u{c}\u{1f}", ["nested", { "k": "ü✓" }]]),
        serde_json::json!(""),
    ];
    for value in cases {
        let serialized = serde_json::to_vec(&value).unwrap().len();
        assert!(
            value_bytes(&value) >= serialized,
            "value_bytes {} < serialized {serialized} for {value}",
            value_bytes(&value)
        );
    }
    assert_eq!(json_escaped_len(&control), 256 * 6);
    assert_eq!(json_escaped_len("plain ü"), "plain ü".len());
}

/// A day of repetitive container logs compresses far better than the
/// old fixed ratio assumed, so grouping by compressed size merged far
/// more decoded lines at once than the cap allows. Groups are measured
/// on the decoded lines: no merge holds more than the cap, and every
/// line survives the split.
#[tokio::test]
#[serial_test::serial]
async fn compaction_caps_each_merge_by_decoded_size_not_compressed_size() {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping compaction cap test: Docker unavailable: {error}");
            return;
        }
        Err(error) => panic!("compaction cap test database setup failed: {error}"),
    };
    let tmp = tempfile::tempdir().unwrap();
    let storage: Arc<dyn LogStorage> =
        Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
    let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
    let writer = crate::services::ChunkWriterService::open_with_index(
        storage.clone(),
        manifests.clone(),
        Some(tmp.path().join("wal")),
        None,
        Arc::new(NoLineIndex::default()),
    )
    .await
    .unwrap();

    // Six sealed chunks of one container, 50 long and nearly identical
    // lines each: tiny once compressed, large once decoded.
    let container = "compact-big-000000000002";
    let (start, end) = CompactorService::previous_day(Utc::now());
    let mut ts = start + chrono::Duration::hours(2);
    let mut n = 0usize;
    for _ in 0..6 {
        for _ in 0..50 {
            ts += chrono::Duration::milliseconds(3);
            n += 1;
            let mut l = line(container, ts, n);
            l.msg = format!("{} request {n} done", "GET /api/items ".repeat(120));
            writer.write_line(l).await.unwrap();
        }
        writer.flush_all().await;
    }
    let sources = manifests
        .for_container_window(container, start, end)
        .await
        .unwrap();
    assert_eq!(sources.len(), 6);

    // The cap fits two chunks' decoded lines but not three.
    let compactor = CompactorService::new(manifests.clone(), storage.clone(), None);
    let mut per_chunk = Vec::new();
    for m in &sources {
        let identity = identity_of(m);
        let lines = compactor.read_all(m).await.unwrap();
        per_chunk.push(
            lines
                .iter()
                .map(|l| resident_bytes(l, &identity))
                .sum::<usize>(),
        );
    }
    let largest = *per_chunk.iter().max().unwrap();
    let cap = 2 * largest + largest / 2;
    let compressed: usize = sources
        .iter()
        .map(|m| m.compressed_size_bytes as usize)
        .sum();
    assert!(
        compressed * 10 < cap,
        "the old estimate ({} bytes) would have merged all six chunks under a cap of {cap}",
        compressed * 10
    );

    let report = compactor
        .with_max_merge_bytes(cap)
        .compact_window(start, end)
        .await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (6, 3, 0),
        "{report:?}"
    );
    let merged = manifests
        .for_container_window(container, start, end)
        .await
        .unwrap();
    assert_eq!(
        merged.iter().map(|m| m.line_count).collect::<Vec<_>>(),
        [100, 100, 100],
        "three merges of two chunks each, no line lost"
    );
}

/// A second pass over a day already compacted (a restart the same UTC
/// day runs the daily pass again) can merge the first pass's chunks. The
/// new merge starts where the first of them starts, so a key built from
/// the first timestamp alone overwrote that chunk's object, the insert
/// returned its existing row, and retiring the sources retired the only
/// manifest left: every line of the day disappeared.
#[tokio::test]
#[serial_test::serial]
async fn compacting_an_already_compacted_day_again_keeps_every_line() {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping second compaction pass test: Docker unavailable: {error}");
            return;
        }
        Err(error) => panic!("second compaction pass test database setup failed: {error}"),
    };
    let tmp = tempfile::tempdir().unwrap();
    let storage: Arc<dyn LogStorage> =
        Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
    let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
    let writer = crate::services::ChunkWriterService::open_with_index(
        storage.clone(),
        manifests.clone(),
        Some(tmp.path().join("wal")),
        None,
        Arc::new(NoLineIndex::default()),
    )
    .await
    .unwrap();

    let container = "compact-twice-0000000003";
    let (start, end) = CompactorService::previous_day(Utc::now());
    let mut ts = start + chrono::Duration::hours(3);
    let mut n = 0usize;
    for _ in 0..8 {
        for _ in 0..50 {
            ts += chrono::Duration::milliseconds(3);
            n += 1;
            writer.write_line(line(container, ts, n)).await.unwrap();
        }
        writer.flush_all().await;
    }
    let sources = manifests
        .for_container_window(container, start, end)
        .await
        .unwrap();
    assert_eq!(sources.len(), 8);

    // First pass: a cap that fits two chunks, so four merged chunks.
    let compactor = CompactorService::new(manifests.clone(), storage.clone(), None);
    let mut largest = 0;
    for m in &sources {
        let identity = identity_of(m);
        let resident: usize = compactor
            .read_all(m)
            .await
            .unwrap()
            .iter()
            .map(|l| resident_bytes(l, &identity))
            .sum();
        largest = largest.max(resident);
    }
    let first = CompactorService::new(manifests.clone(), storage.clone(), None)
        .with_max_merge_bytes(2 * largest + largest / 2)
        .compact_window(start, end)
        .await;
    assert_eq!(
        (first.chunks_in, first.chunks_out, first.failed),
        (8, 4, 0),
        "{first:?}"
    );

    // Second pass over the same day with room for all of them.
    let second = CompactorService::new(manifests.clone(), storage.clone(), None)
        .with_max_merge_bytes(usize::MAX / 2)
        .compact_window(start, end)
        .await;
    assert_eq!(
        (second.chunks_in, second.chunks_out, second.failed),
        (4, 1, 0),
        "{second:?}"
    );

    let live = manifests
        .for_container_window(container, start, end)
        .await
        .unwrap();
    assert_eq!(
        live.iter().map(|m| m.line_count).sum::<u32>(),
        400,
        "every line still has a live manifest: {live:?}"
    );
    let mut readable = 0;
    for m in &live {
        readable += compactor.read_all(m).await.unwrap().len();
    }
    assert_eq!(
        readable, 400,
        "every live manifest's object holds its lines"
    );
}

/// Four sealed chunks of 50 lines for one container in yesterday's
/// window, with what a test needs to merge them by hand.
struct SwapFixture {
    db: temps_test_utils::TestDatabase,
    _tmp: tempfile::TempDir,
    storage: Arc<dyn LogStorage>,
    manifests: Arc<ManifestRepo>,
    sources: Vec<Manifest>,
    /// The UTC day the sources were written into.
    window: (DateTime<Utc>, DateTime<Utc>),
}

impl SwapFixture {
    async fn new(container: &str) -> Option<Self> {
        Self::build(container, None, false).await
    }

    /// [`Self::new`], with event times to the nanosecond, as Docker
    /// reports them: the first line is at `.123456789`.
    async fn with_nanosecond_times(container: &str) -> Option<Self> {
        Self::build(container, None, true).await
    }

    /// [`Self::new`], with one late event in the second chunk: its time
    /// falls among the third chunk's lines, so a merge of the first two
    /// chunks overlaps a merge of the last two. 201 lines in all.
    async fn with_late_line(container: &str) -> Option<Self> {
        // The third chunk's lines run from 303 to 450 ms.
        Self::build(container, Some(400), false).await
    }

    /// `late_ms` is when, after the first line, the second chunk's late event
    /// falls, if it has one.
    async fn build(container: &str, late_ms: Option<i64>, nanos: bool) -> Option<Self> {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping compaction swap test: Docker unavailable: {error}");
                return None;
            }
            Err(error) => panic!("compaction swap test database setup failed: {error}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let storage: Arc<dyn LogStorage> =
            Arc::new(crate::storage::FilesystemStorage::new(tmp.path().join("objects")).unwrap());
        let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
        let writer = crate::services::ChunkWriterService::open_with_index(
            storage.clone(),
            manifests.clone(),
            Some(tmp.path().join("wal")),
            None,
            Arc::new(NoLineIndex::default()),
        )
        .await
        .unwrap();
        let (start, end) = CompactorService::previous_day(Utc::now());
        let mut first = start + chrono::Duration::hours(4);
        if nanos {
            first += chrono::Duration::nanoseconds(120_456_789);
        }
        let mut ts = first;
        let mut n = 0usize;
        for chunk in 0..4 {
            for _ in 0..50 {
                ts += chrono::Duration::milliseconds(3);
                n += 1;
                writer.write_line(line(container, ts, n)).await.unwrap();
            }
            if let (Some(late_ms), 1) = (late_ms, chunk) {
                n += 1;
                let late = first + chrono::Duration::milliseconds(late_ms);
                writer.write_line(line(container, late, n)).await.unwrap();
            }
            writer.flush_all().await;
        }
        let sources = manifests
            .for_container_window(container, start, end)
            .await
            .unwrap();
        assert_eq!(sources.len(), 4);
        Some(Self {
            db,
            _tmp: tmp,
            storage,
            manifests,
            sources,
            window: (start, end),
        })
    }

    fn compactor(&self) -> CompactorService {
        CompactorService::new(self.manifests.clone(), self.storage.clone(), None)
    }

    async fn group(&self) -> MergeGroup {
        self.group_of(&self.sources).await
    }

    async fn group_of(&self, sources: &[Manifest]) -> MergeGroup {
        let mut group = MergeGroup::new(identity_of(&sources[0]));
        for m in sources {
            let chunk = read_whole_chunk(self.storage.as_ref(), m).await.unwrap();
            group.push(m.clone(), chunk, 0);
        }
        group
    }

    /// Set `deleted_at` on `ids` (`live == false`) or clear it.
    async fn set_live(&self, ids: &[uuid::Uuid], live: bool) {
        let sql = if live {
            "UPDATE log_chunks SET deleted_at = NULL WHERE id = ANY($1::uuid[])"
        } else {
            "UPDATE log_chunks SET deleted_at = now() WHERE id = ANY($1::uuid[])"
        };
        self.db
            .connection_arc()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                sql,
                [sea_orm::Value::from(ids.to_vec())],
            ))
            .await
            .unwrap();
    }

    /// Live manifests in the window the sources were written to (not
    /// recomputed, so a test running across UTC midnight still looks at
    /// the same day): the rows every release reads.
    async fn live(&self) -> Vec<Manifest> {
        let (start, end) = self.window;
        let rows = self
            .db
            .connection_arc()
            .query_all(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT seq FROM log_chunks \
                 WHERE deleted_at IS NULL AND container_id = $1 \
                   AND ended_at >= $2 AND ended_at < $3 \
                 ORDER BY ended_at ASC, seq ASC",
                [
                    self.sources[0].labels.container_id.clone().into(),
                    start.into(),
                    end.into(),
                ],
            ))
            .await
            .unwrap();
        let mut live = Vec::new();
        for row in rows {
            let seq: i64 = row.try_get("", "seq").unwrap();
            live.extend(
                self.manifests
                    .by_seq(&crate::store::LogAccessScope::All, seq)
                    .await
                    .unwrap(),
            );
        }
        live
    }

    /// [`Self::live`], then the merges whose swap is not finished.
    async fn kept(&self) -> Vec<Manifest> {
        let mut kept = self.live().await;
        for merge in self
            .manifests
            .unfinished_merges(&self.sources[0].labels.container_id)
            .await
            .unwrap()
        {
            if kept.iter().all(|m| m.id != merge.manifest.id) {
                kept.push(merge.manifest);
            }
        }
        kept
    }

    /// Overwrite `m`'s object with as many zero bytes: it is still there,
    /// but its footer no longer decodes.
    async fn corrupt(&self, m: &Manifest) {
        let len = self.storage.read_chunk(&m.storage_key).await.unwrap().len();
        self.storage
            .write_chunk(&m.storage_key, &vec![0u8; len])
            .await
            .unwrap();
    }

    /// Every line the live chunks of the window hold, read from storage.
    async fn live_lines(&self) -> usize {
        let compactor = self.compactor();
        let mut lines = 0;
        for m in self.live().await {
            lines += compactor.read_all(&m).await.unwrap().len();
        }
        lines
    }

    fn source_ids(&self) -> Vec<uuid::Uuid> {
        self.sources.iter().map(|m| m.id).collect()
    }

    /// Merge the sources and stop the pass while it indexes the merged
    /// chunk, as a restart would: the merge is unfinished, and its sources
    /// are live. Returns the merged chunk.
    async fn interrupted_swap(&self) -> Manifest {
        let merged = self.stopped_merge(self.group().await).await;
        assert_eq!(self.live().await, self.sources, "readers see the sources");
        merged
    }

    /// [`Self::interrupted_swap`], as the release before pending merges left
    /// it: the merged chunk is live next to its sources.
    async fn interrupted_swap_of_an_older_release(&self) -> Manifest {
        let merged = self.interrupted_swap().await;
        self.set_live(&[merged.id], true).await;
        assert_eq!(self.live().await.len(), 5, "the sources and the merge");
        merged
    }

    /// Merge `group` and stop the pass before it retires the sources.
    async fn stopped_merge(&self, group: MergeGroup) -> Manifest {
        let before = self.kept().await;
        let sink = Arc::new(StopSink::default());
        let compactor = self.compactor().with_line_index(sink.clone());
        tokio::select! {
            result = compactor.merge_group(group) => {
                panic!("the merge was to stop at the index: {result:?}")
            }
            _ = sink.reached.notified() => {}
        }
        let mut new = self.kept().await;
        new.retain(|m| before.iter().all(|b| b.id != m.id));
        assert_eq!(new.len(), 1, "one merged chunk: {new:?}");
        new.remove(0)
    }

    /// The object of a merge of `sources` that no row names, in a database
    /// restored from before the merge: the sources are live. With `records`
    /// the object says what it was merged from, as this release writes it;
    /// without, it is one of a release that did not.
    async fn merge_without_row(&self, sources: &[Manifest], records: bool) -> Manifest {
        let mut group = self.group_of(sources).await;
        if !records {
            group.holds = None;
        }
        let merged = self.stopped_merge(group).await;
        self.forget_rows(&[merged.id]).await;
        merged
    }

    /// Delete the rows `ids`, as restoring a database from before them does.
    async fn forget_rows(&self, ids: &[uuid::Uuid]) {
        self.db
            .connection_arc()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "DELETE FROM log_chunks WHERE id = ANY($1::uuid[])",
                [sea_orm::Value::from(ids.to_vec())],
            ))
            .await
            .unwrap();
    }
}

/// A process that stops while it indexes a merged chunk: the call never
/// returns, and `reached` says it was made.
#[derive(Default)]
struct StopSink {
    reached: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl LineIndexSink for StopSink {
    async fn index_chunk(
        &self,
        _seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        self.reached.notify_one();
        std::future::pending().await
    }

    async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Ok(())
    }
}

/// A pass that restarts after another stopped between inserting its merged
/// chunk and retiring the sources finishes that swap: it indexes the merged
/// chunk and retires the sources in its favour, instead of merging the
/// merged chunk with its own sources and writing every line twice.
#[tokio::test]
#[serial_test::serial]
async fn a_pass_after_a_restart_finishes_the_interrupted_swap() {
    let Some(fx) = SwapFixture::new("swap-restart-finish-0025").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    let sink = Arc::new(RecordingSink::default());
    let compactor = fx.compactor().with_line_index(sink.clone());
    let (start, end) = fx.window;
    let report = compactor.compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    let live = fx.live().await;
    assert_eq!(
        live.iter().map(|m| m.id).collect::<Vec<_>>(),
        [merged.id],
        "the interrupted merge is swapped in: {live:?}"
    );
    let lines = compactor.read_all(&live[0]).await.unwrap();
    assert_eq!(lines.len(), 200, "every line once");
    let mut source_seqs: Vec<i64> = fx.sources.iter().map(|m| m.seq).collect();
    source_seqs.sort_unstable();
    assert_eq!(
        *sink.events.lock().unwrap(),
        [
            format!("index {} (200 lines)", merged.seq),
            format!("forget {source_seqs:?}"),
        ],
        "indexed before its sources are forgotten"
    );
}

/// An interrupted merge whose source a purge took since holds the purged
/// lines: the next pass withdraws it rather than finishing the swap or
/// merging it with the sources left.
#[tokio::test]
#[serial_test::serial]
async fn an_interrupted_merge_that_lost_a_source_is_withdrawn() {
    let Some(fx) = SwapFixture::new("swap-restart-purged-0026").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.set_live(&[fx.sources[0].id], false).await;
    let sink = Arc::new(RecordingSink::default());
    let (start, end) = fx.window;
    let report = fx
        .compactor()
        .with_line_index(sink.clone())
        .compact_window(start, end)
        .await;
    assert_eq!(report.failed, 0, "{report:?}");
    let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
    assert_eq!(
        live_ids,
        fx.sources[1..].iter().map(|m| m.id).collect::<HashSet<_>>(),
        "only the sources the purge left are live"
    );
    assert_eq!(
        *sink.events.lock().unwrap(),
        [format!("forget [{}]", merged.seq)],
        "the withdrawn merged chunk's index rows are forgotten"
    );
}

/// A merged chunk whose sources were retired in its favour is the only
/// live copy of their lines: withdrawing it as an unfinished merge (a pass
/// that lost its lock while another finished its swap) leaves it alone.
#[tokio::test]
#[serial_test::serial]
async fn withdrawing_a_finished_merge_keeps_it() {
    let Some(fx) = SwapFixture::new("swap-finished-keep-00027").await else {
        return;
    };
    let report = fx.compactor().merge_group(fx.group().await).await.unwrap();
    assert_eq!(report.chunks_out, 1, "{report:?}");
    let merged = fx.live().await;
    assert_eq!(merged.len(), 1, "{merged:?}");
    let before = fx.manifests.pending_forgets(100).await.unwrap();
    assert_eq!(
        fx.manifests.withdraw_merge(merged[0].id).await.unwrap(),
        crate::store::manifest::MergeWithdrawal::Finished
    );
    assert_eq!(fx.live().await, merged, "the merged chunk stays live");
    assert_eq!(
        fx.manifests.pending_forgets(100).await.unwrap(),
        before,
        "nothing more is queued for forgetting"
    );
}

/// The sources of an unfinished merge are retired in its favour only while
/// it is live and unfinished: never for a merged chunk another pass
/// withdrew, which would leave no live copy of their lines, and never twice.
#[tokio::test]
#[serial_test::serial]
async fn sources_are_retired_only_for_a_live_unfinished_merge() {
    let Some(fx) = SwapFixture::new("swap-retire-for-merge-29").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    assert!(matches!(
        fx.manifests.withdraw_merge(merged.id).await.unwrap(),
        crate::store::manifest::MergeWithdrawal::Withdrawn(seq) if seq == merged.seq
    ));
    assert!(matches!(
        fx.manifests
            .retire_if_all_live(Some(merged.id), &fx.source_ids())
            .await,
        Retirement::Refused
    ));
    assert_eq!(fx.live().await, fx.sources, "the sources stay live");

    let merged = fx.interrupted_swap().await;
    assert!(matches!(
        fx.manifests
            .retire_if_all_live(Some(merged.id), &fx.source_ids())
            .await,
        Retirement::Retired
    ));
    assert_eq!(fx.live().await, std::slice::from_ref(&merged));
    fx.set_live(&fx.source_ids(), true).await;
    assert!(
        matches!(
            fx.manifests
                .retire_if_all_live(Some(merged.id), &fx.source_ids())
                .await,
            Retirement::Refused
        ),
        "a finished swap is not finished again"
    );
}

/// A pass that takes the lock from one that lost it may find that pass's
/// merged chunk inserted after it looked for unfinished merges. It never
/// merges that chunk with its sources: the input leaves it out, and a
/// merge that included it anyway is refused its retirement and withdrawn.
#[tokio::test]
#[serial_test::serial]
async fn an_unfinished_merge_is_never_merged_with_its_own_sources() {
    let Some(fx) = SwapFixture::new("swap-unfinished-input-30").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    let (start, end) = fx.window;
    let input = fx
        .manifests
        .for_container_window(&fx.sources[0].labels.container_id, start, end)
        .await
        .unwrap();
    assert_eq!(input, fx.sources, "the unfinished merge is no input");

    let compactor = fx.compactor();
    let mut group = fx.group().await;
    group
        .lines
        .extend(compactor.read_all(&merged).await.unwrap());
    group.sources.push(merged.clone());
    let report = compactor.merge_group(group).await.unwrap();
    assert_eq!(report.chunks_out, 0, "{report:?}");
    let mut expected = fx.sources.clone();
    expected.push(merged);
    assert_eq!(
        fx.kept().await,
        expected,
        "the merge holding every line twice is withdrawn and retires nothing"
    );
}

/// A merge left unfinished on an earlier day is settled by the next run,
/// although compaction runs over the previous day only.
#[tokio::test]
#[serial_test::serial]
async fn an_unfinished_merge_of_an_earlier_day_is_settled() {
    let Some(fx) = SwapFixture::new("swap-unfinished-day-00031").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    let (start, end) = fx.window;
    let day = chrono::Duration::days(1);
    let report = fx.compactor().compact_window(start + day, end + day).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await, [merged], "the swap is finished");
}

/// An index mark says nothing about the object: a merge whose stopped pass
/// indexed its chunk, and whose chunk can no longer be decoded, is withdrawn
/// rather than swapped in, so its healthy sources are not retired in favour
/// of a copy that cannot serve their lines.
#[tokio::test]
#[serial_test::serial]
async fn an_indexed_unfinished_merge_that_cannot_be_decoded_keeps_its_sources() {
    let Some(fx) = SwapFixture::new("swap-undecodable-indexed-33").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.manifests.mark_indexed(merged.seq).await.unwrap();
    fx.corrupt(&merged).await;
    let sink = Arc::new(RecordingSink::default());
    let (start, end) = fx.window;
    let report = fx
        .compactor()
        .with_line_index(sink.clone())
        .compact_window(start, end)
        .await;
    assert_eq!(report.failed, 0, "{report:?}");
    let live = fx.live().await;
    assert!(
        live.iter().all(|m| m.id != merged.id),
        "the undecodable merged chunk is withdrawn: {live:?}"
    );
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
    assert_eq!(
        sink.events.lock().unwrap().first(),
        Some(&format!("forget [{}]", merged.seq)),
        "the withdrawn merged chunk's index rows are forgotten"
    );
}

/// An unfinished merge whose object is gone is withdrawn too, even when
/// the index holds its rows and the store reports the missing object as an
/// I/O error rather than as a missing chunk.
#[tokio::test]
#[serial_test::serial]
async fn an_indexed_unfinished_merge_whose_object_is_gone_keeps_its_sources() {
    let Some(fx) = SwapFixture::new("swap-gone-indexed-000034").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.manifests.mark_indexed(merged.seq).await.unwrap();
    fx.storage.delete_chunk(&merged.storage_key).await.unwrap();
    let (start, end) = fx.window;
    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!(report.failed, 0, "{report:?}");
    let live = fx.live().await;
    assert!(
        live.iter().all(|m| m.id != merged.id),
        "the merged chunk with no object is withdrawn: {live:?}"
    );
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
}

/// An unindexed unfinished merge that cannot be decoded does not hold the
/// container's compaction up forever: it is withdrawn, and the same pass
/// merges its healthy sources again.
#[tokio::test]
#[serial_test::serial]
async fn an_undecodable_unfinished_merge_does_not_block_the_container() {
    let Some(fx) = SwapFixture::new("swap-undecodable-block-35").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.corrupt(&merged).await;
    let (start, end) = fx.window;
    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "the sources are merged again: {report:?}"
    );
    let live = fx.live().await;
    assert_eq!(live.len(), 1, "{live:?}");
    assert_ne!(live[0].id, merged.id, "{live:?}");
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
}

/// A chunk whose bytes do not decode, whether its frame or a JSON part of
/// it (its footer's labels, a line's fields), can never be read back; a
/// storage failure may pass.
#[test]
fn only_errors_a_retry_cannot_fix_make_a_chunk_unservable() {
    let json = serde_json::from_slice::<serde_json::Value>(b"{\"n\":").unwrap_err();
    assert!(is_unservable(&LogAggregatorError::Serialization(json)));
    assert!(is_unservable(&LogAggregatorError::ChunkFormat {
        reason: "footer crc32 mismatch".into()
    }));
    assert!(is_unservable(&LogAggregatorError::DecompressionFailed {
        chunk_id: uuid::Uuid::nil(),
        reason: "bad frame".into()
    }));
    assert!(!is_unservable(&LogAggregatorError::ChunkReadFailed {
        chunk_id: uuid::Uuid::nil(),
        storage_key: "k".into(),
        reason: "timeout".into()
    }));
    assert!(!is_unservable(&LogAggregatorError::S3 {
        bucket: "b".into(),
        key: "k".into(),
        reason: "AccessDenied".into()
    }));
    assert!(!is_unservable(&LogAggregatorError::Io(
        std::io::Error::from(std::io::ErrorKind::PermissionDenied)
    )));
}

/// A source of an unfinished merge whose object is lost still has its lines
/// in the merged chunk: reconciliation leaves it live instead of tombstoning
/// it as missing, and the next pass finishes the swap rather than
/// withdrawing the only copy of those lines as a merge that lost a source.
#[tokio::test]
#[serial_test::serial]
async fn a_lost_source_object_of_an_unfinished_merge_keeps_its_lines() {
    let Some(fx) = SwapFixture::new("swap-lost-source-object-37").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    // Not the oldest: reconciliation then knows the store is the one that
    // held these chunks, so the object counts as lost.
    fx.storage
        .delete_chunk(&fx.sources[1].storage_key)
        .await
        .unwrap();
    let compactor = fx.compactor();
    let reconciled = compactor.reconcile_once().await;
    assert_eq!(
        (reconciled.tombstoned, reconciled.failed),
        (0, 0),
        "{reconciled:?}"
    );

    let (start, end) = fx.window;
    let report = compactor.compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await, [merged], "the swap is finished");
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
}

/// An unfinished merge holding the only copy of a lost source's lines is
/// not withdrawn when finishing it fails for a reason a retry may fix (the
/// index rejects its rows): withdrawn, its lines would be in no live chunk,
/// and GC would delete its object. It stays live and unfinished, the
/// container is reported as failed, and the next pass finishes the swap.
#[tokio::test]
#[serial_test::serial]
async fn a_failed_recovery_keeps_the_only_copy_of_a_lost_sources_lines() {
    let Some(fx) = SwapFixture::new("swap-lost-source-retry-041").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.storage
        .delete_chunk(&fx.sources[1].storage_key)
        .await
        .unwrap();
    let reconciled = fx.compactor().reconcile_once().await;
    assert_eq!(
        (reconciled.tombstoned, reconciled.failed),
        (0, 0),
        "{reconciled:?}"
    );

    let sink = Arc::new(RecordingSink::default());
    *sink.reject.lock().unwrap() = true;
    let compactor = fx.compactor().with_line_index(sink.clone());
    let (start, end) = fx.window;
    let report = compactor.compact_window(start, end).await;
    assert_eq!((report.chunks_in, report.failed), (0, 1), "{report:?}");
    assert_eq!(
        fx.manifests.merge_state(merged.id).await.unwrap(),
        Some(crate::store::manifest::MergeState {
            withdrawn: false,
            unfinished: true,
        }),
        "the merged chunk stays live and unfinished"
    );
    let mut expected = fx.sources.clone();
    expected.push(merged.clone());
    assert_eq!(fx.kept().await, expected, "nothing is retired or withdrawn");

    *sink.reject.lock().unwrap() = false;
    let report = compactor.compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await, [merged], "the swap is finished");
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
}

/// Reconciliation does not tombstone a chunk whose object is missing while
/// a compaction pass holds its container: that pass may have read the
/// chunk just before its object went, and be about to record a merge that
/// holds the only copy of its lines. Once the pass is over, the next run
/// tombstones it.
#[tokio::test]
#[serial_test::serial]
async fn reconcile_leaves_a_container_being_compacted_alone() {
    let Some(fx) = SwapFixture::new("reconcile-compacting-00042").await else {
        return;
    };
    fx.storage
        .delete_chunk(&fx.sources[2].storage_key)
        .await
        .unwrap();
    let lease = fx
        .manifests
        .try_lock_compaction(&fx.sources[0].labels.container_id)
        .await
        .unwrap()
        .expect("the container is free");
    let report = fx.compactor().reconcile_once().await;
    assert_eq!((report.tombstoned, report.failed), (0, 0), "{report:?}");
    assert_eq!(fx.live().await, fx.sources, "nothing is tombstoned");

    lease.release().await;
    let report = fx.compactor().reconcile_once().await;
    assert_eq!((report.tombstoned, report.failed), (1, 0), "{report:?}");
    let mut expected = fx.sources.clone();
    expected.remove(2);
    assert_eq!(fx.live().await, expected);
}

/// A store that answers "not found" for every object, as a missing or
/// misnamed bucket does, and whose listing fails (`None`) or comes back
/// with `listing`.
struct NothingThere {
    inner: Arc<dyn LogStorage>,
    listing: Option<Vec<String>>,
}

fn not_found(key: &str) -> LogAggregatorError {
    LogAggregatorError::ChunkNotFound {
        chunk_id: uuid::Uuid::nil(),
        storage_key: key.to_string(),
    }
}

#[async_trait::async_trait]
impl LogStorage for NothingThere {
    async fn write_chunk(&self, key: &str, data: &[u8]) -> Result<u64, LogAggregatorError> {
        self.inner.write_chunk(key, data).await
    }

    async fn read_chunk(&self, key: &str) -> Result<Vec<u8>, LogAggregatorError> {
        Err(not_found(key))
    }

    async fn read_chunk_range(
        &self,
        key: &str,
        _start: u64,
        _end: Option<u64>,
    ) -> Result<Vec<u8>, LogAggregatorError> {
        Err(not_found(key))
    }

    async fn list_chunks(&self, _prefix: &str) -> Result<Vec<String>, LogAggregatorError> {
        self.listing
            .clone()
            .ok_or_else(|| LogAggregatorError::ChunkListFailed {
                project_id: 0,
                service: String::new(),
                reason: "test: NoSuchBucket".into(),
            })
    }

    async fn delete_chunk(&self, key: &str) -> Result<(), LogAggregatorError> {
        self.inner.delete_chunk(key).await
    }

    async fn chunk_exists(&self, _key: &str) -> Result<bool, LogAggregatorError> {
        Ok(false)
    }
}

/// Reconciliation never reads "not found" from a store that may not be
/// the one holding the chunks as every object being gone: one it could not
/// list (a missing bucket), one that lists nothing, or one that holds only
/// a chunk written since a storage setting pointed it elsewhere. Otherwise
/// every older chunk would be tombstoned, and GC would delete the real
/// objects once the setting is fixed. A chunk that is gone from the store
/// that holds the older ones is still tombstoned.
#[tokio::test]
#[serial_test::serial]
async fn reconcile_tombstones_nothing_when_the_store_cannot_be_listed() {
    let Some(fx) = SwapFixture::new("reconcile-no-bucket-00038").await else {
        return;
    };
    let newest_only = vec![fx.sources[3].storage_key.clone()];
    for listing in [None, Some(Vec::new()), Some(newest_only)] {
        let storage: Arc<dyn LogStorage> = Arc::new(NothingThere {
            inner: fx.storage.clone(),
            listing: listing.clone(),
        });
        let report = CompactorService::new(fx.manifests.clone(), storage, None)
            .reconcile_once()
            .await;
        assert_eq!(report.tombstoned, 0, "listing {listing:?}: {report:?}");
        assert!(report.failed > 0, "listing {listing:?}: {report:?}");
        assert_eq!(fx.live().await, fx.sources, "listing {listing:?}");
    }

    fx.storage
        .delete_chunk(&fx.sources[2].storage_key)
        .await
        .unwrap();
    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.tombstoned, report.failed),
        (1, 0),
        "a chunk gone from the right store: {report:?}"
    );
    let mut expected = fx.sources.clone();
    expected.remove(2);
    assert_eq!(fx.live().await, expected);
}

/// An unfinished merge is not withdrawn by a store that holds none of its
/// objects, the merged chunk's or its sources', as a missing bucket or a
/// storage setting pointing elsewhere does not: a source whose object is
/// really lost may have its only copy in the merged chunk, which GC would
/// delete. Nothing is retired or withdrawn, and once the store is the right
/// one the swap is finished.
#[tokio::test]
#[serial_test::serial]
async fn an_unfinished_merge_is_kept_by_a_store_that_holds_none_of_it() {
    let Some(fx) = SwapFixture::new("swap-wrong-store-0000039").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.manifests.mark_indexed(merged.seq).await.unwrap();
    let storage: Arc<dyn LogStorage> = Arc::new(NothingThere {
        inner: fx.storage.clone(),
        listing: Some(Vec::new()),
    });
    let (start, end) = fx.window;
    let report = CompactorService::new(fx.manifests.clone(), storage, None)
        .compact_window(start, end)
        .await;
    assert_eq!(
        (report.chunks_in, report.failed),
        (0, 1),
        "the container is skipped: {report:?}"
    );
    let mut expected = fx.sources.clone();
    expected.push(merged.clone());
    assert_eq!(fx.kept().await, expected, "nothing is retired or withdrawn");

    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await, [merged], "the swap is finished");
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
}

/// A merge of an earlier release that stopped after writing its merged
/// chunk's object but before its row left an object that no manifest names
/// and that does not record what it was merged from, while its sources
/// stay live with every one of its lines. Reconciliation leaves that object
/// unadopted while live chunks cover its span: adopted, it would serve each
/// line twice, and the next compaction would merge the duplicates into one
/// chunk for good. Once none do (a Postgres restored from before a merge
/// whose sources' objects are gone), it is the only copy and is adopted.
#[tokio::test]
#[serial_test::serial]
async fn reconcile_does_not_adopt_a_merged_chunk_whose_row_never_committed() {
    let Some(fx) = SwapFixture::new("swap-orphan-merged-000040").await else {
        return;
    };
    fx.merge_without_row(&fx.sources, false).await;

    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.adopted, report.unadopted_merges, report.failed),
        (0, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await, fx.sources, "only the sources are live");
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");

    let (start, end) = fx.window;
    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live_lines().await, 200, "merged once, every line once");
    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.adopted, report.unadopted_merges, report.failed),
        (0, 1, 0),
        "the new merged chunk covers the span: {report:?}"
    );

    let live: Vec<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
    fx.set_live(&live, false).await;
    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.adopted, report.unadopted_merges, report.failed),
        (1, 0, 0),
        "nothing else holds its lines: {report:?}"
    );
    assert_eq!(fx.live().await.len(), 1);
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
}

/// A Postgres restored from before a merge whose sources' objects GC has
/// deleted since: the store holds the merged chunk's object, with no row,
/// and no older live chunk. The merged object vouches for the store, so the
/// sources it covers are tombstoned as missing, and the next run adopts it,
/// rather than both staying as they are on every run, the sources live and
/// unreadable and the only copy of their lines unadopted.
#[tokio::test]
#[serial_test::serial]
async fn reconcile_recovers_a_merged_chunk_whose_sources_a_restore_brought_back() {
    for (container, records) in [
        ("swap-restore-orphan-000043", true),
        ("swap-restore-orphan-000043-old", false),
    ] {
        let Some(fx) = SwapFixture::new(container).await else {
            return;
        };
        restore_recovers_the_merged_chunk(&fx, records).await;
    }
}

/// [`reconcile_recovers_a_merged_chunk_whose_sources_a_restore_brought_back`]
/// with event times to the nanosecond. The merged chunk's footer keeps its
/// first line's nanosecond, its oldest source's row only the microsecond:
/// compared as they are, that source would never count as covered, stay
/// live, and keep the merged chunk unadopted for good.
#[tokio::test]
#[serial_test::serial]
async fn a_restore_with_nanosecond_event_times_recovers_the_merged_chunk() {
    for (container, records) in [
        ("swap-restore-nanos-000045", true),
        ("swap-restore-nanos-000045-old", false),
    ] {
        let Some(fx) = SwapFixture::with_nanosecond_times(container).await else {
            return;
        };
        let first = fx.compactor().read_all(&fx.sources[0]).await.unwrap()[0].ts;
        assert_eq!(first.timestamp_subsec_nanos(), 123_456_789);
        restore_recovers_the_merged_chunk(&fx, records).await;
    }
}

/// Merge `fx`'s sources with no row recorded for the merge, delete the
/// sources' objects, and check that reconciliation puts the merged chunk in
/// their place: in one run if it `records` what it was merged from, and in
/// two, the first tombstoning the sources, if it does not.
async fn restore_recovers_the_merged_chunk(fx: &SwapFixture, records: bool) {
    fx.merge_without_row(&fx.sources, records).await;
    for m in &fx.sources {
        fx.storage.delete_chunk(&m.storage_key).await.unwrap();
    }
    assert_eq!(
        fx.storage.list_chunks("logs/").await.unwrap().len(),
        1,
        "only the merged object is left"
    );

    if !records {
        let report = fx.compactor().reconcile_once().await;
        assert_eq!(
            (report.tombstoned, report.unadopted_merges, report.failed),
            (4, 1, 0),
            "{report:?}"
        );
    }
    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.adopted, report.unadopted_merges, report.failed),
        (1, 0, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await.len(), 1);
    assert_eq!(fx.live_lines().await, 200, "every line readable, once");
}

/// A store that lists `inner`'s objects in another order.
struct Relisted {
    inner: Arc<dyn LogStorage>,
    reorder: fn(&mut Vec<String>),
}

#[async_trait::async_trait]
impl LogStorage for Relisted {
    async fn write_chunk(&self, key: &str, data: &[u8]) -> Result<u64, LogAggregatorError> {
        self.inner.write_chunk(key, data).await
    }

    async fn read_chunk(&self, key: &str) -> Result<Vec<u8>, LogAggregatorError> {
        self.inner.read_chunk(key).await
    }

    async fn read_chunk_range(
        &self,
        key: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<Vec<u8>, LogAggregatorError> {
        self.inner.read_chunk_range(key, start, end).await
    }

    async fn list_chunks(&self, prefix: &str) -> Result<Vec<String>, LogAggregatorError> {
        let mut keys = self.inner.list_chunks(prefix).await?;
        (self.reorder)(&mut keys);
        Ok(keys)
    }

    async fn delete_chunk(&self, key: &str) -> Result<(), LogAggregatorError> {
        self.inner.delete_chunk(key).await
    }

    async fn chunk_exists(&self, key: &str) -> Result<bool, LogAggregatorError> {
        self.inner.chunk_exists(key).await
    }
}

/// With late events, two merges over different sources overlap in time. A
/// Postgres restored from before both, whose sources' objects GC has
/// deleted since, leaves only the two merged objects. Both are adopted,
/// whichever the store lists first: the one adopted first overlaps the
/// other, but is none of its sources, which all lie within a merged
/// chunk's span.
#[tokio::test]
#[serial_test::serial]
async fn a_restore_adopts_both_of_two_overlapping_merged_chunks() {
    for (container, reversed, records) in [
        ("swap-restore-overlap-ab-44", false, true),
        ("swap-restore-overlap-ba-44", true, true),
        ("swap-restore-overlap-ab-44-old", false, false),
        ("swap-restore-overlap-ba-44-old", true, false),
    ] {
        let Some(fx) = SwapFixture::with_late_line(container).await else {
            return;
        };
        fx.merge_without_row(&fx.sources[..2], records).await;
        fx.merge_without_row(&fx.sources[2..], records).await;
        for m in &fx.sources {
            fx.storage.delete_chunk(&m.storage_key).await.unwrap();
        }
        assert_eq!(fx.storage.list_chunks("logs/").await.unwrap().len(), 2);

        let storage: Arc<dyn LogStorage> = if reversed {
            Arc::new(Relisted {
                inner: fx.storage.clone(),
                reorder: |keys| keys.reverse(),
            })
        } else {
            fx.storage.clone()
        };
        let compactor = CompactorService::new(fx.manifests.clone(), storage, None);
        if !records {
            let report = compactor.reconcile_once().await;
            assert_eq!(
                (report.tombstoned, report.unadopted_merges, report.failed),
                (4, 2, 0),
                "{container}: {report:?}"
            );
        }
        let report = compactor.reconcile_once().await;
        assert_eq!(
            (report.adopted, report.unadopted_merges, report.failed),
            (2, 0, 0),
            "{container}: {report:?}"
        );
        assert_eq!(fx.live().await.len(), 2, "{container}");
        assert_eq!(
            fx.live_lines().await,
            201,
            "{container}: every line readable, once"
        );
    }
}

/// A Postgres restored from before the chunks a merge read were sealed,
/// within GC's grace period after the merge: the store holds those chunks'
/// objects and the merged chunk's, and no row names any of them. Every
/// chunk is adopted before the merged one, whatever order the store lists
/// them in, so the merged chunk finds them live. It takes their place if it
/// records what it was merged from, and is left unadopted if it does not,
/// rather than adopted next to them with every line served twice.
#[tokio::test]
#[serial_test::serial]
async fn reconcile_adopts_a_merges_sources_before_the_merge() {
    for (container, records) in [
        ("swap-restore-writers-00046", true),
        ("swap-restore-writers-00046-old", false),
    ] {
        let Some(fx) = SwapFixture::new(container).await else {
            return;
        };
        fx.merge_without_row(&fx.sources, records).await;
        fx.forget_rows(&fx.source_ids()).await;
        let storage: Arc<dyn LogStorage> = Arc::new(Relisted {
            inner: fx.storage.clone(),
            reorder: |keys| keys.sort_by_key(|key| !is_merged_chunk_key(key)),
        });
        assert!(is_merged_chunk_key(
            &storage.list_chunks("logs/").await.unwrap()[0]
        ));
        let report = CompactorService::new(fx.manifests.clone(), storage, None)
            .reconcile_once()
            .await;
        let (adopted, unadopted, live) = if records { (5, 0, 1) } else { (4, 1, 4) };
        assert_eq!(
            (report.adopted, report.unadopted_merges, report.failed),
            (adopted, unadopted, 0),
            "{container}: {report:?}"
        );
        assert_eq!(fx.live().await.len(), live, "{container}");
        assert_eq!(
            fx.live_lines().await,
            200,
            "{container}: every line readable, once"
        );
    }
}

/// Storage whose reads of one key fail as an outage would, while the object
/// is still there.
struct FailingReads {
    inner: Arc<dyn LogStorage>,
    key: String,
}

impl FailingReads {
    fn check(&self, key: &str) -> Result<(), LogAggregatorError> {
        if key == self.key {
            return Err(LogAggregatorError::ChunkReadFailed {
                chunk_id: uuid::Uuid::nil(),
                storage_key: key.to_string(),
                reason: "test outage".into(),
            });
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl LogStorage for FailingReads {
    async fn write_chunk(&self, key: &str, data: &[u8]) -> Result<u64, LogAggregatorError> {
        self.inner.write_chunk(key, data).await
    }

    async fn read_chunk(&self, key: &str) -> Result<Vec<u8>, LogAggregatorError> {
        self.check(key)?;
        self.inner.read_chunk(key).await
    }

    async fn read_chunk_range(
        &self,
        key: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<Vec<u8>, LogAggregatorError> {
        self.check(key)?;
        self.inner.read_chunk_range(key, start, end).await
    }

    async fn list_chunks(&self, prefix: &str) -> Result<Vec<String>, LogAggregatorError> {
        self.inner.list_chunks(prefix).await
    }

    async fn delete_chunk(&self, key: &str) -> Result<(), LogAggregatorError> {
        self.inner.delete_chunk(key).await
    }

    async fn chunk_exists(&self, key: &str) -> Result<bool, LogAggregatorError> {
        self.inner.chunk_exists(key).await
    }
}

/// A merged chunk that cannot be read back for now is neither swapped in
/// nor withdrawn: the pass stops with both it and its sources live, and a
/// later pass that can read it finishes the swap.
#[tokio::test]
#[serial_test::serial]
async fn an_unfinished_merge_that_cannot_be_read_for_now_retires_nothing() {
    let Some(fx) = SwapFixture::new("swap-read-outage-0000036").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.manifests.mark_indexed(merged.seq).await.unwrap();
    let storage: Arc<dyn LogStorage> = Arc::new(FailingReads {
        inner: fx.storage.clone(),
        key: merged.storage_key.clone(),
    });
    let (start, end) = fx.window;
    let report = CompactorService::new(fx.manifests.clone(), storage, None)
        .compact_window(start, end)
        .await;
    assert_eq!(
        (report.chunks_in, report.failed),
        (0, 1),
        "the container is skipped: {report:?}"
    );
    let mut expected = fx.sources.clone();
    expected.push(merged.clone());
    assert_eq!(fx.kept().await, expected, "nothing is retired or withdrawn");

    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await, [merged], "the swap is finished");
}

/// A merged chunk GC has already removed may still have index rows (a
/// write that landed after its forget): withdrawing it forgets them again.
#[tokio::test]
#[serial_test::serial]
async fn withdrawing_a_merged_chunk_gc_removed_still_forgets_it() {
    let Some(fx) = SwapFixture::new("swap-gc-removed-forget-32").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.set_live(&[merged.id], false).await;
    assert_eq!(fx.manifests.hard_delete(&[merged.id]).await.unwrap(), 1);
    let sink = Arc::new(RecordingSink::default());
    let withdrawal = fx
        .compactor()
        .with_line_index(sink.clone())
        .withdraw_replacement(merged.id, merged.seq, &merged.storage_key)
        .await
        .unwrap();
    assert_eq!(withdrawal, crate::store::manifest::MergeWithdrawal::Missing);
    assert_eq!(
        *sink.events.lock().unwrap(),
        [format!("forget [{}]", merged.seq)]
    );
}

/// Tombstones one chunk (as a purge would) when asked to index, which
/// is after the merged chunk is inserted and before the sources retire.
struct PurgingSink {
    manifests: Arc<ManifestRepo>,
    victim: uuid::Uuid,
    forgotten: Mutex<Vec<i64>>,
}

#[async_trait::async_trait]
impl LineIndexSink for PurgingSink {
    async fn index_chunk(
        &self,
        _seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        self.manifests.mark_deleted(&[self.victim]).await?;
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
        self.forgotten.lock().unwrap().extend_from_slice(seqs);
        Ok(())
    }
}

/// A purge that tombstones a source while it is being merged must stay
/// done: the merged chunk, which still holds the purged lines, is
/// withdrawn instead of replacing its sources.
#[tokio::test]
#[serial_test::serial]
async fn a_source_purged_during_the_merge_withdraws_the_merged_chunk() {
    let Some(fx) = SwapFixture::new("swap-purged-00000000004").await else {
        return;
    };
    let victim = fx.sources[0].id;
    let sink = Arc::new(PurgingSink {
        manifests: fx.manifests.clone(),
        victim,
        forgotten: Mutex::new(Vec::new()),
    });
    let report = fx
        .compactor()
        .with_line_index(sink.clone())
        .merge_group(fx.group().await)
        .await
        .unwrap();
    assert_eq!(report.chunks_out, 0, "{report:?}");

    let live = fx.live().await;
    let live_ids: HashSet<uuid::Uuid> = live.iter().map(|m| m.id).collect();
    let expected: HashSet<uuid::Uuid> = fx.sources[1..].iter().map(|m| m.id).collect();
    assert_eq!(
        live_ids, expected,
        "only the sources the purge left are live; the merged chunk is not: {live:?}"
    );
    assert_eq!(live.iter().map(|m| m.line_count).sum::<u32>(), 150);
    let forgotten = sink.forgotten.lock().unwrap().clone();
    assert_eq!(
        forgotten.len(),
        1,
        "the merged chunk's index rows are forgotten"
    );
    assert!(
        fx.sources.iter().all(|m| !forgotten.contains(&m.seq)),
        "the surviving sources keep their index rows: {forgotten:?}"
    );
}

/// A pass that stopped before retiring its sources leaves its merged chunk
/// pending. A later merge of the same sources publishes a chunk of its own
/// and retires them; the earlier chunk is another pass's and stays, unseen by
/// readers, until the next pass finds its sources gone and withdraws it.
#[tokio::test]
#[serial_test::serial]
async fn merging_again_after_an_interrupted_swap_leaves_the_earlier_chunk_alone() {
    let Some(fx) = SwapFixture::new("swap-resume-00000000005").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    let report = fx.compactor().merge_group(fx.group().await).await.unwrap();
    assert_eq!(report.chunks_out, 1, "{report:?}");
    assert_eq!(fx.live_lines().await, 200, "readers see every line once");
    let live = fx.kept().await;
    assert_eq!(live.len(), 2, "{live:?}");
    assert!(live.iter().any(|m| m.id == merged.id), "{live:?}");
    let again = live.iter().find(|m| m.id != merged.id).unwrap();
    assert_ne!(
        again.storage_key, merged.storage_key,
        "each merge has its own key"
    );
    assert!(fx
        .source_ids()
        .iter()
        .all(|id| live.iter().all(|m| m.id != *id)));

    let (start, end) = fx.window;
    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!(report.failed, 0, "{report:?}");
    let live = fx.live().await;
    assert_eq!(
        live.iter().map(|m| m.id).collect::<Vec<_>>(),
        [again.id],
        "the earlier chunk is withdrawn: {live:?}"
    );
}

/// When the index rejects a merged chunk that an earlier pass already
/// stored, that chunk is not this pass's to remove: its row and object
/// stay, and so do the sources.
#[tokio::test]
#[serial_test::serial]
async fn an_index_rejection_leaves_an_earlier_merged_chunk_in_place() {
    let Some(fx) = SwapFixture::new("swap-reject-00000000006").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    let sink = Arc::new(RecordingSink::default());
    *sink.reject.lock().unwrap() = true;
    let result = fx
        .compactor()
        .with_line_index(sink)
        .merge_group(fx.group().await)
        .await;
    assert!(result.is_err(), "the index rejection is reported");

    assert!(
        fx.storage.chunk_exists(&merged.storage_key).await.unwrap(),
        "the earlier pass's object is kept"
    );
    let live_ids: HashSet<uuid::Uuid> = fx.kept().await.iter().map(|m| m.id).collect();
    let mut expected: HashSet<uuid::Uuid> = fx.source_ids().into_iter().collect();
    expected.insert(merged.id);
    assert_eq!(live_ids, expected, "nothing was retired or removed");
}

/// Fails the merged chunk's index write after the rows may have landed
/// (a write that committed and lost its reply), and fails every forget,
/// so only the durable forget queue can clear those rows.
#[derive(Default)]
struct LostReplySink {
    merged: Mutex<Option<i64>>,
}

#[async_trait::async_trait]
impl LineIndexSink for LostReplySink {
    async fn index_chunk(
        &self,
        seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        *self.merged.lock().unwrap() = Some(seq);
        Err(LogAggregatorError::LineIndex {
            reason: "test: the index write's reply was lost".into(),
        })
    }

    async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Err(LogAggregatorError::LineIndex {
            reason: "test: the index is unreachable".into(),
        })
    }
}

/// An index error does not prove the index holds none of the merged
/// chunk's rows. The abandoned merged chunk's forget is queued durably,
/// so its rows are removed once the index answers again instead of
/// double-counting its sources' lines and escaping a project purge.
#[tokio::test]
#[serial_test::serial]
async fn an_index_error_queues_the_forget_of_the_abandoned_merged_chunk() {
    let Some(fx) = SwapFixture::new("swap-lost-reply-00000023").await else {
        return;
    };
    let sink = Arc::new(LostReplySink::default());
    let (start, end) = fx.window;
    let report = fx
        .compactor()
        .with_line_index(sink.clone())
        .compact_window(start, end)
        .await;
    assert_eq!((report.chunks_out, report.failed), (0, 1), "{report:?}");
    let merged = sink.merged.lock().unwrap().expect("the merge was indexed");
    assert!(fx.sources.iter().all(|m| m.seq != merged));

    let queued = fx.manifests.pending_forgets(100).await.unwrap();
    assert_eq!(
        queued,
        vec![merged],
        "the abandoned merged chunk's forget is queued, and no source's"
    );
    let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
    assert_eq!(
        live_ids,
        fx.source_ids().into_iter().collect::<HashSet<_>>(),
        "the sources stay and the merged chunk is not live"
    );
}

/// Purges every chunk of the fixture's project (the merged chunk
/// included) when asked to index, which is after the merged chunk is
/// inserted and before the sources retire.
struct PurgeAllSink {
    manifests: Arc<ManifestRepo>,
    forgotten: Mutex<Vec<i64>>,
}

#[async_trait::async_trait]
impl LineIndexSink for PurgeAllSink {
    async fn index_chunk(
        &self,
        _seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        self.manifests
            .purge_project(7, Utc::now() + chrono::Duration::days(1))
            .await?;
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
        self.forgotten.lock().unwrap().extend_from_slice(seqs);
        Ok(())
    }
}

/// A purge that takes the merged chunk too leaves nothing to tombstone
/// when the merge withdraws it, but the rows the merge indexed after the
/// purge's own forget must still be forgotten, or the purged lines stay
/// in histograms and attribute search.
#[tokio::test]
#[serial_test::serial]
async fn a_purge_of_the_merged_chunk_still_forgets_its_index_rows() {
    let Some(fx) = SwapFixture::new("swap-purge-all-000000009").await else {
        return;
    };
    let sink = Arc::new(PurgeAllSink {
        manifests: fx.manifests.clone(),
        forgotten: Mutex::new(Vec::new()),
    });
    let report = fx
        .compactor()
        .with_line_index(sink.clone())
        .merge_group(fx.group().await)
        .await
        .unwrap();
    assert_eq!(report.chunks_out, 0, "{report:?}");
    assert!(fx.live().await.is_empty(), "everything was purged");
    let forgotten = sink.forgotten.lock().unwrap().clone();
    assert_eq!(
        forgotten.len(),
        1,
        "the merged chunk is forgotten: {forgotten:?}"
    );
    assert!(
        fx.sources.iter().all(|m| !forgotten.contains(&m.seq)),
        "only the merged chunk: {forgotten:?}"
    );
}

/// When a failed commit's outcome cannot be established, the merged
/// chunk stays whatever the sources look like: a commit still being
/// resolved shows them live now and retires them a moment later, and
/// withdrawing the merged chunk then would leave no live copy.
#[tokio::test]
#[serial_test::serial]
async fn a_retirement_in_doubt_keeps_the_merged_chunk() {
    let Some(fx) = SwapFixture::new("swap-in-doubt-0000000010").await else {
        return;
    };
    let sink = Arc::new(RecordingSink::default());
    let compactor = fx.compactor().with_line_index(sink.clone());
    // The merge unfinished and its sources live: what a commit still in
    // progress looks like from another connection.
    let merged = fx.interrupted_swap().await;
    sink.events.lock().unwrap().clear();
    let result = compactor
        .settle_unretired(
            Retirement::InDoubt(LogAggregatorError::Validation {
                message: "test: commit reply lost".into(),
            }),
            merged.id,
            merged.seq,
            &merged.storage_key,
            OnFailure::Withdraw,
        )
        .await;
    assert!(result.is_err(), "the failure is reported");
    let live_ids: HashSet<uuid::Uuid> = fx.kept().await.iter().map(|m| m.id).collect();
    assert!(live_ids.contains(&merged.id), "the merged chunk is kept");
    assert!(
        sink.events.lock().unwrap().is_empty(),
        "nothing is forgotten in the index"
    );

    // A purge took the merged chunk before the commit failed: it stays
    // tombstoned, and the rows this pass indexed for it are forgotten.
    fx.set_live(&[merged.id], false).await;
    let _ = compactor
        .settle_unretired(
            Retirement::InDoubt(LogAggregatorError::Validation {
                message: "test: commit reply lost".into(),
            }),
            merged.id,
            merged.seq,
            &merged.storage_key,
            OnFailure::Withdraw,
        )
        .await;
    assert_eq!(
        *sink.events.lock().unwrap(),
        [format!("forget [{}]", merged.seq)],
        "a tombstoned merged chunk's index rows are forgotten"
    );
}

/// A retirement known not to have committed changed nothing, so the
/// merged chunk is withdrawn even when a purge took some of its sources
/// meanwhile: it holds their deleted lines, and the sources still live
/// hold the rest.
#[tokio::test]
#[serial_test::serial]
async fn a_retirement_that_did_not_commit_withdraws_the_merged_chunk() {
    let Some(fx) = SwapFixture::new("swap-not-applied-0000011").await else {
        return;
    };
    let sink = Arc::new(RecordingSink::default());
    let compactor = fx.compactor().with_line_index(sink.clone());
    let merged = fx.interrupted_swap().await;
    fx.set_live(&[fx.sources[0].id], false).await;
    sink.events.lock().unwrap().clear();
    let result = compactor
        .settle_unretired(
            Retirement::NotApplied(LogAggregatorError::Validation {
                message: "test: update failed".into(),
            }),
            merged.id,
            merged.seq,
            &merged.storage_key,
            OnFailure::Withdraw,
        )
        .await;
    assert!(result.is_err(), "the failure is reported");
    let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
    assert_eq!(
        live_ids,
        fx.sources[1..].iter().map(|m| m.id).collect::<HashSet<_>>(),
        "only the sources the purge left are live"
    );
    assert_eq!(
        *sink.events.lock().unwrap(),
        [format!("forget [{}]", merged.seq)],
        "the withdrawn chunk's index rows are forgotten"
    );
}

/// A failed commit is resolved by its transaction id: the status of a
/// committed and of a rolled-back transaction are told apart.
#[tokio::test]
#[serial_test::serial]
async fn a_transaction_status_tells_committed_from_aborted() {
    use sea_orm::TransactionTrait;
    let Some(fx) = SwapFixture::new("swap-txid-status-0000012").await else {
        return;
    };
    let conn = fx.db.connection_arc();
    let xid_of = |row: Option<sea_orm::QueryResult>| -> i64 {
        row.unwrap().try_get::<i64>("", "xid").unwrap()
    };
    let select_xid = || Statement::from_string(DbBackend::Postgres, "SELECT txid_current() AS xid");

    let txn = conn.begin().await.unwrap();
    let committed = xid_of(txn.query_one(select_xid()).await.unwrap());
    txn.commit().await.unwrap();
    let txn = conn.begin().await.unwrap();
    let aborted = xid_of(txn.query_one(select_xid()).await.unwrap());
    txn.rollback().await.unwrap();

    assert_eq!(
        fx.manifests
            .transaction_status(committed)
            .await
            .unwrap()
            .as_deref(),
        Some("committed")
    );
    assert_eq!(
        fx.manifests
            .transaction_status(aborted)
            .await
            .unwrap()
            .as_deref(),
        Some("aborted")
    );

    // A COMMIT that reported an error is settled by that status: a
    // swap of the two would withdraw the only live copy of retired
    // sources, or leave a duplicate beside live ones.
    let lost_reply = || {
        LogAggregatorError::Database(sea_orm::DbErr::Custom(
            "connection closed during COMMIT".to_string(),
        ))
    };
    assert!(matches!(
        fx.manifests.resolve_commit(committed, lost_reply()).await,
        Retirement::Retired
    ));
    assert!(matches!(
        fx.manifests.resolve_commit(aborted, lost_reply()).await,
        Retirement::NotApplied(_)
    ));
}

/// An earlier, interrupted pass left its merged chunk live. When a purge
/// takes one of the sources while they are merged again, that chunk
/// holds the purged lines too, and is withdrawn like one this pass made.
/// A refused retirement withdraws only the merged chunk this pass created;
/// one an earlier pass left is not its to take back, since another pass
/// may have retired its sources in favour of it.
#[tokio::test]
#[serial_test::serial]
async fn a_refused_retirement_withdraws_only_its_own_merged_chunk() {
    let Some(fx) = SwapFixture::new("swap-refused-old-0000013").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    let sink = Arc::new(PurgingSink {
        manifests: fx.manifests.clone(),
        victim: fx.sources[0].id,
        forgotten: Mutex::new(Vec::new()),
    });
    let report = fx
        .compactor()
        .with_line_index(sink.clone())
        .merge_group(fx.group().await)
        .await
        .unwrap();
    assert_eq!(report.chunks_out, 0, "{report:?}");
    let live_ids: HashSet<uuid::Uuid> = fx.kept().await.iter().map(|m| m.id).collect();
    let mut expected: HashSet<uuid::Uuid> = fx.sources[1..].iter().map(|m| m.id).collect();
    expected.insert(merged.id);
    assert_eq!(
        live_ids, expected,
        "this pass's merged chunk is withdrawn; the earlier one and the sources the purge left stay"
    );
    let forgotten = sink.forgotten.lock().unwrap().clone();
    assert_eq!(forgotten.len(), 1, "{forgotten:?}");
    assert_ne!(
        forgotten[0], merged.seq,
        "the earlier chunk keeps its index rows"
    );
}

/// Breaks the next `mark_indexed` (by renaming the column it writes)
/// once the merged chunk is indexed.
struct BreakMarkIndexedSink {
    db: Arc<DatabaseConnection>,
    forgotten: Mutex<Vec<i64>>,
}

impl BreakMarkIndexedSink {
    async fn rename(&self, from: &str, to: &str) {
        self.db
            .execute(Statement::from_string(
                DbBackend::Postgres,
                format!("ALTER TABLE log_chunks RENAME COLUMN {from} TO {to}"),
            ))
            .await
            .unwrap();
    }
}

#[async_trait::async_trait]
impl LineIndexSink for BreakMarkIndexedSink {
    async fn index_chunk(
        &self,
        _seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        self.rename("indexed_at", "indexed_at_broken").await;
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
        self.forgotten.lock().unwrap().extend_from_slice(seqs);
        Ok(())
    }
}

/// A database error recording that the merged chunk was indexed comes
/// before the sources are touched; the merged chunk is withdrawn so the
/// lines are not left live twice.
#[tokio::test]
#[serial_test::serial]
async fn a_failed_mark_indexed_withdraws_the_merged_chunk() {
    let Some(fx) = SwapFixture::new("swap-mark-indexed-000014").await else {
        return;
    };
    let sink = Arc::new(BreakMarkIndexedSink {
        db: fx.db.connection_arc(),
        forgotten: Mutex::new(Vec::new()),
    });
    let result = fx
        .compactor()
        .with_line_index(sink.clone())
        .merge_group(fx.group().await)
        .await;
    sink.rename("indexed_at_broken", "indexed_at").await;
    assert!(result.is_err(), "the failure is reported");
    let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
    assert_eq!(
        live_ids,
        fx.source_ids().into_iter().collect::<HashSet<_>>(),
        "only the sources are live"
    );
    assert_eq!(
        sink.forgotten.lock().unwrap().len(),
        1,
        "the merged chunk's index rows are forgotten"
    );
}

/// A merged chunk whose row was tombstoned can no longer stand in for
/// its sources: merging them again must keep them, not retire them in
/// favour of a row nobody reads.
/// A container another process is compacting is skipped, so two passes
/// never merge the same sources at once (one of them would withdraw the
/// merged chunk the other just made the only live copy). Once the lock is
/// released the container is compacted.
#[tokio::test]
#[serial_test::serial]
async fn a_container_another_process_is_compacting_is_skipped() {
    let Some(fx) = SwapFixture::new("swap-locked-00000000018").await else {
        return;
    };
    let container = fx.sources[0].labels.container_id.clone();
    let (start, end) = fx.window;
    let lease = fx
        .manifests
        .try_lock_compaction(&container)
        .await
        .unwrap()
        .expect("the container is free");
    assert!(
        fx.manifests
            .try_lock_compaction(&container)
            .await
            .unwrap()
            .is_none(),
        "a second claim is refused while the first is held"
    );
    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!((report.chunks_in, report.failed), (0, 0), "{report:?}");
    assert_eq!(fx.live().await.len(), 4, "the sources are untouched");

    lease.release().await;
    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!((report.chunks_in, report.chunks_out), (4, 1), "{report:?}");
    assert_eq!(fx.live().await.len(), 1);
}

/// The compaction lock sits on a connection of its own, so a server whose
/// pool holds a single connection still compacts: the lock does not keep
/// the pool's only connection from the merge's own queries.
#[tokio::test]
#[serial_test::serial]
async fn compaction_runs_on_a_pool_of_one_connection() {
    let Some(fx) = SwapFixture::new("swap-one-conn-0000000019").await else {
        return;
    };
    let mut options = sea_orm::ConnectOptions::new(fx.db.database_url.clone());
    options
        .max_connections(1)
        .min_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(3));
    let one = Arc::new(Database::connect(options).await.unwrap());
    let compactor =
        CompactorService::new(Arc::new(ManifestRepo::new(one)), fx.storage.clone(), None);
    let (start, end) = fx.window;
    let report = compactor.compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await.len(), 1);
}

/// A merged chunk an earlier pass withdrew does not stand in the way of a
/// later merge of the same sources, nor is it brought back.
#[tokio::test]
#[serial_test::serial]
async fn a_withdrawn_merged_chunk_does_not_block_a_later_merge() {
    let Some(fx) = SwapFixture::new("swap-tomb-0000000000007").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.set_live(&[merged.id], false).await;
    let report = fx.compactor().merge_group(fx.group().await).await.unwrap();
    assert_eq!(report.chunks_out, 1, "{report:?}");
    let live = fx.live().await;
    assert_eq!(live.len(), 1, "{live:?}");
    assert_ne!(live[0].id, merged.id, "the withdrawn chunk stays withdrawn");
    assert_eq!(live[0].line_count, 200);
}

/// While GC is deleting a withdrawn merged chunk (object first, then
/// row), merging the same sources again must not write that object back:
/// once the row is gone, a row under that key would point at an object GC
/// just deleted. Each merge writes under a key of its own.
#[tokio::test]
#[serial_test::serial]
async fn a_merge_never_writes_under_a_key_awaiting_gc() {
    let Some(fx) = SwapFixture::new("swap-gc-key-00000000015").await else {
        return;
    };
    let merged = fx.interrupted_swap().await;
    fx.set_live(&[merged.id], false).await;
    // GC has deleted the object and not yet the row.
    fx.storage.delete_chunk(&merged.storage_key).await.unwrap();
    let report = fx.compactor().merge_group(fx.group().await).await.unwrap();
    assert_eq!(report.chunks_out, 1, "{report:?}");
    assert!(
        !fx.storage.chunk_exists(&merged.storage_key).await.unwrap(),
        "the object under a tombstoned key is not written again"
    );
    let live = fx.live().await;
    assert_eq!(live.len(), 1, "{live:?}");
    assert!(fx.storage.chunk_exists(&live[0].storage_key).await.unwrap());
}

/// What a pass of the release before per-merge keys does when it runs
/// next to this one, which takes no compaction lock: while this pass
/// indexes its merged chunk, it merges the same sources under the key named
/// by their content, inserts that row (absorbing a conflict) and retires the
/// sources, whatever row stands under the key.
struct OlderReleasePassSink {
    manifests: Arc<ManifestRepo>,
    storage: Arc<dyn LogStorage>,
    db: Arc<DatabaseConnection>,
    ran: Mutex<bool>,
}

#[async_trait::async_trait]
impl LineIndexSink for OlderReleasePassSink {
    async fn index_chunk(
        &self,
        seq: i64,
        labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        if std::mem::replace(&mut *self.ran.lock().unwrap(), true) {
            return Ok(IndexOutcome::Indexed);
        }
        let ours = self
            .manifests
            .unfinished_merges(&labels.container_id)
            .await?
            .into_iter()
            .map(|merge| merge.manifest)
            .find(|m| m.seq == seq)
            .expect("this pass's merged chunk");
        // The same merge, named by its content as the older release names it.
        let bytes = self.storage.read_chunk(&ours.storage_key).await?;
        let content_key = build_storage_key_v2(
            ours.labels.project_id,
            ours.labels.external_service_id,
            &ours.labels.env,
            &ours.labels.service,
            ours.labels.started_at,
            &ours.labels.container_id,
            Some(&format!(
                "c-{}",
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes))
            )),
        );
        if content_key != ours.storage_key {
            self.storage.write_chunk(&content_key, &bytes).await?;
        }
        self.db
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO log_chunks \
                    (id, project_id, external_service_id, env, service, container_id, \
                     deploy_id, node_id, node_name, started_at, ended_at, storage_key, \
                     line_count, compressed_size_bytes, has_errors, line_offsets, \
                     format_version, level_mask, footer_offset, footer_len, bloom_len, \
                     level_counts) \
                 SELECT gen_random_uuid(), project_id, external_service_id, env, service, \
                     container_id, deploy_id, node_id, node_name, started_at, ended_at, $2, \
                     line_count, compressed_size_bytes, has_errors, line_offsets, \
                     format_version, level_mask, footer_offset, footer_len, bloom_len, \
                     level_counts \
                 FROM log_chunks WHERE seq = $1 \
                 ON CONFLICT (storage_key) WHERE format_version >= 2 DO NOTHING",
                [seq.into(), content_key.clone().into()],
            ))
            .await?;
        let (start, end) =
            CompactorService::previous_day(ours.labels.ended_at + chrono::Duration::days(1));
        let sources: Vec<uuid::Uuid> = self
            .manifests
            .for_container_window(&ours.labels.container_id, start, end)
            .await?
            .into_iter()
            .filter(|m| m.seq != seq && m.storage_key != content_key)
            .map(|m| m.id)
            .collect();
        self.manifests.mark_deleted(&sources).await?;
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Ok(())
    }
}

/// A pass of the older release, which takes no compaction lock, merges the
/// same sources at the same time and retires them first. This pass's
/// retirement is refused and it withdraws its own merged chunk, never the
/// one the older pass retired the sources in favour of: every line stays
/// live, once.
#[tokio::test]
#[serial_test::serial]
async fn a_pass_beside_an_older_release_never_withdraws_the_only_live_copy() {
    let Some(fx) = SwapFixture::new("swap-older-release-00021").await else {
        return;
    };
    let sink = Arc::new(OlderReleasePassSink {
        manifests: fx.manifests.clone(),
        storage: fx.storage.clone(),
        db: fx.db.connection_arc(),
        ran: Mutex::new(false),
    });
    let (start, end) = fx.window;
    let report = fx
        .compactor()
        .with_line_index(sink)
        .compact_window(start, end)
        .await;
    assert_eq!(report.chunks_out, 0, "this pass was refused: {report:?}");
    let live = fx.live().await;
    assert_eq!(
        live.iter().map(|m| m.line_count).sum::<u32>(),
        200,
        "every line is live exactly once: {live:?}"
    );
    assert_eq!(live.len(), 1, "the older pass's merged chunk: {live:?}");
    assert!(fx.storage.chunk_exists(&live[0].storage_key).await.unwrap());
}

/// Ends the compaction lock's connection, as a network failure would,
/// while this pass indexes its merged chunk.
struct DropLockSink {
    db: Arc<DatabaseConnection>,
    container_id: String,
}

#[async_trait::async_trait]
impl LineIndexSink for DropLockSink {
    async fn index_chunk(
        &self,
        _seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        let ended = self
            .db
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "WITH lock AS (SELECT hashtextextended('log-chunk-compaction:' || $1, 0) AS k) \
                 SELECT count(pg_terminate_backend(l.pid)) AS ended \
                 FROM pg_locks l, lock \
                 WHERE l.locktype = 'advisory' AND l.granted \
                   AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                   AND l.classid::bigint = ((lock.k >> 32) & 4294967295) \
                   AND l.objid::bigint = (lock.k & 4294967295) \
                   AND l.objsubid = 1",
                [self.container_id.clone().into()],
            ))
            .await?
            .map(|row| row.try_get::<i64>("", "ended"))
            .transpose()?;
        assert_eq!(ended, Some(1), "the lock's connection was ended");
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Ok(())
    }
}

/// A pass whose lock connection is lost mid-merge may already overlap
/// another pass: it stops before retiring anything and takes back its
/// merged chunk.
#[tokio::test]
#[serial_test::serial]
async fn a_pass_that_lost_its_lock_retires_nothing() {
    let Some(fx) = SwapFixture::new("swap-lock-lost-000000022").await else {
        return;
    };
    let sink = Arc::new(DropLockSink {
        db: fx.db.connection_arc(),
        container_id: fx.sources[0].labels.container_id.clone(),
    });
    let (start, end) = fx.window;
    let report = fx
        .compactor()
        .with_line_index(sink)
        .compact_window(start, end)
        .await;
    assert_eq!((report.chunks_out, report.failed), (0, 1), "{report:?}");
    let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
    assert_eq!(
        live_ids,
        fx.source_ids().into_iter().collect::<HashSet<_>>(),
        "the sources stay and the merged chunk is withdrawn"
    );
}

/// Ends the compaction lock's connection, as [`DropLockSink`] does, and
/// makes the database refuse to tombstone the merged chunk.
struct DropLockAndBlockWithdrawalSink {
    drop_lock: DropLockSink,
}

#[async_trait::async_trait]
impl LineIndexSink for DropLockAndBlockWithdrawalSink {
    async fn index_chunk(
        &self,
        seq: i64,
        labels: &ChunkLabels,
        segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        let db = &self.drop_lock.db;
        db.execute(Statement::from_string(
            DbBackend::Postgres,
            "CREATE OR REPLACE FUNCTION block_withdrawal() RETURNS trigger \
             LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'tombstoning chunk % is blocked', OLD.seq; END $$",
        ))
        .await?;
        db.execute(Statement::from_string(
            DbBackend::Postgres,
            format!(
                "CREATE TRIGGER block_withdrawal BEFORE UPDATE ON log_chunks \
                 FOR EACH ROW WHEN (OLD.seq = {seq} AND NEW.deleted_at IS NOT NULL \
                     AND NEW.deleted_at IS DISTINCT FROM OLD.deleted_at) \
                 EXECUTE FUNCTION block_withdrawal()"
            ),
        ))
        .await?;
        self.drop_lock.index_chunk(seq, labels, segments).await
    }

    async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Ok(())
    }
}

/// When the lock is lost and withdrawing the merged chunk fails too, the
/// error says the merged chunk stays instead of claiming it was
/// withdrawn. The next pass finishes that swap, without indexing the
/// merged chunk again or merging it with its sources.
#[tokio::test]
#[serial_test::serial]
async fn a_lost_lock_reports_a_merged_chunk_it_could_not_withdraw() {
    let Some(fx) = SwapFixture::new("swap-lock-lost-stuck-024").await else {
        return;
    };
    let container_id = fx.sources[0].labels.container_id.clone();
    let sink = Arc::new(DropLockAndBlockWithdrawalSink {
        drop_lock: DropLockSink {
            db: fx.db.connection_arc(),
            container_id: container_id.clone(),
        },
    });
    let mut lease = fx
        .manifests
        .try_lock_compaction(&container_id)
        .await
        .unwrap()
        .expect("no other pass holds the lock");
    let result = fx
        .compactor()
        .with_line_index(sink)
        .merge_group_under(fx.group().await, &mut lease)
        .await;
    let Err(error @ LogAggregatorError::CompactionLockLost { .. }) = result else {
        panic!("expected the lost lock to be reported: {result:?}");
    };
    let message = error.to_string();
    assert!(
        message.contains("so does the merged chunk") && !message.contains("was withdrawn"),
        "{message}"
    );
    let live = fx.kept().await;
    assert_eq!(live.len(), 5, "the sources and the merged chunk: {live:?}");
    assert!(fx
        .source_ids()
        .iter()
        .all(|id| live.iter().any(|m| m.id == *id)));
    let merged = live
        .iter()
        .find(|m| !fx.source_ids().contains(&m.id))
        .unwrap()
        .clone();
    lease.release().await;

    let sink = Arc::new(RecordingSink::default());
    let compactor = fx.compactor().with_line_index(sink.clone());
    let (start, end) = fx.window;
    let report = compactor.compact_window(start, end).await;
    assert_eq!(
        (report.chunks_in, report.chunks_out, report.failed),
        (4, 1, 0),
        "{report:?}"
    );
    let live = fx.live().await;
    assert_eq!(live, [merged], "the merged chunk is swapped in");
    assert_eq!(compactor.read_all(&live[0]).await.unwrap().len(), 200);
    let mut source_seqs: Vec<i64> = fx.sources.iter().map(|m| m.seq).collect();
    source_seqs.sort_unstable();
    assert_eq!(
        *sink.events.lock().unwrap(),
        [format!("forget {source_seqs:?}")],
        "already indexed, so only the sources are forgotten"
    );
}

/// Tombstones the merged chunk (a purge) and blocks queuing its index
/// forget while the compaction lock's connection is ended, as
/// [`DropLockSink`] does: withdrawing it then fails although it is no
/// longer live, as a withdrawal whose commit reply was lost would.
struct DropLockAndPurgeMergedSink {
    drop_lock: DropLockSink,
}

#[async_trait::async_trait]
impl LineIndexSink for DropLockAndPurgeMergedSink {
    async fn index_chunk(
        &self,
        seq: i64,
        labels: &ChunkLabels,
        segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        let db = &self.drop_lock.db;
        db.execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE log_chunks SET deleted_at = now() WHERE seq = $1",
            [seq.into()],
        ))
        .await?;
        db.execute(Statement::from_string(
            DbBackend::Postgres,
            "CREATE OR REPLACE FUNCTION block_forget_queue() RETURNS trigger \
             LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'queuing the forget of chunk % is blocked', NEW.chunk_seq; \
             END $$",
        ))
        .await?;
        db.execute(Statement::from_string(
            DbBackend::Postgres,
            format!(
                "CREATE TRIGGER block_forget_queue BEFORE INSERT ON log_line_forget_backlog \
                 FOR EACH ROW WHEN (NEW.chunk_seq = {seq}) \
                 EXECUTE FUNCTION block_forget_queue()"
            ),
        ))
        .await?;
        self.drop_lock.index_chunk(seq, labels, segments).await?;
        Ok(IndexOutcome::Skipped)
    }

    async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Ok(())
    }
}

/// A withdrawal that reports an error after the lock is lost does not
/// make the error call the merged chunk live when it is not.
#[tokio::test]
#[serial_test::serial]
async fn a_lost_lock_reads_whether_the_merged_chunk_is_still_live() {
    let Some(fx) = SwapFixture::new("swap-lock-lost-gone-0028").await else {
        return;
    };
    let container_id = fx.sources[0].labels.container_id.clone();
    let sink = Arc::new(DropLockAndPurgeMergedSink {
        drop_lock: DropLockSink {
            db: fx.db.connection_arc(),
            container_id: container_id.clone(),
        },
    });
    let mut lease = fx
        .manifests
        .try_lock_compaction(&container_id)
        .await
        .unwrap()
        .expect("no other pass holds the lock");
    let result = fx
        .compactor()
        .with_line_index(sink)
        .merge_group_under(fx.group().await, &mut lease)
        .await;
    let Err(error @ LogAggregatorError::CompactionLockLost { .. }) = result else {
        panic!("expected the lost lock to be reported: {result:?}");
    };
    let message = error.to_string();
    assert!(
        message.contains("was withdrawn, though") && !message.contains("so does"),
        "{message}"
    );
    let live_ids: HashSet<uuid::Uuid> = fx.live().await.iter().map(|m| m.id).collect();
    assert_eq!(
        live_ids,
        fx.source_ids().into_iter().collect::<HashSet<_>>()
    );
}

/// A server that accepts the lock's connection and then stops answering
/// does not stall compaction: taking the lock times out.
#[tokio::test]
async fn taking_the_compaction_lock_times_out_on_a_silent_server() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // Completes the startup handshake, then reads and never answers.
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        loop {
            let mut len = [0u8; 4];
            socket.read_exact(&mut len).await.unwrap();
            let len = u32::from_be_bytes(len) as usize;
            socket.read_exact(&mut buf[..len - 4]).await.unwrap();
            if len == 8 && buf[..4] == 80_877_103u32.to_be_bytes() {
                socket.write_all(b"N").await.unwrap();
                continue;
            }
            let mut reply = Vec::new();
            reply.extend_from_slice(b"R\0\0\0\x08\0\0\0\0");
            reply.extend_from_slice(b"Z\0\0\0\x05I");
            socket.write_all(&reply).await.unwrap();
            break;
        }
        loop {
            if socket.read(&mut buf).await.unwrap_or(0) == 0 {
                return;
            }
        }
    });
    let mut options =
        sea_orm::ConnectOptions::new(format!("postgres://user:secret@127.0.0.1:{port}/logs"));
    options.connect_lazy(true);
    let db = Arc::new(Database::connect(options).await.unwrap());
    let manifests = ManifestRepo::new(db);
    let taken = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        manifests.try_lock_compaction("silent-server-container"),
    )
    .await
    .expect("taking the lock gives up instead of waiting forever");
    assert!(
        matches!(taken, Err(LogAggregatorError::OperationTimedOut { .. })),
        "{:?}",
        taken.map(|lease| lease.is_some())
    );
    server.abort();
}

/// Retiring the sources queues their index forget in the same
/// transaction, so a retirement whose COMMIT reply is lost still leaves
/// the forget sweeper their rows; a refused one queues nothing.
#[tokio::test]
#[serial_test::serial]
async fn retiring_sources_queues_their_index_forget_with_the_tombstones() {
    let Some(fx) = SwapFixture::new("swap-retire-queue-00016").await else {
        return;
    };
    fx.set_live(&[fx.sources[0].id], false).await;
    assert!(matches!(
        fx.manifests
            .retire_if_all_live(None, &fx.source_ids())
            .await,
        Retirement::Refused
    ));
    assert!(
        fx.manifests.pending_forgets(100).await.unwrap().is_empty(),
        "a refused retirement queues nothing"
    );

    fx.set_live(&[fx.sources[0].id], true).await;
    assert!(matches!(
        fx.manifests
            .retire_if_all_live(None, &fx.source_ids())
            .await,
        Retirement::Retired
    ));
    let queued: HashSet<i64> = fx
        .manifests
        .pending_forgets(100)
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        queued,
        fx.sources.iter().map(|m| m.seq).collect::<HashSet<_>>()
    );
}

/// Tombstones a source while the merge is indexed, as [`PurgingSink`]
/// does, and makes the database refuse to tombstone the merged chunk.
struct PurgeAndBlockWithdrawalSink {
    manifests: Arc<ManifestRepo>,
    db: Arc<DatabaseConnection>,
    victim: uuid::Uuid,
}

#[async_trait::async_trait]
impl LineIndexSink for PurgeAndBlockWithdrawalSink {
    async fn index_chunk(
        &self,
        seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        self.manifests.mark_deleted(&[self.victim]).await?;
        self.db
            .execute(Statement::from_string(
                DbBackend::Postgres,
                "CREATE OR REPLACE FUNCTION block_withdrawal() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN \
                 RAISE EXCEPTION 'tombstoning chunk % is blocked', OLD.seq; END $$",
            ))
            .await?;
        self.db
            .execute(Statement::from_string(
                DbBackend::Postgres,
                format!(
                    "CREATE TRIGGER block_withdrawal BEFORE UPDATE ON log_chunks \
                     FOR EACH ROW WHEN (OLD.seq = {seq} AND NEW.deleted_at IS NOT NULL \
                     AND NEW.deleted_at IS DISTINCT FROM OLD.deleted_at) \
                     EXECUTE FUNCTION block_withdrawal()"
                ),
            ))
            .await?;
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, _seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Ok(())
    }
}

/// A purge took a source mid-merge, so the merged chunk holds purged
/// lines and must be withdrawn. When that withdrawal cannot be made the
/// merge reports a failure instead of a clean skip.
#[tokio::test]
#[serial_test::serial]
async fn a_withdrawal_that_fails_after_a_refused_retirement_is_reported() {
    let Some(fx) = SwapFixture::new("swap-withdraw-fail-0017").await else {
        return;
    };
    let sink = Arc::new(PurgeAndBlockWithdrawalSink {
        manifests: fx.manifests.clone(),
        db: fx.db.connection_arc(),
        victim: fx.sources[0].id,
    });
    let result = fx
        .compactor()
        .with_line_index(sink)
        .merge_group(fx.group().await)
        .await;
    assert!(result.is_err(), "{result:?}");
}

/// Tombstones a source while the merge is indexed, as [`PurgingSink`]
/// does, and makes queuing the merged chunk's index forget fail, with
/// the index forget itself failing too: what a process that stops
/// between withdrawing the merged chunk and queuing its forget leaves.
struct PurgeAndBlockForgetQueueSink {
    manifests: Arc<ManifestRepo>,
    db: Arc<DatabaseConnection>,
    victim: uuid::Uuid,
    merged: Mutex<Option<i64>>,
}

#[async_trait::async_trait]
impl LineIndexSink for PurgeAndBlockForgetQueueSink {
    async fn index_chunk(
        &self,
        seq: i64,
        _labels: &ChunkLabels,
        _segments: &[Arc<Vec<LogLine>>],
    ) -> Result<IndexOutcome, LogAggregatorError> {
        *self.merged.lock().unwrap() = Some(seq);
        self.manifests.mark_deleted(&[self.victim]).await?;
        self.db
            .execute(Statement::from_string(
                DbBackend::Postgres,
                "CREATE OR REPLACE FUNCTION block_forget_queue() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN \
                 RAISE EXCEPTION 'queuing the forget of chunk % is blocked', NEW.chunk_seq; \
                 END $$",
            ))
            .await?;
        self.db
            .execute(Statement::from_string(
                DbBackend::Postgres,
                format!(
                    "CREATE TRIGGER block_forget_queue BEFORE INSERT ON log_line_forget_backlog \
                     FOR EACH ROW WHEN (NEW.chunk_seq = {seq}) \
                     EXECUTE FUNCTION block_forget_queue()"
                ),
            ))
            .await?;
        Ok(IndexOutcome::Indexed)
    }

    async fn forget_chunks(&self, seqs: &[i64]) -> Result<(), LogAggregatorError> {
        Err(LogAggregatorError::LineIndex {
            reason: format!("forget of {seqs:?} did not run"),
        })
    }
}

/// The merged chunk is withdrawn after a purge took a source. Its
/// tombstone must never commit without its index forget queued: readers
/// would stop seeing the chunk while its index rows, purged lines
/// included, stay counted with nothing left to remove them.
#[tokio::test]
#[serial_test::serial]
async fn a_withdrawn_merged_chunk_is_never_left_without_its_forget_queued() {
    let Some(fx) = SwapFixture::new("swap-withdraw-queue-0018").await else {
        return;
    };
    let sink = Arc::new(PurgeAndBlockForgetQueueSink {
        manifests: fx.manifests.clone(),
        db: fx.db.connection_arc(),
        victim: fx.sources[0].id,
        merged: Mutex::new(None),
    });
    let result = fx
        .compactor()
        .with_line_index(sink.clone())
        .merge_group(fx.group().await)
        .await;
    assert!(
        result.is_err(),
        "the failed withdrawal is reported: {result:?}"
    );
    let merged = sink
        .merged
        .lock()
        .unwrap()
        .expect("the merged chunk was indexed");
    let kept = fx.kept().await.iter().any(|m| m.seq == merged);
    let queued = fx
        .manifests
        .pending_forgets(100)
        .await
        .unwrap()
        .contains(&merged);
    assert!(
        kept || queued,
        "merged chunk {merged} is tombstoned with no forget queued"
    );
    assert!(kept, "the withdrawal rolled back with its queue entry");
}

#[derive(Default)]
struct RecordingGcStorage {
    delete_calls: Mutex<Vec<String>>,
    failed_keys: HashSet<String>,
}

impl RecordingGcStorage {
    fn failing(keys: &[&str]) -> Self {
        Self {
            delete_calls: Mutex::new(Vec::new()),
            failed_keys: keys.iter().map(|key| (*key).to_string()).collect(),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.delete_calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl LogStorage for RecordingGcStorage {
    async fn write_chunk(&self, _key: &str, _data: &[u8]) -> Result<u64, LogAggregatorError> {
        panic!("gc test must not write objects")
    }

    async fn read_chunk(&self, _key: &str) -> Result<Vec<u8>, LogAggregatorError> {
        panic!("gc test must not read objects")
    }

    async fn read_chunk_range(
        &self,
        _key: &str,
        _start: u64,
        _end: Option<u64>,
    ) -> Result<Vec<u8>, LogAggregatorError> {
        panic!("gc test must not range-read objects")
    }

    async fn list_chunks(&self, _prefix: &str) -> Result<Vec<String>, LogAggregatorError> {
        panic!("gc test must not list objects")
    }

    async fn delete_chunk(&self, key: &str) -> Result<(), LogAggregatorError> {
        self.delete_calls.lock().unwrap().push(key.to_string());
        if self.failed_keys.contains(key) {
            return Err(LogAggregatorError::StorageConfiguration {
                message: format!("injected delete failure for {key}"),
            });
        }
        Ok(())
    }

    async fn chunk_exists(&self, _key: &str) -> Result<bool, LogAggregatorError> {
        panic!("gc test must not check object existence")
    }
}

async fn gc_test_database() -> Option<(ContainerAsync<GenericImage>, Arc<DatabaseConnection>)> {
    let container = match GenericImage::new("postgres", "17-alpine")
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "gc-test")
        .with_startup_timeout(Duration::from_secs(120))
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("socket")
                || message.contains("connection refused")
                || message.contains("permission denied")
                || message.contains("docker host")
                || message.contains("daemon")
            {
                eprintln!("Skipping compactor GC test: Docker unavailable: {error}");
                return None;
            }
            panic!("compactor GC database startup failed: {error}");
        }
    };
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("Postgres port");
    let db = Arc::new(
        Database::connect(format!(
            "postgres://postgres:gc-test@127.0.0.1:{port}/postgres"
        ))
        .await
        .expect("connect to isolated compactor GC database"),
    );
    db.execute_unprepared(
        "CREATE TABLE log_chunks (\
             id UUID PRIMARY KEY, \
             storage_key TEXT NOT NULL, \
             deleted_at TIMESTAMPTZ NULL\
         )",
    )
    .await
    .expect("create minimal log_chunks table");
    Some((container, db))
}

async fn remaining_gc_ids(db: &DatabaseConnection) -> Vec<uuid::Uuid> {
    let rows = db
        .query_all(Statement::from_string(
            DbBackend::Postgres,
            "SELECT id FROM log_chunks ORDER BY id",
        ))
        .await
        .expect("query remaining GC manifests");
    rows.into_iter()
        .map(|row| row.try_get("", "id").expect("remaining manifest UUID"))
        .collect()
}

#[tokio::test]
async fn test_gc_once_groups_duplicate_keys_and_isolates_object_failures() {
    let Some((_container, db)) = gc_test_database().await else {
        return;
    };
    db.execute_unprepared(
        "INSERT INTO log_chunks (id, storage_key, deleted_at) VALUES \
         ('30000000-0000-0000-0000-000000000001', 'logs/gc/shared.zst', now() - interval '2 hours'), \
         ('30000000-0000-0000-0000-000000000002', 'logs/gc/shared.zst', now() - interval '3 hours'), \
         ('30000000-0000-0000-0000-000000000003', 'logs/gc/distinct.zst', now() - interval '4 hours')",
    )
    .await
    .expect("seed successful GC groups");
    let storage = Arc::new(RecordingGcStorage::default());
    let service = CompactorService::new(
        Arc::new(ManifestRepo::new(db.clone())),
        storage.clone(),
        None,
    );
    let report = service.gc_once().await;
    assert_eq!(
        (report.objects_deleted, report.rows_deleted, report.failed),
        (2, 3, 0),
        "two objects can own three manifests"
    );
    let mut calls = storage.calls();
    calls.sort();
    assert_eq!(calls, ["logs/gc/distinct.zst", "logs/gc/shared.zst"]);
    assert!(remaining_gc_ids(&db).await.is_empty());

    let failed_a = uuid::Uuid::from_u128(0x40000000000000000000000000000001);
    let failed_b = uuid::Uuid::from_u128(0x40000000000000000000000000000002);
    let protected_old = uuid::Uuid::from_u128(0x40000000000000000000000000000004);
    let protected_live = uuid::Uuid::from_u128(0x40000000000000000000000000000005);
    let protected_young = uuid::Uuid::from_u128(0x40000000000000000000000000000006);
    db.execute_unprepared(&format!(
        "INSERT INTO log_chunks (id, storage_key, deleted_at) VALUES \
         ('{failed_a}', 'logs/gc/fail.zst', now() - interval '2 hours'), \
         ('{failed_b}', 'logs/gc/fail.zst', now() - interval '3 hours'), \
         ('40000000-0000-0000-0000-000000000003', 'logs/gc/success.zst', now() - interval '4 hours'), \
         ('{protected_old}', 'logs/gc/live-protected.zst', now() - interval '5 hours'), \
         ('{protected_live}', 'logs/gc/live-protected.zst', NULL), \
         ('{protected_young}', 'logs/gc/young.zst', now() - interval '30 minutes')"
    ))
    .await
    .expect("seed failed and protected GC manifests");

    let storage = Arc::new(RecordingGcStorage::failing(&["logs/gc/fail.zst"]));
    let service = CompactorService::new(
        Arc::new(ManifestRepo::new(db.clone())),
        storage.clone(),
        None,
    );
    let report = service.gc_once().await;
    assert_eq!(
        (report.objects_deleted, report.rows_deleted, report.failed),
        (1, 1, 1),
        "failure is counted per object and its whole group is retained"
    );
    let mut calls = storage.calls();
    calls.sort();
    assert_eq!(
        calls,
        ["logs/gc/fail.zst", "logs/gc/success.zst"],
        "protected live/grace keys are never offered to storage"
    );
    assert_eq!(
        remaining_gc_ids(&db).await,
        vec![
            failed_a,
            failed_b,
            protected_old,
            protected_live,
            protected_young
        ]
    );
}
