// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A project's performance detector thresholds, on its
//! `error_project_settings` row; a project without a row uses the defaults.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use super::detectors::DetectorSettings;
use super::n_plus_one::{NPlusOneThresholds, N_PLUS_ONE_MIN_REPEATS, N_PLUS_ONE_MIN_TOTAL_MS};
use crate::services::types::ErrorTrackingError;

/// Fewest iterations a project may require of a loop.
pub const MIN_N_PLUS_ONE_REPEATS: i32 = 2;
/// Most iterations a project may require of a loop.
pub const MAX_N_PLUS_ONE_REPEATS: i32 = 100;
/// Longest duration floor a project may set, in milliseconds.
pub const MAX_N_PLUS_ONE_TOTAL_MS: i32 = 60_000;

/// A project's thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerformanceThresholds {
    /// Iterations in a row that make a loop an N+1.
    pub n_plus_one_min_repeats: i32,
    /// Milliseconds the loop's queries must add up to.
    pub n_plus_one_min_total_ms: i32,
}

impl Default for PerformanceThresholds {
    fn default() -> Self {
        Self {
            n_plus_one_min_repeats: N_PLUS_ONE_MIN_REPEATS as i32,
            n_plus_one_min_total_ms: N_PLUS_ONE_MIN_TOTAL_MS as i32,
        }
    }
}

impl From<PerformanceThresholds> for DetectorSettings {
    fn from(thresholds: PerformanceThresholds) -> Self {
        Self {
            n_plus_one: NPlusOneThresholds {
                min_repeats: thresholds
                    .n_plus_one_min_repeats
                    .max(MIN_N_PLUS_ONE_REPEATS) as usize,
                min_total_ms: f64::from(thresholds.n_plus_one_min_total_ms.max(0)),
            },
        }
    }
}

impl PerformanceThresholds {
    fn validate(&self) -> Result<(), ErrorTrackingError> {
        if !(MIN_N_PLUS_ONE_REPEATS..=MAX_N_PLUS_ONE_REPEATS).contains(&self.n_plus_one_min_repeats)
        {
            return Err(ErrorTrackingError::Validation(format!(
                "n_plus_one_min_repeats must be {MIN_N_PLUS_ONE_REPEATS} to \
                 {MAX_N_PLUS_ONE_REPEATS}, not {}",
                self.n_plus_one_min_repeats
            )));
        }
        if !(0..=MAX_N_PLUS_ONE_TOTAL_MS).contains(&self.n_plus_one_min_total_ms) {
            return Err(ErrorTrackingError::Validation(format!(
                "n_plus_one_min_total_ms must be 0 to {MAX_N_PLUS_ONE_TOTAL_MS}, not {}",
                self.n_plus_one_min_total_ms
            )));
        }
        Ok(())
    }
}

/// The project's thresholds; the defaults when it never changed them.
pub async fn performance_thresholds<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
) -> Result<PerformanceThresholds, ErrorTrackingError> {
    let defaults = PerformanceThresholds::default();
    let row = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT COALESCE(s.n_plus_one_min_repeats, $2) AS repeats, \
                    COALESCE(s.n_plus_one_min_total_ms, $3) AS total_ms \
             FROM projects p LEFT JOIN error_project_settings s ON s.project_id = p.id \
             WHERE p.id = $1",
            [
                project_id.into(),
                defaults.n_plus_one_min_repeats.into(),
                defaults.n_plus_one_min_total_ms.into(),
            ],
        ))
        .await?
        .ok_or(ErrorTrackingError::ProjectNotFound { project_id })?;
    Ok(PerformanceThresholds {
        n_plus_one_min_repeats: row.try_get("", "repeats")?,
        n_plus_one_min_total_ms: row.try_get("", "total_ms")?,
    })
}

/// Save the project's thresholds; they apply from the next scan.
pub async fn set_performance_thresholds<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    thresholds: PerformanceThresholds,
) -> Result<PerformanceThresholds, ErrorTrackingError> {
    thresholds.validate()?;
    let written = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_project_settings \
                 (project_id, n_plus_one_min_repeats, n_plus_one_min_total_ms) \
             SELECT id, $2, $3 FROM projects WHERE id = $1 \
             ON CONFLICT (project_id) DO UPDATE \
             SET n_plus_one_min_repeats = EXCLUDED.n_plus_one_min_repeats, \
                 n_plus_one_min_total_ms = EXCLUDED.n_plus_one_min_total_ms, \
                 updated_at = NOW()",
            [
                project_id.into(),
                thresholds.n_plus_one_min_repeats.into(),
                thresholds.n_plus_one_min_total_ms.into(),
            ],
        ))
        .await?;
    if written.rows_affected() == 0 {
        return Err(ErrorTrackingError::ProjectNotFound { project_id });
    }
    Ok(thresholds)
}
