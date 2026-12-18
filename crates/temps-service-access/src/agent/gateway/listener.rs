// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The public agent proxy listener (ADR-132).
//!
//! It accepts TLS with a certificate made for this process, which
//! `temps vault run` pins (it receives it with each session). Per connection
//! it reads the first request head, at most [`MAX_HEAD_BYTES`] within
//! [`HEAD_DEADLINE`], and requires a `CONNECT` with
//! `Proxy-Authorization: Bearer <token>` of a live agent session. A connection without one is answered 407 and
//! closed before anything reaches the data plane or an upstream. Otherwise
//! the header is removed and the connection, from that head on, is handed to
//! the session's binding: the same `SandboxBinding::serve` a sandbox's
//! socket uses, which applies the policy and injects the credential.
//!
//! Load: a connection that has not shown a live token yet holds one of
//! [`MAX_PENDING`] slots, at most [`MAX_PENDING_PER_PEER`] per source
//! address, for at most [`HEAD_DEADLINE`]; past either bound a new
//! connection is closed at once and counted ([`Supervisor::shed`]). Silent
//! or unauthenticated clients therefore never take a tunnel's place: an
//! authorized tunnel holds one of [`MAX_CONNECTIONS`] separate slots (503
//! past it), and each binding has its own connection limit. A token lookup
//! is one hash and one read of an atomically swapped map; nothing on a
//! connection touches the database.
//!
//! The supervisor keeps the settings it was last given: while the proxy is
//! off the gateway serves no session (open tunnels are cut), and a port
//! that was taken (by the previous process during a self-update handoff,
//! say) is bound again on the gateway's next reconciliation.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use super::{token_hash, AgentGateway};

/// The TLS server name of every listener certificate. Agents connect with
/// it, whatever host name or address reaches the listener.
pub const LISTENER_SERVER_NAME: &str = "vault-agent-proxy.temps.invalid";
/// Longest request head read before a connection is handed over.
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Time a client has to finish the TLS handshake and send its first head.
pub const HEAD_DEADLINE: Duration = Duration::from_secs(10);
/// Authorized tunnels open at once, across all sessions.
pub const MAX_CONNECTIONS: usize = temps_service_access_runtime::MAX_WORKER_CONNECTIONS;
/// Connections still in the handshake or head, across all sources.
pub const MAX_PENDING: usize = 64;
/// Connections still in the handshake or head from one source address.
pub const MAX_PENDING_PER_PEER: usize = 8;
/// The scheme of the session token in `Proxy-Authorization`.
const BEARER: &str = "bearer ";

#[derive(Debug, thiserror::Error)]
pub enum ListenerError {
    #[error("Cannot create the agent proxy listener certificate: {0}")]
    Certificate(#[from] rcgen::Error),
    #[error("Cannot configure TLS for the agent proxy listener: {0}")]
    Tls(#[from] rustls::Error),
    #[error("Cannot listen for agents on port {port}: {source}")]
    Bind {
        port: u16,
        #[source]
        source: io::Error,
    },
}

/// The listener's certificate and key, made when the process starts and
/// held only in memory.
pub struct ListenerIdentity {
    certificate_pem: String,
    acceptor: TlsAcceptor,
}

impl ListenerIdentity {
    pub fn generate() -> Result<Self, ListenerError> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = rcgen::CertificateParams::new(vec![LISTENER_SERVER_NAME.to_owned()])?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Temps vault agent proxy");
        let certificate = params.self_signed(&key)?;
        let der = rustls::pki_types::CertificateDer::from(certificate.der().to_vec());
        let private = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
        );
        let config = rustls::ServerConfig::builder_with_provider(
            temps_core::tls_provider::crypto_provider(),
        )
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![der], private)?;
        Ok(Self {
            certificate_pem: certificate.pem(),
            acceptor: TlsAcceptor::from(Arc::new(config)),
        })
    }

    pub fn certificate_pem(&self) -> &str {
        &self.certificate_pem
    }
}

/// Runs the listener on the configured port, and moves or stops it when
/// the settings change.
#[derive(Default)]
pub struct Supervisor {
    running: std::sync::Mutex<Option<Running>>,
    last: std::sync::Mutex<Option<ListenerState>>,
    /// The settings last applied: whether agents are accepted, and where.
    desired: std::sync::Mutex<Option<(bool, u16)>>,
    refused: Arc<AtomicU64>,
    shed: Arc<AtomicU64>,
}

struct Running {
    port: u16,
    task: JoinHandle<()>,
}

/// What the supervisor is doing, for the status endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerState {
    Stopped,
    Listening { port: u16 },
    Failed { port: u16, reason: String },
}

impl Supervisor {
    /// Listens on `port` when `enabled`, otherwise stops. A port already in
    /// use is reported, and bound again by [`Self::retry`].
    pub async fn apply(
        &self,
        gateway: &Arc<AgentGateway>,
        enabled: bool,
        port: u16,
    ) -> ListenerState {
        if let Ok(mut desired) = self.desired.lock() {
            *desired = Some((enabled, port));
        }
        let state = self.switch(gateway, enabled, port).await;
        if let ListenerState::Failed { reason, .. } = &state {
            tracing::error!(
                port,
                reason,
                "Vault agent proxy listener is not running; retrying every reconciliation"
            );
        }
        self.record(&state);
        state
    }

    /// Binds the port again if the last attempt found it taken.
    pub async fn retry(&self, gateway: &Arc<AgentGateway>) {
        let desired = self.desired.lock().ok().and_then(|desired| *desired);
        let Some((true, port)) = desired else {
            return;
        };
        if !matches!(self.state(), ListenerState::Failed { .. }) {
            return;
        }
        let state = self.switch(gateway, true, port).await;
        if let ListenerState::Failed { reason, .. } = &state {
            tracing::debug!(port, reason, "Vault agent proxy port still unavailable");
        }
        self.record(&state);
    }

    /// Whether agents are accepted: false once the proxy is turned off.
    /// Before any settings are applied nothing has been turned off.
    pub fn accepting(&self) -> bool {
        self.desired
            .lock()
            .ok()
            .and_then(|desired| *desired)
            .is_none_or(|(enabled, _)| enabled)
    }

    fn record(&self, state: &ListenerState) {
        if let Ok(mut last) = self.last.lock() {
            *last = Some(state.clone());
        }
    }

    /// The outcome of the last [`Self::apply`]; `Stopped` before any.
    pub fn state(&self) -> ListenerState {
        self.last
            .lock()
            .ok()
            .and_then(|last| last.clone())
            .unwrap_or(ListenerState::Stopped)
    }

    async fn switch(&self, gateway: &Arc<AgentGateway>, enabled: bool, port: u16) -> ListenerState {
        let current = self
            .running
            .lock()
            .ok()
            .and_then(|running| running.as_ref().map(|r| r.port));
        if enabled && current == Some(port) {
            return ListenerState::Listening { port };
        }
        self.stop();
        if !enabled {
            return ListenerState::Stopped;
        }
        match TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await {
            Ok(listener) => {
                let port = listener.local_addr().map_or(port, |addr| addr.port());
                // Weak: the gateway owns this supervisor, and dropping it stops the port.
                let task = tokio::spawn(serve(
                    Arc::downgrade(gateway),
                    listener,
                    Arc::clone(&self.refused),
                    Arc::clone(&self.shed),
                ));
                if let Ok(mut running) = self.running.lock() {
                    *running = Some(Running { port, task });
                }
                tracing::info!(port, "Vault agent proxy listener accepting connections");
                ListenerState::Listening { port }
            }
            Err(source) => ListenerState::Failed {
                port,
                reason: ListenerError::Bind { port, source }.to_string(),
            },
        }
    }

    pub fn stop(&self) {
        if let Ok(mut running) = self.running.lock() {
            if let Some(running) = running.take() {
                running.task.abort();
                tracing::info!(port = running.port, "Vault agent proxy listener stopped");
            }
        }
    }

    pub fn listening_port(&self) -> Option<u16> {
        self.running
            .lock()
            .ok()
            .and_then(|running| running.as_ref().map(|r| r.port))
    }

    /// Connections refused for want of a live session token, since start.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Connections closed at accept because their source, or all sources,
    /// had too many still unauthenticated, since start.
    pub fn shed(&self) -> u64 {
        self.shed.load(Ordering::Relaxed)
    }
}

/// Unauthenticated connections per source address. Entries are removed at
/// zero, so it holds at most [`MAX_PENDING`] addresses.
#[derive(Default)]
struct PendingPeers(std::sync::Mutex<HashMap<IpAddr, usize>>);

/// One unauthenticated connection's place, given back when it is dropped.
struct Admission {
    peers: Arc<PendingPeers>,
    peer: IpAddr,
    _pending: tokio::sync::OwnedSemaphorePermit,
}

impl PendingPeers {
    fn admit(self: &Arc<Self>, peer: IpAddr, pending: &Arc<Semaphore>) -> Option<Admission> {
        let mut peers = self.0.lock().ok()?;
        if peers
            .get(&peer)
            .is_some_and(|count| *count >= MAX_PENDING_PER_PEER)
        {
            return None;
        }
        // The place first: an address refused because every place is taken
        // must leave no entry behind.
        let permit = Arc::clone(pending).try_acquire_owned().ok()?;
        *peers.entry(peer).or_insert(0) += 1;
        Some(Admission {
            peers: Arc::clone(self),
            peer,
            _pending: permit,
        })
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if let Ok(mut peers) = self.peers.0.lock() {
            if let Some(count) = peers.get_mut(&self.peer) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    peers.remove(&self.peer);
                }
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Accepts connections until the task is aborted or the gateway is dropped.
async fn serve(
    gateway: std::sync::Weak<AgentGateway>,
    listener: TcpListener,
    refused: Arc<AtomicU64>,
    shed: Arc<AtomicU64>,
) {
    let tunnels = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let pending = Arc::new(Semaphore::new(MAX_PENDING));
    let peers = Arc::new(PendingPeers::default());
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "Vault agent proxy could not accept a connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(admission) = peers.admit(peer.ip(), &pending) else {
            // Counted rather than logged per connection: a flood would
            // otherwise flood the log too.
            shed.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(%peer, "Vault agent proxy has too many unauthenticated connections; closing a new one");
            continue;
        };
        let Some(gateway) = gateway.upgrade() else {
            return;
        };
        let refused = Arc::clone(&refused);
        let tunnels = Arc::clone(&tunnels);
        tokio::spawn(async move {
            if let Err(reason) = handle(&gateway, stream, &refused, admission, &tunnels).await {
                tracing::debug!(%peer, reason, "Vault agent proxy connection closed");
            }
        });
    }
}

async fn handle<S>(
    gateway: &AgentGateway,
    stream: S,
    refused: &AtomicU64,
    admission: Admission,
    tunnels: &Arc<Semaphore>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let accepted = tokio::time::timeout(HEAD_DEADLINE, async {
        let mut tls = gateway
            .listener_identity()
            .acceptor
            .accept(stream)
            .await
            .map_err(|e| format!("TLS handshake failed: {e}"))?;
        let buffered = read_head(&mut tls).await?;
        Ok::<_, String>((tls, buffered))
    })
    .await
    .map_err(|_| "client did not send a request head in time".to_owned())?;
    let (mut tls, buffered) = accepted?;
    let head = match authorize(&buffered) {
        Some((token, forwarded)) => gateway.route(&token_hash(&token)).map(|b| (b, forwarded)),
        None => None,
    };
    let Some((binding, forwarded)) = head else {
        refused.fetch_add(1, Ordering::Relaxed);
        let _ = tls.write_all(PROXY_AUTH_REQUIRED).await;
        let _ = tls.shutdown().await;
        return Err("no live agent session token".into());
    };
    // Authorized: it leaves the unauthenticated pool for a tunnel's place.
    drop(admission);
    let Ok(_tunnel) = Arc::clone(tunnels).try_acquire_owned() else {
        let _ = tls.write_all(PROXY_FULL).await;
        let _ = tls.shutdown().await;
        return Err(format!("{MAX_CONNECTIONS} tunnels are already open"));
    };
    binding
        .serve(Prefixed::new(forwarded, tls))
        .await
        .map_err(|e| e.to_string())
}

const PROXY_AUTH_REQUIRED: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\n\
Proxy-Authenticate: Bearer realm=\"temps-vault-agent\"\r\n\
Content-Type: text/plain\r\nContent-Length: 57\r\nConnection: close\r\n\r\n\
A live Temps vault agent session token is required here.\n";

const PROXY_FULL: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\n\
Content-Length: 0\r\nConnection: close\r\n\r\n";

/// Reads until the end of the first request head, returning everything read
/// (the head and any bytes after it).
async fn read_head<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if head_end(&buffer).is_some() {
            return Ok(buffer);
        }
        if buffer.len() >= MAX_HEAD_BYTES {
            return Err("request head exceeds 16 KiB".into());
        }
        let wanted = chunk.len().min(MAX_HEAD_BYTES + 4 - buffer.len());
        let read = reader
            .read(&mut chunk[..wanted])
            .await
            .map_err(|e| format!("read failed: {e}"))?;
        if read == 0 {
            return Err("connection closed before a request head".into());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

/// The session token of a request head, and the bytes to forward: the head
/// without its `Proxy-Authorization` header, then whatever followed it.
/// `None` when the head does not parse, is not a `CONNECT`, or carries no
/// agent session token.
pub(crate) fn authorize(buffered: &[u8]) -> Option<(String, Vec<u8>)> {
    let end = head_end(buffered)?;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    if !matches!(
        request.parse(&buffered[..end]),
        Ok(httparse::Status::Complete(_))
    ) {
        return None;
    }
    // Only tunnels: what follows a CONNECT head is the agent's own TLS, so no
    // later request on the connection is read here without its token.
    if request.method != Some("CONNECT") {
        return None;
    }
    let mut token = None;
    for header in request.headers.iter() {
        if header.name.eq_ignore_ascii_case("proxy-authorization") {
            // Exactly one, so a second cannot smuggle another session's.
            if token.is_some() {
                return None;
            }
            let value = std::str::from_utf8(header.value).ok()?.trim();
            let scheme = value.get(..BEARER.len())?;
            if !scheme.eq_ignore_ascii_case(BEARER) {
                return None;
            }
            token = Some(value[BEARER.len()..].trim().to_owned());
        }
    }
    let token = token.filter(|t| t.starts_with(crate::agent::SESSION_TOKEN_PREFIX))?;
    // Rebuild the head line by line, dropping the authorization header.
    let text = std::str::from_utf8(&buffered[..end]).ok()?;
    let mut forwarded = Vec::with_capacity(buffered.len());
    for line in text.split_inclusive("\r\n") {
        let name = line.split(':').next().unwrap_or_default().trim();
        if name.eq_ignore_ascii_case("proxy-authorization") {
            continue;
        }
        forwarded.extend_from_slice(line.as_bytes());
    }
    forwarded.extend_from_slice(&buffered[end..]);
    Some((token, forwarded))
}

/// A stream that first yields bytes already read from it.
pub(crate) struct Prefixed<S> {
    prefix: Vec<u8>,
    position: usize,
    inner: S,
}

impl<S> Prefixed<S> {
    pub(crate) fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            position: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.position < self.prefix.len() {
            let remaining = &self.prefix[self.position..];
            let count = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..count]);
            self.position += count;
            if self.position == self.prefix.len() {
                self.prefix = Vec::new();
                self.position = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests;
