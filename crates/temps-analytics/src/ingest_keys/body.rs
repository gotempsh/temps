// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! JSON body extractor for the public analytics ingest routes
//! (gotempsh/temps#1416).
//!
//! Identical to [`axum::Json`] except for one case: a **keyed** request may
//! also send its JSON as `Content-Type: text/plain`.
//!
//! `text/plain` is a CORS-safelisted content type, so a `navigator.sendBeacon`
//! with a `text/plain` `Blob` is sent without a preflight. That is the only way
//! a page-unload beacon reliably leaves the page cross-origin: beacons always
//! use credentials mode `include`, and a preflighted credentialed beacon is
//! dropped whenever the CORS answer is anything short of a credentialed grant.
//!
//! The body is parsed by exactly the same code as an `application/json` one —
//! [`axum::Json::from_bytes`] — under the same `DefaultBodyLimit`, so it gets
//! the same `400`/`413`/`422` answers and the same schema. Only the
//! content-type gate differs.
//!
//! # NUL characters
//!
//! `"a\u0000b"` is valid JSON that PostgreSQL cannot store, in `text` or in
//! `jsonb`, so an event or speed sample carrying one used to fail at the
//! insert with a 500 (gotempsh/temps#2492). Every body is checked for the
//! escape between reading and parsing, and one that has it is a 400 Problem
//! Details naming the field, the answer the management API gives through
//! [`temps_core::json_body_guard`]. The check reuses the bytes this extractor
//! already holds: one scan, no extra allocation, and a second parse only for
//! a body that does contain the escape.
//!
//! # Why keyed requests only
//!
//! A `text/plain` POST is a "simple" request: any page on the internet can make
//! a browser send one, with that browser's cookies, without asking first. The
//! Host-resolved (unkeyed) path takes visitor identity from the Temps-issued
//! `_temps_visitor_id`/`_temps_sid` cookies, so accepting `text/plain` there
//! would let any third-party page write events into a visitor's real session.
//! Requiring `application/json` keeps every cross-origin write to that path
//! behind a preflight, which is answered without credentials, so no cookie
//! ever arrives with one.
//!
//! The keyed path has no such exposure: a keyed request from another origin
//! never takes identity from a cookie (see [`super::request::IngestBranch`]).

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Request};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::DeserializeOwned;
use temps_core::error_builder::ErrorBuilder;
use temps_core::json_body_guard;

use super::request::analytics_key;

/// [`axum::Json`], plus `text/plain` on keyed ingest requests. See the module
/// docs.
#[derive(Debug, Clone, Copy, Default)]
pub struct IngestJson<T>(pub T);

impl<T, S> FromRequest<S> for IngestJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let keyed = analytics_key(request.headers(), request.uri().query()).is_some();

        if (keyed && is_text_plain(request.headers()))
            || json_body_guard::is_json_content_type(request.headers())
        {
            // What `Json` does for a JSON content type, with the NUL check
            // between reading the body and parsing it.
            let bytes = Bytes::from_request(request, state)
                .await
                .map_err(IntoResponse::into_response)?;
            if json_body_guard::has_nul_escape(&bytes) {
                return Err(nul_rejection::<T>(&bytes));
            }
            let Json(value) = Json::<T>::from_bytes(&bytes).map_err(IntoResponse::into_response)?;
            return Ok(Self(value));
        }

        // Not a JSON content type: `Json`'s own rejection.
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            // The keyed path accepts a second type, so its 415 has to say so.
            // The unkeyed path keeps axum's own answer, byte for byte.
            Err(JsonRejection::MissingJsonContentType(_)) if keyed => {
                Err(unsupported_keyed_content_type())
            }
            Err(rejection) => Err(rejection.into_response()),
        }
    }
}

/// The answer for a body holding a `\u0000` escape: a 400 naming the field
/// when the body reads as a JSON value. When it does not, the body is either
/// malformed (the parser's own 400 says where) or nested deeper than the 128
/// levels serde_json reads into a value; the typed parse skips an unknown
/// field of any depth, so such a body could still bring its NUL into a known
/// field, and it is refused without a field name.
fn nul_rejection<T: DeserializeOwned>(bytes: &Bytes) -> Response {
    if let Some(field) = json_body_guard::nul_field(bytes) {
        return json_body_guard::nul_problem(&field);
    }
    match Json::<T>::from_bytes(bytes) {
        Err(rejection) => rejection.into_response(),
        Ok(_) => json_body_guard::nul_problem("(request body)"),
    }
}

/// `text/plain`, with or without parameters (`;charset=UTF-8`), any case.
fn is_text_plain(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/plain"))
}

fn unsupported_keyed_content_type() -> Response {
    ErrorBuilder::new(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        .title("Unsupported analytics payload content type")
        .detail(
            "Analytics ingest requests that carry an ingest key must send a JSON body with \
             Content-Type application/json or text/plain.",
        )
        .build()
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::extract::DefaultBodyLimit;
    use axum::routing::post;
    use axum::Router;
    use serde::Deserialize;
    use tower::ServiceExt;

    #[derive(Debug, Deserialize)]
    struct Payload {
        event_name: String,
        #[serde(default)]
        #[allow(
            dead_code,
            reason = "only parsed, to carry nested JSON in the NUL tests"
        )]
        event_data: Option<serde_json::Value>,
    }

    const KEYED_URI: &str = "/ingest?temps_key=pa_test";

    fn app() -> Router {
        Router::new()
            .route(
                "/ingest",
                post(|IngestJson(payload): IngestJson<Payload>| async move { payload.event_name }),
            )
            .layer(DefaultBodyLimit::max(64))
    }

    async fn send(uri: &str, content_type: Option<&str>, body: &str) -> (StatusCode, String) {
        let mut builder = axum::http::Request::builder().method("POST").uri(uri);
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let response = app()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn keyed_text_plain_body_is_parsed_as_json() {
        let (status, body) = send(
            KEYED_URI,
            Some("text/plain;charset=UTF-8"),
            r#"{"event_name":"page_leave"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, "page_leave");
    }

    #[tokio::test]
    async fn keyed_text_plain_is_matched_case_insensitively() {
        let (status, _) = send(KEYED_URI, Some("Text/Plain"), r#"{"event_name":"x"}"#).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn header_key_also_unlocks_text_plain() {
        let response = app()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/ingest")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .header(
                        super::super::request::ANALYTICS_INGEST_KEY_HEADER,
                        "pa_test",
                    )
                    .body(Body::from(r#"{"event_name":"x"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn keyed_application_json_still_works() {
        let (status, body) = send(
            KEYED_URI,
            Some("application/json"),
            r#"{"event_name":"page_view"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, "page_view");
    }

    #[tokio::test]
    async fn unkeyed_text_plain_is_still_rejected_as_before() {
        let (status, body) = send("/ingest", Some("text/plain"), r#"{"event_name":"x"}"#).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        // axum's own wording: the unkeyed path is unchanged.
        assert!(body.contains("application/json"), "{body}");
        assert!(!body.contains("text/plain"), "{body}");
    }

    #[tokio::test]
    async fn keyed_unsupported_type_names_both_accepted_types() {
        let (status, body) = send(
            KEYED_URI,
            Some("application/x-www-form-urlencoded"),
            "event_name=x",
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(body.contains("application/json"), "{body}");
        assert!(body.contains("text/plain"), "{body}");
    }

    #[tokio::test]
    async fn keyed_missing_content_type_is_a_415() {
        let (status, _) = send(KEYED_URI, None, r#"{"event_name":"x"}"#).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn keyed_text_plain_with_malformed_json_is_a_400() {
        let (status, _) = send(KEYED_URI, Some("text/plain"), "{not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn keyed_text_plain_with_the_wrong_shape_is_a_422() {
        let (status, _) = send(KEYED_URI, Some("text/plain"), r#"{"other":1}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn keyed_text_plain_obeys_the_body_limit() {
        let oversized = format!(r#"{{"event_name":"{}"}}"#, "a".repeat(200));
        let (status, _) = send(KEYED_URI, Some("text/plain"), &oversized).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

        // Same limit, same answer, as the JSON path.
        let (status, _) = send(KEYED_URI, Some("application/json"), &oversized).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    fn problem(body: &str) -> serde_json::Value {
        serde_json::from_str(body).expect("Problem Details JSON")
    }

    /// gotempsh/temps#2492: PostgreSQL cannot store a NUL, so the body is
    /// refused before the handler runs, naming the field, not a 500 later.
    #[tokio::test]
    async fn a_nul_in_a_field_is_a_400_naming_it() {
        let (status, body) = send(
            "/ingest",
            Some("application/json"),
            r#"{"event_name":"a\u0000b"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let body = problem(&body);
        assert_eq!(body["field"], "event_name");
        assert_eq!(
            body["type"],
            temps_core::api_problems::INVALID_REQUEST_PROBLEM_TYPE
        );
    }

    #[tokio::test]
    async fn a_nul_in_nested_event_data_names_its_path() {
        let (status, body) = send(
            "/ingest",
            Some("application/json"),
            r#"{"event_name":"x","event_data":{"k":"v\u0000w"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(problem(&body)["field"], "event_data.k");
    }

    #[tokio::test]
    async fn a_nul_in_a_keyed_text_plain_body_is_a_400() {
        let (status, body) = send(
            KEYED_URI,
            Some("text/plain"),
            r#"{"event_name":"a\u0000b"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(problem(&body)["field"], "event_name");
    }

    #[tokio::test]
    async fn an_escaped_backslash_before_u0000_is_not_a_nul() {
        // The JSON string `a\\u0000b` is the seven characters a\u0000b.
        let (status, body) = send(
            "/ingest",
            Some("application/json"),
            r#"{"event_name":"a\\u0000b"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, "a\\u0000b");
    }

    /// `{"event_name":<name>,"junk":[[…]]}` with `depth` levels of arrays,
    /// past the 128 serde_json reads into a value, posted to a route whose
    /// body limit lets it in.
    async fn send_deep(name: &str, depth: usize) -> (StatusCode, String) {
        let body = format!(
            r#"{{"event_name":{name},"junk":{}{}}}"#,
            "[".repeat(depth),
            "]".repeat(depth)
        );
        let app = Router::new().route(
            "/ingest",
            post(|IngestJson(payload): IngestJson<Payload>| async move { payload.event_name }),
        );
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/ingest")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The typed parse skips an unknown field of any depth, so a deep one
    /// must not hide the NUL in a field it does read.
    #[tokio::test]
    async fn a_nul_beside_a_field_too_deep_to_scan_is_still_a_400() {
        let (status, body) = send_deep(r#""a\u0000b""#, 200).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let body = problem(&body);
        assert_eq!(body["field"], "(request body)");
        assert_eq!(
            body["type"],
            temps_core::api_problems::INVALID_REQUEST_PROBLEM_TYPE
        );

        let (status, body) = send_deep(r#""page_view""#, 200).await;
        assert_eq!(status, StatusCode::OK, "a deep body without a NUL is read");
        assert_eq!(body, "page_view");
    }

    #[tokio::test]
    async fn malformed_json_with_a_nul_gets_the_parser_answer() {
        let (status, body) = send(
            "/ingest",
            Some("application/json"),
            r#"{"event_name":"a\u0000b""#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            !body.contains("NUL character"),
            "a body that is not JSON is not blamed on its NUL: {body}"
        );
    }

    /// axum's `Json` takes a `+json` type only under `application/`; the
    /// unkeyed path keeps its 415 for anything else.
    #[tokio::test]
    async fn a_json_suffix_outside_application_is_still_a_415() {
        let (status, _) = send(
            "/ingest",
            Some("text/example+json"),
            r#"{"event_name":"page_view"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    /// axum's `Json` refuses a media type it cannot parse; so does this.
    #[tokio::test]
    async fn a_malformed_json_content_type_is_still_a_415() {
        let (status, _) = send(
            "/ingest",
            Some("application/json; charset"),
            r#"{"event_name":"page_view"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn a_json_suffix_type_is_parsed_and_checked() {
        let (status, _) = send(
            "/ingest",
            Some("application/vnd.example+json"),
            r#"{"event_name":"a\u0000b"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
