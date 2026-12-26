// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The signature of an archive that comes from the download service.
//!
//! The service sends the archive and its checksum, so the checksum only shows
//! that the download is complete. The signature shows who published it. It is
//! ECDSA P-256 over the line `<sha256>  <archive name>` and a newline, made with
//! a key the service doesn't have. The name carries the version, so an older
//! archive can't be served as a newer one.

use base64::Engine as _;
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey as _;

use super::release_signature::ALLOW_UNSIGNED_FLAG;

/// The keys whose signature is accepted. A new key is added here at least one
/// release before it is first used, because an installed version only knows the
/// keys it was built with.
pub(super) const RELEASE_KEYS: &[&str] = &[include_str!("pinned_key/release.pub")];

/// An ECDSA P-256 signature is about 96 characters of base64.
const MAX_SIGNATURE_BYTES: usize = 512;

#[derive(Debug, thiserror::Error)]
pub(super) enum PinnedKeyError {
    #[error(
        "{asset} has no signature, so its origin cannot be verified. Refusing to install it. \
         Releases published before signing was introduced have none; to install one anyway on \
         the strength of its checksum alone, run the same command with `--version {version} \
         {ALLOW_UNSIGNED_FLAG}`"
    )]
    Unsigned { asset: String, version: String },

    #[error(
        "Could not fetch the signature of {asset}: {reason}. Refusing to install it unverified"
    )]
    Fetch { asset: String, reason: String },

    #[error(
        "The signature of {asset} does not match the downloaded archive or a known release key. \
         It may have been tampered with; refusing to install it"
    )]
    Mismatch { asset: String },

    #[error("This build carries an unusable release key: {reason}")]
    Key { reason: String },
}

/// Fetch the signature of `asset`. `None` means that the release has none and
/// that `allow_unsigned` accepts this; every other doubt is an error.
pub(super) async fn fetch(
    api: &str,
    version: &str,
    asset: &str,
    token: &str,
    allow_unsigned: bool,
) -> Result<Option<String>, PinnedKeyError> {
    let failed = |reason: String| PinnedKeyError::Fetch {
        asset: asset.to_string(),
        reason,
    };
    let url = format!("{api}/api/ee/download/{version}/{asset}/signature");
    let mut response = temps_core::http_client::client()
        .get(&url)
        .header("User-Agent", "temps-self-upgrade")
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| failed(e.to_string()))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        if allow_unsigned {
            return Ok(None);
        }
        return Err(PinnedKeyError::Unsigned {
            asset: asset.to_string(),
            version: version.to_string(),
        });
    }
    if !response.status().is_success() {
        return Err(failed(format!("{url} returned {}", response.status())));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| failed(e.to_string()))? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_SIGNATURE_BYTES {
            return Err(failed(format!("{url} returned something else")));
        }
    }
    String::from_utf8(body)
        .map(Some)
        .map_err(|_| failed(format!("{url} returned something else")))
}

/// Check `signature` against the archive that was downloaded. `sha256` has to be
/// computed from it, not taken from the service.
pub(super) fn verify(
    keys: &[&str],
    asset: &str,
    sha256: &str,
    signature: &str,
) -> Result<(), PinnedKeyError> {
    let mismatch = || PinnedKeyError::Mismatch {
        asset: asset.to_string(),
    };
    let der = base64::engine::general_purpose::STANDARD
        .decode(signature.trim())
        .map_err(|_| mismatch())?;
    let signature = Signature::from_der(&der).map_err(|_| mismatch())?;
    let statement = format!("{sha256}  {asset}\n");
    for key in keys {
        let key = VerifyingKey::from_public_key_pem(key).map_err(|e| PinnedKeyError::Key {
            reason: e.to_string(),
        })?;
        if key.verify(statement.as_bytes(), &signature).is_ok() {
            return Ok(());
        }
    }
    Err(mismatch())
}

#[cfg(test)]
mod tests;
