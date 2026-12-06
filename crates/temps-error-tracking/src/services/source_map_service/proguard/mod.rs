// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ProGuard and R8 deobfuscation of Android and JVM events (ADR 111, D7).
//!
//! Mappings are uploaded with `sentry-cli upload-proguard` (or the Android
//! Gradle plugin, which runs it), through the chunked `difs/assemble`
//! endpoint or the older `files/dsyms/` one, and stored per project under
//! their ProGuard UUID. An event names the UUIDs of its build in
//! `debug_meta.images` (`"type": "proguard"`); its Java frames and
//! exception types are mapped back to the source before it is stored.
//!
//! Memory: a mapping is loaded once and kept parsed in a cache weighed by
//! its size, at most [`CACHE_BYTES`]; a UUID with no mapping is remembered
//! for a minute, so events of a build without one cost no lookup each. One
//! worker loads mappings at a time.

pub mod mapping;

use std::sync::Arc;
use std::time::Duration;

use moka::future::Cache;
use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Semaphore;
use utoipa::ToSchema;

use super::artifacts::{valid_checksum, ArtifactUploadError, StagedFile};
use super::{SourceMapService, MAX_SOURCE_MAP_BYTES};
use mapping::ProguardMapping;

/// Bytes of parsed mappings kept in memory, at most.
pub const CACHE_BYTES: u64 = 64 * 1024 * 1024;
/// Mappings kept per project; uploading another drops the oldest.
pub const MAX_MAPPINGS_PER_PROJECT: i64 = 100;
/// ProGuard UUIDs of one event that are looked up, at most.
const MAX_IMAGES: usize = 8;
/// Frames a stack may grow to once inlined calls are expanded.
const MAX_FRAMES: usize = 2000;
/// How long an event waits for the loader before it is stored as it came.
const LOAD_WAIT: Duration = Duration::from_secs(10);
/// The console page, relative to the project, that explains the upload.
pub const SETUP_PATH: &str = "errors/setup";

static PROGUARD_WORKERS: Semaphore = Semaphore::const_new(1);

/// Packages that are never obfuscated: their frames are not flagged when a
/// mapping is missing.
const PLATFORM_PACKAGES: [&str; 10] = [
    "java.",
    "javax.",
    "jdk.",
    "sun.",
    "android.",
    "androidx.",
    "dalvik.",
    "com.android.",
    "kotlin.",
    "kotlinx.",
];

/// Parsed mappings and UUIDs known to have none.
pub struct ProguardCache {
    mappings: Cache<(i32, uuid::Uuid), Arc<ProguardMapping>>,
    missing: Cache<(i32, uuid::Uuid), ()>,
}

impl Default for ProguardCache {
    fn default() -> Self {
        Self {
            mappings: Cache::builder()
                .max_capacity(CACHE_BYTES)
                .weigher(|_, mapping: &Arc<ProguardMapping>| {
                    u32::try_from(mapping.size()).unwrap_or(u32::MAX)
                })
                .time_to_idle(Duration::from_secs(3600))
                .build(),
            missing: Cache::builder()
                .max_capacity(10_000)
                .time_to_live(Duration::from_secs(60))
                .build(),
        }
    }
}

/// A stored mapping, in the shape `sentry-cli` reads a debug file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DifInfo {
    pub id: String,
    pub uuid: String,
    pub debug_id: String,
    pub object_name: String,
    pub cpu_name: String,
    pub symbol_type: String,
    pub sha1: String,
    pub size: i64,
    pub data: DifFeatures,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct DifFeatures {
    pub features: Vec<String>,
}

/// The state of one file of a `difs/assemble` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DifAssembly {
    /// `ok`, `not_found` (upload `missingChunks`, then ask again) or `error`.
    pub state: String,
    pub missing_chunks: Vec<String>,
    pub detail: Option<String>,
    pub dif: Option<DifInfo>,
}

impl DifAssembly {
    fn error(detail: String) -> Self {
        Self {
            state: "error".into(),
            missing_chunks: Vec::new(),
            detail: Some(detail),
            dif: None,
        }
    }
}

fn invalid(project_id: i32, reason: &'static str) -> ArtifactUploadError {
    ArtifactUploadError::Invalid { project_id, reason }
}

/// The UUID a client named, if it is one.
pub fn parse_uuid(value: &str) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(value.trim())
        .ok()
        .filter(|id| !id.is_nil())
}

/// Why a mapping could not be used, in words for the uploader.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MappingContentError {
    #[error("the file is empty or larger than 50 MiB")]
    Size,
    #[error("the file is not UTF-8 text")]
    NotText,
    #[error(
        "the file is not a ProGuard or R8 mapping (no `original -> obfuscated:` class line); \
         only ProGuard and R8 mappings are supported, not native debug files"
    )]
    NotAMapping,
}

/// Parse `data` as a mapping, off the async runtime.
async fn parse_mapping(
    project_id: i32,
    data: Vec<u8>,
) -> Result<Result<ProguardMapping, MappingContentError>, ArtifactUploadError> {
    if data.is_empty() || data.len() > MAX_SOURCE_MAP_BYTES {
        return Ok(Err(MappingContentError::Size));
    }
    tokio::task::spawn_blocking(move || {
        let text = String::from_utf8(data).map_err(|_| MappingContentError::NotText)?;
        ProguardMapping::parse(text).ok_or(MappingContentError::NotAMapping)
    })
    .await
    .map_err(|_| ArtifactUploadError::Worker(project_id))
}

impl SourceMapService {
    /// Store a mapping under `uuid`, or the UUID of its content. A mapping
    /// with the same UUID is replaced.
    pub async fn store_proguard_mapping(
        &self,
        project_id: i32,
        uuid: Option<uuid::Uuid>,
        name: &str,
        data: Vec<u8>,
    ) -> Result<Result<DifInfo, MappingContentError>, ArtifactUploadError> {
        let uuid = uuid.unwrap_or_else(|| mapping::mapping_uuid(&data));
        let sha1 = sha1_smol::Sha1::from(&data).digest().to_string();
        let size = data.len() as i64;
        let parsed = match parse_mapping(project_id, data).await? {
            Ok(parsed) => parsed,
            Err(error) => return Ok(Err(error)),
        };
        let name: String = name.chars().take(255).collect();
        let tx = self.db.begin().await?;
        tx.execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT pg_advisory_xact_lock(1897562203,$1)",
            [project_id.into()],
        ))
        .await?;
        let row = tx
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO proguard_mappings (project_id, uuid, name, data, size_bytes, checksum) \
                 VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (project_id, uuid) DO UPDATE SET name = EXCLUDED.name, \
                     data = EXCLUDED.data, size_bytes = EXCLUDED.size_bytes, \
                     checksum = EXCLUDED.checksum, created_at = NOW() \
                 RETURNING id",
                [
                    project_id.into(),
                    uuid.into(),
                    name.into(),
                    parsed.text().as_bytes().to_vec().into(),
                    size.into(),
                    sha1.clone().into(),
                ],
            ))
            .await?
            .ok_or_else(|| invalid(project_id, "the mapping row was not written"))?;
        let id: i64 = row.try_get("", "id")?;
        tx.execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "DELETE FROM proguard_mappings WHERE project_id = $1 AND id NOT IN \
             (SELECT id FROM proguard_mappings WHERE project_id = $1 \
              ORDER BY created_at DESC, id DESC LIMIT $2)",
            [project_id.into(), MAX_MAPPINGS_PER_PROJECT.into()],
        ))
        .await?;
        tx.commit().await?;
        self.proguard.missing.invalidate(&(project_id, uuid)).await;
        self.proguard
            .mappings
            .insert((project_id, uuid), Arc::new(parsed))
            .await;
        tracing::info!(project_id, %uuid, size, "Stored a ProGuard mapping");
        Ok(Ok(DifInfo {
            id: id.to_string(),
            uuid: uuid.to_string(),
            debug_id: uuid.to_string(),
            object_name: "proguard-mapping".into(),
            cpu_name: "any".into(),
            symbol_type: "proguard".into(),
            sha1,
            size,
            data: DifFeatures {
                features: vec!["mapping".into()],
            },
        }))
    }

    /// Assemble a mapping from staged chunks (`difs/assemble`), and store
    /// it. A file whose chunks are not all staged asks for them.
    pub async fn assemble_proguard(
        &self,
        project_id: i32,
        checksum: String,
        name: String,
        debug_id: Option<String>,
        chunks: Vec<String>,
    ) -> Result<DifAssembly, ArtifactUploadError> {
        if !valid_checksum(&checksum)
            || chunks.is_empty()
            || chunks.len() > 7
            || chunks.iter().any(|chunk| !valid_checksum(chunk))
            || name.len() > 1024
        {
            return Err(invalid(
                project_id,
                "invalid file checksum, chunk list or name",
            ));
        }
        let uuid = match debug_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(id) => match parse_uuid(id) {
                Some(uuid) => Some(uuid),
                None => return Ok(DifAssembly::error(format!("'{id}' is not a ProGuard UUID"))),
            },
            None => None,
        };
        let data = match self.staged_file(project_id, &checksum, &chunks).await? {
            StagedFile::Missing(missing_chunks) => {
                return Ok(DifAssembly {
                    state: "not_found".into(),
                    missing_chunks,
                    detail: None,
                    dif: None,
                })
            }
            StagedFile::Ready(data) => data,
        };
        Ok(
            match self
                .store_proguard_mapping(project_id, uuid, &name, data)
                .await?
            {
                Ok(dif) => DifAssembly {
                    state: "ok".into(),
                    missing_chunks: Vec::new(),
                    detail: None,
                    dif: Some(dif),
                },
                Err(error) => DifAssembly::error(format!("{name}: {error}")),
            },
        )
    }

    /// The project's mapping with `uuid`, loaded and parsed once.
    async fn proguard_mapping(
        &self,
        project_id: i32,
        uuid: uuid::Uuid,
    ) -> Option<Arc<ProguardMapping>> {
        let key = (project_id, uuid);
        if let Some(mapping) = self.proguard.mappings.get(&key).await {
            return Some(mapping);
        }
        if self.proguard.missing.contains_key(&key) {
            return None;
        }
        let Ok(Ok(_permit)) = tokio::time::timeout(LOAD_WAIT, PROGUARD_WORKERS.acquire()).await
        else {
            tracing::warn!(project_id, %uuid, "ProGuard mapping loader busy; the event is stored obfuscated");
            return None;
        };
        // Another event may have loaded it while this one waited.
        if let Some(mapping) = self.proguard.mappings.get(&key).await {
            return Some(mapping);
        }
        let row = match self
            .db
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT data FROM proguard_mappings WHERE project_id = $1 AND uuid = $2",
                [project_id.into(), uuid.into()],
            ))
            .await
        {
            Ok(row) => row,
            Err(error) => {
                tracing::warn!(project_id, %uuid, %error, "ProGuard mapping lookup failed");
                return None;
            }
        };
        let Some(data) = row.and_then(|row| row.try_get::<Vec<u8>>("", "data").ok()) else {
            self.proguard.missing.insert(key, ()).await;
            return None;
        };
        match parse_mapping(project_id, data).await {
            Ok(Ok(parsed)) => {
                let parsed = Arc::new(parsed);
                self.proguard.mappings.insert(key, parsed.clone()).await;
                Some(parsed)
            }
            Ok(Err(error)) => {
                tracing::warn!(project_id, %uuid, %error, "Stored ProGuard mapping is unusable");
                self.proguard.missing.insert(key, ()).await;
                None
            }
            Err(error) => {
                tracing::warn!(project_id, %uuid, %error, "ProGuard mapping parse failed");
                None
            }
        }
    }

    /// Deobfuscate the event's Java frames and exception types with the
    /// mappings its `debug_meta` names. When none of them was uploaded,
    /// say so on the frames that would have been mapped. True when an
    /// exception's type or module changed.
    pub(super) async fn symbolicate_proguard(&self, project_id: i32, event: &mut Value) -> bool {
        let uuids = proguard_uuids(event);
        if uuids.is_empty() {
            return false;
        }
        let mut mappings = Vec::new();
        let mut missing = Vec::new();
        for uuid in uuids {
            match self.proguard_mapping(project_id, uuid).await {
                Some(mapping) => mappings.push(mapping),
                None => missing.push(uuid),
            }
        }
        if mappings.is_empty() {
            mark_missing(event, &missing);
            return false;
        }
        deobfuscate_event(event, &mappings)
    }

    /// Deobfuscate a stored crash whose mapping was uploaded after it
    /// arrived: its frames still say the mapping is missing. A crash
    /// stored deobfuscated carries no such note and is left alone, so
    /// nothing is mapped twice. True when it was deobfuscated now.
    pub(super) async fn refresh_stored_proguard(&self, project_id: i32, event: &mut Value) -> bool {
        if !says_mapping_missing(event) {
            return false;
        }
        let mut mappings = Vec::new();
        for uuid in proguard_uuids(event) {
            if let Some(mapping) = self.proguard_mapping(project_id, uuid).await {
                mappings.push(mapping);
            }
        }
        if mappings.is_empty() {
            return false;
        }
        clear_missing(event);
        deobfuscate_event(event, &mappings);
        true
    }
}

/// The reason a frame gives when no mapping it names was uploaded.
const MISSING_MAPPING: &str = "missing_proguard_mapping";

fn is_missing_note(frame: &Value) -> bool {
    frame
        .pointer("/symbolication_error/reason")
        .and_then(Value::as_str)
        == Some(MISSING_MAPPING)
}

/// Whether a frame of the event says its mapping is missing.
fn says_mapping_missing(event: &mut Value) -> bool {
    stacks(event)
        .iter()
        .any(|frames| frames.iter().any(is_missing_note))
}

/// Drop the missing-mapping notes [`mark_missing`] left.
fn clear_missing(event: &mut Value) {
    for frames in stacks(event) {
        for frame in frames.iter_mut() {
            if is_missing_note(frame) {
                if let Some(object) = frame.as_object_mut() {
                    object.remove("symbolication_error");
                }
            }
        }
    }
}

/// The ProGuard UUIDs `debug_meta.images` names.
pub fn proguard_uuids(event: &Value) -> Vec<uuid::Uuid> {
    let mut uuids = Vec::new();
    let Some(images) = event
        .pointer("/debug_meta/images")
        .and_then(Value::as_array)
    else {
        return uuids;
    };
    for image in images.iter().take(100) {
        if image.get("type").and_then(Value::as_str) != Some("proguard") {
            continue;
        }
        let uuid = image
            .get("uuid")
            .or_else(|| image.get("debug_id"))
            .and_then(Value::as_str)
            .and_then(parse_uuid);
        if let Some(uuid) = uuid {
            if !uuids.contains(&uuid) && uuids.len() < MAX_IMAGES {
                uuids.push(uuid);
            }
        }
    }
    uuids
}

fn stacks(event: &mut Value) -> Vec<&mut Vec<Value>> {
    let mut stacks = Vec::new();
    let Some(object) = event.as_object_mut() else {
        return stacks;
    };
    for (key, value) in object.iter_mut() {
        match key.as_str() {
            "exception" | "threads" => {
                if let Some(values) = value.get_mut("values").and_then(Value::as_array_mut) {
                    for value in values.iter_mut().take(1000) {
                        if let Some(frames) = value
                            .get_mut("stacktrace")
                            .and_then(|stack| stack.get_mut("frames"))
                            .and_then(Value::as_array_mut)
                        {
                            stacks.push(frames);
                        }
                    }
                }
            }
            "stacktrace" => {
                if let Some(frames) = value.get_mut("frames").and_then(Value::as_array_mut) {
                    stacks.push(frames);
                }
            }
            _ => {}
        }
    }
    stacks
}

fn is_platform(module: &str) -> bool {
    PLATFORM_PACKAGES
        .iter()
        .any(|package| module.starts_with(package))
}

/// Flag the frames a mapping would have changed: no mapping with these
/// UUIDs was uploaded.
pub fn mark_missing(event: &mut Value, missing: &[uuid::Uuid]) {
    let names = missing
        .iter()
        .map(|uuid| format!("proguard:{uuid}"))
        .collect::<Vec<_>>()
        .join(", ");
    let detail = format!(
        "No ProGuard mapping with UUID {} was uploaded for this project. Upload the build's \
         mapping.txt with `sentry-cli upload-proguard` or the Android Gradle plugin, using a \
         project deployment token; see the project's error tracking setup page.",
        missing
            .iter()
            .map(uuid::Uuid::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    for frames in stacks(event) {
        for frame in frames.iter_mut() {
            let Some(object) = frame.as_object_mut() else {
                continue;
            };
            let obfuscatable = object
                .get("module")
                .and_then(Value::as_str)
                .is_some_and(|module| !is_platform(module));
            if obfuscatable {
                object.insert(
                    "symbolication_error".into(),
                    serde_json::json!({
                        "reason": MISSING_MAPPING,
                        "source_map": names,
                        "detail": detail,
                        "setup_path": SETUP_PATH,
                    }),
                );
            }
        }
    }
}

/// Replace each obfuscated frame with the frames it stands for, outermost
/// first as the protocol orders them.
fn deobfuscate_frames(frames: &mut Vec<Value>, mappings: &[Arc<ProguardMapping>]) {
    let mut out: Vec<Value> = Vec::with_capacity(frames.len());
    for frame in frames.drain(..) {
        if out.len() >= MAX_FRAMES {
            break;
        }
        let Some(object) = frame.as_object() else {
            out.push(frame);
            continue;
        };
        let (Some(module), function) = (
            object.get("module").and_then(Value::as_str),
            object.get("function").and_then(Value::as_str),
        ) else {
            out.push(frame);
            continue;
        };
        let line = object
            .get("lineno")
            .and_then(Value::as_u64)
            .and_then(|line| u32::try_from(line).ok());
        let mut replaced = false;
        for mapping in mappings {
            let originals = function
                .map(|function| mapping.deobfuscate_frame(module, function, line))
                .unwrap_or_default();
            if !originals.is_empty() {
                for original in originals.into_iter().rev() {
                    let mut copy = object.clone();
                    copy.insert("module".into(), Value::String(original.class));
                    copy.insert("function".into(), Value::String(original.method));
                    match original.line {
                        Some(line) => {
                            copy.insert("lineno".into(), Value::from(line));
                        }
                        None => {
                            copy.remove("lineno");
                        }
                    }
                    if let Some(file) = original.file {
                        copy.insert("filename".into(), Value::String(file.clone()));
                        copy.insert("abs_path".into(), Value::String(file));
                    }
                    out.push(Value::Object(copy));
                }
                replaced = true;
                break;
            }
            if let Some(class) = mapping.original_class(module) {
                let mut copy = object.clone();
                copy.insert("module".into(), Value::String(class.to_string()));
                out.push(Value::Object(copy));
                replaced = true;
                break;
            }
        }
        if !replaced {
            out.push(frame);
        }
    }
    out.truncate(MAX_FRAMES);
    *frames = out;
}

/// Deobfuscate every stack and exception type of the event. True when an
/// exception's type or module changed.
pub fn deobfuscate_event(event: &mut Value, mappings: &[Arc<ProguardMapping>]) -> bool {
    for frames in stacks(event) {
        deobfuscate_frames(frames, mappings);
    }
    let mut types_changed = false;
    if let Some(values) = event
        .get_mut("exception")
        .and_then(|exception| exception.get_mut("values"))
        .and_then(Value::as_array_mut)
    {
        for value in values.iter_mut().take(1000) {
            let Some(ty) = value.get("type").and_then(Value::as_str) else {
                continue;
            };
            let full = match value.get("module").and_then(Value::as_str) {
                Some(module) if !module.is_empty() => format!("{module}.{ty}"),
                _ => ty.to_string(),
            };
            let Some(original) = mappings
                .iter()
                .find_map(|mapping| mapping.original_class(&full))
            else {
                continue;
            };
            let (module, ty) = match original.rsplit_once('.') {
                Some((module, ty)) => (Some(module.to_string()), ty.to_string()),
                None => (None, original.to_string()),
            };
            if let Some(object) = value.as_object_mut() {
                object.insert("type".into(), Value::String(ty));
                match module {
                    Some(module) => object.insert("module".into(), Value::String(module)),
                    None => object.remove("module"),
                };
                types_changed = true;
            }
        }
    }
    types_changed
}

#[cfg(test)]
mod tests;
