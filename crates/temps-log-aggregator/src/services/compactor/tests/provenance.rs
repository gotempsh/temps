// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a merged chunk's record of its sources is for: no line is served
//! twice, lost or brought back after a purge, whatever a stopped merge, an
//! older release or a restored database left behind.

use super::*;
use crate::chunk::format::{decode_sources, decode_trailer};
use crate::services::{LogMetadataService, RetentionService};

/// The chunks the object `key` records it was merged from.
async fn recorded(fx: &SwapFixture, key: &str) -> Option<Vec<ChunkSource>> {
    let bytes = fx.storage.read_chunk(key).await.unwrap();
    let trailer = decode_trailer(&bytes).unwrap();
    let start = trailer.footer_offset() as usize;
    let footer = &bytes[start..start + trailer.footer_len() as usize];
    decode_sources(footer, &trailer).unwrap()
}

/// Merge the live chunks `sources` to the end. Returns the merged chunk.
async fn merged(fx: &SwapFixture, sources: &[Manifest]) -> Manifest {
    let before = fx.live().await;
    let report = fx
        .compactor()
        .merge_group(fx.group_of(sources).await)
        .await
        .unwrap();
    assert_eq!(report.chunks_out, 1, "{report:?}");
    let mut new = fx.live().await;
    new.retain(|m| before.iter().all(|b| b.id != m.id));
    assert_eq!(new.len(), 1, "{new:?}");
    new.remove(0)
}

/// Store `lines` of another project as the writer would, with no row.
async fn store_object(fx: &SwapFixture, project_id: i32, lines: &[LogLine]) -> String {
    let identity = ChunkIdentity {
        project_id,
        container_id: lines[0].container_id.clone(),
        ..identity_of(&fx.sources[0])
    };
    let mut encoder = ChunkEncoder::new(identity.clone());
    for line in lines {
        encoder.push(line).unwrap();
    }
    let bytes = encoder.finish(true).unwrap().bytes;
    let key = build_storage_key_v2(
        project_id,
        None,
        &identity.env,
        &identity.service,
        lines[0].ts,
        &identity.container_id,
        Some(&hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes))),
    );
    fx.storage.write_chunk(&key, &bytes).await.unwrap();
    key
}

/// Purge `project_id`'s logs as the purge endpoint does. Returns what the
/// line index was told.
async fn purge(fx: &SwapFixture, project_id: i32, before: DateTime<Utc>) -> Vec<String> {
    let sink = Arc::new(RecordingSink::default());
    let result = RetentionService::new(
        fx.manifests.clone(),
        Arc::new(LogMetadataService::new(fx.db.connection_arc())),
    )
    .with_line_index(sink.clone())
    .manual_purge(project_id, before)
    .await
    .unwrap();
    assert_eq!(result.chunks_failed, 0);
    let events = sink.events.lock().unwrap();
    events.clone()
}

/// Let GC delete everything tombstoned so far.
async fn collect_garbage(fx: &SwapFixture) {
    fx.db
        .connection_arc()
        .execute_unprepared(
            "UPDATE log_chunks SET deleted_at = now() - interval '2 hours' \
             WHERE deleted_at <= now()",
        )
        .await
        .unwrap();
    assert_eq!(fx.compactor().gc_once().await.failed, 0);
}

/// Until its sources are retired, a merged chunk is live to no release: not
/// to this one, and not to an older one, which reads, merges and settles the
/// rows whose `deleted_at` is null and collects those tombstoned an hour ago.
/// An older release that merges the sources itself leaves no duplicate.
#[tokio::test]
#[serial_test::serial]
async fn a_pending_merge_is_neither_live_nor_garbage_to_any_release() {
    let Some(fx) = SwapFixture::new("prov-pending-000000000001").await else {
        return;
    };
    let pending = fx.interrupted_swap().await;
    assert_eq!(fx.live_lines().await, 200, "every line once");
    let unfinished_to_an_older_release = fx
        .db
        .connection_arc()
        .query_all(Statement::from_string(
            DbBackend::Postgres,
            "SELECT id FROM log_chunks WHERE deleted_at IS NULL AND merged_from IS NOT NULL",
        ))
        .await
        .unwrap();
    assert!(unfinished_to_an_older_release.is_empty());
    let years = chrono::Duration::days(365 * 100);
    assert!(fx
        .manifests
        .tombstoned_before(Utc::now() + years, 100)
        .await
        .unwrap()
        .is_empty());
    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.adopted, report.tombstoned, report.failed),
        (0, 0, 0),
        "{report:?}"
    );

    // Merged meanwhile by a release that does not see the pending merge.
    let other = merged(&fx, &fx.sources).await;
    let (start, end) = fx.window;
    let report = fx.compactor().compact_window(start, end).await;
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(fx.kept().await, [other], "the pending merge is withdrawn");
    assert!(
        fx.manifests
            .merge_state(pending.id)
            .await
            .unwrap()
            .unwrap()
            .withdrawn
    );
    assert_eq!(fx.live_lines().await, 200, "every line once");
}

/// The release before pending merges left its unfinished merges live. They
/// are settled as pending ones are: swapped in, or withdrawn once a purge
/// took one of their sources.
#[tokio::test]
#[serial_test::serial]
async fn an_unfinished_merge_of_an_older_release_is_settled() {
    for purged in [false, true] {
        let Some(fx) = SwapFixture::new("prov-older-release-000002").await else {
            return;
        };
        let merged = fx.interrupted_swap_of_an_older_release().await;
        if purged {
            fx.set_live(&[fx.sources[0].id], false).await;
        }
        let (start, end) = fx.window;
        let report = fx.compactor().compact_window(start, end).await;
        assert_eq!(report.failed, 0, "{report:?}");
        if purged {
            assert_eq!(fx.kept().await, fx.sources[1..], "withdrawn");
        } else {
            assert_eq!(fx.kept().await, [merged], "swapped in");
        }
    }
}

/// Storage that refuses to write a merged chunk.
struct FailingMergedWrites(Arc<dyn LogStorage>);

#[async_trait::async_trait]
impl LogStorage for FailingMergedWrites {
    async fn write_chunk(&self, key: &str, _data: &[u8]) -> Result<u64, LogAggregatorError> {
        Err(LogAggregatorError::S3 {
            bucket: "b".into(),
            key: key.into(),
            reason: "test: the disk is full".into(),
        })
    }

    async fn read_chunk(&self, key: &str) -> Result<Vec<u8>, LogAggregatorError> {
        self.0.read_chunk(key).await
    }

    async fn read_chunk_range(
        &self,
        key: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<Vec<u8>, LogAggregatorError> {
        self.0.read_chunk_range(key, start, end).await
    }

    async fn list_chunks(&self, prefix: &str) -> Result<Vec<String>, LogAggregatorError> {
        self.0.list_chunks(prefix).await
    }

    async fn delete_chunk(&self, key: &str) -> Result<(), LogAggregatorError> {
        self.0.delete_chunk(key).await
    }

    async fn chunk_exists(&self, key: &str) -> Result<bool, LogAggregatorError> {
        self.0.chunk_exists(key).await
    }
}

/// The row goes in before the object, so a merge whose object cannot be
/// stored takes its row back, and leaves the sources as they were.
#[tokio::test]
#[serial_test::serial]
async fn a_merge_whose_object_cannot_be_stored_is_withdrawn() {
    let Some(fx) = SwapFixture::new("prov-write-fails-00000003").await else {
        return;
    };
    let storage = Arc::new(FailingMergedWrites(fx.storage.clone()));
    let (start, end) = fx.window;
    let report = CompactorService::new(fx.manifests.clone(), storage, None)
        .compact_window(start, end)
        .await;
    assert_eq!((report.chunks_out, report.failed), (0, 1), "{report:?}");
    assert_eq!(fx.kept().await, fx.sources, "no merge is left behind");
    assert_eq!(fx.live_lines().await, 200);
}

/// A merged chunk records every chunk whose lines it holds, those its own
/// sources were merged from included. A restored log store that brings their
/// objects back next to it brings no line back twice.
#[tokio::test]
#[serial_test::serial]
async fn objects_a_live_merged_chunk_was_merged_from_are_not_adopted_again() {
    let Some(fx) = SwapFixture::new("prov-nested-0000000000004").await else {
        return;
    };
    let first = merged(&fx, &fx.sources[..2]).await;
    let second = merged(&fx, &fx.sources[2..]).await;
    let all = merged(&fx, &[first.clone(), second.clone()]).await;

    let mut expected: Vec<ChunkSource> = fx
        .sources
        .iter()
        .chain([&first, &second])
        .map(|m| ChunkSource {
            id: chunk_id(&m.storage_key).to_string(),
            ended_at: m.labels.ended_at,
        })
        .collect();
    let mut holds = recorded(&fx, &all.storage_key).await.unwrap();
    expected.sort_by(|a, b| a.id.cmp(&b.id));
    holds.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(holds, expected);
    assert_eq!(recorded(&fx, &fx.sources[0].storage_key).await, None);

    // The store still holds all seven objects; the database, one row.
    let mut gone = fx.source_ids();
    gone.extend([first.id, second.id]);
    fx.forget_rows(&gone).await;
    for _ in 0..2 {
        let report = fx.compactor().reconcile_once().await;
        assert_eq!(
            (report.adopted, report.held_elsewhere, report.failed),
            (0, 6, 0),
            "{report:?}"
        );
        assert_eq!(fx.live().await, std::slice::from_ref(&all));
        assert_eq!(fx.live_lines().await, 200, "every line once");
    }
}

/// A merge over a merged chunk that does not record its sources records none
/// itself: a list with some of them would be taken for the whole.
#[tokio::test]
#[serial_test::serial]
async fn a_merge_never_records_only_some_of_its_sources() {
    let Some(fx) = SwapFixture::new("prov-partial-000000000005").await else {
        return;
    };
    let mut group = fx.group_of(&fx.sources[..2]).await;
    group.holds = None;
    assert_eq!(
        fx.compactor().merge_group(group).await.unwrap().chunks_out,
        1
    );
    let older = fx
        .live()
        .await
        .into_iter()
        .find(|m| is_merged_chunk_key(&m.storage_key))
        .unwrap();
    assert_eq!(recorded(&fx, &older.storage_key).await, None);
    let all = merged(&fx, &[older, fx.sources[2].clone(), fx.sources[3].clone()]).await;
    assert_eq!(recorded(&fx, &all.storage_key).await, None);
    assert_eq!(fx.live_lines().await, 200);
}

/// A database restored from before a merge, and compacted again since: the
/// merge's object takes the place of the sources still live and of the
/// smaller merge made of the others, all of whose lines it holds.
#[tokio::test]
#[serial_test::serial]
async fn a_merged_chunk_takes_the_place_of_a_smaller_merge_of_its_own_sources() {
    let Some(fx) = SwapFixture::new("prov-wider-0000000000006").await else {
        return;
    };
    let orphan = fx.merge_without_row(&fx.sources, true).await;
    merged(&fx, &fx.sources[..2]).await;
    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.adopted, report.unadopted_merges, report.failed),
        (1, 0, 0),
        "{report:?}"
    );
    let live = fx.live().await;
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(live[0].storage_key, orphan.storage_key);
    assert_eq!(fx.live_lines().await, 200, "every line once");
}

/// A merged chunk that shares lines with a live one, each holding lines the
/// other lacks, cannot stand next to it: it is left out of search, its
/// object kept, and every line stays readable once.
#[tokio::test]
#[serial_test::serial]
async fn a_merged_chunk_that_shares_only_some_lines_with_a_live_one_is_not_adopted() {
    let Some(fx) = SwapFixture::new("prov-conflict-00000000007").await else {
        return;
    };
    let orphan = fx.merge_without_row(&fx.sources[..2], true).await;
    merged(&fx, &fx.sources[1..3]).await;
    let report = fx.compactor().reconcile_once().await;
    assert_eq!(
        (report.adopted, report.unadopted_merges, report.failed),
        (0, 1, 0),
        "{report:?}"
    );
    assert_eq!(fx.live().await.len(), 3);
    assert_eq!(fx.live_lines().await, 200, "every line once");
    assert!(fx.storage.chunk_exists(&orphan.storage_key).await.unwrap());
}

/// Two merges of different chunks, the time span of one within the other's: by
/// their spans alone the inner one looked like a source of the outer one, and
/// its lines or the outer one's went missing. Both are adopted, whichever the
/// store lists first.
#[tokio::test]
#[serial_test::serial]
async fn a_restore_adopts_a_merged_chunk_whose_span_holds_anothers() {
    for reversed in [false, true] {
        // The second chunk's late event falls after the fourth chunk.
        let Some(fx) = SwapFixture::build("prov-span-within-00000008", Some(900), false).await
        else {
            return;
        };
        fx.merge_without_row(&fx.sources[..2], true).await;
        fx.merge_without_row(&fx.sources[2..], true).await;
        fx.forget_rows(&fx.source_ids()).await;
        for m in &fx.sources {
            fx.storage.delete_chunk(&m.storage_key).await.unwrap();
        }
        let storage = Arc::new(Relisted {
            inner: fx.storage.clone(),
            reorder: if reversed {
                |keys| keys.reverse()
            } else {
                |_| {}
            },
        });
        let report = CompactorService::new(fx.manifests.clone(), storage, None)
            .reconcile_once()
            .await;
        assert_eq!(
            (report.adopted, report.unadopted_merges, report.failed),
            (2, 0, 0),
            "reversed {reversed}: {report:?}"
        );
        assert_eq!(fx.live_lines().await, 201, "reversed {reversed}");
    }
}

/// While a pass compacts the container, whose chunks it may be about to
/// replace, its merged chunks wait.
#[tokio::test]
#[serial_test::serial]
async fn a_merged_chunk_of_a_container_being_compacted_is_adopted_later() {
    let Some(fx) = SwapFixture::new("prov-locked-0000000000009").await else {
        return;
    };
    fx.merge_without_row(&fx.sources, true).await;
    let lease = fx
        .manifests
        .try_lock_compaction(&fx.sources[0].labels.container_id)
        .await
        .unwrap()
        .expect("the container is free");
    let report = fx.compactor().reconcile_once().await;
    assert_eq!((report.adopted, report.unadopted_merges), (0, 1));
    assert_eq!(fx.live().await, fx.sources);
    lease.release().await;
    let report = fx.compactor().reconcile_once().await;
    assert_eq!((report.adopted, report.unadopted_merges), (1, 0));
    assert_eq!(fx.live_lines().await, 200);
}

/// Lines a purge deleted stay deleted when the log store is restored: not
/// from the chunks that held them, nor from a merge of those chunks, whether
/// it records its sources or not. What the purge did not select is adopted:
/// the project's later chunks, and another project's of the same time.
#[tokio::test]
#[serial_test::serial]
async fn purged_lines_do_not_come_back_with_their_objects() {
    for (container, records) in [
        ("prov-purged-0000000000010", true),
        ("prov-purged-000000010-old", false),
    ] {
        let Some(fx) = SwapFixture::new(container).await else {
            return;
        };
        let all = fx.merge_without_row(&fx.sources, records).await;
        let later = fx.merge_without_row(&fx.sources[2..], records).await;
        let purged_merge = fx.merge_without_row(&fx.sources[..2], records).await;
        let neighbour: Vec<LogLine> = (0..50)
            .map(|i| {
                let at = fx.sources[0].labels.started_at + chrono::Duration::milliseconds(i);
                LogLine {
                    project_id: 8,
                    ..line("prov-neighbour", at, i as usize)
                }
            })
            .collect();
        let neighbour = store_object(&fx, 8, &neighbour).await;
        let mut backup = Vec::new();
        for key in fx.storage.list_chunks("logs/").await.unwrap() {
            let bytes = fx.storage.read_chunk(&key).await.unwrap();
            backup.push((key, bytes));
        }

        purge(
            &fx,
            7,
            fx.sources[1].labels.ended_at + chrono::Duration::milliseconds(1),
        )
        .await;
        assert_eq!(fx.live().await, fx.sources[2..], "the first two are purged");
        collect_garbage(&fx).await;
        for (key, bytes) in &backup {
            fx.storage.write_chunk(key, bytes).await.unwrap();
        }

        for run in 0..2 {
            let report = fx.compactor().reconcile_once().await;
            assert_eq!(
                (report.purged, report.failed),
                (4, 0),
                "{container} run {run}: {report:?}"
            );
            let live = fx.live().await;
            assert!(
                live.iter()
                    .all(|m| m.labels.started_at > fx.sources[1].labels.ended_at
                        && m.storage_key != all.storage_key
                        && m.storage_key != purged_merge.storage_key),
                "{container} run {run}: {live:?}"
            );
            assert_eq!(fx.live_lines().await, 100, "{container} run {run}");
        }
        let later_is_live = fx
            .live()
            .await
            .iter()
            .any(|m| m.storage_key == later.storage_key);
        assert_eq!(later_is_live, records, "it took the place of its sources");
        let neighbour_row = fx
            .manifests
            .known_storage_keys(std::slice::from_ref(&neighbour))
            .await
            .unwrap();
        assert!(neighbour_row.contains(&neighbour), "{container}");
        for (key, _) in &backup {
            assert!(
                fx.storage.chunk_exists(key).await.unwrap(),
                "reconciliation deletes no object"
            );
        }
    }
}

/// A purge withdraws the unfinished merges made from a chunk it deletes, and
/// no other, whatever times they share: not one of the project's later
/// chunks, and not another project's.
#[tokio::test]
#[serial_test::serial]
async fn a_purge_withdraws_only_the_unfinished_merges_of_what_it_deletes() {
    let Some(fx) = SwapFixture::new("prov-purge-merges-0000011").await else {
        return;
    };
    let before = fx.sources[1].labels.ended_at + chrono::Duration::milliseconds(1);
    let purged = fx.stopped_merge(fx.group_of(&fx.sources[..3]).await).await;
    let later = fx.stopped_merge(fx.group_of(&fx.sources[2..]).await).await;
    // The same times as `purged`, of another project and other chunks.
    let neighbour = ChunkMeta {
        id: uuid::Uuid::new_v4(),
        project_id: 8,
        external_service_id: None,
        env: "prod".into(),
        service: "svc".into(),
        container_id: "prov-neighbour".into(),
        deploy_id: None,
        node_id: None,
        node_name: None,
        started_at: purged.labels.started_at,
        ended_at: purged.labels.ended_at,
        storage_key: "logs/8/neighbour-1-c-00000000000000000000000000000001.zst".into(),
        line_count: 1,
        compressed_size_bytes: 1,
        has_errors: false,
        line_offsets: vec![],
        format_version: 2,
        level_mask: 0,
        level_counts: vec![],
        footer_offset: None,
        footer_len: None,
        bloom_len: 0,
    };
    fx.manifests
        .insert_merged(&neighbour, &[uuid::Uuid::new_v4()])
        .await
        .unwrap();

    let told = purge(&fx, 7, before).await;
    let withdrawn = |id| {
        let manifests = fx.manifests.clone();
        async move {
            let state = manifests.merge_state(id).await.unwrap().unwrap();
            state.withdrawn
        }
    };
    assert!(withdrawn(purged.id).await);
    assert!(!withdrawn(later.id).await);
    assert!(!withdrawn(neighbour.id).await);
    assert_eq!(fx.live().await, fx.sources[2..]);
    let mut forgotten = vec![fx.sources[0].seq, fx.sources[1].seq, purged.seq];
    forgotten.sort_unstable();
    assert_eq!(told, [format!("forget {forgotten:?}")]);

    // The same from the purge a project's logs are deleted with.
    let (lines, seqs) = fx
        .manifests
        .purge_project(
            7,
            fx.sources[2].labels.ended_at + chrono::Duration::milliseconds(1),
        )
        .await
        .unwrap();
    assert_eq!(lines, 50);
    assert_eq!(
        seqs.iter().copied().collect::<HashSet<_>>(),
        HashSet::from([fx.sources[2].seq, later.seq])
    );
    assert!(!withdrawn(neighbour.id).await);
}

/// The recorded cutoff only moves forward, is each project's own, and never
/// covers logs that did not exist yet.
#[tokio::test]
#[serial_test::serial]
async fn a_purge_cutoff_covers_only_what_a_purge_could_delete() {
    let Some(fx) = SwapFixture::new("prov-cutoff-0000000000012").await else {
        return;
    };
    let now = Utc::now();
    let hour = chrono::Duration::hours(1);
    let cutoff = |project_id| {
        let manifests = fx.manifests.clone();
        async move { manifests.purged_before(project_id).await.unwrap() }
    };
    fx.manifests.record_purge(7, now - hour).await.unwrap();
    fx.manifests.record_purge(7, now - hour * 2).await.unwrap();
    assert_eq!(
        cutoff(7).await,
        Some(at_manifest_precision(now - hour)),
        "an earlier purge does not undo a later one"
    );
    assert_eq!(cutoff(8).await, None);
    fx.manifests.record_purge(7, now + hour).await.unwrap();
    let recorded = cutoff(7).await.unwrap();
    assert!(
        recorded < now + hour && recorded >= now - chrono::Duration::minutes(5),
        "logs written from now on are not deleted ones: {recorded}"
    );
}

/// Every search of a merged chunk reads its footer, so the list of its
/// sources is bounded: a chunk that would take it past the limit starts
/// another merge.
#[test]
fn a_merge_is_split_before_it_records_too_many_sources() {
    let identity = ChunkIdentity {
        project_id: 7,
        external_service_id: None,
        env: "prod".into(),
        service: "svc".into(),
        container_id: "c".into(),
        deploy_id: None,
        node_id: None,
        node_name: None,
    };
    let source = |i: usize| ChunkSource {
        id: format!("{i:064x}"),
        ended_at: Utc::now(),
    };
    let chunk = |sources: usize| WholeChunk {
        lines: Vec::new(),
        recorded: (sources > 0).then(|| (0..sources).map(source).collect()),
    };
    let mut group = MergeGroup::new(identity);
    group.holds = Some((0..MAX_RECORDED_SOURCES - 1).map(source).collect());
    assert!(group.fits(&chunk(0), 0, 1));
    assert!(!group.fits(&chunk(1), 0, 1), "it and the one it records");
    group.holds = Some((0..MAX_RECORDED_SOURCES).map(source).collect());
    assert!(!group.fits(&chunk(0), 0, 1));
}
