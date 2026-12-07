// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which responses the proxy compresses for the client.
//!
//! Pingora compresses every compressible response the client accepts an
//! encoding for, down to a few dozen bytes. For a small body that costs more
//! than it saves: Pingora builds a fresh encoder per response (about 256 KB of
//! zlib state allocated and cleared for gzip), and a compressed body has no
//! known length, so it goes out chunked, as three writes to the client instead
//! of one or two. The bytes saved on a body under 1 KB rarely make up for a
//! single extra TCP segment. Traefik skips bodies under 1,024 bytes by default
//! for the same reason.

use pingora_core::protocols::http::compression::ResponseCompressionCtx;
use pingora_http::ResponseHeader;

/// Bodies smaller than this many bytes are sent uncompressed.
pub(super) const MIN_COMPRESSED_BODY_BYTES: u64 = 1024;

/// Whether the upstream declared a body too small to be worth compressing.
///
/// Only a `Content-Length` the upstream sent decides it: a body of unknown
/// length (chunked, or read until close) may be large and stays compressible,
/// and so does a malformed length, which is left for Pingora to handle as it
/// always has.
pub(super) fn below_compression_threshold(response: &ResponseHeader) -> bool {
    response
        .headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .is_some_and(|length| length < MIN_COMPRESSED_BODY_BYTES)
}

/// Turn response compression off for a final response whose declared body is
/// below [`MIN_COMPRESSED_BODY_BYTES`].
///
/// Must run before the compression ctx sees the response header (Pingora's
/// `adjust_upstream_modules`, or before a manual `response_header_filter`):
/// once the ctx has chosen an encoder its level can no longer change.
/// Informational (`1xx`) headers are skipped; the final header decides.
/// Decompression is untouched, so a client that cannot read an encoded
/// upstream body still gets it decoded.
pub(super) fn skip_compression_for_small_body(
    compression: &mut ResponseCompressionCtx,
    response: &ResponseHeader,
) {
    if response.status.is_informational() || !compression.is_header_phase() {
        return;
    }
    if below_compression_threshold(response) {
        compression.adjust_level(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingora_http::RequestHeader;

    fn response(content_length: Option<&str>) -> ResponseHeader {
        let mut response = ResponseHeader::build(200, None).unwrap();
        response
            .insert_header("Content-Type", "application/json")
            .unwrap();
        if let Some(length) = content_length {
            response.insert_header("Content-Length", length).unwrap();
        }
        response
    }

    /// A compression ctx as the proxy builds it for a client that accepts gzip.
    fn gzip_ctx() -> ResponseCompressionCtx {
        let mut compression = ResponseCompressionCtx::new(6, false, false);
        let mut request = RequestHeader::build("GET", b"/", None).unwrap();
        request.insert_header("Accept-Encoding", "gzip").unwrap();
        compression.request_filter(&request);
        compression
    }

    fn content_encoding(response: &ResponseHeader) -> Option<&[u8]> {
        response
            .headers
            .get("content-encoding")
            .map(|value| value.as_bytes())
    }

    #[test]
    fn a_declared_length_below_the_threshold_is_small() {
        assert!(below_compression_threshold(&response(Some("0"))));
        assert!(below_compression_threshold(&response(Some("1023"))));
        assert!(below_compression_threshold(&response(Some(" 512 "))));
    }

    #[test]
    fn the_threshold_itself_and_larger_bodies_are_compressible() {
        assert!(!below_compression_threshold(&response(Some("1024"))));
        assert!(!below_compression_threshold(&response(Some("2338"))));
    }

    #[test]
    fn an_unknown_or_malformed_length_stays_compressible() {
        assert!(!below_compression_threshold(&response(None)));
        assert!(!below_compression_threshold(&response(Some("abc"))));
        assert!(!below_compression_threshold(&response(Some("-5"))));
    }

    #[test]
    fn a_small_body_is_sent_uncompressed_with_its_length() {
        let mut compression = gzip_ctx();
        let mut small = response(Some("900"));
        skip_compression_for_small_body(&mut compression, &small);
        compression.response_header_filter(&mut small, false);

        assert_eq!(content_encoding(&small), None);
        assert_eq!(
            small.headers.get("content-length").map(|v| v.as_bytes()),
            Some(&b"900"[..])
        );
        assert!(small.headers.get("transfer-encoding").is_none());
    }

    #[test]
    fn a_body_at_or_above_the_threshold_is_still_compressed() {
        for length in ["1024", "2338"] {
            let mut compression = gzip_ctx();
            let mut large = response(Some(length));
            skip_compression_for_small_body(&mut compression, &large);
            compression.response_header_filter(&mut large, false);
            assert_eq!(content_encoding(&large), Some(&b"gzip"[..]), "{length}");
        }
    }

    #[test]
    fn a_body_of_unknown_length_is_still_compressed() {
        let mut compression = gzip_ctx();
        let mut chunked = response(None);
        skip_compression_for_small_body(&mut compression, &chunked);
        compression.response_header_filter(&mut chunked, false);
        assert_eq!(content_encoding(&chunked), Some(&b"gzip"[..]));
    }

    #[test]
    fn an_informational_header_leaves_the_decision_to_the_final_one() {
        let mut compression = gzip_ctx();
        let mut early_hints = ResponseHeader::build(103, None).unwrap();
        early_hints.insert_header("Content-Length", "0").unwrap();
        skip_compression_for_small_body(&mut compression, &early_hints);
        compression.response_header_filter(&mut early_hints, false);

        let mut large = response(Some("4096"));
        skip_compression_for_small_body(&mut compression, &large);
        compression.response_header_filter(&mut large, false);
        assert_eq!(content_encoding(&large), Some(&b"gzip"[..]));
    }

    #[test]
    fn a_ctx_past_its_header_phase_is_left_alone() {
        // Calling adjust_level in the body phase panics inside Pingora.
        let mut compression = gzip_ctx();
        let mut large = response(Some("4096"));
        compression.response_header_filter(&mut large, false);
        assert!(!compression.is_header_phase());

        skip_compression_for_small_body(&mut compression, &response(Some("10")));
        assert!(compression.is_enabled());
    }
}
