// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ingress relay mode: `temps-preview-gateway relay`.
//!
//! The routing gateway runs only on internal Docker networks. The host reaches
//! it through a second, hardened container that owns the `127.0.0.1:<port>`
//! publish and forwards every TCP connection unchanged to the router over the
//! private control network. That container runs this mode of the same binary,
//! from the same image, so a host that only serves previews never needs any
//! other image (it used to run a Node.js one-liner on the multi-GB sandbox
//! image).
//!
//! The relay reads and checks nothing: authentication, routing and stripping
//! the preview token all stay in the router.
//!
//! Configuration (env vars):
//! - `PREVIEW_GATEWAY_UPSTREAM` the router's Docker DNS name (required).
//! - `LISTEN_ADDR`              default `0.0.0.0:8080`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

/// First argument that selects this mode.
pub const RELAY_COMMAND: &str = "relay";

/// Port the router listens on inside its container.
const UPSTREAM_PORT: u16 = 8080;
const DEFAULT_RELAY_LISTEN_ADDR: &str = "0.0.0.0:8080";
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Connections relayed at once. Each holds two small copy buffers, so this
/// bounds the relay's memory well inside its container limit; further clients
/// wait in the listen backlog until one closes.
const MAX_CONNECTIONS: usize = 1024;

/// The longest name Docker's DNS resolves.
const MAX_UPSTREAM_LEN: usize = 253;

/// Why the relay could not start, or why one relayed connection ended early.
#[derive(Debug)]
pub enum RelayError {
    InvalidListenAddr {
        value: String,
    },
    UnsafeListenAddr {
        addr: SocketAddr,
    },
    InvalidUpstream {
        value: String,
    },
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    ConnectionLimitClosed,
    Connect {
        upstream: String,
        source: std::io::Error,
    },
    ConnectTimeout {
        upstream: String,
    },
    Relay {
        upstream: String,
        source: std::io::Error,
    },
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidListenAddr { value } => {
                write!(f, "LISTEN_ADDR {value:?} is not a socket address")
            }
            Self::UnsafeListenAddr { addr } => write!(
                f,
                "Refusing to bind {addr}: the relay's LISTEN_ADDR must be a loopback address or \
                 0.0.0.0 (inside a container published on 127.0.0.1 only)"
            ),
            Self::InvalidUpstream { value } => write!(
                f,
                "PREVIEW_GATEWAY_UPSTREAM {value:?} must be the router container's Docker DNS \
                 name (letters, digits, '_', '.', '-', at most {MAX_UPSTREAM_LEN} characters)"
            ),
            Self::Bind { addr, source } => write!(f, "failed to bind {addr}: {source}"),
            Self::ConnectionLimitClosed => write!(f, "the relay's connection limit was closed"),
            Self::Connect { upstream, source } => {
                write!(f, "connecting to router {upstream} failed: {source}")
            }
            Self::ConnectTimeout { upstream } => write!(
                f,
                "connecting to router {upstream} timed out after {} seconds",
                UPSTREAM_CONNECT_TIMEOUT.as_secs()
            ),
            Self::Relay { upstream, source } => {
                write!(f, "relaying to router {upstream} failed: {source}")
            }
        }
    }
}

impl std::error::Error for RelayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bind { source, .. }
            | Self::Connect { source, .. }
            | Self::Relay { source, .. } => Some(source),
            Self::InvalidListenAddr { .. }
            | Self::UnsafeListenAddr { .. }
            | Self::InvalidUpstream { .. }
            | Self::ConnectionLimitClosed
            | Self::ConnectTimeout { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayConfig {
    pub listen_addr: SocketAddr,
    pub upstream: String,
}

impl RelayConfig {
    pub fn from_env() -> Result<Self, RelayError> {
        Self::parse(
            std::env::var("LISTEN_ADDR").ok(),
            std::env::var("PREVIEW_GATEWAY_UPSTREAM").ok(),
        )
    }

    fn parse(
        listen_addr: Option<String>,
        upstream_host: Option<String>,
    ) -> Result<Self, RelayError> {
        let listen_addr = listen_addr.unwrap_or_else(|| DEFAULT_RELAY_LISTEN_ADDR.to_string());
        let listen_addr: SocketAddr = listen_addr
            .parse()
            .map_err(|_| RelayError::InvalidListenAddr { value: listen_addr })?;
        let ip = listen_addr.ip();
        if !ip.is_loopback() && !ip.is_unspecified() {
            return Err(RelayError::UnsafeListenAddr { addr: listen_addr });
        }
        let upstream_host = upstream_host.unwrap_or_default();
        if !is_docker_dns_name(&upstream_host) {
            return Err(RelayError::InvalidUpstream {
                value: upstream_host,
            });
        }
        Ok(Self {
            listen_addr,
            upstream: format!("{upstream_host}:{UPSTREAM_PORT}"),
        })
    }
}

/// The same rule the Node.js relay this mode replaced applied.
fn is_docker_dns_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= MAX_UPSTREAM_LEN
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

pub async fn run(config: RelayConfig) -> Result<(), RelayError> {
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .map_err(|source| RelayError::Bind {
            addr: config.listen_addr,
            source,
        })?;
    info!(
        listen = %config.listen_addr,
        upstream = %config.upstream,
        "temps-preview-gateway relay starting"
    );
    serve(listener, Arc::from(config.upstream)).await
}

async fn serve(listener: TcpListener, upstream: Arc<str>) -> Result<(), RelayError> {
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| RelayError::ConnectionLimitClosed)?;
        let (client, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                error!("accept failed: {e}");
                continue;
            }
        };
        let upstream = upstream.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = relay_connection(client, &upstream).await {
                debug!(client = %peer, "relayed connection ended: {e}");
            }
        });
    }
}

/// Forward one client connection to `upstream` byte for byte, in both
/// directions, until both sides close.
async fn relay_connection(mut client: TcpStream, upstream: &str) -> Result<(u64, u64), RelayError> {
    let mut upstream_stream =
        match tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(upstream)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(source)) => {
                warn!(upstream = %upstream, "relay could not reach the router: {source}");
                return Err(RelayError::Connect {
                    upstream: upstream.to_string(),
                    source,
                });
            }
            Err(_) => {
                warn!(upstream = %upstream, "relay timed out connecting to the router");
                return Err(RelayError::ConnectTimeout {
                    upstream: upstream.to_string(),
                });
            }
        };
    let _ = client.set_nodelay(true);
    let _ = upstream_stream.set_nodelay(true);
    tokio::io::copy_bidirectional(&mut client, &mut upstream_stream)
        .await
        .map_err(|source| RelayError::Relay {
            upstream: upstream.to_string(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn relay_config_names_the_router_on_its_port() {
        let config = RelayConfig::parse(None, Some("temps-preview-gateway".to_string()))
            .expect("a container name is a valid upstream");
        assert_eq!(config.upstream, "temps-preview-gateway:8080");
        assert_eq!(config.listen_addr, "0.0.0.0:8080".parse().unwrap());
    }

    #[test]
    fn relay_config_rejects_what_is_not_a_docker_name_or_a_safe_bind() {
        for upstream in [
            None,
            Some(""),
            Some("-leading"),
            Some("a b"),
            Some("host:1"),
        ] {
            assert!(
                RelayConfig::parse(None, upstream.map(str::to_string)).is_err(),
                "{upstream:?} must be refused"
            );
        }
        assert!(
            RelayConfig::parse(Some("192.0.2.1:8080".to_string()), Some("r".to_string())).is_err()
        );
        assert!(RelayConfig::parse(Some("127.0.0.1:0".to_string()), Some("r".to_string())).is_ok());
        assert!(RelayConfig::parse(None, Some("r".repeat(MAX_UPSTREAM_LEN + 1))).is_err());
    }

    #[tokio::test]
    async fn relay_forwards_bytes_both_ways_and_propagates_half_close() {
        // An upstream that answers with everything it received, after the
        // client half-closes.
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut received = Vec::new();
            stream.read_to_end(&mut received).await.unwrap();
            stream.write_all(b"echo:").await.unwrap();
            stream.write_all(&received).await.unwrap();
        });

        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        tokio::spawn(serve(relay, Arc::from(upstream_addr.to_string())));

        let mut client = TcpStream::connect(relay_addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: ws-1-3000.example\r\n\r\n")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut answer))
            .await
            .expect("the relay closes once the upstream does")
            .unwrap();
        assert_eq!(
            answer,
            b"echo:GET / HTTP/1.1\r\nHost: ws-1-3000.example\r\n\r\n".to_vec()
        );
    }

    #[tokio::test]
    async fn relay_closes_the_client_when_the_router_is_unreachable() {
        // A port nothing listens on: bind, read the port, drop the listener.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);

        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        tokio::spawn(serve(relay, Arc::from(closed_addr.to_string())));

        let mut client = TcpStream::connect(relay_addr).await.unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut answer))
            .await
            .expect("the relay closes the client instead of hanging")
            .unwrap_or_default();
        assert!(answer.is_empty());
    }
}
