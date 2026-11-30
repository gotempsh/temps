// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Structured log line parser
//!
//! Attempts JSON parse on every incoming log line body. If valid JSON, extracts
//! known fields into top-level columns. If not, attempts to detect log level
//! from common text prefixes. Falls back to INFO for unparsable lines.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::types::{ContainerContext, LogLevel, LogLine, LogStream};

/// Known JSON field names that map to the `level` column
const LEVEL_KEYS: &[&str] = &["level", "severity", "log_level", "loglevel", "lvl"];

/// Known JSON field names that map to the `msg` column
const MESSAGE_KEYS: &[&str] = &["msg", "message", "text", "body", "log"];

/// JSON field names that are promoted to top-level LogLine columns and should be
/// removed from the `fields` JSONB to avoid duplication. Only includes keys whose
/// values are represented in `LogLine.level`, `LogLine.msg`, or `LogLine.ts`.
/// Metadata fields (status, duration_ms, request_id, etc.) are intentionally kept
/// in `fields` so they remain searchable and filterable.
///
/// "duration" is deliberately *not* here: it is one of several spellings
/// [`DURATION_FAMILY`] recognizes, and `promote_canonical_replace_raw` removes
/// whichever spelling matched once it has computed `duration_ms` (ADR-047 §3).
const EXTRACTED_KEYS: &[&str] = &[
    // Level keys -> LogLine.level
    "level",
    "severity",
    "log_level",
    "loglevel",
    "lvl",
    // Message keys -> LogLine.msg
    "msg",
    "message",
    "text",
    "body",
    "log",
    // Timestamp keys -> LogLine.ts (timestamp comes from Docker, these are redundant)
    "time",
    "timestamp",
    "ts",
    "t",
];

// --- ADR-047 §3: attribute extraction hard caps -----------------------------

/// Maximum number of keys kept in `LogLine.fields` per line. Canonical
/// (well-known) keys are always considered first, so a noisy line loses its
/// long tail of ad-hoc keys before it loses `trace_id`/`status_code`/etc.
pub const MAX_ATTR_KEYS: usize = 32;

/// Maximum byte length of an attribute key. Keys must also match
/// `[A-Za-z_][A-Za-z0-9_.]*` (see [`is_valid_attr_key`]); numeric-looking keys
/// such as `"123"` or `"0x1f"` are rejected by that same check since they
/// don't start with a letter or underscore.
pub const MAX_ATTR_KEY_BYTES: usize = 64;

/// Maximum byte length of a string attribute value before truncation. Values
/// longer than this are cut at a char boundary and marked with a trailing
/// `…`. `http_route` gets a larger cap ([`HTTP_ROUTE_MAX_BYTES`]) since full
/// route templates can legitimately be longer.
pub const MAX_ATTR_VALUE_BYTES: usize = 256;

/// Cap for the canonical `http_route` attribute specifically (ADR-047 §3).
const HTTP_ROUTE_MAX_BYTES: usize = 512;

// --- ADR-047 §3: well-known attribute spellings -----------------------------

const TRACE_ID_SPELLINGS: &[&str] = &[
    "trace_id",
    "traceid",
    "trace.id",
    "otel.trace_id",
    "dd.trace_id",
];
const SPAN_ID_SPELLINGS: &[&str] = &["span_id", "spanid", "span.id"];
const REQUEST_ID_SPELLINGS: &[&str] = &[
    "request_id",
    "requestid",
    "req_id",
    "rid",
    "x_request_id",
    "http.request_id",
];
const STATUS_CODE_SPELLINGS: &[&str] = &[
    "status",
    "status_code",
    "http.status",
    "http.status_code",
    "code",
];
const HTTP_METHOD_SPELLINGS: &[&str] = &["method", "http.method", "http.request.method"];
const HTTP_ROUTE_SPELLINGS: &[&str] = &["route", "path", "http.route", "http.target", "url.path"];
const DURATION_SPELLINGS: &[&str] = &[
    "duration",
    "duration_ms",
    "dur",
    "latency",
    "elapsed",
    "took",
    "response_time",
];

const HTTP_METHODS: &[&str] = &[
    "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "CONNECT", "TRACE",
];

/// A well-known attribute family: a canonical column name and every spelling
/// that maps to it, matched case-insensitively.
#[derive(Debug, Clone, Copy)]
struct CanonicalFamily {
    canonical: &'static str,
    spellings: &'static [&'static str],
}

const DURATION_FAMILY: CanonicalFamily = CanonicalFamily {
    canonical: "duration_ms",
    spellings: DURATION_SPELLINGS,
};

/// Families other than duration. JSON lines keep their raw key (backward
/// compatible with pre-ADR-047 `fields` shape — see [`add_canonical_keep_raw`])
/// and additionally get the canonical key; logfmt lines have no such legacy
/// shape to preserve, so [`promote_canonical_replace_raw`] is used for them
/// with the full family list below (`ALL_FAMILIES`).
const CANONICAL_FAMILIES: &[CanonicalFamily] = &[
    CanonicalFamily {
        canonical: "trace_id",
        spellings: TRACE_ID_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "span_id",
        spellings: SPAN_ID_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "request_id",
        spellings: REQUEST_ID_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "status_code",
        spellings: STATUS_CODE_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "http_method",
        spellings: HTTP_METHOD_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "http_route",
        spellings: HTTP_ROUTE_SPELLINGS,
    },
];

/// All seven canonical families, duration included — used for logfmt lines.
const ALL_FAMILIES: &[CanonicalFamily] = &[
    CanonicalFamily {
        canonical: "trace_id",
        spellings: TRACE_ID_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "span_id",
        spellings: SPAN_ID_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "request_id",
        spellings: REQUEST_ID_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "status_code",
        spellings: STATUS_CODE_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "http_method",
        spellings: HTTP_METHOD_SPELLINGS,
    },
    CanonicalFamily {
        canonical: "http_route",
        spellings: HTTP_ROUTE_SPELLINGS,
    },
    DURATION_FAMILY,
];

/// Parse a raw log line from a Docker container into a structured `LogLine`.
///
/// Strategy:
/// 1. Try JSON parse; extract known fields, store remaining in `fields` JSONB
/// 2. If not JSON, detect log level from text prefixes
/// 3. Fall back to INFO if no level detected
/// 4. Attempt to parse duration values into numeric `duration_ms`
pub fn parse_log_line(
    raw: &str,
    timestamp: DateTime<Utc>,
    stream: LogStream,
    ctx: &ContainerContext,
) -> LogLine {
    // A managed service's own tooling can print a connection URI with its
    // password (pg_autoctl does when it cannot reach its monitor). Those
    // logs are ingested by default and readable by anyone who can view the
    // service, so the password is masked before the line is stored.
    let masked;
    let raw = if ctx.external_service_id.is_some() {
        match mask_uri_passwords(raw) {
            std::borrow::Cow::Borrowed(raw) => raw,
            std::borrow::Cow::Owned(line) => {
                masked = line;
                masked.as_str()
            }
        }
    } else {
        raw
    };
    let trimmed = raw.trim();

    // Try JSON parse first
    if let Ok(Value::Object(map)) = serde_json::from_str(trimmed) {
        return parse_json_log_object(map, trimmed, timestamp, stream, ctx);
    }

    // Not JSON — detect level from text
    let (level, msg) = detect_level_from_text(trimmed);

    // logfmt / key=value extraction (ADR-047 §3). `msg` stays the whole raw
    // line — only `fields` is populated from the recognized pairs.
    let mut entries = extract_logfmt_pairs(trimmed);
    promote_canonical_replace_raw(&mut entries, ALL_FAMILIES);
    let fields = build_fields(entries);

    LogLine {
        ts: timestamp,
        stream,
        level,
        msg,
        fields,
        container_id: ctx.container_id.clone(),
        service: ctx.service.clone(),
        env: ctx.env.clone(),
        project_id: ctx.project_id,
        external_service_id: ctx.external_service_id,
        deploy_id: ctx.deploy_id,
        node_id: None,
        node_name: None,
    }
}

/// What replaces the password of a `scheme://user:password@host` URI.
const MASKED_PASSWORD: &str = "****";

/// How a JSON encoder may write the `://` of a URI: JSON allows `\/` for `/`.
const ESCAPED_SCHEME_SEPARATOR: &str = ":\\/\\/";

/// Where the authority of the next URI at or after `from` starts, after its
/// `://` or its JSON-escaped `:\/\/`.
fn next_authority_start(line: &str, from: usize) -> Option<usize> {
    let plain = line[from..].find("://").map(|i| from + i + 3);
    let escaped = line[from..]
        .find(ESCAPED_SCHEME_SEPARATOR)
        .map(|i| from + i + ESCAPED_SCHEME_SEPARATOR.len());
    match (plain, escaped) {
        (Some(plain), Some(escaped)) => Some(plain.min(escaped)),
        (plain, escaped) => plain.or(escaped),
    }
}

/// `line` with the password of every `scheme://user:password@host` URI
/// replaced by [`MASKED_PASSWORD`]; borrowed (no allocation) when it holds
/// none, which is every line without `://` (or its JSON-escaped `:\/\/`, so
/// a JSON log line is masked before it is decoded).
///
/// The authority ends at the first `/`, `?`, `#`, `\`, whitespace, `"`, `` ` ``,
/// `<` or `>` after `://`: none of them can appear unencoded in a userinfo.
/// Its userinfo is everything before the last `@` in it, and the password
/// whatever follows the first `:` of the userinfo, so a password holding
/// characters a userinfo allows (`,`, `'`, `(`, `)`) is masked whole, and
/// punctuation around the URI (`'postgres://u:p@h',`) stays outside it. A
/// URI without a password (`postgres://user@host`) is left as it is.
pub fn mask_uri_passwords(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains("://") && !line.contains(ESCAPED_SCHEME_SEPARATOR) {
        return std::borrow::Cow::Borrowed(line);
    }
    let bytes = line.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut search = 0;
    while let Some(authority_start) = next_authority_start(line, search) {
        let authority_end = bytes[authority_start..]
            .iter()
            .position(|b| {
                matches!(b, b'/' | b'?' | b'#' | b'\\' | b'"' | b'`' | b'<' | b'>')
                    || b.is_ascii_whitespace()
            })
            .map_or(bytes.len(), |end| authority_start + end);
        let authority = &line[authority_start..authority_end];
        if let Some(at) = authority.rfind('@') {
            if let Some(colon) = authority[..at].find(':') {
                let password_start = authority_start + colon + 1;
                let password_end = authority_start + at;
                if password_end > password_start
                    && &line[password_start..password_end] != MASKED_PASSWORD
                {
                    let out = out.get_or_insert_with(|| String::with_capacity(line.len()));
                    out.push_str(&line[copied..password_start]);
                    out.push_str(MASKED_PASSWORD);
                    copied = password_end;
                }
            }
        }
        // An authority that ends at the slash of the next URI's `://`
        // (`…@db,postgres://v:q@db2`) holds that separator's colon: resume
        // on the colon so the next URI is still found. Only then, as any
        // other byte before the end may be inside a multi-byte character
        // (`https://例え`), where slicing the line would panic. The next
        // match still starts past this authority, so the scan moves on.
        search = if authority_end > authority_start && bytes[authority_end - 1] == b':' {
            authority_end - 1
        } else {
            authority_end
        };
    }
    match out {
        Some(mut out) => {
            out.push_str(&line[copied..]);
            std::borrow::Cow::Owned(out)
        }
        None => std::borrow::Cow::Borrowed(line),
    }
}

/// Map a numeric JSON `level` field to a [`LogLevel`].
///
/// Two numeric scales are in the wild and they run in opposite directions.
/// Syslog severities go from 0 (emergency) to 7 (debug), so a *smaller*
/// number is more severe. pino, bunyan and the Node ecosystem that copied
/// them start at 10 (trace) and count up in tens to 60 (fatal), so a
/// *larger* number is more severe.
///
/// Below 10 the value is read as syslog, 10 and above as pino: the two
/// ranges do not overlap in practice. Reading a pino 40 on the syslog scale
/// is what used to store every Node warning as TRACE, where a
/// `--levels WARN` search could never find it even though a text search
/// could.
fn numeric_level(n: u64) -> LogLevel {
    match n {
        // RFC 5424: 0 emergency .. 3 error, 4 warning.
        0..=3 => LogLevel::Error,
        4 => LogLevel::Warn,
        5..=6 => LogLevel::Info,
        7 => LogLevel::Debug,
        8..=9 => LogLevel::Trace,
        // pino/bunyan: 10 trace, 20 debug, 30 info, 40 warn, 50 error,
        // 60 fatal. Custom levels in between bucket down into the band they
        // sit in, which is how pino itself compares them.
        10..=19 => LogLevel::Trace,
        20..=29 => LogLevel::Debug,
        30..=39 => LogLevel::Info,
        40..=49 => LogLevel::Warn,
        _ => LogLevel::Error,
    }
}

/// Extract log level from a JSON object by checking known level keys.
fn extract_level_from_json(map: &serde_json::Map<String, Value>) -> Option<LogLevel> {
    for key in LEVEL_KEYS {
        if let Some(val) = map.get(*key) {
            let level_str = match val {
                Value::String(s) => s.clone(),
                Value::Number(n) => {
                    if let Some(n) = n.as_u64() {
                        return Some(numeric_level(n));
                    }
                    continue;
                }
                _ => continue,
            };
            if let Some(level) = LogLevel::parse(&level_str) {
                return Some(level);
            }
        }
    }
    None
}

/// Extract message from a JSON object by checking known message keys.
fn extract_message_from_json(map: &serde_json::Map<String, Value>) -> Option<String> {
    for key in MESSAGE_KEYS {
        if let Some(Value::String(s)) = map.get(*key) {
            return Some(s.clone());
        }
    }
    None
}

/// Turn one structured (JSON object) log record into a `LogLine`: level and
/// message promoted to their columns, the rest flattened into `fields`.
///
/// `raw` is the message when the object has no message key. Shared by the
/// container collector (through [`parse_log_line`]) and the HTTP ingest
/// endpoint (ADR 108 D1), which parses each NDJSON line once and strips its
/// own envelope keys (timestamp, service) before calling this.
pub fn parse_json_log_object(
    mut map: serde_json::Map<String, Value>,
    raw: &str,
    timestamp: DateTime<Utc>,
    stream: LogStream,
    ctx: &ContainerContext,
) -> LogLine {
    let level = extract_level_from_json(&map).unwrap_or(LogLevel::Info);
    let msg = extract_message_from_json(&map).unwrap_or_else(|| raw.to_string());

    // Remove keys already promoted to level/msg/ts columns
    for key in EXTRACTED_KEYS {
        map.remove(*key);
    }

    // Flatten one level of nesting (`{"http":{"status":500}}` ->
    // `"http.status": 500`); deeper values are stringified and capped.
    let mut entries = flatten_one_level(map);

    // Duration keeps its pre-ADR-047 behavior: the matched spelling is
    // replaced by the computed `duration_ms`.
    promote_canonical_replace_raw(&mut entries, std::slice::from_ref(&DURATION_FAMILY));

    // The other well-known attributes are *added* alongside the raw key
    // (not a replacement) so pre-existing `fields` shapes — e.g. a raw
    // `"method"` / `"path"` key from a JSON log line — keep working
    // unchanged while also gaining the fixed `http_method`/`http_route`
    // columns the ClickHouse line index reads (ADR-047 §3).
    add_canonical_keep_raw(&mut entries);

    let fields = build_fields(entries);

    LogLine {
        ts: timestamp,
        stream,
        level,
        msg,
        fields,
        container_id: ctx.container_id.clone(),
        service: ctx.service.clone(),
        env: ctx.env.clone(),
        project_id: ctx.project_id,
        external_service_id: ctx.external_service_id,
        deploy_id: ctx.deploy_id,
        // node fields are stamped by the collector after parsing — the
        // parser only knows Docker-label-derived context, not platform
        // node placement. Local containers stay None.
        node_id: None,
        node_name: None,
    }
}

/// Parse a duration string like "45ms", "1.2s", "200us", "500000ns" into
/// milliseconds.
///
/// Multi-character suffixes must be checked before single-character suffixes
/// to avoid false matches (e.g., "us"/"ns" before "s", "ms" before "s").
pub fn parse_duration_to_ms(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Some(rest) = s.strip_suffix("ms") {
        rest.trim().parse::<f64>().ok()
    } else if let Some(rest) = s.strip_suffix("µs") {
        rest.trim().parse::<f64>().ok().map(|v| v / 1000.0)
    } else if let Some(rest) = s.strip_suffix("us") {
        rest.trim().parse::<f64>().ok().map(|v| v / 1000.0)
    } else if let Some(rest) = s.strip_suffix("ns") {
        rest.trim().parse::<f64>().ok().map(|v| v / 1_000_000.0)
    } else if let Some(rest) = s.strip_suffix('s') {
        rest.trim().parse::<f64>().ok().map(|v| v * 1000.0)
    } else {
        // Try plain number (assume ms)
        s.parse::<f64>().ok()
    }
}

// --- ADR-047 §3: attribute helpers ------------------------------------------

/// Flatten one level of JSON nesting: `{"http":{"status":500}}` becomes
/// `"http.status": 500`. Values nested two or more levels deep (an object or
/// array found *inside* the first nested object, or a top-level array) are
/// stringified as compact JSON text capped at [`MAX_ATTR_VALUE_BYTES`]; if
/// the stringified form doesn't fit, the key is dropped entirely rather than
/// truncating invalid JSON.
fn flatten_one_level(map: serde_json::Map<String, Value>) -> Vec<(String, Value)> {
    let mut out = Vec::with_capacity(map.len());
    for (key, value) in map {
        match value {
            Value::Object(inner) => {
                for (inner_key, inner_value) in inner {
                    let flat_key = format!("{key}.{inner_key}");
                    match inner_value {
                        Value::Object(_) | Value::Array(_) => {
                            if let Some(s) = stringify_capped(&inner_value) {
                                out.push((flat_key, Value::String(s)));
                            }
                        }
                        other => out.push((flat_key, other)),
                    }
                }
            }
            Value::Array(_) => {
                if let Some(s) = stringify_capped(&value) {
                    out.push((key, Value::String(s)));
                }
            }
            other => out.push((key, other)),
        }
    }
    out
}

/// Serialize `v` to compact JSON text, dropping it (returning `None`) if the
/// result exceeds [`MAX_ATTR_VALUE_BYTES`].
fn stringify_capped(v: &Value) -> Option<String> {
    let s = serde_json::to_string(v).ok()?;
    if s.len() <= MAX_ATTR_VALUE_BYTES {
        Some(s)
    } else {
        None
    }
}

/// Scan a non-JSON log line for `key=value` / logfmt pairs in a single pass.
///
/// - Keys must match `[A-Za-z0-9_.]+` immediately followed by `=` (the
///   stricter `[A-Za-z_][A-Za-z0-9_.]*` shape required by ADR-047 §3 is
///   enforced later, in [`is_valid_attr_key`], so obviously-bad keys such as
///   numeric ones are simply dropped rather than mis-parsed here).
/// - Values are either a double-quoted string (supporting `\"` / `\\`
///   escapes) or a bare run of non-whitespace characters.
/// - A token that doesn't start with a key character (e.g. a bare URL path
///   like `/api/v1/users/42`) is never considered a candidate and is skipped
///   as a whole, which is also what naturally excludes glued-on query
///   strings like `/api/x?a=b` from being mis-read as a `a=b` pair — no
///   separate special case is needed since scanning never resumes mid-token.
/// - A bare value containing `://` (a full URL used as a value, e.g.
///   `link=http://example.com`) is rejected: it isn't a meaningful attribute
///   value and would blow the size/shape assumptions callers make.
///
/// Hand-written and single-pass (no `regex` crate) to hit the ADR-047 §3
/// perf target of ~2 µs for a 120-byte line.
fn extract_logfmt_pairs(line: &str) -> Vec<(String, Value)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        let key_start = i;
        while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
        {
            i += 1;
        }
        let key_end = i;

        if key_end > key_start && i < len && bytes[i] == b'=' {
            let key = line[key_start..key_end].to_string();
            i += 1; // skip '='

            if i < len && bytes[i] == b'"' {
                i += 1; // skip opening quote
                let mut val = String::new();
                let mut seg_start = i;
                loop {
                    if i >= len {
                        val.push_str(&line[seg_start..i]);
                        break;
                    }
                    match bytes[i] {
                        b'\\' if i + 1 < len => {
                            val.push_str(&line[seg_start..i]);
                            i += 1;
                            if let Some(ch) = line[i..].chars().next() {
                                val.push(ch);
                                i += ch.len_utf8();
                            }
                            seg_start = i;
                        }
                        b'"' => {
                            val.push_str(&line[seg_start..i]);
                            i += 1; // skip closing quote
                            break;
                        }
                        _ => i += 1,
                    }
                }
                out.push((key, Value::String(val)));
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                let val = &line[val_start..i];
                if !val.is_empty() && !val.contains("://") {
                    out.push((key, Value::String(val.to_string())));
                }
            }
        } else {
            // Not a `key=value` token at this position — skip the rest of it.
            while i < len && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
    }

    out
}

/// Validate and normalize a raw value into the canonical shape for `canonical`.
/// Returns `None` when the value doesn't satisfy that attribute's constraints
/// (e.g. a `status` outside 100..=599, or a `method` that isn't a real HTTP
/// verb) — in which case the raw key/value is left untouched by the caller.
fn validate_canonical(canonical: &str, val: &Value) -> Option<Value> {
    match canonical {
        "trace_id" | "span_id" | "request_id" => match val {
            Value::String(s) if !s.is_empty() => {
                Some(truncate_string_value(s, MAX_ATTR_VALUE_BYTES))
            }
            Value::Number(n) => Some(Value::String(n.to_string())),
            _ => None,
        },
        "status_code" => {
            let code = match val {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            }?;
            if (100..=599).contains(&code) {
                Some(Value::Number(serde_json::Number::from(code)))
            } else {
                None
            }
        }
        "http_method" => match val {
            Value::String(s) => {
                let upper = s.to_uppercase();
                if HTTP_METHODS.contains(&upper.as_str()) {
                    Some(Value::String(upper))
                } else {
                    None
                }
            }
            _ => None,
        },
        "http_route" => match val {
            Value::String(s) if !s.is_empty() => {
                Some(truncate_string_value(s, HTTP_ROUTE_MAX_BYTES))
            }
            _ => None,
        },
        "duration_ms" => {
            let ms = match val {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => parse_duration_to_ms(s),
                _ => None,
            }?;
            Some(Value::Number(
                serde_json::Number::from_f64(ms)
                    .unwrap_or_else(|| serde_json::Number::from(ms as i64)),
            ))
        }
        _ => None,
    }
}

/// For each family, if a raw entry matches one of its spellings (case
/// insensitive) and validates, *add* the canonical key alongside the raw
/// one (never removing or renaming it). Used for JSON lines so that a
/// pre-existing `fields` shape — e.g. `{"method":"GET"}` — keeps its raw
/// `method` key exactly as before while also gaining `http_method`.
///
/// No-op if the canonical key is already present verbatim.
fn add_canonical_keep_raw(entries: &mut Vec<(String, Value)>) {
    let mut additions = Vec::new();
    for family in CANONICAL_FAMILIES {
        if entries.iter().any(|(k, _)| k == family.canonical) {
            continue;
        }
        let matched = entries
            .iter()
            .find(|(k, _)| family.spellings.iter().any(|s| k.eq_ignore_ascii_case(s)));
        if let Some((_, val)) = matched {
            if let Some(canon_val) = validate_canonical(family.canonical, val) {
                additions.push((family.canonical.to_string(), canon_val));
            }
        }
    }
    for (offset, item) in additions.into_iter().enumerate() {
        entries.insert(offset, item);
    }
}

/// For each family, if a raw entry matches one of its spellings and
/// validates, remove every entry matching any spelling in that family and
/// insert a single canonical entry in its place. Used for logfmt lines
/// (which have no pre-existing shape to preserve) and, within the JSON path,
/// for `duration` specifically (matching the pre-ADR-047 behavior of
/// replacing `duration` with the computed `duration_ms`).
fn promote_canonical_replace_raw(entries: &mut Vec<(String, Value)>, families: &[CanonicalFamily]) {
    let mut canonical_entries = Vec::new();
    for family in families {
        let match_idx = entries
            .iter()
            .position(|(k, _)| family.spellings.iter().any(|s| k.eq_ignore_ascii_case(s)));
        let Some(idx) = match_idx else {
            continue;
        };
        let (_, val) = &entries[idx];
        if let Some(canon_val) = validate_canonical(family.canonical, val) {
            entries.retain(|(k, _)| !family.spellings.iter().any(|s| k.eq_ignore_ascii_case(s)));
            canonical_entries.push((family.canonical.to_string(), canon_val));
        }
    }
    for (offset, item) in canonical_entries.into_iter().enumerate() {
        entries.insert(offset, item);
    }
}

/// Validate an attribute key against ADR-047 §3: `[A-Za-z_][A-Za-z0-9_.]*`,
/// at most [`MAX_ATTR_KEY_BYTES`] bytes. Numeric-looking keys like `"123"` or
/// `"0x1f"` fail because they don't start with a letter or underscore.
fn is_valid_attr_key(key: &str) -> bool {
    if key.is_empty() || key.len() > MAX_ATTR_KEY_BYTES {
        return false;
    }
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// Truncate `s` to at most `cap` bytes on a char boundary, appending `…` when
/// truncated.
fn truncate_str(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_string();
    }
    let mut end = cap;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push('…');
    out
}

fn truncate_string_value(s: &str, cap: usize) -> Value {
    Value::String(truncate_str(s, cap))
}

fn truncate_json_value(value: Value, cap: usize) -> Value {
    match value {
        Value::String(s) => Value::String(truncate_str(&s, cap)),
        other => other,
    }
}

/// Build the final `fields` object from an ordered list of candidate
/// entries, enforcing every ADR-047 §3 hard cap: at most [`MAX_ATTR_KEYS`]
/// keys (first N in encounter order — canonical entries are placed first by
/// the caller so they always win), key shape/length, and per-value byte
/// truncation.
fn build_fields(entries: Vec<(String, Value)>) -> Option<Value> {
    let mut map = serde_json::Map::new();
    let mut count = 0usize;
    for (key, value) in entries {
        if count >= MAX_ATTR_KEYS {
            break;
        }
        if !is_valid_attr_key(&key) || map.contains_key(&key) {
            continue;
        }
        let cap = if key == "http_route" {
            HTTP_ROUTE_MAX_BYTES
        } else {
            MAX_ATTR_VALUE_BYTES
        };
        map.insert(key, truncate_json_value(value, cap));
        count += 1;
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

/// Well-known attributes read out of an already-built `fields` object,
/// borrowed with no allocation — used by the ClickHouse line index
/// (ADR-047 §5) to populate `log_lines_index`'s fixed columns.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WellKnownAttrs<'a> {
    pub trace_id: Option<&'a str>,
    pub span_id: Option<&'a str>,
    pub request_id: Option<&'a str>,
    pub status_code: Option<u16>,
    pub http_method: Option<&'a str>,
    pub http_route: Option<&'a str>,
    pub duration_ms: Option<f32>,
}

/// The canonical keys [`well_known`] reads — the ones the line index stores
/// in fixed columns rather than in `attrs`.
pub const CANONICAL_KEYS: &[&str] = &[
    "trace_id",
    "span_id",
    "request_id",
    "status_code",
    "http_method",
    "http_route",
    "duration_ms",
];

/// True when `key` is one of [`CANONICAL_KEYS`].
pub fn is_canonical_key(key: &str) -> bool {
    CANONICAL_KEYS.contains(&key)
}

/// Read the canonical well-known attributes out of a `LogLine.fields` value.
/// Cheap: every field is a direct map lookup with no allocation.
pub fn well_known(fields: &Value) -> WellKnownAttrs<'_> {
    let obj = fields.as_object();
    WellKnownAttrs {
        trace_id: obj.and_then(|m| m.get("trace_id")).and_then(Value::as_str),
        span_id: obj.and_then(|m| m.get("span_id")).and_then(Value::as_str),
        request_id: obj
            .and_then(|m| m.get("request_id"))
            .and_then(Value::as_str),
        status_code: obj
            .and_then(|m| m.get("status_code"))
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok()),
        http_method: obj
            .and_then(|m| m.get("http_method"))
            .and_then(Value::as_str),
        http_route: obj
            .and_then(|m| m.get("http_route"))
            .and_then(Value::as_str),
        duration_ms: obj
            .and_then(|m| m.get("duration_ms"))
            .and_then(Value::as_f64)
            .map(|v| v as f32),
    }
}

/// Remove ANSI CSI escape sequences (colour, cursor movement) from a line.
///
/// Framework output is frequently colourised even when it is not a TTY, and
/// `\x1b[33mWARN\x1b[39m` used to defeat level detection entirely: the line
/// was searchable as text but filed under INFO, so `--levels WARN` missed it.
///
/// Hot path: this runs for every non-JSON ingested line. A line with no
/// escape byte is returned **borrowed**, so the overwhelmingly common case
/// costs one scan for `0x1b` and no allocation. A colourised line allocates
/// once. No regex, no per-line compilation.
///
/// Only the escape bytes are dropped; indices stay on char boundaries
/// because every byte of a CSI sequence is ASCII.
fn strip_ansi(line: &str) -> std::borrow::Cow<'_, str> {
    let bytes = line.as_bytes();
    if !bytes.contains(&0x1b) {
        return std::borrow::Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        out.push_str(&line[copied..i]);
        let mut j = i + 1;
        if j < bytes.len() && bytes[j] == b'[' {
            // CSI: parameter and intermediate bytes, then a final byte in
            // 0x40..=0x7e. An unterminated sequence runs to end of line.
            j += 1;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() {
                j += 1;
            }
        }
        i = j;
        copied = j;
    }
    out.push_str(&line[copied..]);
    std::borrow::Cow::Owned(out)
}

/// Detect log level from common text prefixes in non-JSON log lines.
///
/// Patterns matched:
/// - `ERROR ...`, `WARN ...`, `INFO ...`, `DEBUG ...`, `TRACE ...`
/// - `[ERROR] ...`, `[WARN] ...`, `[error] ...`
/// - `level=error ...`, `level=warn ...`
/// - Timestamps followed by level: `2026-02-25T14:00:00Z ERROR ...`
/// - A level after any run of leading metadata tokens — a bracketed tag, a
///   pid, a date, a clock time, an AM/PM marker — which is where framework
///   output such as `[Svc] 123 - 11/29/2026, 9:36:00 PM  WARN [Ctx] msg`
///   puts it. See [`try_prefix_level`] for why that cannot match prose.
/// - Any of the above wrapped in ANSI colour codes (see [`strip_ansi`]).
///
/// Lines with no detectable level fall back to INFO **regardless of
/// stream**: a line on stderr is not promoted to ERROR. Plenty of
/// well-behaved programs write their entire log to stderr, so inferring the
/// level from the stream would file ordinary chatter as ERROR and make
/// `--levels ERROR` useless. `stream` stays a separate filterable column,
/// so "everything on stderr" is still one query.
///
/// Detection runs on an ANSI-stripped copy; the returned message keeps the
/// caller's bytes, so a colourised line is stored exactly as it arrived.
/// The `[LEVEL] rest` form drops its bracketed prefix from the message, and
/// the rest is still cut from the original bytes, not the stripped copy.
fn detect_level_from_text(line: &str) -> (LogLevel, String) {
    let trimmed = line.trim();
    let probe = strip_ansi(trimmed);
    let probe = probe.as_ref().trim();

    // Try bracket style: [ERROR], [WARN], etc.
    if let Some(level) = try_bracket_level(probe) {
        return (level, after_bracket_prefix(trimmed).to_string());
    }

    // Try key=value style: level=error
    if let Some(level) = try_kv_level(probe) {
        return (level, trimmed.to_string());
    }

    // Try prefix style: ERROR ..., WARN ..., possibly after metadata tokens.
    if let Some(level) = try_prefix_level(probe) {
        return (level, trimmed.to_string());
    }

    // No level detected — fall back to INFO
    (LogLevel::Info, trimmed.to_string())
}

/// Try to detect level from `[LEVEL]` or `[level]` prefix.
fn try_bracket_level(line: &str) -> Option<LogLevel> {
    if !line.starts_with('[') {
        return None;
    }
    let close = line.find(']')?;
    LogLevel::parse(line[1..close].trim())
}

/// The message after a `[LEVEL]` prefix, cut from the original (unstripped)
/// line so ANSI bytes in the body survive. A CSI colour sequence
/// (`ESC [ ... m`) never contains `]`, so the first `]` not introduced by an
/// `ESC` (an OSC sequence) is the one that closes the level bracket. Falls
/// back to the whole line if no such `]` exists.
fn after_bracket_prefix(line: &str) -> &str {
    let bytes = line.as_bytes();
    let close = bytes
        .iter()
        .enumerate()
        .position(|(i, &b)| b == b']' && (i == 0 || bytes[i - 1] != 0x1b));
    match close {
        Some(i) => line[i + 1..].trim(),
        None => line,
    }
}

/// Try to detect level from `level=error` style.
fn try_kv_level(line: &str) -> Option<LogLevel> {
    for pattern in &["level=", "LEVEL=", "lvl=", "LVL="] {
        if let Some(pos) = line.find(pattern) {
            let after = &line[pos + pattern.len()..];
            let level_str = after.split_whitespace().next()?;
            return LogLevel::parse(level_str);
        }
    }
    None
}

/// Hard ceiling on how many leading whitespace tokens [`try_prefix_level`]
/// inspects before giving up. The metadata walk normally stops long before
/// this; the cap is what keeps a pathological line (thousands of
/// punctuation-only tokens) from turning level detection into a scan of the
/// whole line on the ingest hot path.
const MAX_PREFIX_TOKENS: usize = 16;

/// Delimiters stripped from a token before it is read as a level, so
/// `ERROR:`, `-WARN-`, `|INFO|` and `[DEBUG]` all match.
fn trim_level_delimiters(token: &str) -> &str {
    token.trim_matches(|c: char| matches!(c, '-' | '|' | ':' | '[' | ']'))
}

/// Whether a token can legitimately sit between the start of a line and its
/// level: a bracketed tag (`[Svc]`), a pid, a date, a clock time, a
/// separator, or an AM/PM marker. Anything else is the start of the message.
///
/// This is what lets [`try_prefix_level`] look further than a fixed token
/// count without matching prose.
fn is_prefix_metadata(token: &str) -> bool {
    if token.starts_with('[') && token.ends_with(']') {
        return true;
    }
    if token.eq_ignore_ascii_case("am") || token.eq_ignore_ascii_case("pm") {
        return true;
    }
    // Digits and punctuation only, plus the `T`/`Z` of an RFC 3339 instant.
    token.chars().all(|c| {
        c.is_ascii_digit()
            || matches!(
                c,
                '-' | '|'
                    | ':'
                    | '.'
                    | ','
                    | '/'
                    | '+'
                    | '='
                    | '#'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '<'
                    | '>'
                    | 'T'
                    | 'Z'
            )
    })
}

/// Try to detect level from a leading token, after any run of metadata.
///
/// The walk stops at the first token that is neither a level nor
/// [`is_prefix_metadata`], so a level *word* appearing in the message
/// ("will debug later", "no error occurred") is never read as the line's
/// level. That replaces a fixed five-token window, which both missed
/// framework formats that put the level at token seven and matched prose
/// inside the window.
///
/// Hot path: at most [`MAX_PREFIX_TOKENS`] tokens, no allocation, no regex.
fn try_prefix_level(line: &str) -> Option<LogLevel> {
    for token in line.split_whitespace().take(MAX_PREFIX_TOKENS) {
        if let Some(level) = LogLevel::parse(trim_level_delimiters(token)) {
            return Some(level);
        }
        if !is_prefix_metadata(token) {
            return None;
        }
    }
    None
}

/// Parse a Docker log timestamp prefix.
///
/// Docker daemon logs come as: `2026-02-25T14:00:00.123456789Z message`
pub fn parse_docker_timestamp(line: &str) -> (DateTime<Utc>, &str) {
    // Docker timestamps are RFC 3339 with nanoseconds, always ASCII.
    // Format: `2026-02-25T14:00:00.123456789Z <message>`
    //
    // We search for the first space in the line. The timestamp is pure ASCII
    // so the space delimiter is always a single byte. We avoid fixed-offset
    // byte slicing because the message portion may contain multi-byte UTF-8
    // characters (e.g. `▲ Next.js ...`).
    if line.len() > 30 {
        if let Some(space_pos) = line.find(' ') {
            if space_pos <= 40 {
                if let Ok(ts) = DateTime::parse_from_rfc3339(line[..space_pos].trim()) {
                    return (ts.with_timezone(&Utc), &line[space_pos + 1..]);
                }
            }
        }
    }
    // Fallback: use current time
    (Utc::now(), line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> ContainerContext {
        ContainerContext {
            project_id: 1,
            external_service_id: None,
            env: "1".to_string(),
            service: "web".to_string(),
            container_id: "abc123".to_string(),
            deploy_id: None,
        }
    }

    #[test]
    fn mask_uri_passwords_hides_the_password_and_keeps_the_rest() {
        let cases = [
            (
                r#"ERROR Failed to connect to monitor database at "postgresql://autoctl_node:Zq81secret@10.0.0.3:6000/pg_auto_failover", see above for details"#,
                r#"ERROR Failed to connect to monitor database at "postgresql://autoctl_node:****@10.0.0.3:6000/pg_auto_failover", see above for details"#,
            ),
            (
                "postgres://u:p4ss@[fd00::10]:6030/db?sslmode=require and redis://:r3dis@cache:6379/0",
                "postgres://u:****@[fd00::10]:6030/db?sslmode=require and redis://:****@cache:6379/0",
            ),
            ("mongodb://admin:pw@db1,db2/admin", "mongodb://admin:****@db1,db2/admin"),
            ("postgresql://user:pw@host", "postgresql://user:****@host"),
            // `,`, `'`, `(` and `)` are valid in a userinfo: the whole password goes.
            (
                "postgres://u:se,cr'et(1)@db/app",
                "postgres://u:****@db/app",
            ),
            // ... while punctuation around the URI stays where it was.
            (
                "dsn='postgres://u:pw@db', retry (postgres://v:pw2@db2)",
                "dsn='postgres://u:****@db', retry (postgres://v:****@db2)",
            ),
            // A JSON encoder may escape the slashes.
            (
                r#"{"msg":"postgres:\/\/u:secret@db\/app"}"#,
                r#"{"msg":"postgres:\/\/u:****@db\/app"}"#,
            ),
            // URIs one after another, with nothing that ends the first one
            // before the next one's `://`.
            (
                "postgres://u:pw@db,postgres://v:pw2@db2",
                "postgres://u:****@db,postgres://v:****@db2",
            ),
            (
                r#"{"dsns":"postgres:\/\/u:pw@db,postgres:\/\/v:pw2@db2"}"#,
                r#"{"dsns":"postgres:\/\/u:****@db,postgres:\/\/v:****@db2"}"#,
            ),
            (
                "file:///tmp/x then postgres://u:pw@db",
                "file:///tmp/x then postgres://u:****@db",
            ),
            // A host that ends in a multi-byte character, at the end of the
            // line or before a path.
            ("connecting to https://例え.テスト", "connecting to https://例え.テスト"),
            (
                "https://u:pw@例え/x then postgres://v:pw2@db",
                "https://u:****@例え/x then postgres://v:****@db",
            ),
        ];
        for (raw, wanted) in cases {
            assert_eq!(mask_uri_passwords(raw), wanted, "{raw}");
        }
    }

    #[test]
    fn mask_uri_passwords_leaves_lines_without_a_password_borrowed() {
        for raw in [
            "plain line without any uri",
            r#"Failed to connect to "postgres://autoctl_node@monitor:6000/pg_auto_failover?password=****""#,
            "see https://example.com/docs:install@anchor",
            "already masked postgres://u:****@h/db",
            "dangling postgres://",
            "empty password postgres://u:@h/db",
        ] {
            assert!(
                matches!(mask_uri_passwords(raw), std::borrow::Cow::Borrowed(_)),
                "{raw}"
            );
        }
    }

    /// A managed service's container log keeps no connection password; an
    /// application's own log is stored as it was written.
    #[test]
    fn service_container_lines_are_stored_without_uri_passwords() {
        let raw = r#"ERROR Failed to connect to monitor database at "postgresql://autoctl_node:Zq81secret@10.0.0.3:6000/pg_auto_failover""#;
        let service_ctx = ContainerContext {
            external_service_id: Some(7),
            ..test_ctx()
        };
        let line = parse_log_line(raw, Utc::now(), LogStream::Stderr, &service_ctx);
        assert!(!line.msg.contains("Zq81secret"), "{}", line.msg);
        assert!(
            line.msg.contains("autoctl_node:****@10.0.0.3"),
            "{}",
            line.msg
        );
        assert!(!format!("{:?}", line.fields).contains("Zq81secret"));

        let json = r#"{"level":"error","msg":"dial postgres://app:Zq81secret@db/app failed"}"#;
        let line = parse_log_line(json, Utc::now(), LogStream::Stderr, &service_ctx);
        assert!(!line.msg.contains("Zq81secret"), "{}", line.msg);

        // Escaped slashes decode to a plain URI after the line is parsed, in
        // the message and in any other field.
        let escaped = r#"{"level":"error","msg":"dial postgres:\/\/app:Zq81secret@db\/app failed","conn":{"dsn":"postgres:\/\/app:Zq81secret@db\/app"}}"#;
        let line = parse_log_line(escaped, Utc::now(), LogStream::Stderr, &service_ctx);
        assert!(!line.msg.contains("Zq81secret"), "{}", line.msg);
        assert!(
            line.msg.contains("postgres://app:****@db/app"),
            "{}",
            line.msg
        );
        assert!(!format!("{:?}", line.fields).contains("Zq81secret"));

        let app = parse_log_line(raw, Utc::now(), LogStream::Stderr, &test_ctx());
        assert!(app.msg.contains("Zq81secret"));
    }

    #[test]
    fn test_parse_json_log_with_level_and_message() {
        let ctx = test_ctx();
        let raw =
            r#"{"level":"error","msg":"database timeout","status":500,"request_id":"req-123"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Error);
        assert_eq!(line.msg, "database timeout");
        assert!(
            line.fields.is_none() || !line.fields.as_ref().unwrap().to_string().contains("level")
        );
    }

    #[test]
    fn test_parse_json_log_with_remaining_fields() {
        let ctx = test_ctx();
        let raw = r#"{"level":"info","msg":"request","method":"GET","path":"/api"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Info);
        assert_eq!(line.msg, "request");
        let fields = line.fields.unwrap();
        assert_eq!(fields["method"], "GET");
        assert_eq!(fields["path"], "/api");
    }

    #[test]
    fn test_parse_json_log_with_severity_key() {
        let ctx = test_ctx();
        let raw = r#"{"severity":"WARNING","message":"rate limit approaching"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Warn);
        assert_eq!(line.msg, "rate limit approaching");
    }

    #[test]
    fn test_parse_json_log_no_level_defaults_to_info() {
        let ctx = test_ctx();
        let raw = r#"{"msg":"just a message","key":"value"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Info);
        assert_eq!(line.msg, "just a message");
    }

    #[test]
    fn test_parse_json_duration_string() {
        let ctx = test_ctx();
        let raw = r#"{"level":"info","msg":"request completed","duration":"45ms"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        let fields = line.fields.unwrap();
        assert_eq!(fields["duration_ms"], 45.0);
    }

    #[test]
    fn test_parse_json_duration_seconds() {
        let ctx = test_ctx();
        let raw = r#"{"level":"info","msg":"slow query","duration":"1.5s"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        let fields = line.fields.unwrap();
        assert_eq!(fields["duration_ms"], 1500.0);
    }

    #[test]
    fn test_parse_plain_text_error() {
        let ctx = test_ctx();
        let raw = "ERROR connection refused to database";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stderr, &ctx);

        assert_eq!(line.level, LogLevel::Error);
        assert_eq!(line.stream, LogStream::Stderr);
    }

    #[test]
    fn test_parse_plain_text_bracket_level() {
        let ctx = test_ctx();
        let raw = "[WARN] disk usage at 85%";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Warn);
        assert_eq!(line.msg, "disk usage at 85%");
    }

    #[test]
    fn test_parse_plain_text_kv_level() {
        let ctx = test_ctx();
        let raw = "time=2026-02-25 level=error msg=timeout";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Error);
    }

    #[test]
    fn test_parse_plain_text_no_level_defaults_info() {
        let ctx = test_ctx();
        let raw = "Starting server on port 3000";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Info);
    }

    #[test]
    fn test_parse_plain_text_with_timestamp_prefix() {
        let ctx = test_ctx();
        let raw = "2026-02-25T14:00:00Z ERROR database connection lost";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);

        assert_eq!(line.level, LogLevel::Error);
    }

    #[test]
    fn test_parse_duration_to_ms() {
        assert_eq!(parse_duration_to_ms("45ms"), Some(45.0));
        assert_eq!(parse_duration_to_ms("1.5s"), Some(1500.0));
        assert_eq!(parse_duration_to_ms("200us"), Some(0.2));
        assert_eq!(parse_duration_to_ms("200µs"), Some(0.2));
        assert_eq!(parse_duration_to_ms("123"), Some(123.0));
        assert_eq!(parse_duration_to_ms("not-a-duration"), None);
    }

    #[test]
    fn test_parse_docker_timestamp() {
        let line = "2026-02-25T14:30:00.123456789Z Hello world";
        let (ts, msg) = parse_docker_timestamp(line);
        assert_eq!(msg, "Hello world");
        assert_eq!(ts.format("%Y-%m-%d").to_string(), "2026-02-25");
    }

    #[test]
    fn test_parse_docker_timestamp_fallback() {
        let line = "not a timestamp line";
        let (_ts, msg) = parse_docker_timestamp(line);
        assert_eq!(msg, "not a timestamp line");
    }

    #[test]
    fn test_parse_docker_timestamp_with_multibyte_utf8() {
        // Regression: the `▲` character is 3 bytes (U+25B2). A naive byte slice
        // at a fixed offset (e.g. 35) can land inside this character and panic.
        let line = "2026-02-26T21:44:10.430590805Z    ▲ Next.js 15.2.8\n";
        let (ts, msg) = parse_docker_timestamp(line);
        assert_eq!(ts.format("%Y-%m-%d").to_string(), "2026-02-26");
        assert!(msg.contains("Next.js"));
        assert!(msg.contains("▲"));
    }

    #[test]
    fn test_parse_docker_timestamp_with_emoji() {
        let line = "2026-02-26T12:00:00.000000000Z 🚀 Server started";
        let (ts, msg) = parse_docker_timestamp(line);
        assert_eq!(ts.format("%Y-%m-%d").to_string(), "2026-02-26");
        assert!(msg.contains("🚀"));
    }

    #[test]
    fn test_context_fields_applied() {
        let ctx = ContainerContext {
            project_id: 7,
            external_service_id: None,
            env: "2".to_string(),
            service: "api".to_string(),
            container_id: "container-abc".to_string(),
            deploy_id: Some(171),
        };
        let line = parse_log_line("test", Utc::now(), LogStream::Stdout, &ctx);
        assert_eq!(line.service, "api");
        assert_eq!(line.env, "2");
        assert_eq!(line.container_id, "container-abc");
        assert_eq!(line.project_id, 7);
        assert!(line.deploy_id.is_some());
    }

    // --- ADR-047 §3: logfmt extraction, canonicalization, caps -------------

    #[test]
    fn test_logfmt_basics() {
        let ctx = test_ctx();
        let raw = r#"a=1 b=hello c="hello world""#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        assert_eq!(fields["a"], "1");
        assert_eq!(fields["b"], "hello");
        assert_eq!(fields["c"], "hello world");
    }

    #[test]
    fn test_logfmt_quoted_value_with_escapes() {
        let ctx = test_ctx();
        let raw = r#"x="a\"b" y=z"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        assert_eq!(fields["x"], "a\"b");
        assert_eq!(fields["y"], "z");
    }

    #[test]
    fn test_logfmt_bare_url_token_not_a_pair() {
        let ctx = test_ctx();
        // The whole log-example from ADR-047 §3: bare tokens like "GET",
        // "/api/v1/users/42", "200", "137ms" never look like key=value pairs.
        let raw = "INFO GET /api/v1/users/42 200 137ms rid=7-31337 worker=3 cache=hit";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        let obj = fields.as_object().expect("object");
        assert!(!obj.contains_key("GET"));
        assert!(!obj.contains_key("INFO"));
        assert!(!obj.contains_key("200"));
        // "rid" is a request_id spelling and gets promoted to the canonical
        // key; the other two stay as-is.
        assert_eq!(fields["request_id"], "7-31337");
        assert!(!obj.contains_key("rid"));
        assert_eq!(fields["worker"], "3");
        assert_eq!(fields["cache"], "hit");
    }

    #[test]
    fn test_logfmt_url_value_rejected() {
        let ctx = test_ctx();
        let raw = "link=http://example.com/a?x=y other=1";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        let obj = fields.as_object().expect("object");
        assert!(!obj.contains_key("link"));
        assert_eq!(fields["other"], "1");
    }

    #[test]
    fn test_logfmt_path_value_promotes_to_http_route() {
        let ctx = test_ctx();
        // Unlike a bare token, "path=/api/v1/users" *is* a valid key=value
        // pair whose value happens to start with '/' — this must still be
        // captured and promoted to the canonical `http_route`.
        let raw = "path=/api/v1/users other=1";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        assert_eq!(fields["http_route"], "/api/v1/users");
    }

    #[test]
    fn test_logfmt_canonical_trace_and_span_id_spellings() {
        let ctx = test_ctx();
        for raw in [
            "traceId=abc123 spanId=def456",
            "trace_id=abc123 span_id=def456",
            "trace.id=abc123 span.id=def456",
            "otel.trace_id=abc123 span_id=def456",
            "dd.trace_id=abc123 span_id=def456",
        ] {
            let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
            let fields = line.fields.expect("fields should be populated");
            assert_eq!(fields["trace_id"], "abc123", "raw line: {raw}");
            assert_eq!(fields["span_id"], "def456", "raw line: {raw}");
        }
    }

    #[test]
    fn test_logfmt_canonical_request_id_spellings() {
        let ctx = test_ctx();
        for raw in [
            "request_id=42",
            "requestId=42",
            "req_id=42",
            "rid=42",
            "x_request_id=42",
            "http.request_id=42",
        ] {
            let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
            let fields = line.fields.expect("fields should be populated");
            assert_eq!(fields["request_id"], "42", "raw line: {raw}");
        }
    }

    #[test]
    fn test_logfmt_canonical_status_code_spellings() {
        let ctx = test_ctx();
        for raw in [
            "status=500",
            "status_code=500",
            "http.status=500",
            "http.status_code=500",
            "code=500",
        ] {
            let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
            let fields = line.fields.expect("fields should be populated");
            assert_eq!(fields["status_code"], 500, "raw line: {raw}");
        }
    }

    #[test]
    fn test_logfmt_status_code_out_of_range_not_promoted() {
        let ctx = test_ctx();
        let raw = "status=999";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        let obj = fields.as_object().expect("object");
        assert!(!obj.contains_key("status_code"));
        assert_eq!(fields["status"], "999");
    }

    #[test]
    fn test_logfmt_canonical_http_method_spellings() {
        let ctx = test_ctx();
        for raw in [
            "method=get",
            "http.method=post",
            "http.request.method=DELETE",
        ] {
            let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
            let fields = line.fields.expect("fields should be populated");
            assert!(
                ["GET", "POST", "DELETE"].contains(&fields["http_method"].as_str().unwrap()),
                "raw line: {raw}, fields: {fields:?}"
            );
        }
    }

    #[test]
    fn test_logfmt_invalid_http_method_not_promoted() {
        let ctx = test_ctx();
        let raw = "method=foo";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        let obj = fields.as_object().expect("object");
        assert!(!obj.contains_key("http_method"));
        assert_eq!(fields["method"], "foo");
    }

    #[test]
    fn test_logfmt_duration_units() {
        let ctx = test_ctx();
        let cases: &[(&str, f64)] = &[
            ("took=250ms", 250.0),
            ("elapsed=2s", 2000.0),
            ("dur=500", 500.0),
            ("latency=500000ns", 0.5),
            ("response_time=200us", 0.2),
        ];
        for (raw, expected) in cases {
            let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
            let fields = line.fields.expect("fields should be populated");
            assert_eq!(
                fields["duration_ms"].as_f64().unwrap(),
                *expected,
                "raw line: {raw}"
            );
        }
    }

    #[test]
    fn test_logfmt_caps_at_32_keys() {
        let ctx = test_ctx();
        let raw = (0..33)
            .map(|i| format!("k{i}={i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let line = parse_log_line(&raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        let obj = fields.as_object().expect("object");
        assert_eq!(obj.len(), MAX_ATTR_KEYS);
        assert!(obj.contains_key("k0"));
        assert!(obj.contains_key("k31"));
        assert!(!obj.contains_key("k32"));
    }

    #[test]
    fn test_logfmt_long_value_truncated() {
        let ctx = test_ctx();
        let long_value = "a".repeat(300);
        let raw = format!("bigfield={long_value}");
        let line = parse_log_line(&raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        let stored = fields["bigfield"].as_str().expect("string value");
        assert!(stored.ends_with('…'));
        assert!(stored.len() <= MAX_ATTR_VALUE_BYTES + '…'.len_utf8());
    }

    #[test]
    fn test_logfmt_bad_keys_dropped() {
        let ctx = test_ctx();
        let raw = "0x1f=value good=1";
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        let obj = fields.as_object().expect("object");
        assert!(!obj.contains_key("0x1f"));
        assert_eq!(fields["good"], "1");
    }

    #[test]
    fn test_json_nested_flattening() {
        let ctx = test_ctx();
        let raw = r#"{"level":"info","msg":"x","http":{"status":500,"deep":{"a":1}}}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        // one level of nesting flattened with '.'
        assert_eq!(fields["http.status"], 500);
        // "http.status" is itself a status_code spelling -> also promoted
        assert_eq!(fields["status_code"], 500);
        // two levels deep -> stringified JSON text
        assert_eq!(fields["http.deep"], r#"{"a":1}"#);
    }

    #[test]
    fn test_json_deeply_nested_array_stringified() {
        let ctx = test_ctx();
        let raw = r#"{"level":"info","msg":"x","tags":["a","b","c"]}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        assert_eq!(fields["tags"], r#"["a","b","c"]"#);
    }

    #[test]
    fn test_json_raw_fields_preserved_alongside_canonical_additions() {
        // Regression: JSON lines must keep their existing `fields` shape
        // (raw "method"/"path" keys) even though the parser now also adds
        // the canonical `http_method`/`http_route` keys.
        let ctx = test_ctx();
        let raw = r#"{"level":"info","msg":"request","method":"GET","path":"/api"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        assert_eq!(fields["method"], "GET");
        assert_eq!(fields["path"], "/api");
        assert_eq!(fields["http_method"], "GET");
        assert_eq!(fields["http_route"], "/api");
    }

    #[test]
    fn test_json_existing_duration_ms_shape_unchanged() {
        let ctx = test_ctx();
        let raw = r#"{"level":"info","msg":"x","duration_ms":12.5,"other":"y"}"#;
        let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &ctx);
        let fields = line.fields.expect("fields should be populated");
        assert_eq!(fields["duration_ms"], 12.5);
        assert_eq!(fields["other"], "y");
    }

    #[test]
    fn test_well_known_reads_canonical_columns() {
        let fields = serde_json::json!({
            "trace_id": "t-1",
            "span_id": "s-1",
            "request_id": "r-1",
            "status_code": 200,
            "http_method": "GET",
            "http_route": "/api/x",
            "duration_ms": 12.5,
        });
        let wk = well_known(&fields);
        assert_eq!(wk.trace_id, Some("t-1"));
        assert_eq!(wk.span_id, Some("s-1"));
        assert_eq!(wk.request_id, Some("r-1"));
        assert_eq!(wk.status_code, Some(200));
        assert_eq!(wk.http_method, Some("GET"));
        assert_eq!(wk.http_route, Some("/api/x"));
        assert_eq!(wk.duration_ms, Some(12.5));
    }

    #[test]
    fn test_well_known_defaults_when_absent() {
        let wk = well_known(&Value::Null);
        assert_eq!(wk, WellKnownAttrs::default());
    }

    #[test]
    fn test_parse_duration_to_ms_nanoseconds() {
        assert_eq!(parse_duration_to_ms("500000ns"), Some(0.5));
    }

    /// Micro-benchmark that doubles as a smoke test: cheap enough to run on
    /// every `cargo test`; see the timing with `-- --nocapture`.
    #[test]
    fn bench_logfmt_extraction_ns_per_line() {
        let raw = "INFO GET /api/v1/users/42 200 137ms rid=7-31337 worker=3 cache=hit extra=1";
        let iterations = 10_000u32;
        let start = std::time::Instant::now();
        for _ in 0..iterations {
            let _ = std::hint::black_box(extract_logfmt_pairs(std::hint::black_box(raw)));
        }
        let elapsed = start.elapsed();
        let ns_per_line = elapsed.as_nanos() as f64 / f64::from(iterations);
        eprintln!("extract_logfmt_pairs: {ns_per_line:.1} ns/line over {iterations} iterations");
    }

    // ── Level detection on real-world application output ─────────────────
    //
    // A text search finds these lines but a `--levels WARN` filter did not,
    // because the level never made it into `LogLine.level`.

    fn level_of(raw: &str) -> LogLevel {
        parse_log_line(raw, Utc::now(), LogStream::Stdout, &test_ctx()).level
    }

    #[test]
    fn numeric_json_levels_follow_the_pino_bunyan_scale_above_nine() {
        // pino/bunyan emit 10/20/30/40/50/60; all of them used to collapse
        // into TRACE, so a warning was stored as the wrong level entirely.
        for (n, expected) in [
            (10, LogLevel::Trace),
            (20, LogLevel::Debug),
            (30, LogLevel::Info),
            (40, LogLevel::Warn),
            (50, LogLevel::Error),
            (60, LogLevel::Error),
        ] {
            assert_eq!(
                level_of(&format!(r#"{{"level":{n},"msg":"hi"}}"#)),
                expected,
                "pino level {n}"
            );
        }
        // Custom in-between levels bucket down to the band they sit in.
        assert_eq!(level_of(r#"{"level":35,"msg":"hi"}"#), LogLevel::Info);
        assert_eq!(level_of(r#"{"level":45,"msg":"hi"}"#), LogLevel::Warn);
        assert_eq!(level_of(r#"{"level":70,"msg":"hi"}"#), LogLevel::Error);
    }

    #[test]
    fn numeric_json_levels_keep_the_syslog_scale_below_ten() {
        for (n, expected) in [
            (0, LogLevel::Error),
            (2, LogLevel::Error),
            (3, LogLevel::Error),
            (4, LogLevel::Warn),
            (5, LogLevel::Info),
            (6, LogLevel::Info),
            (7, LogLevel::Debug),
        ] {
            assert_eq!(
                level_of(&format!(r#"{{"level":{n},"msg":"hi"}}"#)),
                expected,
                "syslog level {n}"
            );
        }
    }

    #[test]
    fn a_level_is_found_after_a_run_of_metadata_tokens() {
        // A popular Node framework's default console format puts the level at
        // the seventh whitespace token, past the old five-token window.
        assert_eq!(
            level_of("[Svc] 123  - 11/29/2026, 9:36:00 PM    WARN [Ctx] cache miss"),
            LogLevel::Warn
        );
        assert_eq!(
            level_of("[Svc] 123  - 11/29/2026, 9:36:00 PM   ERROR [Ctx] upstream refused"),
            LogLevel::Error
        );
    }

    #[test]
    fn a_bracketed_level_after_metadata_is_found() {
        // Pre-forking servers bracket every field, so the level is a
        // bracketed token several positions in. The leading bracketed date
        // means `try_bracket_level` (which only reads the *first* bracket)
        // cannot help, and the level token keeps its brackets.
        assert_eq!(
            level_of("[2026-11-29 12:00:00 +0000] [7] [INFO] Listening at: http://0.0.0.0:8000"),
            LogLevel::Info
        );
        assert_eq!(
            level_of("[2026-11-29 12:00:00 +0000] [7] [ERROR] Worker exited"),
            LogLevel::Error
        );
    }

    #[test]
    fn a_level_word_inside_a_message_is_not_a_level() {
        // Scanning further into the line must not start matching prose: the
        // walk stops at the first token that is neither metadata nor a level.
        for raw in [
            "Starting server and then trace the request pipeline",
            "Updated the user profile, will debug later",
            "Reconciled 4 records; no error occurred",
            "fatalities reported by the upstream feed",
        ] {
            assert_eq!(level_of(raw), LogLevel::Info, "must not match in: {raw}");
        }
    }

    #[test]
    fn ansi_colour_codes_around_a_level_do_not_hide_it() {
        assert_eq!(
            level_of("\u{1b}[33mWARN\u{1b}[39m disk nearly full"),
            LogLevel::Warn
        );
        assert_eq!(
            level_of("\u{1b}[31mERROR\u{1b}[0m upstream refused"),
            LogLevel::Error
        );
        assert_eq!(
            level_of("[\u{1b}[31mERROR\u{1b}[0m] upstream refused"),
            LogLevel::Error
        );
        assert_eq!(
            level_of("2026-02-25T14:00:00Z \u{1b}[1;33mwarn\u{1b}[0m retrying"),
            LogLevel::Warn
        );
        // The stored message keeps the raw bytes; only detection strips them.
        let line = parse_log_line(
            "\u{1b}[33mWARN\u{1b}[39m disk nearly full",
            Utc::now(),
            LogStream::Stdout,
            &test_ctx(),
        );
        assert!(line.msg.contains('\u{1b}'), "raw message is preserved");

        // The `[LEVEL] rest` form drops the prefix but keeps the body's bytes,
        // including when the bracket itself is colourised.
        for raw in [
            "[ERROR] \u{1b}[31mconnection refused\u{1b}[0m",
            "[\u{1b}[31mERROR\u{1b}[0m] \u{1b}[31mconnection refused\u{1b}[0m",
        ] {
            let line = parse_log_line(raw, Utc::now(), LogStream::Stdout, &test_ctx());
            assert_eq!(line.level, LogLevel::Error, "{raw:?}");
            assert_eq!(line.msg, "\u{1b}[31mconnection refused\u{1b}[0m", "{raw:?}");
        }
    }

    #[test]
    fn a_stderr_line_with_no_level_stays_info() {
        // Deliberate: plenty of well-behaved programs write their whole log
        // to stderr, so inferring ERROR from the stream would make every
        // `--levels ERROR` search useless. The stream is kept as its own
        // filterable column instead.
        let line = parse_log_line(
            "Starting server on port 3000",
            Utc::now(),
            LogStream::Stderr,
            &test_ctx(),
        );
        assert_eq!(line.level, LogLevel::Info);
        assert_eq!(line.stream, LogStream::Stderr);
    }

    #[test]
    fn strip_ansi_borrows_when_there_is_nothing_to_strip() {
        // Hot path: every ingested line goes through this, so a line with no
        // escape byte must not allocate.
        let plain = "GET /healthz 200 1ms";
        assert!(matches!(strip_ansi(plain), std::borrow::Cow::Borrowed(_)));
        assert!(matches!(
            strip_ansi("\u{1b}[33mWARN\u{1b}[39m x"),
            std::borrow::Cow::Owned(_)
        ));
        assert_eq!(strip_ansi("\u{1b}[33mWARN\u{1b}[39m x").as_ref(), "WARN x");
        // A lone ESC with no terminated sequence must not panic or hang.
        assert_eq!(strip_ansi("a\u{1b}").as_ref(), "a");
        assert_eq!(strip_ansi("a\u{1b}[").as_ref(), "a");
    }
}
