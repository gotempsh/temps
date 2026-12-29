// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading the body of a send. It can carry files, so it may be larger than
//! that of any other route, and is read under bounds of its own.

use std::time::Duration;

use axum::{
    extract::{FromRequest, Request},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use temps_core::{error_builder::ErrorBuilder, problemdetails::Problem};
use tokio::sync::OwnedSemaphorePermit;

use crate::attachments::{validate_attachments, EmailAttachment, MAX_SEND_BODY_BYTES};
use crate::errors::EmailError;
use crate::handlers::types::SendEmailRequestBody;
use crate::services::EmailService;

/// A body up to this size is read like that of any other route (it is axum's
/// default limit). A larger one, or one that does not say how large it is,
/// waits for one of the few places for large emails first.
const SMALL_BODY_BYTES: u64 = 2 * 1024 * 1024;
/// Longest a body may take to arrive, so a stalled upload gives its place
/// back.
const BODY_READ_DEADLINE: Duration = Duration::from_secs(60);

/// A parsed send, with its files decoded and checked.
pub(super) struct SendBody {
    pub request: SendEmailRequestBody,
    pub attachments: Vec<EmailAttachment>,
    /// Keeps the place of a large email until it has been sent.
    pub _permit: Option<OwnedSemaphorePermit>,
}

/// Why a body was refused.
pub(super) enum BodyError {
    Problem(Box<Problem>),
    /// Not JSON, or JSON of another shape: answered as on every other route.
    Rejected(Response),
}

impl From<Problem> for BodyError {
    fn from(problem: Problem) -> Self {
        Self::Problem(Box::new(problem))
    }
}

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        match self {
            Self::Problem(problem) => problem.into_response(),
            Self::Rejected(response) => response,
        }
    }
}

/// Call this after the caller was authorized: until then nothing of the body
/// has been read.
pub(super) async fn read_send_body(
    service: &EmailService,
    request: Request,
) -> Result<SendBody, BodyError> {
    let declared = content_length(request.headers());
    if declared.is_some_and(|length| length > MAX_SEND_BODY_BYTES as u64) {
        return Err(too_large().into());
    }
    let permit = match declared {
        Some(length) if length <= SMALL_BODY_BYTES => None,
        _ => Some(service.large_send_permit().await.map_err(Problem::from)?),
    };
    let parsed = tokio::time::timeout(
        BODY_READ_DEADLINE,
        Json::<SendEmailRequestBody>::from_request(request, &()),
    )
    .await
    .map_err(|_| too_slow())?;
    let Json(mut request) = parsed.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_large().into()
        } else {
            BodyError::Rejected(rejection.into_response())
        }
    })?;
    // Taken out of the request, so the encoded copy is freed here.
    let attachments = request
        .attachments
        .take()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, file)| {
            EmailAttachment::from_base64(
                index + 1,
                &file.filename,
                &file.content_type,
                file.content_id.as_deref(),
                &file.content,
            )
        })
        .collect::<Result<Vec<_>, EmailError>>()
        .and_then(|files| validate_attachments(&files).map(|()| files))
        .map_err(Problem::from)?;
    Ok(SendBody {
        request,
        attachments,
        _permit: permit,
    })
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn too_large() -> Problem {
    ErrorBuilder::new(StatusCode::PAYLOAD_TOO_LARGE)
        .title("Email Too Large")
        .detail(format!(
            "An email can be at most {} MiB as sent to this API, with its base64 attachments \
             (about {} MB of files). Send larger files as links instead",
            MAX_SEND_BODY_BYTES / (1024 * 1024),
            MAX_SEND_BODY_BYTES / 4 * 3 / 1_000_000
        ))
        .value("max_bytes", MAX_SEND_BODY_BYTES)
        .build()
}

fn too_slow() -> Problem {
    ErrorBuilder::new(StatusCode::REQUEST_TIMEOUT)
        .title("Email Upload Too Slow")
        .detail(format!(
            "The request body did not arrive within {} seconds; the email was not sent",
            BODY_READ_DEADLINE.as_secs()
        ))
        .build()
}
