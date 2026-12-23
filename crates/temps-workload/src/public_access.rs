// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which parts of a workload's HTTP surface are reachable without a
//! credential, while everything else stays behind its access gate.
//!
//! A sandbox preview is gated as a whole (`temps_login`, `password` or
//! `public` — see `temps_entities::ingress_mode::SandboxPreviewAccess`).
//! That is the right default, and it is also why a caller that cannot hold
//! a cookie or sign in — a provider calling back, a script, another
//! service — cannot reach a gated workload at all. Public access carves
//! named exceptions out of the gate, one rule per port:
//!
//! - [`PublicPortRule`] with no `paths`: every path on that port is public;
//! - [`PublicPortRule`] with `paths`: only those paths are, each either an
//!   exact path (`/api/hook`) or a trailing-wildcard prefix
//!   (`/api/events/*`). Every other path on the port is gated as before.
//!
//! The rules say nothing about who the caller is, so they are deliberately
//! narrow and explicit: a rule naming no path at all is refused, `/` and
//! `/*` are refused (that is what `public` access on the whole preview is
//! for), and `*` is only ever a trailing segment.
//!
//! # Matching
//!
//! Build the enforcing form once per configuration change with
//! [`SandboxPublicAccess::compile`], then ask it per request. A request
//! path is normalised first with [`normalize_request_path`]:
//! percent-decoded once, `.` and `..` resolved, repeated slashes collapsed
//! and a trailing slash removed. So `/api/hook/../admin` is matched as
//! `/admin` and never reaches a rule for `/api/hook`, and
//! `/api/events-evil` does not match `/api/events/*` — a prefix only ever
//! matches at a segment boundary.
//!
//! Stored patterns hold no percent-escape, so they are compared against the
//! decoded path directly.

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

/// The most rules one workload may hold: one per port it serves, and a
/// workload serving more than this many public ports wants `public` access
/// instead.
pub const MAX_PUBLIC_RULES: usize = 20;

/// The most path patterns one rule may list. The proxy walks them per
/// request to a gated workload, so the bound keeps that cost fixed.
pub const MAX_PUBLIC_PATHS_PER_RULE: usize = 20;

/// The longest path pattern, in bytes.
pub const MAX_PUBLIC_PATH_LEN: usize = 256;

/// The path namespace the proxy answers itself on a preview address (the
/// preview login and logout). A rule may not name a path in it: the
/// workload would never receive the request, so the API would report an
/// address as public that the application cannot serve.
pub const RESERVED_PREVIEW_PATH_PREFIX: &str = "/__temps";

/// One port's public surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PublicPortRule {
    /// The port inside the workload this rule is about, 1-65535.
    #[cfg_attr(feature = "openapi", schema(example = 3000))]
    pub port: u16,
    /// The public paths on that port. Omitted (or `null`) makes the whole
    /// port public; an empty list is refused, since it reads either way.
    ///
    /// Each entry is an exact path (`/api/hook`) or a prefix: a path whose
    /// last segment is a lone `*`, such as `/api/events` with that segment
    /// added. A prefix matches itself and anything below it, never a longer
    /// sibling name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
}

impl PublicPortRule {
    /// A rule making every path on `port` public.
    pub fn whole_port(port: u16) -> Self {
        Self { port, paths: None }
    }

    /// A rule making only `paths` on `port` public.
    pub fn paths(port: u16, paths: &[&str]) -> Self {
        Self {
            port,
            paths: Some(paths.iter().map(|p| (*p).to_string()).collect()),
        }
    }

    /// Whether this rule opens the whole port.
    pub fn is_whole_port(&self) -> bool {
        self.paths.is_none()
    }
}

/// A workload's public surface. Build it from untrusted input with
/// [`SandboxPublicAccess::normalized`], which validates it and puts it in
/// its canonical form; only a normalized value is stored or enforced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SandboxPublicAccess {
    /// At most [`MAX_PUBLIC_RULES`], at most one per port. Empty (the
    /// default) means nothing is public: the access gate decides every
    /// request, exactly as it did before this setting existed.
    #[serde(default)]
    pub rules: Vec<PublicPortRule>,
}

/// Why a public-access configuration was refused. Every variant names the
/// offending value and where it was.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PublicAccessError {
    #[error("public access has {count} rules; at most {max} are allowed")]
    TooManyRules { count: usize, max: usize },

    #[error("rule {index}: port 0 is not a port; give the port the workload serves on")]
    ZeroPort { index: usize },

    #[error(
        "rule {index}: port {port} appears in more than one rule; \
         give one rule per port, listing all of its paths"
    )]
    DuplicatePort { index: usize, port: u16 },

    #[error(
        "rule {index}: port {port} is not one this sandbox declared ({declared}); \
         declare it when creating the sandbox, or use one of those"
    )]
    UndeclaredPort {
        index: usize,
        port: u16,
        declared: String,
    },

    #[error(
        "rule {index} for port {port} has an empty 'paths' list; \
         omit 'paths' to make the whole port public, or remove the rule"
    )]
    EmptyPaths { index: usize, port: u16 },

    #[error("rule {index} for port {port} lists {count} paths; at most {max} are allowed")]
    TooManyPaths {
        index: usize,
        port: u16,
        count: usize,
        max: usize,
    },

    #[error(
        "rule {index} path {path_index} '{path}' is invalid: {reason}. \
         A path is an exact path like '/api/hook', or a prefix like '/api/events/*'"
    )]
    InvalidPath {
        index: usize,
        path_index: usize,
        path: String,
        reason: PathRejection,
    },
}

/// Why one path pattern was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRejection {
    /// Not rooted at `/`.
    NotAbsolute,
    /// Longer than [`MAX_PUBLIC_PATH_LEN`].
    TooLong,
    /// `/` or `/*`: that is the whole port, which `paths` may not express.
    OpensEverything,
    /// A `*` anywhere but as a trailing `/*` segment.
    MisplacedWildcard,
    /// A `.` or `..` segment, which normalisation would resolve away.
    RelativeSegment,
    /// A percent-escape: patterns are compared against the decoded path, so
    /// they are written decoded.
    PercentEscape,
    /// A query string or fragment, which is not part of a path.
    QueryOrFragment,
    /// A space, control character or other byte not allowed in a path.
    IllegalCharacter,
    /// An empty segment left by a repeated or trailing slash.
    EmptySegment,
    /// Under [`RESERVED_PREVIEW_PATH_PREFIX`], which the proxy answers itself (the
    /// preview login and logout), so the workload never receives it.
    Reserved,
}

impl fmt::Display for PathRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PathRejection::NotAbsolute => "it does not start with '/'",
            PathRejection::TooLong => "it is longer than 256 characters",
            PathRejection::OpensEverything => {
                "it would make every path on the port public; omit 'paths' instead"
            }
            PathRejection::MisplacedWildcard => {
                "'*' is only allowed as the last segment, written '/*'"
            }
            PathRejection::RelativeSegment => "it contains a '.' or '..' segment",
            PathRejection::PercentEscape => {
                "it contains a '%' escape; write the path decoded, as the proxy matches it"
            }
            PathRejection::QueryOrFragment => "a path carries no '?' query or '#' fragment",
            PathRejection::IllegalCharacter => {
                "it contains a space, a control character or a backslash"
            }
            PathRejection::EmptySegment => "it has an empty segment (a repeated '/')",
            PathRejection::Reserved => {
                "paths under '/__temps' are answered by Temps itself and never reach the sandbox"
            }
        })
    }
}

impl SandboxPublicAccess {
    /// Nothing public: the access gate decides every request.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Validate and canonicalise caller input.
    ///
    /// `declared_ports` are the ports the workload said it serves. When it
    /// declared any, a rule may only name one of them — a rule for a port
    /// nothing listens on is a configuration mistake worth reporting rather
    /// than storing. A workload that declared none (the ports are not known
    /// up front) accepts any port, which is no weaker: a rule still only
    /// affects the address of the port it names.
    ///
    /// Canonical form: rules sorted by port, each rule's paths deduplicated
    /// in the order given, each pattern with its trailing slash removed and
    /// a prefix written exactly `<prefix>/*`.
    pub fn normalized(mut self, declared_ports: &[u16]) -> Result<Self, PublicAccessError> {
        if self.rules.len() > MAX_PUBLIC_RULES {
            return Err(PublicAccessError::TooManyRules {
                count: self.rules.len(),
                max: MAX_PUBLIC_RULES,
            });
        }
        let mut seen: Vec<u16> = Vec::with_capacity(self.rules.len());
        for (index, rule) in self.rules.iter_mut().enumerate() {
            if rule.port == 0 {
                return Err(PublicAccessError::ZeroPort { index });
            }
            if seen.contains(&rule.port) {
                return Err(PublicAccessError::DuplicatePort {
                    index,
                    port: rule.port,
                });
            }
            seen.push(rule.port);
            if !declared_ports.is_empty() && !declared_ports.contains(&rule.port) {
                return Err(PublicAccessError::UndeclaredPort {
                    index,
                    port: rule.port,
                    declared: declared_ports
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            }
            let Some(paths) = rule.paths.as_mut() else {
                continue;
            };
            if paths.is_empty() {
                return Err(PublicAccessError::EmptyPaths {
                    index,
                    port: rule.port,
                });
            }
            if paths.len() > MAX_PUBLIC_PATHS_PER_RULE {
                return Err(PublicAccessError::TooManyPaths {
                    index,
                    port: rule.port,
                    count: paths.len(),
                    max: MAX_PUBLIC_PATHS_PER_RULE,
                });
            }
            let mut canonical: Vec<String> = Vec::with_capacity(paths.len());
            for (path_index, raw) in paths.iter().enumerate() {
                let pattern = canonical_pattern(raw.trim()).map_err(|reason| {
                    PublicAccessError::InvalidPath {
                        index,
                        path_index,
                        path: raw.clone(),
                        reason,
                    }
                })?;
                if !canonical.contains(&pattern) {
                    canonical.push(pattern);
                }
            }
            *paths = canonical;
        }
        self.rules.sort_by_key(|rule| rule.port);
        Ok(self)
    }

    /// The enforcing form: parsed once, then matched per request without
    /// allocating.
    pub fn compile(&self) -> CompiledPublicAccess {
        CompiledPublicAccess {
            rules: self
                .rules
                .iter()
                .map(|rule| CompiledPortRule {
                    port: rule.port,
                    paths: rule
                        .paths
                        .as_ref()
                        .map(|paths| paths.iter().map(|path| PathPattern::parse(path)).collect()),
                })
                .collect(),
        }
    }
}

/// Canonical form of one caller-supplied pattern, or why it is refused.
fn canonical_pattern(path: &str) -> Result<String, PathRejection> {
    if path.len() > MAX_PUBLIC_PATH_LEN {
        return Err(PathRejection::TooLong);
    }
    if !path.starts_with('/') {
        return Err(PathRejection::NotAbsolute);
    }
    if path.contains('%') {
        return Err(PathRejection::PercentEscape);
    }
    if path.contains('?') || path.contains('#') {
        return Err(PathRejection::QueryOrFragment);
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err(PathRejection::IllegalCharacter);
    }
    let (body, wildcard) = match path.strip_suffix("/*") {
        Some(body) => (body, true),
        None => (path, false),
    };
    if body.contains('*') {
        return Err(PathRejection::MisplacedWildcard);
    }
    // `/`, `/*`, and `/` + a trailing slash all reduce to the whole port.
    let body = body.trim_end_matches('/');
    if body.is_empty() {
        return Err(PathRejection::OpensEverything);
    }
    if body == RESERVED_PREVIEW_PATH_PREFIX
        || body
            .strip_prefix(RESERVED_PREVIEW_PATH_PREFIX)
            .is_some_and(|rest| rest.starts_with('/'))
    {
        return Err(PathRejection::Reserved);
    }
    for segment in body.split('/').skip(1) {
        if segment.is_empty() {
            return Err(PathRejection::EmptySegment);
        }
        if segment == "." || segment == ".." {
            return Err(PathRejection::RelativeSegment);
        }
    }
    Ok(if wildcard {
        format!("{body}/*")
    } else {
        body.to_string()
    })
}

/// One compiled path pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathPattern {
    /// Matches this path and nothing else.
    Exact(String),
    /// Matches the stored prefix and every path below it, at a segment
    /// boundary only. Stored without the `/*`.
    Prefix(String),
}

impl PathPattern {
    /// Parse a canonical pattern. A pattern that is not canonical (it came
    /// from a row written by an older or a future binary) is read as the
    /// most restrictive thing it could mean: an exact path.
    fn parse(pattern: &str) -> Self {
        match pattern.strip_suffix("/*") {
            Some(prefix) if !prefix.is_empty() => PathPattern::Prefix(prefix.to_string()),
            _ => PathPattern::Exact(pattern.to_string()),
        }
    }

    /// Whether `path` — already normalised — matches.
    pub fn matches(&self, path: &str) -> bool {
        match self {
            PathPattern::Exact(exact) => path == exact,
            PathPattern::Prefix(prefix) => {
                path == prefix
                    || path
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        }
    }
}

/// One port's compiled rule.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompiledPortRule {
    port: u16,
    /// `None` = the whole port.
    paths: Option<Vec<PathPattern>>,
}

/// A workload's public surface, ready to match requests against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompiledPublicAccess {
    rules: Vec<CompiledPortRule>,
}

impl CompiledPublicAccess {
    /// Nothing is public.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Whether a request to `port` for `raw_path` needs no credential.
    ///
    /// `raw_path` is the path exactly as the request carried it; it is
    /// normalised here. A path that cannot be normalised (its escapes do not
    /// decode to UTF-8) matches nothing: an unreadable path is never public.
    pub fn admits(&self, port: u16, raw_path: &str) -> bool {
        let Some(rule) = self.rules.iter().find(|rule| rule.port == port) else {
            return false;
        };
        let Some(patterns) = rule.paths.as_ref() else {
            return true;
        };
        let Some(path) = normalize_request_path(raw_path) else {
            return false;
        };
        patterns.iter().any(|pattern| pattern.matches(&path))
    }

    /// Whether `port` has a rule at all, whole-port or path-scoped. Used to
    /// report the surface back, never to admit a request.
    pub fn covers_port(&self, port: u16) -> bool {
        self.rules.iter().any(|rule| rule.port == port)
    }
}

/// The form a request path is matched in: percent-decoded once, `.` and
/// `..` resolved, repeated slashes collapsed, trailing slash removed
/// (except on the root). `None` when the decoded path is not UTF-8, or
/// holds a backslash, which matches nothing.
///
/// A backslash is refused rather than kept as an ordinary character: an
/// application that resolves paths with WHATWG URL rules reads `\` as `/`,
/// so `/public/..\private` would match a `/public/*` rule here and be
/// served as `/private` there. No rule can contain one, so refusing it
/// only ever keeps a request gated.
///
/// Decoding happens once, as a server's own router does. Decoding twice
/// would resolve `%252e%252e` into `..` where the workload behind the proxy
/// would see the literal `%2e%2e`, and the two must agree on what path this
/// is.
pub fn normalize_request_path(raw: &str) -> Option<Cow<'_, str>> {
    let decoded = percent_decode(raw)?;
    if decoded.contains('\\') {
        return None;
    }
    // The common case: already one leading slash, no `.`/`..`, no repeated
    // or trailing slash. Nothing to rebuild, nothing to allocate.
    if !needs_rebuilding(&decoded) {
        return Some(decoded);
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in decoded.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut out = String::with_capacity(decoded.len());
    for segment in &segments {
        out.push('/');
        out.push_str(segment);
    }
    if out.is_empty() {
        out.push('/');
    }
    Some(Cow::Owned(out))
}

/// Whether a decoded path is already in the matched form.
fn needs_rebuilding(path: &str) -> bool {
    if !path.starts_with('/') || path.contains("//") {
        return true;
    }
    if path.len() > 1 && path.ends_with('/') {
        return true;
    }
    path.split('/')
        .any(|segment| segment == "." || segment == "..")
}

/// Decode `%XX` escapes. `None` when the result is not UTF-8, or an escape
/// is truncated or not hexadecimal: the proxy will not guess what such a
/// path means. A path with no `%` borrows.
fn percent_decode(raw: &str) -> Option<Cow<'_, str>> {
    if !raw.contains('%') {
        return Some(Cow::Borrowed(raw));
    }
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes.get(index + 1).copied().and_then(hex_value)?;
            let low = bytes.get(index + 2).copied().and_then(hex_value)?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok().map(Cow::Owned)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(rules: Vec<PublicPortRule>) -> SandboxPublicAccess {
        SandboxPublicAccess { rules }
    }

    fn normalized(rules: Vec<PublicPortRule>) -> SandboxPublicAccess {
        access(rules).normalized(&[]).expect("valid public access")
    }

    #[test]
    fn nothing_is_public_by_default() {
        let empty = SandboxPublicAccess::default();
        assert!(empty.is_empty());
        let compiled = empty.compile();
        assert!(compiled.is_empty());
        assert!(!compiled.admits(3000, "/api/hook"));
        assert!(!compiled.admits(3000, "/"));
    }

    #[test]
    fn a_rule_without_paths_opens_every_path_on_that_port_only() {
        let compiled = normalized(vec![PublicPortRule::whole_port(8080)]).compile();
        for path in ["/", "/index.html", "/api/hook", "/deep/nested/thing"] {
            assert!(compiled.admits(8080, path), "8080 {path}");
        }
        // Another port is untouched.
        assert!(!compiled.admits(3000, "/"));
        assert!(!compiled.admits(3000, "/api/hook"));
    }

    #[test]
    fn an_exact_path_matches_only_itself() {
        let compiled = normalized(vec![PublicPortRule::paths(3000, &["/api/hook"])]).compile();
        assert!(compiled.admits(3000, "/api/hook"));
        // A trailing slash is the same resource.
        assert!(compiled.admits(3000, "/api/hook/"));
        for path in [
            "/",
            "/api",
            "/api/hook2",
            "/api/hooks",
            "/api/hook/sub",
            "/api/hook-evil",
            "/Api/Hook",
        ] {
            assert!(!compiled.admits(3000, path), "{path} must stay gated");
        }
    }

    #[test]
    fn a_prefix_matches_at_a_segment_boundary_and_never_a_longer_sibling() {
        let compiled = normalized(vec![PublicPortRule::paths(3000, &["/api/events/*"])]).compile();
        for path in [
            "/api/events",
            "/api/events/",
            "/api/events/1",
            "/api/events/deep/nested",
        ] {
            assert!(compiled.admits(3000, path), "{path} must be public");
        }
        for path in [
            "/api/events-evil",
            "/api/eventsevil",
            "/api/events-evil/sub",
            "/api/event",
            "/api",
            "/",
        ] {
            assert!(!compiled.admits(3000, path), "{path} must stay gated");
        }
    }

    #[test]
    fn a_dot_dot_path_is_matched_where_it_actually_lands() {
        let compiled = normalized(vec![PublicPortRule::paths(
            3000,
            &["/api/hook", "/api/events/*"],
        )])
        .compile();
        // Escaping a public path lands on a gated one.
        for path in [
            "/api/hook/../admin",
            "/api/events/../../admin",
            "/api/events/..%2f..%2fadmin",
            "/api/hook/..%2Fadmin",
            "/api/./hook/../admin",
        ] {
            assert!(!compiled.admits(3000, path), "{path} must stay gated");
        }
        // Landing back on a public path is public.
        for path in [
            "/api/./hook",
            "/api//hook",
            "/other/../api/hook",
            "/api/events/sub/..",
            "/%61pi/hook",
            "/api/%68ook",
        ] {
            assert!(compiled.admits(3000, path), "{path} must be public");
        }
    }

    #[test]
    fn an_undecodable_path_is_never_public() {
        let compiled = normalized(vec![PublicPortRule::paths(3000, &["/api/hook"])]).compile();
        for path in ["/api/hook%", "/api/hook%zz", "/api/hook%2", "/api/%ff"] {
            assert!(!compiled.admits(3000, path), "{path} must stay gated");
        }
        // A whole-port rule needs no path at all, so it still admits them:
        // the port is public, whatever the path says.
        let whole = normalized(vec![PublicPortRule::whole_port(3000)]).compile();
        assert!(whole.admits(3000, "/api/hook%zz"));
    }

    #[test]
    fn a_path_with_a_backslash_is_never_public() {
        // An application resolving paths with WHATWG URL rules reads `\` as
        // `/`, so each of these could be served as `/private`.
        let compiled = normalized(vec![PublicPortRule::paths(3000, &["/public/*"])]).compile();
        for path in [
            "/public/..\\private",
            "/public\\..\\private",
            "/public/%5C..%5Cprivate",
            "/public/..%5cprivate",
            "/public/child\\",
        ] {
            assert!(!compiled.admits(3000, path), "{path} must stay gated");
            assert_eq!(normalize_request_path(path), None, "{path}");
        }
        // The same rule still admits what it names.
        assert!(compiled.admits(3000, "/public/child"));
        // A whole-port rule is about the port, not the path.
        let whole = normalized(vec![PublicPortRule::whole_port(3000)]).compile();
        assert!(whole.admits(3000, "/public/..\\private"));
    }

    #[test]
    fn normalizing_a_request_path() {
        for (raw, expected) in [
            ("/api/hook", "/api/hook"),
            ("/api/hook/", "/api/hook"),
            ("/", "/"),
            ("//", "/"),
            ("/api//hook", "/api/hook"),
            ("/api/./hook", "/api/hook"),
            ("/api/sub/../hook", "/api/hook"),
            ("/../../etc/passwd", "/etc/passwd"),
            ("/api/hook/..", "/api"),
            ("/%2fapi%2fhook", "/api/hook"),
            ("/api/%2e%2e/admin", "/admin"),
            ("/api/hook%20now", "/api/hook now"),
            ("relative/path", "/relative/path"),
            ("", "/"),
        ] {
            assert_eq!(
                normalize_request_path(raw).as_deref(),
                Some(expected),
                "{raw}"
            );
        }
        for raw in ["/%", "/%z1", "/a%2", "/%ff%fe"] {
            assert!(normalize_request_path(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn a_path_with_nothing_to_normalize_is_not_reallocated() {
        assert!(matches!(
            normalize_request_path("/api/hook"),
            Some(Cow::Borrowed("/api/hook"))
        ));
        assert!(matches!(
            normalize_request_path("/api/hook/"),
            Some(Cow::Owned(_))
        ));
    }

    #[test]
    fn patterns_are_canonicalised_and_deduplicated() {
        let got = access(vec![PublicPortRule::paths(
            3000,
            &[
                " /api/hook ",
                "/api/hook/",
                "/api/events/*",
                "/api/events/",
                "/api/events",
            ],
        )])
        .normalized(&[])
        .expect("valid");
        assert_eq!(
            got.rules[0].paths.as_deref(),
            Some(
                [
                    "/api/hook".to_string(),
                    "/api/events/*".to_string(),
                    "/api/events".to_string(),
                ]
                .as_slice()
            )
        );
    }

    #[test]
    fn rules_are_sorted_by_port() {
        let got = normalized(vec![
            PublicPortRule::whole_port(8080),
            PublicPortRule::paths(3000, &["/api/hook"]),
        ]);
        assert_eq!(
            got.rules.iter().map(|r| r.port).collect::<Vec<_>>(),
            [3000, 8080]
        );
    }

    #[test]
    fn a_path_rule_may_not_open_the_whole_port() {
        for path in ["/", "/*", "//", "/ *"] {
            let err = access(vec![PublicPortRule::paths(3000, &[path])])
                .normalized(&[])
                .expect_err(path);
            let message = err.to_string();
            assert!(message.contains("rule 0 path 0"), "{path}: {message}");
            assert!(
                matches!(
                    err,
                    PublicAccessError::InvalidPath {
                        reason: PathRejection::OpensEverything
                            | PathRejection::IllegalCharacter
                            | PathRejection::EmptySegment,
                        ..
                    }
                ),
                "{path}: {err:?}"
            );
        }
        // The message points at the supported way to do it.
        let err = access(vec![PublicPortRule::paths(3000, &["/*"])])
            .normalized(&[])
            .expect_err("refused");
        assert!(err.to_string().contains("omit 'paths'"), "{err}");
    }

    #[test]
    fn an_empty_paths_list_is_refused_rather_than_guessed() {
        let err = access(vec![PublicPortRule {
            port: 3000,
            paths: Some(Vec::new()),
        }])
        .normalized(&[])
        .expect_err("refused");
        assert_eq!(
            err,
            PublicAccessError::EmptyPaths {
                index: 0,
                port: 3000
            }
        );
        assert!(err.to_string().contains("omit 'paths'"), "{err}");
    }

    #[test]
    fn only_the_reserved_namespace_itself_is_refused() {
        // A longer sibling name or the same name deeper in the tree is the
        // application's own path.
        let ok = access(vec![PublicPortRule::paths(
            3000,
            &["/__tempsx/hook", "/api/__temps/hook", "/__temps-app/*"],
        )])
        .normalized(&[])
        .expect("paths outside the reserved namespace are accepted");
        assert_eq!(ok.rules.len(), 1);
    }

    #[test]
    fn invalid_patterns_name_the_rule_the_path_and_the_reason() {
        for (path, reason) in [
            ("api/hook", PathRejection::NotAbsolute),
            ("/api/*/hook", PathRejection::MisplacedWildcard),
            ("/api/hook*", PathRejection::MisplacedWildcard),
            ("/api/../hook", PathRejection::RelativeSegment),
            ("/api/./hook", PathRejection::RelativeSegment),
            ("/api/%2fhook", PathRejection::PercentEscape),
            ("/api/hook?x=1", PathRejection::QueryOrFragment),
            ("/api/hook#frag", PathRejection::QueryOrFragment),
            ("/api/ hook", PathRejection::IllegalCharacter),
            // Surrounding whitespace is trimmed, so the control character
            // has to be inside the path to be rejected.
            ("/api/ho\nok", PathRejection::IllegalCharacter),
            ("/api/ho ok", PathRejection::IllegalCharacter),
            ("/api\\hook", PathRejection::IllegalCharacter),
            ("/api//hook", PathRejection::EmptySegment),
            // The proxy answers these itself; the workload never would.
            ("/__temps/preview/login", PathRejection::Reserved),
            ("/__temps/preview/logout", PathRejection::Reserved),
            ("/__temps/*", PathRejection::Reserved),
            ("/__temps", PathRejection::Reserved),
        ] {
            let err = access(vec![PublicPortRule::paths(3000, &["/ok", path])])
                .normalized(&[])
                .expect_err(path);
            assert_eq!(
                err,
                PublicAccessError::InvalidPath {
                    index: 0,
                    path_index: 1,
                    path: path.to_string(),
                    reason,
                },
                "{path}"
            );
            assert!(err.to_string().contains(path.trim()), "{path}: {err}");
        }
        let long = format!("/{}", "a".repeat(MAX_PUBLIC_PATH_LEN));
        let err = access(vec![PublicPortRule::paths(3000, &[&long])])
            .normalized(&[])
            .expect_err("too long");
        assert!(
            matches!(
                err,
                PublicAccessError::InvalidPath {
                    reason: PathRejection::TooLong,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn the_counts_are_bounded() {
        let many: Vec<PublicPortRule> = (0..=MAX_PUBLIC_RULES)
            .map(|i| PublicPortRule::whole_port(3000 + i as u16))
            .collect();
        assert_eq!(
            access(many).normalized(&[]).expect_err("too many rules"),
            PublicAccessError::TooManyRules {
                count: MAX_PUBLIC_RULES + 1,
                max: MAX_PUBLIC_RULES,
            }
        );

        let paths: Vec<String> = (0..=MAX_PUBLIC_PATHS_PER_RULE)
            .map(|i| format!("/api/hook/{i}"))
            .collect();
        assert_eq!(
            access(vec![PublicPortRule {
                port: 3000,
                paths: Some(paths),
            }])
            .normalized(&[])
            .expect_err("too many paths"),
            PublicAccessError::TooManyPaths {
                index: 0,
                port: 3000,
                count: MAX_PUBLIC_PATHS_PER_RULE + 1,
                max: MAX_PUBLIC_PATHS_PER_RULE,
            }
        );
    }

    #[test]
    fn a_port_may_appear_once_and_never_be_zero() {
        assert_eq!(
            access(vec![
                PublicPortRule::whole_port(3000),
                PublicPortRule::paths(3000, &["/api/hook"]),
            ])
            .normalized(&[])
            .expect_err("duplicate"),
            PublicAccessError::DuplicatePort {
                index: 1,
                port: 3000
            }
        );
        assert_eq!(
            access(vec![PublicPortRule::whole_port(0)])
                .normalized(&[])
                .expect_err("zero"),
            PublicAccessError::ZeroPort { index: 0 }
        );
    }

    #[test]
    fn a_declared_port_list_is_enforced_and_an_empty_one_accepts_any_port() {
        // The sandbox declared its ports: a rule may only name one of them.
        let err = access(vec![PublicPortRule::whole_port(9999)])
            .normalized(&[3000, 8080])
            .expect_err("undeclared");
        assert_eq!(
            err,
            PublicAccessError::UndeclaredPort {
                index: 0,
                port: 9999,
                declared: "3000, 8080".to_string(),
            }
        );
        let message = err.to_string();
        assert!(message.contains("9999"), "{message}");
        assert!(message.contains("3000, 8080"), "{message}");

        assert!(access(vec![PublicPortRule::whole_port(8080)])
            .normalized(&[3000, 8080])
            .is_ok());
        // A sandbox that declared no port accepts any.
        assert!(access(vec![PublicPortRule::whole_port(9999)])
            .normalized(&[])
            .is_ok());
    }

    #[test]
    fn a_non_canonical_stored_pattern_is_read_as_the_narrowest_thing_it_can_mean() {
        // Rows are written canonical, but a row from another binary is
        // matched without widening it.
        assert_eq!(
            PathPattern::parse("/api/events/*"),
            PathPattern::Prefix("/api/events".to_string())
        );
        assert_eq!(
            PathPattern::parse("/*"),
            PathPattern::Exact("/*".to_string())
        );
        assert!(!PathPattern::parse("/*").matches("/anything"));
        assert_eq!(
            PathPattern::parse("/api/hook"),
            PathPattern::Exact("/api/hook".to_string())
        );
    }

    #[test]
    fn covers_port_reports_the_configured_surface() {
        let compiled = normalized(vec![
            PublicPortRule::paths(3000, &["/api/hook"]),
            PublicPortRule::whole_port(8080),
        ])
        .compile();
        assert!(compiled.covers_port(3000));
        assert!(compiled.covers_port(8080));
        assert!(!compiled.covers_port(5173));
    }

    #[test]
    fn it_round_trips_through_json_and_rejects_unknown_fields() {
        let value = normalized(vec![
            PublicPortRule::paths(3000, &["/api/hook", "/api/events/*"]),
            PublicPortRule::whole_port(8080),
        ]);
        let json = serde_json::to_string(&value).expect("serialize");
        assert_eq!(
            json,
            r#"{"rules":[{"port":3000,"paths":["/api/hook","/api/events/*"]},{"port":8080}]}"#
        );
        assert_eq!(
            serde_json::from_str::<SandboxPublicAccess>(&json).expect("deserialize"),
            value
        );
        // An omitted or null `paths` both mean the whole port.
        for json in [
            r#"{"rules":[{"port":8080}]}"#,
            r#"{"rules":[{"port":8080,"paths":null}]}"#,
        ] {
            let parsed: SandboxPublicAccess = serde_json::from_str(json).expect(json);
            assert!(parsed.rules[0].is_whole_port(), "{json}");
        }
        // An empty document is the default.
        assert_eq!(
            serde_json::from_str::<SandboxPublicAccess>("{}").expect("empty"),
            SandboxPublicAccess::default()
        );
        assert!(
            serde_json::from_str::<SandboxPublicAccess>(r#"{"rules":[{"port":1,"extra":2}]}"#)
                .is_err()
        );
    }
}
