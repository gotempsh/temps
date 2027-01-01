// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::http::StatusCode;

use super::*;

// Made with the openssl commands that sign a release, and a throwaway key.
const KEY: &str = include_str!("fixtures/throwaway.pub");
const OTHER_KEY: &str = include_str!("fixtures/throwaway-other.pub");
const SIGNATURE: &str = include_str!("fixtures/throwaway.sig");
const ASSET: &str = "temps-9.9.9-linux-amd64.tar.gz";
const SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

/// With only one, losing it would leave nobody able to sign a release that an
/// installed version accepts.
#[test]
fn there_are_two_different_release_keys() {
    let keys: std::collections::HashSet<_> = RELEASE_KEYS
        .iter()
        .map(|key| {
            VerifyingKey::from_public_key_pem(key)
                .unwrap()
                .to_sec1_bytes()
        })
        .collect();
    assert!(keys.len() > 1);
}

#[test]
fn a_signature_is_accepted_from_any_known_key() {
    verify(&[KEY], ASSET, SHA256, SIGNATURE).unwrap();
    verify(&[OTHER_KEY, KEY], ASSET, SHA256, SIGNATURE).unwrap();
}

#[test]
fn a_signature_is_refused_for_anything_else() {
    let older = "temps-9.9.8-linux-amd64.tar.gz";
    let changed = SHA256.replace("ba78", "ba79");
    for (keys, asset, sha256, signature) in [
        (&[OTHER_KEY][..], ASSET, SHA256, SIGNATURE),
        (&[][..], ASSET, SHA256, SIGNATURE),
        (&[KEY][..], older, SHA256, SIGNATURE),
        (&[KEY][..], ASSET, changed.as_str(), SIGNATURE),
        (&[KEY][..], ASSET, SHA256, ""),
        (&[KEY][..], ASSET, SHA256, "not base64!"),
        (&[KEY][..], ASSET, SHA256, "bm90IGEgc2lnbmF0dXJl"),
    ] {
        let error = verify(keys, asset, sha256, signature).unwrap_err();
        assert!(matches!(error, PinnedKeyError::Mismatch { .. }), "{error}");
    }
}

async fn fetch_from(
    status: StatusCode,
    body: String,
    allow_unsigned: bool,
) -> Result<Option<String>, PinnedKeyError> {
    let app = axum::Router::new().route(
        "/api/ee/download/v9.9.9/temps-9.9.9-linux-amd64.tar.gz/signature",
        axum::routing::get(move |headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer token");
            (status, body)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    fetch(&api, "v9.9.9", ASSET, "token", allow_unsigned).await
}

#[tokio::test]
async fn an_unsigned_release_needs_the_flag() {
    let error = fetch_from(StatusCode::NOT_FOUND, String::new(), false)
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("--version v9.9.9 --allow-unsigned"));
    let allowed = fetch_from(StatusCode::NOT_FOUND, String::new(), true).await;
    assert_eq!(allowed.unwrap(), None);
}

#[tokio::test]
async fn the_flag_does_not_cover_a_signature_that_cannot_be_read() {
    for (status, body) in [
        (StatusCode::BAD_GATEWAY, String::new()),
        (StatusCode::UNAUTHORIZED, String::new()),
        (StatusCode::OK, "A".repeat(MAX_SIGNATURE_BYTES + 1)),
    ] {
        let error = fetch_from(status, body, true).await.unwrap_err();
        assert!(matches!(error, PinnedKeyError::Fetch { .. }), "{error}");
    }
    let signature = fetch_from(StatusCode::OK, SIGNATURE.to_string(), true).await;
    assert_eq!(signature.unwrap().as_deref(), Some(SIGNATURE));
}
