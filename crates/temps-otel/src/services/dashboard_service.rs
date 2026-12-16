// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Service for per-project saved metric dashboards.
//!
//! Dashboards are Postgres config/metadata (the `metric_dashboards` table), so
//! this service owns its own `Arc<DatabaseConnection>` rather than going through
//! the ClickHouse/TimescaleDB-backed `OtelStorage` trait used by `OtelService`.
//!
//! The persisted `layout` column is a `serde_json::Value`, but the API surface
//! and validation always go through the typed [`DashboardLayout`] struct: the
//! service converts at the boundary via `serde_json::to_value` /
//! `serde_json::from_value`, exactly as `restore_runs` does for its typed
//! payloads. No bare `serde_json::Value` ever crosses the handler boundary.

use std::sync::Arc;

use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use temps_entities::metric_dashboards::{ActiveModel, Column, Entity, Model};

use crate::error::OtelError;

/// The allowlisted aggregations a tile may request.
///
/// Mirrors the keyword/quantile forms accepted by `MetricAggregation::parse`
/// (`avg|sum|min|max|count|rate` plus `p50|p90|p95|p99`).
const ALLOWED_AGGREGATIONS: &[&str] = &[
    "avg", "sum", "min", "max", "count", "rate", "p50", "p90", "p95", "p99",
];

/// Upper bounds to prevent unbounded payloads (storage / render DoS).
const MAX_NAME_LEN: usize = 200;
const MAX_SECTIONS: usize = 50;
const MAX_TILES_PER_SECTION: usize = 50;
const MAX_METRIC_NAME_LEN: usize = 256;
const MAX_TILE_LABEL_FILTERS: usize = 10;
const MAX_TILE_LABEL_VALUE_LEN: usize = 500;
const MAX_TILE_GROUP_BY: usize = 2;

/// A single metric tile within a dashboard section.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct DashboardTile {
    /// Stable client-generated tile id (used as a React key / for reordering).
    pub id: String,
    /// The metric name to chart (e.g. `http.server.duration`).
    pub metric_name: String,
    /// Aggregation applied per bucket: one of
    /// `avg|sum|min|max|count|rate|p50|p90|p95|p99`.
    pub aggregation: String,
    /// Optional display title; falls back to the metric name in the UI.
    pub title: Option<String>,
    /// AND-combined label equality filters: `[["key","value"],…]`. Empty = no
    /// filtering. Max 10 pairs; keys must match `[a-zA-Z0-9_.:-]`; values
    /// capped at 500 characters. Not yet wired into the tile query path
    /// (Phase 1 ADR-026 — field round-trips and validates; query wiring is
    /// a separate frontend task).
    #[serde(default)]
    pub label_filters: Vec<(String, String)>,
    /// Label keys to break the metric down by (group-by / multi-series view).
    /// Empty = single aggregated series (current behavior). Max 2 keys — more
    /// dimensions are unreadable in a chart (ADR-026 Phase 2). Each key must
    /// match `[a-zA-Z0-9_.:-]`. Wired directly to `MetricQuery.group_by` by
    /// the tile query path (separate frontend task).
    #[serde(default)]
    pub group_by: Vec<String>,
    /// What the tile charts: the metric above (the default), or a saved log
    /// search over time (ADR 108 D1). A log tile ignores `metric_name`,
    /// `aggregation`, `label_filters` and `group_by`.
    #[serde(default)]
    pub source: DashboardTileSource,
}

/// The series a tile charts.
#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DashboardTileSource {
    /// An OTel metric, named by the tile's `metric_name`.
    #[default]
    Metric,
    /// A saved log search of the dashboard's project, charted by
    /// `GET /projects/{project_id}/logs/saved-searches/{id}/series`.
    Logs {
        saved_search_id: i32,
        /// `count` (lines per bucket), or `avg`, `sum`, `max`, `p50`, `p95`,
        /// `p99` or `count_distinct` followed by `:<attribute>`.
        #[serde(default = "default_log_tile_metric")]
        metric: String,
    },
}

fn default_log_tile_metric() -> String {
    "count".to_string()
}

const LOG_TILE_FUNCTIONS: &[&str] = &["count_distinct", "avg", "sum", "max", "p50", "p95", "p99"];

/// Longest attribute key the line index accepts.
const MAX_LOG_ATTRIBUTE_KEY_BYTES: usize = 64;

/// The line index's attribute key grammar, `[A-Za-z_][A-Za-z0-9_.]{0,63}`.
/// A key the index would refuse must be refused when the tile is saved, not
/// every time it loads.
fn is_log_attribute_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_LOG_ATTRIBUTE_KEY_BYTES
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'.')
}

/// `count`, or `<fn>:<attribute>` with an attribute name an index can hold.
fn validate_log_tile_metric(tile_id: &str, metric: &str) -> Result<(), OtelError> {
    if metric == "count" {
        return Ok(());
    }
    let valid = metric.split_once(':').is_some_and(|(function, attr)| {
        LOG_TILE_FUNCTIONS.contains(&function) && is_log_attribute_key(attr)
    });
    if valid {
        Ok(())
    } else {
        Err(OtelError::Validation {
            message: format!(
                "Tile '{tile_id}' log metric '{metric}' is not 'count' or one of {} followed by \
                 ':<attribute>'",
                LOG_TILE_FUNCTIONS.join(", ")
            ),
        })
    }
}

/// A titled group of tiles within a dashboard.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct DashboardSection {
    /// Stable client-generated section id.
    pub id: String,
    /// Section heading.
    pub title: String,
    /// Tiles rendered within this section.
    pub tiles: Vec<DashboardTile>,
}

/// The typed layout persisted (as JSONB) in `metric_dashboards.layout`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct DashboardLayout {
    /// Ordered sections that make up the dashboard.
    pub sections: Vec<DashboardSection>,
}

impl DashboardLayout {
    /// Validate every tile's aggregation against the allowlist.
    ///
    /// Returns [`OtelError::Validation`] on the first invalid aggregation so the
    /// caller surfaces a 400 rather than persisting an un-renderable tile.
    pub fn validate(&self) -> Result<(), OtelError> {
        if self.sections.len() > MAX_SECTIONS {
            return Err(OtelError::Validation {
                message: format!(
                    "Too many sections ({}, max {MAX_SECTIONS})",
                    self.sections.len()
                ),
            });
        }
        for section in &self.sections {
            if section.tiles.len() > MAX_TILES_PER_SECTION {
                return Err(OtelError::Validation {
                    message: format!(
                        "Section '{}' has too many tiles ({}, max {MAX_TILES_PER_SECTION})",
                        section.title,
                        section.tiles.len()
                    ),
                });
            }
            for tile in &section.tiles {
                if let DashboardTileSource::Logs {
                    saved_search_id,
                    metric,
                } = &tile.source
                {
                    if *saved_search_id <= 0 {
                        return Err(OtelError::Validation {
                            message: format!(
                                "Tile '{}' needs a saved log search id (got {saved_search_id})",
                                tile.id
                            ),
                        });
                    }
                    validate_log_tile_metric(&tile.id, metric)?;
                }
                if tile.metric_name.len() > MAX_METRIC_NAME_LEN {
                    return Err(OtelError::Validation {
                        message: format!("Tile metric_name exceeds {MAX_METRIC_NAME_LEN} chars"),
                    });
                }
                let agg = tile.aggregation.trim().to_ascii_lowercase();
                if !ALLOWED_AGGREGATIONS.contains(&agg.as_str()) {
                    return Err(OtelError::Validation {
                        message: format!(
                            "Invalid tile aggregation '{}' (allowed: {})",
                            tile.aggregation,
                            ALLOWED_AGGREGATIONS.join(", ")
                        ),
                    });
                }
                if tile.label_filters.len() > MAX_TILE_LABEL_FILTERS {
                    return Err(OtelError::Validation {
                        message: format!(
                            "Tile '{}' has too many label filters ({}, max {MAX_TILE_LABEL_FILTERS})",
                            tile.id,
                            tile.label_filters.len()
                        ),
                    });
                }
                for (key, value) in &tile.label_filters {
                    if temps_metrics::validate_metric_name(key).is_err() {
                        return Err(OtelError::Validation {
                            message: format!(
                                "Tile '{}' label filter key '{key}' contains characters outside the allowed set [a-zA-Z0-9_.:-]",
                                tile.id
                            ),
                        });
                    }
                    if value.len() > MAX_TILE_LABEL_VALUE_LEN {
                        return Err(OtelError::Validation {
                            message: format!(
                                "Tile '{}' label filter value for key '{key}' exceeds {MAX_TILE_LABEL_VALUE_LEN} characters",
                                tile.id
                            ),
                        });
                    }
                }
                if tile.group_by.len() > MAX_TILE_GROUP_BY {
                    return Err(OtelError::Validation {
                        message: format!(
                            "Tile '{}' has too many group_by keys ({}, max {MAX_TILE_GROUP_BY})",
                            tile.id,
                            tile.group_by.len()
                        ),
                    });
                }
                for key in &tile.group_by {
                    if temps_metrics::validate_metric_name(key).is_err() {
                        return Err(OtelError::Validation {
                            message: format!(
                                "Tile '{}' group_by key '{key}' contains characters outside the allowed set [a-zA-Z0-9_.:-]",
                                tile.id
                            ),
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

impl DashboardLayout {
    /// The saved log searches the layout's tiles chart, deduplicated.
    pub fn saved_search_ids(&self) -> Vec<i32> {
        let mut ids: Vec<i32> = self
            .sections
            .iter()
            .flat_map(|section| &section.tiles)
            .filter_map(|tile| match tile.source {
                DashboardTileSource::Logs {
                    saved_search_id, ..
                } => Some(saved_search_id),
                DashboardTileSource::Metric => None,
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

/// Validate a dashboard name (non-empty after trim, within the length cap).
fn validate_name(name: &str) -> Result<(), OtelError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(OtelError::Validation {
            message: "Dashboard name cannot be empty".to_string(),
        });
    }
    if trimmed.len() > MAX_NAME_LEN {
        return Err(OtelError::Validation {
            message: format!("Dashboard name exceeds {MAX_NAME_LEN} characters"),
        });
    }
    Ok(())
}

/// Service managing CRUD over `metric_dashboards`.
pub struct MetricDashboardService {
    db: Arc<DatabaseConnection>,
}

impl MetricDashboardService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// List dashboards for a project, newest first, paginated.
    ///
    /// Returns `(items, total)` where `total` is the unpaginated count.
    pub async fn list(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<Model>, u64), OtelError> {
        let page = temps_core::pagination::clamp_page(page);
        let page_size = temps_core::pagination::clamp_page_size(page_size);
        let paginator = Entity::find()
            .filter(Column::ProjectId.eq(project_id))
            .order_by_desc(Column::CreatedAt)
            .paginate(self.db.as_ref(), page_size);
        let total = paginator.num_items().await?;
        let items = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;
        Ok((items, total))
    }

    /// A log tile may only chart a saved search of the dashboard's project.
    /// One query for every log tile of the layout.
    async fn ensure_saved_searches_in_project(
        &self,
        project_id: i32,
        layout: &DashboardLayout,
    ) -> Result<(), OtelError> {
        use temps_entities::log_saved_searches;
        let ids = layout.saved_search_ids();
        if ids.is_empty() {
            return Ok(());
        }
        let found: Vec<i32> = log_saved_searches::Entity::find()
            .select_only()
            .column(log_saved_searches::Column::Id)
            .filter(log_saved_searches::Column::ProjectId.eq(project_id))
            .filter(log_saved_searches::Column::Id.is_in(ids.clone()))
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        if let Some(missing) = ids.iter().find(|id| !found.contains(id)) {
            return Err(OtelError::Validation {
                message: format!(
                    "Saved log search {missing} not found in project {project_id}; a dashboard \
                     tile can only chart a saved search of its own project"
                ),
            });
        }
        Ok(())
    }

    /// Create a dashboard. Validates the layout before persisting.
    pub async fn create(
        &self,
        project_id: i32,
        name: String,
        layout: DashboardLayout,
    ) -> Result<Model, OtelError> {
        validate_name(&name)?;
        layout.validate()?;
        self.ensure_saved_searches_in_project(project_id, &layout)
            .await?;

        let layout_value = serde_json::to_value(&layout)?;
        let model = ActiveModel {
            project_id: Set(project_id),
            name: Set(name.trim().to_string()),
            layout: Set(layout_value),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await?;
        Ok(model)
    }

    /// Fetch a single dashboard by id, SCOPED to `project_id`.
    ///
    /// Filtering by project_id (not a bare primary key) prevents a caller
    /// operating in one project from reading another project's dashboard by
    /// guessing its id (cross-tenant IDOR).
    pub async fn get(&self, project_id: i32, id: i32) -> Result<Model, OtelError> {
        Entity::find_by_id(id)
            .filter(Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(OtelError::DashboardNotFound { dashboard_id: id })
    }

    /// Update a dashboard (scoped to `project_id`). Validates supplied fields.
    pub async fn update(
        &self,
        project_id: i32,
        id: i32,
        name: Option<String>,
        layout: Option<DashboardLayout>,
    ) -> Result<Model, OtelError> {
        // Ensure the row exists AND belongs to the project (typed 404 otherwise).
        let existing = self.get(project_id, id).await?;

        if let Some(ref n) = name {
            validate_name(n)?;
        }
        if let Some(ref l) = layout {
            l.validate()?;
            self.ensure_saved_searches_in_project(project_id, l).await?;
        }

        let mut active: ActiveModel = existing.into();
        if let Some(n) = name {
            active.name = Set(n.trim().to_string());
        }
        if let Some(l) = layout {
            active.layout = Set(serde_json::to_value(&l)?);
        }
        let model = active.update(self.db.as_ref()).await?;
        Ok(model)
    }

    /// Delete a dashboard (scoped to `project_id`). Returns
    /// [`OtelError::DashboardNotFound`] when no matching row was removed.
    pub async fn delete(&self, project_id: i32, id: i32) -> Result<(), OtelError> {
        let result = Entity::delete_many()
            .filter(Column::Id.eq(id))
            .filter(Column::ProjectId.eq(project_id))
            .exec(self.db.as_ref())
            .await?;
        if result.rows_affected == 0 {
            return Err(OtelError::DashboardNotFound { dashboard_id: id });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;
    use temps_core::DBDateTime;

    /// Build a MockRow representing a `COUNT(*) AS num_items` result for the
    /// sea-orm paginator. `num_items()` reads `try_get::<i64>("", "num_items")`.
    fn count_row(n: i64) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        m.insert("num_items".to_string(), Value::BigInt(Some(n)));
        m
    }

    fn sample_layout() -> DashboardLayout {
        DashboardLayout {
            sections: vec![DashboardSection {
                id: "s1".to_string(),
                title: "Overview".to_string(),
                tiles: vec![DashboardTile {
                    id: "t1".to_string(),
                    metric_name: "http.server.duration".to_string(),
                    aggregation: "p95".to_string(),
                    title: Some("Latency".to_string()),
                    label_filters: vec![],
                    group_by: vec![],
                    source: DashboardTileSource::Metric,
                }],
            }],
        }
    }

    fn sample_model(id: i32) -> Model {
        let now: DBDateTime = chrono::Utc::now();
        Model {
            id,
            project_id: 7,
            name: "My Dashboard".to_string(),
            layout: serde_json::to_value(sample_layout()).unwrap(),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn test_create_success() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_model(1)]])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        let result = service
            .create(7, "My Dashboard".to_string(), sample_layout())
            .await;

        assert!(result.is_ok());
        let model = result.unwrap();
        assert_eq!(model.id, 1);
        assert_eq!(model.project_id, 7);
        assert_eq!(model.name, "My Dashboard");
    }

    #[tokio::test]
    async fn test_create_empty_name_validation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        let result = service.create(7, "   ".to_string(), sample_layout()).await;

        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_create_bad_aggregation_validation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        let mut layout = sample_layout();
        layout.sections[0].tiles[0].aggregation = "median".to_string();

        let result = service.create(7, "Dash".to_string(), layout).await;
        assert!(matches!(result.unwrap_err(), OtelError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_get_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        let result = service.get(7, 999).await;
        assert!(matches!(
            result.unwrap_err(),
            OtelError::DashboardNotFound { dashboard_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_update_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        let result = service
            .update(7, 999, Some("New Name".to_string()), None)
            .await;
        assert!(matches!(
            result.unwrap_err(),
            OtelError::DashboardNotFound { dashboard_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_delete_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        let result = service.delete(7, 999).await;
        assert!(matches!(
            result.unwrap_err(),
            OtelError::DashboardNotFound { dashboard_id: 999 }
        ));
    }

    #[tokio::test]
    async fn test_delete_success() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        let result = service.delete(7, 1).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_list_pagination_caps_page_size() {
        // Sea-ORM paginator: num_items (COUNT) first, then fetch_page (SELECT).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(2)]])
            .append_query_results(vec![vec![sample_model(1), sample_model(2)]])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));

        // Request an over-cap page_size; should be clamped to 100 internally.
        let result = service.list(7, Some(1), Some(10_000)).await;
        assert!(result.is_ok());
        let (items, total) = result.unwrap();
        assert_eq!(total, 2);
        assert_eq!(items.len(), 2);
    }

    /// #2435: `page_size=0` and `page=0` never reach the paginator as zero.
    #[tokio::test]
    async fn test_list_serves_a_zero_page_size_without_panicking() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![count_row(0)]])
            .append_query_results(vec![Vec::<Model>::new()])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));
        let (items, total) = service
            .list(7, Some(0), Some(0))
            .await
            .expect("a zero page and page size are served");
        assert_eq!((items.len(), total), (0, 0));
    }

    #[test]
    fn test_tile_label_filters_valid_passes() {
        let mut layout = sample_layout();
        layout.sections[0].tiles[0].label_filters = vec![
            ("region".to_string(), "eu-west".to_string()),
            ("endpoint".to_string(), "/checkout".to_string()),
        ];
        assert!(layout.validate().is_ok());
    }

    #[test]
    fn test_tile_label_filters_too_many_rejected() {
        let mut layout = sample_layout();
        layout.sections[0].tiles[0].label_filters = (0..11)
            .map(|i| (format!("key{i}"), format!("val{i}")))
            .collect();
        assert!(matches!(
            layout.validate(),
            Err(OtelError::Validation { .. })
        ));
    }

    #[test]
    fn test_tile_label_filters_invalid_key_rejected() {
        let mut layout = sample_layout();
        layout.sections[0].tiles[0].label_filters =
            vec![("bad key!".to_string(), "value".to_string())];
        assert!(matches!(
            layout.validate(),
            Err(OtelError::Validation { .. })
        ));
    }

    #[test]
    fn test_tile_label_filters_value_too_long_rejected() {
        let mut layout = sample_layout();
        layout.sections[0].tiles[0].label_filters = vec![("region".to_string(), "x".repeat(501))];
        assert!(matches!(
            layout.validate(),
            Err(OtelError::Validation { .. })
        ));
    }

    #[test]
    fn test_tile_label_filters_deserializes_with_serde_default() {
        // A tile JSON without `label_filters` should deserialize to empty vec.
        let json = r#"{"id":"t1","metric_name":"foo","aggregation":"avg"}"#;
        let tile: DashboardTile = serde_json::from_str(json).unwrap();
        assert!(tile.label_filters.is_empty());
    }

    // --- group_by validation tests (Phase 2 ADR-026) ---

    #[test]
    fn test_tile_group_by_valid_passes() {
        let mut layout = sample_layout();
        layout.sections[0].tiles[0].group_by = vec!["region".to_string(), "endpoint".to_string()];
        assert!(layout.validate().is_ok());
    }

    #[test]
    fn test_tile_group_by_too_many_rejected() {
        let mut layout = sample_layout();
        // 3 keys exceeds the max of 2.
        layout.sections[0].tiles[0].group_by = vec![
            "region".to_string(),
            "endpoint".to_string(),
            "status_code".to_string(),
        ];
        assert!(matches!(
            layout.validate(),
            Err(OtelError::Validation { .. })
        ));
    }

    #[test]
    fn test_tile_group_by_invalid_key_rejected() {
        let mut layout = sample_layout();
        layout.sections[0].tiles[0].group_by = vec!["bad key!".to_string()];
        assert!(matches!(
            layout.validate(),
            Err(OtelError::Validation { .. })
        ));
    }

    #[test]
    fn test_tile_group_by_deserializes_with_serde_default() {
        // A tile JSON without `group_by` should deserialize to an empty vec —
        // existing persisted tiles must round-trip without modification.
        let json = r#"{"id":"t1","metric_name":"foo","aggregation":"avg"}"#;
        let tile: DashboardTile = serde_json::from_str(json).unwrap();
        assert!(tile.group_by.is_empty());
    }

    // ── Log tiles (ADR 108 D1) ──────────────────────────────────────────

    fn log_layout(saved_search_id: i32, metric: &str) -> DashboardLayout {
        let mut layout = sample_layout();
        layout.sections[0].tiles[0].source = DashboardTileSource::Logs {
            saved_search_id,
            metric: metric.to_string(),
        };
        layout.sections[0].tiles[0].aggregation = "count".to_string();
        layout
    }

    #[test]
    fn a_tile_without_a_source_is_a_metric_tile() {
        let tile: DashboardTile = serde_json::from_value(serde_json::json!({
            "id": "t1", "metric_name": "http.server.duration", "aggregation": "p95", "title": null
        }))
        .expect("an existing layout still decodes");
        assert_eq!(tile.source, DashboardTileSource::Metric);
    }

    #[test]
    fn a_log_tile_round_trips_and_defaults_to_a_count() {
        let tile: DashboardTile = serde_json::from_value(serde_json::json!({
            "id": "t1", "metric_name": "", "aggregation": "count", "title": "Payment errors",
            "source": { "kind": "logs", "saved_search_id": 4 }
        }))
        .expect("decodes");
        assert_eq!(
            tile.source,
            DashboardTileSource::Logs {
                saved_search_id: 4,
                metric: "count".to_string()
            }
        );
    }

    #[test]
    fn log_tile_metrics_are_validated() {
        for ok in [
            "count",
            "p95:duration_ms",
            "avg:http.status",
            "count_distinct:user_id",
        ] {
            assert!(log_layout(4, ok).validate().is_ok(), "{ok}");
        }
        for bad in [
            "p95",
            "median:duration_ms",
            "avg:",
            "avg:has space",
            "sum:a\nb",
            // Metric-name syntax the line index refuses.
            "avg:request-time",
            "avg:9lives",
            "max:a/b",
        ] {
            assert!(log_layout(4, bad).validate().is_err(), "{bad}");
        }
        let longest = format!("sum:_{}", "a".repeat(63));
        assert!(log_layout(4, &longest).validate().is_ok());
        let too_long = format!("sum:_{}", "a".repeat(64));
        assert!(log_layout(4, &too_long).validate().is_err());
        assert!(log_layout(0, "count").validate().is_err());
    }

    #[test]
    fn a_layout_lists_each_charted_saved_search_once() {
        let mut layout = log_layout(4, "count");
        let mut second = layout.sections[0].tiles[0].clone();
        second.id = "t2".to_string();
        layout.sections[0].tiles.push(second);
        let mut metric = sample_layout().sections[0].tiles[0].clone();
        metric.id = "t3".to_string();
        layout.sections[0].tiles.push(metric);
        assert_eq!(layout.saved_search_ids(), vec![4]);
    }

    #[tokio::test]
    async fn a_dashboard_cannot_chart_another_projects_saved_search() {
        // The ownership query finds nothing in this project.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection();
        let service = MetricDashboardService::new(Arc::new(db));
        let error = service
            .create(7, "Logs".to_string(), log_layout(4, "count"))
            .await
            .expect_err("a foreign saved search is refused");
        assert!(
            error
                .to_string()
                .contains("Saved log search 4 not found in project 7"),
            "{error}"
        );
    }
}
