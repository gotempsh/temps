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
/// responses: how long past its lifetime a stored copy may answer for a
/// backend that cannot be reached. Never applied to a response whose
/// lifetime comes from `s-maxage`: that directive carries the meaning of
/// `proxy-revalidate` (RFC 9111 §5.2.2.10), so such a response is served
/// stale only as far as the app says so itself.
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

/// Whether a request asks that no stored response answer it before the app
/// has been asked: `Cache-Control: no-cache` (RFC 9111 §5.2.1.4), which a
/// browser sends on a forced reload. Such a request goes to the app, and
/// what the app answers replaces the stored copy for everyone.
pub fn request_wants_validation(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(split_list)
        .any(|directive| directive.trim().eq_ignore_ascii_case("no-cache"))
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
    /// Already past its lifetime and any `stale-while-revalidate` window.
    Expired,
}

/// How long a stored response may be used. Every duration is measured on
/// the response's age (RFC 9111 §4.2.3): the time since the app produced
/// it, not since this cache received it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetime {
    /// Fresh until it is this old.
    pub fresh: Duration,
    /// For this long past `fresh`, served stale while one background fetch
    /// refreshes it.
    pub stale_while_revalidate: Duration,
    /// For this long past `fresh` (RFC 5861 §4: both windows start when
    /// the response goes stale), served when the backend cannot answer.
    pub stale_if_error: Duration,
    /// How old the response already was when it arrived: its `Age`.
    pub age: Duration,
}

impl Lifetime {
    /// Where a response of this lifetime is at `age`, `None` once no
    /// window covers it.
    pub fn freshness_at(&self, age: Duration) -> Option<super::Freshness> {
        if age < self.fresh {
            Some(super::Freshness::Fresh)
        } else if age < self.fresh.saturating_add(self.stale_while_revalidate) {
            Some(super::Freshness::StaleWhileRevalidate)
        } else if age < self.fresh.saturating_add(self.stale_if_error) {
            Some(super::Freshness::StaleIfError)
        } else {
            None
        }
    }
}

/// A directive that carries a number of seconds. Only its first occurrence
/// counts (RFC 9111 §4.2.1), so a later `max-age=600` never extends a
/// `max-age=0`; a first occurrence that cannot be read counts as absent,
/// and what follows it is still ignored.
#[derive(Debug, Default, Clone, Copy)]
struct Seconds(Option<Option<u64>>);

impl Seconds {
    fn see(&mut self, argument: Option<&str>) {
        if self.0.is_none() {
            self.0 = Some(seconds(argument));
        }
    }

    fn get(self) -> Option<u64> {
        self.0.flatten()
    }
}

#[derive(Debug, Default)]
struct Directives {
    public: bool,
    forbidden: bool,
    no_stale: bool,
    max_age: Seconds,
    s_maxage: Seconds,
    stale_while_revalidate: Seconds,
    stale_if_error: Seconds,
}

/// A number of seconds as HTTP writes one (RFC 9111 §1.2.2): decimal
/// digits and nothing else, so no sign and no fraction. One too large to
/// hold counts as the largest.
fn delta_seconds(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(value.parse::<u64>().unwrap_or(u64::MAX))
}

/// The argument of a directive that carries seconds, bare or in one pair of
/// quotes.
fn seconds(value: Option<&str>) -> Option<u64> {
    let value = value?.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    delta_seconds(value).map(|value| value.min(MAX_LIFETIME_SECS))
}

/// The members of a comma-separated header value. A comma inside a quoted
/// string (RFC 9110 §5.6.4, with `\` escapes) belongs to its member, so
/// the text of a quoted argument is never read as a directive of its own.
fn split_list(value: &str) -> impl Iterator<Item = &str> {
    let mut members = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (index, byte) in value.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if byte == b',' && !quoted {
            members.push(&value[start..index]);
            start = index + 1;
        }
    }
    members.push(&value[start..]);
    members.into_iter()
}

fn directives(headers: &HeaderMap) -> Directives {
    let mut found = Directives::default();
    for value in headers.get_all(header::CACHE_CONTROL) {
        let Ok(value) = value.to_str() else {
            // An unreadable Cache-Control is treated as the strictest one.
            found.forbidden = true;
            continue;
        };
        for directive in split_list(value) {
            let (name, argument) = match directive.split_once('=') {
                Some((name, argument)) => (name, Some(argument)),
                None => (directive, None),
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "public" => found.public = true,
                "private" | "no-store" | "no-cache" => found.forbidden = true,
                "must-revalidate" | "proxy-revalidate" => found.no_stale = true,
                "max-age" => found.max_age.see(argument),
                "s-maxage" => found.s_maxage.see(argument),
                "stale-while-revalidate" => found.stale_while_revalidate.see(argument),
                "stale-if-error" => found.stale_if_error.see(argument),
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
    let s_maxage = found.s_maxage.get();
    let lifetime = match (s_maxage, found.max_age.get(), found.public) {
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
        .and_then(|value| delta_seconds(value.trim()))
        .unwrap_or(0);
    let (stale_while_revalidate, stale_if_error) = if found.no_stale {
        (0, 0)
    } else {
        // `s-maxage` means `proxy-revalidate`: no stale answer the app did
        // not ask for by name.
        let default_if_error = if s_maxage.is_some() {
            0
        } else {
            DEFAULT_STALE_IF_ERROR.as_secs()
        };
        (
            found.stale_while_revalidate.get().unwrap_or(0),
            found.stale_if_error.get().unwrap_or(default_if_error),
        )
    };
    // Nothing a visitor could be served without asking the backend first:
    // not worth the memory.
    if age >= lifetime.saturating_add(stale_while_revalidate) {
        return Err(NotStored::Expired);
    }
    Ok(Lifetime {
        fresh: Duration::from_secs(lifetime),
        stale_while_revalidate: Duration::from_secs(stale_while_revalidate),
        stale_if_error: Duration::from_secs(stale_if_error),
        age: Duration::from_secs(age),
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
    fn the_age_on_arrival_counts_against_the_lifetime() {
        use crate::edge_cache::Freshness;
        let stored = lifetime(&[("cache-control", "s-maxage=60"), ("age", "45")]).unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(60));
        assert_eq!(stored.age, Duration::from_secs(45));
        // Fresh for the fifteen seconds it has left, not for sixty more.
        assert_eq!(
            stored.freshness_at(Duration::from_secs(59)),
            Some(Freshness::Fresh)
        );
        assert_eq!(stored.freshness_at(Duration::from_secs(60)), None);
        assert_eq!(
            lifetime(&[("cache-control", "s-maxage=60"), ("age", "60")]),
            Err(NotStored::Expired)
        );
        // Already stale, but the app allows serving it while refreshing,
        // for what is left of that window.
        let stale = lifetime(&[
            ("cache-control", "s-maxage=60, stale-while-revalidate=300"),
            ("age", "90"),
        ])
        .unwrap();
        assert_eq!(
            stale.freshness_at(stale.age),
            Some(Freshness::StaleWhileRevalidate)
        );
        assert_eq!(stale.freshness_at(Duration::from_secs(360)), None);
        // Past that window too: nothing to serve without asking first.
        assert_eq!(
            lifetime(&[
                ("cache-control", "s-maxage=60, stale-while-revalidate=300"),
                ("age", "360"),
            ]),
            Err(NotStored::Expired)
        );
    }

    /// RFC 5861: both stale windows start when the response goes stale.
    /// `stale-if-error=60` never means "sixty seconds after the
    /// revalidation window".
    #[test]
    fn both_stale_windows_start_when_the_response_goes_stale() {
        use crate::edge_cache::Freshness;
        let stored = lifetime(&[(
            "cache-control",
            "public, max-age=10, stale-while-revalidate=30, stale-if-error=60",
        )])
        .unwrap();
        let at = |seconds| stored.freshness_at(Duration::from_secs(seconds));
        assert_eq!(at(9), Some(Freshness::Fresh));
        assert_eq!(at(10), Some(Freshness::StaleWhileRevalidate));
        assert_eq!(at(39), Some(Freshness::StaleWhileRevalidate));
        assert_eq!(at(40), Some(Freshness::StaleIfError));
        assert_eq!(at(69), Some(Freshness::StaleIfError));
        assert_eq!(at(70), None, "sixty seconds stale is the limit, not ninety");
        assert_eq!(at(85), None);
    }

    /// `s-maxage` carries the meaning of `proxy-revalidate`: without a
    /// stale directive of its own, such a response is never served stale.
    #[test]
    fn s_maxage_gets_no_stale_window_it_did_not_ask_for() {
        use crate::edge_cache::Freshness;
        let bare = lifetime(&[("cache-control", "s-maxage=60")]).unwrap();
        assert_eq!(bare.stale_if_error, Duration::ZERO);
        assert_eq!(
            bare.freshness_at(Duration::from_secs(59)),
            Some(Freshness::Fresh)
        );
        assert_eq!(bare.freshness_at(Duration::from_secs(60)), None);
        // Also with `public, max-age` next to it: `s-maxage` is the one
        // that applies here.
        let both = lifetime(&[("cache-control", "public, max-age=600, s-maxage=60")]).unwrap();
        assert_eq!(both.stale_if_error, Duration::ZERO);
        // What the app asks for by name is honoured.
        let asked = lifetime(&[("cache-control", "s-maxage=60, stale-if-error=300")]).unwrap();
        assert_eq!(asked.stale_if_error, Duration::from_secs(300));
        // And `public, max-age` keeps the default.
        let public = lifetime(&[("cache-control", "public, max-age=60")]).unwrap();
        assert_eq!(public.stale_if_error, DEFAULT_STALE_IF_ERROR);
    }

    /// A comma inside a quoted argument does not end the directive, so the
    /// text of an extension is never read as permission to store.
    #[test]
    fn quoted_text_is_not_read_as_a_directive() {
        for value in [
            r#"note="a, public, max-age=600""#,
            r#"note="a, s-maxage=600""#,
            r#"note="an \" escaped quote, s-maxage=600""#,
            r#"max-age=5, note="x, public""#,
        ] {
            assert_eq!(
                lifetime(&[("cache-control", value)]),
                Err(NotStored::NoSharedLifetime),
                "{value}"
            );
        }
        // Directives around a quoted argument still count.
        let stored = lifetime(&[(
            "cache-control",
            r#"public, note="a, no-store, private", max-age=600"#,
        )])
        .unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(600));
        assert_eq!(
            lifetime(&[(
                "cache-control",
                r#"public, max-age=600, note="a, b", no-store"#
            )]),
            Err(NotStored::Forbidden)
        );
        // A quoted number is still a number.
        assert_eq!(
            lifetime(&[("cache-control", r#"s-maxage="60""#)])
                .unwrap()
                .fresh,
            Duration::from_secs(60)
        );
        assert_eq!(
            split_list(r#"a, b="c, d", e"#).collect::<Vec<_>>(),
            ["a", r#" b="c, d""#, " e"]
        );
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

    /// A forced reload is the visitor asking for the app's answer.
    #[test]
    fn a_request_that_says_no_cache_wants_the_app_asked() {
        for value in ["no-cache", "max-age=0, No-Cache", " no-cache "] {
            assert!(
                request_wants_validation(&headers(&[("cache-control", value)])),
                "{value}"
            );
        }
        assert!(request_wants_validation(&headers(&[
            ("cache-control", "max-stale=5"),
            ("cache-control", "no-cache"),
        ])));
        for value in ["max-age=0", "no-cache-please", r#"note="no-cache""#] {
            assert!(
                !request_wants_validation(&headers(&[("cache-control", value)])),
                "{value}"
            );
        }
        assert!(!request_wants_validation(&HeaderMap::new()));
        // Not a directive of a request's Pragma or of anything else.
        assert!(!request_wants_validation(&headers(&[(
            "pragma", "no-cache"
        )])));
    }

    /// RFC 9111 §4.2.1: of several values for one directive the first is
    /// used, so a response cannot be kept longer by saying it twice.
    #[test]
    fn only_the_first_of_a_repeated_directive_counts() {
        assert_eq!(
            lifetime(&[("cache-control", "public, max-age=0, max-age=600")]),
            Err(NotStored::Expired)
        );
        let stored = lifetime(&[("cache-control", "public, max-age=60, max-age=600")]).unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(60));
        // Also across two header lines.
        let stored = lifetime(&[
            ("cache-control", "s-maxage=30"),
            ("cache-control", "s-maxage=600"),
        ])
        .unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(30));
        // And for the stale windows.
        let stored = lifetime(&[(
            "cache-control",
            "s-maxage=30, stale-while-revalidate=5, stale-if-error=7, \
             stale-while-revalidate=500, stale-if-error=700",
        )])
        .unwrap();
        assert_eq!(stored.stale_while_revalidate, Duration::from_secs(5));
        assert_eq!(stored.stale_if_error, Duration::from_secs(7));
        // A first value that cannot be read is no lifetime at all; the
        // second does not stand in for it.
        assert_eq!(
            lifetime(&[("cache-control", "public, max-age=soon, max-age=600")]),
            Err(NotStored::NoSharedLifetime)
        );
    }

    /// HTTP's seconds are digits. Rust's parser also takes a sign, which
    /// would make `s-maxage=+60` a lifetime the app never wrote.
    #[test]
    fn a_lifetime_is_decimal_digits_and_nothing_else() {
        for value in [
            "s-maxage=+60",
            "s-maxage=-60",
            "s-maxage=6.5",
            "s-maxage=60s",
            "s-maxage=",
            "s-maxage",
            r#"s-maxage="+60""#,
            r#"s-maxage=""60"""#,
            "public, max-age=+60",
            "public, max-age=0x10",
        ] {
            assert_eq!(
                lifetime(&[("cache-control", value)]),
                Err(NotStored::NoSharedLifetime),
                "{value}"
            );
        }
        // The first occurrence still counts, unreadable as it is.
        assert_eq!(
            lifetime(&[("cache-control", "s-maxage=+60, s-maxage=60")]),
            Err(NotStored::NoSharedLifetime)
        );
        // Too many digits to hold is the longest lifetime, not none.
        let stored = lifetime(&[("cache-control", "s-maxage=99999999999999999999999")]).unwrap();
        assert_eq!(stored.fresh, Duration::from_secs(MAX_LIFETIME_SECS));
        // The same for the age a response arrives with.
        let stored = lifetime(&[("cache-control", "s-maxage=60"), ("age", "+59")]).unwrap();
        assert_eq!(stored.age, Duration::ZERO);
        let stored = lifetime(&[("cache-control", "s-maxage=60"), ("age", " 59 ")]).unwrap();
        assert_eq!(stored.age, Duration::from_secs(59));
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
