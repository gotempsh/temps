// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Running a container lifecycle operation so that a client disconnect
//! cannot cut it short.

use axum::http::StatusCode;
use temps_core::problemdetails::{self, Problem};
use tracing::{error, warn};

/// Run a container stop, pause, restart or teardown, or any write that is
/// followed by its audit entry, on its own task, and wait for it.
///
/// These wait out the environment's stop timeout, which can be up to an hour.
/// Axum drops a handler's future when the client disconnects (a proxy or CLI
/// timeout), which would abandon the operation half-way: containers stopped
/// but still recorded as running, and no audit entry. On its own task the
/// operation always runs to the end; dropping the `JoinHandle` detaches it
/// rather than cancelling it.
pub(crate) async fn run_to_completion<F, T>(operation: String, work: F) -> Result<T, Problem>
where
    F: std::future::Future<Output = Result<T, Problem>> + Send + 'static,
    T: Send + 'static,
{
    // Logged inside the task: once the client is gone, nobody else sees why
    // the operation failed.
    let task_operation = operation.clone();
    let work = temps_core::saves::note_for_caller(work);
    let task = tokio::spawn(async move {
        let result = work.await;
        if let Err(problem) = &result {
            let detail = problem
                .body
                .get("detail")
                .and_then(|detail| detail.as_str())
                .unwrap_or_default();
            warn!(
                operation = task_operation,
                status = problem.status_code.as_u16(),
                detail,
                "Operation run to completion failed"
            );
        }
        result
    });
    match task.await {
        Ok(result) => result,
        Err(join_error) => {
            error!(operation, %join_error, "Operation run to completion did not complete");
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Operation Did Not Complete")
                .with_detail(format!(
                    "The {operation} did not complete: {join_error}. \
                     Check the containers' state and retry."
                )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A client that gives up (its request future is dropped) must not cut a
    /// stop short: the work, its row updates and its audit entry still run.
    #[tokio::test]
    async fn the_work_finishes_after_the_caller_is_dropped() {
        let finished = Arc::new(AtomicBool::new(false));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let flag = finished.clone();
        let caller = run_to_completion("stop of container c-1".to_string(), async move {
            let _ = released.await;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        });
        // The client disconnects while the stop is still waiting out its
        // grace period.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), caller)
                .await
                .is_err(),
            "the work is still running"
        );
        release.send(()).expect("the work is still waiting");
        for _ in 0..100 {
            if finished.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the work was cancelled with its caller");
    }

    #[tokio::test]
    async fn a_failure_reaches_the_caller_unchanged() {
        let result = run_to_completion::<_, ()>("pause of deployment 7".to_string(), async {
            Err(problemdetails::new(StatusCode::CONFLICT).with_title("Conflict"))
        })
        .await;
        assert_eq!(
            result.expect_err("the work failed").status_code,
            StatusCode::CONFLICT
        );
    }

    /// A panic in the work is reported as a 500 that names the operation,
    /// not swallowed or turned into a success.
    #[tokio::test]
    async fn a_panicking_task_is_a_500_naming_the_operation() {
        let result = run_to_completion::<_, ()>("teardown of deployment 7".to_string(), async {
            panic!("boom");
        })
        .await;
        let problem = result.expect_err("the task panicked");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem
            .body
            .get("detail")
            .and_then(|detail| detail.as_str())
            .unwrap_or_default();
        assert!(detail.contains("teardown of deployment 7"), "{detail}");
    }
}
