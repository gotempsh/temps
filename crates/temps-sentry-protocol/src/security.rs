// SPDX-FileCopyrightText: 2018-2024 Functional Software, Inc. dba Sentry
// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Adapted from Sentry's Relay 24.12.1 and changed by Temps Contributors:
// CSP reports only, producing the event's JSON; two newer directives added.
// See PROVENANCE.md.

//! Reports browsers send on their own when a page breaks its Content
//! Security Policy, in both the `report-uri` and the Reporting API form.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::de::{Error as _, IgnoredAny};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use thiserror::Error;
use url::Url;

/// Largest report read.
pub const MAX_REPORT_BYTES: usize = 64 * 1024;
/// Once a culprit is this long, the remaining sources are added as written.
pub const MAX_CULPRIT_BYTES: usize = MAX_REPORT_BYTES;

#[derive(Debug, Error)]
pub enum SecurityReportError {
    #[error("the browser report has {bytes} bytes; at most {MAX_REPORT_BYTES} are read")]
    TooLarge { bytes: usize },
    #[error("the browser report is not a JSON object with a known shape: {0}")]
    Unreadable(#[source] serde_json::Error),
    #[error("the CSP report is malformed: {0}")]
    InvalidCsp(#[source] serde_json::Error),
}

/// The directives a report may name.
const DIRECTIVES: &[&str] = &[
    "base-uri",
    "block-all-mixed-content",
    "child-src",
    "connect-src",
    "default-src",
    "fenced-frame-src",
    "font-src",
    "form-action",
    "frame-ancestors",
    "frame-src",
    "img-src",
    "manifest-src",
    "media-src",
    "navigate-to",
    "object-src",
    "plugin-types",
    "prefetch-src",
    "referrer",
    "report-to",
    "report-uri",
    "require-sri-for",
    "require-trusted-types-for",
    "sandbox",
    "script-src",
    "script-src-attr",
    "script-src-elem",
    "style-src",
    "style-src-attr",
    "style-src-elem",
    "trusted-types",
    "upgrade-insecure-requests",
    "webrtc",
    "worker-src",
];

/// The event a browser's CSP report stands for: its message, culprit, tags,
/// request and the report itself. `None` for a report of another kind.
///
/// The message, culprit and tags decide how reports are grouped, so their
/// wording must not change.
pub fn csp_event(payload: &[u8]) -> Result<Option<Value>, SecurityReportError> {
    if payload.len() > MAX_REPORT_BYTES {
        return Err(SecurityReportError::TooLarge {
            bytes: payload.len(),
        });
    }
    if !is_csp(payload).map_err(SecurityReportError::Unreadable)? {
        return Ok(None);
    }
    let report = match serde_json::from_slice(payload).map_err(SecurityReportError::InvalidCsp)? {
        Wrapped::ReportUri { report } => report,
        Wrapped::ReportingApi { body } => body,
    };
    let directive = report.directive().ok_or_else(|| {
        SecurityReportError::InvalidCsp(serde_json::Error::custom("no known directive"))
    })?;
    Ok(Some(report.into_event(directive)))
}

/// Tell a CSP report from the other reports browsers send by its keys.
fn is_csp(payload: &[u8]) -> Result<bool, serde_json::Error> {
    #[derive(Deserialize)]
    struct Shape {
        #[serde(rename = "type")]
        ty: Option<String>,
        #[serde(rename = "csp-report")]
        csp_report: Option<IgnoredAny>,
    }
    let shape: Shape = serde_json::from_slice(payload)?;
    Ok(shape.csp_report.is_some() || shape.ty.as_deref() == Some("csp-violation"))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Wrapped {
    ReportUri {
        #[serde(rename = "csp-report")]
        report: Report,
    },
    ReportingApi {
        body: Report,
    },
}

/// A report. The two forms and older browsers spell its fields differently.
#[derive(Deserialize)]
struct Report {
    #[serde(alias = "effective-directive", alias = "effectiveDirective")]
    effective_directive: Option<String>,
    #[serde(default = "own_page", alias = "blockedURL", alias = "blocked-uri")]
    blocked_uri: String,
    #[serde(alias = "documentURL", alias = "document-uri")]
    document_uri: Option<String>,
    #[serde(alias = "originalPolicy", alias = "original-policy")]
    original_policy: Option<String>,
    referrer: Option<String>,
    #[serde(
        default,
        alias = "statusCode",
        alias = "status-code",
        deserialize_with = "number_or_text"
    )]
    status_code: Option<u64>,
    #[serde(default, alias = "violatedDirective", alias = "violated-directive")]
    violated_directive: String,
    #[serde(alias = "sourceFile", alias = "source-file")]
    source_file: Option<String>,
    #[serde(
        default,
        alias = "lineNumber",
        alias = "line-number",
        deserialize_with = "number_or_text"
    )]
    line_number: Option<u64>,
    #[serde(
        default,
        alias = "columnNumber",
        alias = "column-number",
        deserialize_with = "number_or_text"
    )]
    column_number: Option<u64>,
    #[serde(alias = "scriptSample", alias = "script-sample")]
    script_sample: Option<String>,
    disposition: Option<String>,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}

fn own_page() -> String {
    "self".to_owned()
}

fn number_or_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberOrText {
        Number(u64),
        Text(String),
    }
    match Option::deserialize(d)? {
        None => Ok(None),
        Some(NumberOrText::Number(number)) => Ok(Some(number)),
        Some(NumberOrText::Text(text)) => text.parse().map(Some).map_err(D::Error::custom),
    }
}

impl Report {
    /// The directive that was broken. Browsers that do not send it still
    /// send the violated one, and either may be followed by its sources.
    fn directive(&self) -> Option<&'static str> {
        let known = |text: &str| {
            let name = text.split(' ').next()?;
            DIRECTIVES.iter().copied().find(|known| *known == name)
        };
        self.effective_directive
            .as_deref()
            .and_then(known)
            .or_else(|| known(&self.violated_directive))
    }

    fn into_event(self, directive: &str) -> Value {
        let page = self.document_uri.as_deref();
        let referrer = self.referrer.as_deref().filter(|r| !r.is_empty());
        let mut tags = vec![
            ["effective-directive", directive],
            ["blocked-uri", self.blocked_uri_tag()],
        ];
        // The address is different for every file; its host groups them.
        let blocked = Url::parse(&self.blocked_uri).ok();
        let web = blocked.filter(|url| matches!(url.scheme(), "http" | "https"));
        if let Some(host) = web.as_ref().and_then(Url::host_str) {
            tags.push(["blocked-host", host]);
        }
        let mut event = json!({
            "logentry": {"formatted": self.message(directive)},
            "culprit": self.culprit(),
            "tags": tags,
        });
        if referrer.is_some() || page.is_some_and(|page| !page.is_empty()) {
            let mut request = json!({});
            if let Some(page) = page {
                request["url"] = json!(page);
            }
            if let Some(referrer) = referrer {
                request["headers"] = json!([["Referer", referrer]]);
            }
            event["request"] = request;
        }
        let mut csp = json!({
            "effective_directive": directive,
            "blocked_uri": self.blocked_uri,
            "document_uri": self.document_uri,
            "original_policy": self.original_policy,
            "referrer": self.referrer,
            "status_code": self.status_code,
            "violated_directive": self.violated_directive,
            "source_file": self.source_file,
            "line_number": self.line_number,
            "column_number": self.column_number,
            "script_sample": self.script_sample,
            "disposition": self.disposition,
        });
        if let Some(csp) = csp.as_object_mut() {
            csp.extend(self.other);
            csp.retain(|_, value| !value.is_null());
        }
        event["csp"] = csp;
        event
    }

    fn message(&self, directive: &str) -> String {
        let what = match directive {
            "child-src" => "child",
            "connect-src" => "connect",
            "font-src" => "font",
            "img-src" => "image",
            "manifest-src" => "manifest",
            "media-src" => "media",
            "object-src" => "object",
            "script-src" | "script-src-elem" => "script",
            "style-src" | "style-src-elem" => "style",
            other => other,
        };
        if is_own_page(&self.blocked_uri) {
            let violated = |source| self.violated_directive.contains(source);
            return match directive {
                "script-src" if violated("'unsafe-inline'") => "Blocked unsafe inline 'script'",
                "script-src" if violated("'unsafe-eval'") => "Blocked unsafe eval() 'script'",
                "script-src" => "Blocked unsafe (eval() or inline) 'script'",
                "script-src-attr" => "Blocked unsafe 'script' element",
                "script-src-elem" => "Blocked inline script attribute",
                "style-src-attr" => "Blocked style attribute",
                "style-src-elem" => "Blocked 'style' or 'link' element",
                _ => return format!("Blocked inline '{what}'"),
            }
            .to_owned();
        }
        let from = origin(&self.blocked_uri);
        match directive {
            "form-action" => format!("Blocked 'form' action to '{from}'"),
            "script-src-attr" => format!("Blocked inline script attribute from '{from}'"),
            "style-src-attr" => format!("Blocked style attribute from '{from}'"),
            _ => format!("Blocked '{what}' from '{from}'"),
        }
    }

    /// The violated directive with the page's own origin written `'self'`,
    /// which some browsers spell out.
    fn culprit(&self) -> String {
        let page = self.document_uri.as_deref().unwrap_or_default();
        let page_origin = origin(page);
        let page_scheme = page.split_once(':').map(|(scheme, _)| scheme);
        let mut words = self.violated_directive.split_ascii_whitespace();
        let mut culprit = words.next().unwrap_or_default().to_owned();
        for source in words {
            culprit.push(' ');
            if culprit.len() < MAX_CULPRIT_BYTES {
                culprit.push_str(&source_of_page(source, &page_origin, page_scheme));
            } else {
                culprit.push_str(source);
            }
        }
        culprit
    }

    /// The blocked address as a tag. Tags are searched and shown widely, and
    /// this payment provider puts card details in its query strings.
    fn blocked_uri_tag(&self) -> &str {
        let uri = self.blocked_uri.as_str();
        if uri.starts_with("https://api.stripe.com/") {
            uri.split(['#', '?']).next().unwrap_or_default()
        } else {
            uri
        }
    }
}

fn is_own_page(uri: &str) -> bool {
    matches!(uri, "" | "self" | "'self'")
}

fn source_of_page<'a>(source: &'a str, page: &str, page_scheme: Option<&str>) -> Cow<'a, str> {
    const SCHEMES: [&str; 7] = [
        "data:",
        "mediastream:",
        "blob:",
        "filesystem:",
        "http:",
        "https:",
        "file:",
    ];
    if matches!(
        source,
        "'none'" | "'self'" | "'unsafe-inline'" | "'unsafe-eval'"
    ) {
        return source.into();
    }
    if SCHEMES.iter().any(|scheme| source.starts_with(scheme)) {
        return if page == origin(source) {
            "'self'".into()
        } else {
            source.into()
        };
    }
    if source == page {
        return "'self'".into();
    }
    // A source without a scheme has the page's; the usual ones go unsaid.
    match page_scheme {
        None | Some("http" | "https") => source.into(),
        Some(scheme) => with_scheme(scheme, source).into(),
    }
}

/// Where an address points: a host, or `scheme:` for one without. Browsers
/// also report a bare scheme such as `data`.
fn origin(uri: &str) -> Cow<'_, str> {
    if is_own_page(uri) {
        return "'self'".into();
    }
    if !uri.contains(':') {
        return with_scheme(uri, "").into();
    }
    let Ok(url) = Url::parse(uri) else {
        return uri.into();
    };
    let host = url.host_str().unwrap_or_default();
    let mut origin = match url.scheme() {
        "http" | "https" => host.to_owned(),
        scheme => with_scheme(scheme, host),
    };
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    origin.into()
}

fn with_scheme(scheme: &str, host: &str) -> String {
    // Schemes written with `//` even when no host follows.
    const WITH_HOST: &[&str] = &[
        "file", "ftp", "git", "git+ssh", "gopher", "http", "https", "imap", "mms", "nfs", "nntp",
        "prospero", "rsync", "rtsp", "rtspu", "sftp", "shttp", "snews", "svn", "svn+ssh", "telnet",
        "wais", "ws", "wss",
    ];
    if !host.is_empty() || WITH_HOST.contains(&scheme) {
        format!("{scheme}://{host}")
    } else if !scheme.is_empty() {
        format!("{scheme}:")
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(report: Value) -> Value {
        csp_event(json!({ "csp-report": report }).to_string().as_bytes())
            .expect("read")
            .expect("a CSP report")
    }

    fn message(directive: &str, violated: &str, blocked: &str) -> String {
        event(
            json!({"effective-directive": directive, "violated-directive": violated,
            "blocked-uri": blocked}),
        )["logentry"]["formatted"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn culprit(violated: &str, page: &str) -> String {
        event(json!({"violated-directive": violated, "document-uri": page}))["culprit"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn both_forms_give_the_same_event() {
        let old = event(json!({
            "document-uri": "https://shop.example/cart",
            "referrer": "https://shop.example/",
            "blocked-uri": "https://cdn.example/x.js",
            "effective-directive": "script-src-elem",
            "violated-directive": "script-src-elem",
            "status-code": "200",
            "line-number": 7,
            "something-new": {"a": null},
            "nothing": null,
        }));
        let new = json!({"type": "csp-violation", "age": 1, "url": "https://shop.example/cart",
        "body": {
            "documentURL": "https://shop.example/cart",
            "referrer": "https://shop.example/",
            "blockedURL": "https://cdn.example/x.js",
            "effectiveDirective": "script-src-elem",
            "violatedDirective": "script-src-elem",
            "statusCode": 200,
            "lineNumber": "7",
            "something-new": {"a": null},
        }});
        assert_eq!(csp_event(new.to_string().as_bytes()).unwrap().unwrap(), old);
        assert_eq!(
            old,
            json!({
                "logentry": {"formatted": "Blocked 'script' from 'cdn.example'"},
                "culprit": "script-src-elem",
                "tags": [
                    ["effective-directive", "script-src-elem"],
                    ["blocked-uri", "https://cdn.example/x.js"],
                    ["blocked-host", "cdn.example"],
                ],
                "request": {
                    "url": "https://shop.example/cart",
                    "headers": [["Referer", "https://shop.example/"]],
                },
                "csp": {
                    "effective_directive": "script-src-elem",
                    "violated_directive": "script-src-elem",
                    "blocked_uri": "https://cdn.example/x.js",
                    "document_uri": "https://shop.example/cart",
                    "referrer": "https://shop.example/",
                    "status_code": 200,
                    "line_number": 7,
                    "something-new": {"a": null},
                },
            })
        );
    }

    #[test]
    fn a_report_says_what_was_blocked_and_from_where() {
        for (directive, inline, remote) in [
            (
                "child-src",
                "Blocked inline 'child'",
                "Blocked 'child' from 'x.example'",
            ),
            (
                "img-src",
                "Blocked inline 'image'",
                "Blocked 'image' from 'x.example'",
            ),
            (
                "frame-src",
                "Blocked inline 'frame-src'",
                "Blocked 'frame-src' from 'x.example'",
            ),
            (
                "form-action",
                "Blocked inline 'form-action'",
                "Blocked 'form' action to 'x.example'",
            ),
            (
                "script-src",
                "Blocked unsafe (eval() or inline) 'script'",
                "Blocked 'script' from 'x.example'",
            ),
            (
                "script-src-attr",
                "Blocked unsafe 'script' element",
                "Blocked inline script attribute from 'x.example'",
            ),
            (
                "style-src-attr",
                "Blocked style attribute",
                "Blocked style attribute from 'x.example'",
            ),
            (
                "style-src-elem",
                "Blocked 'style' or 'link' element",
                "Blocked 'style' from 'x.example'",
            ),
        ] {
            assert_eq!(message(directive, directive, "self"), inline);
            assert_eq!(message(directive, directive, "https://x.example/a"), remote);
        }
        assert_eq!(
            message("script-src", "script-src 'unsafe-eval'", ""),
            "Blocked unsafe eval() 'script'"
        );
        for (blocked, origin) in [
            ("data", "data:"),
            ("data:text/plain,x", "data:"),
            ("https://user:pass@X.example:8443/a?b", "x.example:8443"),
            ("wss://x.example/a", "wss://x.example"),
            ("::::", "::::"),
        ] {
            assert_eq!(
                message("img-src", "img-src", blocked),
                format!("Blocked 'image' from '{origin}'")
            );
        }
    }

    #[test]
    fn a_blocked_web_address_is_tagged_with_its_host() {
        for (blocked, host) in [
            ("https://user@CDN.example:8443/x?y", Some("cdn.example")),
            ("http://192.0.2.1/x", Some("192.0.2.1")),
            ("https://[2001:db8::1]:8/x", Some("[2001:db8::1]")),
            ("wss://cdn.example/x", None),
            ("chrome-extension://abc/x.js", None),
            ("data:text/plain,x", None),
            ("inline", None),
            ("https://", None),
        ] {
            let event = event(json!({"effective-directive": "img-src", "blocked-uri": blocked}));
            let tag = event["tags"].get(2).cloned();
            assert_eq!(
                tag,
                host.map(|host| json!(["blocked-host", host])),
                "{blocked}"
            );
        }
    }

    #[test]
    fn the_page_itself_is_written_as_self() {
        assert_eq!(
            culprit(
                "img-src https://shop.example shop.example  data: other.example 'none'",
                "https://shop.example/cart"
            ),
            "img-src 'self' 'self' data: other.example 'none'"
        );
        assert_eq!(
            culprit("img-src other.example", "file:///a.html"),
            "img-src file://other.example"
        );
    }

    #[test]
    fn a_report_that_names_no_page_has_no_request() {
        for (page, referrer, request) in [
            (json!(null), json!(null), Value::Null),
            (json!(""), json!(""), Value::Null),
            (
                json!("https://a.example/"),
                json!(""),
                json!({"url": "https://a.example/"}),
            ),
            (
                json!(null),
                json!("https://b.example/"),
                json!({"headers": [["Referer", "https://b.example/"]]}),
            ),
        ] {
            let event = event(json!({"effective-directive": "img-src",
                "document-uri": page, "referrer": referrer}));
            assert_eq!(event["request"], request, "{page} {referrer}");
        }
    }

    #[test]
    fn the_directive_falls_back_to_the_violated_one() {
        for (effective, violated, read) in [
            (json!("img-src x"), "font-src", "img-src"),
            (json!("future-src"), "font-src x", "font-src"),
            (json!(null), "webrtc 'block'", "webrtc"),
            (json!(null), "fenced-frame-src", "fenced-frame-src"),
        ] {
            let event = event(json!({"effective-directive": effective,
                "violated-directive": violated}));
            assert_eq!(event["csp"]["effective_directive"], read);
        }
    }

    #[test]
    fn card_details_do_not_reach_the_tags() {
        let event = event(json!({"effective-directive": "connect-src",
            "blocked-uri": "https://api.stripe.com/v1/tokens?card=synthetic#x"}));
        assert_eq!(event["tags"][1][1], "https://api.stripe.com/v1/tokens");
    }

    #[test]
    fn other_reports_are_told_apart_from_broken_ones() {
        for other in [
            json!({}),
            json!({"type": "deprecation", "body": {}}),
            json!({"known-pins": [], "hostname": "x"}),
            json!({"expect-ct-report": {}}),
        ] {
            assert!(csp_event(other.to_string().as_bytes()).unwrap().is_none());
        }
        for unreadable in [&b""[..], b"[1]", b"\"x\"", b"{\"type\":7}", b"{"] {
            assert!(matches!(
                csp_event(unreadable),
                Err(SecurityReportError::Unreadable(_))
            ));
        }
        for invalid in [
            json!({"csp-report": {}}),
            json!({"csp-report": {"effective-directive": "future-src"}}),
            json!({"csp-report": {"effective-directive": "img-src", "blocked-uri": null}}),
            json!({"csp-report": {"effective-directive": "img-src", "status-code": "x"}}),
            json!({"type": "csp-violation"}),
        ] {
            assert!(matches!(
                csp_event(invalid.to_string().as_bytes()),
                Err(SecurityReportError::InvalidCsp(_))
            ));
        }
        assert!(matches!(
            csp_event(&vec![b' '; MAX_REPORT_BYTES + 1]),
            Err(SecurityReportError::TooLarge { bytes }) if bytes == MAX_REPORT_BYTES + 1
        ));
    }
}
