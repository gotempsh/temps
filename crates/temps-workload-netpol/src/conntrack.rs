// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Forgetting the tracked connections of a newly restricted address.
//!
//! Every direction chain in [`crate::nft`] lets established connections
//! through first, so one opened before the address had rules would outlive
//! them: the kernel's connection entry has to go. The next packet of the
//! connection then counts as new, is judged like any other, and is refused.
//! One the rules allow (see [`crate::standing`]) keeps its entry, and with it
//! its NAT mapping.
//!
//! Spoken directly to the kernel (ctnetlink): `conntrack` is a separate
//! package few hosts have. Only the wire format is here on every platform;
//! the socket is Linux.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::rule::Cidr;
use crate::standing::{Connection, Standing, StandingIndex, UNKNOWN_PROTOCOL};

const NLMSG_HEADER: usize = 16;
const NFGEN_HEADER: usize = 4;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_DUMP: u16 = 0x300;

/// Message types of the conntrack subsystem (`NFNL_SUBSYS_CTNETLINK` = 1).
const CT_NEW: u16 = 0x100;
const CT_GET: u16 = 0x101;
const CT_DELETE: u16 = 0x102;

const CTA_TUPLE_ORIG: u16 = 1;
const CTA_TUPLE_REPLY: u16 = 2;
const CTA_ID: u16 = 12;
const CTA_ZONE: u16 = 18;
const CTA_TUPLE_IP: u16 = 1;
const CTA_TUPLE_PROTO: u16 = 2;
const CTA_PROTO_NUM: u16 = 1;
const CTA_PROTO_DST_PORT: u16 = 3;
const CTA_PROTO_SRC_PORT: u16 = 2;
const CTA_IP_V4_SRC: u16 = 1;
const CTA_IP_V4_DST: u16 = 2;
const CTA_IP_V6_SRC: u16 = 3;
const CTA_IP_V6_DST: u16 = 4;
/// Strips the "nested" and "network byte order" flags of an attribute type.
const NLA_TYPE_MASK: u16 = 0x3fff;

const AF_INET: u8 = 2;
/// Linux's value; the wire format is Linux's on every platform.
const AF_INET6: u8 = 10;

/// One tracked connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Flow {
    family: u8,
    /// Who opened it, and what they dialled (before any DNAT).
    source: IpAddr,
    destination: IpAddr,
    /// Who really answers (after DNAT), and where replies go (after SNAT).
    reply_source: IpAddr,
    reply_destination: IpAddr,
    protocol: u8,
    /// The port dialled, and the one that really answers; not every protocol
    /// has them.
    destination_port: Option<u16>,
    reply_source_port: Option<u16>,
    /// The attributes that name this entry and no later one, as received.
    key: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
enum Message {
    Flow(Flow),
    Done,
    /// A netlink error; 0 is an acknowledgement.
    Error(i32),
    Other,
}

/// Which connections to forget.
#[derive(Debug, Clone, Default)]
pub struct Forget {
    /// The newly restricted addresses.
    pub addresses: BTreeSet<IpAddr>,
    /// Sources let in whatever the policy: the host's proxy and its health
    /// checks.
    pub keep: Vec<Cidr>,
    /// The rules now in force.
    pub rules: Standing,
}

impl Forget {
    /// Whether `flow` is to be forgotten: any side of it is a newly
    /// restricted address, and the rules do not let it through. Forgetting
    /// one they do would leave a reply in flight unanswered.
    fn covers(&self, flow: &Flow, rules: &StandingIndex<'_>) -> bool {
        let touched = [
            flow.source,
            flow.destination,
            flow.reply_source,
            flow.reply_destination,
        ]
        .iter()
        .any(|addr| self.addresses.contains(addr));
        let from_the_host = !self.addresses.contains(&flow.source)
            && self.keep.iter().any(|cidr| cidr.contains(flow.source));
        touched
            && !from_the_host
            && !rules.allows(&Connection {
                source: flow.source,
                dialled: flow.destination,
                dialled_port: flow.destination_port,
                receiver: flow.reply_source,
                receiver_port: flow.reply_source_port,
                protocol: flow.protocol,
            })
    }
}

fn message(kind: u16, flags: u16, family: u8, attributes: &[u8]) -> Vec<u8> {
    let length = (NLMSG_HEADER + NFGEN_HEADER + attributes.len()) as u32;
    let mut out = Vec::with_capacity(length as usize);
    out.extend_from_slice(&length.to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(&(NLM_F_REQUEST | flags).to_ne_bytes());
    // Sequence and port id: one request is in flight per socket.
    out.extend_from_slice(&[0; 8]);
    // nfgenmsg: family, version, resource id.
    out.extend_from_slice(&[family, 0, 0, 0]);
    out.extend_from_slice(attributes);
    out
}

fn dump_request(family: u8) -> Vec<u8> {
    message(CT_GET, NLM_F_DUMP, family, &[])
}

fn delete_request(flow: &Flow) -> Vec<u8> {
    message(CT_DELETE, NLM_F_ACK, flow.family, &flow.key)
}

fn aligned(length: usize) -> usize {
    (length + 3) & !3
}

/// The attributes in `data`: type, payload, and the whole attribute with its
/// header and padding. Stops at the first malformed one.
fn attributes(data: &[u8]) -> impl Iterator<Item = (u16, &[u8], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let header = rest.get(..4)?;
        let length = usize::from(u16::from_ne_bytes([header[0], header[1]]));
        let kind = u16::from_ne_bytes([header[2], header[3]]) & NLA_TYPE_MASK;
        let payload = rest.get(4..length)?;
        let whole = rest.get(..aligned(length).min(rest.len()))?;
        rest = &rest[whole.len()..];
        Some((kind, payload, whole))
    })
}

fn tuple_addresses(tuple: &[u8]) -> Option<(IpAddr, IpAddr)> {
    let (_, ip, _) = attributes(tuple).find(|(kind, _, _)| *kind == CTA_TUPLE_IP)?;
    let (mut source, mut destination) = (None, None);
    for (kind, payload, _) in attributes(ip) {
        let slot = match kind {
            CTA_IP_V4_SRC | CTA_IP_V6_SRC => &mut source,
            CTA_IP_V4_DST | CTA_IP_V6_DST => &mut destination,
            _ => continue,
        };
        *slot = if kind <= CTA_IP_V4_DST {
            <[u8; 4]>::try_from(payload)
                .ok()
                .map(|b| IpAddr::V4(Ipv4Addr::from(b)))
        } else {
            <[u8; 16]>::try_from(payload)
                .ok()
                .map(|b| IpAddr::V6(Ipv6Addr::from(b)))
        };
    }
    Some((source?, destination?))
}

/// The protocol of a tuple, and its source and destination ports.
fn tuple_protocol(tuple: &[u8]) -> Option<(u8, Option<u16>, Option<u16>)> {
    let (_, protocol, _) = attributes(tuple).find(|(kind, _, _)| *kind == CTA_TUPLE_PROTO)?;
    let (mut number, mut source, mut destination) = (None, None, None);
    for (kind, payload, _) in attributes(protocol) {
        let port = || <[u8; 2]>::try_from(payload).ok().map(u16::from_be_bytes);
        match kind {
            CTA_PROTO_NUM => number = payload.first().copied(),
            CTA_PROTO_SRC_PORT => source = port(),
            CTA_PROTO_DST_PORT => destination = port(),
            _ => {}
        }
    }
    Some((number?, source, destination))
}

fn parse_flow(body: &[u8]) -> Option<Flow> {
    let family = *body.first()?;
    let (mut original, mut reply) = (None, None);
    let (mut original_protocol, mut reply_protocol) = (None, None);
    let mut key = Vec::new();
    for (kind, payload, whole) in attributes(body.get(NFGEN_HEADER..)?) {
        match kind {
            CTA_TUPLE_ORIG => {
                original = tuple_addresses(payload);
                original_protocol = tuple_protocol(payload);
                key.extend_from_slice(whole);
            }
            CTA_TUPLE_REPLY => {
                reply = tuple_addresses(payload);
                reply_protocol = tuple_protocol(payload);
            }
            CTA_ID | CTA_ZONE => key.extend_from_slice(whole),
            _ => {}
        }
    }
    let ((source, destination), (reply_source, reply_destination)) = (original?, reply?);
    // The kernel always names them; an entry that did not is still an entry.
    let (protocol, _, destination_port) =
        original_protocol.unwrap_or((UNKNOWN_PROTOCOL, None, None));
    let (_, reply_source_port, _) = reply_protocol.unwrap_or((UNKNOWN_PROTOCOL, None, None));
    Some(Flow {
        family,
        source,
        destination,
        reply_source,
        reply_destination,
        protocol,
        destination_port,
        reply_source_port,
        key,
    })
}

/// The messages of one read.
fn messages(data: &[u8]) -> impl Iterator<Item = Message> + '_ {
    let mut rest = data;
    std::iter::from_fn(move || {
        let header = rest.get(..NLMSG_HEADER)?;
        let length = u32::from_ne_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = u16::from_ne_bytes([header[4], header[5]]);
        let body = rest.get(NLMSG_HEADER..length)?;
        rest = rest.get(aligned(length)..).unwrap_or_default();
        Some(match kind {
            CT_NEW => parse_flow(body).map_or(Message::Other, Message::Flow),
            NLMSG_DONE => Message::Done,
            NLMSG_ERROR => Message::Error(
                body.get(..4)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map_or(0, i32::from_ne_bytes),
            ),
            _ => Message::Other,
        })
    })
}

#[cfg(target_os = "linux")]
pub use linux::forget;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs::File;
    use std::io::{Error, ErrorKind, Read, Result, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    /// Longest the kernel may take to answer one read.
    const READ_TIMEOUT: Duration = Duration::from_secs(5);
    /// Longest one walk of the whole table may take, deletions included. The
    /// answer being waited for when it ends may still take [`READ_TIMEOUT`].
    const TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
    /// What the kernel fills per read of a dump, at most.
    const READ_BUFFER: usize = 64 * 1024;

    fn socket() -> Result<File> {
        // SAFETY: plain syscall; the descriptor is checked before it is owned.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_NETFILTER,
            )
        };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: `fd` is a descriptor this call just opened and owns.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        let timeout = libc::timeval {
            tv_sec: READ_TIMEOUT.as_secs() as libc::time_t,
            tv_usec: 0,
        };
        // SAFETY: the pointer and length describe `timeout`, alive for the call.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                std::ptr::from_ref(&timeout).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(Error::last_os_error());
        }
        Ok(File::from(socket))
    }

    /// Deletes one entry; `false` when it was already gone.
    fn delete(socket: &mut File, flow: &Flow) -> Result<bool> {
        socket.write_all(&delete_request(flow))?;
        let mut buffer = [0u8; 4096];
        let read = socket.read(&mut buffer)?;
        let answer = messages(&buffer[..read]).find_map(|message| match message {
            Message::Error(code) => Some(code),
            Message::Flow(_) | Message::Done | Message::Other => None,
        });
        match answer {
            Some(0) => Ok(true),
            Some(code) if -code == libc::ENOENT => Ok(false),
            Some(code) => Err(Error::from_raw_os_error(-code)),
            None => Err(Error::new(
                ErrorKind::InvalidData,
                "the kernel did not acknowledge deleting a connection",
            )),
        }
    }

    fn in_time(deadline: Instant) -> Result<()> {
        if Instant::now() > deadline {
            return Err(Error::new(
                ErrorKind::TimedOut,
                "walking the connection table took too long",
            ));
        }
        Ok(())
    }

    /// Forgets the connections `request` covers in this network namespace.
    /// Returns how many. Blocking: the whole table is walked, in constant
    /// memory.
    pub fn forget(request: &Forget) -> Result<usize> {
        let rules = request.rules.index();
        let deadline = Instant::now() + TOTAL_TIMEOUT;
        // Deletions go through their own socket: the first one is mid-dump.
        let mut deletions = socket()?;
        let mut buffer = vec![0u8; READ_BUFFER];
        let mut forgotten = 0;
        for (family, v4) in [(AF_INET, true), (AF_INET6, false)] {
            if !request.addresses.iter().any(|a| a.is_ipv4() == v4) {
                continue;
            }
            let mut dump = socket()?;
            dump.write_all(&dump_request(family))?;
            'dump: loop {
                in_time(deadline)?;
                let read = dump.read(&mut buffer)?;
                for message in messages(&buffer[..read]) {
                    match message {
                        Message::Flow(flow) if request.covers(&flow, &rules) => {
                            // One read can hold hundreds of them.
                            in_time(deadline)?;
                            forgotten += usize::from(delete(&mut deletions, &flow)?);
                        }
                        Message::Done | Message::Error(0) => break 'dump,
                        Message::Error(code) => return Err(Error::from_raw_os_error(-code)),
                        Message::Flow(_) | Message::Other => {}
                    }
                }
            }
        }
        Ok(forgotten)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::IdentityMap;
    use crate::rule::{
        Action, Direction, L4Protocol, Origin, Peer, PortRange, Profile, Rule, WorkloadPolicy,
    };
    use temps_workload::{WorkloadKind, WorkloadRef};

    fn attribute(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = ((payload.len() + 4) as u16).to_ne_bytes().to_vec();
        out.extend_from_slice(&kind.to_ne_bytes());
        out.extend_from_slice(payload);
        out.resize(aligned(out.len()), 0);
        out
    }

    /// A tuple of a TCP connection; ports as (source, destination).
    fn tuple(kind: u16, source: &str, destination: &str, ports: (u16, u16)) -> Vec<u8> {
        let octets = |s: &str| match s.parse::<IpAddr>().unwrap() {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        };
        let v6 = source.contains(':');
        let (src, dst) = if v6 {
            (CTA_IP_V6_SRC, CTA_IP_V6_DST)
        } else {
            (CTA_IP_V4_SRC, CTA_IP_V4_DST)
        };
        let mut ip = attribute(src, &octets(source));
        ip.extend(attribute(dst, &octets(destination)));
        // The kernel marks nested attributes.
        let mut inner = attribute(CTA_TUPLE_IP | 0x8000, &ip);
        let mut protocol = attribute(CTA_PROTO_NUM, &[6]);
        protocol.extend(attribute(CTA_PROTO_SRC_PORT, &ports.0.to_be_bytes()));
        protocol.extend(attribute(CTA_PROTO_DST_PORT, &ports.1.to_be_bytes()));
        inner.extend(attribute(CTA_TUPLE_PROTO | 0x8000, &protocol));
        attribute(kind | 0x8000, &inner)
    }

    /// What the kernel sends for one entry in a dump: a connection from port
    /// 40000 to port 80, published as 8080 when it was translated.
    fn entry(family: u8, original: (&str, &str), reply: (&str, &str)) -> Vec<u8> {
        let dialled = if original.1 == reply.0 { 80 } else { 8080 };
        let mut attributes = tuple(CTA_TUPLE_ORIG, original.0, original.1, (40000, dialled));
        attributes.extend(tuple(CTA_TUPLE_REPLY, reply.0, reply.1, (80, 40000)));
        attributes.extend(attribute(3, &[0, 0, 0, 1]));
        attributes.extend(attribute(CTA_ID, &[1, 2, 3, 4]));
        message(CT_NEW, 0, family, &attributes)
    }

    fn flow(original: (&str, &str), reply: (&str, &str)) -> Flow {
        match messages(&entry(AF_INET, original, reply)).next() {
            Some(Message::Flow(flow)) => flow,
            other => panic!("not a flow: {other:?}"),
        }
    }

    #[test]
    fn a_dump_is_read_entry_by_entry() {
        let mut data = entry(
            AF_INET,
            ("172.20.0.5", "198.51.100.7"),
            ("198.51.100.7", "203.0.113.4"),
        );
        data.extend(entry(
            AF_INET6,
            ("fd00::5", "fd00::9"),
            ("fd00::9", "fd00::5"),
        ));
        data.extend(message(NLMSG_DONE, 0, 0, &[]));
        let read: Vec<Message> = messages(&data).collect();
        assert_eq!(read.len(), 3);
        let Message::Flow(first) = &read[0] else {
            panic!("{read:?}")
        };
        assert_eq!(first.source.to_string(), "172.20.0.5");
        assert_eq!(first.destination.to_string(), "198.51.100.7");
        assert_eq!(first.reply_destination.to_string(), "203.0.113.4");
        assert_eq!(
            (
                first.protocol,
                first.destination_port,
                first.reply_source_port
            ),
            (6, Some(80), Some(80))
        );
        assert!(matches!(&read[1], Message::Flow(f) if f.source.to_string() == "fd00::5"));
        assert_eq!(read[2], Message::Done);
    }

    /// A deletion names the entry by its original tuple and its id, so a new
    /// connection that reuses the tuple is not the one deleted.
    #[test]
    fn a_deletion_names_exactly_the_entry_read() {
        let flow = flow(("172.20.0.5", "10.0.0.1"), ("10.0.0.1", "172.20.0.5"));
        let request = delete_request(&flow);
        assert_eq!(
            u32::from_ne_bytes(request[..4].try_into().unwrap()) as usize,
            request.len()
        );
        assert_eq!(u16::from_ne_bytes([request[4], request[5]]), CT_DELETE);
        assert_eq!(request[NLMSG_HEADER], AF_INET);
        let kinds: Vec<u16> = attributes(&request[NLMSG_HEADER + NFGEN_HEADER..])
            .map(|(kind, _, _)| kind)
            .collect();
        assert_eq!(kinds, [CTA_TUPLE_ORIG, CTA_ID]);
    }

    /// Forgets the connections of a workload at 172.20.0.5 that nothing may
    /// reach and that may reach nothing, but for `rules`.
    fn restricted(rules: Vec<Rule>) -> Forget {
        let address: IpAddr = "172.20.0.5".parse().unwrap();
        let workload = WorkloadRef::new(WorkloadKind::Sandbox, 1);
        Forget {
            addresses: BTreeSet::from([address]),
            keep: vec!["172.20.0.1/32".parse().unwrap()],
            rules: Standing::new(
                &[WorkloadPolicy {
                    subject: workload,
                    egress: Profile::Restricted,
                    ingress: Profile::Restricted,
                    rules,
                }],
                &IdentityMap::new().with(workload, address),
                &BTreeSet::from([address]),
                &[],
            ),
        }
    }

    fn allow(direction: Direction, peer: &str) -> Rule {
        Rule {
            id: 1,
            direction,
            peer: Peer::Cidr(peer.parse().unwrap()),
            ports: Some(PortRange::single(80)),
            protocol: L4Protocol::Tcp,
            action: Action::Allow,
            origin: Origin::Operator,
        }
    }

    /// Its entry holds the NAT mapping an answer on its way needs.
    #[test]
    fn a_connection_the_rules_allow_is_left_alone() {
        let forget = restricted(vec![
            allow(Direction::Ingress, "198.51.100.0/24"),
            allow(Direction::Egress, "198.51.100.0/24"),
        ]);
        let covered =
            |original, reply| forget.covers(&flow(original, reply), &forget.rules.index());
        assert!(
            !covered(
                ("198.51.100.7", "192.0.2.1"),
                ("172.20.0.5", "198.51.100.7")
            ),
            "reached through a published port"
        );
        assert!(
            !covered(
                ("172.20.0.5", "198.51.100.7"),
                ("198.51.100.7", "192.0.2.1")
            ),
            "masqueraded on its way out"
        );
        assert!(
            covered(("203.0.113.9", "192.0.2.1"), ("172.20.0.5", "203.0.113.9")),
            "the same port, from a source no rule names"
        );
        assert!(
            covered(("172.20.0.5", "203.0.113.9"), ("203.0.113.9", "192.0.2.1")),
            "to a destination no rule names"
        );
    }

    /// Without a protocol no rule can be checked, so the kernel judges it.
    #[test]
    fn an_entry_without_a_protocol_is_forgotten() {
        let ip = |source: [u8; 4], destination: [u8; 4]| {
            let mut ip = attribute(CTA_IP_V4_SRC, &source);
            ip.extend(attribute(CTA_IP_V4_DST, &destination));
            attribute(CTA_TUPLE_IP, &ip)
        };
        let (own, peer) = ([172, 20, 0, 5], [198, 51, 100, 7]);
        let mut data = attribute(CTA_TUPLE_ORIG, &ip(own, peer));
        data.extend(attribute(CTA_TUPLE_REPLY, &ip(peer, own)));
        let forget = restricted(vec![Rule {
            ports: None,
            protocol: L4Protocol::Any,
            ..allow(Direction::Egress, "198.51.100.0/24")
        }]);
        match messages(&message(CT_NEW, 0, AF_INET, &data)).next() {
            Some(Message::Flow(flow)) => {
                assert!(forget.covers(&flow, &forget.rules.index()));
            }
            other => panic!("not a flow: {other:?}"),
        }
    }

    #[test]
    fn a_connection_is_covered_from_either_end_unless_the_host_opened_it() {
        let forget = restricted(Vec::new());
        let covered =
            |original, reply| forget.covers(&flow(original, reply), &forget.rules.index());
        assert!(
            covered(("172.20.0.5", "172.20.0.9"), ("172.20.0.9", "172.20.0.5")),
            "it opened the connection"
        );
        assert!(
            covered(("172.20.0.5", "172.20.0.1"), ("172.20.0.1", "172.20.0.5")),
            "it opened a connection to the host"
        );
        assert!(
            covered(("172.20.0.9", "192.0.2.1"), ("172.20.0.5", "172.20.0.9")),
            "it was reached through a published port"
        );
        assert!(
            !covered(("172.20.0.1", "172.20.0.5"), ("172.20.0.5", "172.20.0.1")),
            "a health check or the proxy"
        );
        assert!(
            !covered(("172.20.0.8", "172.20.0.9"), ("172.20.0.9", "172.20.0.8")),
            "another workload's connection"
        );
    }

    #[test]
    fn truncated_input_is_not_read_past_its_end() {
        let data = entry(AF_INET, ("10.0.0.1", "10.0.0.2"), ("10.0.0.2", "10.0.0.1"));
        for length in 0..data.len() {
            assert_eq!(messages(&data[..length]).count(), 0, "{length} bytes");
        }
        // A message whose attributes are cut short is skipped, not misread.
        let broken = message(CT_NEW, 0, AF_INET, &[200, 0, 1, 0, 1, 2]);
        assert_eq!(messages(&broken).collect::<Vec<_>>(), [Message::Other]);
        // A length of zero ends the walk instead of repeating it.
        assert_eq!(messages(&[0; 64]).count(), 0);
    }

    #[test]
    fn an_acknowledgement_and_an_error_are_told_apart() {
        let error = |code: i32| {
            let mut data = ((NLMSG_HEADER + 4) as u32).to_ne_bytes().to_vec();
            data.extend_from_slice(&NLMSG_ERROR.to_ne_bytes());
            data.extend_from_slice(&[0; 10]);
            data.extend_from_slice(&code.to_ne_bytes());
            let first = messages(&data).next();
            first
        };
        assert_eq!(error(0), Some(Message::Error(0)));
        assert_eq!(error(-2), Some(Message::Error(-2)));
    }
}
