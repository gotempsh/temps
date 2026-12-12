// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Anonymous product telemetry for sandboxes: how many are created, from
//! which path, on which backend, how they end. Only the closed labels of
//! [`temps_core::telemetry::usage`] are sent; names, images, repositories,
//! ports and error messages stay on the instance.
//!
//! Volume is one event per create and one per destroy, never per request. The
//! preview milestone is reported once per instance.

use std::sync::Arc;

use temps_core::telemetry::usage::{
    PlacementLabel, SandboxBackendLabel, SandboxCreateFailed, SandboxCreated, SandboxDestroyReason,
    SandboxDestroyed, SandboxEgressLabel, SandboxLifecycleLabel, SandboxOrigin, SandboxSeed,
};
use temps_core::telemetry::{
    OperationFailureCode, TelemetryEvent, TelemetryEventKind, TelemetryReporter,
};
use temps_entities::sandboxes;
use temps_workload::egress::EgressMode;

use super::{CreateSandboxRequest, DestroyMode, SandboxLifecycle, SandboxService, SandboxSource};
use crate::error::SandboxError;

/// Milestone key of [`TelemetryEventKind::SandboxFirstPreviewUrl`].
const FIRST_PREVIEW_URL_MILESTONE: &str = "sandbox_first_preview_url";

/// What a create request says about itself, captured before the request is
/// consumed so a failed create is reported with the same labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CreateFacts {
    lifecycle: SandboxLifecycleLabel,
    origin: SandboxOrigin,
    seed: SandboxSeed,
    attached_to_project: bool,
    egress: SandboxEgressLabel,
}

impl CreateFacts {
    pub(super) fn of(req: &CreateSandboxRequest) -> Self {
        let lifecycle = match req.lifecycle.as_deref().map(SandboxLifecycle::parse) {
            Some(Ok(SandboxLifecycle::Workspace)) => SandboxLifecycleLabel::Workspace,
            // An unparseable value fails the create; report the default.
            _ => SandboxLifecycleLabel::Ephemeral,
        };
        let origin = if req.host_work_dir_override.is_some() {
            SandboxOrigin::ApplicationWorkspace
        } else if req.enforce_operator_limits {
            SandboxOrigin::Api
        } else {
            SandboxOrigin::Internal
        };
        let seed = if req.from_snapshot_artifact.is_some() {
            SandboxSeed::Snapshot
        } else {
            match (&req.source, req.project_id) {
                (Some(SandboxSource::Git { .. }), _) => SandboxSeed::Git,
                (Some(SandboxSource::Tarball { .. }), _) => SandboxSeed::Tarball,
                (None, Some(_)) => SandboxSeed::Project,
                (None, None) => SandboxSeed::Empty,
            }
        };
        let egress = match req.egress_policy.mode {
            EgressMode::Internet => SandboxEgressLabel::Internet,
            EgressMode::Restricted => SandboxEgressLabel::Restricted,
        };
        Self {
            lifecycle,
            origin,
            seed,
            attached_to_project: req.project_id.is_some(),
            egress,
        }
    }

    /// The event for a create that finished with `row`.
    pub(super) fn created(self, row: &sandboxes::Model) -> SandboxCreated {
        // A project only seeds the work dir by cloning its repository, which
        // records `source_repo_url`; a project without one (a manual or
        // image project) leaves it empty and stays attributed only.
        let seed = match self.seed {
            SandboxSeed::Project if row.source_repo_url.is_none() => SandboxSeed::Empty,
            seed => seed,
        };
        SandboxCreated {
            backend: SandboxBackendLabel::from_raw(row.backend.as_deref()),
            lifecycle: self.lifecycle,
            origin: self.origin,
            seed,
            attached_to_project: self.attached_to_project,
            placement: PlacementLabel::from_node_id(row.node_id),
            egress: self.egress,
            timeout_secs: u64::try_from(row.timeout_secs).unwrap_or(0),
        }
    }

    /// The event for a create that failed with `error`.
    pub(super) fn failed(self, error: &SandboxError) -> SandboxCreateFailed {
        SandboxCreateFailed {
            lifecycle: self.lifecycle,
            origin: self.origin,
            seed: self.seed,
            failure: failure_code(error),
        }
    }
}

/// Fixed class of a create failure. Typed variants are mapped directly; the
/// rest are classified from the message locally, and only the class is sent.
fn failure_code(error: &SandboxError) -> OperationFailureCode {
    match error {
        SandboxError::Validation { .. } => OperationFailureCode::InvalidConfiguration,
        SandboxError::NodeNotFound { .. } => OperationFailureCode::NoEligibleNode,
        other => OperationFailureCode::classify(&other.to_string()),
    }
}

/// Why a destroy happened, from how it was asked for.
pub(super) fn destroy_reason(mode: &DestroyMode<'_>) -> SandboxDestroyReason {
    match mode {
        DestroyMode::Single { .. } => SandboxDestroyReason::User,
        DestroyMode::Evict(_) => SandboxDestroyReason::NodeEviction,
        DestroyMode::Retention { .. } => SandboxDestroyReason::Retention,
        // The destroy that started it could not finish (its node did not
        // answer, or the row could not be written) and reported nothing.
        DestroyMode::FinishRemoval { .. } => SandboxDestroyReason::PendingRemoval,
    }
}

/// The event for `row` destroyed for `reason` at `now`.
pub(super) fn destroyed(
    row: &sandboxes::Model,
    reason: SandboxDestroyReason,
    now: chrono::DateTime<chrono::Utc>,
) -> SandboxDestroyed {
    let lifecycle = match SandboxLifecycle::from_row(row) {
        SandboxLifecycle::Workspace => SandboxLifecycleLabel::Workspace,
        SandboxLifecycle::Ephemeral => SandboxLifecycleLabel::Ephemeral,
    };
    SandboxDestroyed {
        lifecycle,
        reason,
        placement: PlacementLabel::from_node_id(row.node_id),
        age: (now - row.created_at).to_std().unwrap_or_default(),
    }
}

impl SandboxService {
    /// Wires the anonymous product telemetry reporter. Set once; until then
    /// nothing is reported.
    pub fn set_telemetry(&self, reporter: Arc<dyn TelemetryReporter>) {
        let _ = self.telemetry.set(reporter);
    }

    /// Report `event` if a reporter is wired. Fire-and-forget: the reporter
    /// never blocks and applies the operator's opt-out itself.
    pub(super) fn report(&self, event: impl Into<TelemetryEvent>) {
        if let Some(reporter) = self.telemetry.get() {
            reporter.report(event.into());
        }
    }

    /// Report the first preview URL this instance hands out, once.
    pub(super) fn report_first_preview_url(&self) {
        if let Some(reporter) = self.telemetry.get() {
            reporter.report_once(
                FIRST_PREVIEW_URL_MILESTONE,
                TelemetryEvent::new(TelemetryEventKind::SandboxFirstPreviewUrl),
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records every event instead of sending it; honours an on/off switch
    /// the way the real reporter does.
    #[derive(Default)]
    pub(crate) struct RecordingReporter {
        pub(crate) events: Mutex<Vec<TelemetryEvent>>,
        pub(crate) milestones: Mutex<Vec<&'static str>>,
        pub(crate) disabled: bool,
    }

    impl TelemetryReporter for RecordingReporter {
        fn report(&self, event: TelemetryEvent) {
            if self.disabled {
                return;
            }
            self.events.lock().unwrap().push(event);
        }
        fn report_once(&self, milestone: &'static str, event: TelemetryEvent) {
            if self.disabled {
                return;
            }
            let mut seen = self.milestones.lock().unwrap();
            if !seen.contains(&milestone) {
                seen.push(milestone);
                self.events.lock().unwrap().push(event);
            }
        }
        fn is_enabled(&self) -> bool {
            !self.disabled
        }
    }

    fn request() -> CreateSandboxRequest {
        CreateSandboxRequest::default()
    }

    #[test]
    fn facts_label_origin_seed_and_lifecycle() {
        let mut req = request();
        req.enforce_operator_limits = true;
        req.lifecycle = Some("workspace".into());
        req.project_id = Some(7);
        let facts = CreateFacts::of(&req);
        assert_eq!(facts.origin, SandboxOrigin::Api);
        assert_eq!(facts.lifecycle, SandboxLifecycleLabel::Workspace);
        assert_eq!(facts.seed, SandboxSeed::Project);
        assert!(facts.attached_to_project);
        assert_eq!(facts.egress, SandboxEgressLabel::Internet);

        let mut req = request();
        req.source = Some(SandboxSource::Tarball {
            url: "https://files.example.test/private.tgz".into(),
        });
        req.host_work_dir_override = Some("/data/apps/x".into());
        let facts = CreateFacts::of(&req);
        assert_eq!(facts.origin, SandboxOrigin::ApplicationWorkspace);
        assert_eq!(facts.seed, SandboxSeed::Tarball);
        assert!(!facts.attached_to_project);

        let mut req = request();
        req.lifecycle = Some("workspaces".into());
        let facts = CreateFacts::of(&req);
        assert_eq!(facts.origin, SandboxOrigin::Internal);
        assert_eq!(facts.lifecycle, SandboxLifecycleLabel::Ephemeral);
        assert_eq!(facts.seed, SandboxSeed::Empty);
    }

    #[test]
    fn a_project_without_a_repository_is_reported_as_an_empty_seed() {
        let mut req = request();
        req.project_id = Some(7);
        let facts = CreateFacts::of(&req);
        let mut row = super::super::tests::preview_row_for_telemetry();
        row.project_id = Some(7);

        row.source_repo_url = None;
        let event: TelemetryEvent = facts.created(&row).into();
        assert_eq!(event.properties["seed"], "none");
        assert_eq!(event.properties["attached_to_project"], true);

        row.source_repo_url = Some("https://git.example.test/team/app.git".into());
        let event: TelemetryEvent = facts.created(&row).into();
        assert_eq!(event.properties["seed"], "project");
        assert!(!serde_json::to_string(&event)
            .unwrap()
            .contains("example.test"));
    }

    #[test]
    fn failures_carry_only_a_class() {
        let facts = CreateFacts::of(&request());
        let event: TelemetryEvent = facts
            .failed(&SandboxError::Validation {
                message: "image 'registry.example.test/team/app:dev' is not allowed".into(),
            })
            .into();
        assert_eq!(event.properties["failure_code"], "invalid_configuration");
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(!serialized.contains("example.test"));
    }

    #[tokio::test]
    async fn a_refused_create_is_reported_once_and_never_when_disabled() {
        for disabled in [false, true] {
            let (service, _) = super::super::tests::preview_test_service_for_telemetry();
            let reporter = Arc::new(RecordingReporter {
                disabled,
                ..RecordingReporter::default()
            });
            service.set_telemetry(reporter.clone());
            let mut req = request();
            req.enforce_operator_limits = true;
            req.lifecycle = Some("workspaces".into());
            service
                .create_sandbox(1, req)
                .await
                .expect_err("an unknown lifecycle is refused");
            let events = reporter.events.lock().unwrap();
            if disabled {
                assert!(events.is_empty());
                continue;
            }
            assert_eq!(events.len(), 1, "{events:?}");
            assert_eq!(events[0].event_type, "sandbox_create_failed");
            assert_eq!(events[0].properties["origin"], "api");
            assert_eq!(
                events[0].properties["failure_code"],
                "invalid_configuration"
            );
        }
    }

    #[tokio::test]
    async fn the_first_preview_url_is_reported_once_per_instance() {
        let row = super::super::tests::preview_row_for_telemetry();
        // Each `domain()` call loads the row and then the platform settings
        // through the same mock connection; queue enough answers for both
        // calls (a sandbox row read as settings decodes to an error, which
        // `preview_parts` turns into its defaults).
        let (service, _) = super::super::tests::preview_test_service_with_rows(vec![vec![row]; 4]);
        let reporter = Arc::new(RecordingReporter::default());
        service.set_telemetry(reporter.clone());
        for _ in 0..2 {
            service
                .domain("sbx_deadbeef01234567", 1, 3000)
                .await
                .expect("preview url");
        }
        let events = reporter.events.lock().unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].event_type, "sandbox_first_preview_url");
        assert!(events[0].properties.is_empty());
    }

    /// A share link is a preview URL handed out by the server too, so the
    /// milestone counts an install whose users only share previews.
    #[tokio::test]
    async fn a_preview_share_link_counts_as_the_first_preview_url() {
        let row = super::super::tests::protected_preview_row_for_telemetry(1);
        let (service, _) = super::super::tests::preview_test_service_with_rows(vec![vec![row]]);
        let reporter = Arc::new(RecordingReporter::default());
        service.set_telemetry(reporter.clone());
        service
            .preview_share_link(
                "sbx_deadbeef01234567",
                1,
                3000,
                "/",
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("share link");
        let events = reporter.events.lock().unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].event_type, "sandbox_first_preview_url");
    }

    #[test]
    fn destroy_reason_follows_the_mode() {
        assert_eq!(
            destroy_reason(&DestroyMode::Single {
                worker_deadline: std::time::Duration::from_secs(1)
            }),
            SandboxDestroyReason::User
        );
        assert_eq!(
            destroy_reason(&DestroyMode::Retention {
                worker_deadline: std::time::Duration::from_secs(1)
            }),
            SandboxDestroyReason::Retention
        );
        assert_eq!(
            destroy_reason(&DestroyMode::FinishRemoval {
                worker_deadline: std::time::Duration::from_secs(1)
            }),
            SandboxDestroyReason::PendingRemoval
        );
    }
}
