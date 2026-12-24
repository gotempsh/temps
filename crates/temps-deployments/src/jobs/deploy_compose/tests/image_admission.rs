// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The optional check on a Compose stack, before the stack is touched.
//!
//! Compose starts its images itself, so a check can only refuse the stack as a
//! whole, and has to do it before anything is read or stopped.

use super::*;

struct Refuses;

#[async_trait]
impl ImageAdmission for Refuses {
    async fn admit(
        &self,
        request: &ImageAdmissionRequest,
    ) -> Result<ImageAdmissionDecision, Box<dyn std::error::Error + Send + Sync>> {
        assert_eq!((request.project_id, request.environment_id), (2, 3));
        assert!(matches!(request.subject, AdmissionSubject::ComposeStack));
        Ok(ImageAdmissionDecision::Refuse {
            reason: "images are not signed".to_string(),
        })
    }
}

/// Never answers.
struct Hangs;

#[async_trait]
impl ImageAdmission for Hangs {
    async fn admit(
        &self,
        _: &ImageAdmissionRequest,
    ) -> Result<ImageAdmissionDecision, Box<dyn std::error::Error + Send + Sync>> {
        std::future::pending().await
    }
}

fn context() -> WorkflowContext {
    crate::test_utils::create_test_context("run-7".to_string(), 7, 2, 3)
}

#[tokio::test]
async fn a_refused_stack_fails_before_it_is_touched() {
    let mut job = test_job_with_db(test_db());
    job.image_admission = Some(Arc::new(Refuses));

    let error = job
        .execute_locked(context())
        .await
        .expect_err("the stack must be refused");

    // Any later step would fail differently: this job has no checkout.
    assert!(
        matches!(&error, WorkflowError::JobExecutionFailed(m) if m == "The Compose stack of environment 3 was refused: images are not signed"),
        "{error:?}"
    );
}

/// Nor may a check that never answers hold the environment for ever.
#[tokio::test(start_paused = true)]
async fn a_check_that_never_answers_ends_the_deployment() {
    let mut job = test_job_with_db(test_db());
    job.image_admission = Some(Arc::new(Hangs));

    let outcome = tokio::time::timeout(
        DEPLOYMENT_CHECK_TIMEOUT + std::time::Duration::from_secs(60),
        job.execute_locked(context()),
    )
    .await
    .expect("the deployment ends");

    assert!(
        matches!(&outcome, Err(WorkflowError::JobExecutionFailed(m))
            if m == "The check on the Compose stack of environment 3 did not finish within 45 minutes"),
        "{outcome:?}"
    );
}

/// The environment's next deployment waits for this one to let go.
#[tokio::test]
async fn cancelling_does_not_wait_for_a_check_that_never_answers() {
    /// Cancelled from the second time it is asked: the first is before the
    /// deployment starts.
    struct CancelledLater(AtomicBool);
    #[async_trait]
    impl WorkflowCancellationProvider for CancelledLater {
        async fn is_cancelled(&self, _: &str) -> Result<bool, WorkflowError> {
            Ok(self.0.swap(true, Ordering::AcqRel))
        }
    }
    let mut job = test_job_with_db(test_db());
    job.image_admission = Some(Arc::new(Hangs));

    let provider = CancelledLater(AtomicBool::new(false));
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        job.execute_with_cancellation(context(), &provider),
    )
    .await
    .expect("a cancelled deployment ends");

    assert!(
        matches!(outcome, Err(WorkflowError::WorkflowCancelled)),
        "{outcome:?}"
    );
}
