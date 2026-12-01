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
use temps_runtime_health::ProbeDialer;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};

/// Relayed connections open at once, across every relay. Each one is a
/// `docker exec` of `socat` in the sidecar, so a client that opens
/// connections in a loop is refused past this instead of forking without
/// bound.
const MAX_RELAYED_CONNECTIONS: usize = 32;
/// Pause after a failed `accept`, usually a process out of file
/// descriptors, so the loop does not spin while it lasts.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(200);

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
                let mut inbound = match listener.accept().await {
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
                        Ok(mut upstream) => {
                            if let Err(error) =
                                tokio::io::copy_bidirectional(&mut inbound, &mut upstream).await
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
}
