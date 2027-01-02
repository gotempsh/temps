// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Running writes to completion when the client disconnects.
//!
//! The server drops a handler whose client went away. One that saves a change
//! and then writes its audit record could stop between the two, leaving a
//! change with neither a record nor the security notification it raises.

use axum::extract::Request;
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;

use crate::change_approval::ApprovedChange;

/// Middleware that runs every write (any method but `GET`, `HEAD` and
/// `OPTIONS`) to completion; see [`run_to_completion`].
pub async fn run_writes_to_completion(request: Request, next: Next) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }
    run_to_completion(request, next).await
}

/// Middleware that runs the handler on a task of its own, so a client that
/// disconnects cannot stop it half-way: for a `GET` that writes, such as a
/// single sign-on callback. A panic in the handler reaches the server as
/// before.
///
/// For routes whose handlers finish on their own. A handler that waits for
/// the client must not be behind it.
///
/// An approved change being run stays with its caller. No client can drop it:
/// the approval runs to completion itself. Only the approval's deadline does,
/// and a change that went on after it would be made once the approval had
/// already been recorded as interrupted, and its target checked.
pub async fn run_to_completion(request: Request, next: Next) -> Response {
    if request.extensions().get::<ApprovedChange>().is_some() {
        return next.run(request).await;
    }
    let running = crate::saves::note_for_caller(next.run(request));
    let running = tracing::Instrument::in_current_span(running);
    match tokio::spawn(running).await {
        Ok(response) => response,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => {
            // Only when the runtime is shutting down.
            tracing::error!(error = %error, "a write was cancelled before it finished");
            axum::response::IntoResponse::into_response(
                crate::error_builder::ErrorBuilder::new(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                    .type_("https://temps.sh/probs/request-not-finished")
                    .title("The request did not finish")
                    .detail("The server is shutting down. Check whether the change was made before retrying.")
                    .build(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use axum::Router;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    #[derive(Clone, Copy)]
    enum Layer {
        Writes,
        Everything,
    }

    /// A router whose handler saves, waits for `release` and then records.
    fn router(
        layer: Layer,
        saved: Arc<Notify>,
        release: Arc<Notify>,
        recorded: Arc<Notify>,
    ) -> Router {
        let handler = move || {
            let (saved, release, recorded) = (saved.clone(), release.clone(), recorded.clone());
            async move {
                saved.notify_one();
                release.notified().await;
                recorded.notify_one();
            }
        };
        let routes = Router::new().route("/change", get(handler.clone()).post(handler));
        match layer {
            Layer::Writes => routes.layer(axum::middleware::from_fn(run_writes_to_completion)),
            Layer::Everything => routes.layer(axum::middleware::from_fn(run_to_completion)),
        }
    }

    /// Whether the record is written when the client leaves after the save.
    async fn records_after_disconnect(layer: Layer, method: Method) -> bool {
        records_after_drop(layer, method, None).await
    }

    async fn records_after_drop(
        layer: Layer,
        method: Method,
        approved: Option<ApprovedChange>,
    ) -> bool {
        let (saved, release, recorded) = (
            Arc::new(Notify::new()),
            Arc::new(Notify::new()),
            Arc::new(Notify::new()),
        );
        let mut request = Request::builder()
            .method(method)
            .uri("/change")
            .body(Body::empty())
            .unwrap();
        if let Some(approved) = approved {
            request.extensions_mut().insert(approved);
        }
        let mut response = Box::pin(
            router(layer, saved.clone(), release.clone(), recorded.clone()).oneshot(request),
        );
        tokio::select! {
            _ = &mut response => panic!("the handler waits for the release"),
            _ = saved.notified() => {}
        }
        drop(response);
        release.notify_one();
        tokio::time::timeout(Duration::from_millis(500), recorded.notified())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_write_finishes_after_its_client_disconnects() {
        assert!(records_after_disconnect(Layer::Writes, Method::POST).await);
    }

    /// Its approval has been recorded as interrupted by then.
    #[tokio::test]
    async fn an_approved_change_stops_at_the_deadline_of_its_approval() {
        for layer in [Layer::Writes, Layer::Everything] {
            let approved = ApprovedChange::new(7, "environment.restore");
            assert!(!records_after_drop(layer, Method::POST, Some(approved)).await);
        }
    }

    /// A read holds nothing worth finishing, and stops with its client.
    #[tokio::test]
    async fn a_read_still_stops_with_its_client() {
        assert!(!records_after_disconnect(Layer::Writes, Method::GET).await);
        // Unless its route says that it writes.
        assert!(records_after_disconnect(Layer::Everything, Method::GET).await);
    }
}
