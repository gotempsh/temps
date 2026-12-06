// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The forwarding worker: decrypts each DSN's target, rewrites the envelope
//! header and sends it, a few at a time. Runs in the background only.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use chrono::Utc;
use tokio::sync::{mpsc, Mutex, Semaphore};
use url::Url;

use super::{parse_forward_dsn, rewrite_envelope_dsn, ForwardJob, ForwardTarget, FORWARDED_HEADER};

/// Envelopes being sent at once.
pub const FORWARD_CONCURRENCY: usize = 4;
/// Longest one send may take.
pub const FORWARD_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a decrypted, checked target is reused before it is checked
/// again (its domain re-resolved).
const TARGET_TTL: Duration = Duration::from_secs(300);

/// Sends one envelope to a target.
#[async_trait::async_trait]
pub trait ForwardTransport: Send + Sync {
    /// Check that the target may be reached (its host resolves to public
    /// addresses only), for an early, readable error. Called when a target
    /// is first used and every [`TARGET_TTL`] after; the production
    /// transport checks the addresses again on every connection.
    async fn check_target(&self, target: &ForwardTarget) -> Result<(), String>;
    /// POST the envelope; `Ok` with the status the target answered.
    async fn send(&self, url: &Url, auth: &str, body: Bytes) -> Result<u16, String>;
}

/// Resolves a host name to socket addresses.
type Lookup = Arc<
    dyn Fn(
            String,
        )
            -> futures::future::BoxFuture<'static, std::io::Result<Vec<std::net::SocketAddr>>>
        + Send
        + Sync,
>;

/// Resolver used for every connection the forwarder opens: each address the
/// target's host resolves to must be public (or in a network the operator
/// trusted), checked at connect time. Checking the host once and letting the
/// HTTP client resolve it again would let a domain answer a public address
/// for the check and a metadata or loopback address for the send.
struct PublicOnlyResolver {
    lookup: Lookup,
    allowed: fn(std::net::IpAddr) -> bool,
}

impl PublicOnlyResolver {
    fn system() -> Self {
        Self {
            lookup: Arc::new(|host: String| {
                Box::pin(async move {
                    tokio::net::lookup_host((host.as_str(), 0))
                        .await
                        .map(|addresses| addresses.collect())
                })
            }),
            allowed: |ip| temps_core::url_validation::validate_outbound_ip(ip).is_ok(),
        }
    }
}

/// Refused because the target's host resolved to an address the forwarder
/// may not reach.
#[derive(Debug, thiserror::Error)]
#[error("{host} resolves to {address}, which forwarding may not reach")]
struct BlockedForwardAddress {
    host: String,
    address: std::net::IpAddr,
}

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let lookup = self.lookup.clone();
        let allowed = self.allowed;
        Box::pin(async move {
            let addresses = lookup(host.clone())
                .await
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })?;
            if addresses.is_empty() {
                return Err(format!("{host} resolved to no addresses").into());
            }
            // One disallowed address refuses the whole answer, so the client
            // never falls back to it.
            if let Some(blocked) = addresses.iter().find(|address| !allowed(address.ip())) {
                return Err(Box::new(BlockedForwardAddress {
                    host,
                    address: blocked.ip(),
                })
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: reqwest::dns::Addrs = Box::new(addresses.into_iter());
            Ok(addrs)
        })
    }
}

/// The transport used in production: `reqwest`, with a timeout, no
/// redirects, and every resolved address of the target checked when the
/// connection is opened.
pub struct ReqwestForwardTransport {
    client: reqwest::Client,
}

impl ReqwestForwardTransport {
    pub fn new() -> Result<Self, String> {
        Self::with_resolver(PublicOnlyResolver::system())
    }

    fn with_resolver(resolver: PublicOnlyResolver) -> Result<Self, String> {
        let client = temps_core::http_client::client_builder()
            .timeout(FORWARD_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(resolver))
            // Through a proxy the proxy resolves the target, out of reach of
            // the resolver's check; connect directly.
            .no_proxy()
            .user_agent("temps-forwarder/1.0")
            .build()
            .map_err(|error| format!("building the forwarding HTTP client failed: {error}"))?;
        Ok(Self { client })
    }
}

#[async_trait::async_trait]
impl ForwardTransport for ReqwestForwardTransport {
    async fn check_target(&self, target: &ForwardTarget) -> Result<(), String> {
        if let Some(url::Host::Domain(domain)) = target.envelope_url.host() {
            temps_core::url_validation::validate_domain_async(domain)
                .await
                .map_err(|error| format!("{domain} is not allowed: {error}"))?;
        }
        Ok(())
    }

    async fn send(&self, url: &Url, auth: &str, body: Bytes) -> Result<u16, String> {
        let response = self
            .client
            .post(url.clone())
            .header("content-type", "application/x-sentry-envelope")
            .header("x-sentry-auth", auth)
            .header(FORWARDED_HEADER, "1")
            .body(body)
            .send()
            .await
            .map_err(|error| {
                // The resolver's refusal sits in the source chain; say it
                // rather than a bare "error sending request".
                let mut detail = error.to_string();
                let mut source = std::error::Error::source(&error);
                while let Some(cause) = source {
                    detail = format!("{detail}: {cause}");
                    source = cause.source();
                }
                format!(
                    "sending to {} failed: {detail}",
                    url.host_str().unwrap_or("")
                )
            })?;
        Ok(response.status().as_u16())
    }
}

/// A target ready to send to.
struct CachedTarget {
    ciphertext: Arc<str>,
    target: ForwardTarget,
    checked_at: Instant,
}

/// Drains the forwarding queue.
pub struct ForwardWorker {
    rx: mpsc::Receiver<ForwardJob>,
    inflight: Arc<AtomicUsize>,
    encryption: Arc<temps_core::EncryptionService>,
    transport: Arc<dyn ForwardTransport>,
    targets: Arc<Mutex<HashMap<i32, CachedTarget>>>,
}

impl ForwardWorker {
    pub fn new(
        rx: mpsc::Receiver<ForwardJob>,
        inflight: Arc<AtomicUsize>,
        encryption: Arc<temps_core::EncryptionService>,
        transport: Arc<dyn ForwardTransport>,
    ) -> Self {
        Self {
            rx,
            inflight,
            encryption,
            transport,
            targets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Run until the forwarder is dropped.
    pub async fn run(mut self) {
        let permits = Arc::new(Semaphore::new(FORWARD_CONCURRENCY));
        while let Some(job) = self.rx.recv().await {
            let Ok(permit) = permits.clone().acquire_owned().await else {
                break;
            };
            let context = Arc::new(WorkerContext {
                inflight: self.inflight.clone(),
                encryption: self.encryption.clone(),
                transport: self.transport.clone(),
                targets: self.targets.clone(),
            });
            tokio::spawn(async move {
                context.forward(job).await;
                drop(permit);
            });
        }
    }

    /// Forward everything queued now, one at a time; for tests.
    #[cfg(test)]
    pub(crate) async fn drain(&mut self) -> usize {
        let context = WorkerContext {
            inflight: self.inflight.clone(),
            encryption: self.encryption.clone(),
            transport: self.transport.clone(),
            targets: self.targets.clone(),
        };
        let mut handled = 0;
        while let Ok(job) = self.rx.try_recv() {
            context.forward(job).await;
            handled += 1;
        }
        handled
    }
}

struct WorkerContext {
    inflight: Arc<AtomicUsize>,
    encryption: Arc<temps_core::EncryptionService>,
    transport: Arc<dyn ForwardTransport>,
    targets: Arc<Mutex<HashMap<i32, CachedTarget>>>,
}

impl WorkerContext {
    async fn forward(&self, job: ForwardJob) {
        let size = job.body.len();
        let outcome = self.send(&job).await;
        self.inflight.fetch_sub(size, Ordering::AcqRel);
        match outcome {
            Ok(()) => job.stats.record_success(Utc::now()),
            Err(error) => {
                tracing::warn!(dsn_id = job.dsn_id, %error, "Forwarding an envelope failed");
                job.stats.record_failure(Utc::now(), error);
            }
        }
    }

    async fn target(&self, job: &ForwardJob) -> Result<ForwardTarget, String> {
        {
            let targets = self.targets.lock().await;
            if let Some(cached) = targets.get(&job.dsn_id) {
                if cached.ciphertext == job.encrypted_target
                    && cached.checked_at.elapsed() < TARGET_TTL
                {
                    return Ok(cached.target.clone());
                }
            }
        }
        let dsn = self
            .encryption
            .decrypt_string(&job.encrypted_target)
            .map_err(|error| format!("the stored forward DSN cannot be decrypted: {error}"))?;
        let target = parse_forward_dsn(&dsn).map_err(|error| error.to_string())?;
        self.transport.check_target(&target).await?;
        self.targets.lock().await.insert(
            job.dsn_id,
            CachedTarget {
                ciphertext: job.encrypted_target.clone(),
                target: target.clone(),
                checked_at: Instant::now(),
            },
        );
        Ok(target)
    }

    async fn send(&self, job: &ForwardJob) -> Result<(), String> {
        let target = self.target(job).await?;
        let body =
            rewrite_envelope_dsn(&job.body, &target.dsn).map_err(|error| error.to_string())?;
        let status = self
            .transport
            .send(&target.envelope_url, &target.auth_header(), body)
            .await?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("{} answered HTTP {status}", target.host))
        }
    }
}

#[cfg(test)]
mod resolver_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::AtomicBool;

    /// A transport whose resolver answers `address` for every host, as a
    /// rebinding domain does at connect time.
    fn transport_resolving_to(
        address: SocketAddr,
        allowed: fn(IpAddr) -> bool,
    ) -> ReqwestForwardTransport {
        ReqwestForwardTransport::with_resolver(PublicOnlyResolver {
            lookup: Arc::new(move |_host| Box::pin(async move { Ok(vec![address]) })),
            allowed,
        })
        .expect("client builds")
    }

    /// A local listener that records whether anything connected.
    async fn listener() -> (SocketAddr, Arc<AtomicBool>) {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        let connected = Arc::new(AtomicBool::new(false));
        let flag = connected.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                flag.store(true, Ordering::SeqCst);
                use tokio::io::AsyncWriteExt;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });
        (address, connected)
    }

    #[tokio::test]
    async fn a_host_that_resolves_to_a_private_address_is_refused_at_connect_time() {
        let (address, connected) = listener().await;
        // The production predicate: loopback is never allowed.
        let transport = transport_resolving_to(address, |ip| {
            temps_core::url_validation::validate_outbound_ip(ip).is_ok()
        });
        let url = Url::parse(&format!(
            "http://rebind.example.test:{}/api/1/envelope/",
            address.port()
        ))
        .expect("url");
        let error = transport
            .send(&url, "Sentry sentry_key=abc", Bytes::from_static(b"{}"))
            .await
            .expect_err("a loopback answer must be refused");
        assert!(error.contains("which forwarding may not reach"), "{error}");
        assert!(
            !connected.load(Ordering::SeqCst),
            "nothing may reach the private address"
        );
    }

    #[tokio::test]
    async fn the_checked_answer_is_the_one_connected_to() {
        // Same setup with loopback allowed: the request reaches the listener,
        // so the resolver above is the one the client connects through.
        let (address, connected) = listener().await;
        let transport = transport_resolving_to(address, |_| true);
        let url = Url::parse(&format!(
            "http://rebind.example.test:{}/api/1/envelope/",
            address.port()
        ))
        .expect("url");
        let status = transport
            .send(&url, "Sentry sentry_key=abc", Bytes::from_static(b"{}"))
            .await
            .expect("allowed address is reached");
        assert_eq!(status, 200);
        assert!(connected.load(Ordering::SeqCst));
    }

    #[test]
    fn a_metadata_address_is_not_allowed() {
        let allowed = PublicOnlyResolver::system().allowed;
        assert!(!allowed(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(!allowed(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(allowed(IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14))));
    }
}
