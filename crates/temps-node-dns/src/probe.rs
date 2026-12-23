// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Readiness probe for a running resolver.
//!
//! A resolver's address is only handed to containers once it answers this
//! probe: a fixed TXT marker served from the resolver's own zone, asked over
//! UDP with a one-second deadline. Task liveness alone is not enough -- a
//! resolver whose socket stopped answering would otherwise stay published,
//! and every container created meanwhile would pay a timeout per lookup.

use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicU16, Ordering},
    OnceLock,
};
use std::time::Duration;

use hickory_proto::{
    op::{Message, MessageType, OpCode, Query, ResponseCode},
    rr::{DNSClass, Name, RData, RecordType},
};

/// Which Temps resolver answered the readiness marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerResponder {
    /// A node agent's or the control plane's own resolver.
    Primary,
    /// A node's standby resolver, answering on the agent's address while
    /// the agent does not ([`crate::STANDBY_MARKER_VALUE`]).
    Standby,
}

/// How many times [`probe_agent_resolver`] asks, and how long in all.
const AGENT_PROBE_ATTEMPTS: usize = 16;
const AGENT_PROBE_DEADLINE: Duration = Duration::from_secs(3);

/// Whether the resolver at `address` answers the readiness marker
/// ([`crate::RESOLVER_MARKER_NAME`]) authoritatively within one second:
/// the agent's or control plane's own resolver, or a node's standby
/// answering in the agent's place. Either serves the address.
pub async fn probe_resolver(address: SocketAddr) -> bool {
    let bind_address = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = match tokio::net::UdpSocket::bind(bind_address).await {
        Ok(socket) => socket,
        Err(_) => return false,
    };
    probe_resolver_from(socket, address).await
}

/// [`probe_resolver`] sent from an already bound `socket`, e.g. one created
/// inside a container's network namespace. A probe from this host arrives on
/// loopback, so it proves the listener answers but not that containers can
/// reach it through the host firewall; one from a container does.
pub async fn probe_resolver_from(socket: tokio::net::UdpSocket, address: SocketAddr) -> bool {
    probe_responder(socket, address).await.is_some()
}

/// Whether the agent's own resolver at `address` answers, not the node's
/// standby. Both may hold the address at once (each binds it with
/// `SO_REUSEPORT` during a handover), and the kernel hands each query to
/// one of them by its source port: a reply from the standby says nothing
/// about the agent's socket. So the probe asks again from a new port, up to
/// [`AGENT_PROBE_ATTEMPTS`] times within [`AGENT_PROBE_DEADLINE`], and
/// passes only on the agent's own marker. Outside a handover only one of
/// the two answers, and the first reply decides.
pub async fn probe_agent_resolver(address: SocketAddr) -> bool {
    let bind_address = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let deadline = tokio::time::Instant::now() + AGENT_PROBE_DEADLINE;
    for _ in 0..AGENT_PROBE_ATTEMPTS {
        let Ok(socket) = tokio::net::UdpSocket::bind(bind_address).await else {
            return false;
        };
        match tokio::time::timeout_at(deadline, probe_responder(socket, address)).await {
            Ok(Some(MarkerResponder::Primary)) => return true,
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Ask `address` for the readiness marker from `socket`, and say which
/// resolver answered, if one did.
async fn probe_responder(
    socket: tokio::net::UdpSocket,
    address: SocketAddr,
) -> Option<MarkerResponder> {
    if socket.connect(address).await.is_err() {
        return None;
    }
    static NEXT_ID: OnceLock<AtomicU16> = OnceLock::new();
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            (duration.as_nanos() as u16) ^ std::process::id() as u16
        });
    let id = NEXT_ID
        .get_or_init(|| AtomicU16::new(seed))
        .fetch_add(1, Ordering::Relaxed);
    let mut marker_name = match Name::from_ascii(crate::RESOLVER_MARKER_NAME) {
        Ok(name) => name,
        Err(_) => return None,
    };
    // Wire-decoded names are absolute; compare against an absolute question.
    marker_name.set_fqdn(true);
    let mut query = Message::new(id, MessageType::Query, OpCode::Query);
    query.add_query(Query::query(marker_name.clone(), RecordType::TXT));
    let wire = match query.to_vec() {
        Ok(wire) => wire,
        Err(_) => return None,
    };
    if socket.send(&wire).await.is_err() {
        return None;
    }
    let mut response = [0u8; 512];
    let received =
        match tokio::time::timeout(Duration::from_secs(1), socket.recv(&mut response)).await {
            Ok(Ok(received)) => received,
            _ => return None,
        };
    let Ok(response) = Message::from_vec(&response[..received]) else {
        return None;
    };
    let metadata = response.metadata;
    let question_matches = response.queries.as_slice().first().is_some_and(|question| {
        response.queries.len() == 1
            && question.name() == &marker_name
            && question.query_type() == RecordType::TXT
            && question.query_class() == DNSClass::IN
    });
    let responder = response.answers.as_slice().first().and_then(|answer| {
        let valid = response.answers.len() == 1
            && answer.name == marker_name
            && answer.record_type() == RecordType::TXT
            && answer.dns_class == DNSClass::IN;
        match &answer.data {
            RData::TXT(txt) if valid && txt.txt_data.len() == 1 => {
                let value = txt.txt_data[0].as_ref();
                if value == crate::RESOLVER_MARKER_VALUE.as_bytes() {
                    Some(MarkerResponder::Primary)
                } else if value == crate::STANDBY_MARKER_VALUE.as_bytes() {
                    Some(MarkerResponder::Standby)
                } else {
                    None
                }
            }
            _ => None,
        }
    });
    let valid = metadata.id == id
        && metadata.message_type == MessageType::Response
        && metadata.op_code == OpCode::Query
        && metadata.authoritative
        && !metadata.truncation
        && metadata.response_code == ResponseCode::NoError
        && response.authorities.is_empty()
        && response.additionals.is_empty()
        && question_matches;
    responder.filter(|_| valid)
}
