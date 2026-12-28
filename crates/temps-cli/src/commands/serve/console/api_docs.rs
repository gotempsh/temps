// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The API documentation the console serves: Swagger UI and the OpenAPI
//! document it reads.
//!
//! The document describes over a thousand operations and takes about 100 MB
//! as `utoipa` values, against 600 KB as gzipped JSON. It is read rarely, so
//! only the gzipped JSON stays in memory, and it is the form most clients ask
//! for anyway.

use std::io::{Read, Write};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use temps_core::problemdetails::{self, Problem};
use thiserror::Error;
use utoipa::openapi::OpenApi;
use utoipa_swagger_ui::{SwaggerUi, Url};

/// Where the router serves the document.
const OPENAPI_PATH: &str = "/api-docs/openapi.json";

/// Where Swagger UI reads the document from, relative to `/swagger-ui/` so it
/// keeps working when the router is nested under a prefix such as `/api`.
const SWAGGER_DOCUMENT_URL: &str = "../api-docs/openapi.json";

#[derive(Debug, Error)]
pub(super) enum ApiDocsError {
    #[error("failed to serialize the OpenAPI document ({paths} paths) to gzipped JSON: {source}")]
    Serialize {
        paths: usize,
        source: serde_json::Error,
    },
    #[error("failed to finish gzipping the OpenAPI document ({paths} paths): {source}")]
    Compress {
        paths: usize,
        source: std::io::Error,
    },
    #[error("failed to decompress the OpenAPI document ({compressed_bytes} bytes): {source}")]
    Decompress {
        compressed_bytes: usize,
        source: std::io::Error,
    },
    #[error("the task decompressing the OpenAPI document did not finish: {source}")]
    DecompressTask { source: tokio::task::JoinError },
}

impl From<ApiDocsError> for Problem {
    fn from(error: ApiDocsError) -> Self {
        match error {
            ApiDocsError::Serialize { .. }
            | ApiDocsError::Compress { .. }
            | ApiDocsError::Decompress { .. }
            | ApiDocsError::DecompressTask { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("API Documentation Unavailable")
                    .with_detail(error.to_string())
            }
        }
    }
}

/// Swagger UI at `/swagger-ui/` and the document at [`OPENAPI_PATH`], without
/// any authentication. `api_doc` can be dropped afterwards.
pub(super) fn router(api_doc: &OpenApi) -> Result<Router, ApiDocsError> {
    let document = GzippedDocument::new(api_doc)?;
    // Swagger UI only has to know the URL; passing it the document would keep
    // the whole `OpenApi` value alive.
    let swagger_ui = SwaggerUi::new("/").config(utoipa_swagger_ui::Config::new([Url::from(
        SWAGGER_DOCUMENT_URL,
    )]));
    Ok(Router::new()
        // `SwaggerUi::new("/swagger-ui")` would redirect to the absolute
        // `/swagger-ui/` and lose the prefix this router is nested under.
        .route("/swagger-ui", get(|| async { Redirect::to("swagger-ui/") }))
        .nest("/swagger-ui/", swagger_ui.into())
        .route(OPENAPI_PATH, get(openapi_json))
        .with_state(document))
}

/// The OpenAPI document as gzipped JSON. Cloning shares the bytes.
#[derive(Clone)]
struct GzippedDocument(Bytes);

impl GzippedDocument {
    fn new(api_doc: &OpenApi) -> Result<Self, ApiDocsError> {
        let paths = api_doc.paths.paths.len();
        // `GzEncoder` is given the document piece by piece, so the plain JSON
        // is never held whole.
        let mut encoder = std::io::BufWriter::with_capacity(
            64 * 1024,
            GzEncoder::new(Vec::new(), Compression::default()),
        );
        serde_json::to_writer(&mut encoder, api_doc)
            .map_err(|source| ApiDocsError::Serialize { paths, source })?;
        let mut gzipped = encoder
            .flush()
            .and_then(|()| encoder.into_inner().map_err(|error| error.into_error()))
            .and_then(GzEncoder::finish)
            .map_err(|source| ApiDocsError::Compress { paths, source })?;
        gzipped.shrink_to_fit();
        Ok(Self(Bytes::from(gzipped)))
    }

    fn decompress(&self) -> Result<Vec<u8>, ApiDocsError> {
        let mut json = Vec::new();
        GzDecoder::new(self.0.as_ref())
            .read_to_end(&mut json)
            .map_err(|source| ApiDocsError::Decompress {
                compressed_bytes: self.0.len(),
                source,
            })?;
        Ok(json)
    }
}

async fn openapi_json(
    State(document): State<GzippedDocument>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let common = [
        (header::CONTENT_TYPE, "application/json"),
        (header::VARY, "accept-encoding"),
    ];
    if accepts_gzip(&headers) {
        let encoding = [(header::CONTENT_ENCODING, "gzip")];
        return Ok((common, encoding, document.0).into_response());
    }
    let json = tokio::task::spawn_blocking(move || document.decompress())
        .await
        .map_err(|source| ApiDocsError::DecompressTask { source })??;
    Ok((common, json).into_response())
}

/// Whether the client accepts a gzipped response (RFC 9110 §12.5.3). A client
/// that names `gzip` decides with that entry's weight, over any `*`.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut any = None;
    for entry in headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
    {
        let mut parts = entry.split(';').map(str::trim);
        let coding = parts.next().unwrap_or_default();
        let accepted = parts
            .find_map(|part| part.strip_prefix("q=").or(part.strip_prefix("Q=")))
            .is_none_or(|weight| weight.trim().parse::<f32>().is_ok_and(|q| q > 0.0));
        if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            return accepted;
        }
        if coding == "*" {
            any = Some(accepted);
        }
    }
    any.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{HeaderValue, Request};
    use tower::ServiceExt;

    fn document() -> OpenApi {
        <temps_deployments::handlers::nodes::NodesApiDoc as utoipa::OpenApi>::openapi()
    }

    async fn fetch(uri: &str, accept_encoding: Option<&str>) -> Response {
        let mut request = Request::builder().uri(uri);
        if let Some(value) = accept_encoding {
            request = request.header(header::ACCEPT_ENCODING, value);
        }
        router(&document())
            .unwrap()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body(response: Response) -> Vec<u8> {
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn a_client_without_gzip_gets_the_plain_document() {
        for accept in [None, Some("br"), Some("gzip;q=0")] {
            let response = fetch(OPENAPI_PATH, accept).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            assert_eq!(response.headers()[header::VARY], "accept-encoding");
            assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
            let served: serde_json::Value = serde_json::from_slice(&body(response).await).unwrap();
            assert_eq!(served, serde_json::to_value(document()).unwrap());
        }
    }

    #[tokio::test]
    async fn a_client_with_gzip_gets_the_same_document_compressed() {
        let response = fetch(OPENAPI_PATH, Some("gzip, deflate, br")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "accept-encoding");
        let json = GzippedDocument(Bytes::from(body(response).await))
            .decompress()
            .unwrap();
        let served: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(served, serde_json::to_value(document()).unwrap());
    }

    #[tokio::test]
    async fn swagger_ui_reads_the_document_from_its_url() {
        let response = fetch("/swagger-ui/swagger-initializer.js", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let script = String::from_utf8(body(response).await).unwrap();
        assert!(
            script.contains(&format!("\"{SWAGGER_DOCUMENT_URL}\"")),
            "{script}"
        );
        // Resolved against `/swagger-ui/`, the relative URL must reach the document route.
        assert_eq!(SWAGGER_DOCUMENT_URL.strip_prefix(".."), Some(OPENAPI_PATH));
    }

    #[tokio::test]
    async fn swagger_ui_without_a_trailing_slash_redirects_under_the_prefix() {
        let app = Router::new().nest("/api", router(&document()).unwrap());
        let send = |uri: &str| {
            let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            app.clone().oneshot(request)
        };

        let response = send("/api/swagger-ui").await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        // Relative, so it stays below whatever prefix the router is nested under.
        assert_eq!(response.headers()[header::LOCATION], "swagger-ui/");

        let response = send("/api/swagger-ui/").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn a_damaged_document_is_an_error_that_names_its_size() {
        let error = GzippedDocument(Bytes::from_static(b"not gzip"))
            .decompress()
            .unwrap_err();
        assert!(error.to_string().contains("(8 bytes)"), "{error}");
        let problem = Problem::from(error);
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn gzip_is_accepted_only_when_the_client_says_so() {
        for (value, expected) in [
            ("", false),
            ("br, deflate", false),
            ("gzip", true),
            ("GZIP", true),
            ("x-gzip", true),
            ("br;q=1.0, gzip;q=0.5", true),
            ("gzip;q=0", false),
            ("gzip;q=0.000", false),
            ("gzip; q=0", false),
            ("gzip;q=nonsense", false),
            ("*", true),
            ("*;q=0", false),
            ("gzip;q=0, *", false),
            ("*;q=0, gzip", true),
            ("identity;q=0, gzip;q=1", true),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            assert_eq!(accepts_gzip(&headers), expected, "{value:?}");
        }
        assert!(!accepts_gzip(&HeaderMap::new()));
    }
}
