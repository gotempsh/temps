// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The claim a create or a removal of a service holds on its name on this agent.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use std::sync::Arc;
use temps_service_protocol::AdmittedWorkload;

use super::error_response;

/// Names of the services with a create, or a removal, running on this agent.
/// Entries live only while it runs, so the set holds at most one per request
/// in flight.
static CREATES_IN_PROGRESS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);

/// This agent's claim on creating one service name; released on drop, on
/// every path out of the create. A removal holds it as well, so that no create
/// takes the name and its data volume between its check and its last delete.
pub(super) struct CreateInProgress(String);

impl CreateInProgress {
    /// The claim on `name`, or `None` while another request holds it.
    pub(super) fn claim(name: &str) -> Option<Self> {
        let mut names = CREATES_IN_PROGRESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        names
            .insert(name.to_string())
            .then(|| Self(name.to_string()))
    }
}

/// The claim of a create from a workload spec. When the caller of a recreate
/// hangs up, the original container is put back on a task of its own, which
/// removes whatever has the name by then: the claim is held until that has
/// ended, so that it is not a container another create was told it has.
pub(super) struct WorkloadCreateInProgress {
    claim: Option<CreateInProgress>,
    /// The plan whose container is being replaced, while it is.
    pub(super) replacing: Option<Arc<dyn AdmittedWorkload>>,
}

impl WorkloadCreateInProgress {
    pub(super) fn new(claim: CreateInProgress) -> Self {
        Self {
            claim: Some(claim),
            replacing: None,
        }
    }
}

impl Drop for WorkloadCreateInProgress {
    fn drop(&mut self) {
        let (Some(plan), Some(claim)) = (self.replacing.take(), self.claim.take()) else {
            return;
        };
        // Without a runtime nothing is put back either.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                plan.replacement_settled().await;
                drop(claim);
            });
        }
    }
}

/// The answer to a create of `name` while another request holds its claim.
pub(super) fn create_refused(name: &str) -> axum::response::Response {
    tracing::warn!(service = %name, "Refusing a service create: a create or removal for this name is still running");
    error_response(
        StatusCode::CONFLICT,
        format!(
            "A create or removal for service '{name}' is still running on this node (an earlier \
             attempt may be undoing itself); retry in a moment"
        ),
    )
    .into_response()
}

impl Drop for CreateInProgress {
    fn drop(&mut self) {
        CREATES_IN_PROGRESS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}
