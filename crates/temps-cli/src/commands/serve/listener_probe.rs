// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether this process's public listeners accept connections.
//!
//! A self-update is only a success once the new binary serves its public
//! ports, not merely once it boots on the new version (issue #2251): the
//! console and the API can come up while the proxy never binds `:80`/`:443`.
//! [`wait_for_listeners`] is what the updater asks before saying so.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

/// Longest a single connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Where to connect to reach a listener configured on `address`: a wildcard
/// listener (`0.0.0.0:80`, `[::]:443`) is reached on loopback; anything else
/// as written, a host name included.
pub(crate) fn probe_target(address: &str) -> String {
    match address.trim().parse::<SocketAddr>() {
        Ok(addr) if addr.ip().is_unspecified() => {
            let loopback = match addr.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            SocketAddr::new(loopback, addr.port()).to_string()
        }
        _ => address.trim().to_string(),
    }
}

/// Whether something accepts a TCP connection on `address` now.
async fn accepts(address: &str) -> bool {
    matches!(
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio::net::TcpStream::connect(probe_target(address)),
        )
        .await,
        Ok(Ok(_))
    )
}

/// Wait until every one of `addresses` accepts a connection, trying every
/// `interval`, for at most `deadline`. `Err` holds the addresses that still
/// refused when the deadline passed, as configured.
pub(crate) async fn wait_for_listeners(
    addresses: &[String],
    deadline: Duration,
    interval: Duration,
) -> Result<(), Vec<String>> {
    let give_up = tokio::time::Instant::now() + deadline;
    let mut pending: Vec<String> = addresses.to_vec();
    loop {
        let mut refused = Vec::new();
        for address in pending {
            if !accepts(&address).await {
                refused.push(address);
            }
        }
        if refused.is_empty() {
            return Ok(());
        }
        // The last wait is cut to the deadline, so a listener that binds just
        // before it is still seen.
        let remaining = give_up.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(refused);
        }
        pending = refused;
        tokio::time::sleep(interval.min(remaining)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_listeners_are_probed_on_loopback() {
        assert_eq!(probe_target("0.0.0.0:80"), "127.0.0.1:80");
        assert_eq!(probe_target("[::]:443"), "[::1]:443");
        assert_eq!(probe_target(" 0.0.0.0:80 "), "127.0.0.1:80");
        assert_eq!(probe_target("192.0.2.10:80"), "192.0.2.10:80");
        assert_eq!(probe_target("localhost:8080"), "localhost:8080");
    }

    #[tokio::test]
    async fn listeners_that_accept_are_reported_up() {
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addresses = vec![
            http.local_addr().unwrap().to_string(),
            tls.local_addr().unwrap().to_string(),
        ];
        assert_eq!(
            wait_for_listeners(
                &addresses,
                Duration::from_secs(5),
                Duration::from_millis(50)
            )
            .await,
            Ok(())
        );
    }

    /// The issue's outage: the TLS port serves nothing. Only it is named.
    #[tokio::test]
    async fn a_port_nobody_listens_on_is_named_once_the_deadline_passes() {
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap().to_string()
        };
        let addresses = vec![http.local_addr().unwrap().to_string(), closed.clone()];
        assert_eq!(
            wait_for_listeners(
                &addresses,
                Duration::from_millis(200),
                Duration::from_millis(50)
            )
            .await,
            Err(vec![closed])
        );
    }

    /// A listener that binds after the last full interval but before the
    /// deadline is still seen: the last wait is cut to the deadline instead
    /// of giving up one interval early.
    #[tokio::test]
    async fn a_listener_that_binds_just_before_the_deadline_is_seen() {
        let address = {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap()
        };
        // Checks at 0, 1.2 and 2.4 s refuse; the listener binds at 2.6 s;
        // the check at the 3 s deadline finds it.
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2_600)).await;
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(listener);
        });
        assert_eq!(
            wait_for_listeners(
                &[address.to_string()],
                Duration::from_secs(3),
                Duration::from_millis(1_200)
            )
            .await,
            Ok(())
        );
        late.abort();
    }

    /// A listener that binds late, as Pingora's does after the console is
    /// up, is waited for rather than reported down.
    #[tokio::test]
    async fn a_listener_that_binds_later_is_waited_for() {
        let address = {
            let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap()
        };
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(listener);
        });
        assert_eq!(
            wait_for_listeners(
                &[address.to_string()],
                Duration::from_secs(5),
                Duration::from_millis(50)
            )
            .await,
            Ok(())
        );
        late.abort();
    }
}
