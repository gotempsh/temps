// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storage trait definition for log chunk backends

use async_trait::async_trait;

use crate::error::LogAggregatorError;

/// Pluggable storage backend for compressed log chunks.
///
/// Implementations must be safe to share across threads and async tasks.
/// Both filesystem and S3 backends implement this trait identically.
#[async_trait]
pub trait LogStorage: Send + Sync + 'static {
    /// Write a compressed chunk to storage at the given key.
    ///
    /// The `data` is already zstd-compressed NDJSON. The implementation stores it as-is.
    /// Returns the number of bytes written (compressed size).
    async fn write_chunk(&self, key: &str, data: &[u8]) -> Result<u64, LogAggregatorError>;

    /// Read a compressed chunk from storage by key.
    ///
    /// Returns the raw zstd-compressed bytes. The caller is responsible for decompression.
    async fn read_chunk(&self, key: &str) -> Result<Vec<u8>, LogAggregatorError>;

    /// Read a byte range from a chunk for partial retrieval.
    ///
    /// Used with line offset indices to decompress only the needed portion.
    /// If `end` is None, reads from `start` to the end of the chunk.
    async fn read_chunk_range(
        &self,
        key: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<Vec<u8>, LogAggregatorError>;

    /// List all chunk keys under a prefix.
    ///
    /// The prefix follows the storage layout: `logs/{project_id}/{service}/{YYYY-MM-DD}/{HH}/`
    async fn list_chunks(&self, prefix: &str) -> Result<Vec<String>, LogAggregatorError>;

    /// Delete a chunk from storage by key.
    ///
    /// Returns Ok(()) even if the key does not exist (idempotent deletion).
    async fn delete_chunk(&self, key: &str) -> Result<(), LogAggregatorError>;

    /// Check if a chunk exists at the given key.
    async fn chunk_exists(&self, key: &str) -> Result<bool, LogAggregatorError>;
}

/// Build the storage key for a **v1** (legacy, single-frame `.ndjson.zst`)
/// log chunk.
///
/// Deployment/application layout:
///   `logs/{project_id}/{env}/{service}/{YYYY-MM-DD}/{HH}/{container_id}-{sequence}.ndjson.zst`
/// Imported/managed external-service layout (when `external_service_id` is set):
///   `logs/external-services/{service_id}/{env}/{service}/{YYYY-MM-DD}/{HH}/{container_id}-{sequence}.ndjson.zst`
///
/// Nothing writes v1 chunks anymore (see [`build_storage_key_v2`], ADR-046
/// §1) — this is retained so the legacy key layout stays documented and
/// tested for existing production objects the v1 read path in
/// [`crate::store::chunk_store::ChunkStore`] still decodes.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn build_storage_key(
    project_id: i32,
    external_service_id: Option<i32>,
    env: &str,
    service: &str,
    date: &chrono::NaiveDate,
    hour: u32,
    container_id: &str,
    sequence: u64,
) -> String {
    let scope = match external_service_id {
        Some(id) => format!("external-services/{id}"),
        None => project_id.to_string(),
    };
    format!(
        "logs/{scope}/{env}/{service}/{date}/{hour:02}/{container_id}-{sequence:06}.ndjson.zst",
        scope = scope,
        env = env,
        service = service,
        date = date.format("%Y-%m-%d"),
        hour = hour,
        container_id = &container_id[..std::cmp::min(12, container_id.len())],
        sequence = sequence,
    )
}

/// Build the storage key for a v2 (ADR-046) log chunk object.
///
/// Layout: `logs/{scope}/{env}/{service}/{YYYY-MM-DD}/{HH}/{container_id[..12]}-{first_ts_nanos}[-{suffix}].zst`,
/// where `scope` follows the same rule as `build_storage_key`. The key is
/// deterministic from `(container_id, first_ts, suffix)`. The writer passes
/// the SHA256 of the encoded generation as suffix, so exact WAL replay re-PUTs
/// identical bytes while different generations sharing a timestamp cannot
/// overwrite each other. The manifest's `ON CONFLICT (storage_key) DO NOTHING`
/// absorbs exact replay. The compactor passes `Some("c")` to distinguish a
/// merged chunk from its inputs.
pub fn build_storage_key_v2(
    project_id: i32,
    external_service_id: Option<i32>,
    env: &str,
    service: &str,
    first_ts: chrono::DateTime<chrono::Utc>,
    container_id: &str,
    suffix: Option<&str>,
) -> String {
    let scope = match external_service_id {
        Some(id) => format!("external-services/{id}"),
        None => project_id.to_string(),
    };
    let date = first_ts.date_naive();
    let hour = first_ts.format("%H").to_string();
    let first_ts_nanos = first_ts
        .timestamp_nanos_opt()
        .unwrap_or_else(|| first_ts.timestamp_millis().saturating_mul(1_000_000));
    let short_container = &container_id[..std::cmp::min(12, container_id.len())];
    let suffix_part = suffix.map(|s| format!("-{s}")).unwrap_or_default();
    format!(
        "logs/{scope}/{env}/{service}/{date}/{hour}/{short_container}-{first_ts_nanos}{suffix_part}.{ext}",
        date = date.format("%Y-%m-%d"),
        ext = crate::chunk::V2_EXTENSION,
    )
}

/// Tag a compaction's merged chunk carries in its key: [`build_storage_key_v2`]
/// with the suffix `c-<manifest id>`.
pub const MERGED_KEY_TAG: &str = "c";

/// The id a chunk keeps for as long as its object exists, read from its
/// storage key: the content hash the writer names an object by, or
/// `c-<manifest id>` for a merged chunk. A row's own id does not last: a
/// chunk adopted again after a restore gets a new one. A key that carries
/// neither (legacy chunks) is its own id.
pub fn chunk_id(key: &str) -> &str {
    let name = key.rsplit('/').next().unwrap_or(key);
    let ext = format!(".{}", crate::chunk::V2_EXTENSION);
    let stem = name.strip_suffix(ext.as_str()).unwrap_or(name);
    let hex =
        |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit());
    let Some((head, last)) = stem.rsplit_once('-') else {
        return key;
    };
    if hex(last, 64) {
        return last;
    }
    if hex(last, 32) && is_merged_chunk_key(key) {
        // The tag and the dash before the id.
        return &stem[head.len() - MERGED_KEY_TAG.len()..];
    }
    key
}

/// Whether `id` ([`chunk_id`]) is a merged chunk's.
pub fn is_merged_chunk_id(id: &str) -> bool {
    id.strip_prefix(MERGED_KEY_TAG)
        .is_some_and(|rest| rest.starts_with('-'))
        || is_merged_chunk_key(id)
}

/// Whether `key` names a compaction's merged chunk (`…-<first ts>-c-<id>.zst`,
/// or a bare `…-<first ts>-c.zst`) rather than a chunk the writer stored,
/// whose suffix is a content hash with no dash in it.
pub fn is_merged_chunk_key(key: &str) -> bool {
    let name = key.rsplit('/').next().unwrap_or(key);
    let ext = format!(".{}", crate::chunk::V2_EXTENSION);
    let Some(stem) = name.strip_suffix(ext.as_str()) else {
        return false;
    };
    // The tag sits right after the first line's timestamp, all digits.
    let tag = format!("-{MERGED_KEY_TAG}");
    let after_first_ts = |head: &str| {
        head.strip_suffix(tag.as_str()).is_some_and(|rest| {
            rest.rsplit_once('-')
                .is_some_and(|(_, ts)| !ts.is_empty() && ts.chars().all(|c| c.is_ascii_digit()))
        })
    };
    if after_first_ts(stem) {
        return true;
    }
    stem.rsplit_once('-').is_some_and(|(head, id)| {
        !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit()) && after_first_ts(head)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn test_build_storage_key() {
        let date = NaiveDate::from_ymd_opt(2026, 2, 25).unwrap();
        let key = build_storage_key(2, None, "3", "web", &date, 14, "abc123def456", 1);
        assert_eq!(
            key,
            "logs/2/3/web/2026-02-25/14/abc123def456-000001.ndjson.zst"
        );
    }

    #[test]
    fn test_build_storage_key_truncates_long_container_id() {
        let date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let key = build_storage_key(5, None, "1", "api", &date, 0, "abcdef123456789extra", 42);
        assert!(key.contains("abcdef123456-000042.ndjson.zst"));
    }

    #[test]
    fn test_build_storage_key_external_service() {
        let date = NaiveDate::from_ymd_opt(2026, 2, 25).unwrap();
        // External-service chunks (project_id sentinel = 0) key under
        // logs/external-services/{id}/… instead of logs/{project_id}/….
        let key = build_storage_key(
            0,
            Some(7),
            "default",
            "postgres",
            &date,
            14,
            "abc123def456",
            1,
        );
        assert_eq!(
            key,
            "logs/external-services/7/default/postgres/2026-02-25/14/abc123def456-000001.ndjson.zst"
        );
    }

    #[test]
    fn test_build_storage_key_v2_deterministic_from_content() {
        let ts: chrono::DateTime<chrono::Utc> = "2026-02-25T14:05:00.123456789Z".parse().unwrap();
        let a = build_storage_key_v2(2, None, "3", "web", ts, "abc123def456xyz", None);
        let b = build_storage_key_v2(2, None, "3", "web", ts, "abc123def456xyz", None);
        assert_eq!(a, b, "same content must yield the same key");
        assert!(a.starts_with("logs/2/3/web/2026-02-25/14/abc123def456-"));
        assert!(a.ends_with(".zst"));
        assert!(!a.ends_with(crate::chunk::V1_SUFFIX));
    }

    #[test]
    fn test_build_storage_key_v2_suffix_disambiguates_compacted_chunks() {
        let ts: chrono::DateTime<chrono::Utc> = "2026-02-25T14:05:00Z".parse().unwrap();
        let plain = build_storage_key_v2(2, None, "3", "web", ts, "abc123def456", None);
        let compacted = build_storage_key_v2(2, None, "3", "web", ts, "abc123def456", Some("c"));
        assert_ne!(plain, compacted);
        assert!(compacted.ends_with("-c.zst"));
    }

    #[test]
    fn merged_chunk_keys_are_told_from_written_ones() {
        let ts: chrono::DateTime<chrono::Utc> = "2026-02-25T14:05:00Z".parse().unwrap();
        let id = uuid::Uuid::new_v4();
        let merged = build_storage_key_v2(
            2,
            None,
            "3",
            "web",
            ts,
            "abc123def456",
            Some(&format!("{MERGED_KEY_TAG}-{}", id.simple())),
        );
        assert!(is_merged_chunk_key(&merged), "{merged}");
        let bare = build_storage_key_v2(2, None, "3", "web", ts, "abc123def456", Some("c"));
        assert!(is_merged_chunk_key(&bare), "{bare}");

        // What the writer stores: a content hash, or no suffix at all, even
        // for a container whose id has `-c-` in it.
        let hash = "c".repeat(64);
        for container in ["abc123def456", "pg-c-1234567", "x-c"] {
            for suffix in [Some(hash.as_str()), Some("cafe"), None] {
                let written = build_storage_key_v2(2, None, "3", "web", ts, container, suffix);
                assert!(!is_merged_chunk_key(&written), "{written}");
            }
        }
        assert!(!is_merged_chunk_key(
            "logs/2/3/web/2026-02-25/14/a-1-c.ndjson.zst"
        ));
    }

    #[test]
    fn test_build_storage_key_v2_external_service() {
        let ts: chrono::DateTime<chrono::Utc> = "2026-02-25T14:05:00Z".parse().unwrap();
        let key = build_storage_key_v2(0, Some(7), "default", "postgres", ts, "abc123def456", None);
        assert!(key.starts_with("logs/external-services/7/default/postgres/2026-02-25/14/"));
    }
}
