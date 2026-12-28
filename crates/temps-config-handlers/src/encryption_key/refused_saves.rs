// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One answer for every save that is refused because the encryption key does not
//! fit ([`temps_core::saves`]).
//!
//! Secrets are saved in many places, and each has its own words for a value that
//! was not encrypted. This says why and what to do, in all of them.

use std::sync::Arc;

use axum::{
    extract::Request,
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use temps_config::data_keys::DataKeys;
use temps_core::error_builder::ErrorBuilder;
use temps_core::saves::with_refusal;
use temps_core::EncryptionError;
use tracing::warn;

/// Answer `request`, and say why when a secret was refused.
pub async fn explain_refused_saves(
    data_keys: Arc<DataKeys>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }
    // Another server can have put its key on record a moment ago.
    if let Err(error) = data_keys.look_for_decision().await {
        warn!(%error, "Could not look whether the encryption key was decided on");
    }
    let path = request.uri().path().to_string();
    let (response, refusal) = with_refusal(next.run(request)).await;
    let failed = response.status().is_client_error() || response.status().is_server_error();
    let Some(refusal) = refusal.filter(|_| failed) else {
        return response;
    };
    warn!(
        path,
        status = response.status().as_u16(),
        ?refusal,
        "A secret was not saved because the encryption key does not fit"
    );
    ErrorBuilder::new(StatusCode::CONFLICT)
        .type_("https://temps.sh/probs/encryption-key-does-not-fit")
        .title("Encryption Key Does Not Fit")
        .detail(EncryptionError::from(refusal).to_string())
        .build()
        .into_response()
}
