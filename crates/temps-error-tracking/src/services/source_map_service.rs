// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, FromQueryResult, QueryFilter,
    QueryOrder, QuerySelect, Set,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use temps_core::escape::escape_like;
use temps_entities::{projects, source_files, source_maps};
use thiserror::Error;
use tracing::{debug, warn};

use super::types::CreateErrorEventData;

mod artifacts;
mod build_credentials;
mod debug_ids;
/// Regular, index and Hermes source maps.
pub mod decode;
/// ProGuard and R8 deobfuscation (ADR 111, D7).
pub mod proguard;
mod release_index;
pub use artifacts::{ArtifactAssembly, ArtifactUploadError, ARTIFACT_WORKERS, CHUNK_BYTES};
pub use build_credentials::{BuildCredentialError, ProjectBuildCredential};

/// Maximum accepted size for one source map across HTTP uploads, deployment
/// capture, parsing, and persistence.
pub const MAX_SOURCE_MAP_BYTES: usize = 50 * 1024 * 1024;

fn validate_source_map_size(
    project_id: i32,
    release: &str,
    file_path: &str,
    size_bytes: usize,
) -> Result<(), SourceMapError> {
    if size_bytes > MAX_SOURCE_MAP_BYTES {
        return Err(SourceMapError::TooLarge {
            project_id,
            release: release.to_string(),
            file_path: file_path.to_string(),
            size_bytes,
            limit_bytes: MAX_SOURCE_MAP_BYTES,
        });
    }
    Ok(())
}

#[derive(Error, Debug)]
pub enum SourceMapError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("Source map not found for release '{release}' and file '{file_path}'")]
    NotFound { release: String, file_path: String },

    #[error("Source map parsing error: {0}")]
    ParseError(String),

    #[error("Validation error: {0}")]
    Validation(String),

    #[error(
        "Source map for project {project_id}, release '{release}', file '{file_path}' is {size_bytes} bytes, exceeding the {limit_bytes} byte limit"
    )]
    TooLarge {
        project_id: i32,
        release: String,
        file_path: String,
        size_bytes: usize,
        limit_bytes: usize,
    },
}

/// Response type for listing source maps (without the binary data)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SourceMapInfo {
    pub id: i32,
    pub project_id: i32,
    pub release: String,
    pub file_path: String,
    pub dist: Option<String>,
    pub size_bytes: i64,
    pub checksum: Option<String>,
    pub debug_id: Option<String>,
    pub created_at: chrono::DateTime<Utc>,
}

impl From<source_maps::Model> for SourceMapInfo {
    fn from(model: source_maps::Model) -> Self {
        Self {
            id: model.id,
            project_id: model.project_id,
            release: model.release,
            file_path: model.file_path,
            dist: model.dist,
            size_bytes: model.size_bytes,
            checksum: model.checksum,
            debug_id: model.debug_id,
            created_at: model.created_at,
        }
    }
}

/// Response type for listing uploaded source files (without the content).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SourceFileInfo {
    pub id: i32,
    pub project_id: i32,
    pub release: String,
    pub file_path: String,
    pub size_bytes: i64,
    pub checksum: Option<String>,
    pub created_at: chrono::DateTime<Utc>,
}

impl From<source_files::Model> for SourceFileInfo {
    fn from(model: source_files::Model) -> Self {
        Self {
            id: model.id,
            project_id: model.project_id,
            release: model.release,
            file_path: model.file_path,
            size_bytes: model.size_bytes,
            checksum: model.checksum,
            created_at: model.created_at,
        }
    }
}

/// Service for managing source maps and symbolicating stack traces
pub struct SourceMapService {
    db: Arc<DatabaseConnection>,
    /// Parsed ProGuard mappings.
    proguard: Arc<proguard::ProguardCache>,
    /// The source map paths of each release, read once per release.
    release_index: release_index::ReleaseMapIndex,
}

impl SourceMapService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            proguard: Arc::default(),
            release_index: release_index::ReleaseMapIndex::default(),
        }
    }

    /// Upload a source map for a specific release and file path.
    /// If a source map already exists for the same (project, release, file_path), it is replaced.
    pub async fn upload(
        &self,
        project_id: i32,
        release: &str,
        file_path: &str,
        source_map_data: Vec<u8>,
        dist: Option<String>,
    ) -> Result<SourceMapInfo, SourceMapError> {
        if release.is_empty() {
            return Err(SourceMapError::Validation(
                "Release version cannot be empty".to_string(),
            ));
        }
        if file_path.is_empty() {
            return Err(SourceMapError::Validation(
                "File path cannot be empty".to_string(),
            ));
        }
        if source_map_data.is_empty() {
            return Err(SourceMapError::Validation(
                "Source map data cannot be empty".to_string(),
            ));
        }
        validate_source_map_size(project_id, release, file_path, source_map_data.len())?;

        // Validate that the data is a valid source map
        decode::decode_source_map(&source_map_data).map_err(|e| {
            SourceMapError::ParseError(format!("Invalid source map for {file_path}: {e}"))
        })?;

        let size_bytes = source_map_data.len() as i64;
        let checksum = {
            let mut hasher = Sha256::new();
            hasher.update(&source_map_data);
            hex::encode(hasher.finalize())
        };

        let normalized_path = normalize_file_path(file_path);

        // Upsert: delete existing if present, then insert
        let existing = source_maps::Entity::find()
            .filter(source_maps::Column::ProjectId.eq(project_id))
            .filter(source_maps::Column::Release.eq(release))
            .filter(source_maps::Column::FilePath.eq(&normalized_path))
            .one(self.db.as_ref())
            .await?;

        if let Some(existing) = existing {
            source_maps::Entity::delete_by_id(existing.id)
                .exec(self.db.as_ref())
                .await?;
            debug!(
                "Replaced existing source map for release='{}' file='{}'",
                release, normalized_path
            );
        }

        let new_map = source_maps::ActiveModel {
            project_id: Set(project_id),
            release: Set(release.to_string()),
            file_path: Set(normalized_path),
            source_map_data: Set(source_map_data),
            dist: Set(dist),
            size_bytes: Set(size_bytes),
            checksum: Set(Some(checksum)),
            created_at: Set(Utc::now()),
            ..Default::default()
        };

        let model = new_map.insert(self.db.as_ref()).await?;
        self.release_index.forget(project_id, release).await;
        Ok(SourceMapInfo::from(model))
    }

    /// List all source maps for a project release.
    /// Only fetches metadata columns — excludes the large `source_map_data` blob.
    pub async fn list_for_release(
        &self,
        project_id: i32,
        release: &str,
    ) -> Result<Vec<SourceMapInfo>, SourceMapError> {
        #[derive(FromQueryResult)]
        struct SourceMapMetadata {
            id: i32,
            project_id: i32,
            release: String,
            file_path: String,
            dist: Option<String>,
            size_bytes: i64,
            checksum: Option<String>,
            debug_id: Option<String>,
            created_at: chrono::DateTime<Utc>,
        }

        let maps = source_maps::Entity::find()
            .filter(source_maps::Column::ProjectId.eq(project_id))
            .filter(source_maps::Column::Release.eq(release))
            .order_by_asc(source_maps::Column::FilePath)
            .select_only()
            .column(source_maps::Column::Id)
            .column(source_maps::Column::ProjectId)
            .column(source_maps::Column::Release)
            .column(source_maps::Column::FilePath)
            .column(source_maps::Column::Dist)
            .column(source_maps::Column::SizeBytes)
            .column(source_maps::Column::Checksum)
            .column(source_maps::Column::DebugId)
            .column(source_maps::Column::CreatedAt)
            .into_model::<SourceMapMetadata>()
            .all(self.db.as_ref())
            .await?;

        Ok(maps
            .into_iter()
            .map(|m| SourceMapInfo {
                id: m.id,
                project_id: m.project_id,
                release: m.release,
                file_path: m.file_path,
                dist: m.dist,
                size_bytes: m.size_bytes,
                checksum: m.checksum,
                debug_id: m.debug_id,
                created_at: m.created_at,
            })
            .collect())
    }

    /// List all releases that have source maps for a project
    pub async fn list_releases(&self, project_id: i32) -> Result<Vec<String>, SourceMapError> {
        use sea_orm::{sea_query::Expr, FromQueryResult, QuerySelect};

        #[derive(Debug, FromQueryResult)]
        struct ReleaseRow {
            release: String,
        }

        let releases = source_maps::Entity::find()
            .filter(source_maps::Column::ProjectId.eq(project_id))
            .select_only()
            .column(source_maps::Column::Release)
            .group_by(source_maps::Column::Release)
            .order_by_desc(Expr::col(source_maps::Column::CreatedAt).max())
            .into_model::<ReleaseRow>()
            .all(self.db.as_ref())
            .await?;

        Ok(releases.into_iter().map(|r| r.release).collect())
    }

    /// Delete all source maps for a specific release
    pub async fn delete_release(
        &self,
        project_id: i32,
        release: &str,
    ) -> Result<u64, SourceMapError> {
        let result = source_maps::Entity::delete_many()
            .filter(source_maps::Column::ProjectId.eq(project_id))
            .filter(source_maps::Column::Release.eq(release))
            .exec(self.db.as_ref())
            .await?;
        self.release_index.forget(project_id, release).await;

        debug!(
            "Deleted {} source maps for project_id={} release='{}'",
            result.rows_affected, project_id, release
        );

        Ok(result.rows_affected)
    }

    /// Delete source maps for releases that are no longer tied to any active deployment.
    ///
    /// An "active" release is one whose commit SHA matches the `commit_sha` of any
    /// deployment currently pointed to by an environment's `current_deployment_id`.
    /// All other source maps for the given project are deleted.
    ///
    /// Returns the number of source map rows deleted.
    pub async fn delete_stale_source_maps(&self, project_id: i32) -> Result<u64, SourceMapError> {
        use temps_entities::{deployments, environments};

        // Step 1: Find all environment current_deployment_ids for this project
        let active_environments = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .filter(environments::Column::CurrentDeploymentId.is_not_null())
            .all(self.db.as_ref())
            .await?;

        let active_deployment_ids: Vec<i32> = active_environments
            .iter()
            .filter_map(|env| env.current_deployment_id)
            .collect();

        if active_deployment_ids.is_empty() {
            debug!(
                "No active deployments found for project {} — skipping source map cleanup",
                project_id
            );
            return Ok(0);
        }

        // Step 2: Get the releases (commit SHAs) for those active deployments
        let active_deployments = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(active_deployment_ids))
            .all(self.db.as_ref())
            .await?;

        let keep_releases: Vec<String> = active_deployments
            .into_iter()
            .map(|d| d.commit_sha.unwrap_or_else(|| format!("deploy-{}", d.id)))
            .collect();

        if keep_releases.is_empty() {
            return Ok(0);
        }

        // Step 3: Delete source maps whose release is NOT in the active set
        let result = source_maps::Entity::delete_many()
            .filter(source_maps::Column::ProjectId.eq(project_id))
            .filter(source_maps::Column::Release.is_not_in(keep_releases.clone()))
            .filter(source_maps::Column::DebugId.is_null())
            .exec(self.db.as_ref())
            .await?;

        if result.rows_affected > 0 {
            self.release_index.forget_all();
            debug!(
                "Cleaned up {} stale source map(s) for project {} (keeping releases: {:?})",
                result.rows_affected, project_id, keep_releases
            );
        }

        Ok(result.rows_affected)
    }

    /// Delete a specific source map by ID
    pub async fn delete_by_id(
        &self,
        project_id: i32,
        source_map_id: i32,
    ) -> Result<(), SourceMapError> {
        let map = source_maps::Entity::find_by_id(source_map_id)
            .filter(source_maps::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| SourceMapError::NotFound {
                release: "unknown".to_string(),
                file_path: format!("id={}", source_map_id),
            })?;

        source_maps::Entity::delete_by_id(map.id)
            .exec(self.db.as_ref())
            .await?;
        self.release_index.forget(project_id, &map.release).await;

        Ok(())
    }

    /// Symbolicate stack frames in an error event using stored source maps.
    ///
    /// Looks up source maps by the event's release version, then resolves each
    /// stack frame from minified to original coordinates.
    ///
    /// Modifies the error data in-place, adding original file/line/col/function
    /// information to each frame.
    pub async fn symbolicate_error_event(
        &self,
        error_data: &mut CreateErrorEventData,
    ) -> Result<(), SourceMapError> {
        if let Some(raw) = &mut error_data.raw_sentry_event {
            self.symbolicate_debug_ids(error_data.project_id, raw).await;
            let types_changed = self.symbolicate_proguard(error_data.project_id, raw).await;
            if let Some(values) = raw
                .pointer("/exception/values")
                .and_then(serde_json::Value::as_array)
            {
                for (exception, value) in error_data.exceptions.iter_mut().zip(values) {
                    if let Some(stack) = value.get("stacktrace") {
                        exception.stack_trace = Some(stack.clone());
                    }
                    // A deobfuscated exception shows its class from the
                    // source. Its group was chosen before, from the event
                    // as sent, so it does not change.
                    if types_changed {
                        if let Some(ty) = value.get("type").and_then(serde_json::Value::as_str) {
                            exception.exception_type = ty.to_string();
                        }
                        exception.module = value
                            .get("module")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string);
                    }
                }
                if types_changed {
                    if let Some(last) = error_data.exceptions.last() {
                        error_data.exception_type = Some(last.exception_type.clone());
                    }
                }
            }
            if let Some(stack) = raw.get("stacktrace") {
                error_data.stack_trace = Some(stack.clone());
            } else if let Some(stack) = error_data
                .exceptions
                .last()
                .and_then(|exception| exception.stack_trace.clone())
            {
                error_data.stack_trace = Some(stack);
            }
        }
        let release = match &error_data.release_version {
            Some(r) if !r.is_empty() => r.clone(),
            _ => {
                debug!(
                    "Skipping symbolication for project {}: no release version",
                    error_data.project_id
                );
                return Ok(());
            }
        };

        // Native source-context resolution (Go/Rust/etc.) is opt-in per project.
        // Resolved once here so we don't query the flag per frame.
        let native_enabled = self.source_context_enabled(error_data.project_id).await;

        debug!(
            "Attempting symbolication for project {} release '{}' (native source context: {})",
            error_data.project_id, release, native_enabled
        );

        // Process each exception's stack trace
        let num_exceptions = error_data.exceptions.len();
        for (i, exception) in error_data.exceptions.iter_mut().enumerate() {
            if let Some(stack_trace) = &mut exception.stack_trace {
                debug!(
                    "Symbolicating exception {}/{} stack trace (type: {})",
                    i + 1,
                    num_exceptions,
                    exception.exception_type
                );
                self.symbolicate_stack_trace(
                    error_data.project_id,
                    &release,
                    stack_trace,
                    native_enabled,
                )
                .await;
            }
        }

        // Process legacy stack_trace field
        if let Some(stack_trace) = &mut error_data.stack_trace {
            debug!("Symbolicating legacy stack_trace field");
            self.symbolicate_stack_trace(
                error_data.project_id,
                &release,
                stack_trace,
                native_enabled,
            )
            .await;
        }

        Ok(())
    }

    /// The exception type a stored crash has once the ProGuard mappings
    /// uploaded since it arrived are applied, or `None` when they change
    /// nothing. Leaves `data` as it is.
    pub async fn proguard_exception_type(
        &self,
        project_id: i32,
        data: &serde_json::Value,
    ) -> Option<String> {
        let mut event = data.get("sentry")?.clone();
        if !self.refresh_stored_proguard(project_id, &mut event).await {
            return None;
        }
        event
            .pointer("/exception/values")
            .and_then(serde_json::Value::as_array)
            .and_then(|exceptions| exceptions.last())
            .and_then(|exception| exception.get("type"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    /// Symbolicate stack traces in a raw stored event (JSONB `data` column) on the fly.
    ///
    /// This is used at read time to symbolicate events that were stored before
    /// symbolication was implemented, or when ingestion-time symbolication missed them.
    ///
    /// The data structure is: `{ "sentry": { "release": "...", "exception": { "values": [{ "stacktrace": { "frames": [...] } }] } } }`
    ///
    /// Frames already marked with `"symbolicated": true` are skipped.
    ///
    /// A crash stored before its ProGuard mapping was uploaded is
    /// deobfuscated here: `stack_trace` and `exception_type` are set to
    /// what the mapping says.
    pub async fn symbolicate_stored_event(&self, project_id: i32, data: &mut serde_json::Value) {
        let mut deobfuscated = false;
        if let Some(event) = data.get_mut("sentry") {
            self.symbolicate_debug_ids(project_id, event).await;
            deobfuscated = self.refresh_stored_proguard(project_id, event).await;
        }
        let debug_frames = data
            .get("sentry")
            .and_then(|event| {
                event
                    .pointer("/exception/values")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|exceptions| exceptions.last())
                    .and_then(|exception| exception.pointer("/stacktrace/frames"))
                    .or_else(|| event.pointer("/stacktrace/frames"))
            })
            .filter(|frames| {
                deobfuscated
                    || frames.as_array().is_some_and(|frames| {
                        frames.iter().any(|frame| {
                            frame.get("debug_id").is_some()
                                && frame
                                    .get("symbolicated")
                                    .and_then(serde_json::Value::as_bool)
                                    == Some(true)
                        })
                    })
            })
            .cloned();
        if let Some(frames) = debug_frames {
            data["stack_trace"] = frames;
        }
        if deobfuscated {
            let exception_type = data
                .pointer("/sentry/exception/values")
                .and_then(serde_json::Value::as_array)
                .and_then(|exceptions| exceptions.last())
                .and_then(|exception| exception.get("type"))
                .cloned();
            if let Some(exception_type) = exception_type {
                data["exception_type"] = exception_type;
            }
        }
        // Extract the release from the sentry data
        let release = match data
            .get("sentry")
            .and_then(|s| s.get("release"))
            .and_then(|r| r.as_str())
        {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => return, // No release, can't symbolicate
        };

        // Native source-context resolution is opt-in per project.
        let native_enabled = self.source_context_enabled(project_id).await;

        // Get mutable reference to the exception values array
        let exceptions = match data
            .get_mut("sentry")
            .and_then(|s| s.get_mut("exception"))
            .and_then(|e| e.get_mut("values"))
            .and_then(|v| v.as_array_mut())
        {
            Some(excs) => excs,
            None => return,
        };

        let mut any_symbolicated = false;
        for exception in exceptions.iter_mut() {
            let stacktrace = match exception.get_mut("stacktrace") {
                Some(st) => st,
                None => continue,
            };

            let frames = match stacktrace.get_mut("frames").and_then(|f| f.as_array_mut()) {
                Some(f) => f,
                None => continue,
            };

            // Check if any frame needs symbolication
            let needs_symbolication = frames.iter().any(|f| {
                !f.get("symbolicated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    && f.get("lineno").is_some()
            });

            if !needs_symbolication {
                continue;
            }

            for frame in frames.iter_mut() {
                let obj = match frame.as_object_mut() {
                    Some(o) => o,
                    None => continue,
                };

                // An exact Debug ID cannot fall back to another release build.
                if obj.contains_key("debug_id") {
                    continue;
                }
                // Skip already-symbolicated frames
                if obj
                    .get("symbolicated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    continue;
                }

                // Prefer abs_path over filename for source map lookup
                let abs_path = obj.get("abs_path").and_then(|v| v.as_str());
                let raw_filename = obj.get("filename").and_then(|v| v.as_str());
                let filename = match abs_path.or(raw_filename) {
                    Some(f) => f.to_string(),
                    None => continue,
                };

                let lineno = match obj.get("lineno").and_then(|v| v.as_u64()) {
                    Some(l) => l as u32,
                    None => continue,
                };

                let colno = obj.get("colno").and_then(|v| v.as_u64()).unwrap_or(0) as u32;

                let lookup = self
                    .resolve_frame(project_id, &release, &filename, lineno, colno)
                    .await;
                if let FrameLookup::Resolved(resolved) = lookup {
                    apply_resolved_to_json(obj, resolved, &filename);
                    any_symbolicated = true;
                } else if let FrameLookup::Unusable { source_map, error } = lookup {
                    record_unusable_map(obj, &source_map, &error);
                } else if native_enabled && !obj.contains_key("context_line") {
                    // Native frame: filename+lineno are already original; just
                    // attach the source code lines from an uploaded source file.
                    if let Some(resolved) = self
                        .resolve_native_frame(project_id, &release, &filename, lineno)
                        .await
                    {
                        apply_native_context_to_json(obj, resolved);
                        any_symbolicated = true;
                    }
                }
            }
        }

        if any_symbolicated {
            debug!(
                "On-the-fly symbolication resolved frames for project {} release '{}'",
                project_id, release
            );
        }
    }

    /// Symbolicate a single stack trace JSON value in-place.
    ///
    /// The stack trace format is either:
    /// - `{ "frames": [...] }` (Sentry format)
    /// - `[...]` (plain array of frames)
    async fn symbolicate_stack_trace(
        &self,
        project_id: i32,
        release: &str,
        stack_trace: &mut serde_json::Value,
        native_enabled: bool,
    ) {
        let frames = match stack_trace {
            serde_json::Value::Object(obj) => obj.get_mut("frames"),
            serde_json::Value::Array(_) => Some(stack_trace),
            _ => None,
        };

        let frames = match frames {
            Some(serde_json::Value::Array(f)) => f,
            _ => return,
        };

        for frame in frames.iter_mut() {
            let obj = match frame.as_object_mut() {
                Some(o) => o,
                None => continue,
            };

            if obj.contains_key("debug_id")
                || obj.get("symbolicated").and_then(serde_json::Value::as_bool) == Some(true)
            {
                continue;
            }

            // Prefer abs_path (full URL/path) over filename (basename) for source map lookup.
            // Server-side Sentry sends filename="route.js" but abs_path="app:///path/to/.next/server/app/api/route.js"
            // The abs_path is essential for matching against stored source map paths.
            let abs_path = obj.get("abs_path").and_then(|v| v.as_str());
            let raw_filename = obj.get("filename").and_then(|v| v.as_str());
            let filename = match abs_path.or(raw_filename) {
                Some(f) => f.to_string(),
                None => continue,
            };

            debug!(
                "Frame lookup: filename={:?} abs_path={:?} → using '{}'",
                raw_filename, abs_path, filename
            );

            let lineno = match obj.get("lineno").and_then(|v| v.as_u64()) {
                Some(l) => l as u32,
                None => continue,
            };

            let colno = obj.get("colno").and_then(|v| v.as_u64()).unwrap_or(0) as u32;

            // Try to find and apply source map for this frame
            let lookup = self
                .resolve_frame(project_id, release, &filename, lineno, colno)
                .await;
            if let FrameLookup::Resolved(resolved) = lookup {
                apply_resolved_to_json(obj, resolved, &filename);
            } else if let FrameLookup::Unusable { source_map, error } = lookup {
                record_unusable_map(obj, &source_map, &error);
            } else if native_enabled {
                // Native frame (Go/Rust/etc.): filename+lineno are already the
                // original coordinates, so there is nothing to un-minify — we
                // only attach the source code lines from an uploaded source file.
                if let Some(resolved) = self
                    .resolve_native_frame(project_id, release, &filename, lineno)
                    .await
                {
                    apply_native_context_to_json(obj, resolved);
                }
            }
        }
    }

    /// Try to resolve a single frame using stored source maps.
    /// Returns None if no source map is found or resolution fails.
    async fn resolve_frame(
        &self,
        project_id: i32,
        release: &str,
        filename: &str,
        lineno: u32,
        colno: u32,
    ) -> FrameLookup {
        // The release's maps are listed once and matched here; a release
        // without any, most of them, costs nothing per frame.
        let paths = self
            .release_index
            .paths(self.db.as_ref(), project_id, release)
            .await;
        if paths.is_empty() {
            return FrameLookup::NotFound;
        }
        // Try multiple path normalizations to find a matching source map
        let candidates = generate_lookup_paths(filename);
        // A map that matched but could not be used, reported when no other
        // candidate resolves the frame.
        let mut unusable = None;

        debug!(
            "resolve_frame: project={} release='{}' filename='{}' candidates={:?}",
            project_id, release, filename, candidates
        );

        // Phase 1: Exact match against candidate paths
        for candidate in &candidates {
            let Some(path) = release_index::exact(&paths, candidate) else {
                continue;
            };
            match self.try_source_map(path.id, filename, lineno, colno).await {
                FrameLookup::Resolved(resolved) => {
                    debug!(
                        "resolve_frame: MATCHED candidate '{}' → {}:{}:{}",
                        candidate, resolved.file, resolved.line, resolved.column
                    );
                    return FrameLookup::Resolved(resolved);
                }
                found @ FrameLookup::Unusable { .. } => {
                    unusable.get_or_insert(found);
                }
                FrameLookup::NotFound => {}
            }
        }

        // Phase 2: Suffix-based match as fallback (handles bare filenames like "route.js")
        // Only attempt if the filename looks like a bare basename (no path separators, no scheme)
        if !filename.contains('/') && !filename.contains("://") {
            if let Some(path) = release_index::by_basename(&paths, filename) {
                debug!("resolve_frame: suffix match found: '{}'", path.file_path);
                match self.try_source_map(path.id, filename, lineno, colno).await {
                    FrameLookup::NotFound => {}
                    found => return found,
                }
            }
        }

        debug!(
            "resolve_frame: NO match found for '{}' in release '{}'",
            filename, release
        );
        unusable.unwrap_or(FrameLookup::NotFound)
    }

    /// Load the source map `id` and apply it to the frame.
    async fn try_source_map(
        &self,
        id: i32,
        original_filename: &str,
        lineno: u32,
        colno: u32,
    ) -> FrameLookup {
        let source_map = source_maps::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await
            .ok()
            .flatten();
        match source_map {
            Some(map) => self.apply_source_map(&map, original_filename, lineno, colno),
            None => FrameLookup::NotFound,
        }
    }

    /// Parse a source map and resolve coordinates, extracting source context if available.
    fn apply_source_map(
        &self,
        map: &source_maps::Model,
        original_filename: &str,
        lineno: u32,
        colno: u32,
    ) -> FrameLookup {
        match decode::decode_source_map(&map.source_map_data) {
            Ok(sm) => {
                // Source maps use 0-indexed lines and columns,
                // but Sentry uses 1-indexed lines and 0-indexed columns
                let line = if lineno > 0 { lineno - 1 } else { 0 };

                if let Some(token) = decode::token_on_line(&sm, line, colno) {
                    let file = token.get_source().unwrap_or(original_filename).to_string();
                    let resolved_line = token.get_src_line() + 1; // Back to 1-indexed
                    let resolved_col = token.get_src_col();
                    let function = token.get_name().map(|s| s.to_string());

                    // Extract source context from sourcesContent if available
                    let (context_line, pre_context, post_context) =
                        if let Some(source_content) = sm.get_source_contents(token.get_src_id()) {
                            extract_source_context(source_content, resolved_line)
                        } else {
                            (None, vec![], vec![])
                        };

                    return FrameLookup::Resolved(ResolvedFrame {
                        file,
                        line: resolved_line,
                        column: resolved_col,
                        function,
                        context_line,
                        pre_context,
                        post_context,
                    });
                }
                FrameLookup::NotFound
            }
            Err(error) => {
                warn!(
                    "Failed to parse source map for file '{}' release '{}': {}",
                    map.file_path, map.release, error
                );
                FrameLookup::Unusable {
                    source_map: map.file_path.clone(),
                    error,
                }
            }
        }
    }

    // ---------------------------------------------------------------------
    // Native source files (Go/Rust/etc.) — raw source stored per release so
    // native stack frames (which already carry original filename+lineno) can
    // be given source context. Reuses the same (project, release, file_path)
    // keying, candidate generation, and `extract_source_context` slicing as
    // the source-map path; the only difference is there is no token lookup.
    // ---------------------------------------------------------------------

    /// Whether native source-context resolution is enabled for this project.
    /// Off by default; a single query per event keeps this off the per-frame path.
    pub async fn source_context_enabled(&self, project_id: i32) -> bool {
        let read = async {
            match projects::Entity::find_by_id(project_id)
                .select_only()
                .column(projects::Column::ErrorSourceContextEnabled)
                .into_tuple::<bool>()
                .one(self.db.as_ref())
                .await
            {
                Ok(enabled) => Some(enabled.unwrap_or(false)),
                Err(e) => {
                    warn!(
                        "Failed to read error_source_context_enabled for project {}: {}",
                        project_id, e
                    );
                    None
                }
            }
        };
        self.release_index
            .source_context_enabled(project_id, read)
            .await
    }

    /// Upload a raw source file for a release. Upserts on (project, release, file_path).
    pub async fn upload_source_file(
        &self,
        project_id: i32,
        release: &str,
        file_path: &str,
        content: Vec<u8>,
    ) -> Result<SourceFileInfo, SourceMapError> {
        if release.is_empty() {
            return Err(SourceMapError::Validation(
                "Release version cannot be empty".to_string(),
            ));
        }
        if file_path.is_empty() {
            return Err(SourceMapError::Validation(
                "File path cannot be empty".to_string(),
            ));
        }
        if content.is_empty() {
            return Err(SourceMapError::Validation(
                "Source file content cannot be empty".to_string(),
            ));
        }
        // Reject `..` traversal components so the stored key can't be a
        // confusing path like `~/../../etc/passwd`. Not a host-fs read (all
        // content comes from the DB), but keeps stored keys, audit logs, and
        // the UI honest.
        if has_parent_dir_component(file_path) {
            return Err(SourceMapError::Validation(format!(
                "File path must not contain '..' path components: {file_path}"
            )));
        }

        let size_bytes = content.len() as i64;
        let checksum = {
            let mut hasher = Sha256::new();
            hasher.update(&content);
            hex::encode(hasher.finalize())
        };

        let normalized_path = normalize_file_path(file_path);

        // Upsert: delete existing if present, then insert.
        let existing = source_files::Entity::find()
            .filter(source_files::Column::ProjectId.eq(project_id))
            .filter(source_files::Column::Release.eq(release))
            .filter(source_files::Column::FilePath.eq(&normalized_path))
            .one(self.db.as_ref())
            .await?;

        if let Some(existing) = existing {
            source_files::Entity::delete_by_id(existing.id)
                .exec(self.db.as_ref())
                .await?;
        }

        let new_file = source_files::ActiveModel {
            project_id: Set(project_id),
            release: Set(release.to_string()),
            file_path: Set(normalized_path),
            content: Set(content),
            size_bytes: Set(size_bytes),
            checksum: Set(Some(checksum)),
            created_at: Set(Utc::now()),
            ..Default::default()
        };

        let model = new_file.insert(self.db.as_ref()).await?;
        Ok(SourceFileInfo::from(model))
    }

    /// List uploaded source files for a release (metadata only, no content).
    pub async fn list_source_files(
        &self,
        project_id: i32,
        release: &str,
    ) -> Result<Vec<SourceFileInfo>, SourceMapError> {
        // Project only metadata columns — never load the (up to 2 MiB) `content`
        // blob into memory just to build a listing.
        #[derive(FromQueryResult)]
        struct SourceFileMetadata {
            id: i32,
            project_id: i32,
            release: String,
            file_path: String,
            size_bytes: i64,
            checksum: Option<String>,
            created_at: chrono::DateTime<Utc>,
        }

        let files = source_files::Entity::find()
            .filter(source_files::Column::ProjectId.eq(project_id))
            .filter(source_files::Column::Release.eq(release))
            .order_by_asc(source_files::Column::FilePath)
            .select_only()
            .column(source_files::Column::Id)
            .column(source_files::Column::ProjectId)
            .column(source_files::Column::Release)
            .column(source_files::Column::FilePath)
            .column(source_files::Column::SizeBytes)
            .column(source_files::Column::Checksum)
            .column(source_files::Column::CreatedAt)
            .into_model::<SourceFileMetadata>()
            .all(self.db.as_ref())
            .await?;

        Ok(files
            .into_iter()
            .map(|m| SourceFileInfo {
                id: m.id,
                project_id: m.project_id,
                release: m.release,
                file_path: m.file_path,
                size_bytes: m.size_bytes,
                checksum: m.checksum,
                created_at: m.created_at,
            })
            .collect())
    }

    /// Delete every uploaded source file for a release. Returns the count removed.
    pub async fn delete_source_files_for_release(
        &self,
        project_id: i32,
        release: &str,
    ) -> Result<u64, SourceMapError> {
        let res = source_files::Entity::delete_many()
            .filter(source_files::Column::ProjectId.eq(project_id))
            .filter(source_files::Column::Release.eq(release))
            .exec(self.db.as_ref())
            .await?;
        Ok(res.rows_affected)
    }

    /// Delete source files for releases no longer tied to an active deployment,
    /// so uploaded source doesn't accumulate unbounded. Mirrors
    /// [`Self::delete_stale_source_maps`] (same keep-set of active-deployment
    /// releases). Returns the count removed.
    pub async fn delete_stale_source_files(&self, project_id: i32) -> Result<u64, SourceMapError> {
        use temps_entities::{deployments, environments};

        let active_environments = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .filter(environments::Column::CurrentDeploymentId.is_not_null())
            .all(self.db.as_ref())
            .await?;

        let active_deployment_ids: Vec<i32> = active_environments
            .iter()
            .filter_map(|env| env.current_deployment_id)
            .collect();

        if active_deployment_ids.is_empty() {
            debug!(
                "No active deployments for project {} — skipping source file cleanup",
                project_id
            );
            return Ok(0);
        }

        let active_deployments = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(active_deployment_ids))
            .all(self.db.as_ref())
            .await?;

        let keep_releases: Vec<String> = active_deployments
            .into_iter()
            .map(|d| d.commit_sha.unwrap_or_else(|| format!("deploy-{}", d.id)))
            .collect();

        if keep_releases.is_empty() {
            return Ok(0);
        }

        let result = source_files::Entity::delete_many()
            .filter(source_files::Column::ProjectId.eq(project_id))
            .filter(source_files::Column::Release.is_not_in(keep_releases.clone()))
            .exec(self.db.as_ref())
            .await?;

        if result.rows_affected > 0 {
            debug!(
                "Cleaned up {} stale source file(s) for project {} (keeping releases: {:?})",
                result.rows_affected, project_id, keep_releases
            );
        }

        Ok(result.rows_affected)
    }

    /// Resolve source context for a native frame from an uploaded source file.
    /// Native frames already carry original coordinates, so this only fetches
    /// the source text and slices `CONTEXT_LINES` around `lineno`.
    async fn resolve_native_frame(
        &self,
        project_id: i32,
        release: &str,
        filename: &str,
        lineno: u32,
    ) -> Option<ResolvedFrame> {
        let candidates = generate_lookup_paths(filename);

        // Phase 1: exact match against candidate paths.
        for candidate in &candidates {
            let file = source_files::Entity::find()
                .filter(source_files::Column::ProjectId.eq(project_id))
                .filter(source_files::Column::Release.eq(release))
                .filter(source_files::Column::FilePath.eq(candidate))
                .one(self.db.as_ref())
                .await
                .ok()
                .flatten();
            if let Some(file) = file {
                if let Some(resolved) = build_native_resolved(&file.content, filename, lineno) {
                    return Some(resolved);
                }
            }
        }

        // Phase 2: trailing-suffix match. Native build paths often carry a
        // build-dir prefix the uploaded (module-relative) path lacks — e.g. a
        // non-`-trimpath` Go binary reports "/src/internal/gateway/mw.go" for a
        // file stored "~/internal/gateway/mw.go". Try progressively shorter
        // trailing suffixes, longest (most specific) first, so we prefer the
        // least-ambiguous match and only fall back to the bare basename last.
        for suffix in native_suffix_candidates(filename) {
            let pattern = format!("%/{}", escape_like(&suffix));
            let file = source_files::Entity::find()
                .filter(source_files::Column::ProjectId.eq(project_id))
                .filter(source_files::Column::Release.eq(release))
                .filter(source_files::Column::FilePath.like(&pattern))
                .one(self.db.as_ref())
                .await
                .ok()
                .flatten();
            if let Some(file) = file {
                return build_native_resolved(&file.content, filename, lineno);
            }
        }

        None
    }
}

/// Trailing-suffix candidates to try for a native frame path, most specific
/// first.
///
/// Native build paths often carry a build-dir prefix the uploaded
/// (module-relative) path lacks — a non-`-trimpath` Go binary reports
/// `/src/internal/gateway/mw.go` for a file stored `~/internal/gateway/mw.go`
/// — so we try progressively shorter trailing suffixes and prefer the
/// least-ambiguous match, falling back to the bare basename last.
///
/// The number of candidates is capped. `filename` comes verbatim off a
/// submitted Sentry event and the ingest route is public (DSNs are
/// browser-observable), while each candidate costs one `LIKE` query against
/// `source_files`. Without a cap, a single 2 MiB event carrying
/// `"a/a/a/.../missing.go"` with hundreds of thousands of segments turns into
/// that many `join` allocations and database round trips. Genuine build-dir
/// prefixes are a few segments deep, so the deepest
/// [`MAX_NATIVE_SUFFIX_ATTEMPTS`] suffixes cover every real case.
fn native_suffix_candidates(filename: &str) -> Vec<String> {
    if filename.contains("://") {
        return Vec::new();
    }

    let normalized = filename.trim_start_matches("~/").replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();

    let start = segments.len().saturating_sub(MAX_NATIVE_SUFFIX_ATTEMPTS);
    if start > 0 {
        debug!(
            filename,
            total_segments = segments.len(),
            attempts = MAX_NATIVE_SUFFIX_ATTEMPTS,
            "Native frame path is unusually deep; only its deepest suffixes are matched"
        );
    }

    (start..segments.len())
        .map(|i| segments[i..].join("/"))
        .collect()
}

/// Number of context lines to extract above and below the error line.
const CONTEXT_LINES: u32 = 5;

/// How many trailing-suffix candidates a single native frame may try.
///
/// Each attempt is one `LIKE` query against `source_files`, driven by a
/// filename taken verbatim from a submitted Sentry event on a public ingest
/// route. Real build-dir prefixes are a few segments deep (`/src/...`,
/// `/home/runner/work/<repo>/<repo>/...`), so 16 covers every genuine case
/// while turning a hostile "a/a/a/.../x.go" from unbounded CPU + database
/// load into a fixed, small cost.
const MAX_NATIVE_SUFFIX_ATTEMPTS: usize = 16;

/// Whether a path contains a `..` (parent-dir) component, checking both `/` and
/// `\` separators so it also catches Windows-style paths.
fn has_parent_dir_component(path: &str) -> bool {
    path.split(['/', '\\']).any(|seg| seg == "..")
}

/// What looking a frame up in the release's source maps found.
enum FrameLookup {
    Resolved(ResolvedFrame),
    /// A map matched the frame's file but cannot be used.
    Unusable {
        source_map: String,
        error: decode::SourceMapDecodeError,
    },
    NotFound,
}

/// Say on the frame why its source map was not applied, so the reason is
/// visible on the event instead of only in the server log.
fn record_unusable_map(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    source_map: &str,
    error: &decode::SourceMapDecodeError,
) {
    obj.insert(
        "symbolication_error".to_string(),
        serde_json::json!({
            "reason": error.code(),
            "source_map": source_map,
            "detail": error.to_string(),
        }),
    );
}

/// A resolved stack frame with original source coordinates and source context.
struct ResolvedFrame {
    file: String,
    line: u32,
    column: u32,
    function: Option<String>,
    /// The source code line at the error position.
    context_line: Option<String>,
    /// Source lines before the error line (up to CONTEXT_LINES).
    pre_context: Vec<String>,
    /// Source lines after the error line (up to CONTEXT_LINES).
    post_context: Vec<String>,
}

/// Build a resolved frame for a native (already-original) stack frame by
/// slicing source context out of raw source bytes. Returns `None` if the line
/// is out of range so we never attach an empty/incorrect context.
fn build_native_resolved(
    content: &[u8],
    original_filename: &str,
    lineno: u32,
) -> Option<ResolvedFrame> {
    let source = String::from_utf8_lossy(content);
    let (context_line, pre_context, post_context) = extract_source_context(&source, lineno);
    // Only worth returning if we actually landed on a real source line.
    context_line.as_ref()?;
    Some(ResolvedFrame {
        file: original_filename.to_string(),
        line: lineno,
        column: 0,
        function: None,
        context_line,
        pre_context,
        post_context,
    })
}

/// Attach only source context to a native frame's JSON object.
///
/// Unlike [`apply_resolved_to_json`], this does NOT rewrite filename/lineno/
/// function or set `symbolicated`/`original_*` — native frames already carry
/// the correct original coordinates and function name; there is no minified
/// original to preserve. We only add the code lines the UI renders.
fn apply_native_context_to_json(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    resolved: ResolvedFrame,
) {
    if let Some(context_line) = resolved.context_line {
        obj.insert(
            "context_line".to_string(),
            serde_json::Value::String(context_line),
        );
    }
    if !resolved.pre_context.is_empty() {
        obj.insert(
            "pre_context".to_string(),
            serde_json::Value::Array(
                resolved
                    .pre_context
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }
    if !resolved.post_context.is_empty() {
        obj.insert(
            "post_context".to_string(),
            serde_json::Value::Array(
                resolved
                    .post_context
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }
}

/// Extract source context (pre_context, context_line, post_context) from source content.
/// `line` is 1-indexed.
fn extract_source_context(
    source_content: &str,
    line: u32,
) -> (Option<String>, Vec<String>, Vec<String>) {
    let lines: Vec<&str> = source_content.lines().collect();
    let line_idx = line.saturating_sub(1) as usize;

    if line_idx >= lines.len() {
        return (None, vec![], vec![]);
    }

    let context_line = Some(lines[line_idx].to_string());

    let start = line_idx.saturating_sub(CONTEXT_LINES as usize);
    let pre_context: Vec<String> = lines[start..line_idx]
        .iter()
        .map(|s| s.to_string())
        .collect();

    let end = std::cmp::min(line_idx + 1 + CONTEXT_LINES as usize, lines.len());
    let post_context: Vec<String> = lines[line_idx + 1..end]
        .iter()
        .map(|s| s.to_string())
        .collect();

    (context_line, pre_context, post_context)
}

/// Apply a resolved frame's data to a JSON frame object.
/// Stores original values and replaces with resolved source info including context.
fn apply_resolved_to_json(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    resolved: ResolvedFrame,
    original_filename: &str,
) {
    // Store original minified info
    obj.insert(
        "original_filename".to_string(),
        serde_json::Value::String(original_filename.to_string()),
    );
    if let Some(orig_lineno) = obj.get("lineno").cloned() {
        obj.insert("original_lineno".to_string(), orig_lineno);
    }
    if let Some(orig_colno) = obj.get("colno").cloned() {
        obj.insert("original_colno".to_string(), orig_colno);
    }

    // Replace with resolved info
    obj.insert(
        "filename".to_string(),
        serde_json::Value::String(resolved.file),
    );
    obj.insert(
        "lineno".to_string(),
        serde_json::Value::Number(resolved.line.into()),
    );
    obj.insert(
        "colno".to_string(),
        serde_json::Value::Number(resolved.column.into()),
    );
    if let Some(name) = resolved.function {
        obj.insert("function".to_string(), serde_json::Value::String(name));
    }

    // Source context
    if let Some(context_line) = resolved.context_line {
        obj.insert(
            "context_line".to_string(),
            serde_json::Value::String(context_line),
        );
    }
    if !resolved.pre_context.is_empty() {
        obj.insert(
            "pre_context".to_string(),
            serde_json::Value::Array(
                resolved
                    .pre_context
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }
    if !resolved.post_context.is_empty() {
        obj.insert(
            "post_context".to_string(),
            serde_json::Value::Array(
                resolved
                    .post_context
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }

    obj.insert("symbolicated".to_string(), serde_json::Value::Bool(true));
}

/// Normalize a file path for storage.
/// Strips the origin, adds the ~ prefix convention.
///
/// Examples:
/// - "https://example.com/assets/main.js" → "~/assets/main.js"
/// - "http://localhost:3000/static/js/bundle.js" → "~/static/js/bundle.js"
/// - "~/assets/main.js" → "~/assets/main.js" (already normalized)
/// - "app:///src/main.js" → "~/src/main.js"
/// - "/assets/main.js" → "~/assets/main.js"
///
/// This is also the storage key for uploaded maps and source files, so it
/// keeps `?` and `#`: they are legal in file names, and dropping them would
/// let two different uploads share a key and replace each other. Lookups
/// strip a URL's query and fragment in [`generate_lookup_paths`] instead.
fn normalize_file_path(path: &str) -> String {
    // Already normalized
    if path.starts_with("~/") {
        return path.to_string();
    }

    // Strip common URL schemes and origins
    let stripped = if let Some(idx) = path.find("://") {
        let after_scheme = &path[idx + 3..];
        // Find the path portion after the host
        if let Some(path_idx) = after_scheme.find('/') {
            &after_scheme[path_idx..]
        } else {
            after_scheme
        }
    } else {
        path
    };

    // Strip leading slashes and add ~ prefix
    let clean = stripped.trim_start_matches('/');
    format!("~/{}", clean)
}

/// Generate candidate lookup paths from a stack trace filename.
/// Returns paths to try in order of specificity.
///
/// This handles the mismatch between how filenames appear in stack traces
/// (full URLs) and how they're stored (normalized with ~ prefix).
///
/// Handles multiple scenarios:
/// - Browser: `https://example.com/_next/static/chunks/main.js` → `~/_next/static/chunks/main.js`
/// - Server `abs_path`: `app:///path/to/.next/server/app/api/route.js` → `~/_next/server/app/api/route.js`
/// - Server `filename`: `route.js` (basename only) → suffix match against stored paths
/// - Already normalized: `~/assets/main.js`
fn generate_lookup_paths(filename: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let mut add = |p: String| {
        if seen.insert(p.clone()) {
            paths.push(p);
        }
    };

    // Exact match first
    add(filename.to_string());

    // Normalized form (strips scheme+host, adds ~/ prefix)
    let normalized = normalize_file_path(filename);
    if normalized != filename {
        add(normalized.clone());
    }

    // Also try without the ~ prefix if present
    if let Some(stripped) = filename.strip_prefix("~/") {
        add(format!("/{}", stripped));
    }

    // Handle app:/// scheme (Sentry server-side abs_path)
    // e.g. "app:///path/to/.next/server/app/api/route.js"
    if let Some(stripped) = filename.strip_prefix("app://") {
        let path = stripped; // stripped already has leading /

        // Try with ~ prefix
        let clean = path.trim_start_matches('/');
        add(format!("~/{}", clean));

        // For Next.js server-side, the path often contains .next/server/...
        // Stored source maps use _next/server/... (dot replaced with underscore during capture)
        if let Some(next_idx) = path.find(".next/") {
            let next_path = &path[next_idx..];
            // .next → _next rewrite
            let rewritten = format!("~/{}", next_path.replacen(".next/", "_next/", 1));
            add(rewritten);
            // Also try without rewrite (in case source maps were stored with .next)
            add(format!("~/{}", next_path));
        }
    }

    // For HTTP/HTTPS URLs, also try .next → _next rewrite
    if (filename.starts_with("http://") || filename.starts_with("https://"))
        && filename.contains(".next/")
    {
        let rewritten = normalize_file_path(&filename.replace(".next/", "_next/"));
        add(rewritten);
    }

    // A frame URL carrying a cache-busting query or a fragment
    // (`https://example.com/assets/main.js?v=3`) names the same file as the
    // bare URL. Try the bare URL's candidates after the ones above, so a map
    // stored with the query still wins. Only URLs: in a file path `?` and `#`
    // are part of the name.
    if let Some(bare) = strip_url_query_and_fragment(filename) {
        for candidate in generate_lookup_paths(bare) {
            add(candidate);
        }
    }

    paths
}

/// The URL without its `?query` and `#fragment`, or `None` when `filename`
/// is not a URL or has neither.
///
/// A URL starts with a scheme (`https://`, `app:///`); a `://` later on, as in
/// `~/src/a.js?url=https://example.com/file.js`, does not make a file path a
/// URL. A scheme holds no `?` or `#`, so the first one found ends the path.
fn strip_url_query_and_fragment(filename: &str) -> Option<&str> {
    let (scheme, _) = filename.split_once("://")?;
    let mut chars = scheme.chars();
    let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    if !starts_with_letter
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let end = filename.find(['?', '#'])?;
    Some(&filename[..end])
}

#[cfg(test)]
mod tests {
    use super::{native_suffix_candidates, MAX_NATIVE_SUFFIX_ATTEMPTS};

    /// A frame on a line the map has no mapping for is left as it is, not
    /// moved to the map's last token.
    #[test]
    fn a_frame_past_the_end_of_its_map_is_left_unchanged() {
        let service = super::SourceMapService::new(std::sync::Arc::new(
            sea_orm::DatabaseConnection::Disconnected,
        ));
        let map = temps_entities::source_maps::Model {
            id: 1,
            project_id: 1,
            release: "1.0.0".into(),
            file_path: "~/bundle.js".into(),
            source_map_data: br#"{"version":3,"file":"bundle.js","sources":["src/math.ts"],"names":["add"],"mappings":"AAAO,SAASA"}"#.to_vec(),
            dist: None,
            size_bytes: 0,
            checksum: None,
            debug_id: None,
            artifact_bundle: None,
            artifact_bundle_count: None,
            created_at: chrono::Utc::now(),
        };
        assert!(matches!(
            service.apply_source_map(&map, "bundle.js", 1, 9),
            super::FrameLookup::Resolved(_)
        ));
        assert!(matches!(
            service.apply_source_map(&map, "bundle.js", 41, 2),
            super::FrameLookup::NotFound
        ));
    }

    /// Ordinary frames are unaffected: every suffix from the full path down to
    /// the bare basename is tried, most specific first.
    #[test]
    fn native_suffix_candidates_are_most_specific_first() {
        let candidates = native_suffix_candidates("/src/internal/gateway/mw.go");
        assert_eq!(
            candidates,
            vec![
                "src/internal/gateway/mw.go",
                "internal/gateway/mw.go",
                "gateway/mw.go",
                "mw.go",
            ]
        );
    }

    #[test]
    fn native_suffix_candidates_normalise_tilde_and_backslashes() {
        assert_eq!(
            native_suffix_candidates("~/internal\\gateway\\mw.go"),
            vec!["internal/gateway/mw.go", "gateway/mw.go", "mw.go"]
        );
    }

    /// URLs are handled by the source-map path, not the native path.
    #[test]
    fn native_suffix_candidates_skip_urls() {
        assert!(native_suffix_candidates("https://example.com/a/b/c.js").is_empty());
    }

    /// The ingest route is public and `filename` is attacker-controlled: each
    /// candidate costs a LIKE query, so a pathological path must not produce a
    /// pathological number of them.
    #[test]
    fn native_suffix_candidates_are_bounded_for_hostile_paths() {
        let hostile = format!("{}missing.go", "a/".repeat(200_000));
        let candidates = native_suffix_candidates(&hostile);

        assert_eq!(candidates.len(), MAX_NATIVE_SUFFIX_ATTEMPTS);
        // The bare basename — the most likely genuine match — is still tried.
        assert_eq!(candidates.last().map(String::as_str), Some("missing.go"));
    }

    #[test]
    fn native_suffix_candidates_below_the_cap_are_complete() {
        let path = format!("{}x.go", "d/".repeat(MAX_NATIVE_SUFFIX_ATTEMPTS - 1));
        assert_eq!(
            native_suffix_candidates(&path).len(),
            MAX_NATIVE_SUFFIX_ATTEMPTS
        );
    }

    use super::*;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
    use std::sync::Arc;
    use temps_entities::projects;

    #[test]
    fn source_map_size_limit_accepts_boundary_and_rejects_next_byte() {
        assert!(validate_source_map_size(7, "v1", "~/app.js", MAX_SOURCE_MAP_BYTES).is_ok());

        let error = validate_source_map_size(7, "v1", "~/app.js", MAX_SOURCE_MAP_BYTES + 1)
            .expect_err("one byte over the limit must be rejected before parsing or storage");
        assert!(matches!(
            error,
            SourceMapError::TooLarge {
                project_id: 7,
                size_bytes,
                limit_bytes: MAX_SOURCE_MAP_BYTES,
                ..
            } if size_bytes == MAX_SOURCE_MAP_BYTES + 1
        ));
    }

    #[test]
    fn build_native_resolved_slices_context_around_line() {
        let source = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8";
        // Resolve line 4 ("line4"): 5 lines of context each side, clamped.
        let resolved =
            build_native_resolved(source.as_bytes(), "~/main.go", 4).expect("should resolve");
        assert_eq!(resolved.context_line.as_deref(), Some("line4"));
        assert_eq!(resolved.pre_context, vec!["line1", "line2", "line3"]);
        assert_eq!(
            resolved.post_context,
            vec!["line5", "line6", "line7", "line8"]
        );
        // Native resolution never rewrites the filename or invents a function.
        assert_eq!(resolved.file, "~/main.go");
        assert_eq!(resolved.function, None);
    }

    #[test]
    fn build_native_resolved_returns_none_for_out_of_range_line() {
        let source = "only\ntwo";
        assert!(build_native_resolved(source.as_bytes(), "~/main.go", 99).is_none());
    }

    /// A minimal valid source map for testing.
    /// Maps line 1, col 0 of "out.js" to line 2, col 4 of "input.js", function "greet"
    fn test_source_map() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "file": "out.js",
            "sources": ["input.js"],
            "names": ["greet"],
            "mappings": "AACA,IAAAA"
        }))
        .unwrap()
    }

    async fn create_test_project(db: &Arc<DatabaseConnection>) -> i32 {
        use temps_entities::preset::Preset;
        use uuid::Uuid;

        let unique_slug = format!("test-sm-{}", Uuid::new_v4());
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/test".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(unique_slug),
            preset: Set(Preset::NextJs),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        };

        project
            .insert(db.as_ref())
            .await
            .expect("Failed to create project")
            .id
    }

    /// Flip the per-project native source-context opt-in for tests.
    async fn set_source_context(db: &Arc<DatabaseConnection>, project_id: i32, enabled: bool) {
        let project = projects::Entity::find_by_id(project_id)
            .one(db.as_ref())
            .await
            .expect("query project")
            .expect("project exists");
        let mut active: projects::ActiveModel = project.into();
        active.error_source_context_enabled = Set(enabled);
        active
            .update(db.as_ref())
            .await
            .expect("update project opt-in");
    }

    /// A native stored Sentry event with a single frame (filename + lineno, no
    /// source context yet), shaped like the JSONB `data` column.
    fn native_event(release: &str, filename: &str, lineno: u32) -> serde_json::Value {
        serde_json::json!({
            "sentry": {
                "release": release,
                "exception": { "values": [ {
                    "stacktrace": { "frames": [ {
                        "filename": filename,
                        "function": "(*Gateway).handle",
                        "lineno": lineno
                    } ] }
                } ] }
            }
        })
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn debug_id_artifacts_native_storage_isolation_retry_and_late_symbolication() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let project = create_test_project(&db).await;
        let other = create_test_project(&db).await;
        let service = SourceMapService::new(db.clone());
        let id = "00112233-4455-4677-8899-aabbccddeeff";
        let bytes = super::artifacts::tests::bundle(&[(id, "throw new Error('synthetic');")]);
        let checksum = sha1_smol::Sha1::from(&bytes).digest().to_string();
        let event = serde_json::json!({"sentry":{
            "debug_meta":{"images":[{"type":"sourcemap","debug_id":id,"code_file":"https://synthetic.example/bundle.js"}]},
            "exception":{"values":[{"stacktrace":{"frames":[{"filename":"bundle.js","abs_path":"https://synthetic.example/bundle.js","lineno":1,"colno":1}]}}]}
        }});
        let mut pending = event.clone();
        service
            .symbolicate_stored_event(project, &mut pending)
            .await;
        assert!(pending
            .pointer("/sentry/exception/values/0/stacktrace/frames/0/symbolicated")
            .is_none());
        let missing = service
            .assemble_artifact(
                project,
                checksum.clone(),
                vec![checksum.clone()],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(missing.missing_chunks, vec![checksum.clone()]);
        assert!(service
            .stage_artifact_chunks(project, vec![("a".repeat(40), bytes.clone())])
            .await
            .is_err());
        for _ in 0..2 {
            service
                .stage_artifact_chunks(project, vec![(checksum.clone(), bytes.clone())])
                .await
                .unwrap();
        }
        assert_eq!(
            service
                .assemble_artifact(other, checksum.clone(), vec![checksum.clone()], None, None)
                .await
                .unwrap()
                .state,
            "not_found"
        );
        for _ in 0..2 {
            assert_eq!(
                service
                    .assemble_artifact(
                        project,
                        checksum.clone(),
                        vec![checksum.clone()],
                        None,
                        None
                    )
                    .await
                    .unwrap()
                    .state,
                "ok"
            );
        }
        let maps = service
            .list_for_release(project, &format!("debug-id:{id}"))
            .await
            .unwrap();
        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].debug_id.as_deref(), Some(id));
        service
            .symbolicate_stored_event(project, &mut pending)
            .await;
        let frame = pending
            .pointer("/sentry/exception/values/0/stacktrace/frames/0")
            .unwrap();
        assert_eq!(frame["filename"], "synthetic-original.js");
        assert_eq!(frame["colno"], 1);
        assert_eq!(frame["function"], "syntheticFailure");
        assert_eq!(frame["context_line"], "throw new Error('synthetic');");
        assert_eq!(
            frame["original_filename"],
            "https://synthetic.example/bundle.js"
        );
        let mut foreign = event.clone();
        service.symbolicate_stored_event(other, &mut foreign).await;
        assert!(foreign
            .pointer("/sentry/exception/values/0/stacktrace/frames/0/symbolicated")
            .is_none());
        let conflict = super::artifacts::tests::bundle(&[
            ("10112233-4455-4677-8899-aabbccddeeff", "new"),
            (id, "conflict"),
        ]);
        let key = sha1_smol::Sha1::from(&conflict).digest().to_string();
        service
            .stage_artifact_chunks(project, vec![(key.clone(), conflict)])
            .await
            .unwrap();
        assert!(service
            .assemble_artifact(project, key.clone(), vec![key], None, None)
            .await
            .is_err());
        assert!(service
            .list_for_release(project, "debug-id:10112233-4455-4677-8899-aabbccddeeff")
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            service
                .list_for_release(project, &format!("debug-id:{id}"))
                .await
                .unwrap()
                .len(),
            1
        );
        let mut absent = event.clone();
        absent["sentry"]["release"] = serde_json::json!("wrong-release");
        absent["sentry"]["debug_meta"]["images"][0]["debug_id"] =
            serde_json::json!("20112233-4455-4677-8899-aabbccddeeff");
        service
            .upload(
                project,
                "wrong-release",
                "~/bundle.js",
                test_source_map(),
                None,
            )
            .await
            .unwrap();
        service.symbolicate_stored_event(project, &mut absent).await;
        assert!(
            absent
                .pointer("/sentry/exception/values/0/stacktrace/frames/0/symbolicated")
                .is_none(),
            "an unavailable exact Debug ID must not fall back to a different release map"
        );
        service.delete_by_id(project, maps[0].id).await.unwrap();
        assert_eq!(
            service
                .assemble_artifact(project, checksum.clone(), vec![checksum], None, None)
                .await
                .unwrap()
                .state,
            "ok"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_source_context_enabled_reads_project_flag() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Default: off.
        assert!(!service.source_context_enabled(project_id).await);
        set_source_context(&db, project_id, true).await;
        // The flag is written by the project settings, not this service: a
        // running service reads it again within `INDEX_TTL`; a new one at once.
        let service = SourceMapService::new(db.clone());
        assert!(service.source_context_enabled(project_id).await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_native_source_context_resolves_when_enabled() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;
        set_source_context(&db, project_id, true).await;

        let source = "package gateway\n\nfunc middleware() {\n\tpanic(\"boom\")\n}\n";
        service
            .upload_source_file(
                project_id,
                "v1",
                "~/internal/gateway/middleware.go",
                source.as_bytes().to_vec(),
            )
            .await
            .expect("upload source file");

        // Frame points at line 4 (the panic).
        let mut event = native_event("v1", "~/internal/gateway/middleware.go", 4);
        service
            .symbolicate_stored_event(project_id, &mut event)
            .await;

        let frame = &event["sentry"]["exception"]["values"][0]["stacktrace"]["frames"][0];
        assert_eq!(
            frame["context_line"].as_str(),
            Some("\tpanic(\"boom\")"),
            "native frame should get the source line. Frame: {}",
            serde_json::to_string_pretty(frame).unwrap()
        );
        assert!(frame["pre_context"].is_array());
        // Native resolution must not claim source-map symbolication or rewrite
        // the function name — native frames are already original.
        assert!(frame.get("symbolicated").is_none());
        assert_eq!(frame["function"].as_str(), Some("(*Gateway).handle"));
    }

    /// Uploads are upserted by their normalized path. Two source files whose
    /// names differ only after a `#` or `?` are different files: uploading
    /// the second must not replace the first.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_upload_source_file_keeps_neighbours_differing_after_hash_or_query() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        for path in ["src/a#1.rs", "src/a#2.rs", "src/b.rs?raw", "src/b.rs"] {
            service
                .upload_source_file(project_id, "v1", path, path.as_bytes().to_vec())
                .await
                .expect("upload source file");
        }

        let mut stored: Vec<String> = service
            .list_source_files(project_id, "v1")
            .await
            .expect("list source files")
            .into_iter()
            .map(|file| file.file_path)
            .collect();
        stored.sort();
        assert_eq!(
            stored,
            vec![
                "~/src/a#1.rs",
                "~/src/a#2.rs",
                "~/src/b.rs",
                "~/src/b.rs?raw"
            ]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_native_source_context_skipped_when_disabled() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await; // opt-in defaults to false

        service
            .upload_source_file(
                project_id,
                "v1",
                "~/internal/gateway/middleware.go",
                b"a\nb\nc\nd\n".to_vec(),
            )
            .await
            .expect("upload source file");

        let mut event = native_event("v1", "~/internal/gateway/middleware.go", 2);
        service
            .symbolicate_stored_event(project_id, &mut event)
            .await;

        let frame = &event["sentry"]["exception"]["values"][0]["stacktrace"]["frames"][0];
        assert!(
            frame.get("context_line").is_none(),
            "source context must not be attached when the project opt-in is off"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_native_source_context_suffix_match() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        service
            .upload_source_file(
                project_id,
                "v1",
                "~/internal/gateway/middleware.go",
                b"one\ntwo\nthree\nfour\n".to_vec(),
            )
            .await
            .expect("upload source file");

        // Frame carries only the bare basename — suffix match should find it.
        let mut stack_trace = serde_json::json!({
            "frames": [ { "filename": "middleware.go", "lineno": 3 } ]
        });
        service
            .symbolicate_stack_trace(project_id, "v1", &mut stack_trace, true)
            .await;

        assert_eq!(
            stack_trace["frames"][0]["context_line"].as_str(),
            Some("three"),
            "bare filename should resolve via suffix match"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_native_source_context_build_prefixed_path() {
        // A binary built without `-trimpath` reports the Docker build path
        // (e.g. "/src/...") which the uploaded module-relative path lacks.
        // The trailing-suffix match must still resolve it.
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        service
            .upload_source_file(
                project_id,
                "v1",
                "~/internal/gateway/middleware.go",
                b"one\ntwo\nthree\nfour\n".to_vec(),
            )
            .await
            .expect("upload source file");

        let mut stack_trace = serde_json::json!({
            "frames": [
                { "filename": "/src/internal/gateway/middleware.go", "lineno": 3 },
                { "filename": "/build/app/main.go", "lineno": 1 }
            ]
        });
        service
            .symbolicate_stack_trace(project_id, "v1", &mut stack_trace, true)
            .await;

        // Deep build-prefixed path resolves via the most-specific suffix.
        assert_eq!(
            stack_trace["frames"][0]["context_line"].as_str(),
            Some("three"),
            "build-prefixed path should resolve via trailing-suffix match"
        );
        // A prefixed path with no matching upload stays unresolved (no false hit).
        assert!(stack_trace["frames"][1].get("context_line").is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_native_source_context_escapes_like_metacharacters() {
        // A frame filename containing `_` must be matched literally by the
        // trailing-suffix LIKE, not as a single-char wildcard that could pull an
        // unrelated file's source into the frame.
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        service
            .upload_source_file(project_id, "v1", "~/a_b.go", b"from_a_b\n".to_vec())
            .await
            .expect("upload a_b");
        service
            .upload_source_file(project_id, "v1", "~/aXb.go", b"from_aXb\n".to_vec())
            .await
            .expect("upload aXb");

        // Build-prefixed path forces the suffix match; `_` must stay literal.
        let mut stack_trace = serde_json::json!({
            "frames": [ { "filename": "/src/a_b.go", "lineno": 1 } ]
        });
        service
            .symbolicate_stack_trace(project_id, "v1", &mut stack_trace, true)
            .await;

        assert_eq!(
            stack_trace["frames"][0]["context_line"].as_str(),
            Some("from_a_b"),
            "underscore must match literally, not as a LIKE wildcard onto aXb.go"
        );
    }

    #[test]
    fn has_parent_dir_component_detects_traversal() {
        for bad in ["../../etc/passwd", "a/../b", "~/../x.go", "a\\..\\b", ".."] {
            assert!(has_parent_dir_component(bad), "expected traversal: {bad}");
        }
        for ok in [
            "internal/gateway/mw.go",
            "~/main.go",
            "..foo/bar.go", // "..foo" is a normal segment, not ".."
            "src/a.rs",
        ] {
            assert!(!has_parent_dir_component(ok), "expected clean: {ok}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_upload_and_list_source_maps() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload a source map
        let info = service
            .upload(
                project_id,
                "1.0.0",
                "~/assets/main.js",
                test_source_map(),
                None,
            )
            .await
            .expect("Failed to upload source map");

        assert_eq!(info.project_id, project_id);
        assert_eq!(info.release, "1.0.0");
        assert_eq!(info.file_path, "~/assets/main.js");
        assert!(info.checksum.is_some());
        assert!(info.size_bytes > 0);

        // List source maps for the release
        let maps = service
            .list_for_release(project_id, "1.0.0")
            .await
            .expect("Failed to list source maps");

        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].file_path, "~/assets/main.js");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_upload_replaces_existing() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload initial
        service
            .upload(
                project_id,
                "1.0.0",
                "~/assets/main.js",
                test_source_map(),
                None,
            )
            .await
            .expect("Failed to upload");

        // Upload replacement
        service
            .upload(
                project_id,
                "1.0.0",
                "~/assets/main.js",
                test_source_map(),
                None,
            )
            .await
            .expect("Failed to upload replacement");

        // Should still be only one
        let maps = service
            .list_for_release(project_id, "1.0.0")
            .await
            .expect("Failed to list");

        assert_eq!(maps.len(), 1);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_upload_normalizes_url_paths() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload with full URL - should normalize to ~/
        service
            .upload(
                project_id,
                "1.0.0",
                "https://example.com/assets/main.js",
                test_source_map(),
                None,
            )
            .await
            .expect("Failed to upload");

        let maps = service
            .list_for_release(project_id, "1.0.0")
            .await
            .expect("Failed to list");

        assert_eq!(maps[0].file_path, "~/assets/main.js");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_list_releases() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload maps for two releases
        service
            .upload(project_id, "1.0.0", "~/a.js", test_source_map(), None)
            .await
            .unwrap();
        service
            .upload(project_id, "2.0.0", "~/b.js", test_source_map(), None)
            .await
            .unwrap();

        let releases = service
            .list_releases(project_id)
            .await
            .expect("Failed to list releases");

        assert_eq!(releases.len(), 2);
        assert!(releases.contains(&"1.0.0".to_string()));
        assert!(releases.contains(&"2.0.0".to_string()));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_delete_release() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        service
            .upload(project_id, "1.0.0", "~/a.js", test_source_map(), None)
            .await
            .unwrap();
        service
            .upload(project_id, "1.0.0", "~/b.js", test_source_map(), None)
            .await
            .unwrap();

        let deleted = service
            .delete_release(project_id, "1.0.0")
            .await
            .expect("Failed to delete release");

        assert_eq!(deleted, 2);

        let maps = service.list_for_release(project_id, "1.0.0").await.unwrap();
        assert!(maps.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_upload_rejects_invalid_source_map() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        let result = service
            .upload(
                project_id,
                "1.0.0",
                "~/main.js",
                b"not a valid source map".to_vec(),
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            SourceMapError::ParseError(_) => {} // Expected
            other => panic!("Expected ParseError, got: {:?}", other),
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_upload_rejects_empty_release() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        let result = service
            .upload(project_id, "", "~/main.js", test_source_map(), None)
            .await;

        assert!(matches!(result, Err(SourceMapError::Validation(_))));
    }

    #[test]
    fn test_normalize_file_path_https_url() {
        assert_eq!(
            normalize_file_path("https://example.com/assets/main.js"),
            "~/assets/main.js"
        );
    }

    /// The storage key keeps `?` and `#`: two uploads whose names differ only
    /// after one of them must not share a key, or the second replaces the first.
    #[test]
    fn test_normalize_file_path_keeps_query_and_fragment_in_storage_keys() {
        assert_eq!(normalize_file_path("src/a#1.rs"), "~/src/a#1.rs");
        assert_ne!(
            normalize_file_path("src/a#1.rs"),
            normalize_file_path("src/a#2.rs")
        );
        assert_ne!(
            normalize_file_path("~/main.js?v=1"),
            normalize_file_path("~/main.js?v=2")
        );
    }

    #[test]
    fn test_generate_lookup_paths_url_with_query_or_fragment_has_clean_candidate() {
        for url in [
            "https://example.com/assets/main.js?v=3",
            "https://example.com/assets/main.js#frag",
            "https://example.com/assets/main.js?v=3#frag",
        ] {
            let paths = generate_lookup_paths(url);
            assert!(paths.contains(&"~/assets/main.js".to_string()), "{url}");
        }
    }

    /// A map uploaded under the query form keeps resolving, ahead of the bare form.
    #[test]
    fn test_generate_lookup_paths_url_with_query_tries_stored_query_form_first() {
        let paths = generate_lookup_paths("https://example.com/assets/main.js?v=3");
        let with_query = paths.iter().position(|p| p == "~/assets/main.js?v=3");
        let bare = paths.iter().position(|p| p == "~/assets/main.js");
        assert!(
            matches!((with_query, bare), (Some(q), Some(b)) if q < b),
            "{paths:?}"
        );
    }

    #[test]
    fn test_generate_lookup_paths_url_with_query_still_rewrites_next() {
        let paths = generate_lookup_paths("https://example.com/.next/static/chunks/main.js?v=3");
        assert!(
            paths.contains(&"~/_next/static/chunks/main.js".to_string()),
            "{paths:?}"
        );
    }

    /// A `://` inside a file path's name does not make it a URL, so the
    /// path is not cut back to a different file whose map would then apply.
    #[test]
    fn test_generate_lookup_paths_file_path_containing_a_url_is_not_truncated() {
        for path in [
            "~/src/a.js?url=https://example.com/file.js",
            "src/a.js#https://example.com/file.js",
        ] {
            let paths = generate_lookup_paths(path);
            assert!(
                !paths.iter().any(|p| p == "~/src/a.js" || p == "src/a.js"),
                "{path}: {paths:?}"
            );
        }
    }

    #[test]
    fn test_strip_url_query_and_fragment_requires_a_leading_scheme() {
        assert_eq!(
            strip_url_query_and_fragment("app:///src/main.js?v=1"),
            Some("app:///src/main.js")
        );
        assert_eq!(
            strip_url_query_and_fragment("https://example.com/a.js#f"),
            Some("https://example.com/a.js")
        );
        assert_eq!(
            strip_url_query_and_fragment("~/src/a.js?url=https://example.com/f.js"),
            None
        );
        assert_eq!(
            strip_url_query_and_fragment("://example.com/a.js?v=1"),
            None
        );
        assert_eq!(
            strip_url_query_and_fragment("https://example.com/a.js"),
            None
        );
    }

    /// Outside a URL, `#` and `?` are part of the file name.
    #[test]
    fn test_generate_lookup_paths_file_path_is_not_truncated() {
        let paths = generate_lookup_paths("src/a#1.rs");
        assert!(!paths.contains(&"~/src/a".to_string()), "{paths:?}");
        assert!(paths.contains(&"~/src/a#1.rs".to_string()), "{paths:?}");
    }

    #[test]
    fn test_normalize_file_path_http_url() {
        assert_eq!(
            normalize_file_path("http://localhost:3000/static/js/bundle.js"),
            "~/static/js/bundle.js"
        );
    }

    #[test]
    fn test_normalize_file_path_already_normalized() {
        assert_eq!(normalize_file_path("~/assets/main.js"), "~/assets/main.js");
    }

    #[test]
    fn test_normalize_file_path_app_scheme() {
        assert_eq!(normalize_file_path("app:///src/main.js"), "~/src/main.js");
    }

    #[test]
    fn test_normalize_file_path_absolute() {
        assert_eq!(normalize_file_path("/assets/main.js"), "~/assets/main.js");
    }

    #[test]
    fn test_normalize_file_path_relative() {
        assert_eq!(normalize_file_path("assets/main.js"), "~/assets/main.js");
    }

    #[test]
    fn test_generate_lookup_paths_full_url() {
        let paths = generate_lookup_paths("https://example.com/assets/main.js");
        assert!(paths.contains(&"https://example.com/assets/main.js".to_string()));
        assert!(paths.contains(&"~/assets/main.js".to_string()));
    }

    #[test]
    fn test_generate_lookup_paths_normalized() {
        let paths = generate_lookup_paths("~/assets/main.js");
        assert!(paths.contains(&"~/assets/main.js".to_string()));
        assert!(paths.contains(&"/assets/main.js".to_string()));
    }

    #[test]
    fn test_generate_lookup_paths_app_scheme() {
        // Sentry server-side abs_path
        let paths = generate_lookup_paths("app:///path/to/.next/server/app/api/route.js");
        assert!(paths.contains(&"app:///path/to/.next/server/app/api/route.js".to_string()));
        assert!(paths.contains(&"~/path/to/.next/server/app/api/route.js".to_string()));
        // .next → _next rewrite for Next.js
        assert!(paths.contains(&"~/_next/server/app/api/route.js".to_string()));
        assert!(paths.contains(&"~/.next/server/app/api/route.js".to_string()));
    }

    #[test]
    fn test_generate_lookup_paths_app_scheme_no_next() {
        // Non-Next.js app:/// path
        let paths = generate_lookup_paths("app:///src/index.js");
        assert!(paths.contains(&"app:///src/index.js".to_string()));
        assert!(paths.contains(&"~/src/index.js".to_string()));
    }

    #[test]
    fn test_generate_lookup_paths_bare_filename() {
        // Bare basename (no path separators) — used by Sentry server-side filename field
        let paths = generate_lookup_paths("route.js");
        assert!(paths.contains(&"route.js".to_string()));
        assert!(paths.contains(&"~/route.js".to_string()));
    }

    #[test]
    fn test_generate_lookup_paths_no_duplicates() {
        let paths = generate_lookup_paths("~/assets/main.js");
        // Should not have duplicates
        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(paths.len(), unique.len());
    }

    #[test]
    fn test_normalize_file_path_app_scheme_next() {
        assert_eq!(normalize_file_path("app:///src/index.js"), "~/src/index.js");
        assert_eq!(
            normalize_file_path("app:///.next/server/app/api/route.js"),
            "~/.next/server/app/api/route.js"
        );
    }

    /// End-to-end test: source map stored as ~/_next/server/... (captured from Docker image),
    /// Sentry Node SDK sends abs_path as app:///workdir/.next/server/...,
    /// symbolication should resolve the frame.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_symbolicate_nextjs_server_frame_via_abs_path() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload source map as stored by CaptureSourceMapsJob (with _next prefix)
        service
            .upload(
                project_id,
                "abc123",
                "~/_next/server/app/api/debug/sentry/route.js",
                test_source_map(),
                None,
            )
            .await
            .expect("Failed to upload source map");

        // Simulate a stack trace as the Sentry Node SDK would send it.
        // The mapper extracts abs_path (full path) and filename (basename).
        let mut stack_trace = serde_json::json!({
            "frames": [
                {
                    "filename": "route.js",
                    "abs_path": "app:///some/workdir/.next/server/app/api/debug/sentry/route.js",
                    "function": "a",
                    "lineno": 1,
                    "colno": 0,
                    "in_app": true
                }
            ]
        });

        service
            .symbolicate_stack_trace(project_id, "abc123", &mut stack_trace, false)
            .await;

        let frame = &stack_trace["frames"][0];
        assert_eq!(
            frame["symbolicated"].as_bool(),
            Some(true),
            "Frame should be symbolicated. Frame: {}",
            serde_json::to_string_pretty(&frame).unwrap()
        );
        // Original minified info should be preserved
        assert_eq!(
            frame["original_filename"].as_str(),
            Some("app:///some/workdir/.next/server/app/api/debug/sentry/route.js")
        );
    }

    /// Test that bare filename (no abs_path) falls back to suffix matching
    #[tokio::test]
    #[serial_test::serial]
    async fn test_symbolicate_bare_filename_suffix_match() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload source map with full path
        service
            .upload(
                project_id,
                "abc123",
                "~/_next/server/app/api/debug/sentry/route.js",
                test_source_map(),
                None,
            )
            .await
            .expect("Failed to upload source map");

        // Simulate a frame with only filename (no abs_path) — suffix match should find it
        let mut stack_trace = serde_json::json!({
            "frames": [
                {
                    "filename": "route.js",
                    "function": "a",
                    "lineno": 1,
                    "colno": 0
                }
            ]
        });

        service
            .symbolicate_stack_trace(project_id, "abc123", &mut stack_trace, false)
            .await;

        let frame = &stack_trace["frames"][0];
        assert_eq!(
            frame["symbolicated"].as_bool(),
            Some(true),
            "Frame should be symbolicated via suffix match. Frame: {}",
            serde_json::to_string_pretty(&frame).unwrap()
        );
    }

    /// Test on-the-fly symbolication of stored raw Sentry event data.
    /// Simulates reading an event from the DB that was stored without symbolication,
    /// then symbolicating it at read time.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_symbolicate_stored_event_on_the_fly() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload source map
        service
            .upload(
                project_id,
                "abc123sha",
                "~/_next/server/app/api/debug/sentry/route.js",
                test_source_map(),
                None,
            )
            .await
            .expect("Failed to upload source map");

        // Simulate stored event data as it would appear in the JSONB `data` column
        let mut stored_data = serde_json::json!({
            "source": "sentry",
            "sentry": {
                "release": "abc123sha",
                "exception": {
                    "values": [
                        {
                            "type": "Error",
                            "value": "test error",
                            "stacktrace": {
                                "frames": [
                                    {
                                        "filename": "route.js",
                                        "abs_path": "app:///workdir/.next/server/app/api/debug/sentry/route.js",
                                        "function": "a",
                                        "lineno": 1,
                                        "colno": 0,
                                        "in_app": true
                                    },
                                    {
                                        "filename": "node:internal/process/task_queues",
                                        "function": "processTicksAndRejections",
                                        "lineno": 95,
                                        "colno": 5,
                                        "in_app": false
                                    }
                                ]
                            }
                        }
                    ]
                }
            }
        });

        // Run on-the-fly symbolication
        service
            .symbolicate_stored_event(project_id, &mut stored_data)
            .await;

        // Check that the first frame was symbolicated (it has a matching source map)
        let frame0 = &stored_data["sentry"]["exception"]["values"][0]["stacktrace"]["frames"][0];
        assert_eq!(
            frame0["symbolicated"].as_bool(),
            Some(true),
            "First frame should be symbolicated on-the-fly. Frame: {}",
            serde_json::to_string_pretty(&frame0).unwrap()
        );
        assert_eq!(
            frame0["original_filename"].as_str(),
            Some("app:///workdir/.next/server/app/api/debug/sentry/route.js"),
            "Original filename should be preserved"
        );

        // Second frame should NOT be symbolicated (no source map for node internals)
        let frame1 = &stored_data["sentry"]["exception"]["values"][0]["stacktrace"]["frames"][1];
        assert!(
            frame1.get("symbolicated").is_none() || frame1["symbolicated"].as_bool() == Some(false),
            "Node internal frame should not be symbolicated"
        );
    }

    /// Test that already-symbolicated frames are skipped during on-the-fly symbolication
    #[tokio::test]
    #[serial_test::serial]
    async fn test_symbolicate_stored_event_skips_already_symbolicated() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Upload source map
        service
            .upload(
                project_id,
                "abc123sha",
                "~/_next/server/app/api/route.js",
                test_source_map(),
                None,
            )
            .await
            .unwrap();

        // Stored event with an already-symbolicated frame
        let mut stored_data = serde_json::json!({
            "source": "sentry",
            "sentry": {
                "release": "abc123sha",
                "exception": {
                    "values": [
                        {
                            "type": "Error",
                            "value": "test",
                            "stacktrace": {
                                "frames": [
                                    {
                                        "filename": "src/original.ts",
                                        "function": "handleRequest",
                                        "lineno": 42,
                                        "colno": 10,
                                        "symbolicated": true,
                                        "original_filename": "route.js"
                                    }
                                ]
                            }
                        }
                    ]
                }
            }
        });

        service
            .symbolicate_stored_event(project_id, &mut stored_data)
            .await;

        // Frame should remain unchanged — filename stays as the resolved original
        let frame = &stored_data["sentry"]["exception"]["values"][0]["stacktrace"]["frames"][0];
        assert_eq!(frame["filename"].as_str(), Some("src/original.ts"));
        assert_eq!(frame["lineno"].as_u64(), Some(42));
    }

    #[test]
    fn test_extract_source_context() {
        let source = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\nline 10\nline 11\nline 12";
        let (ctx_line, pre, post) = extract_source_context(source, 7); // 1-indexed

        assert_eq!(ctx_line.as_deref(), Some("line 7"));
        assert_eq!(pre, vec!["line 2", "line 3", "line 4", "line 5", "line 6"]);
        assert_eq!(
            post,
            vec!["line 8", "line 9", "line 10", "line 11", "line 12"]
        );
    }

    #[test]
    fn test_extract_source_context_near_start() {
        let source = "line 1\nline 2\nline 3\nline 4\nline 5";
        let (ctx_line, pre, post) = extract_source_context(source, 2);

        assert_eq!(ctx_line.as_deref(), Some("line 2"));
        assert_eq!(pre, vec!["line 1"]);
        assert_eq!(post, vec!["line 3", "line 4", "line 5"]);
    }

    #[test]
    fn test_extract_source_context_near_end() {
        let source = "line 1\nline 2\nline 3";
        let (ctx_line, pre, post) = extract_source_context(source, 3);

        assert_eq!(ctx_line.as_deref(), Some("line 3"));
        assert_eq!(pre, vec!["line 1", "line 2"]);
        assert!(post.is_empty());
    }

    #[test]
    fn test_extract_source_context_out_of_bounds() {
        let source = "line 1\nline 2";
        let (ctx_line, pre, post) = extract_source_context(source, 99);

        assert!(ctx_line.is_none());
        assert!(pre.is_empty());
        assert!(post.is_empty());
    }

    /// Test that symbolication includes source context when sourcesContent is present
    #[tokio::test]
    #[serial_test::serial]
    async fn test_symbolicate_includes_source_context() {
        let test_db = temps_test_utils::setup_test_db().await;
        let db = test_db.connection_arc();
        let service = SourceMapService::new(db.clone());
        let project_id = create_test_project(&db).await;

        // Create a source map with sourcesContent embedded
        let source_map_with_content = serde_json::to_vec(&serde_json::json!({
            "version": 3,
            "file": "out.js",
            "sources": ["input.ts"],
            "sourcesContent": [
                "import { foo } from 'bar'\n\nfunction greet(name: string) {\n  console.log(`Hello, ${name}!`)\n  throw new Error('test error')\n}\n\nexport default greet\n"
            ],
            "names": ["greet"],
            "mappings": "AACA,IAAAA"
        }))
        .unwrap();

        service
            .upload(
                project_id,
                "v1.0",
                "~/out.js",
                source_map_with_content,
                None,
            )
            .await
            .expect("Failed to upload");

        // Symbolicate a frame that resolves to line 2 of input.ts
        let mut stack_trace = serde_json::json!({
            "frames": [{
                "filename": "out.js",
                "abs_path": "https://example.com/out.js",
                "function": "a",
                "lineno": 1,
                "colno": 0
            }]
        });

        service
            .symbolicate_stack_trace(project_id, "v1.0", &mut stack_trace, false)
            .await;

        let frame = &stack_trace["frames"][0];
        assert_eq!(frame["symbolicated"].as_bool(), Some(true));

        // Should have context_line from the resolved source
        assert!(
            frame.get("context_line").is_some(),
            "Symbolicated frame should include context_line when sourcesContent is available. Frame: {}",
            serde_json::to_string_pretty(&frame).unwrap()
        );

        // Should have pre_context and/or post_context
        let has_pre = frame
            .get("pre_context")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        let has_post = frame
            .get("post_context")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        assert!(
            has_pre || has_post,
            "Should have at least some context lines. Frame: {}",
            serde_json::to_string_pretty(&frame).unwrap()
        );
    }
}
