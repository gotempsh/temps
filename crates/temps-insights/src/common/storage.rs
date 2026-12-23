// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where this installation keeps the data an insight joins (ADR-126 D2).
//!
//! PostgreSQL always holds every analytics event and every operational row.
//! With ClickHouse enabled, events are also replicated there, and request
//! logs (`proxy_logs`) are written to ClickHouse **only**. A join of request
//! logs with visitors therefore cannot run on PostgreSQL then, and the
//! features that need one report `not_supported_on_backend`.

use crate::error::InsightsError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageProfile {
    /// `proxy_logs` live in ClickHouse, not PostgreSQL.
    pub request_logs_in_clickhouse: bool,
    /// Analytics events are replicated to ClickHouse.
    pub events_in_clickhouse: bool,
}

impl StorageProfile {
    pub fn postgres_only() -> Self {
        Self::default()
    }

    pub fn clickhouse() -> Self {
        Self {
            request_logs_in_clickhouse: true,
            events_in_clickhouse: true,
        }
    }

    /// `Ok` when request logs can be joined to visitors in PostgreSQL.
    pub fn require_request_logs_in_postgres(
        &self,
        project_id: i32,
        feature: &'static str,
    ) -> Result<(), InsightsError> {
        if self.request_logs_in_clickhouse {
            return Err(InsightsError::NotSupportedOnBackend {
                project_id,
                feature,
                backend: "clickhouse",
                reason:
                    "request logs are stored in ClickHouse, which holds no visitors to join them to"
                        .into(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_visitor_request_joins_need_request_logs_in_postgres() {
        assert!(StorageProfile::postgres_only()
            .require_request_logs_in_postgres(1, "Latency")
            .is_ok());
        let error = StorageProfile::clickhouse()
            .require_request_logs_in_postgres(1, "Latency")
            .unwrap_err();
        assert!(matches!(
            error,
            InsightsError::NotSupportedOnBackend {
                backend: "clickhouse",
                ..
            }
        ));
    }
}
