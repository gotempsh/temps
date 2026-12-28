// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One answer for every save that fails because the data keys are gone from the
//! database (`temps_config::data_keys::guard`).
//!
//! Secrets are saved in many places, and each has its own words for a value that
//! was not encrypted or that the database refused. This says what happened and
//! what to do, in all of them.

use std::sync::Arc;

use axum::{
    extract::Request,
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use temps_config::data_keys::DataKeys;
use temps_core::error_builder::ErrorBuilder;
use tracing::warn;

/// Answer `request`, and say why when it could not be saved.
pub async fn explain_refused_saves(
    data_keys: Arc<DataKeys>,
    request: Request,
    next: Next,
) -> Response {
    let changes = !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    let path = changes.then(|| request.uri().path().to_string());
    let response = next.run(request).await;
    let Some(path) = path.filter(|_| response.status().is_server_error()) else {
        return response;
    };
    // The database refuses a value before this server has noticed anything.
    if data_keys.missing().is_none() {
        if let Err(error) = data_keys.look_for_keys().await {
            warn!(path, %error, "Could not look whether the data keys are stored");
        }
    }
    let Some(missing) = data_keys.missing() else {
        return response;
    };
    warn!(
        path,
        status = response.status().as_u16(),
        "A change failed while the data keys are gone from the database"
    );
    ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
        .type_("https://temps.sh/probs/data-keys-gone")
        .title("Secrets Cannot Be Saved")
        .detail(missing.to_string())
        .build()
        .into_response()
}
