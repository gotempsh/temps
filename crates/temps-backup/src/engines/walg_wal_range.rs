// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a WAL-G base backup has the WAL it needs to be restored.
//!
//! A base backup is only a copy of the data directory taken while the
//! database kept writing. Restoring it replays the WAL from the backup's
//! start (its checkpoint) to its end (backup stop), and that WAL lives
//! beside it in the repository's `wal_005/`, one object per 16 MiB segment.
//! An HA cluster member runs without continuous archiving, so its backup
//! pushes that WAL itself (`postgres_cluster_walg_backup.sh`); this module
//! checks, against the repository, that every segment is there before the
//! backup is called completed or offered for restore.
//!
//! The range comes from the backup's stop sentinel: `LSN` (the start) and
//! `FinishLSN` (the end). The timeline is the first eight hex digits of the
//! backup's name (`base_<timeline><log><seg>`).

use std::collections::BTreeSet;

use aws_sdk_s3::Client as S3Client;
use serde::Deserialize;
use thiserror::Error;

use super::walg_size::read_sentinel;
use crate::execution::engine_v2::BackupError;

/// PostgreSQL's default WAL segment size, which the cluster members use
/// (they are initialised without `--wal-segsize`).
const WAL_SEGMENT_SIZE: u64 = 16 * 1024 * 1024;
const SEGMENTS_PER_LOG: u64 = 0x1_0000_0000 / WAL_SEGMENT_SIZE;

/// How many missing segments an error names; the count covers the rest.
const NAMED_MISSING: usize = 5;

/// What the repository holds of the WAL a base backup needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WalRange {
    /// The backup's name, `base_<24 hex>`.
    pub backup: String,
    /// The first and last segment the restore replays.
    pub first: String,
    pub last: String,
    /// Every segment from `first` to `last`.
    pub needed: u64,
    /// The ones absent from the repository, in order: at most
    /// [`NAMED_MISSING`] named, `missing` counts them all.
    pub missing_named: Vec<String>,
    pub missing: u64,
}

impl WalRange {
    pub(crate) fn is_complete(&self) -> bool {
        self.missing == 0
    }

    /// Why the backup cannot be restored, for an error or a refusal.
    pub(crate) fn gap(&self, location: &str) -> String {
        format!(
            "WAL-G base backup {} in {location} cannot be restored: {} of the {} WAL segment(s) \
             it needs ({} to {}) are not in the repository's wal_005/, the first: {}",
            self.backup,
            self.missing,
            self.needed,
            self.first,
            self.last,
            self.missing_named.join(", ")
        )
    }
}

#[derive(Debug, Error)]
pub(crate) enum WalRangeError {
    #[error("'{backup}' is not a WAL-G base backup name (expected base_ and 24 hex digits)")]
    BackupName { backup: String },
    #[error(
        "the stop sentinel of WAL-G base backup {backup} at s3://{bucket}/{key} cannot be read: \
         {source}"
    )]
    Sentinel {
        backup: String,
        bucket: String,
        key: String,
        #[source]
        source: Box<BackupError>,
    },
    #[error(
        "the stop sentinel of WAL-G base backup {backup} at s3://{bucket}/{key} has no usable \
         LSN and FinishLSN: {detail}"
    )]
    SentinelFields {
        backup: String,
        bucket: String,
        key: String,
        detail: String,
    },
    #[error(
        "could not list the WAL of WAL-G base backup {backup} under s3://{bucket}/{prefix}: \
         {detail}"
    )]
    List {
        backup: String,
        bucket: String,
        prefix: String,
        detail: String,
    },
    #[error(
        "could not read the metadata of the WAL-G repository at s3://{bucket}/{key}, which says \
         whether it holds an HA cluster's backups: {detail}"
    )]
    Metadata {
        bucket: String,
        key: String,
        detail: String,
    },
}

impl From<WalRangeError> for BackupError {
    /// A store that could not be read may answer next time; a sentinel
    /// without the fields never will.
    fn from(error: WalRangeError) -> Self {
        match error {
            WalRangeError::Sentinel { .. }
            | WalRangeError::List { .. }
            | WalRangeError::Metadata { .. } => BackupError::Failed {
                reason: error.to_string(),
            },
            WalRangeError::BackupName { .. } | WalRangeError::SentinelFields { .. } => {
                BackupError::PermanentFailure {
                    reason: error.to_string(),
                }
            }
        }
    }
}

/// The segment file name of WAL position `segno` on `timeline`.
fn segment_name(timeline: u32, segno: u64) -> String {
    format!(
        "{timeline:08X}{:08X}{:08X}",
        segno / SEGMENTS_PER_LOG,
        segno % SEGMENTS_PER_LOG
    )
}

/// The timeline of base backup `backup` (`base_<timeline:8><log:8><seg:8>`).
fn backup_timeline(backup: &str) -> Option<u32> {
    let hex = backup.strip_prefix("base_")?.get(..24)?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(&hex[..8], 16).ok()
}

/// The first and last segment number a restore of a backup that started at
/// `start_lsn` and stopped at `finish_lsn` replays. The record ending at
/// `finish_lsn` lies in the segment holding its last byte.
fn needed_segnos(start_lsn: u64, finish_lsn: u64) -> Option<(u64, u64)> {
    if finish_lsn < start_lsn {
        return None;
    }
    let first = start_lsn / WAL_SEGMENT_SIZE;
    let last = finish_lsn.saturating_sub(1).max(start_lsn) / WAL_SEGMENT_SIZE;
    Some((first, last))
}

#[derive(Deserialize)]
struct SentinelRange {
    #[serde(rename = "LSN")]
    start: Option<u64>,
    #[serde(rename = "FinishLSN")]
    finish: Option<u64>,
}

/// The segments `backup` needs, from its sentinel's body.
fn needed_segments(backup: &str, sentinel: &[u8]) -> Result<(u32, u64, u64), String> {
    let timeline = backup_timeline(backup).ok_or_else(|| "bad backup name".to_string())?;
    let range: SentinelRange =
        serde_json::from_slice(sentinel).map_err(|error| format!("not valid JSON: {error}"))?;
    let (Some(start), Some(finish)) = (range.start, range.finish) else {
        return Err(format!(
            "LSN is {:?} and FinishLSN {:?}",
            range.start, range.finish
        ));
    };
    let (first, last) = needed_segnos(start, finish)
        .ok_or_else(|| format!("FinishLSN {finish} is before LSN {start}"))?;
    Ok((timeline, first, last))
}

/// Compare the needed segments with the WAL object names present (each
/// `<24 hex>` plus a compression extension, e.g. `.lz4`).
fn compare(
    backup: &str,
    timeline: u32,
    first: u64,
    last: u64,
    present: &BTreeSet<String>,
) -> WalRange {
    let held: BTreeSet<u64> = present
        .iter()
        .filter_map(|name| segno_of(name, timeline))
        .filter(|segno| (first..=last).contains(segno))
        .collect();
    // `last` is at most u64::MAX / WAL_SEGMENT_SIZE: no overflow.
    let needed = last - first + 1;
    let missing = needed - held.len() as u64;
    // Each step names a missing segment or passes a held one, so the walk
    // is bounded by what the repository holds, never by the range the
    // sentinel claims (a damaged one may claim the whole LSN space).
    let mut missing_named = Vec::new();
    let mut segno = first;
    while missing_named.len() < NAMED_MISSING && segno <= last {
        if !held.contains(&segno) {
            missing_named.push(segment_name(timeline, segno));
        }
        segno += 1;
    }
    WalRange {
        backup: backup.to_string(),
        first: segment_name(timeline, first),
        last: segment_name(timeline, last),
        needed,
        missing_named,
        missing,
    }
}

/// The segment number of WAL segment `name` (`<timeline:8><log:8><seg:8>`)
/// on `timeline`; `None` for another timeline or a name that is not one.
fn segno_of(name: &str, timeline: u32) -> Option<u64> {
    if name.len() != 24 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if u32::from_str_radix(&name[..8], 16).ok()? != timeline {
        return None;
    }
    let log = u64::from_str_radix(&name[8..16], 16).ok()?;
    let seg = u64::from_str_radix(&name[16..24], 16).ok()?;
    (seg < SEGMENTS_PER_LOG).then(|| log * SEGMENTS_PER_LOG + seg)
}

/// Largest repository `metadata.json` read; the engines write well under a
/// kilobyte.
const MAX_REPOSITORY_METADATA_BYTES: u64 = 64 * 1024;

/// Whether the WAL-G repository under `walg_key_prefix` holds a PostgreSQL HA
/// cluster's backups, from the `metadata.json` the cluster engine writes
/// beside them (`"engine": "postgres_cluster"`, `"topology": "cluster"`).
/// `false` when there is none: a repository written before Temps recorded
/// it, or by a standalone service.
pub(crate) async fn repository_is_cluster(
    client: &S3Client,
    bucket: &str,
    walg_key_prefix: &str,
) -> Result<bool, WalRangeError> {
    use tokio::io::AsyncReadExt;
    let key = format!("{walg_key_prefix}metadata.json");
    let failed = |detail: String| WalRangeError::Metadata {
        bucket: bucket.to_string(),
        key: key.clone(),
        detail,
    };
    let response = match client.get_object().bucket(bucket).key(&key).send().await {
        Ok(response) => response,
        Err(error)
            if error
                .as_service_error()
                .is_some_and(|error| error.is_no_such_key()) =>
        {
            return Ok(false)
        }
        Err(error) => {
            return Err(failed(
                aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
            ))
        }
    };
    let mut body = Vec::new();
    response
        .body
        .into_async_read()
        .take(MAX_REPOSITORY_METADATA_BYTES + 1)
        .read_to_end(&mut body)
        .await
        .map_err(|error| failed(error.to_string()))?;
    if body.len() as u64 > MAX_REPOSITORY_METADATA_BYTES {
        return Err(failed(format!(
            "it is over the {MAX_REPOSITORY_METADATA_BYTES} byte limit"
        )));
    }
    Ok(metadata_is_cluster(&body))
}

/// Whether a repository `metadata.json` was written by the cluster engine.
/// Unreadable metadata says nothing: not a cluster's.
fn metadata_is_cluster(body: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct RepositoryMetadata {
        engine: Option<String>,
        topology: Option<String>,
    }
    serde_json::from_slice::<RepositoryMetadata>(body).is_ok_and(|metadata| {
        metadata.engine.as_deref() == Some(crate::engines::postgres_cluster::ENGINE_KEY)
            || metadata.topology.as_deref() == Some("cluster")
    })
}

/// Check that the repository at `walg_key_prefix` (ending in `/`) in
/// `bucket` holds every WAL segment base backup `backup` needs.
///
/// Reads one sentinel and lists `wal_005/` from the first needed segment to
/// the last, so the work is bounded by the backup's own WAL, not by the
/// repository's.
pub(crate) async fn check_wal_range(
    client: &S3Client,
    bucket: &str,
    walg_key_prefix: &str,
    backup: &str,
) -> Result<WalRange, WalRangeError> {
    if backup_timeline(backup).is_none() {
        return Err(WalRangeError::BackupName {
            backup: backup.to_string(),
        });
    }
    let key = format!("{walg_key_prefix}basebackups_005/{backup}_backup_stop_sentinel.json");
    let body = read_sentinel(client, bucket, &key)
        .await
        .map_err(|source| WalRangeError::Sentinel {
            backup: backup.to_string(),
            bucket: bucket.to_string(),
            key: key.clone(),
            source: Box::new(source),
        })?;
    let (timeline, first, last) =
        needed_segments(backup, &body).map_err(|detail| WalRangeError::SentinelFields {
            backup: backup.to_string(),
            bucket: bucket.to_string(),
            key: key.clone(),
            detail,
        })?;
    let wal_prefix = format!("{walg_key_prefix}wal_005/");
    let first_name = segment_name(timeline, first);
    let last_name = segment_name(timeline, last);
    let mut present = BTreeSet::new();
    let mut continuation: Option<String> = None;
    'pages: loop {
        // The bare segment name sorts just before its object (`<name>.lz4`).
        let mut request = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(&wal_prefix)
            .start_after(format!("{wal_prefix}{first_name}"));
        if let Some(token) = continuation.take() {
            request = request.continuation_token(token);
        }
        let page = request.send().await.map_err(|error| WalRangeError::List {
            backup: backup.to_string(),
            bucket: bucket.to_string(),
            prefix: wal_prefix.clone(),
            detail: error.to_string(),
        })?;
        for object in page.contents() {
            let Some(name) = object
                .key()
                .and_then(|key| key.strip_prefix(&wal_prefix))
                .and_then(|name| name.get(..24))
            else {
                continue;
            };
            if name > last_name.as_str() {
                break 'pages;
            }
            present.insert(name.to_string());
        }
        match page.next_continuation_token() {
            Some(token) if page.is_truncated() == Some(true) => {
                continuation = Some(token.to_string())
            }
            _ => break,
        }
    }
    Ok(compare(backup, timeline, first, last, &present))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_is_a_clusters_when_its_metadata_says_so() {
        assert!(metadata_is_cluster(
            br#"{"engine":"postgres_cluster","topology":"cluster"}"#
        ));
        assert!(metadata_is_cluster(br#"{"engine":"postgres_cluster"}"#));
        assert!(metadata_is_cluster(br#"{"topology":"cluster"}"#));
        assert!(!metadata_is_cluster(br#"{"engine":"postgres_walg"}"#));
        assert!(!metadata_is_cluster(b"{}"));
        assert!(!metadata_is_cluster(b"not json"));
    }

    #[test]
    fn segment_names_follow_postgres() {
        assert_eq!(segment_name(1, 4), "000000010000000000000004");
        assert_eq!(segment_name(2, 255), "0000000200000000000000FF");
        // 256 segments of 16 MiB make one 4 GiB log file.
        assert_eq!(segment_name(1, 256), "000000010000000100000000");
        assert_eq!(segment_name(0xA, 0x1234), "0000000A0000001200000034");
    }

    #[test]
    fn the_timeline_comes_from_the_backup_name() {
        assert_eq!(backup_timeline("base_000000010000000000000004"), Some(1));
        assert_eq!(backup_timeline("base_0000000C0000000000000004"), Some(12));
        assert_eq!(
            backup_timeline("base_000000010000000000000004_D_000000010000000000000002"),
            Some(1)
        );
        assert_eq!(backup_timeline("base_LATEST"), None);
        assert_eq!(backup_timeline("000000010000000000000004"), None);
        assert_eq!(backup_timeline("base_00000001"), None);
    }

    /// The backup observed on a cluster member: it started and stopped in
    /// segment 4, so segment 4 alone is replayed.
    #[test]
    fn a_backup_within_one_segment_needs_that_segment() {
        let sentinel = br#"{"LSN":67108904,"FinishLSN":67109152,"CompressedSize":1}"#;
        assert_eq!(
            needed_segments("base_000000010000000000000004", sentinel),
            Ok((1, 4, 4))
        );
    }

    #[test]
    fn a_backup_that_stops_on_a_boundary_does_not_need_the_next_segment() {
        let segment = WAL_SEGMENT_SIZE;
        assert_eq!(needed_segnos(2 * segment + 40, 5 * segment), Some((2, 4)));
        assert_eq!(
            needed_segnos(2 * segment + 40, 5 * segment + 1),
            Some((2, 5))
        );
        assert_eq!(needed_segnos(3 * segment, 3 * segment), Some((3, 3)));
        assert_eq!(needed_segnos(3 * segment, 2 * segment), None);
    }

    /// A sentinel from a WAL-G that records no FinishLSN (or anything else
    /// unexpected) cannot prove the backup restorable.
    /// A damaged sentinel claiming the whole LSN space made the check walk
    /// about 10^12 segments on a server worker. The count comes from the
    /// segments held, and the walk names at most a few missing ones.
    #[test]
    fn a_huge_claimed_range_is_compared_without_walking_it() {
        let backup = "base_000000010000000000000004";
        let (timeline, first, last) = needed_segments(
            backup,
            format!(r#"{{"LSN":0,"FinishLSN":{}}}"#, u64::MAX).as_bytes(),
        )
        .expect("the sentinel's fields are present");
        let started = std::time::Instant::now();
        let range = compare(
            backup,
            timeline,
            first,
            last,
            &present(&[
                "000000010000000000000000",
                "000000010000000000000002",
                "000000020000000000000001",
            ]),
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(range.needed, last - first + 1);
        assert_eq!(range.missing, range.needed - 2);
        assert_eq!(
            range.missing_named,
            [
                "000000010000000000000001",
                "000000010000000000000003",
                "000000010000000000000004",
                "000000010000000000000005",
                "000000010000000000000006",
            ]
        );
    }

    /// A large but genuine range is checked, not refused: every segment
    /// held is complete whatever the span.
    #[test]
    fn a_large_range_with_every_segment_held_is_complete() {
        let names: Vec<String> = (0..70_000u64).map(|segno| segment_name(1, segno)).collect();
        let held: BTreeSet<String> = names.iter().cloned().collect();
        let range = compare("base_000000010000000000000000", 1, 0, 69_999, &held);
        assert!(range.is_complete(), "{range:?}");
        assert_eq!(range.needed, 70_000);
    }

    #[test]
    fn segment_numbers_are_read_back_from_names() {
        assert_eq!(segno_of(&segment_name(1, 0x1_23), 1), Some(0x1_23));
        assert_eq!(segno_of("000000010000000000000004", 2), None);
        assert_eq!(segno_of("00000001000000000000FFFF", 1), None);
        assert_eq!(segno_of("00000001.history", 1), None);
    }

    #[test]
    fn a_sentinel_without_the_range_is_refused() {
        let backup = "base_000000010000000000000004";
        assert!(needed_segments(backup, br#"{"LSN":67108904}"#)
            .is_err_and(|e| e.contains("FinishLSN None")));
        assert!(needed_segments(backup, b"not json").is_err_and(|e| e.contains("JSON")));
        assert!(
            needed_segments(backup, br#"{"LSN":67109152,"FinishLSN":67108904}"#)
                .is_err_and(|e| e.contains("before"))
        );
        assert!(needed_segments("base_x", br#"{"LSN":1,"FinishLSN":2}"#).is_err());
    }

    fn present(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn every_needed_segment_present_is_complete() {
        let range = compare(
            "base_000000010000000000000002",
            1,
            2,
            4,
            &present(&[
                "000000010000000000000002",
                "000000010000000000000003",
                "000000010000000000000004",
            ]),
        );
        assert!(range.is_complete());
        assert_eq!(range.needed, 3);
        assert_eq!(range.first, "000000010000000000000002");
        assert_eq!(range.last, "000000010000000000000004");
    }

    /// The reported failure: a cluster backup with no WAL at all. The error
    /// names the backup, the gap and where it was looked for.
    #[test]
    fn a_backup_without_its_wal_is_not_restorable() {
        let range = compare(
            "base_000000010000000000000002",
            1,
            2,
            9,
            &present(&["000000010000000000000003"]),
        );
        assert!(!range.is_complete());
        assert_eq!(range.missing, 7);
        assert_eq!(
            range.missing_named,
            vec![
                "000000010000000000000002",
                "000000010000000000000004",
                "000000010000000000000005",
                "000000010000000000000006",
                "000000010000000000000007",
            ]
        );
        let gap = range.gap("s3://backups/orders/walg");
        assert!(gap.contains("base_000000010000000000000002"), "{gap}");
        assert!(gap.contains("7 of the 8 WAL segment(s)"), "{gap}");
        assert!(gap.contains("s3://backups/orders/walg"), "{gap}");
    }

    #[test]
    fn a_store_error_is_retried_and_a_bad_sentinel_is_not() {
        let list = WalRangeError::List {
            backup: "base_000000010000000000000002".into(),
            bucket: "backups".into(),
            prefix: "walg/wal_005/".into(),
            detail: "connection reset".into(),
        };
        assert!(matches!(
            BackupError::from(list),
            BackupError::Failed { .. }
        ));
        let fields = WalRangeError::SentinelFields {
            backup: "base_000000010000000000000002".into(),
            bucket: "backups".into(),
            key: "k".into(),
            detail: "LSN is None".into(),
        };
        assert!(matches!(
            BackupError::from(fields),
            BackupError::PermanentFailure { .. }
        ));
    }

    // ---- Against a real S3 store (docker-tests) ----------------------------

    #[cfg(feature = "docker-tests")]
    async fn rustfs() -> Option<(
        testcontainers::ContainerAsync<testcontainers::GenericImage>,
        S3Client,
    )> {
        use crate::test_rustfs::{
            rustfs_container_request, wait_for_rustfs_ready, RUSTFS_ACCESS_KEY, RUSTFS_S3_PORT,
            RUSTFS_SECRET_KEY,
        };
        use testcontainers::runners::AsyncRunner;
        let docker = match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) => docker,
            Err(error) => {
                println!("Docker not available, skipping the WAL range test: {error}");
                return None;
            }
        };
        if let Err(error) = docker.ping().await {
            println!("Docker daemon not reachable, skipping the WAL range test: {error}");
            return None;
        }
        let container = rustfs_container_request()
            .start()
            .await
            .expect("start RustFS");
        let port = container
            .get_host_port_ipv4(RUSTFS_S3_PORT)
            .await
            .expect("RustFS port");
        wait_for_rustfs_ready(port).await.expect("RustFS ready");
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .endpoint_url(format!("http://127.0.0.1:{port}"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                RUSTFS_ACCESS_KEY,
                RUSTFS_SECRET_KEY,
                None,
                None,
                "wal-range-test",
            ))
            .force_path_style(true)
            .build();
        let client = S3Client::from_conf(config);
        client
            .create_bucket()
            .bucket("backups")
            .send()
            .await
            .expect("create bucket");
        Some((container, client))
    }

    #[cfg(feature = "docker-tests")]
    async fn put(client: &S3Client, key: &str, body: &'static [u8]) {
        client
            .put_object()
            .bucket("backups")
            .key(key)
            .body(aws_sdk_s3::primitives::ByteStream::from_static(body))
            .send()
            .await
            .unwrap_or_else(|error| panic!("put {key}: {error}"));
    }

    /// Against a real store, with the other objects a repository holds
    /// around the range (a history file, older and newer segments, another
    /// timeline): only the backup's own segments count.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn the_range_is_checked_against_the_repository() {
        let Some((_container, client)) = rustfs().await else {
            return;
        };
        let prefix = "external_services/postgres/orders/walg/";
        let backup = "base_000000010000000000000005";
        let segment = WAL_SEGMENT_SIZE;
        let sentinel = format!(
            r#"{{"LSN":{},"FinishLSN":{},"CompressedSize":1}}"#,
            5 * segment + 40,
            7 * segment + 100
        );
        client
            .put_object()
            .bucket("backups")
            .key(format!(
                "{prefix}basebackups_005/{backup}_backup_stop_sentinel.json"
            ))
            .body(aws_sdk_s3::primitives::ByteStream::from(
                sentinel.into_bytes(),
            ))
            .send()
            .await
            .expect("put sentinel");
        for name in [
            "00000001.history.lz4",
            "000000010000000000000004.lz4",
            "000000010000000000000005.lz4",
            "000000010000000000000007.lz4",
            "000000010000000000000008.lz4",
            "000000020000000000000006.lz4",
        ] {
            put(&client, &format!("{prefix}wal_005/{name}"), b"wal").await;
        }

        let range = check_wal_range(&client, "backups", prefix, backup)
            .await
            .expect("check the range");
        assert_eq!(range.needed, 3);
        assert_eq!(range.missing, 1);
        assert_eq!(range.missing_named, vec!["000000010000000000000006"]);

        put(
            &client,
            &format!("{prefix}wal_005/000000010000000000000006.lz4"),
            b"wal",
        )
        .await;
        let range = check_wal_range(&client, "backups", prefix, backup)
            .await
            .expect("check the range again");
        assert!(range.is_complete(), "{range:?}");

        let error = check_wal_range(&client, "backups", prefix, "base_000000010000000000000009")
            .await
            .expect_err("no sentinel");
        assert!(matches!(error, WalRangeError::Sentinel { .. }), "{error}");
    }
}
