// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The two `sd_notify(3)` messages a handoff needs: `READY=1` once this
//! process is serving, and `MAINPID=<successor>` to move the unit onto the
//! process that now holds the public sockets (ADR-130).
//!
//! Written here rather than taken from a crate: it is one datagram on a unix
//! socket whose address systemd put in the environment, and the repository's
//! dependency rule asks for the standard library first.

use std::path::Path;

use tracing::{debug, warn};

/// Send `state` to `$NOTIFY_SOCKET`.
///
/// `Ok(false)` means systemd gave this process no socket, which is the normal
/// case on a unit that is not `Type=notify` — not an error, just nothing to
/// send to. An error is a socket that exists and would not take the message,
/// which the caller must not treat as a delivered notification.
pub(crate) fn notify(state: &str) -> std::io::Result<bool> {
    let Some(address) = notify_socket() else {
        debug!(
            state,
            "No NOTIFY_SOCKET in this process's environment; not notifying systemd"
        );
        return Ok(false);
    };
    send_datagram(&address, state.as_bytes())?;
    debug!(state, "Notified systemd");
    Ok(true)
}

/// Tell systemd the unit's main process is now `pid`.
///
/// Returns whether systemd was actually told. The caller must not exit on a
/// `false` or an error: the unit would still be tracking this process, and
/// exiting would take the unit (and with it the successor's cgroup) down.
pub(crate) fn notify_main_pid(pid: u32) -> std::io::Result<bool> {
    notify(&format!("MAINPID={pid}"))
}

/// Tell systemd this process finished starting. A no-op where the unit is not
/// `Type=notify`; a `Type=notify` unit that never gets it is killed after
/// `TimeoutStartSec`, so a failure here is logged loudly.
pub(crate) fn notify_ready() {
    match notify("READY=1") {
        Ok(true) => debug!("Told systemd the server is ready"),
        Ok(false) => {}
        Err(error) => warn!(
            %error,
            "Could not tell systemd the server is ready; a Type=notify unit will consider the \
             start to have timed out"
        ),
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: NOTIFY_SOCKET is systemd's own channel, exported into the service's \
              environment before any database connection exists"
)]
fn notify_socket() -> Option<std::ffi::OsString> {
    std::env::var_os("NOTIFY_SOCKET").filter(|address| !address.is_empty())
}

/// One datagram to `address`, which is either a filesystem path or, when it
/// begins with `@`, an abstract socket name (systemd's own notation).
fn send_datagram(address: &std::ffi::OsStr, payload: &[u8]) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = address.as_bytes();
    let socket = std::os::unix::net::UnixDatagram::unbound()?;
    match bytes.first() {
        // Abstract namespace: the name is the bytes after the '@', with a
        // leading NUL. `UnixDatagram::send_to` cannot address one, so the
        // sockaddr is built directly.
        Some(b'@') => send_to_abstract(&socket, &bytes[1..], payload),
        _ => socket.send_to(payload, Path::new(address)).map(drop),
    }
}

#[cfg(target_os = "linux")]
fn send_to_abstract(
    socket: &std::os::unix::net::UnixDatagram,
    name: &[u8],
    payload: &[u8],
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let mut sockaddr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    sockaddr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // One leading NUL marks the abstract namespace; the name follows it and
    // is NOT NUL-terminated, so the length carries it.
    if name.len() + 1 > sockaddr.sun_path.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "NOTIFY_SOCKET names an abstract socket of {} bytes, more than the {} a unix \
                 address holds",
                name.len(),
                sockaddr.sun_path.len() - 1
            ),
        ));
    }
    for (slot, byte) in sockaddr.sun_path[1..].iter_mut().zip(name) {
        *slot = *byte as libc::c_char;
    }
    let address_len = std::mem::size_of::<libc::sa_family_t>() + 1 + name.len();
    // SAFETY: `sockaddr` is a fully initialised `sockaddr_un` of `address_len`
    // valid bytes, `payload` is a live slice of its own length, and the fd is
    // owned by `socket` for the duration of the call.
    let sent = unsafe {
        libc::sendto(
            socket.as_raw_fd(),
            payload.as_ptr().cast(),
            payload.len(),
            0,
            std::ptr::addr_of!(sockaddr).cast(),
            address_len as libc::socklen_t,
        )
    };
    if sent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn send_to_abstract(
    _socket: &std::os::unix::net::UnixDatagram,
    _name: &[u8],
    _payload: &[u8],
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "abstract unix sockets exist on Linux only",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_socket_receives_the_state_verbatim() {
        let dir = std::env::temp_dir().join(format!("temps-sd-notify-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create the test socket directory");
        let path = dir.join("notify");
        let listener =
            std::os::unix::net::UnixDatagram::bind(&path).expect("bind the stand-in for systemd");

        send_datagram(path.as_os_str(), b"MAINPID=4242").expect("send the notification");

        let mut buf = [0u8; 64];
        let read = listener.recv(&mut buf).expect("receive the notification");
        assert_eq!(&buf[..read], b"MAINPID=4242");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_abstract_socket_receives_the_state_too() {
        // systemd addresses system units' notify socket abstractly on many
        // distributions, so a handoff that only spoke to path sockets would
        // silently never move the unit's main PID.
        use std::os::linux::net::SocketAddrExt;

        let name = format!("temps-sd-notify-{}", uuid::Uuid::new_v4());
        let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
            .expect("an abstract address");
        let listener = std::os::unix::net::UnixDatagram::bind_addr(&address)
            .expect("bind the stand-in for systemd");

        send_datagram(
            std::ffi::OsString::from(format!("@{name}")).as_os_str(),
            b"READY=1",
        )
        .expect("send the notification");

        let mut buf = [0u8; 64];
        let read = listener.recv(&mut buf).expect("receive the notification");
        assert_eq!(&buf[..read], b"READY=1");
    }

    #[test]
    fn an_over_long_abstract_name_is_refused_rather_than_truncated() {
        // A truncated name would address a different socket, or none.
        let name = "x".repeat(200);
        let error = send_datagram(
            std::ffi::OsString::from(format!("@{name}")).as_os_str(),
            b"READY=1",
        )
        .expect_err("an address that does not fit is refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
