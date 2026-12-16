// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One request-side check for JSON bodies sent to the management API: a
//! string holding a NUL character.
//!
//! `"a\u0000b"` is valid JSON, but PostgreSQL cannot store U+0000 in `text`
//! (`invalid byte sequence for encoding "UTF8": 0x00`) or in `jsonb`
//! (`unsupported Unicode escape sequence`). Every handler that saved such a
//! string answered with a 500 carrying the database error. Rejecting it once,
//! before any handler runs, turns all of them into a 400 naming the field.
//!
//! The middleware is layered on the admin router, never on the proxy or the
//! public ingest routes. Those routes already buffer their body in their own
//! extractor, so they call [`nul_field`] and [`nul_problem`] on it directly
//! instead of buffering it a second time. A body without the escape costs one
//! byte scan; only a body that contains `\u0000` is parsed again to name the
//! field.

use axum::{
    body::{Body, Bytes},
    extract::{MatchedPath, OriginalUri, Request},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures_util::{stream, StreamExt};

use crate::api_problems::INVALID_REQUEST_PROBLEM_TYPE;
use crate::problemdetails;

/// Largest body this check buffers. Larger bodies (bulk imports, uploads)
/// stream through unchecked rather than being held in memory here; the
/// handler's own extractor limit still applies to them.
pub const MAX_SCANNED_JSON_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Middleware rejecting a JSON request body whose strings (or object keys)
/// contain a NUL character, with a 400 Problem Details naming the field.
///
/// A body that is not JSON, is malformed, or is larger than
/// [`MAX_SCANNED_JSON_BODY_BYTES`] is passed on untouched, so the handler's
/// extractor reports what is wrong with it exactly as before.
pub async fn reject_nul_in_json_body(request: Request, next: Next) -> Response {
    if !is_json_request(&request) {
        return next.run(request).await;
    }

    let (parts, body) = request.into_parts();
    match buffer_bounded(body, MAX_SCANNED_JSON_BODY_BYTES).await {
        Buffered::Complete(bytes) => {
            if let Some(field) = nul_field(&bytes) {
                return nul_problem(&field);
            }
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Buffered::Passthrough(body) => next.run(Request::from_parts(parts, body)).await,
    }
}

fn is_json_request(request: &Request) -> bool {
    is_json_content_type(request.headers())
}

/// Whether the `Content-Type` is one axum's `Json` accepts: a well-formed
/// media type that is `application/json` or an `application/*+json` type,
/// parsed with the same rules (`mime`), so `text/json`, `text/*+json` and a
/// malformed parameter (`application/json; charset`) are not.
pub fn is_json_content_type(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok())
        .is_some_and(|mime| {
            mime.type_() == mime::APPLICATION
                && (mime.subtype() == mime::JSON || mime.suffix() == Some(mime::JSON))
        })
}

enum Buffered {
    /// The whole body, at most the limit.
    Complete(Bytes),
    /// The body was larger than the limit or failed while being read: what
    /// was read so far followed by the rest, replayed unchanged.
    Passthrough(Body),
}

async fn buffer_bounded(body: Body, limit: usize) -> Buffered {
    let mut stream = body.into_data_stream();
    // One contiguous buffer, not a handle per chunk: a body framed as many
    // tiny (or empty) chunks would otherwise retain far more than its size.
    // Memory stays at most the limit plus the one chunk that crossed it.
    let mut buffered: Vec<u8> = Vec::new();
    while let Some(next) = stream.next().await {
        match next {
            Ok(chunk) => {
                buffered.extend_from_slice(&chunk);
                if buffered.len() > limit {
                    let read =
                        stream::once(async move { Ok::<_, axum::Error>(Bytes::from(buffered)) });
                    return Buffered::Passthrough(Body::from_stream(read.chain(stream)));
                }
            }
            Err(error) => {
                // Hand the read error to the extractor, which reports it the
                // way it always has.
                let read = stream::once(async move { Ok::<_, axum::Error>(Bytes::from(buffered)) });
                let failed = stream::once(async move { Err::<Bytes, axum::Error>(error) });
                return Buffered::Passthrough(Body::from_stream(read.chain(failed)));
            }
        }
    }
    Buffered::Complete(Bytes::from(buffered))
}

/// The path of the first string (or object key) holding a NUL, or `None`
/// when the body has none (or is not valid JSON, which the handler's
/// extractor reports). Allocation-free unless the body has a `\u0000`.
pub fn nul_field(bytes: &[u8]) -> Option<String> {
    if !has_nul_escape(bytes) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let mut path = String::new();
    find_nul(&value, &mut path)
}

/// Whether the raw JSON contains a `\u0000` escape, i.e. one preceded by an
/// odd run of backslashes (`\\u0000` is the six characters `\u0000`, not a
/// NUL). JSON cannot carry a raw 0x00 inside a string, so the escape is the
/// only way a NUL arrives.
pub fn has_nul_escape(bytes: &[u8]) -> bool {
    const ESCAPE: &[u8] = b"\\u0000";
    let mut start = 0;
    while let Some(offset) = bytes[start..]
        .windows(ESCAPE.len())
        .position(|window| window == ESCAPE)
    {
        let at = start + offset;
        let backslashes = bytes[..=at]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count();
        if backslashes % 2 == 1 {
            return true;
        }
        start = at + 1;
    }
    false
}

fn find_nul(value: &serde_json::Value, path: &mut String) -> Option<String> {
    match value {
        serde_json::Value::String(text) if text.contains('\0') => Some(display_path(path)),
        serde_json::Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
            let len = path.len();
            path.push_str(&format!("[{index}]"));
            let found = find_nul(item, path);
            path.truncate(len);
            found
        }),
        serde_json::Value::Object(fields) => fields.iter().find_map(|(key, item)| {
            let len = path.len();
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(&key.replace('\0', "\\u0000"));
            let found = if key.contains('\0') {
                Some(display_path(path))
            } else {
                find_nul(item, path)
            };
            path.truncate(len);
            found
        }),
        _ => None,
    }
}

fn display_path(path: &str) -> String {
    if path.is_empty() {
        "(request body)".to_string()
    } else {
        path.to_string()
    }
}

/// Middleware rejecting a request whose decoded URL path segments or query
/// parameters contain a NUL character (`%00`), with a 400 Problem Details
/// naming the parameter.
///
/// Double-encoded `%2500` decodes once to the literal characters `%00` (not a
/// NUL byte) and is allowed through untouched.
pub async fn reject_nul_in_url(request: Request, next: Next) -> Response {
    let full_path = request
        .extensions()
        .get::<OriginalUri>()
        .map(|uri| uri.0.path())
        .unwrap_or_else(|| request.uri().path());
    if let Some(seg_idx) = full_path
        .trim_start_matches('/')
        .split('/')
        .position(percent_contains_nul)
    {
        let param = matched_path_param(&request, seg_idx).unwrap_or_else(|| "path".into());
        return url_nul_problem("Path parameter", &param);
    }

    if let Some(query) = request.uri().query() {
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (raw_key, raw_val) = match pair.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (pair, None),
            };
            if percent_contains_nul(raw_key) {
                let name = decode_query_key(raw_key);
                return url_nul_problem("Query parameter", &name);
            }
            if raw_val.is_some_and(percent_contains_nul) {
                let name = decode_query_key(raw_key);
                return url_nul_problem("Query parameter", &name);
            }
        }
    }

    next.run(request).await
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Whether `raw` contains a raw `0x00` byte or a single-pass percent-encoded
/// `%00`. Advances by 3 bytes on valid `%XX` escapes so `%2500` decodes to
/// `%00` (literal) rather than NUL.
fn percent_contains_nul(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0 {
            return true;
        }
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                if (hi << 4) | lo == 0 {
                    return true;
                }
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn decode_query_key(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    let decoded = String::from_utf8_lossy(&out).replace('\0', "\\u0000");
    if decoded.is_empty() {
        "(query)".to_string()
    } else {
        decoded
    }
}

fn matched_path_param(request: &Request, seg_idx: usize) -> Option<String> {
    let matched = request.extensions().get::<MatchedPath>()?.as_str();
    let matched_segs: Vec<&str> = matched.trim_start_matches('/').split('/').collect();

    // `seg_idx` is indexed into `OriginalUri` (when present, e.g. under
    // `Router::nest`), which aligns from index 0 with `MatchedPath` regardless
    // of wildcard expansion.
    let template = if let Some(wild_pos) = matched_segs
        .iter()
        .position(|s| s.starts_with("{*") || s.starts_with('*'))
    {
        if seg_idx >= wild_pos {
            matched_segs[wild_pos]
        } else {
            matched_segs.get(seg_idx).copied()?
        }
    } else {
        matched_segs.get(seg_idx).copied()?
    };

    extract_param_name(template).map(str::to_string)
}

fn extract_param_name(seg: &str) -> Option<&str> {
    if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let name = inner.strip_prefix('*').unwrap_or(inner);
        return (!name.is_empty()).then_some(name);
    }
    if let Some(name) = seg.strip_prefix(':').or_else(|| seg.strip_prefix('*')) {
        return (!name.is_empty()).then_some(name);
    }
    None
}

fn url_nul_problem(kind: &str, param: &str) -> Response {
    problemdetails::new(StatusCode::BAD_REQUEST)
        .with_type(INVALID_REQUEST_PROBLEM_TYPE)
        .with_title("Invalid Request")
        .with_detail(format!(
            "{kind} '{param}' contains a NUL character (\\u0000), which cannot be stored; \
             remove it and send the request again"
        ))
        .with_value("field", param)
        .into_response()
}

/// The 400 Problem Details answer for a NUL in `field`.
pub fn nul_problem(field: &str) -> Response {
    problemdetails::new(StatusCode::BAD_REQUEST)
        .with_type(INVALID_REQUEST_PROBLEM_TYPE)
        .with_title("Invalid Request")
        .with_detail(format!(
            "Field '{field}' contains a NUL character (\\u0000), which cannot be stored; \
             remove it and send the request again"
        ))
        .with_value("field", field)
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route(
                "/items",
                post(|Json(value): Json<serde_json::Value>| async move { Json(value) }),
            )
            .layer(axum::middleware::from_fn(reject_nul_in_json_body))
    }

    async fn send(content_type: &str, body: impl Into<Body>) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method("POST")
            .uri("/items")
            .header(header::CONTENT_TYPE, content_type)
            .body(body.into())
            .expect("request");
        let response = app().oneshot(request).await.expect("router answers");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn a_nul_in_a_top_level_string_is_a_400_naming_the_field() {
        let (status, body) = send("application/json", r#"{"name":"a\u0000b","slug":"x"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["type"], INVALID_REQUEST_PROBLEM_TYPE);
        assert_eq!(body["field"], "name");
        let detail = body["detail"].as_str().expect("detail");
        assert!(detail.contains("'name'"), "{detail}");
        assert!(!detail.to_lowercase().contains("database"), "{detail}");
    }

    #[tokio::test]
    async fn a_nul_in_a_nested_array_item_names_its_path() {
        let (status, body) = send(
            "application/json; charset=utf-8",
            r#"{"cidrs":[{"cidr":"10.0.0.0/8"},{"cidr":"10.1.0.0/16","description":"a\u0000b"}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["field"], "cidrs[1].description");
    }

    #[tokio::test]
    async fn a_nul_in_an_object_key_is_rejected() {
        let (status, body) = send("application/json", r#"{"labels":{"a\u0000":"v"}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["field"], "labels.a\\u0000");
    }

    #[tokio::test]
    async fn an_escaped_backslash_before_u0000_is_not_a_nul() {
        // The JSON string `a\\u0000b` is the seven characters a\u0000b.
        let (status, body) = send("application/json", r#"{"name":"a\\u0000b"}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "a\\u0000b");
    }

    #[tokio::test]
    async fn an_odd_run_of_backslashes_still_escapes_the_nul() {
        // `\\\u0000` is a literal backslash followed by a NUL.
        let (status, body) = send("application/json", r#"{"name":"\\\u0000"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["field"], "name");
    }

    #[tokio::test]
    async fn a_clean_body_reaches_the_handler_unchanged() {
        let (status, body) = send("application/json", r#"{"name":"ok","n":[1,2]}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"name":"ok","n":[1,2]}));
    }

    #[test]
    fn json_content_types_are_the_ones_axum_accepts() {
        let is_json = |content_type: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                content_type.parse().expect("valid header value"),
            );
            is_json_content_type(&headers)
        };
        assert!(is_json("application/json"));
        assert!(is_json("Application/JSON; charset=utf-8"));
        assert!(is_json("application/cloudevents+json"));
        assert!(!is_json("text/json"));
        assert!(!is_json("text/example+json"));
        assert!(!is_json("application/jsonp"));
        assert!(!is_json("application/json; charset"), "malformed parameter");
        assert!(!is_json("text/plain"));
    }

    #[tokio::test]
    async fn a_body_that_is_not_json_is_not_inspected() {
        let request = Request::builder()
            .method("POST")
            .uri("/items")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from("a\\u0000b"))
            .expect("request");
        let response = app().oneshot(request).await.expect("router answers");
        // The handler's JSON extractor refuses the content type, not this check.
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn a_body_split_across_chunks_is_still_checked() {
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from_static(br#"{"name":"a\u00"#)),
            Ok(Bytes::from_static(br#"00b"}"#)),
        ];
        let (status, body) = send(
            "application/json",
            Body::from_stream(futures_util::stream::iter(chunks)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["field"], "name");
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_replayed_to_the_handler_intact() {
        let filler = "x".repeat(64);
        let body = Body::from(format!(r#"{{"name":"{filler}"}}"#));
        let replayed = match buffer_bounded(body, 16).await {
            Buffered::Passthrough(body) => body,
            Buffered::Complete(_) => panic!("a body over the limit must not be buffered"),
        };
        let bytes = axum::body::to_bytes(replayed, 1024)
            .await
            .expect("replayed body");
        assert_eq!(bytes, format!(r#"{{"name":"{filler}"}}"#).as_bytes());
    }

    #[tokio::test]
    async fn a_body_of_many_tiny_chunks_is_buffered_and_replayed_in_order() {
        let text = format!(r#"{{"name":"{}"}}"#, "y".repeat(40));
        let tiny = |text: &str| {
            let chunks: Vec<Result<Bytes, std::io::Error>> = text
                .bytes()
                .flat_map(|b| [Ok(Bytes::new()), Ok(Bytes::from(vec![b]))])
                .collect();
            Body::from_stream(futures_util::stream::iter(chunks))
        };
        match buffer_bounded(tiny(&text), 1024).await {
            Buffered::Complete(bytes) => assert_eq!(bytes, text.as_bytes()),
            Buffered::Passthrough(_) => panic!("a body under the limit is buffered"),
        }
        let replayed = match buffer_bounded(tiny(&text), 16).await {
            Buffered::Passthrough(body) => body,
            Buffered::Complete(_) => panic!("a body over the limit must not be buffered"),
        };
        let bytes = axum::body::to_bytes(replayed, 1024)
            .await
            .expect("replayed body");
        assert_eq!(bytes, text.as_bytes());
    }

    #[tokio::test]
    async fn malformed_json_is_left_to_the_extractor() {
        let (status, body) = send("application/json", r#"{"name":"a\u0000"#).await;
        // axum's own rejection of the truncated body, not this check's 400.
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.get("field").is_none(), "{body}");
    }

    fn url_app() -> Router {
        use axum::{
            extract::{Path, Query},
            routing::{delete, get},
        };
        use std::collections::HashMap;

        Router::new()
            .route(
                "/projects",
                get(|Query(q): Query<HashMap<String, String>>| async move { Json(q) }),
            )
            .route(
                "/projects/by-slug/{slug}",
                get(|Path(slug): Path<String>| async move { Json(serde_json::json!({"slug": slug})) }),
            )
            .route(
                "/settings/secrets/{name}",
                delete(|Path(name): Path<String>| async move { Json(serde_json::json!({"name": name})) }),
            )
            .layer(axum::middleware::from_fn(reject_nul_in_url))
    }

    async fn send_url(method: &str, uri: &str) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request");
        let response = url_app().oneshot(request).await.expect("router answers");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn a_nul_in_a_query_value_is_a_400_naming_the_parameter() {
        let (status, body) = send_url("GET", "/projects?search=a%00b").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["type"], INVALID_REQUEST_PROBLEM_TYPE);
        assert_eq!(body["field"], "search");
        let detail = body["detail"].as_str().expect("detail");
        assert!(detail.contains("'search'"), "{detail}");
        assert!(!detail.to_lowercase().contains("sql"), "{detail}");
        assert!(!detail.to_lowercase().contains("database"), "{detail}");
    }

    #[tokio::test]
    async fn a_nul_in_a_query_key_is_a_400() {
        let (status, body) = send_url("GET", "/projects?a%00b=1").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["field"], "a\\u0000b");
    }

    #[tokio::test]
    async fn a_nul_in_a_path_segment_is_a_400_naming_the_path_param() {
        let (status, body) = send_url("GET", "/projects/by-slug/a%00b").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["type"], INVALID_REQUEST_PROBLEM_TYPE);
        assert_eq!(body["field"], "slug");
        let detail = body["detail"].as_str().expect("detail");
        assert!(detail.contains("'slug'"), "{detail}");

        let (del_status, del_body) = send_url("DELETE", "/settings/secrets/a%00b").await;
        assert_eq!(del_status, StatusCode::BAD_REQUEST);
        assert_eq!(del_body["field"], "name");
    }

    #[tokio::test]
    async fn double_encoded_percent_2500_is_not_a_nul_and_passes_through() {
        let (status, body) = send_url("GET", "/projects?search=a%2500b").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["search"], "a%00b");

        let (p_status, p_body) = send_url("GET", "/projects/by-slug/a%2500b").await;
        assert_eq!(p_status, StatusCode::OK);
        assert_eq!(p_body["slug"], "a%00b");
    }

    #[tokio::test]
    async fn clean_url_and_invalid_percent_escape_reach_handler() {
        let (status, body) = send_url("GET", "/projects?search=hello+world").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["search"], "hello world");

        assert!(!percent_contains_nul("abc%2500def"));
        assert!(!percent_contains_nul("abc%ZZdef"));
        assert!(!percent_contains_nul("abc%0"));
        assert!(percent_contains_nul("abc%25%00def"));
    }

    #[tokio::test]
    async fn nested_wildcard_route_names_wildcard_param_accurately() {
        use axum::{extract::Path, routing::get};

        let inner = Router::new()
            .route(
                "/blob/{project_id}/{*path}",
                get(|Path((id, path)): Path<(String, String)>| async move {
                    Json(serde_json::json!({"id": id, "path": path}))
                }),
            )
            .layer(axum::middleware::from_fn(reject_nul_in_url));
        let nested = Router::new().nest("/api", inner);

        // NUL in wildcard tail (where stripped path and MatchedPath both have 4 segments)
        let resp = nested
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/blob/1/a%00/b")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("router answers");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["field"], "path");

        // NUL in the preceding path parameter still names `project_id`
        let resp2 = nested
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/blob/1%00/a/b")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("router answers");
        assert_eq!(resp2.status(), StatusCode::BAD_REQUEST);
        let bytes2 = axum::body::to_bytes(resp2.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body2: serde_json::Value = serde_json::from_slice(&bytes2).expect("json");
        assert_eq!(body2["field"], "project_id");
    }
}
