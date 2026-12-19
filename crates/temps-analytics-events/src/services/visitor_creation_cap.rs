// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One per-project budget for creating `visitor` rows from client-supplied
//! ids, shared by every ingest path that creates them on a lookup miss
//! (events and Speed samples), so no path is a way around it.

use temps_analytics::AnalyticsIngestRateLimiter;

/// Cap on new `visitor` rows created per project per minute via a lookup
/// miss. Before ADR-040, `visitor_id` only ever came from a server-issued
/// cookie, so row creation was bounded by real traffic. On the keyed path it
/// is a client-supplied string, so an attacker within their ingest key's own
/// request-rate budget could still mint one new `visitor` row per request
/// forever by varying it; this bounds that growth independent of, and in
/// addition to, the ingest key's rate limit. Keyed by `project_id` (bounded
/// cardinality) rather than by key or IP, so it caps total storage growth per
/// project regardless of how many ingest keys or paths target it.
pub const MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE: i32 = 120;

/// The shared budget behind [`MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE`].
/// Cloning shares the budget: every clone counts against the same window.
#[derive(Debug, Clone, Default)]
pub struct VisitorCreationCap {
    limiter: AnalyticsIngestRateLimiter,
}

impl VisitorCreationCap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether one more `visitor` row may be created for `project_id` now.
    /// An allowed call counts against the project's budget.
    pub async fn allow(&self, project_id: i32) -> bool {
        self.limiter
            .check(project_id, Some(MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clones_share_one_budget_per_project() {
        let events = VisitorCreationCap::new();
        let speed = events.clone();
        for _ in 0..MAX_NEW_VISITORS_PER_PROJECT_PER_MINUTE {
            assert!(events.allow(1).await);
        }
        assert!(
            !speed.allow(1).await,
            "a clone must see the budget the other path used up"
        );
        assert!(speed.allow(2).await, "another project has its own budget");
    }
}
