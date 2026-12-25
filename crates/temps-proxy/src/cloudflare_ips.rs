// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Trust store for Cloudflare egress IP ranges.
//!
//! SECURITY: `CF-Connecting-IP` is honored ONLY when the immediate TCP peer is
//! inside Cloudflare's published egress ranges. The header itself must never
//! influence any decision (including starting the refresher) — anyone can send
//! it directly to the listener; only the peer address is trustworthy. When the
//! peer is not a Cloudflare address the header is ignored entirely and the
//! socket IP is used, exactly like the `X-Forwarded-For` handling on the
//! console side (`temps_core::resolve_client_ip`).
//!
//! The trust set is seeded with `BUILTIN_RANGES`, vendored from
//! <https://www.cloudflare.com/ips/> at build time, so the check works offline
//! and self-hosted instances never phone home unless Cloudflare-fronted
//! traffic is actually observed. Once a peer inside the (builtin) ranges is
//! seen, a background task refreshes the list daily from Cloudflare's public
//! endpoint; any fetch failure keeps the last known-good set, so the builtin
//! list is the permanent floor and the trust set never shrinks to empty.
//! A stale list degrades safely: traffic from a not-yet-known Cloudflare range
//! records the edge IP (today's behavior) rather than anything spoofable.

use arc_swap::ArcSwap;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use ipnetwork::IpNetwork;
use once_cell::sync::Lazy;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use temps_core::outbound::OutboundCall;
use tracing::{debug, info, warn};

/// Cloudflare's published egress ranges (<https://www.cloudflare.com/ips/>),
/// vendored in `temps_core::known_proxies` so the reachability checks that
/// refuse a Cloudflare address as an origin use the same list.
const BUILTIN_RANGES: &[&str] = temps_core::known_proxies::CLOUDFLARE_RANGES;

const CLOUDFLARE_IPS_URL: &str = "https://api.cloudflare.com/client/v4/ips";
const REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Retry sooner after a failed fetch so a transient outage doesn't leave the
/// list stale for a full day.
const RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Defensive ceiling on the Cloudflare IP-range response body. This endpoint
/// is hardcoded (not request-triggered) and the real response is ~20 CIDRs —
/// 1 MiB is generous headroom, not a tight fit. Enforced against actual
/// bytes read via a streaming count, not `Content-Length` alone, since that
/// header can be absent or lied about.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Process-wide trust store, following the `crawler_detector` global pattern.
/// Seeded with the builtin ranges; the refresher starts lazily on first
/// Cloudflare-peer sighting.
pub static CLOUDFLARE_TRUST: Lazy<CloudflareIpTrust> = Lazy::new(CloudflareIpTrust::new);

pub struct CloudflareIpTrust {
    ranges: Arc<ArcSwap<Vec<IpNetwork>>>,
    refresher_started: AtomicBool,
}

impl Default for CloudflareIpTrust {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudflareIpTrust {
    pub fn new() -> Self {
        let builtin: Vec<IpNetwork> = BUILTIN_RANGES
            .iter()
            .filter_map(|cidr| {
                cidr.parse()
                    .map_err(|e| warn!("builtin Cloudflare CIDR {cidr} failed to parse: {e}"))
                    .ok()
            })
            .collect();
        Self {
            ranges: Arc::new(ArcSwap::from_pointee(builtin)),
            refresher_started: AtomicBool::new(false),
        }
    }

    /// Whether `ip` is inside the currently known Cloudflare egress ranges.
    /// Lock-free snapshot read; linear scan over ~22 networks.
    pub fn is_cloudflare(&self, ip: IpAddr) -> bool {
        self.ranges.load().iter().any(|net| net.contains(ip))
    }

    /// Resolve the client IP for a connection: if the TCP peer is a verified
    /// Cloudflare address and it supplied a syntactically valid
    /// `CF-Connecting-IP`, that is the real client; otherwise the peer itself.
    ///
    /// The header value must parse as a bare `IpAddr` — anything else
    /// (ports, comma lists, garbage) falls back to the peer so no
    /// attacker-shaped string can reach logs or the `X-Forwarded-For` we set
    /// upstream.
    pub fn resolve_client_ip(&self, peer: IpAddr, cf_connecting_ip: Option<&str>) -> IpAddr {
        if !self.is_cloudflare(peer) {
            return peer;
        }
        // First confirmed Cloudflare-fronted connection: start keeping the
        // ranges fresh. Keyed on the peer, never on the header.
        self.ensure_refresher();
        match cf_connecting_ip.and_then(|v| v.trim().parse::<IpAddr>().ok()) {
            Some(client) => client,
            None => peer,
        }
    }

    /// Start the daily background refresh exactly once. No-op outside a tokio
    /// runtime (unit tests, tooling) — the builtin list still applies there.
    fn ensure_refresher(&self) {
        if self
            .refresher_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        info!("Cloudflare-fronted traffic detected; starting IP-range refresher");
        let ranges = Arc::clone(&self.ranges);
        handle.spawn(refresh_loop(ranges, CLOUDFLARE_IPS_URL));
    }
}

async fn refresh_loop(ranges: Arc<ArcSwap<Vec<IpNetwork>>>, url: &str) {
    let Ok(client) = temps_core::http_client::client_builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| warn!("Cloudflare IP refresher disabled (HTTP client init failed): {e}"))
    else {
        // Builtin/vendored ranges remain in effect.
        return;
    };
    loop {
        if let Err(blocked) = temps_core::outbound::permit(OutboundCall::CloudflareRanges) {
            debug!("{blocked}; keeping the last known Cloudflare ranges");
            tokio::time::sleep(RETRY_INTERVAL).await;
            continue;
        }
        let delay = match refresh_once(&client, &ranges, url).await {
            Ok(count) => {
                debug!("Cloudflare IP ranges refreshed: {count} networks");
                REFRESH_INTERVAL
            }
            Err(e) => {
                warn!("Cloudflare IP range refresh failed (keeping last known set): {e}");
                RETRY_INTERVAL
            }
        };
        tokio::time::sleep(delay).await;
    }
}

async fn refresh_once(
    client: &reqwest::Client,
    ranges: &ArcSwap<Vec<IpNetwork>>,
    url: &str,
) -> Result<usize, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("bad status: {e}"))?;
    let body_bytes = read_body_capped(response.bytes_stream(), MAX_RESPONSE_BYTES, url).await?;
    let body = String::from_utf8(body_bytes)
        .map_err(|e| format!("body from {url} was not valid UTF-8: {e}"))?;
    let parsed = parse_cloudflare_ips_response(&body)?;
    let count = parsed.len();
    ranges.store(Arc::new(parsed));
    Ok(count)
}

/// Buffer a byte stream up to `cap` bytes, erroring rather than truncating
/// once the cumulative size exceeds it. Enforced against actual bytes
/// received (not `Content-Length`, which can be absent or lied about) so a
/// misbehaving or malicious endpoint can't force unbounded buffering.
/// Extracted as a pure function over a generic stream so it is testable
/// without a real HTTP round trip.
async fn read_body_capped<E: std::fmt::Display>(
    mut stream: impl Stream<Item = Result<Bytes, E>> + Unpin,
    cap: usize,
    url: &str,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("body stream from {url} failed: {e}"))?;
        buf.extend_from_slice(&chunk);
        if buf.len() > cap {
            return Err(format!(
                "body from {url} exceeded {cap}-byte cap — refusing to buffer further"
            ));
        }
    }
    Ok(buf)
}

/// Parse the `/client/v4/ips` JSON body into networks. Errors (rather than
/// returning a partial set) if either address family is empty or anything
/// fails to parse — a truncated or reshaped response must never replace a
/// good trust set.
fn parse_cloudflare_ips_response(body: &str) -> Result<Vec<IpNetwork>, String> {
    #[derive(serde::Deserialize)]
    struct Response {
        success: bool,
        result: Option<ResponseResult>,
    }
    #[derive(serde::Deserialize)]
    struct ResponseResult {
        ipv4_cidrs: Vec<String>,
        ipv6_cidrs: Vec<String>,
    }

    let resp: Response = serde_json::from_str(body).map_err(|e| format!("invalid JSON: {e}"))?;
    if !resp.success {
        return Err("response marked success=false".to_string());
    }
    let result = resp.result.ok_or("response missing result")?;
    if result.ipv4_cidrs.is_empty() || result.ipv6_cidrs.is_empty() {
        return Err(format!(
            "suspiciously empty range list (v4: {}, v6: {})",
            result.ipv4_cidrs.len(),
            result.ipv6_cidrs.len()
        ));
    }
    result
        .ipv4_cidrs
        .iter()
        .chain(result.ipv6_cidrs.iter())
        .map(|cidr| {
            cidr.parse::<IpNetwork>()
                .map_err(|e| format!("CIDR {cidr} failed to parse: {e}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trust() -> CloudflareIpTrust {
        CloudflareIpTrust::new()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// A private server asks nobody and keeps the ranges it knows; the same
    /// refresher asks once the setting is off.
    #[tokio::test]
    async fn a_private_server_does_not_refresh_the_ranges() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]).await;
                let body = r#"{"success":true,"result":{"ipv4_cidrs":["203.0.113.0/24"],"ipv6_cidrs":["2001:db8::/32"]}}"#;
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        let known: IpNetwork = "198.51.100.0/24".parse().unwrap();
        let ranges = Arc::new(ArcSwap::from_pointee(vec![known]));

        let private = temps_core::outbound::testing::private_server(true);
        let waited = tokio::time::timeout(
            Duration::from_millis(500),
            refresh_loop(ranges.clone(), &url),
        )
        .await;
        assert!(
            waited.is_err(),
            "the refresher keeps waiting for the setting"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert_eq!(**ranges.load(), vec![known]);
        drop(private);

        let _open = temps_core::outbound::testing::private_server(false);
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                () = refresh_loop(ranges.clone(), &url) => {}
                () = async {
                    while **ranges.load() == vec![known] {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                } => {}
            }
        })
        .await
        .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(ranges.load().contains(&"203.0.113.0/24".parse().unwrap()));
    }

    /// Every vendored CIDR must parse — a typo in the builtin list would
    /// silently shrink the trust set.
    #[test]
    fn builtin_ranges_all_parse() {
        assert_eq!(trust().ranges.load().len(), BUILTIN_RANGES.len());
    }

    #[test]
    fn known_cloudflare_ips_match() {
        let t = trust();
        assert!(t.is_cloudflare(ip("104.16.1.1")));
        assert!(t.is_cloudflare(ip("172.64.0.1")));
        assert!(t.is_cloudflare(ip("2606:4700::1")));
        assert!(!t.is_cloudflare(ip("8.8.8.8")));
        assert!(!t.is_cloudflare(ip("127.0.0.1")));
        assert!(!t.is_cloudflare(ip("2001:db8::1")));
    }

    /// Non-Cloudflare peer → header ignored entirely (the spoofing case this
    /// module exists to prevent).
    #[test]
    fn untrusted_peer_ignores_header() {
        let t = trust();
        assert_eq!(
            t.resolve_client_ip(ip("203.0.113.5"), Some("1.2.3.4")),
            ip("203.0.113.5")
        );
    }

    /// Cloudflare peer with a valid header → the real client IP.
    #[test]
    fn cloudflare_peer_uses_header() {
        let t = trust();
        assert_eq!(
            t.resolve_client_ip(ip("104.16.1.1"), Some("198.51.100.7")),
            ip("198.51.100.7")
        );
        // IPv6 edge, IPv6 client
        assert_eq!(
            t.resolve_client_ip(ip("2606:4700::1"), Some("2001:db8::7")),
            ip("2001:db8::7")
        );
    }

    /// Cloudflare peer but malformed header → peer, never the raw string.
    #[test]
    fn cloudflare_peer_rejects_malformed_header() {
        let t = trust();
        let peer = ip("104.16.1.1");
        for bad in [
            "not-an-ip",
            "1.2.3.4, 5.6.7.8",
            "1.2.3.4:8080",
            "<script>alert(1)</script>",
            "",
        ] {
            assert_eq!(t.resolve_client_ip(peer, Some(bad)), peer, "input: {bad:?}");
        }
        assert_eq!(t.resolve_client_ip(peer, None), peer);
    }

    #[test]
    fn parses_cloudflare_ips_endpoint_shape() {
        let body = r#"{
            "result": {
                "ipv4_cidrs": ["173.245.48.0/20", "103.21.244.0/22"],
                "ipv6_cidrs": ["2400:cb00::/32"],
                "etag": "abc123"
            },
            "success": true,
            "errors": [],
            "messages": []
        }"#;
        let nets = parse_cloudflare_ips_response(body).unwrap();
        assert_eq!(nets.len(), 3);
    }

    /// A degenerate response must never replace the trust set.
    #[test]
    fn rejects_bad_refresh_payloads() {
        assert!(parse_cloudflare_ips_response("not json").is_err());
        assert!(parse_cloudflare_ips_response(r#"{"success": false, "result": null}"#).is_err());
        // Empty v6 family → rejected even though v4 is present.
        assert!(parse_cloudflare_ips_response(
            r#"{"success": true, "result": {"ipv4_cidrs": ["1.2.3.0/24"], "ipv6_cidrs": []}}"#
        )
        .is_err());
        assert!(parse_cloudflare_ips_response(
            r#"{"success": true, "result": {"ipv4_cidrs": ["bogus"], "ipv6_cidrs": ["2400:cb00::/32"]}}"#
        )
        .is_err());
    }

    // --- Response size cap tests ---

    /// A response body under the cap is buffered in full.
    #[tokio::test]
    async fn read_body_capped_accepts_body_under_cap() {
        let chunks: Vec<Result<Bytes, std::io::Error>> =
            vec![Ok(Bytes::from_static(b"{\"success\":true}"))];
        let stream = futures::stream::iter(chunks);
        let result = read_body_capped(stream, MAX_RESPONSE_BYTES, "https://example.test").await;
        assert_eq!(result.unwrap(), b"{\"success\":true}".to_vec());
    }

    /// A response whose cumulative size crosses the cap must be rejected
    /// outright — never silently truncated — so a misbehaving or malicious
    /// endpoint can't force unbounded buffering, and callers keep the last
    /// known-good trust set instead of installing a partial one.
    #[tokio::test]
    async fn read_body_capped_rejects_oversized_body_without_oom() {
        let cap = 1024usize;
        // Split an over-cap body across several chunks, as a real streamed
        // HTTP response would arrive, to prove the running-total check (not
        // just a single-chunk length check) is what triggers the rejection.
        let oversized_chunk = Bytes::from(vec![b'a'; cap]);
        let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(oversized_chunk.clone()),
            Ok(oversized_chunk.clone()),
            Ok(Bytes::from_static(b"tail")),
        ];
        let stream = futures::stream::iter(chunks);
        let result = read_body_capped(stream, cap, "https://example.test").await;
        assert!(result.is_err(), "oversized body must be rejected");
        assert!(result.unwrap_err().contains("exceeded"));
    }
}
