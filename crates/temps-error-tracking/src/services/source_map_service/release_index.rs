// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which source maps a release has, by path, read once per release instead
//! of once per stack frame.
//!
//! Symbolication used to ask the database for every candidate path of
//! every frame, several queries a frame, even for a release with no source
//! maps at all, which is most of them. The paths of a release are now read
//! in one query, kept for [`INDEX_TTL`], and matched in memory; only a map
//! that matches is loaded. This service's own writes forget the release they
//! change, so an upload here is seen at once; another instance sees it
//! within the TTL.

use std::sync::Arc;
use std::time::Duration;

use moka::future::Cache;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use tracing::warn;

/// How long a release's paths are reused before they are read again.
pub(super) const INDEX_TTL: Duration = Duration::from_secs(30);

/// Releases whose paths are kept at once.
const INDEX_CAPACITY: u64 = 1024;

/// One stored source map of a release: enough to match a frame to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MapPath {
    pub id: i32,
    pub file_path: String,
}

pub(super) struct ReleaseMapIndex {
    paths: Cache<(i32, String), Arc<Vec<MapPath>>>,
    source_context: Cache<i32, bool>,
}

impl Default for ReleaseMapIndex {
    fn default() -> Self {
        Self {
            paths: Cache::builder()
                .max_capacity(INDEX_CAPACITY)
                .time_to_live(INDEX_TTL)
                .build(),
            source_context: Cache::builder()
                .max_capacity(INDEX_CAPACITY)
                .time_to_live(INDEX_TTL)
                .build(),
        }
    }
}

impl ReleaseMapIndex {
    /// The source maps of `release` in `project_id`, lowest id first. A read
    /// that fails is not kept, and answers "none", as a failed lookup always
    /// did: the frame stays as sent.
    pub(super) async fn paths(
        &self,
        db: &DatabaseConnection,
        project_id: i32,
        release: &str,
    ) -> Arc<Vec<MapPath>> {
        let key = (project_id, release.to_string());
        if let Some(paths) = self.paths.get(&key).await {
            return paths;
        }
        let rows = db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id, file_path FROM source_maps \
                 WHERE project_id = $1 AND release = $2 ORDER BY id",
                [project_id.into(), release.into()],
            ))
            .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                warn!(project_id, release, %error, "Could not list the source maps of a release; frames stay as sent");
                return Arc::default();
            }
        };
        let paths: Vec<MapPath> = rows
            .into_iter()
            .filter_map(|row| {
                Some(MapPath {
                    id: row.try_get("", "id").ok()?,
                    file_path: row.try_get("", "file_path").ok()?,
                })
            })
            .collect();
        let paths = Arc::new(paths);
        self.paths.insert(key, paths.clone()).await;
        paths
    }

    /// Forget one release, after a write that changed its maps.
    pub(super) async fn forget(&self, project_id: i32, release: &str) {
        self.paths
            .invalidate(&(project_id, release.to_string()))
            .await;
    }

    /// Forget every release, after a write that changed several.
    pub(super) fn forget_all(&self) {
        self.paths.invalidate_all();
    }

    /// Whether native source context is on for `project_id`, read through
    /// `read` at most once per [`INDEX_TTL`].
    pub(super) async fn source_context_enabled<F>(&self, project_id: i32, read: F) -> bool
    where
        F: std::future::Future<Output = Option<bool>>,
    {
        if let Some(enabled) = self.source_context.get(&project_id).await {
            return enabled;
        }
        match read.await {
            Some(enabled) => {
                self.source_context.insert(project_id, enabled).await;
                enabled
            }
            None => false,
        }
    }
}

/// The map stored at exactly `candidate`.
pub(super) fn exact<'a>(paths: &'a [MapPath], candidate: &str) -> Option<&'a MapPath> {
    paths.iter().find(|path| path.file_path == candidate)
}

/// The map whose path ends in `/{filename}`, for a frame that names only a
/// file; the lowest id when several do.
pub(super) fn by_basename<'a>(paths: &'a [MapPath], filename: &str) -> Option<&'a MapPath> {
    let suffix = format!("/{filename}");
    paths.iter().find(|path| path.file_path.ends_with(&suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(id: i32, file_path: &str) -> MapPath {
        MapPath {
            id,
            file_path: file_path.to_string(),
        }
    }

    #[test]
    fn a_candidate_matches_its_exact_path_only() {
        let paths = [
            path(1, "app:///static/js/main.js.map"),
            path(2, "~/main.js"),
        ];
        assert_eq!(exact(&paths, "~/main.js").map(|p| p.id), Some(2));
        assert_eq!(exact(&paths, "main.js"), None);
    }

    #[test]
    fn a_bare_filename_matches_a_path_ending_in_it() {
        let paths = [
            path(3, "app:///a/route.js"),
            path(4, "app:///b/route.js"),
            path(5, "app:///b/myroute.js"),
        ];
        assert_eq!(by_basename(&paths, "route.js").map(|p| p.id), Some(3));
        assert_eq!(by_basename(&paths, "other.js"), None);
    }
}
