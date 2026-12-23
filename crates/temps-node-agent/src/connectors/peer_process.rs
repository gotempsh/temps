// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which process opened a loopback connection (ADR-123 §5).
//!
//! A Mac worker's edge runs in a container in the Docker app's VM, in the
//! VM's network namespace. Its tunnel origin must listen on `127.0.0.1`,
//! where the control plane's tunnel configuration sends connectors, and the
//! Docker apps forward every VM listener on `127.0.0.1` to the Mac's
//! loopback, which workloads reach through `host-gateway`. A loopback peer
//! address therefore does not show the connection came from the edge's own
//! connector.
//!
//! The process does: the edge container has its own PID namespace, so its
//! `/proc` lists only the edge and the connectors it started. A connection
//! is the edge's own when the socket at its other end is held by one of
//! those processes. The Docker app's forwarder and every workload are
//! outside the namespace, so their connections are refused.

use std::net::SocketAddr;
use std::path::Path;

/// Whether the TCP connection from `peer` to `local` was opened by a process
/// this process's `/proc` lists (its PID namespace). Reads the network
/// namespace's socket table to find the inode of the peer's socket, then
/// looks for a process holding it.
pub fn opened_by_visible_process(local: SocketAddr, peer: SocketAddr) -> std::io::Result<bool> {
    opened_by_visible_process_in(Path::new("/proc"), local, peer)
}

fn opened_by_visible_process_in(
    proc_root: &Path,
    local: SocketAddr,
    peer: SocketAddr,
) -> std::io::Result<bool> {
    let table = match peer {
        SocketAddr::V4(_) => "tcp",
        SocketAddr::V6(_) => "tcp6",
    };
    let sockets = std::fs::read_to_string(proc_root.join("net").join(table))?;
    let Some(inode) = peer_socket_inode(&sockets, local, peer) else {
        return Ok(false);
    };
    let wanted = format!("socket:[{inode}]");
    for process in std::fs::read_dir(proc_root)?.flatten() {
        let name = process.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // A process that exited, or whose descriptors this process may not
        // read, holds nothing this check can see.
        let Ok(descriptors) = std::fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        for descriptor in descriptors.flatten() {
            if std::fs::read_link(descriptor.path())
                .is_ok_and(|target| target.as_os_str() == wanted.as_str())
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The inode of the socket whose own address is `peer` and whose remote
/// address is `local`, from a `/proc/net/tcp{,6}` table.
fn peer_socket_inode(table: &str, local: SocketAddr, peer: SocketAddr) -> Option<u64> {
    let own = proc_address(peer);
    let remote = proc_address(local);
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            return None;
        }
        if !fields[1].eq_ignore_ascii_case(&own) || !fields[2].eq_ignore_ascii_case(&remote) {
            return None;
        }
        fields[9].parse::<u64>().ok().filter(|inode| *inode != 0)
    })
}

/// An address as `/proc/net/tcp{,6}` prints it: the address as the kernel
/// stores it (32-bit words in host byte order), then the port in hex.
fn proc_address(address: SocketAddr) -> String {
    let host = match address {
        SocketAddr::V4(v4) => format!("{:08X}", u32::from_ne_bytes(v4.ip().octets())),
        SocketAddr::V6(v6) => v6
            .ip()
            .octets()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| format!("{:08X}", u32::from_ne_bytes(*word)))
            .collect(),
    };
    format!("{host}:{:04X}", address.port())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn v4(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    #[test]
    fn a_loopback_address_is_printed_as_the_kernel_table_does() {
        // Little-endian hosts (x86_64, aarch64) print 127.0.0.1 reversed.
        if cfg!(target_endian = "little") {
            assert_eq!(proc_address(v4(7480)), "0100007F:1D38");
        } else {
            assert_eq!(proc_address(v4(7480)), "7F000001:1D38");
        }
    }

    #[test]
    fn the_peer_socket_is_found_by_both_of_its_ends() {
        let origin = v4(7480);
        let peer = v4(51000);
        let table = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: {origin} 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 111 1 0 100 0 0 10 0\n\
             1: {peer} {origin} 01 00000000:00000000 00:00000000 00000000     0        0 222 1 0 20 4 30 10 -1\n\
             2: {origin} {peer} 01 00000000:00000000 00:00000000 00000000     0        0 333 1 0 20 4 30 10 -1\n",
            origin = proc_address(origin),
            peer = proc_address(peer),
        );
        assert_eq!(peer_socket_inode(&table, origin, peer), Some(222));
        assert_eq!(peer_socket_inode(&table, origin, v4(51001)), None);
    }

    #[test]
    fn a_connection_with_no_socket_in_the_table_is_not_ours() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("net")).unwrap();
        std::fs::write(
            dir.path().join("net").join("tcp"),
            "  sl  local_address rem_address   st\n",
        )
        .unwrap();
        assert!(!opened_by_visible_process_in(dir.path(), v4(7480), v4(51000)).unwrap());
    }

    /// The process holding the peer socket is found in `/proc`: here this
    /// test process itself, which this check counts as the edge's own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_this_process_opened_is_its_own() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let local = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(local).unwrap();
        let (_accepted, peer) = listener.accept().unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
        assert!(opened_by_visible_process(local, peer).unwrap());
        // A peer that does not exist is nobody's.
        let gone = SocketAddr::new(peer.ip(), peer.port().wrapping_add(1));
        assert!(!opened_by_visible_process(local, gone).unwrap());
    }
}
