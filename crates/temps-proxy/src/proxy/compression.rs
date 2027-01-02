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
//!
//! For the rest, the proxy picks the encoding itself instead of taking the
//! first one the client lists (browsers list gzip first): zstd, then brotli,
//! then gzip, among those the client accepts. The levels keep each one at or
//! below gzip 6's cost per response on a 4-vCPU host, in CPU and in memory
//! held while a response is being compressed, while sending fewer bytes:
//!
//! | encoder   | memory held | 2.3 KB JSON | 78 KB HTML |
//! |-----------|-------------|-------------|------------|
//! | gzip 6    | 291 KiB     | 269 B       | 4,084 B    |
//! | zstd 1    | 205 KiB     | 257 B       | 2,846 B    |
//! | brotli 3  | 294 KiB     | 215 B       | 3,496 B    |
//!
//! At level 6 (what every algorithm used before) zstd holds 2.7 MB and
//! brotli 0.9 MB per response, and both cost about 25% more CPU than gzip 6;
//! zstd 3 already holds 0.9 MB.
//!
//! Pingora's encoders hold data back until they have enough of it or the body
//! ends, so a compressed stream reaches the client late. An event stream is
//! never compressed. Other streams do not announce themselves: on the paths
//! where they are common ([`path_may_stream`]) only a response that is clearly
//! one complete text document is compressed ([`is_complete_document`]).
//!
//! Files of a static deployment never pass through Pingora's upstream
//! response, so its compression does not see them: [`StaticCompression`]
//! applies the same choice to them while they are written, without brotli
//! (see [`without_brotli`]).

use std::borrow::Cow;
use std::sync::LazyLock;

use pingora_core::protocols::http::compression::{Algorithm, ResponseCompressionCtx};
use pingora_core::Result;
use pingora_http::{RequestHeader, ResponseHeader, Version};

/// Bodies smaller than this many bytes are sent uncompressed.
pub(super) const MIN_COMPRESSED_BODY_BYTES: u64 = 1024;

/// Pingora's encoder sends a body with a `Content-Length` under 20 bytes as it
/// is, whatever the client asked. A static file that small is never compressed
/// either, so that `HEAD` and a `304` describe what `GET` sends.
const ENCODER_MIN_BODY_BYTES: u64 = 20;

/// Compression level for gzip.
pub(super) const GZIP_LEVEL: u32 = 6;
/// Compression level (quality) for brotli.
pub(super) const BROTLI_LEVEL: u32 = 3;
/// Compression level for zstd.
pub(super) const ZSTD_LEVEL: u32 = 1;

/// What the client's `Accept-Encoding` allows, reduced to the encodings the
/// proxy compresses with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientEncodings {
    /// No `Accept-Encoding` header: left to Pingora (which then compresses
    /// nothing).
    Unspecified,
    /// The header names none of zstd, br or gzip with a non-zero weight.
    NoneUsable,
    /// The usable encodings, in the proxy's order of preference, as an
    /// `Accept-Encoding` value.
    Preferred(&'static str),
}

/// Read the encodings the client accepts from its `Accept-Encoding` value.
///
/// An encoding counts when it is listed without `q=0` (case-insensitive, as
/// RFC 9110 defines content codings); one also listed with `q=0`, or with a
/// weight that does not parse, does not. Other weights only say the client
/// accepts it: among accepted encodings the proxy chooses by cost and size.
/// `*` and encodings the proxy does not produce are ignored. Returns a static
/// string, so nothing is allocated per request.
pub(super) fn client_encodings(accept_encoding: Option<&[u8]>) -> ClientEncodings {
    const ZSTD: u8 = 1;
    const BR: u8 = 2;
    const GZIP: u8 = 4;
    let Some(value) = accept_encoding else {
        return ClientEncodings::Unspecified;
    };
    let Ok(value) = std::str::from_utf8(value) else {
        return ClientEncodings::NoneUsable;
    };
    let (mut accepted, mut refused) = (0u8, 0u8);
    for item in value.split(',') {
        let mut parts = item.split(';');
        let token = parts.next().unwrap_or_default().trim();
        let bit = if token.eq_ignore_ascii_case("zstd") {
            ZSTD
        } else if token.eq_ignore_ascii_case("br") {
            BR
        } else if token.eq_ignore_ascii_case("gzip") {
            GZIP
        } else {
            continue;
        };
        let weight = parts.find_map(|param| {
            let (name, value) = param.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("q")
                .then(|| value.trim().parse::<f32>().ok())
        });
        // No weight: accepted. `q=0` or a weight that does not parse: refused.
        let accepts = match weight {
            None => true,
            Some(Some(q)) => q > 0.0,
            Some(None) => false,
        };
        if accepts {
            accepted |= bit;
        } else {
            refused |= bit;
        }
    }
    match accepted & !refused {
        0 => ClientEncodings::NoneUsable,
        ZSTD => ClientEncodings::Preferred("zstd"),
        BR => ClientEncodings::Preferred("br"),
        GZIP => ClientEncodings::Preferred("gzip"),
        3 => ClientEncodings::Preferred("zstd, br"),
        5 => ClientEncodings::Preferred("zstd, gzip"),
        6 => ClientEncodings::Preferred("br, gzip"),
        _ => ClientEncodings::Preferred("zstd, br, gzip"),
    }
}

/// The client's `Accept-Encoding`, every field of it: a client may send the
/// header more than once, and a `q=0` in a later field still counts. Borrowed
/// when there is one field, as there nearly always is; joined into one value
/// otherwise.
pub(super) fn accept_encoding(request: &RequestHeader) -> Option<Cow<'_, [u8]>> {
    let mut fields = request.headers.get_all("accept-encoding").iter();
    let first = fields.next()?;
    let Some(second) = fields.next() else {
        return Some(Cow::Borrowed(first.as_bytes()));
    };
    let mut joined = first.as_bytes().to_vec();
    for field in std::iter::once(second).chain(fields) {
        joined.extend_from_slice(b", ");
        joined.extend_from_slice(field.as_bytes());
    }
    Some(Cow::Owned(joined))
}

/// Every [`ClientEncodings::Preferred`] value.
const PREFERRED: [&str; 7] = [
    "zstd",
    "br",
    "gzip",
    "zstd, br",
    "zstd, gzip",
    "br, gzip",
    "zstd, br, gzip",
];

/// A request header carrying each [`PREFERRED`] value, built once: Pingora
/// reads the encodings a compression ctx may use from a request header, and
/// building one per response would allocate on every compressed response.
static PREFERRED_REQUESTS: LazyLock<Vec<(&'static str, RequestHeader)>> = LazyLock::new(|| {
    PREFERRED
        .iter()
        .filter_map(|preferred| {
            let mut request = RequestHeader::build("GET", b"/", None).ok()?;
            request.insert_header("Accept-Encoding", *preferred).ok()?;
            Some((*preferred, request))
        })
        .collect()
});

/// A compression ctx with the proxy's levels that will choose the first of
/// `preferred` (a [`ClientEncodings::Preferred`] value).
pub(super) fn client_compression_ctx(preferred: &'static str) -> Option<ResponseCompressionCtx> {
    let (_, request) = PREFERRED_REQUESTS
        .iter()
        .find(|(value, _)| *value == preferred)?;
    let mut compression = ResponseCompressionCtx::new(GZIP_LEVEL, false, false);
    compression.adjust_algorithm_level(Algorithm::Brotli, BROTLI_LEVEL);
    compression.adjust_algorithm_level(Algorithm::Zstd, ZSTD_LEVEL);
    compression.request_filter(request);
    Some(compression)
}

/// Mark a response whose encoding depended on the client's `Accept-Encoding`
/// (RFC 9110 §12.5.5), so a shared cache does not hand one client's
/// representation to another. Pingora marks the responses it compresses; this
/// is for a small body the proxy sent uncompressed although the client
/// accepts an encoding, which a client that refuses `identity` would have
/// received compressed. Left alone when `Vary` already covers it.
pub(super) fn vary_on_accept_encoding(response: &mut ResponseHeader) {
    let covered = response.headers.get_all("vary").iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .any(|field| field == "*" || field.eq_ignore_ascii_case("accept-encoding"))
        })
    });
    if !covered {
        let _ = response.append_header("Vary", "Accept-Encoding");
    }
}

/// Give a final response the encoding the proxy prefers among those the
/// client accepts, at the proxy's levels.
///
/// Leaves `compression` alone when it is already off for this response (a
/// streaming request, or a body under the threshold), past its header phase,
/// or when the client sent no `Accept-Encoding`. Turns it off when the client
/// accepts none of the encodings the proxy produces, including one it lists
/// only with `q=0`, which Pingora on its own would still use. Must run before
/// the ctx sees the response header, like [`skip_compression_for_small_body`].
pub(super) fn choose_client_encoding(
    compression: &mut ResponseCompressionCtx,
    client: ClientEncodings,
    response: &ResponseHeader,
) {
    if response.status.is_informational()
        || !compression.is_header_phase()
        || !compression.is_enabled()
    {
        return;
    }
    match client {
        ClientEncodings::Unspecified => {}
        ClientEncodings::NoneUsable => compression.adjust_level(0),
        ClientEncodings::Preferred(preferred) => {
            if let Some(chosen) = client_compression_ctx(preferred) {
                *compression = chosen;
            }
        }
    }
}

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

/// Whether the client's `Accept-Encoding` refuses an uncompressed body
/// (RFC 9110 §12.5.3): `identity;q=0`, or `*;q=0` without `identity` listed
/// with a non-zero weight. A weight that does not parse counts as `q=0`, as
/// in [`client_encodings`].
pub(super) fn identity_refused(accept_encoding: Option<&[u8]>) -> bool {
    let Some(Ok(value)) = accept_encoding.map(std::str::from_utf8) else {
        return false;
    };
    let (mut identity, mut wildcard_refused) = (None, false);
    for item in value.split(',') {
        let mut parts = item.split(';');
        let token = parts.next().unwrap_or_default().trim();
        let is_identity = token.eq_ignore_ascii_case("identity");
        if !is_identity && token != "*" {
            continue;
        }
        let accepts = match parts.find_map(|param| {
            let (name, value) = param.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("q")
                .then(|| value.trim().parse::<f32>().ok())
        }) {
            None => true,
            Some(Some(q)) => q > 0.0,
            Some(None) => false,
        };
        if is_identity {
            // A refusal anywhere wins over an acceptance elsewhere, as for the
            // codings in `client_encodings`.
            identity = Some(identity.unwrap_or(true) && accepts);
        } else if !accepts {
            wildcard_refused = true;
        }
    }
    match identity {
        Some(accepted) => !accepted,
        None => wildcard_refused,
    }
}

/// Whether a final response should go out uncompressed because its declared
/// body is below [`MIN_COMPRESSED_BODY_BYTES`]: only when the client accepts an
/// uncompressed body, so a client that refuses `identity` still gets an
/// encoding it asked for.
pub(super) fn send_small_body_uncompressed(
    response: &ResponseHeader,
    accept_encoding: Option<&[u8]>,
) -> bool {
    below_compression_threshold(response) && !identity_refused(accept_encoding)
}

/// Turn response compression off for a final response when `send_uncompressed`
/// (from [`send_small_body_uncompressed`]: its declared body is below
/// [`MIN_COMPRESSED_BODY_BYTES`] and the client accepts an uncompressed body).
/// The caller decides first, so the request header is only borrowed, never
/// copied, while the session's compression ctx is changed.
///
/// Must run before the compression ctx sees the response header (Pingora's
/// `adjust_upstream_modules`, or before a manual `response_header_filter`):
/// once the ctx has chosen an encoder its level can no longer change.
/// Informational (`1xx`) headers are skipped; the final header decides.
/// Decompression is untouched, so a client that cannot read an encoded
/// upstream body still gets it decoded.
///
/// Returns whether it turned compression off, so the response varies with
/// `Accept-Encoding` ([`vary_on_accept_encoding`]).
pub(super) fn skip_compression_for_small_body(
    compression: &mut ResponseCompressionCtx,
    response: &ResponseHeader,
    send_uncompressed: bool,
) -> bool {
    if response.status.is_informational()
        || !compression.is_header_phase()
        || !compression.is_enabled()
        || !send_uncompressed
    {
        return false;
    }
    compression.adjust_level(0);
    true
}

/// Whether the path suggests that the response may be a stream: an API, a log
/// tail, an event feed. Only a hint, since most responses on these paths are
/// ordinary documents; [`is_complete_document`] then decides from the response.
pub(super) fn path_may_stream(path: &str) -> bool {
    path.starts_with("/api/")
        || ["/stream", "/events", "/logs", "/webhook"]
            .iter()
            .any(|part| path.contains(part))
}

/// Whether a response on a path that may stream can be compressed without
/// delaying it or changing what the client relies on. All of these must hold:
///
/// - It declares its length. A stream cannot: the sender does not know where
///   it ends. This is what keeps progress, NDJSON and long-poll responses
///   uncompressed.
/// - Its type is text that shrinks ([`text_type_compresses`]). A download that
///   is already compressed or encrypted would only cost CPU.
/// - It is the whole document, not a byte range of it.
/// - It carries nothing that compressing would break: a strong `ETag` (it would
///   be weakened, and a later `If-Match` write with it refused), a digest of
///   the body, `no-transform`, or `X-Accel-Buffering: no`.
///
/// Anything else is sent as the upstream sent it.
pub(super) fn is_complete_document(response: &ResponseHeader) -> bool {
    let value = |name: &str| {
        response
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
    };
    let has_length = value("content-length").is_some_and(|length| length.parse::<u64>().is_ok())
        && !response.headers.contains_key("transfer-encoding");
    has_length
        && value("content-type").is_some_and(text_type_compresses)
        && !["content-range", "content-digest", "digest", "content-md5"]
            .iter()
            .any(|name| response.headers.contains_key(*name))
        && !value("etag").is_some_and(|etag| !etag.starts_with("W/"))
        && !value("x-accel-buffering").is_some_and(|value| value.eq_ignore_ascii_case("no"))
        && !response
            .headers
            .get_all("cache-control")
            .iter()
            .any(|value| {
                value.to_str().is_ok_and(|value| {
                    value
                        .split(',')
                        .any(|directive| directive.trim().eq_ignore_ascii_case("no-transform"))
                })
            })
}

/// Whether an API response of this type is text that shrinks: what
/// [`static_type_compresses`] accepts except media and fonts, plus the
/// structured types an API answers with (`application/problem+json`). Never an
/// event stream.
fn text_type_compresses(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or_default().trim();
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    let ends_with = |suffix: &str| {
        subtype
            .len()
            .checked_sub(suffix.len())
            .and_then(|start| subtype.get(start..))
            .is_some_and(|end| end.eq_ignore_ascii_case(suffix))
    };
    if kind.eq_ignore_ascii_case("text") {
        return !subtype.eq_ignore_ascii_case("event-stream");
    }
    kind.eq_ignore_ascii_case("application")
        && (["json", "xml", "javascript"]
            .iter()
            .any(|known| subtype.eq_ignore_ascii_case(known))
            || ends_with("+json")
            || ends_with("+xml"))
}

/// Turn compression off for a final response that must reach the client as it
/// is produced: an event stream anywhere, and on a path that may stream
/// anything that is not [`is_complete_document`]. Same timing rules as
/// [`skip_compression_for_small_body`].
pub(super) fn skip_compression_for_stream(
    compression: &mut ResponseCompressionCtx,
    response: &ResponseHeader,
    path_may_stream: bool,
) {
    if response.status.is_informational()
        || !compression.is_header_phase()
        || !compression.is_enabled()
    {
        return;
    }
    if super::is_event_stream(response) || (path_may_stream && !is_complete_document(response)) {
        compression.adjust_level(0);
    }
}

/// Whether a static file of this type shrinks when compressed. Images, video,
/// WOFF fonts, PDFs and archives are compressed already, and a file of unknown
/// type (`app.js.gz`) may be.
fn static_type_compresses(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or_default().trim();
    essence.starts_with("text/")
        || matches!(
            essence,
            "application/javascript"
                | "application/json"
                | "application/manifest+json"
                | "application/vnd.ms-fontobject"
                | "application/wasm"
                | "application/xml"
                | "font/ttf"
                | "image/svg+xml"
        )
}

/// The client's encodings without brotli, for a response an API client may
/// read (see [`without_brotli`]).
pub(super) fn client_encodings_without_brotli(client: ClientEncodings) -> ClientEncodings {
    match client {
        ClientEncodings::Preferred(preferred) => without_brotli(preferred)
            .map_or(ClientEncodings::NoneUsable, ClientEncodings::Preferred),
        other => other,
    }
}

/// `preferred` without brotli. Pingora's brotli encoder flushes the body but
/// never writes the end of the stream, so a decoder sees every byte and then
/// an incomplete stream; zstd and gzip finish theirs. A client that accepts
/// only brotli gets the file as it is.
fn without_brotli(preferred: &'static str) -> Option<&'static str> {
    match preferred {
        "br" => None,
        "zstd, br" => Some("zstd"),
        "br, gzip" => Some("gzip"),
        "zstd, br, gzip" => Some("zstd, gzip"),
        other => Some(other),
    }
}

/// How a file of a static deployment is encoded for one client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StaticCompression {
    /// Another `Accept-Encoding` could get this file encoded differently.
    varies: bool,
    /// The [`ClientEncodings::Preferred`] value to compress with; `None` sends
    /// the file as it is.
    preferred: Option<&'static str>,
}

impl StaticCompression {
    /// Decide from the request, the file's type and its size in bytes.
    /// `accept_encoding` is the client's own header (see [`accept_encoding`]).
    ///
    /// Sent as it is: a type that does not shrink, a body under
    /// [`MIN_COMPRESSED_BODY_BYTES`] (unless the client refuses `identity`), a
    /// body under [`ENCODER_MIN_BODY_BYTES`] whatever the client asked, a
    /// request from an HTTP/1.0 client, which cannot read a body of unknown
    /// length, and a `Range` request. Static files are always answered in
    /// full, and a client that asked for a range of the file needs its length
    /// and its own bytes to carry on from that.
    pub(super) fn choose(
        request: &RequestHeader,
        accept_encoding: Option<&[u8]>,
        content_type: &str,
        size_bytes: u64,
    ) -> Self {
        if !static_type_compresses(content_type) {
            return Self {
                varies: false,
                preferred: None,
            };
        }
        let as_it_is = matches!(request.version, Version::HTTP_09 | Version::HTTP_10)
            || request.headers.contains_key("range")
            || size_bytes < ENCODER_MIN_BODY_BYTES
            || (size_bytes < MIN_COMPRESSED_BODY_BYTES && !identity_refused(accept_encoding));
        let preferred = match client_encodings(accept_encoding) {
            ClientEncodings::Preferred(preferred) if !as_it_is => without_brotli(preferred),
            _ => None,
        };
        Self {
            varies: true,
            preferred,
        }
    }

    /// Complete the header of a `200` or `404` whose body follows, and return
    /// the encoder for that body, or `None` when the file goes out as it is.
    /// A compressed body has no `Content-Length`, and its `ETag` is weak: the
    /// same tag names the uncompressed file.
    pub(super) fn start(
        self,
        response: &mut ResponseHeader,
    ) -> Result<Option<ResponseCompressionCtx>> {
        self.describe(response)?;
        let Some(mut encoder) = self.preferred.and_then(client_compression_ctx) else {
            return Ok(None);
        };
        encoder.response_header_filter(response, false);
        Ok(encoder.is_enabled().then_some(encoder))
    }

    /// Complete the header answering `HEAD` with what `GET` would say, without
    /// building an encoder.
    pub(super) fn describe_head(self, response: &mut ResponseHeader) -> Result<()> {
        self.describe(response)?;
        if let Some(encoding) = self.encoding() {
            response.insert_header("Content-Encoding", encoding)?;
            response.remove_header("Content-Length");
        }
        Ok(())
    }

    /// Complete a `304`, or the part of any other header that does not depend
    /// on a body: it names the representation the client would have received
    /// (RFC 9110 §15.4.5).
    pub(super) fn describe(self, response: &mut ResponseHeader) -> Result<()> {
        if self.varies {
            vary_on_accept_encoding(response);
        }
        if self.encoding().is_some() {
            let weakened = response
                .headers
                .get("etag")
                .and_then(|etag| etag.to_str().ok())
                .filter(|etag| !etag.starts_with("W/"))
                .map(|etag| format!("W/{etag}"));
            if let Some(weakened) = weakened {
                response.insert_header("ETag", weakened)?;
            }
        }
        Ok(())
    }

    /// The first of the preferred encodings: the one the encoder uses.
    fn encoding(self) -> Option<&'static str> {
        self.preferred?.split(", ").next()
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

    fn request_with(fields: &[&str]) -> RequestHeader {
        let mut request = RequestHeader::build("GET", b"/", None).unwrap();
        for field in fields {
            request.append_header("Accept-Encoding", *field).unwrap();
        }
        request
    }

    #[test]
    fn accept_encoding_reads_every_field_and_borrows_a_single_one() {
        assert_eq!(accept_encoding(&request_with(&[])), None);
        let one = request_with(&["gzip, br"]);
        let value = accept_encoding(&one).unwrap();
        assert!(matches!(value, Cow::Borrowed(_)));
        assert_eq!(&*value, b"gzip, br");
        let two = request_with(&["gzip", "identity;q=0", "br"]);
        assert_eq!(&*accept_encoding(&two).unwrap(), b"gzip, identity;q=0, br");
    }

    #[test]
    fn every_preferred_encoding_has_a_prebuilt_request() {
        let tokens = ["zstd", "br", "gzip"];
        for mask in 1u8..8 {
            let value: Vec<&str> = (0..3)
                .filter(|bit| mask & (1 << bit) != 0)
                .map(|bit| tokens[bit])
                .collect();
            let ClientEncodings::Preferred(preferred) =
                client_encodings(Some(value.join(", ").as_bytes()))
            else {
                panic!("{value:?}");
            };
            assert!(
                client_compression_ctx(preferred).is_some(),
                "{preferred} has no prebuilt request"
            );
        }
        assert_eq!(PREFERRED_REQUESTS.len(), PREFERRED.len());
    }

    #[test]
    fn vary_is_added_once_and_only_when_not_already_covered() {
        let vary = |existing: &[&str]| {
            let mut response = response(Some("300"));
            for value in existing {
                response.append_header("Vary", *value).unwrap();
            }
            vary_on_accept_encoding(&mut response);
            response
                .headers
                .get_all("vary")
                .iter()
                .map(|v| v.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(vary(&[]), ["Accept-Encoding"]);
        assert_eq!(vary(&["Origin"]), ["Origin", "Accept-Encoding"]);
        assert_eq!(
            vary(&["Origin, accept-encoding"]),
            ["Origin, accept-encoding"]
        );
        assert_eq!(vary(&["*"]), ["*"]);
    }

    #[test]
    fn skipping_reports_whether_it_turned_compression_off() {
        let mut compression = gzip_ctx();
        assert!(!skip_compression_for_small_body(
            &mut compression,
            &response(Some("300")),
            false
        ));
        assert!(compression.is_enabled());
        assert!(skip_compression_for_small_body(
            &mut compression,
            &response(Some("300")),
            true
        ));
        assert!(!compression.is_enabled());
        // Already off: nothing changed, nothing to mark.
        assert!(!skip_compression_for_small_body(
            &mut compression,
            &response(Some("300")),
            true
        ));
    }

    fn document(headers: &[(&'static str, &str)]) -> ResponseHeader {
        let mut response = ResponseHeader::build(200, None).expect("a response header");
        for (name, value) in headers {
            response
                .append_header(*name, *value)
                .expect("a valid header");
        }
        response
    }

    #[test]
    fn the_path_is_a_hint_for_apis_logs_and_feeds() {
        for path in [
            "/api/items",
            "/v1/stream",
            "/events/1",
            "/build/logs",
            "/webhooks",
        ] {
            assert!(path_may_stream(path), "{path}");
        }
        for path in ["/", "/api", "/apidocs", "/v1/api/items"] {
            assert!(!path_may_stream(path), "{path}");
        }
    }

    #[test]
    fn a_document_declares_its_length_and_a_text_type() {
        for content_type in [
            "application/json",
            "Application/JSON; charset=utf-8",
            "application/problem+json",
            "application/atom+xml",
            "application/xml",
            "text/plain; charset=utf-8",
            "text/html",
        ] {
            assert!(
                is_complete_document(&document(&[
                    ("Content-Type", content_type),
                    ("Content-Length", "90000"),
                ])),
                "{content_type}"
            );
            assert!(
                !is_complete_document(&document(&[("Content-Type", content_type)])),
                "{content_type} without a length"
            );
        }
        for content_type in [
            "text/event-stream",
            "TEXT/Event-Stream; charset=utf-8",
            "application/octet-stream",
            "application/pdf",
            "application/gzip",
            "application/grpc",
            "image/png",
            "json",
            "",
        ] {
            assert!(
                !is_complete_document(&document(&[
                    ("Content-Type", content_type),
                    ("Content-Length", "90000"),
                ])),
                "{content_type}"
            );
        }
    }

    #[test]
    fn a_document_with_something_to_lose_is_left_alone() {
        let with = |name: &'static str, value: &str| {
            document(&[
                ("Content-Type", "application/json"),
                ("Content-Length", "90000"),
                (name, value),
            ])
        };
        for (name, value) in [
            ("ETag", "\"strong\""),
            ("Cache-Control", "private, No-Transform"),
            ("Content-Range", "bytes 0-89999/100000"),
            ("Content-Digest", "sha-256=:AAAA:"),
            ("Digest", "sha-256=AAAA"),
            ("Content-MD5", "AAAA"),
            ("X-Accel-Buffering", "no"),
            ("Transfer-Encoding", "chunked"),
        ] {
            assert!(!is_complete_document(&with(name, value)), "{name}: {value}");
        }
        for (name, value) in [
            ("ETag", "W/\"weak\""),
            ("Cache-Control", "no-store"),
            ("X-Accel-Buffering", "yes"),
            ("Accept-Ranges", "bytes"),
        ] {
            assert!(is_complete_document(&with(name, value)), "{name}: {value}");
        }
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
        skip_compression_for_small_body(
            &mut compression,
            &small,
            send_small_body_uncompressed(&small, None),
        );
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
            skip_compression_for_small_body(
                &mut compression,
                &large,
                send_small_body_uncompressed(&large, None),
            );
            compression.response_header_filter(&mut large, false);
            assert_eq!(content_encoding(&large), Some(&b"gzip"[..]), "{length}");
        }
    }

    #[test]
    fn a_body_of_unknown_length_is_still_compressed() {
        let mut compression = gzip_ctx();
        let mut chunked = response(None);
        skip_compression_for_small_body(
            &mut compression,
            &chunked,
            send_small_body_uncompressed(&chunked, None),
        );
        compression.response_header_filter(&mut chunked, false);
        assert_eq!(content_encoding(&chunked), Some(&b"gzip"[..]));
    }

    #[test]
    fn an_informational_header_leaves_the_decision_to_the_final_one() {
        let mut compression = gzip_ctx();
        let mut early_hints = ResponseHeader::build(103, None).unwrap();
        early_hints.insert_header("Content-Length", "0").unwrap();
        skip_compression_for_small_body(
            &mut compression,
            &early_hints,
            send_small_body_uncompressed(&early_hints, None),
        );
        compression.response_header_filter(&mut early_hints, false);

        let mut large = response(Some("4096"));
        skip_compression_for_small_body(
            &mut compression,
            &large,
            send_small_body_uncompressed(&large, None),
        );
        compression.response_header_filter(&mut large, false);
        assert_eq!(content_encoding(&large), Some(&b"gzip"[..]));
    }

    const BROWSER: &[u8] = b"gzip, deflate, br, zstd";

    #[test]
    fn the_proxy_prefers_zstd_then_brotli_then_gzip() {
        assert_eq!(
            client_encodings(Some(BROWSER)),
            ClientEncodings::Preferred("zstd, br, gzip")
        );
        assert_eq!(
            client_encodings(Some(b"gzip, deflate, br")),
            ClientEncodings::Preferred("br, gzip")
        );
        assert_eq!(
            client_encodings(Some(b"gzip")),
            ClientEncodings::Preferred("gzip")
        );
        assert_eq!(
            client_encodings(Some(b"GZip , ZSTD")),
            ClientEncodings::Preferred("zstd, gzip")
        );
    }

    #[test]
    fn identity_is_refused_only_by_q_0_on_identity_or_the_wildcard() {
        for refusing in [
            &b"gzip, identity;q=0"[..],
            b"gzip, IDENTITY; Q=0",
            b"gzip, *;q=0",
            b"gzip, identity;q=nope",
            b"identity, gzip, identity;q=0",
        ] {
            assert!(
                identity_refused(Some(refusing)),
                "{}",
                String::from_utf8_lossy(refusing)
            );
        }
        for accepting in [
            &b"gzip"[..],
            b"gzip, identity",
            b"gzip, identity;q=0.5",
            b"identity;q=1, *;q=0",
            b"gzip, br;q=0",
            b"",
        ] {
            assert!(
                !identity_refused(Some(accepting)),
                "{}",
                String::from_utf8_lossy(accepting)
            );
        }
        assert!(!identity_refused(None));
    }

    #[test]
    fn a_small_body_is_still_compressed_for_a_client_that_refuses_identity() {
        let small = response(Some("300"));
        assert!(send_small_body_uncompressed(&small, Some(b"gzip")));
        assert!(send_small_body_uncompressed(&small, None));
        assert!(!send_small_body_uncompressed(
            &small,
            Some(b"gzip, identity;q=0")
        ));
        assert!(!send_small_body_uncompressed(&small, Some(b"gzip, *;q=0")));
        let large = response(Some("4096"));
        assert!(!send_small_body_uncompressed(&large, Some(b"gzip")));
    }

    #[test]
    fn an_encoding_refused_with_q_0_is_never_used() {
        assert_eq!(
            client_encodings(Some(b"zstd;q=0, br; q=0.0, gzip")),
            ClientEncodings::Preferred("gzip")
        );
        assert_eq!(
            client_encodings(Some(b"gzip;q=0")),
            ClientEncodings::NoneUsable
        );
        // Listed once as accepted and once as refused: refused.
        assert_eq!(
            client_encodings(Some(b"br, gzip, br;q=0")),
            ClientEncodings::Preferred("gzip")
        );
        // A weight that does not parse does not count as acceptance.
        assert_eq!(
            client_encodings(Some(b"zstd;q=abc, gzip;q=0.5")),
            ClientEncodings::Preferred("gzip")
        );
    }

    #[test]
    fn a_header_without_a_usable_encoding_is_told_apart_from_no_header() {
        assert_eq!(client_encodings(None), ClientEncodings::Unspecified);
        for header in [&b"identity"[..], b"*", b"deflate", b"", &[0xff, 0xfe][..]] {
            assert_eq!(client_encodings(Some(header)), ClientEncodings::NoneUsable);
        }
    }

    /// The encoding the proxy gives a final response, in Pingora's order.
    fn encode_for(client: &[u8], length: &str) -> Option<Vec<u8>> {
        let mut compression = gzip_ctx();
        let mut response = response(Some(length));
        skip_compression_for_small_body(
            &mut compression,
            &response,
            send_small_body_uncompressed(&response, None),
        );
        choose_client_encoding(&mut compression, client_encodings(Some(client)), &response);
        compression.response_header_filter(&mut response, false);
        content_encoding(&response).map(<[u8]>::to_vec)
    }

    #[test]
    fn a_browser_gets_zstd_and_a_gzip_only_client_gets_gzip() {
        assert_eq!(encode_for(BROWSER, "4096").as_deref(), Some(&b"zstd"[..]));
        assert_eq!(encode_for(b"gzip, br", "4096").as_deref(), Some(&b"br"[..]));
        assert_eq!(encode_for(b"gzip", "4096").as_deref(), Some(&b"gzip"[..]));
    }

    #[test]
    fn a_client_refusing_every_encoding_gets_none() {
        assert_eq!(encode_for(b"gzip;q=0", "4096"), None);
        assert_eq!(encode_for(b"identity", "4096"), None);
    }

    #[test]
    fn the_preference_never_overrides_the_small_body_rule() {
        assert_eq!(encode_for(BROWSER, "900"), None);
    }

    #[test]
    fn compression_switched_off_for_the_request_stays_off() {
        // SSE, WebSocket, streaming paths and HTTP/1.0 clients turn it off
        // before the response arrives.
        let mut compression = gzip_ctx();
        compression.adjust_level(0);
        let mut response = response(Some("4096"));
        choose_client_encoding(&mut compression, client_encodings(Some(BROWSER)), &response);
        compression.response_header_filter(&mut response, false);
        assert_eq!(content_encoding(&response), None);
    }

    #[test]
    fn no_accept_encoding_header_is_left_to_pingora() {
        let mut compression = gzip_ctx();
        let mut response = response(Some("4096"));
        choose_client_encoding(&mut compression, ClientEncodings::Unspecified, &response);
        compression.response_header_filter(&mut response, false);
        // The ctx was built for a client that accepts gzip, and kept as is.
        assert_eq!(content_encoding(&response), Some(&b"gzip"[..]));
    }

    #[test]
    fn each_encoding_actually_shrinks_the_body() {
        use bytes::Bytes;
        use pingora_core::protocols::http::HttpTask;
        let body = br#"{"id":1,"name":"example","tags":["a","b","c"],"active":true}"#.repeat(60);
        for client in [&b"zstd"[..], b"br", b"gzip"] {
            let mut compression = client_compression_ctx(match client_encodings(Some(client)) {
                ClientEncodings::Preferred(p) => p,
                other => panic!("{other:?}"),
            })
            .unwrap();
            let mut header = response(Some(&body.len().to_string()));
            compression.response_header_filter(&mut header, false);
            let mut sent = Vec::new();
            for mut task in [
                HttpTask::Body(Some(Bytes::from(body.clone())), false),
                HttpTask::Done,
            ] {
                compression.response_filter(&mut task);
                if let HttpTask::Body(Some(bytes), _) = task {
                    sent.extend_from_slice(&bytes);
                }
            }
            assert!(
                !sent.is_empty() && sent.len() < body.len() / 4,
                "{}: {} bytes for {}",
                String::from_utf8_lossy(client),
                sent.len(),
                body.len()
            );
        }
    }

    #[test]
    fn a_ctx_past_its_header_phase_is_left_alone() {
        // Calling adjust_level in the body phase panics inside Pingora.
        let mut compression = gzip_ctx();
        let mut large = response(Some("4096"));
        compression.response_header_filter(&mut large, false);
        assert!(!compression.is_header_phase());

        let small = response(Some("10"));
        skip_compression_for_small_body(
            &mut compression,
            &small,
            send_small_body_uncompressed(&small, None),
        );
        assert!(compression.is_enabled());
    }
}
