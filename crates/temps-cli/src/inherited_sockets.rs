// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Listening sockets this process was started with (systemd socket
//! activation, `sd_listen_fds(3)`).
//!
//! With a `.socket` unit systemd owns the console's listening sockets and
//! hands a copy to every process it starts. The port therefore never closes:
//! while one console exits and the next one boots, connections wait in the
//! kernel's accept queue and the new process answers them.
//!
//! The protocol is small. `LISTEN_PID` names the process the sockets are for,
//! `LISTEN_FDS` says how many there are, and they are file descriptors 3, 4, …
//! [`adopt`] reads it once, before any thread or child process exists, and
//! then removes the variables and marks the descriptors close-on-exec, so no
//! child ever sees either.
//!
//! Every adopted socket is kept open here for the life of the process, and
//! listeners get a duplicate. Closing such a listener stops this process
//! accepting without closing the socket. Nothing may call `shutdown()` on one:
//! that acts on the socket itself, systemd's copy included.

use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Mutex;

use tracing::{info, warn};

/// The first descriptor of the protocol (`SD_LISTEN_FDS_START`).
const FIRST_FD: RawFd = 3;

/// More sockets than any unit passes; a larger number is a corrupt variable,
/// not something to walk through descriptor by descriptor.
const MAX_FDS: u32 = 1024;

const LISTEN_PID: &str = "LISTEN_PID";
const LISTEN_FDS: &str = "LISTEN_FDS";
const LISTEN_FDNAMES: &str = "LISTEN_FDNAMES";
/// Written by newer systemd beside `LISTEN_PID`. Not read, only removed.
const LISTEN_PIDFDID: &str = "LISTEN_PIDFDID";

/// Why sockets passed to this process could not be used. Never fatal: the
/// server logs it and binds its own listeners.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum InheritedSocketError {
    #[error("{variable}='{value}' is not a valid number, so the sockets it announces are ignored")]
    BadNumber {
        variable: &'static str,
        value: String,
    },
    #[error("LISTEN_FDS={count} is more than the {MAX_FDS} sockets a process can be passed, so they are ignored")]
    TooMany { count: u32 },
    #[error(
        "LISTEN_FDS announces sockets for process {announced}, but this is process {own}, so they \
         are ignored. Start temps directly from ExecStart=, not through a shell or a wrapper that \
         does not `exec` it"
    )]
    OtherProcess { announced: u32, own: u32 },
    #[error("inherited file descriptor {fd} is not usable as a console listener: {reason}")]
    NotATcpListener { fd: RawFd, reason: String },
}

/// The variables of the protocol, as found in the environment.
#[derive(Debug, Default, Clone)]
struct ListenVariables {
    pid: Option<String>,
    fds: Option<String>,
}

/// Which descriptors the variables announce to the process `own_pid`.
fn announced_fds(
    variables: &ListenVariables,
    own_pid: u32,
) -> Result<Vec<RawFd>, InheritedSocketError> {
    let (Some(pid), Some(fds)) = (&variables.pid, &variables.fds) else {
        return Ok(Vec::new());
    };
    let count: u32 = parse_number(LISTEN_FDS, fds)?;
    let pid: u32 = parse_number(LISTEN_PID, pid)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    if pid != own_pid {
        return Err(InheritedSocketError::OtherProcess {
            announced: pid,
            own: own_pid,
        });
    }
    if count > MAX_FDS {
        return Err(InheritedSocketError::TooMany { count });
    }
    Ok((FIRST_FD..).take(count as usize).collect())
}

fn parse_number(variable: &'static str, value: &str) -> Result<u32, InheritedSocketError> {
    value.parse().map_err(|_| InheritedSocketError::BadNumber {
        variable,
        value: value.chars().take(32).collect(),
    })
}

/// One adopted socket.
#[derive(Debug)]
struct InheritedSocket {
    /// Kept for the life of the process; listeners get a duplicate.
    listener: TcpListener,
    address: SocketAddr,
    /// An IPv6 socket that takes no IPv4 connections (`BindIPv6Only=` in the
    /// `.socket` unit).
    ipv6_only: bool,
    /// A listener was made from it.
    taken: bool,
}

/// The adopted sockets, and how they answer for an address.
#[derive(Debug, Default)]
struct Registry {
    sockets: Vec<InheritedSocket>,
    problems: Vec<InheritedSocketError>,
}

impl Registry {
    const fn new() -> Self {
        Self {
            sockets: Vec::new(),
            problems: Vec::new(),
        }
    }

    fn adopt(&mut self, fds: impl IntoIterator<Item = RawFd>) {
        for fd in fds {
            match adopt_fd(fd) {
                Ok(socket) => self.sockets.push(socket),
                Err(problem) => self.problems.push(problem),
            }
        }
    }

    /// A listener on the unused socket whose address is one of `addresses`.
    fn take(&mut self, addresses: &[SocketAddr]) -> Option<std::io::Result<TcpListener>> {
        self.take_where(|socket| addresses.iter().any(|asked| same(asked, socket)))
            .map(|(listener, _)| listener)
    }

    /// A listener on an unused socket that occupies one of `addresses`
    /// without being equal to it, such as `[::]:8081` for `0.0.0.0:8081`.
    fn take_overlapping(
        &mut self,
        addresses: &[SocketAddr],
    ) -> Option<(std::io::Result<TcpListener>, SocketAddr)> {
        self.take_where(|socket| addresses.iter().any(|asked| overlap(asked, socket)))
    }

    fn take_where(
        &mut self,
        matches: impl Fn(&InheritedSocket) -> bool,
    ) -> Option<(std::io::Result<TcpListener>, SocketAddr)> {
        let socket = self
            .sockets
            .iter_mut()
            .find(|socket| !socket.taken && matches(socket))?;
        socket.taken = true;
        Some((socket.listener.try_clone(), socket.address))
    }

    /// Which of `listeners`, each the addresses one console listener is
    /// configured for, get an inherited socket once all of them are bound:
    /// one each, on exactly the address or else on one that overlaps it
    /// ([`Self::take`], [`Self::take_overlapping`]).
    fn covers(&self, listeners: &[Vec<SocketAddr>]) -> Vec<bool> {
        let mut free: Vec<&InheritedSocket> = self.sockets.iter().collect();
        let mut covered = vec![false; listeners.len()];
        for matches in [same, overlap] {
            for (covered, asked) in covered.iter_mut().zip(listeners) {
                if *covered {
                    continue;
                }
                let found = free
                    .iter()
                    .position(|socket| asked.iter().any(|asked| matches(asked, socket)));
                if let Some(found) = found {
                    free.swap_remove(found);
                    *covered = true;
                }
            }
        }
        covered
    }

    fn unused(&self) -> Vec<SocketAddr> {
        self.sockets
            .iter()
            .filter(|socket| !socket.taken)
            .map(|socket| socket.address)
            .collect()
    }
}

/// Same IP and port. The IPv6 flow label is not part of an address an
/// operator writes, and a scope only counts when both sides name one.
fn same(asked: &SocketAddr, socket: &InheritedSocket) -> bool {
    let inherited = &socket.address;
    let scopes_agree = match (asked, inherited) {
        (SocketAddr::V6(asked), SocketAddr::V6(inherited)) => {
            asked.scope_id() == 0
                || inherited.scope_id() == 0
                || asked.scope_id() == inherited.scope_id()
        }
        _ => true,
    };
    asked.port() == inherited.port() && asked.ip() == inherited.ip() && scopes_agree
}

/// Whether `socket` can keep this process from binding `asked`.
fn overlap(asked: &SocketAddr, socket: &InheritedSocket) -> bool {
    let inherited = &socket.address;
    if socket.ipv6_only && asked.ip().to_canonical().is_ipv4() {
        return false;
    }
    // `[::]` also takes the IPv4 connections of its port; `0.0.0.0` takes
    // only those.
    let covers = |wildcard: std::net::IpAddr, other: std::net::IpAddr| {
        wildcard.is_unspecified()
            && (wildcard.is_ipv6() || other.to_canonical().is_ipv4() || other.is_unspecified())
    };
    let (asked_ip, inherited_ip) = (asked.ip(), inherited.ip());
    asked.port() == inherited.port()
        && (covers(asked_ip, inherited_ip)
            || covers(inherited_ip, asked_ip)
            || asked_ip.to_canonical() == inherited_ip.to_canonical())
}

/// Take ownership of an inherited descriptor: make sure it is a listening TCP
/// socket, close-on-exec and non-blocking.
fn adopt_fd(fd: RawFd) -> Result<InheritedSocket, InheritedSocketError> {
    let unusable = |reason: String| InheritedSocketError::NotATcpListener { fd, reason };
    // SAFETY: `F_GETFD` only reads the flags of a descriptor number and fails
    // with `EBADF` when it is not open.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(unusable(std::io::Error::last_os_error().to_string()));
    }
    // SAFETY: the descriptor is open (checked above), and whoever started this
    // process passed it to be owned by this process. `adopt` and
    // `adopt_handed_over` run once each, so nothing else owns it.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `owned` is an open descriptor; `F_SETFD` changes only its flags.
    if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(unusable(std::io::Error::last_os_error().to_string()));
    }
    if !is_listening(&owned).map_err(|error| unusable(error.to_string()))? {
        return Err(unusable(
            "it is not a listening stream socket (the .socket unit needs ListenStream= and \
             Accept=no)"
                .to_string(),
        ));
    }
    let listener = TcpListener::from(owned);
    let address = listener.local_addr().map_err(|_| {
        unusable("it does not listen on an IP address and port (is it a unix socket?)".to_string())
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|error| unusable(error.to_string()))?;
    let ipv6_only = address.is_ipv6()
        && socket_option(&listener, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY)
            .map_err(|error| unusable(error.to_string()))?
            != 0;
    Ok(InheritedSocket {
        listener,
        address,
        ipv6_only,
        taken: false,
    })
}

fn is_listening(socket: &OwnedFd) -> std::io::Result<bool> {
    if socket_option(socket, libc::SOL_SOCKET, libc::SO_TYPE)? != libc::SOCK_STREAM {
        return Ok(false);
    }
    match socket_option(socket, libc::SOL_SOCKET, libc::SO_ACCEPTCONN) {
        Ok(accepting) => Ok(accepting != 0),
        // macOS does not answer this question; a stream socket that is not
        // listening shows when the first connection is accepted.
        Err(error) if error.raw_os_error() == Some(libc::ENOPROTOOPT) => Ok(true),
        Err(error) => Err(error),
    }
}

fn socket_option(
    socket: &impl AsRawFd,
    level: libc::c_int,
    option: libc::c_int,
) -> std::io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `value` and `length` are valid for writes for the duration of
    // the call, and `length` is the size of `value`.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            level,
            option,
            (&raw mut value).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(value)
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Adopt the sockets this process was started with and remove every trace of
/// them that a child process could inherit.
///
/// Call once, first thing: it changes the environment, and it owns
/// descriptors 3 and up, which anything opened earlier could occupy.
#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: LISTEN_PID/LISTEN_FDS are set by systemd to pass listening sockets, not configuration"
)]
pub(crate) fn adopt() {
    let variables = ListenVariables {
        pid: std::env::var(LISTEN_PID).ok(),
        fds: std::env::var(LISTEN_FDS).ok(),
    };
    // Removed even when they are for another process or malformed: no child of
    // this process may take them for its own.
    for variable in [LISTEN_PID, LISTEN_FDS, LISTEN_FDNAMES, LISTEN_PIDFDID] {
        std::env::remove_var(variable);
    }
    let mut registry = registry();
    match announced_fds(&variables, std::process::id()) {
        Ok(fds) => registry.adopt(fds),
        Err(problem) => registry.problems.push(problem),
    }
}

/// Adopt sockets the previous version of this process passed on in a
/// self-update handoff (ADR-130), which names them by descriptor number.
pub(crate) fn adopt_handed_over(fds: &[RawFd]) {
    let mut registry = registry();
    registry.adopt(fds.iter().copied().filter(|fd| *fd >= FIRST_FD));
    drop(registry);
    report(true);
}

/// The descriptors to pass to a successor in a self-update handoff.
pub(crate) fn descriptors() -> Vec<RawFd> {
    registry()
        .sockets
        .iter()
        .map(|socket| socket.listener.as_raw_fd())
        .collect()
}

/// Log what was adopted. Separate from [`adopt`], which runs before logging
/// is set up. `used` is whether this command serves the console at all.
pub(crate) fn report(used: bool) {
    let mut registry = registry();
    for problem in std::mem::take(&mut registry.problems) {
        warn!("Socket activation: {problem}");
    }
    for socket in &registry.sockets {
        if used {
            info!(address = %socket.address, "Inherited a listening socket from the service manager");
        } else {
            warn!(
                address = %socket.address,
                "This process was passed a listening socket, but only `temps serve` uses inherited \
                 sockets. Connections to that address are not answered: check which service the \
                 .socket unit activates"
            );
        }
    }
}

/// Log every inherited socket no console listener uses. Connections to one
/// are accepted by the kernel and then never answered, which without this
/// line looks like a hanging server.
pub(crate) fn report_unused(configured: &[&str]) {
    for address in registry().unused() {
        warn!(
            address = %address,
            configured = ?configured,
            "An inherited listening socket matches none of this server's console addresses, so \
             connections to it are not answered. Make ListenStream= in the .socket unit equal to \
             the console address flags"
        );
    }
}

/// The addresses `address` stands for. Empty when it does not resolve, which
/// the caller's own bind then reports.
pub(crate) async fn resolve(address: &str) -> Vec<SocketAddr> {
    if registry().sockets.is_empty() {
        // Nothing to compare with: not worth a lookup.
        return Vec::new();
    }
    tokio::net::lookup_host(address)
        .await
        .map(Iterator::collect)
        .unwrap_or_default()
}

/// The inherited socket on exactly one of `addresses`, ready to listen.
pub(crate) fn take(addresses: &[SocketAddr]) -> Option<std::io::Result<TcpListener>> {
    registry().take(addresses)
}

/// The inherited socket that keeps `addresses` from being bound, with the
/// address it is on.
pub(crate) fn take_overlapping(
    addresses: &[SocketAddr],
) -> Option<(std::io::Result<TcpListener>, SocketAddr)> {
    registry().take_overlapping(addresses)
}

/// Which of the console's `addresses` have no inherited socket, so close
/// while the console restarts. Empty when every one of them is covered.
pub(crate) fn not_inherited<'a>(addresses: &[&'a str]) -> Vec<&'a str> {
    let registry = registry();
    if registry.sockets.is_empty() {
        // Nothing to compare with: not worth a lookup.
        return addresses.to_vec();
    }
    let resolved: Vec<Vec<SocketAddr>> = addresses
        .iter()
        .map(|address| {
            address
                .to_socket_addrs()
                .map(Iterator::collect)
                .unwrap_or_default()
        })
        .collect();
    addresses
        .iter()
        .zip(registry.covers(&resolved))
        .filter(|(_, covered)| !covered)
        .map(|(address, _)| *address)
        .collect()
}

/// Make `command` pass the descriptors in `fds` on to the process it starts.
/// They keep their numbers; every other descriptor stays close-on-exec.
pub(crate) fn pass_on(command: &mut tokio::process::Command, fds: Vec<RawFd>) {
    if fds.is_empty() {
        return;
    }
    // SAFETY: the closure runs in the child between fork and exec and calls
    // only `fcntl`, which is async-signal-safe. It allocates nothing: `fds` was
    // moved in beforehand and is only read.
    unsafe {
        command.pre_exec(move || {
            for fd in &fds {
                if libc::fcntl(*fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::IntoRawFd;

    fn variables(pid: &str, fds: &str) -> ListenVariables {
        ListenVariables {
            pid: Some(pid.to_string()),
            fds: Some(fds.to_string()),
        }
    }

    /// A registry holding fresh listeners on `addresses`.
    fn registry_with(addresses: &[&str]) -> Registry {
        let mut registry = Registry::new();
        registry.adopt(
            addresses
                .iter()
                .map(|address| TcpListener::bind(address).unwrap().into_raw_fd()),
        );
        assert_eq!(registry.problems, []);
        registry
    }

    #[test]
    fn the_announced_descriptors_start_at_three() {
        assert_eq!(announced_fds(&variables("42", "1"), 42), Ok(vec![3]));
        assert_eq!(announced_fds(&variables("42", "3"), 42), Ok(vec![3, 4, 5]));
    }

    #[test]
    fn a_process_started_without_sockets_has_none() {
        assert_eq!(
            announced_fds(&ListenVariables::default(), 42),
            Ok(Vec::new())
        );
        let only_count = ListenVariables {
            pid: None,
            fds: Some("2".to_string()),
        };
        assert_eq!(announced_fds(&only_count, 42), Ok(Vec::new()));
        assert_eq!(announced_fds(&variables("42", "0"), 42), Ok(Vec::new()));
    }

    #[test]
    fn sockets_for_another_process_are_not_taken() {
        assert_eq!(
            announced_fds(&variables("41", "1"), 42),
            Err(InheritedSocketError::OtherProcess {
                announced: 41,
                own: 42
            })
        );
    }

    #[test]
    fn malformed_numbers_are_reported_and_take_nothing() {
        for (pid, fds, variable) in [
            ("42", "two", LISTEN_FDS),
            ("42", "-1", LISTEN_FDS),
            ("42", "", LISTEN_FDS),
            ("42", "99999999999999999999", LISTEN_FDS),
            ("abc", "1", LISTEN_PID),
        ] {
            let error = announced_fds(&variables(pid, fds), 42).unwrap_err();
            assert!(
                matches!(&error, InheritedSocketError::BadNumber { variable: named, .. } if *named == variable),
                "{pid}/{fds}: {error}"
            );
        }
        assert_eq!(
            announced_fds(&variables("42", "4000000000"), 42),
            Err(InheritedSocketError::TooMany {
                count: 4_000_000_000
            })
        );
    }

    #[test]
    fn an_ipv4_socket_answers_for_its_address_only_and_once() {
        let mut registry = registry_with(&["127.0.0.1:0"]);
        let address = registry.sockets[0].address;
        let other_port = SocketAddr::new(address.ip(), address.port().wrapping_add(1));
        let other_host = SocketAddr::new([127, 0, 0, 2].into(), address.port());

        assert!(registry.take(&[other_port, other_host]).is_none());
        assert_eq!(registry.unused(), [address]);

        let listener = registry.take(&[other_port, address]).unwrap().unwrap();
        assert_eq!(listener.local_addr().unwrap(), address);
        assert!(registry.unused().is_empty());
        assert!(registry.take(&[address]).is_none(), "one listener each");
    }

    #[test]
    fn an_ipv6_socket_answers_for_its_address_only() {
        if TcpListener::bind("[::1]:0").is_err() {
            eprintln!("skipped: this machine has no IPv6 loopback");
            return;
        }
        let mut registry = registry_with(&["[::1]:0"]);
        let address = registry.sockets[0].address;
        let v4: SocketAddr = ([127, 0, 0, 1], address.port()).into();

        assert!(registry.take(&[v4]).is_none());
        assert!(registry.take_overlapping(&[v4]).is_none());
        assert_eq!(registry.covers(&[vec![v4, address]]), [true]);
        assert!(registry.take(&[address]).is_some());
    }

    #[test]
    fn a_wildcard_socket_overlaps_a_specific_address_but_is_not_equal_to_it() {
        // Only the address matters here, not what the socket is bound to.
        let on = |address: &str, ipv6_only| InheritedSocket {
            listener: TcpListener::bind("127.0.0.1:0").unwrap(),
            address: address.parse().unwrap(),
            ipv6_only,
            taken: false,
        };
        let asked = |address: &str| address.parse::<SocketAddr>().unwrap();
        let wildcard = on("0.0.0.0:8081", false);
        let dual_stack = on("[::]:8081", false);
        let ipv6_only = on("[::]:8081", true);
        let mapped = on("[::ffff:127.0.0.1]:8081", false);

        assert!(!same(&asked("127.0.0.1:8081"), &wildcard));
        assert!(overlap(&asked("127.0.0.1:8081"), &wildcard));
        assert!(overlap(&asked("0.0.0.0:8081"), &dual_stack));
        assert!(overlap(&asked("127.0.0.1:8081"), &dual_stack));
        assert!(overlap(&asked("127.0.0.1:8081"), &mapped));
        assert!(!overlap(&asked("[::1]:8081"), &wildcard));
        assert!(!overlap(&asked("192.0.2.1:8081"), &mapped));
        assert!(!overlap(&asked("0.0.0.0:8082"), &wildcard));

        // It takes no IPv4 connection, so it answers for no IPv4 address.
        assert!(!overlap(&asked("127.0.0.1:8081"), &ipv6_only));
        assert!(!overlap(&asked("0.0.0.0:8081"), &ipv6_only));
        assert!(overlap(&asked("[::1]:8081"), &ipv6_only));
    }

    #[test]
    fn an_ipv6_only_socket_is_recognised() {
        for ipv6_only in [false, true] {
            // SAFETY: opens a socket this test owns.
            let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_STREAM, 0) };
            if fd < 0 {
                eprintln!("skipped: this machine has no IPv6");
                return;
            }
            // SAFETY: `fd` was just opened and nothing else owns it.
            let socket = unsafe { OwnedFd::from_raw_fd(fd) };
            let value = libc::c_int::from(ipv6_only);
            // SAFETY: `value` outlives the call and its size is given.
            let set = unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::IPPROTO_IPV6,
                    libc::IPV6_V6ONLY,
                    (&raw const value).cast(),
                    std::mem::size_of_val(&value) as libc::socklen_t,
                )
            };
            assert_eq!(set, 0);
            // Listening without `bind` picks a port on `[::]`.
            // SAFETY: `socket` is an open stream socket.
            assert_eq!(unsafe { libc::listen(socket.as_raw_fd(), 1) }, 0);

            let adopted = adopt_fd(socket.into_raw_fd()).unwrap();
            assert_eq!(adopted.ipv6_only, ipv6_only);
        }
    }

    /// The console serves on an overlapping socket too, so requests to that
    /// address wait like those to an equal one.
    #[test]
    fn a_wider_socket_covers_an_address_like_an_equal_one_but_only_one() {
        let registry = registry_with(&["0.0.0.0:0", "127.0.0.1:0"]);
        let ports = [0, 1].map(|index| registry.sockets[index].address.port());
        let at = |host: [u8; 4], port: u16| vec![SocketAddr::from((host, port))];

        assert_eq!(registry.covers(&[at([127, 0, 0, 1], ports[0])]), [true]);
        assert_eq!(
            registry.covers(&[
                at([127, 0, 0, 1], ports[0]),
                // The equal one gets the socket, whatever the order.
                at([0, 0, 0, 0], ports[0]),
                at([127, 0, 0, 1], ports[1]),
                at([127, 0, 0, 2], ports[1]),
                Vec::new(),
            ]),
            [false, true, true, false, false]
        );
    }

    #[test]
    fn closing_a_listener_leaves_the_inherited_socket_open() {
        let mut registry = registry_with(&["127.0.0.1:0"]);
        let address = registry.sockets[0].address;
        drop(registry.take(&[address]).unwrap().unwrap());

        std::net::TcpStream::connect(address)
            .expect("the connection must wait in the queue, not be refused");
    }

    #[test]
    fn an_adopted_socket_is_close_on_exec_and_non_blocking() {
        let plain = TcpListener::bind("127.0.0.1:0").unwrap();
        let fd = plain.into_raw_fd();
        // As a descriptor arrives from the service manager.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);

        let socket = adopt_fd(fd).unwrap();

        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(status & libc::O_NONBLOCK, 0);
        drop(socket);
    }

    #[test]
    fn a_descriptor_that_is_not_a_tcp_listener_is_reported() {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let unix = std::os::unix::net::UnixListener::bind(dir.path().join("s")).unwrap();

        let mut registry = Registry::new();
        registry.adopt([udp.into_raw_fd(), unix.into_raw_fd(), RawFd::MAX]);

        assert!(registry.sockets.is_empty());
        assert_eq!(registry.problems.len(), 3, "{:?}", registry.problems);
    }
}
