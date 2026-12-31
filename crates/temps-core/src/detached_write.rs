// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finishing a write, and the record of it, after the client has gone.

use std::future::Future;

use axum::http::StatusCode;
use tracing::{error, warn, Instrument};

use crate::problemdetails::{self, Problem};

/// Run a write and its audit record on a task of their own, and wait for them.
///
/// Axum drops a handler's future when the client disconnects. A handler that
/// commits a change and then records it could be dropped between the two, which
/// leaves the change without an audit record. On its own task the pair always
/// runs to the end: dropping the `JoinHandle` detaches the task instead of
/// cancelling it.
///
/// `operation` names what is being done, with the IDs that identify it
/// ("revoke enrollment token 7"), and never a secret: it is logged and
/// returned to the client if the task stops unexpectedly.
///
/// Authorize the request and validate its input before calling this; `work`
/// holds the write, its audit record and what the response needs from them.
pub async fn run_to_completion<T, F>(operation: impl Into<String>, work: F) -> Result<T, Problem>
where
    T: Send + 'static,
    F: Future<Output = Result<T, Problem>> + Send + 'static,
{
    let operation = operation.into();
    let task_operation = operation.clone();
    let work = crate::saves::note_for_caller(work);
    let task = tokio::spawn(
        async move {
            let result = work.await;
            // Logged here: once the client is gone, nobody else sees it. Not
            // its detail, which can quote a URL that carries a credential.
            if let Err(problem) = &result {
                let title = problem
                    .body
                    .get("title")
                    .and_then(|title| title.as_str())
                    .unwrap_or_default();
                warn!(
                    operation = task_operation,
                    status = problem.status_code.as_u16(),
                    title,
                    "Audited write failed"
                );
            }
            result
        }
        .in_current_span(),
    );
    match task.await {
        Ok(result) => result,
        Err(join_error) => {
            error!(operation, %join_error, "Audited write did not complete");
            Err(problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Operation Did Not Complete")
                .with_detail(format!(
                    "Could not finish to {operation}. \
                     Check whether the change was applied before you retry."
                )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn the_work_finishes_after_the_caller_is_dropped() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (recorded, record) = tokio::sync::oneshot::channel::<&'static str>();
        let caller = run_to_completion("revoke token 7", async move {
            let _ = released.await;
            let _ = recorded.send("audited");
            Ok(())
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(20), caller)
                .await
                .is_err(),
            "the client leaves while the write is still running"
        );
        release.send(()).expect("the work is still waiting");

        let record = tokio::time::timeout(Duration::from_secs(5), record)
            .await
            .expect("the record is written in time")
            .expect("the work was not cancelled with its caller");
        assert_eq!(record, "audited");
    }

    #[tokio::test]
    async fn the_result_reaches_the_caller_unchanged() {
        let value = run_to_completion("create token 7", async { Ok(7) })
            .await
            .expect("the work succeeded");
        assert_eq!(value, 7);

        let problem = run_to_completion::<(), _>("create token 7", async {
            Err(problemdetails::new(StatusCode::CONFLICT).with_title("Conflict"))
        })
        .await
        .expect_err("the work failed");
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn a_panic_is_a_500_that_names_the_operation() {
        let problem = run_to_completion::<(), _>("delete token 7", async { panic!("boom") })
            .await
            .expect_err("the work panicked");

        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem
            .body
            .get("detail")
            .and_then(|detail| detail.as_str())
            .unwrap_or_default();
        assert!(detail.contains("delete token 7"), "{detail}");
        assert!(!detail.contains("boom"), "{detail}");
    }
}
