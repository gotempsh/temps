// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asking whether a stack's images and builds are accepted.

use temps_core::{GateDecision, WorkloadSource, WorkloadSourceGate};
use temps_deployer::compose::CheckedComposeConfiguration;
use temps_entities::compose_security::{ComposeSecurityCheck, ComposeSecurityPolicy};

use super::*;

/// `content` as a control plane without a Docker CLI reads it.
async fn read_here(content: &str) -> CheckedComposeConfiguration {
    let environment = HashMap::new();
    ComposeExecutor::new_with_handle(
        Arc::new(temps_core::DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        )),
        std::env::temp_dir(),
    )
    .with_security_policy(ComposeSecurityPolicy {
        disabled_checks: [ComposeSecurityCheck::Include].into(),
    })
    .check_configuration(&ComposeCheckInput {
        project_name: "temps-2-3",
        project_dir: None,
        compose_file: "compose.yaml",
        content,
        override_content: None,
        excluded_services: &[],
        environment: &environment,
        repository_env: None,
        filesystem_checks: false,
        allow_cli: false,
        defer_unknown_required: false,
    })
    .await
    .expect("the file is allowed")
}

/// What the included file brings is not known here. It can be a `build:`, so
/// a gate whose only rule is about builds has to hear of one.
#[tokio::test]
async fn a_stack_that_cannot_be_listed_may_be_built_from_source() {
    let checked =
        read_here("include:\n  - other.yaml\nservices:\n  web:\n    image: example/web:1\n").await;
    let mut job = test_job_with_db(test_db());
    job.workload_sources = WorkloadSources::gated_by(Arc::new(
        |_: WorkloadSourceScope, sources: &[WorkloadSource]| {
            if sources.contains(&WorkloadSource::SourceBuild) {
                GateDecision::Block {
                    reason: "nothing is built here".to_string(),
                }
            } else {
                GateDecision::Allow
            }
        },
    ));
    let outcome = job.check_stack_sources(&checked).await;
    assert!(
        matches!(&outcome, Err(WorkflowError::JobExecutionFailed(m)) if m == "nothing is built here"),
        "{outcome:?}"
    );
    let listed = read_here("services:\n  web:\n    image: example/web:1\n").await;
    job.check_stack_sources(&listed)
        .await
        .expect("this one builds nothing");
}

/// Nothing is pulled and nothing that runs is stopped.
#[tokio::test]
async fn a_refused_stack_fails_before_it_is_touched() {
    let mut job = test_job_with_db(test_db());
    job.compose_content = Some("services:\n  web:\n    image: example/web:1\n".to_string());
    job.workload_sources = WorkloadSources::gated_by(Arc::new(
        |scope: WorkloadSourceScope, sources: &[WorkloadSource]| {
            assert_eq!((scope.project_id, scope.environment_id), (Some(2), Some(3)));
            GateDecision::Block {
                reason: format!("{sources:?} is not approved"),
            }
        },
    ));

    let error = job
        .execute_locked(crate::test_utils::create_test_context(
            "run-7".to_string(),
            7,
            2,
            3,
        ))
        .await
        .expect_err("the stack must be refused");

    // Any later step would fail differently: this database answers nothing.
    assert!(
        matches!(&error, WorkflowError::JobExecutionFailed(m)
            if m.contains("example/web:1") && m.ends_with("is not approved")),
        "{error:?}"
    );
}

/// The environment's next deployment waits for this one to let go.
#[tokio::test]
async fn cancelling_does_not_wait_for_a_gate_that_never_answers() {
    struct Hangs;

    #[async_trait]
    impl WorkloadSourceGate for Hangs {
        async fn check(
            &self,
            _: WorkloadSourceScope,
            _: &[WorkloadSource],
        ) -> Result<GateDecision, Box<dyn std::error::Error + Send + Sync>> {
            std::future::pending().await
        }
    }

    let checked = read_here("services:\n  web:\n    image: example/web:1\n").await;
    let mut job = test_job_with_db(test_db());
    job.workload_sources = WorkloadSources::gated_by(Arc::new(Hangs));
    job.cancellation_requested.store(true, Ordering::Release);
    // Less than the gate itself is given.
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        job.check_stack_sources(&checked),
    )
    .await
    .expect("a cancelled deployment ends");
    assert!(
        matches!(outcome, Err(WorkflowError::WorkflowCancelled)),
        "{outcome:?}"
    );
}
