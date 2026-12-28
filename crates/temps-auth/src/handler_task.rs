// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Running a short write and its audit entry so that a client disconnect
//! cannot cut them apart.

use axum::http::StatusCode;
use temps_core::problemdetails::{self, Problem};
use tracing::{error, warn};

/// Run `work` (a write followed by its audit entry) on its own task, and wait
/// for it.
///
/// Axum drops a handler's future when the client disconnects. A write that
/// had committed would then never get its audit entry. On its own task the
/// work always runs to the end; dropping the `JoinHandle` detaches it rather
/// than cancelling it. A client that stays gets the real result.
pub async fn run_to_completion<T, F>(operation: &'static str, work: F) -> Result<T, Problem>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, Problem>> + Send + 'static,
{
    // Logged inside the task: once the client is gone, nobody else sees why
    // the operation failed.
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
                operation,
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
                    "The operation to {operation} did not complete: {join_error}. Check its state and retry."
                )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A client that gives up (its request future is dropped) must not cut
    /// the work short: the write and its audit entry still run.
    #[tokio::test]
    async fn the_work_finishes_after_the_caller_is_dropped() {
        let finished = Arc::new(AtomicBool::new(false));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let flag = finished.clone();
        let caller = run_to_completion("allow a single sign-on link", async move {
            let _ = released.await;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), caller)
                .await
                .is_err(),
            "the caller gives up while the work is still running"
        );
        release.send(()).unwrap();
        for _ in 0..100 {
            if finished.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the work did not finish after its caller was dropped");
    }

    /// A panic in the work is reported as a Problem, not propagated.
    #[tokio::test]
    async fn a_panicking_task_is_a_problem() {
        let result =
            run_to_completion::<(), _>("reset a single sign-on link", async { panic!("boom") })
                .await;
        let problem = result.expect_err("a panic is an error");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
