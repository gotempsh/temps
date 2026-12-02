// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Loopback relays for external-service operations on a Mac worker.
//!
//! The agent provisions, probes, backs up and restores the services it runs
//! by connecting to their published ports. A worker publishes those ports
//! on its mesh address only, and on a Mac worker that address exists only
//! in the Docker app's VM: macOS, where the agent runs, has no route to it
//! (the reason runtime health probes go through [`SidecarProbeDialer`]).
//!
//! These operations connect with the services' own clients (Postgres,
//! Redis, MongoDB, ...), which open plain TCP sockets, so they cannot take a
//! dialer. They get a loopback port instead: the agent listens on
//! `127.0.0.1:<port>` (and `[::1]:<port>` when IPv6 loopback is available),
//! with the service's own published port number, and bridges each accepted
//! connection to `<mesh address>:<port>` from the sidecar. The service's
//! stored `localhost:<port>` target then works unchanged on macOS, and its
//! stored port is still checked against the container's published port.
//!
//! A relay lives as long as the agent. It listens on loopback only, so it
//! gives this Mac nothing the Docker app's own port forwarding does not give
//! for an ordinary published port, and its target is fixed when it starts:
//! one port on this node's own mesh address, never a caller's choice.
//!
//! [`SidecarProbeDialer`]: super::SidecarProbeDialer

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use temps_runtime_health::{ProbeConnection, ProbeDialer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};

/// Relayed connections open at once, across every relay. Each one is a
/// `docker exec` of `socat` in the sidecar, so a client that opens
/// connections in a loop is refused past this instead of forking without
/// bound.
const MAX_RELAYED_CONNECTIONS: usize = 32;
/// Pause after a failed `accept`, usually a process out of file
/// descriptors, so the loop does not spin while it lasts.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(200);
/// How long the service may still answer once the relay's client has closed
/// its side of the connection, before the relay closes it.
///
/// Closing the exec's stdin does not reach `socat` through `docker exec`, so
/// the service never learns the client left and never closes its side
/// either. A database client that sends its terminate message and hangs up
/// gets no answer, so waiting for the service to finish would hold the
/// connection, and one of [`MAX_RELAYED_CONNECTIONS`], forever.
const CLIENT_CLOSED_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum LoopbackRelayError {
    #[error(
        "cannot relay service port {port} to {target}: the sidecar reaches IPv4 mesh \
         addresses only"
    )]
    UnsupportedTarget { port: u16, target: SocketAddr },
    #[error(
        "cannot relay service port {port} to {requested}: this Mac already relays \
         127.0.0.1:{port} to {existing}"
    )]
    Conflict {
        port: u16,
        existing: SocketAddr,
        requested: SocketAddr,
    },
    #[error(
        "cannot relay service port {port} to {target}: listening on {address} on this Mac \
         failed: {reason}"
    )]
    Bind {
        port: u16,
        target: SocketAddr,
        /// The loopback address that could not be listened on.
        address: SocketAddr,
        reason: String,
    },
}

/// The loopback relays this agent runs (see the module documentation).
pub struct LoopbackRelays {
    dialer: Arc<dyn ProbeDialer>,
    connections: Arc<Semaphore>,
    /// Loopback port to the endpoint its relay reaches.
    listening: Mutex<HashMap<u16, SocketAddr>>,
}

impl LoopbackRelays {
    pub fn new(dialer: Arc<dyn ProbeDialer>) -> Self {
        Self {
            dialer,
            connections: Arc::new(Semaphore::new(MAX_RELAYED_CONNECTIONS)),
            listening: Mutex::new(HashMap::new()),
        }
    }

    /// Make `localhost:<target port>` on this Mac reach `target`, starting a
    /// relay unless one already does. Idempotent.
    pub async fn ensure(&self, target: SocketAddr) -> Result<(), LoopbackRelayError> {
        let port = target.port();
        if !target.is_ipv4() {
            return Err(LoopbackRelayError::UnsupportedTarget { port, target });
        }
        let mut listening = self.listening.lock().await;
        match listening.get(&port) {
            Some(existing) if *existing == target => return Ok(()),
            Some(existing) => {
                return Err(LoopbackRelayError::Conflict {
                    port,
                    existing: *existing,
                    requested: target,
                })
            }
            None => {}
        }

        let bind_failed = |address: SocketAddr| {
            move |error: std::io::Error| LoopbackRelayError::Bind {
                port,
                target,
                address,
                reason: error.to_string(),
            }
        };
        let ipv4_address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let ipv4 = TcpListener::bind(ipv4_address)
            .await
            .map_err(bind_failed(ipv4_address))?;
        // `localhost` resolves to ::1 first on macOS. A client tries the next
        // address when that one refuses, so this listener only saves a round
        // trip, and a Mac without IPv6 loopback still relays. Another process
        // already listening there is different: a `localhost` or `::1` client
        // would reach it instead of the relay, so that is a failure, and the
        // IPv4 listener is dropped (released) with it.
        let ipv6_address = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
        let ipv6 = match TcpListener::bind(ipv6_address).await {
            Ok(ipv6) => Some(ipv6),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                return Err(bind_failed(ipv6_address)(error));
            }
            Err(error) => {
                tracing::debug!(
                    port,
                    %error,
                    "IPv6 loopback relay unavailable; relaying on 127.0.0.1 only"
                );
                None
            }
        };
        self.serve(ipv4, target);
        if let Some(ipv6) = ipv6 {
            self.serve(ipv6, target);
        }
        listening.insert(port, target);
        tracing::info!(
            port,
            %target,
            "Relaying a service port from macOS loopback through the mesh sidecar"
        );
        Ok(())
    }

    fn serve(&self, listener: TcpListener, target: SocketAddr) {
        let dialer = Arc::clone(&self.dialer);
        let connections = Arc::clone(&self.connections);
        tokio::spawn(async move {
            loop {
                let inbound = match listener.accept().await {
                    Ok((inbound, _)) => inbound,
                    Err(error) => {
                        tracing::warn!(%target, %error, "Loopback relay accept failed");
                        tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                    tracing::warn!(
                        %target,
                        limit = MAX_RELAYED_CONNECTIONS,
                        "Loopback relay refused a connection: too many open"
                    );
                    continue;
                };
                let dialer = Arc::clone(&dialer);
                tokio::spawn(async move {
                    let _permit = permit;
                    match dialer.connect(target).await {
                        Ok(upstream) => {
                            if let Err(error) =
                                relay_connection(inbound, upstream, CLIENT_CLOSED_GRACE).await
                            {
                                tracing::debug!(%target, %error, "Loopback relay connection ended");
                            }
                        }
                        Err(error) => tracing::warn!(
                            %target,
                            %error,
                            "Loopback relay could not reach the service from the mesh sidecar"
                        ),
                    }
                });
            }
        });
    }
}

/// Why copying the client's bytes to the service stopped early.
enum Sending {
    /// Reading from the client failed: it reset the connection.
    ClientFailed(std::io::Error),
    /// Writing to the service failed: it no longer reads.
    ServiceFailed(std::io::Error),
}

/// Copy the client's bytes to the service until the client closes its side,
/// saying which side failed when one does (`tokio::io::copy` does not).
async fn send_to_service<R, W>(client: &mut R, service: &mut W) -> Result<(), Sending>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        let read = client
            .read(&mut buffer)
            .await
            .map_err(Sending::ClientFailed)?;
        if read == 0 {
            return Ok(());
        }
        service
            .write_all(&buffer[..read])
            .await
            .map_err(Sending::ServiceFailed)?;
    }
}

/// Copy one relayed connection both ways until it is over: the service
/// closed its side, or the client closed its side and the service has had
/// `grace` to finish answering (see [`CLIENT_CLOSED_GRACE`]). Returning drops
/// `upstream`, which kills its exec and closes the connection in the VM.
async fn relay_connection(
    inbound: TcpStream,
    upstream: Box<dyn ProbeConnection>,
    grace: Duration,
) -> std::io::Result<()> {
    let (mut client_read, mut client_write) = inbound.into_split();
    let (mut service_read, mut service_write) = tokio::io::split(upstream);
    let to_service = async {
        let sent = send_to_service(&mut client_read, &mut service_write).await;
        // Passed on where the connection can; through `docker exec` it is not.
        let _ = service_write.shutdown().await;
        sent
    };
    let to_client = async {
        let copied = tokio::io::copy(&mut service_read, &mut client_write).await;
        let _ = client_write.shutdown().await;
        copied
    };
    tokio::pin!(to_service, to_client);
    tokio::select! {
        answered = &mut to_client => answered.map(drop),
        sent = &mut to_service => {
            match sent {
                // A client that reset the connection is gone: end now,
                // without holding the slot and the upstream through the grace.
                Err(Sending::ClientFailed(error)) => return Err(error),
                // The service stopped taking input (its exec exited): what
                // it already answered still reaches the client.
                Err(Sending::ServiceFailed(error)) => {
                    tracing::debug!(%error, "Loopback relay: the service stopped reading");
                }
                Ok(()) => {}
            }
            let answered = tokio::time::timeout(grace, &mut to_client).await;
            match answered {
                Ok(answered) => answered.map(drop),
                // The service is still open: the client left, so it is done.
                Err(_) => Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::net::IpAddr;
    use temps_runtime_health::ProbeConnection;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Stands in for the sidecar: whatever mesh endpoint is asked for, it
    /// connects to a local server, and records the endpoint.
    struct RedirectDialer {
        to: SocketAddr,
        asked: std::sync::Mutex<Vec<SocketAddr>>,
    }

    #[async_trait]
    impl ProbeDialer for RedirectDialer {
        async fn connect(&self, endpoint: SocketAddr) -> std::io::Result<Box<dyn ProbeConnection>> {
            self.asked
                .lock()
                .map_err(|_| std::io::Error::other("poisoned"))?
                .push(endpoint);
            Ok(Box::new(tokio::net::TcpStream::connect(self.to).await?))
        }
    }

    async fn echo_server() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        address
    }

    async fn free_port() -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        listener.local_addr().unwrap().port()
    }

    fn mesh(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 42, 0, 22)), port)
    }

    #[tokio::test]
    async fn loopback_connections_reach_the_mesh_endpoint_through_the_dialer() {
        let dialer = Arc::new(RedirectDialer {
            to: echo_server().await,
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let relays = LoopbackRelays::new(dialer.clone());
        let port = free_port().await;

        relays.ensure(mesh(port)).await.unwrap();
        relays
            .ensure(mesh(port))
            .await
            .expect("ensuring the same relay again is a no-op");

        let mut client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        assert_eq!(*dialer.asked.lock().unwrap(), vec![mesh(port)]);
    }

    #[tokio::test]
    async fn a_port_relayed_elsewhere_is_a_conflict() {
        let relays = LoopbackRelays::new(Arc::new(temps_runtime_health::TcpDialer));
        let port = free_port().await;
        relays.ensure(mesh(port)).await.unwrap();

        let other = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 42, 0, 23)), port);
        let error = relays.ensure(other).await.unwrap_err();
        assert!(
            matches!(error, LoopbackRelayError::Conflict { port: p, .. } if p == port),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_port_already_taken_on_this_mac_names_the_port() {
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = taken.local_addr().unwrap().port();
        let relays = LoopbackRelays::new(Arc::new(temps_runtime_health::TcpDialer));

        let error = relays.ensure(mesh(port)).await.unwrap_err();
        assert!(matches!(error, LoopbackRelayError::Bind { .. }), "{error}");
        assert!(error.to_string().contains(&format!("127.0.0.1:{port}")));
    }

    // `localhost` resolves to ::1 first on macOS: a relay that reported
    // success with another process on [::1]:port would send clients there.
    #[tokio::test]
    async fn another_process_on_ipv6_loopback_fails_the_relay_and_frees_ipv4() {
        let port = free_port().await;
        let Ok(_taken) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await else {
            eprintln!("skipping: IPv6 loopback is unavailable on this host");
            return;
        };
        let relays = LoopbackRelays::new(Arc::new(temps_runtime_health::TcpDialer));

        let error = relays.ensure(mesh(port)).await.unwrap_err();
        assert!(
            matches!(
                &error,
                LoopbackRelayError::Bind { address, .. }
                    if *address == SocketAddr::from((Ipv6Addr::LOCALHOST, port))
            ),
            "{error}"
        );
        assert!(
            error.to_string().contains(&format!("[::1]:{port}")),
            "{error}"
        );
        // The IPv4 listener this attempt opened was released, and nothing was
        // recorded as relayed.
        TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("127.0.0.1 is free again");
        assert!(relays.listening.lock().await.is_empty());
    }

    #[tokio::test]
    async fn an_ipv6_endpoint_is_refused() {
        let relays = LoopbackRelays::new(Arc::new(temps_runtime_health::TcpDialer));
        let target = SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 2)), 6115);
        let error = relays.ensure(target).await.unwrap_err();
        assert!(
            matches!(error, LoopbackRelayError::UnsupportedTarget { .. }),
            "{error}"
        );
    }

    /// A service that never closes its side, as one behind `docker exec` does
    /// not: it answers `pong` to the first read, then holds the connection.
    async fn holding_server() -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 16];
                    if stream.read(&mut buf).await.unwrap_or(0) > 0 {
                        let _ = stream.write_all(b"pong").await;
                    }
                    std::future::pending::<()>().await;
                    drop(stream);
                });
            }
        });
        address
    }

    /// One relayed connection: the client's end, and the relay's task.
    async fn relayed_to(
        service: SocketAddr,
        grace: Duration,
    ) -> (TcpStream, tokio::task::JoinHandle<std::io::Result<()>>) {
        let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let client = TcpStream::connect(front.local_addr().unwrap())
            .await
            .unwrap();
        let (inbound, _) = front.accept().await.unwrap();
        let upstream: Box<dyn ProbeConnection> =
            Box::new(TcpStream::connect(service).await.unwrap());
        let relay = tokio::spawn(relay_connection(inbound, upstream, grace));
        (client, relay)
    }

    /// A service whose input is closed (its exec exited) but whose answer
    /// is still on its way: every write fails, the answer arrives later.
    struct ExitedService {
        answer: tokio::io::DuplexStream,
    }

    impl tokio::io::AsyncRead for ExitedService {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.answer).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for ExitedService {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    // A service that stops reading still gets its answer to the client
    // within the grace, rather than having it dropped.
    #[tokio::test]
    async fn an_answer_still_reaches_the_client_after_the_service_stops_reading() {
        let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = TcpStream::connect(front.local_addr().unwrap())
            .await
            .unwrap();
        let (inbound, _) = front.accept().await.unwrap();
        let (answer, mut service_side) = tokio::io::duplex(64);
        let upstream: Box<dyn ProbeConnection> = Box::new(ExitedService { answer });
        let relay = tokio::spawn(relay_connection(inbound, upstream, Duration::from_secs(5)));

        client.write_all(b"ping").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        service_side.write_all(b"pong").await.unwrap();
        drop(service_side);

        let mut reply = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut reply))
            .await
            .expect("the answer arrives")
            .unwrap();
        assert_eq!(&reply, b"pong");
        tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .expect("the relay ends once the service closed")
            .unwrap()
            .unwrap();
    }

    // A client that resets the connection ends the relay at once with the
    // error, without waiting out the grace a closing client gets.
    #[tokio::test]
    async fn a_client_that_resets_ends_the_connection_without_the_grace() {
        let (client, relay) = relayed_to(holding_server().await, Duration::from_secs(30)).await;
        client.set_zero_linger().unwrap();
        drop(client);

        let ended = tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .expect("a reset ends the relay before the grace")
            .unwrap();
        assert!(ended.is_err(), "the reset is reported: {ended:?}");
    }

    // A client that hangs up must not hold the connection open forever when
    // the service never closes its side: each one held a relay slot, and 32
    // finished clients refused every later connection.
    #[tokio::test]
    async fn a_client_that_hangs_up_ends_the_connection_though_the_service_never_closes() {
        let (mut client, relay) =
            relayed_to(holding_server().await, Duration::from_millis(200)).await;

        client.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"pong");
        drop(client);

        tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .expect("the relay ends once the client has gone")
            .unwrap()
            .unwrap();
    }

    // A client that half-closes and then reads still gets the answer the
    // service sends within the grace period.
    #[tokio::test]
    async fn an_answer_after_the_client_stops_sending_still_reaches_it() {
        let (mut client, relay) = relayed_to(echo_server().await, Duration::from_secs(5)).await;

        client.write_all(b"ping").await.unwrap();
        client.shutdown().await.unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();

        assert_eq!(reply, b"ping");
        tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .expect("the echo server closes once the client has stopped sending")
            .unwrap()
            .unwrap();
    }

    // The service closing its side ends the connection at once, without the
    // client closing first.
    #[tokio::test]
    async fn the_service_closing_ends_the_connection() {
        let service = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = service.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = service.accept().await {
                let _ = stream.write_all(b"bye").await;
            }
        });
        let (mut client, relay) = relayed_to(address, Duration::from_secs(3600)).await;

        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();

        assert_eq!(reply, b"bye");
        tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .expect("the relay ends when the service closes")
            .unwrap()
            .unwrap();
    }
}
