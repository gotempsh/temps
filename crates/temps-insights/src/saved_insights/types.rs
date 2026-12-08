// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response shapes of saved insights (ADR-126 D10).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_analytics_events::types::requests::{AggregationLevel, PropertyColumn};
use utoipa::{IntoParams, ToSchema};

use crate::impact::{ChangeKind, ImpactMetric};
use crate::retention::RetentionSplitKind;

/// Longest name a saved insight may have, in characters.
pub const MAX_NAME_CHARS: usize = 200;
/// Longest description, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 2_000;
/// Saved insights a project may keep, so the list stays small.
pub const MAX_SAVED_INSIGHTS_PER_PROJECT: u64 = 500;

/// The question a saved insight asks, tagged by `kind`. Windows are
/// relative (`window_days`, `window_hours` back from the time it runs), so a
/// saved insight always answers from current data. Unknown fields are
/// refused, so a misspelt parameter is not silently dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SavedInsightDefinition {
    /// Weekly retention (`get_retention`).
    Retention {
        start_event: Option<String>,
        return_event: Option<String>,
        /// 1 to 12.
        cohorts: Option<u32>,
        /// 1 to 12.
        periods: Option<u32>,
        environment_id: Option<i32>,
        split: Option<RetentionSplitKind>,
        /// Required with the `flag_variant` split.
        flag_key: Option<String>,
    },
    /// Metrics before and after a change (`get_change_impact`).
    Impact {
        change_kind: ChangeKind,
        /// Required except for `instant`.
        change_id: Option<i64>,
        /// Required for `instant`.
        at: Option<DateTime<Utc>>,
        metrics: Option<Vec<ImpactMetric>>,
        goal_id: Option<i32>,
        /// 1 to 168.
        window_hours: Option<i64>,
    },
    /// Ranked causes of a metric's move over the last `window_hours`
    /// (`explain_what_changed`).
    WhatChanged {
        metric: ImpactMetric,
        /// 1 to 168. Default 24.
        window_hours: Option<i64>,
        goal_id: Option<i32>,
        /// 1 to 50.
        limit: Option<u32>,
    },
    /// Why sessions leave a funnel step, over the last `window_days`
    /// (`explain_funnel_drop_off`).
    FunnelDropOff {
        funnel_id: i32,
        /// From 1; not the funnel's last step.
        step: u32,
        /// 1 to 90. Default 30.
        window_days: Option<i64>,
        environment_id: Option<i32>,
    },
    /// Events grouped by one property over the last `window_days`
    /// (`get_property_breakdown`).
    Breakdown {
        group_by: PropertyColumn,
        event_name: Option<String>,
        aggregation_level: Option<AggregationLevel>,
        /// 1 to 90. Default 30.
        window_days: Option<i64>,
        /// 1 to 100. Default 20.
        limit: Option<u32>,
        environment_id: Option<i32>,
        /// Only custom events: none without a name, and no page views, page
        /// leaves or heartbeats. The population of the console's Events page.
        #[serde(default)]
        custom_events_only: Option<bool>,
    },
}

impl SavedInsightDefinition {
    /// The `kind` tag, as stored in the `kind` column.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Retention { .. } => "retention",
            Self::Impact { .. } => "impact",
            Self::WhatChanged { .. } => "what_changed",
            Self::FunnelDropOff { .. } => "funnel_drop_off",
            Self::Breakdown { .. } => "breakdown",
        }
    }

    /// The `operation_id` of the endpoint that answers it.
    pub fn operation_id(&self) -> &'static str {
        match self {
            Self::Retention { .. } => "get_retention",
            Self::Impact { .. } => "get_change_impact",
            Self::WhatChanged { .. } => "explain_what_changed",
            Self::FunnelDropOff { .. } => "explain_funnel_drop_off",
            Self::Breakdown { .. } => "get_property_breakdown",
        }
    }
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SavedInsightListQuery {
    /// Only this kind: `retention`, `impact`, `what_changed`,
    /// `funnel_drop_off` or `breakdown`.
    pub kind: Option<String>,
    pub page: Option<u64>,
    /// 1 to 100. Default 20.
    pub page_size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateSavedInsightRequest {
    /// Unique in the project, 1 to 200 characters.
    pub name: String,
    pub description: Option<String>,
    pub definition: SavedInsightDefinition,
}

/// Fields left out keep their value. An empty `description` clears it.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSavedInsightRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    pub definition: Option<SavedInsightDefinition>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SavedInsightResponse {
    pub id: i32,
    pub project_id: i32,
    pub name: String,
    pub description: Option<String>,
    pub definition: SavedInsightDefinition,
    /// The `operation_id` that answers it.
    pub run_operation_id: String,
    /// The GET path, with its windows resolved against the time of this
    /// response, that answers it now.
    pub run_path: String,
    pub created_by: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SavedInsightListResponse {
    /// Most recently created first.
    pub items: Vec<SavedInsightResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub total_pages: u64,
}
