// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The public agent proxy listener (ADR-132).
//!
//! It accepts TLS with a certificate made for this process, which
//! `temps vault run` pins (it receives it with each session). Per connection
//! it reads the first request head, at most [`MAX_HEAD_BYTES`] within
//! [`HEAD_DEADLINE`], and requires a `CONNECT` with
//! `Proxy-Authorization: Bearer <token>` of a live agent session, from a
//! network the session's key allows. A connection without one is answered 407 and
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
//! say) is bound again on the gateway's next reconciliation, unless newer
//! settings were applied meanwhile. It binds the configured address
//! (`0.0.0.0`, every IPv4 interface, unless an administrator chose one).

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
    #[error("Cannot listen for agents on {address} (port {}): {source}", address.port())]
    Bind {
        address: SocketAddr,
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

/// Runs the listener on the configured address, and moves or stops it when
/// the settings change.
///
/// Every [`Self::apply`] advances a generation. A bind, from an apply or a
/// [`Self::retry`], installs its listener only if its generation is still
/// the desired one when the bind returns: a retry that overlapped a newer
/// disable or move drops what it bound instead of reopening the port, and an
/// install that replaces a running listener stops it first.
#[derive(Default)]
pub struct Supervisor {
    inner: std::sync::Mutex<Inner>,
    refused: Arc<AtomicU64>,
    shed: Arc<AtomicU64>,
    /// Tests: a bind waits for a permit here after it returns, before it
    /// installs, as a slow one would.
    #[cfg(test)]
    bind_gate: std::sync::Mutex<Option<Arc<Semaphore>>>,
}

#[derive(Default)]
struct Inner {
    /// The settings last applied, and their generation.
    desired: Option<Desired>,
    /// Advances on every apply.
    generation: u64,
    running: Option<Running>,
    last: Option<ListenerState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Desired {
    enabled: bool,
    address: SocketAddr,
    generation: u64,
}

struct Running {
    /// The address asked for; `bound` is what the socket got (port 0 asks
    /// for any free port).
    requested: SocketAddr,
    bound: SocketAddr,
    generation: u64,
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
    /// Listens on `address` when `enabled`, otherwise stops. A port already
    /// in use is reported, and bound again by [`Self::retry`].
    pub async fn apply(
        &self,
        gateway: &Arc<AgentGateway>,
        enabled: bool,
        address: SocketAddr,
    ) -> ListenerState {
        let Some(generation) = self.with_inner(|inner| {
            inner.generation += 1;
            inner.desired = Some(Desired {
                enabled,
                address,
                generation: inner.generation,
            });
            inner.generation
        }) else {
            return ListenerState::Stopped;
        };
        let state = self.switch(gateway, generation).await;
        if let ListenerState::Failed { reason, .. } = &state {
            tracing::error!(
                %address,
                reason,
                "Vault agent proxy listener is not running; retrying every reconciliation"
            );
        }
        state
    }

    /// Binds the address again if the last attempt found it taken.
    pub async fn retry(&self, gateway: &Arc<AgentGateway>) {
        let generation = self.with_inner(|inner| match (inner.desired, &inner.last) {
            (Some(desired), Some(ListenerState::Failed { .. })) if desired.enabled => {
                Some(desired.generation)
            }
            _ => None,
        });
        let Some(generation) = generation.flatten() else {
            return;
        };
        if let ListenerState::Failed { port, reason } = self.switch(gateway, generation).await {
            tracing::debug!(port, reason, "Vault agent proxy port still unavailable");
        }
    }

    /// Whether agents are accepted: false once the proxy is turned off.
    /// Before any settings are applied nothing has been turned off.
    pub fn accepting(&self) -> bool {
        self.with_inner(|inner| inner.desired.is_none_or(|desired| desired.enabled))
            .unwrap_or(false)
    }

    /// The outcome of the last apply or retry still current; `Stopped`
    /// before any.
    pub fn state(&self) -> ListenerState {
        self.with_inner(|inner| inner.last.clone())
            .flatten()
            .unwrap_or(ListenerState::Stopped)
    }

    fn with_inner<T>(&self, f: impl FnOnce(&mut Inner) -> T) -> Option<T> {
        self.inner.lock().ok().map(|mut inner| f(&mut inner))
    }

    /// Makes the listener match the settings of `generation`, if they are
    /// still the desired ones, and records the outcome. A newer generation
    /// applied meanwhile wins: this one changes nothing and reports its state.
    async fn switch(&self, gateway: &Arc<AgentGateway>, generation: u64) -> ListenerState {
        // Decide under the lock, bind outside it, install under it again.
        let decided = self.with_inner(|inner| {
            let current = inner.last.clone().unwrap_or(ListenerState::Stopped);
            let Some(desired) = inner.desired.filter(|d| d.generation == generation) else {
                return Err(current);
            };
            if desired.enabled {
                if let Some(running) = inner
                    .running
                    .as_ref()
                    .filter(|r| r.requested == desired.address)
                {
                    let state = ListenerState::Listening {
                        port: running.bound.port(),
                    };
                    inner.last = Some(state.clone());
                    return Err(state);
                }
            }
            if let Some(running) = inner.running.take() {
                running.task.abort();
                tracing::info!(address = %running.bound, "Vault agent proxy listener stopped");
            }
            if !desired.enabled {
                inner.last = Some(ListenerState::Stopped);
                return Err(ListenerState::Stopped);
            }
            Ok(desired.address)
        });
        let address = match decided {
            Some(Ok(address)) => address,
            Some(Err(state)) => return state,
            None => return ListenerState::Stopped,
        };
        let bound = TcpListener::bind(address).await;
        #[cfg(test)]
        self.wait_at_bind_gate().await;
        let installed = self.with_inner(|inner| {
            if inner.desired.map(|d| d.generation) != Some(generation) {
                // Superseded while binding: dropping the listener closes the
                // port, and the newer generation's outcome stands.
                tracing::debug!(%address, "Vault agent proxy bind superseded by newer settings; closing it");
                return inner.last.clone().unwrap_or(ListenerState::Stopped);
            }
            let state = match bound {
                Ok(listener) => {
                    let bound = listener.local_addr().unwrap_or(address);
                    let port = bound.port();
                    // Weak: the gateway owns this supervisor, and dropping it stops the port.
                    let task = tokio::spawn(serve(
                        Arc::downgrade(gateway),
                        listener,
                        Arc::clone(&self.refused),
                        Arc::clone(&self.shed),
                    ));
                    let replaced = inner.running.replace(Running {
                        requested: address,
                        bound,
                        generation,
                        task,
                    });
                    // A bind of the same generation that installed first is
                    // stopped, never left running untracked.
                    if let Some(displaced) = replaced {
                        displaced.task.abort();
                    }
                    tracing::info!(%address, port, "Vault agent proxy listener accepting connections");
                    ListenerState::Listening { port }
                }
                Err(source) => match inner.running.as_ref().filter(|r| r.generation == generation) {
                    // Another bind of this generation holds the address.
                    Some(running) => ListenerState::Listening {
                        port: running.bound.port(),
                    },
                    None => ListenerState::Failed {
                        port: address.port(),
                        reason: ListenerError::Bind {
                            address,
                            source,
                        }
                        .to_string(),
                    },
                },
            };
            inner.last = Some(state.clone());
            state
        });
        installed.unwrap_or(ListenerState::Stopped)
    }

    #[cfg(test)]
    async fn wait_at_bind_gate(&self) {
        let gate = self.bind_gate.lock().ok().and_then(|gate| gate.clone());
        if let Some(gate) = gate {
            if let Ok(permit) = gate.acquire().await {
                permit.forget();
            }
        }
    }

    /// Makes every bind wait for a permit of `gate` before it installs.
    #[cfg(test)]
    pub(crate) fn gate_binds(&self, gate: Option<Arc<Semaphore>>) {
        if let Ok(mut current) = self.bind_gate.lock() {
            *current = gate;
        }
    }

    pub fn stop(&self) {
        let running = self.with_inner(|inner| inner.running.take()).flatten();
        if let Some(running) = running {
            running.task.abort();
            tracing::info!(address = %running.bound, "Vault agent proxy listener stopped");
        }
    }

    pub fn listening_port(&self) -> Option<u16> {
        self.listening_address().map(|address| address.port())
    }

    /// The address the running listener is bound to.
    pub fn listening_address(&self) -> Option<SocketAddr> {
        self.with_inner(|inner| inner.running.as_ref().map(|r| r.bound))
            .flatten()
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
        Some((token, forwarded)) => gateway
            .route_from(&token_hash(&token), admission.peer)
            .map(|b| (b, forwarded)),
        None => None,
    };
    let Some((binding, forwarded)) = head else {
        refused.fetch_add(1, Ordering::Relaxed);
        let _ = tls.write_all(PROXY_AUTH_REQUIRED).await;
        let _ = tls.shutdown().await;
        return Err("no live agent session token allowed from this address".into());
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
