// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Upstream recursive forwarder.
//!
//! We are the first (and often only) nameserver visible inside app
//! containers, so the authoritative path in [`crate::authority`] alone
//! is not enough — anything outside `*.temps.local` (the public
//! Internet, package mirrors, third-party APIs) needs a real recursive
//! lookup. This module wraps `hickory_resolver::Resolver` to do that
//! lookup against the configured upstreams (by default the host's own
//! servers, then public ones) and re-emits the answers using the same
//! `MessageResponseBuilder` machinery the authoritative side uses, so
//! the original transaction ID, flags, and EDNS bits are preserved.
//!
//! Upstreams are asked strictly in order, as glibc reads `resolv.conf`: the
//! next one is asked only when the previous gave no answer. NXDOMAIN is an
//! answer. Only the host's servers know its private names (split DNS: a VPN,
//! a company zone), so a public resolver asked alongside them would answer
//! NXDOMAIN for a name that exists, and learn that private name.
//!
//! Failure modes (timeout, NXDOMAIN, REFUSED, network down) all reduce
//! to a single `ResponseCode` we hand back to the caller — we never
//! panic, never block the server task, and never leak `anyhow::Error`
//! into the wire format.
//!
//! TTL handling: each upstream's resolver keeps a small cache bounded by the
//! upstream TTL, so services that rely on short TTLs still fail over quickly.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use futures_util::FutureExt;
use hickory_proto::op::{Header, HeaderCounts, Metadata, ResponseCode};
use hickory_proto::rr::{Name, Record, RecordType};
use hickory_resolver::config::{NameServerConfig, ResolverConfig, ResolverOpts};
use hickory_resolver::lookup::Lookup;
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::net::{DnsError, NetError, NoRecords};
use hickory_resolver::Resolver;
use hickory_server::server::{Request, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::MessageResponseBuilder;
use tracing::{debug, trace, warn};

type TokioResolver = Resolver<TokioRuntimeProvider>;

/// How long one upstream server gets before the next one is asked. The budget
/// below leaves time for a third server after two that stay silent.
const UPSTREAM_SERVER_TIMEOUT: Duration = Duration::from_millis(800);

/// Timeouts in a row after which an upstream counts as silent.
const SILENT_AFTER: u32 = 3;

/// How long a silent upstream gets. It is still asked first, so a host server
/// that is back answers for its private names at once, but a dead one no
/// longer adds [`UPSTREAM_SERVER_TIMEOUT`] to every lookup.
const SILENT_SERVER_WAIT: Duration = Duration::from_millis(100);

/// Every this many lookups, a silent upstream gets the full wait again, so
/// one that is back but slower than [`SILENT_SERVER_WAIT`] is noticed.
const SILENT_FULL_WAIT_EVERY: u32 = 16;

/// The whole forwarded lookup, across every upstream. Docker's embedded DNS,
/// which sits in front of us in every container, waits about 4 s per
/// upstream before trying the next one in the container's list (the host's
/// own servers). Answering SERVFAIL well inside that window makes a slow or
/// unreachable upstream cost a container ~2 s once, instead of the 20 s+
/// stalls a 3 s x 2-attempt timeout stacked with glibc's retries produced.
pub const UPSTREAM_LOOKUP_BUDGET: Duration = Duration::from_millis(2_000);

/// Forwards queries that fall outside the internal `temps.local` zone
/// to the upstream pool. Construct once per agent process and share via
/// `Arc` — the underlying `Resolver` is itself cheap-to-clone and uses
/// connection pooling internally.
pub struct UpstreamResolver {
    /// One resolver per upstream, in the order they are asked. Not one pool
    /// of them all: a pool shares its deadline and its negative cache, so a
    /// silent first server would leave no time for the next, and a fallback's
    /// NXDOMAIN would outlive the outage that caused it.
    upstreams: Vec<Upstream>,
}

struct Upstream {
    addr: SocketAddr,
    /// A public server Temps added, not one the host names. A private server
    /// does not ask it.
    added_public: bool,
    resolver: TokioResolver,
    /// Lookups in a row that timed out. From [`SILENT_AFTER`] on, lookups
    /// started, so concurrent ones cannot all miss their turn for a full wait.
    timeouts: AtomicU32,
}

impl Upstream {
    async fn lookup(&self, qname: &Name, qtype: RecordType) -> Result<Lookup, NetError> {
        let mut lookup = std::pin::pin!(self.resolver.lookup(qname.clone(), qtype));
        // Answered from the cache: says nothing about the server.
        if let Some(cached) = lookup.as_mut().now_or_never() {
            return cached;
        }

        let silent = self.timeouts.load(Ordering::Relaxed) >= SILENT_AFTER;
        let wait = if !silent
            || self
                .timeouts
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(SILENT_FULL_WAIT_EVERY)
        {
            // The resolver's own per-server timeout applies.
            UPSTREAM_LOOKUP_BUDGET
        } else {
            SILENT_SERVER_WAIT
        };
        let result = tokio::time::timeout(wait, lookup)
            .await
            .unwrap_or(Err(NetError::Timeout));
        if !matches!(result, Err(NetError::Timeout)) {
            self.timeouts.store(0, Ordering::Relaxed);
        } else if !silent {
            self.timeouts.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}

/// Whether the public servers Temps added are to be left out now. Without the
/// `sync` feature there is no settings source, so they never are.
fn skip_added_public() -> bool {
    #[cfg(feature = "sync")]
    {
        temps_core::outbound::permit(temps_core::outbound::OutboundCall::PublicDnsFallback).is_err()
    }
    #[cfg(not(feature = "sync"))]
    {
        false
    }
}

impl UpstreamResolver {
    /// Build a resolver that asks `upstreams` in the given order. Returns
    /// `None` if the upstream list is empty (caller should treat this
    /// as "forwarding disabled" rather than as an error). While the private
    /// server setting is on, `added_public` are not asked.
    pub fn new(upstreams: &[SocketAddr], added_public: &[SocketAddr]) -> Option<Self> {
        if upstreams.is_empty() {
            return None;
        }

        let upstreams = upstreams
            .iter()
            .map(|addr| {
                Some(Upstream {
                    addr: *addr,
                    added_public: added_public.contains(addr),
                    resolver: single_server_resolver(*addr)?,
                    timeouts: AtomicU32::new(0),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { upstreams })
    }

    /// The upstreams to ask. The setting is read as each public one's turn
    /// comes, so it applies at once.
    fn allowed(&self) -> impl Iterator<Item = &Upstream> {
        self.upstreams
            .iter()
            .filter(|upstream| !(upstream.added_public && skip_added_public()))
    }

    /// The first answer, positive or negative, in upstream order. When no
    /// upstream answers, the last one's error.
    async fn lookup(&self, qname: &Name, qtype: RecordType) -> Result<Lookup, NetError> {
        let mut last_error = NetError::NoConnections;
        for upstream in self.allowed() {
            match upstream.lookup(qname, qtype).await {
                Ok(lookup) => return Ok(lookup),
                Err(error) if is_negative_answer(qname, qtype, &error) => return Err(error),
                Err(error) => {
                    debug!(upstream = %upstream.addr, qname = %qname, qtype = ?qtype, error = %error, "upstream gave no answer; asking the next one");
                    last_error = error;
                }
            }
        }
        Err(last_error)
    }

    /// Resolve `request` against the upstreams and write the
    /// answers back through `response_handle`. Returns `Ok(info)` on
    /// successful (or successfully-NXDOMAIN'd) responses, `Err(info)`
    /// with a stub `ResponseInfo` on transport failure so the caller
    /// can decide whether to fall through to a local error reply.
    pub async fn forward<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
    ) -> Result<ResponseInfo, ResponseInfo> {
        let info = match request.request_info() {
            Ok(i) => i,
            Err(e) => {
                warn!(error = %e, "upstream forwarder: malformed request");
                return Err(error_info(request, ResponseCode::FormErr));
            }
        };

        let qname: Name = info.query.name().into();
        let qtype = info.query.query_type();

        let lookup_result =
            tokio::time::timeout(UPSTREAM_LOOKUP_BUDGET, self.lookup(&qname, qtype)).await;

        let (records, response_code) = match lookup_result {
            Err(_elapsed) => {
                // Out of budget: SERVFAIL now, so Docker's embedded DNS
                // moves on to the host's own server listed after us instead
                // of waiting out its own per-server timeout.
                warn!(
                    qname = %qname,
                    qtype = ?qtype,
                    budget_ms = UPSTREAM_LOOKUP_BUDGET.as_millis() as u64,
                    "upstream lookup exceeded its budget; answering SERVFAIL"
                );
                (Vec::new(), ResponseCode::ServFail)
            }
            Ok(lookup_result) => match lookup_result {
                Ok(lookup) => {
                    let recs: Vec<Record> = lookup.answers().to_vec();
                    trace!(qname = %qname, qtype = ?qtype, answers = recs.len(), "upstream answer");
                    (recs, ResponseCode::NoError)
                }
                Err(e) => {
                    // hickory-resolver reports both NODATA (the name exists but
                    // has no record of *this* type) and NXDOMAIN (the name does
                    // not exist at all) as the same `NoRecordsFound` error. The
                    // true distinction lives in `NoRecords.response_code`, and it
                    // is load-bearing: glibc and busybox `getaddrinfo` treat an
                    // NXDOMAIN on *either* the A or the AAAA query as "host does
                    // not exist" and abandon the whole lookup. So an AAAA query
                    // for an IPv4-only host (e.g. `api.github.com`) that we answer
                    // with NXDOMAIN instead of NODATA silently breaks every
                    // outbound connection to that host — the good A answer is
                    // thrown away. We therefore forward the real response code and
                    // reserve SERVFAIL for genuine transport failures (timeout,
                    // refused, malformed) so the client retries another server.
                    if refused_single_label_address(&qname, qtype, &e) {
                        // A bare name such as `db` that no search domain
                        // completed, asked of a host stub that will not
                        // resolve single-label names over unicast DNS.
                        debug!(
                            qname = %qname,
                            qtype = ?qtype,
                            "upstream refused a single-label name (the host's resolver, \
                             e.g. systemd-resolved, does not resolve those); answering NXDOMAIN"
                        );
                        (Vec::new(), ResponseCode::NXDomain)
                    } else {
                        let code = upstream_error_response_code(&e);
                        if self.allowed().next().is_none() {
                            debug!(
                                qname = %qname,
                                "private server whose host names no DNS server; answering SERVFAIL"
                            );
                        } else if code == ResponseCode::ServFail {
                            warn!(qname = %qname, qtype = ?qtype, error = %e, "upstream lookup failed");
                        } else {
                            trace!(qname = %qname, qtype = ?qtype, ?code, "upstream negative answer");
                        }
                        (Vec::new(), code)
                    }
                }
            },
        };

        // Hickory's `lookup` already returns the answer set the
        // upstream produced for this `(qname, qtype)`, including any
        // CNAME chain it walked. We don't need to refilter here — the
        // wire-format match is already correct, and second-guessing it
        // by RData variant would silently drop record types we just
        // haven't enumerated yet (HTTPS/SVCB/CAA/…).
        let answers: Vec<&Record> = records.iter().collect();

        let mut metadata = Metadata::response_from_request(info.metadata);
        metadata.response_code = response_code;
        // We are *not* authoritative for the forwarded zone.
        metadata.authoritative = false;
        metadata.recursion_available = true;

        let builder = MessageResponseBuilder::from_message_request(request);
        let resp = builder.build(
            metadata,
            answers.iter().copied(),
            std::iter::empty::<&Record>(),
            std::iter::empty::<&Record>(),
            std::iter::empty::<&Record>(),
        );

        match response_handle.send_response(resp).await {
            Ok(info) => Ok(info),
            Err(e) => {
                warn!(error = %e, "failed to send forwarded DNS response");
                Err(error_info(request, ResponseCode::ServFail))
            }
        }
    }
}

fn single_server_resolver(addr: SocketAddr) -> Option<TokioResolver> {
    // `NameServerConfig::udp_and_tcp` bundles both a UDP and a TCP
    // connection for one server — TCP is the fallback for responses
    // too large for UDP (some TXT / DNSSEC answers). The standard
    // DNS port (53) is used unless the address names another.
    let mut server = NameServerConfig::udp_and_tcp(addr.ip());
    for connection in &mut server.connections {
        connection.port = addr.port();
    }
    let mut config = ResolverConfig::default();
    config.add_name_server(server);

    let mut opts = ResolverOpts::default();
    // Short per-server timeout, and no second attempt at a server that used
    // it up: the next upstream needs the rest of the budget. A lost UDP
    // packet is usually resent within the timeout, but not after a run of
    // negative answers, each of which makes Hickory resend later.
    opts.timeout = UPSTREAM_SERVER_TIMEOUT;
    opts.attempts = 0;
    // Modest cache so we don't hammer upstreams during burst
    // traffic from a freshly-booted pod. 512 entries ≈ a few KB.
    opts.cache_size = 512;
    opts.edns0 = true;
    opts.try_tcp_on_error = true;

    Resolver::builder_with_config(config, TokioRuntimeProvider::default())
        .with_options(opts)
        .build()
        .ok()
}

fn error_info(request: &Request, code: ResponseCode) -> ResponseInfo {
    // `Request` derefs to `Metadata`; `ResponseInfo` is built from a `Header`.
    let mut metadata = Metadata::response_from_request(&request.metadata);
    metadata.response_code = code;
    Header {
        metadata,
        counts: HeaderCounts::default(),
    }
    .into()
}

/// Map an upstream lookup error to the DNS `ResponseCode` we return to the
/// client.
///
/// `hickory-resolver` collapses NODATA and NXDOMAIN into a single
/// [`DnsError::NoRecordsFound`] error; the real status is carried in
/// `NoRecords.response_code` (`NoError` for NODATA, `NXDomain` for a genuine
/// non-existent name). Returning NXDOMAIN for a NODATA makes `getaddrinfo`
/// abandon the entire hostname — including a valid A answer it would
/// otherwise have used — so we forward the true code. Anything that is not a
/// negative DNS answer (transport failure, malformed response, referral) becomes
/// SERVFAIL so the stub resolver retries against another server.
fn upstream_error_response_code(error: &NetError) -> ResponseCode {
    match error {
        NetError::Dns(DnsError::NoRecordsFound(no_records)) if !is_referral(no_records) => {
            no_records.response_code
        }
        _ => ResponseCode::ServFail,
    }
}

/// Whether `error` is an upstream's answer that there is no such record, so
/// no other upstream is asked. Everything else is no answer: a timeout,
/// SERVFAIL, or how a server that only serves its own zones turns down other
/// names, with REFUSED or a referral (NOERROR, name servers and no SOA).
fn is_negative_answer(qname: &Name, qtype: RecordType, error: &NetError) -> bool {
    matches!(error, NetError::Dns(DnsError::NoRecordsFound(no_records)) if !is_referral(no_records))
        || refused_single_label_address(qname, qtype, error)
}

fn is_referral(no_records: &NoRecords) -> bool {
    no_records.response_code != ResponseCode::NXDomain
        && no_records.soa.is_none()
        && no_records.ns.is_some()
}

/// Whether `error` is an upstream REFUSED for an A/AAAA lookup of a
/// single-label name (`db.`, `my-service.`).
///
/// The forwarder's first upstream is the host's own resolver, on most Linux
/// hosts the systemd-resolved stub at `127.0.0.53`. With its default
/// `ResolveUnicastSingleLabel=no` it answers exactly these queries REFUSED,
/// where a public resolver answers NXDOMAIN (no such top-level domain).
/// Neither can ever resolve the name, so the forwarder answers NXDOMAIN: a
/// bare name that no search domain completed is an ordinary miss (an app
/// probing for a peer, a typo), not an upstream failure worth SERVFAIL, a
/// client retry and a warning. A REFUSED for any other name still means the
/// upstream will not serve this resolver: the next one is asked, and it stays
/// SERVFAIL when none answers.
fn refused_single_label_address(qname: &Name, qtype: RecordType, error: &NetError) -> bool {
    matches!(qtype, RecordType::A | RecordType::AAAA)
        && qname.num_labels() == 1
        && matches!(
            error,
            NetError::Dns(DnsError::ResponseCode(ResponseCode::Refused))
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::op::Message;
    use hickory_proto::rr::{
        rdata::{A, NS},
        RData,
    };
    use std::net::Ipv4Addr;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tokio::net::UdpSocket;

    #[test]
    fn empty_upstream_returns_none() {
        assert!(UpstreamResolver::new(&[], &[]).is_none());
    }

    #[test]
    fn single_upstream_constructs() {
        let upstream = UpstreamResolver::new(&["1.1.1.1:53".parse().unwrap()], &[]);
        assert!(upstream.is_some());
    }

    /// Without `sync` there is no settings source: nothing is left out.
    #[cfg(not(feature = "sync"))]
    #[test]
    fn without_a_settings_source_every_server_is_asked() {
        let public: SocketAddr = "1.1.1.1:53".parse().unwrap();
        let only_public = UpstreamResolver::new(&[public], &[public]).unwrap();
        assert_eq!(only_public.allowed().count(), 1);
    }

    #[cfg(feature = "sync")]
    #[tokio::test]
    async fn a_private_server_asks_only_the_hosts_own_servers() {
        let failing = Fake::Code(ResponseCode::ServFail);
        let (host, host_queries) = fake_upstream(failing, Duration::ZERO).await;
        let (public, public_queries) = fake_upstream(Fake::Has(PUBLIC_IP), Duration::ZERO).await;
        let both = UpstreamResolver::new(&[host, public], &[public]).unwrap();
        let only_public = UpstreamResolver::new(&[public], &[public]).unwrap();
        let name = Name::from_ascii("api.example.com.").unwrap();
        {
            let _private = temps_core::outbound::testing::private_server(true);
            for resolver in [&both, &only_public] {
                let error = resolver.lookup(&name, RecordType::A).await.unwrap_err();
                assert_eq!(upstream_error_response_code(&error), ResponseCode::ServFail);
            }
            assert!(host_queries.load(Ordering::SeqCst) > 0);
            assert_eq!(public_queries.load(Ordering::SeqCst), 0);
        }
        let _open = temps_core::outbound::testing::private_server(false);
        for resolver in [&both, &only_public] {
            assert!(resolver.lookup(&name, RecordType::A).await.is_ok());
        }
    }

    #[test]
    fn nodata_keeps_noerror_and_nxdomain_passes_through() {
        use hickory_proto::op::Query;

        // NODATA — name exists, just no record of this type (the AAAA-on-an
        // A-only-host case). MUST stay NoError; NXDOMAIN here would make
        // getaddrinfo drop the name and break the connection.
        let nodata = NetError::Dns(DnsError::NoRecordsFound(NoRecords::new(
            Query::new(),
            ResponseCode::NoError,
        )));
        assert_eq!(
            upstream_error_response_code(&nodata),
            ResponseCode::NoError,
            "NODATA must be reported as NoError, never NXDOMAIN"
        );

        // A genuine non-existent name is forwarded as NXDOMAIN unchanged.
        let nxdomain = NetError::Dns(DnsError::NoRecordsFound(NoRecords::new(
            Query::new(),
            ResponseCode::NXDomain,
        )));
        assert_eq!(
            upstream_error_response_code(&nxdomain),
            ResponseCode::NXDomain
        );

        // Non-DNS failures (here: the "resource too busy" transport signal)
        // fall back to SERVFAIL so the stub resolver retries.
        assert_eq!(
            upstream_error_response_code(&NetError::Busy),
            ResponseCode::ServFail
        );
    }

    #[test]
    fn a_refused_single_label_address_lookup_is_an_ordinary_miss() {
        let refused = NetError::Dns(DnsError::ResponseCode(ResponseCode::Refused));
        let bare = Name::from_ascii("dns-a.").unwrap();

        // What systemd-resolved answers for a bare name: not a failure.
        for qtype in [RecordType::A, RecordType::AAAA] {
            assert!(
                refused_single_label_address(&bare, qtype, &refused),
                "{qtype}"
            );
        }

        // A REFUSED for a qualified name means the upstream will not serve
        // us: still a failure, still a warning.
        let qualified = Name::from_ascii("api.example.com.").unwrap();
        assert!(!refused_single_label_address(
            &qualified,
            RecordType::A,
            &refused
        ));
        // systemd-resolved only refuses address lookups of bare names.
        assert!(!refused_single_label_address(
            &bare,
            RecordType::TXT,
            &refused
        ));
        // Other errors for a bare name keep their own mapping.
        let servfail = NetError::Dns(DnsError::ResponseCode(ResponseCode::ServFail));
        assert!(!refused_single_label_address(
            &bare,
            RecordType::A,
            &servfail
        ));
        assert!(!refused_single_label_address(
            &bare,
            RecordType::A,
            &NetError::Busy
        ));
        // The root itself has no labels.
        assert!(!refused_single_label_address(
            &Name::root(),
            RecordType::A,
            &refused
        ));
    }

    /// What a fake upstream does with every query.
    #[derive(Clone, Copy, Debug)]
    enum Fake {
        /// Answers with this address.
        Has(Ipv4Addr),
        /// Answers with no record and this code.
        Code(ResponseCode),
        /// Answers with no record, this code and another zone's name server.
        NameServer(ResponseCode),
        Silent,
    }

    const HOST_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
    const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);

    /// A DNS server on loopback that replies after `delay` and counts the
    /// queries it received.
    async fn fake_upstream(behaviour: Fake, delay: Duration) -> (SocketAddr, Arc<AtomicUsize>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let address = socket.local_addr().unwrap();
        let queries = Arc::new(AtomicUsize::new(0));
        let counter = queries.clone();
        tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            while let Ok((received, peer)) = socket.recv_from(&mut buffer).await {
                counter.fetch_add(1, Ordering::SeqCst);
                let query = Message::from_vec(&buffer[..received]).unwrap();
                let name = query.queries[0].name().clone();
                let mut response = query.into_response();
                match behaviour {
                    Fake::Has(ip) => {
                        response.add_answer(Record::from_rdata(name, 60, RData::A(A(ip))));
                    }
                    Fake::Code(code) => response.metadata.response_code = code,
                    Fake::NameServer(code) => {
                        response.metadata.response_code = code;
                        let ns = Name::from_ascii("ns.example.").unwrap();
                        response.add_authority(Record::from_rdata(
                            Name::root(),
                            60,
                            RData::NS(NS(ns)),
                        ));
                    }
                    Fake::Silent => continue,
                }
                let socket = socket.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = socket.send_to(&response.to_vec().unwrap(), peer).await;
                });
            }
        });
        (address, queries)
    }

    /// Look `name` up through a slow host server followed by three instant
    /// public ones. Returns the address or the response code sent to the
    /// client, and how many queries reached a public server.
    async fn ask_host_then_public(
        name: &str,
        host: Fake,
        public: Fake,
    ) -> (Result<Ipv4Addr, ResponseCode>, usize) {
        let (address, _) = fake_upstream(host, Duration::from_millis(30)).await;
        let mut upstreams = vec![address];
        let mut public_queries = Vec::new();
        for _ in 0..3 {
            let (address, queries) = fake_upstream(public, Duration::ZERO).await;
            upstreams.push(address);
            public_queries.push(queries);
        }

        let resolver = UpstreamResolver::new(&upstreams, &[]).unwrap();
        let name = Name::from_ascii(name).unwrap();
        let result = tokio::time::timeout(
            UPSTREAM_LOOKUP_BUDGET,
            resolver.lookup(&name, RecordType::A),
        )
        .await
        .expect("the lookup stays within its budget");
        let result = match result {
            Ok(lookup) => match lookup.answers()[0].data {
                RData::A(A(ip)) => Ok(ip),
                ref other => panic!("unexpected record {other:?}"),
            },
            Err(error) => Err(upstream_error_response_code(&error)),
        };
        let asked = public_queries
            .iter()
            .map(|queries| queries.load(Ordering::SeqCst))
            .sum();
        (result, asked)
    }

    #[tokio::test]
    async fn a_faster_public_nxdomain_never_hides_a_name_the_host_resolves() {
        let (result, public_queries) = ask_host_then_public(
            "db.private.example.",
            Fake::Has(HOST_IP),
            Fake::Code(ResponseCode::NXDomain),
        )
        .await;
        assert_eq!(result, Ok(HOST_IP));
        assert_eq!(public_queries, 0, "the private name left the host");
    }

    #[tokio::test]
    async fn a_negative_answer_from_the_host_is_final() {
        for (host, code) in [
            (Fake::Code(ResponseCode::NXDomain), ResponseCode::NXDomain),
            (Fake::Code(ResponseCode::NoError), ResponseCode::NoError),
            (
                Fake::NameServer(ResponseCode::NXDomain),
                ResponseCode::NXDomain,
            ),
        ] {
            let (result, public_queries) =
                ask_host_then_public("gone.private.example.", host, Fake::Has(PUBLIC_IP)).await;
            assert_eq!(result, Err(code), "{host:?}");
            assert_eq!(public_queries, 0, "{host:?}");
        }
    }

    #[tokio::test]
    async fn the_next_upstream_is_asked_when_the_host_gives_no_answer() {
        for host in [
            Fake::Silent,
            Fake::Code(ResponseCode::ServFail),
            // An internal server that only serves its own zones.
            Fake::Code(ResponseCode::Refused),
            Fake::NameServer(ResponseCode::NoError),
        ] {
            let (result, _) =
                ask_host_then_public("api.example.com.", host, Fake::Has(PUBLIC_IP)).await;
            assert_eq!(result, Ok(PUBLIC_IP), "{host:?}");
        }
    }

    #[tokio::test]
    async fn a_refused_single_label_name_is_not_passed_on() {
        let (_, public_queries) = ask_host_then_public(
            "db.",
            Fake::Code(ResponseCode::Refused),
            Fake::Has(PUBLIC_IP),
        )
        .await;
        assert_eq!(public_queries, 0);
    }

    #[tokio::test]
    async fn no_answer_from_any_upstream_is_servfail() {
        for failing in [
            Fake::Code(ResponseCode::ServFail),
            Fake::NameServer(ResponseCode::NoError),
        ] {
            let (result, public_queries) =
                ask_host_then_public("api.example.com.", failing, failing).await;
            assert_eq!(result, Err(ResponseCode::ServFail), "{failing:?}");
            assert!(public_queries >= 3, "every upstream is asked");
        }
    }

    #[tokio::test]
    async fn a_dead_server_stops_slowing_every_lookup() {
        let (dead, _) = fake_upstream(Fake::Silent, Duration::ZERO).await;
        let (public, _) = fake_upstream(Fake::Has(PUBLIC_IP), Duration::ZERO).await;
        let resolver = UpstreamResolver::new(&[dead, public], &[]).unwrap();
        let name = Name::from_ascii("api.example.com.").unwrap();
        let timeouts = &resolver.upstreams[0].timeouts;
        timeouts.store(SILENT_AFTER - 1, Ordering::Relaxed);

        // The timeout that makes it count as silent, then a lookup that no
        // longer waits for it in full.
        assert!(resolver.lookup(&name, RecordType::A).await.is_ok());
        assert_eq!(timeouts.load(Ordering::Relaxed), SILENT_AFTER);
        let started = std::time::Instant::now();
        assert!(resolver.lookup(&name, RecordType::A).await.is_ok());
        assert!(started.elapsed() < UPSTREAM_SERVER_TIMEOUT);
    }

    #[tokio::test]
    async fn a_silent_server_that_is_back_answers_before_the_public_ones() {
        let (host, _) = fake_upstream(Fake::Has(HOST_IP), Duration::ZERO).await;
        let (public, public_queries) =
            fake_upstream(Fake::Code(ResponseCode::NXDomain), Duration::ZERO).await;
        let resolver = UpstreamResolver::new(&[host, public], &[]).unwrap();
        let timeouts = &resolver.upstreams[0].timeouts;
        timeouts.store(SILENT_AFTER, Ordering::Relaxed);

        let name = Name::from_ascii("db.private.example.").unwrap();
        assert!(resolver.lookup(&name, RecordType::A).await.is_ok());
        assert_eq!(public_queries.load(Ordering::SeqCst), 0);
        assert_eq!(timeouts.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_silent_server_that_is_back_but_slow_is_used_again() {
        let (host, _) = fake_upstream(Fake::Has(HOST_IP), SILENT_SERVER_WAIT * 2).await;
        let (public, _) = fake_upstream(Fake::Code(ResponseCode::NXDomain), Duration::ZERO).await;
        let resolver = UpstreamResolver::new(&[host, public], &[]).unwrap();
        resolver.upstreams[0]
            .timeouts
            .store(SILENT_AFTER, Ordering::Relaxed);

        // In pairs, as clients ask for A and AAAA together.
        for pair in 0..SILENT_FULL_WAIT_EVERY {
            let a = Name::from_ascii(format!("a{pair}.private.example.")).unwrap();
            let b = Name::from_ascii(format!("b{pair}.private.example.")).unwrap();
            let (a, b) = tokio::join!(
                resolver.lookup(&a, RecordType::A),
                resolver.lookup(&b, RecordType::A)
            );
            if a.is_ok() || b.is_ok() {
                return;
            }
        }
        panic!("the host server is never used again");
    }

    #[tokio::test]
    async fn a_cached_answer_does_not_make_a_dead_server_look_alive() {
        let (host, _) = fake_upstream(Fake::Has(HOST_IP), Duration::ZERO).await;
        let resolver = UpstreamResolver::new(&[host], &[]).unwrap();
        let name = Name::from_ascii("api.example.com.").unwrap();
        assert!(resolver.lookup(&name, RecordType::A).await.is_ok());

        let timeouts = &resolver.upstreams[0].timeouts;
        timeouts.store(SILENT_AFTER, Ordering::Relaxed);
        assert!(resolver.lookup(&name, RecordType::A).await.is_ok());
        assert_eq!(timeouts.load(Ordering::Relaxed), SILENT_AFTER);
    }
}
