// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a refusal came from the control plane's API or from something in
//! front of it.

use reqwest::header::{HeaderMap, CONTENT_TYPE};
use reqwest::StatusCode;

/// Whether a response is the control plane's API rejecting this node (removed
/// from the cluster, token revoked), which must stop what it serves.
///
/// A 404 counts only with a JSON body, which every API error has. Anything
/// else in front of the API (a proxy that no longer routes this hostname, a
/// load balancer, a captive portal) answers 404 with a page of its own: the
/// control plane never saw the request, so this node keeps what it has, as in
/// any other outage.
pub(crate) fn is_rejection(status: StatusCode, headers: &HeaderMap) -> bool {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => true,
        StatusCode::NOT_FOUND => is_json(headers),
        _ => false,
    }
}

/// Whether a 404 came from something in front of the control plane's API.
pub(crate) fn is_foreign_not_found(status: StatusCode, headers: &HeaderMap) -> bool {
    status == StatusCode::NOT_FOUND && !is_json(headers)
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| {
            let media_type = media_type.trim().to_ascii_lowercase();
            media_type == "application/json"
                || (media_type.starts_with("application/") && media_type.ends_with("+json"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(content_type: Option<&'static str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(content_type) = content_type {
            headers.insert(
                CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static(content_type),
            );
        }
        headers
    }

    #[test]
    fn only_a_json_404_is_the_control_planes_own() {
        for content_type in [
            "application/problem+json",
            "application/json",
            "Application/JSON; charset=utf-8",
        ] {
            let headers = headers(Some(content_type));
            assert!(is_rejection(StatusCode::NOT_FOUND, &headers));
            assert!(!is_foreign_not_found(StatusCode::NOT_FOUND, &headers));
        }
        for content_type in [Some("text/html; charset=utf-8"), Some("text/plain"), None] {
            let headers = headers(content_type);
            assert!(!is_rejection(StatusCode::NOT_FOUND, &headers));
            assert!(is_foreign_not_found(StatusCode::NOT_FOUND, &headers));
        }
    }

    #[test]
    fn an_authentication_failure_is_always_a_rejection_and_an_outage_never_is() {
        let html = headers(Some("text/html"));
        let json = headers(Some("application/problem+json"));
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            assert!(is_rejection(status, &html));
            assert!(!is_foreign_not_found(status, &html));
        }
        for status in [StatusCode::BAD_GATEWAY, StatusCode::SERVICE_UNAVAILABLE] {
            assert!(!is_rejection(status, &json));
            assert!(!is_foreign_not_found(status, &html));
        }
    }
}
