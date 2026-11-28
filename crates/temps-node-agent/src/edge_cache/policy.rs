// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the edge cache may store and for how long (ADR-119 D3).
//!
//! Pure functions over headers. The rule throughout: the app decides. A
//! response is stored only when its own `Cache-Control` says a shared cache
//! may keep it; nothing is inferred from the path or the file extension.

use std::time::Duration;

use axum::http::{header, HeaderMap, Method, StatusCode};

/// `stale-if-error` when the app gives none and does not forbid stale
/// responses: how long a stored copy may answer for a backend that cannot
/// be reached.
pub const DEFAULT_STALE_IF_ERROR: Duration = Duration::from_secs(24 * 60 * 60);

/// Longest freshness, `stale-while-revalidate` or `stale-if-error` taken
/// from a response: a year, the conventional "forever" of `max-age`.
const MAX_LIFETIME_SECS: u64 = 365 * 24 * 60 * 60;

/// Which content encodings a request accepts, of the two the cache stores.
/// Part of the cache key, so a compressed copy is only ever served to a
/// client that asked for that encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EncodingClass(u8);

impl EncodingClass {
    const GZIP: u8 = 0b01;
    const BR: u8 = 0b10;

    /// What a browser sends (`gzip, deflate, br, zstd`): the class a
    /// deployment is pre-warmed for.
    pub const BROWSER: EncodingClass = EncodingClass(Self::GZIP | Self::BR);
    /// A client that accepts no compression.
    pub const IDENTITY: EncodingClass = EncodingClass(0);

    /// The class of a request's `Accept-Encoding`. An encoding listed with
    /// `q=0` is refused, not accepted.
    pub fn from_request(headers: &HeaderMap) -> Self {
        let mut class = 0;
        for value in headers.get_all(header::ACCEPT_ENCODING) {
            let Ok(value) = value.to_str() else { continue };
            for item in value.split(',') {
                let mut parts = item.split(';');
                let coding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
                let refused = parts.any(|parameter| {
                    let parameter = parameter.trim().to_ascii_lowercase();
                    parameter
                        .strip_prefix("q=")
                        .and_then(|q| q.trim().parse::<f32>().ok())
                        .is_some_and(|q| q <= 0.0)
                });
                if refused {
                    continue;
                }
                match coding.as_str() {
                    "gzip" | "x-gzip" => class |= Self::GZIP,
                    "br" => class |= Self::BR,
                    _ => {}
                }
            }
        }
        EncodingClass(class)
    }

    /// The `Accept-Encoding` sent to the backend for a request of this
    /// class, so every request of one class asks for the same thing and the
    /// stored copy fits all of them. `None` asks for no compression.
    pub fn upstream_accept_encoding(self) -> Option<&'static str> {
        match self.0 {
            0b01 => Some("gzip"),
            0b10 => Some("br"),
            0b11 => Some("gzip, br"),
            _ => None,
        }
    }

    /// Whether a response with this `Content-Encoding` may be stored for,
    /// and served to, this class. Anything but identity, gzip and brotli is
    /// refused: the class does not record whether the client accepts it.
    pub fn admits(self, content_encoding: Option<&str>) -> bool {
        match content_encoding.map(|value| value.trim().to_ascii_lowercase()) {
            None => true,
            Some(value) => match value.as_str() {
                "" | "identity" => true,
                "gzip" | "x-gzip" => self.0 & Self::GZIP != 0,
                "br" => self.0 & Self::BR != 0,
                _ => false,
            },
        }
    }

    /// One character for the cache key.
    pub fn key_char(self) -> char {
        match self.0 {
            0b01 => 'g',
            0b10 => 'b',
            0b11 => 'x',
            _ => 'i',
        }
    }
}

/// Whether a request may be answered from, or fill, the cache. Requests
/// that carry credentials, ask for a range, or are not plain `GET`s always
/// go to the app.
pub fn request_is_candidate(method: &Method, headers: &HeaderMap) -> bool {
    method == Method::GET
        && !headers.contains_key(header::AUTHORIZATION)
        && !headers.contains_key(header::RANGE)
        && !headers.contains_key(header::UPGRADE)
}

/// Why a response was not stored. Counted, never logged per request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotStored {
    /// Anything but `200 OK`.
    Status,
    /// `private`, `no-store` or `no-cache`.
    Forbidden,
    /// No `s-maxage`, and no `max-age` together with `public`.
    NoSharedLifetime,
    /// The response sets a cookie.
    SetsCookie,
    /// `Vary` names something other than `Accept-Encoding`.
    Varies,
    /// A `Content-Encoding` the request's class does not admit.
    Encoding,
    /// Already as old as its lifetime, with no stale window.
    Expired,
}

/// How long a stored response may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetime {
    /// Served as fresh for this long from now.
    pub fresh: Duration,
    /// After that, served stale while one background fetch refreshes it.
    pub stale_while_revalidate: Duration,
    /// After that, served only when the backend cannot answer.
    pub stale_if_error: Duration,
}

#[derive(Debug, Default)]
struct Directives {
    public: bool,
    forbidden: bool,
    no_stale: bool,
    max_age: Option<u64>,
    s_maxage: Option<u64>,
    stale_while_revalidate: Option<u64>,
    stale_if_error: Option<u64>,
}

fn seconds(value: Option<&str>) -> Option<u64> {
    value
        .map(|value| value.trim().trim_matches('"'))
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.min(MAX_LIFETIME_SECS))
}

fn directives(headers: &HeaderMap) -> Directives {
    let mut found = Directives::default();
    for value in headers.get_all(header::CACHE_CONTROL) {
        let Ok(value) = value.to_str() else {
            // An unreadable Cache-Control is treated as the strictest one.
            found.forbidden = true;
            continue;
        };
        for directive in value.split(',') {
            let (name, argument) = match directive.split_once('=') {
                Some((name, argument)) => (name, Some(argument)),
                None => (directive, None),
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "public" => found.public = true,
                "private" | "no-store" | "no-cache" => found.forbidden = true,
                "must-revalidate" | "proxy-revalidate" => found.no_stale = true,
                "max-age" => found.max_age = seconds(argument),
                "s-maxage" => found.s_maxage = seconds(argument),
                "stale-while-revalidate" => found.stale_while_revalidate = seconds(argument),
                "stale-if-error" => found.stale_if_error = seconds(argument),
                _ => {}
            }
        }
    }
    found
}

/// The lifetime of a response for a shared cache, or why it is not stored.
pub fn response_lifetime(
    status: StatusCode,
    headers: &HeaderMap,
    class: EncodingClass,
) -> Result<Lifetime, NotStored> {
    if status != StatusCode::OK {
        return Err(NotStored::Status);
    }
    if headers.contains_key(header::SET_COOKIE) {
        return Err(NotStored::SetsCookie);
    }
    let found = directives(headers);
    if found.forbidden {
        return Err(NotStored::Forbidden);
    }
    let lifetime = match (found.s_maxage, found.max_age, found.public) {
        (Some(shared), _, _) => shared,
        (None, Some(max_age), true) => max_age,
        _ => return Err(NotStored::NoSharedLifetime),
    };
    for value in headers.get_all(header::VARY) {
        let only_encoding = value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .all(|name| name.trim().eq_ignore_ascii_case("accept-encoding"))
        });
        if !only_encoding {
            return Err(NotStored::Varies);
        }
    }
    let content_encoding = headers
        .get(header::CONTENT_ENCODING)
        .map(|value| value.to_str().unwrap_or("unreadable"));
    if !class.admits(content_encoding) {
        return Err(NotStored::Encoding);
    }
    // Time the response already spent in a cache between the app and here.
    let age = headers
        .get(header::AGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let fresh = lifetime.saturating_sub(age);
    let (stale_while_revalidate, stale_if_error) = if found.no_stale {
        (0, 0)
    } else {
        (
            found.stale_while_revalidate.unwrap_or(0),
            found
                .stale_if_error
                .unwrap_or(DEFAULT_STALE_IF_ERROR.as_secs()),
        )
    };
    if fresh == 0 && stale_while_revalidate == 0 {
        return Err(NotStored::Expired);
    }
    Ok(Lifetime {
        fresh: Duration::from_secs(fresh),
        stale_while_revalidate: Duration::from_secs(stale_while_revalidate),
        stale_if_error: Duration::from_secs(stale_if_error),
    })
}

/// Whether a request's `If-None-Match` is satisfied by a stored `ETag`, so
/// the answer is `304` with no body. Weak comparison, as RFC 9110 asks for
/// `If-None-Match`.
pub fn if_none_match_satisfied(request: &HeaderMap, stored_etag: Option<&str>) -> bool {
    let Some(stored) = stored_etag else {
        return false;
    };
    let opaque = |tag: &str| tag.trim().trim_start_matches("W/").to_string();
    let stored = opaque(stored);
    request
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|candidate| candidate.trim() == "*" || opaque(candidate) == stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn lifetime(pairs: &[(&str, &str)]) -> Result<Lifetime, NotStored> {
        response_lifetime(StatusCode::OK, &headers(pairs), EncodingClass::BROWSER)
    }

    #[test]
    fn an_immutable_asset_is_stored_for_its_max_age() {
        let stored = lifetime(&[("cache-control", "public, max-age=31536000, immutable")]).unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(31_536_000));
        assert_eq!(stored.stale_while_revalidate, Duration::ZERO);
        assert_eq!(stored.stale_if_error, DEFAULT_STALE_IF_ERROR);
    }

    #[test]
    fn s_maxage_wins_over_max_age_and_needs_no_public() {
        let stored = lifetime(&[("cache-control", "max-age=0, s-maxage=60")]).unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(60));
    }

    /// A response the app did not mark for shared caches is never stored,
    /// whatever its path looks like. This is the `temps-edge` bug.
    #[test]
    fn a_response_without_a_shared_lifetime_is_not_stored() {
        assert_eq!(lifetime(&[]), Err(NotStored::NoSharedLifetime));
        assert_eq!(
            lifetime(&[("cache-control", "max-age=3600")]),
            Err(NotStored::NoSharedLifetime),
            "max-age without public is for the browser only"
        );
        assert_eq!(
            lifetime(&[("cache-control", "public")]),
            Err(NotStored::NoSharedLifetime)
        );
    }

    #[test]
    fn private_no_store_and_no_cache_are_never_stored() {
        for value in [
            "private, max-age=600",
            "no-store",
            "public, max-age=600, no-cache",
            "s-maxage=600, PRIVATE",
        ] {
            assert_eq!(
                lifetime(&[("cache-control", value)]),
                Err(NotStored::Forbidden),
                "{value}"
            );
        }
        // Split across two header lines, the strictest still wins.
        assert_eq!(
            lifetime(&[
                ("cache-control", "public, max-age=600"),
                ("cache-control", "no-store")
            ]),
            Err(NotStored::Forbidden)
        );
    }

    #[test]
    fn a_response_that_sets_a_cookie_is_not_stored() {
        assert_eq!(
            lifetime(&[
                ("cache-control", "public, max-age=600"),
                ("set-cookie", "session=abc")
            ]),
            Err(NotStored::SetsCookie)
        );
    }

    #[test]
    fn only_vary_accept_encoding_is_storable() {
        let cacheable = ("cache-control", "public, max-age=600");
        assert!(lifetime(&[cacheable, ("vary", "Accept-Encoding")]).is_ok());
        for vary in ["Cookie", "Accept-Encoding, User-Agent", "*"] {
            assert_eq!(
                lifetime(&[cacheable, ("vary", vary)]),
                Err(NotStored::Varies),
                "{vary}"
            );
        }
        assert_eq!(
            lifetime(&[cacheable, ("vary", "accept-encoding"), ("vary", "origin")]),
            Err(NotStored::Varies)
        );
    }

    #[test]
    fn only_success_is_stored() {
        for status in [
            StatusCode::NOT_MODIFIED,
            StatusCode::NOT_FOUND,
            StatusCode::PARTIAL_CONTENT,
            StatusCode::FOUND,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert_eq!(
                response_lifetime(
                    status,
                    &headers(&[("cache-control", "public, max-age=600")]),
                    EncodingClass::BROWSER
                ),
                Err(NotStored::Status),
                "{status}"
            );
        }
    }

    #[test]
    fn age_is_taken_off_the_lifetime() {
        let stored = lifetime(&[("cache-control", "s-maxage=60"), ("age", "45")]).unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(15));
        assert_eq!(
            lifetime(&[("cache-control", "s-maxage=60"), ("age", "60")]),
            Err(NotStored::Expired)
        );
        // Already stale, but the app allows serving it while refreshing.
        let stale = lifetime(&[
            ("cache-control", "s-maxage=60, stale-while-revalidate=300"),
            ("age", "90"),
        ])
        .unwrap();
        assert_eq!(stale.fresh, Duration::ZERO);
        assert_eq!(stale.stale_while_revalidate, Duration::from_secs(300));
    }

    #[test]
    fn stale_windows_come_from_the_response() {
        let stored = lifetime(&[(
            "cache-control",
            "s-maxage=10, stale-while-revalidate=30, stale-if-error=600",
        )])
        .unwrap();
        assert_eq!(stored.stale_while_revalidate, Duration::from_secs(30));
        assert_eq!(stored.stale_if_error, Duration::from_secs(600));
    }

    #[test]
    fn must_revalidate_forbids_every_stale_answer() {
        for directive in ["must-revalidate", "proxy-revalidate"] {
            let stored = lifetime(&[(
                "cache-control",
                &format!("s-maxage=10, stale-while-revalidate=30, stale-if-error=600, {directive}"),
            )])
            .unwrap();
            assert_eq!(stored.stale_while_revalidate, Duration::ZERO, "{directive}");
            assert_eq!(stored.stale_if_error, Duration::ZERO, "{directive}");
        }
    }

    #[test]
    fn a_lifetime_is_capped_at_a_year_and_garbage_is_ignored() {
        let stored = lifetime(&[("cache-control", "s-maxage=99999999999")]).unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(MAX_LIFETIME_SECS));
        assert_eq!(
            lifetime(&[("cache-control", "s-maxage=soon")]),
            Err(NotStored::NoSharedLifetime)
        );
        assert_eq!(
            lifetime(&[("cache-control", "s-maxage=-5")]),
            Err(NotStored::NoSharedLifetime)
        );
    }

    #[test]
    fn the_encoding_class_reads_accept_encoding() {
        let class =
            |value: &str| EncodingClass::from_request(&headers(&[("accept-encoding", value)]));
        assert_eq!(class("gzip, deflate, br, zstd"), EncodingClass::BROWSER);
        assert_eq!(class("gzip").upstream_accept_encoding(), Some("gzip"));
        assert_eq!(class("BR").upstream_accept_encoding(), Some("br"));
        assert_eq!(class("deflate, zstd"), EncodingClass::IDENTITY);
        assert_eq!(class("gzip;q=0, br"), class("br"));
        assert_eq!(class("gzip;q=0.5"), class("gzip"));
        assert_eq!(
            EncodingClass::from_request(&HeaderMap::new()),
            EncodingClass::IDENTITY
        );
        assert_eq!(EncodingClass::IDENTITY.upstream_accept_encoding(), None);
        // Four classes, four key characters.
        let keys: std::collections::HashSet<char> = ["", "gzip", "br", "gzip, br"]
            .iter()
            .map(|value| class(value).key_char())
            .collect();
        assert_eq!(keys.len(), 4);
    }

    /// A compressed copy must never reach a client that did not ask for it.
    #[test]
    fn a_class_admits_only_encodings_its_clients_accept() {
        let gzip_only = EncodingClass::from_request(&headers(&[("accept-encoding", "gzip")]));
        assert!(gzip_only.admits(None));
        assert!(gzip_only.admits(Some("gzip")));
        assert!(!gzip_only.admits(Some("br")));
        assert!(!EncodingClass::IDENTITY.admits(Some("gzip")));
        assert!(EncodingClass::IDENTITY.admits(Some("identity")));
        // zstd is never stored: the class does not say who accepts it.
        assert!(!EncodingClass::BROWSER.admits(Some("zstd")));
        assert!(!EncodingClass::BROWSER.admits(Some("gzip, br")));

        assert_eq!(
            response_lifetime(
                StatusCode::OK,
                &headers(&[
                    ("cache-control", "public, max-age=600"),
                    ("content-encoding", "br")
                ]),
                gzip_only
            ),
            Err(NotStored::Encoding)
        );
    }

    #[test]
    fn only_plain_gets_without_credentials_are_candidates() {
        let none = HeaderMap::new();
        assert!(request_is_candidate(&Method::GET, &none));
        assert!(!request_is_candidate(&Method::HEAD, &none));
        assert!(!request_is_candidate(&Method::POST, &none));
        assert!(!request_is_candidate(
            &Method::GET,
            &headers(&[("authorization", "Bearer token")])
        ));
        assert!(!request_is_candidate(
            &Method::GET,
            &headers(&[("range", "bytes=0-99")])
        ));
        assert!(!request_is_candidate(
            &Method::GET,
            &headers(&[("upgrade", "websocket")])
        ));
        // A cookie alone does not disqualify the request: the response
        // decides, and a response for one visitor says `private`.
        assert!(request_is_candidate(
            &Method::GET,
            &headers(&[("cookie", "session=abc")])
        ));
    }

    #[test]
    fn if_none_match_compares_weakly_and_accepts_a_list() {
        let request = |value: &str| headers(&[("if-none-match", value)]);
        assert!(if_none_match_satisfied(
            &request("\"abc\""),
            Some("\"abc\"")
        ));
        assert!(if_none_match_satisfied(
            &request("W/\"abc\""),
            Some("\"abc\"")
        ));
        assert!(if_none_match_satisfied(
            &request("\"abc\""),
            Some("W/\"abc\"")
        ));
        assert!(if_none_match_satisfied(
            &request("\"old\", \"abc\""),
            Some("\"abc\"")
        ));
        assert!(if_none_match_satisfied(&request("*"), Some("\"abc\"")));
        assert!(!if_none_match_satisfied(
            &request("\"old\""),
            Some("\"abc\"")
        ));
        assert!(!if_none_match_satisfied(&request("\"abc\""), None));
        assert!(!if_none_match_satisfied(&HeaderMap::new(), Some("\"abc\"")));
    }
}
