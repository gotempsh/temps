// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The facts [`super::capability::decide`] needs, read from the host: what
//! the systemd unit declares, and how much memory is left for a second
//! process.
//!
//! Every probe degrades to "unknown" rather than failing: an install whose
//! `systemctl` is missing or whose `/proc` is not mounted keeps the
//! exit-and-restart path it always had, and the capability says so.

use tracing::{debug, warn};

use super::capability::{MemoryHeadroom, SystemdNotify};

/// Read `Type=` and `NotifyAccess=` for the unit running this process.
///
/// The unit and its manager are identified from the cgroup this process
/// actually lives in, not guessed from a name: `systemctl show` on the wrong
/// unit — or against the system manager for a `--user` unit — would report
/// another service's settings.
pub(crate) async fn read_systemd_notify(
    unit: &str,
    scope: super::super::SystemdScope,
) -> Option<SystemdNotify> {
    let mut command = tokio::process::Command::new("systemctl");
    if scope == super::super::SystemdScope::User {
        command.arg("--user");
    }
    command
        .args(["show", "--property=Type", "--property=NotifyAccess", unit])
        .stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(super::super::SYSTEMCTL_SHOW_TIMEOUT, command.output()).await;
    let output = match output {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(output)) => {
            warn!(
                unit,
                code = output.status.code(),
                "Could not read the systemd unit's notify settings; an update will restart \
                 rather than hand its listeners over"
            );
            return None;
        }
        Ok(Err(error)) => {
            debug!(unit, %error, "systemctl is not available on this host");
            return None;
        }
        Err(_) => {
            warn!(
                unit,
                timeout_secs = super::super::SYSTEMCTL_SHOW_TIMEOUT.as_secs(),
                "Reading the systemd unit's notify settings timed out"
            );
            return None;
        }
    };
    parse_systemd_notify(
        &String::from_utf8_lossy(&output.stdout),
        notify_socket_set(),
    )
}

/// `Type=`/`NotifyAccess=` out of `systemctl show`'s `key=value` lines.
/// `None` when either is absent: an answer missing the property says nothing
/// about the unit, and assuming a default would be a guess.
fn parse_systemd_notify(stdout: &str, notify_socket: bool) -> Option<SystemdNotify> {
    let mut service_type = None;
    let mut notify_access = None;
    for line in stdout.lines() {
        match line.split_once('=') {
            Some(("Type", value)) => service_type = Some(value.trim().to_string()),
            Some(("NotifyAccess", value)) => notify_access = Some(value.trim().to_string()),
            _ => {}
        }
    }
    Some(SystemdNotify {
        service_type: service_type?,
        notify_access: notify_access?,
        notify_socket,
    })
}

/// Whether systemd gave this process a notification socket.
#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: NOTIFY_SOCKET is set by systemd in the service's environment before \
              any database exists, and is the only way to know whether sd_notify can be sent"
)]
pub(crate) fn notify_socket_set() -> bool {
    std::env::var_os("NOTIFY_SOCKET").is_some_and(|path| !path.is_empty())
}

/// The systemd unit running this process and the manager that owns it, read
/// from the cgroup it lives in — the same way the restart-policy check finds
/// them, so both read the unit the process is actually in rather than
/// assuming `temps.service`.
pub(crate) fn systemd_unit_name() -> Option<(String, super::super::SystemdScope)> {
    super::super::service_unit_from_cgroup(&std::fs::read_to_string("/proc/self/cgroup").ok()?)
}

/// `MemAvailable` from `/proc/meminfo` and `VmRSS` from `/proc/self/status`.
/// `None` if either is missing, which the decision treats as "too small".
pub(crate) fn read_memory_headroom() -> Option<MemoryHeadroom> {
    Some(MemoryHeadroom {
        available_bytes: meminfo_kib(
            &std::fs::read_to_string("/proc/meminfo").ok()?,
            "MemAvailable",
        )?,
        resident_bytes: meminfo_kib(&std::fs::read_to_string("/proc/self/status").ok()?, "VmRSS")?,
    })
}

/// `<key>:   <n> kB` out of a `/proc` file, in bytes.
fn meminfo_kib(contents: &str, key: &str) -> Option<u64> {
    contents.lines().find_map(|line| {
        let (name, rest) = line.split_once(':')?;
        if name.trim() != key {
            return None;
        }
        let mut fields = rest.split_whitespace();
        let value: u64 = fields.next()?.parse().ok()?;
        // Every size in these files is reported in kB; a unit-less or
        // differently-scaled value is not something to guess at.
        (fields.next()? == "kB").then_some(value * 1024)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemctl_output_yields_the_type_and_notify_access() {
        let notify = parse_systemd_notify("Type=notify\nNotifyAccess=main\n", true)
            .expect("both properties are present");
        assert_eq!(notify.service_type, "notify");
        assert_eq!(notify.notify_access, "main");
        assert!(notify.notify_socket);
        assert!(notify.accepts_main_pid());
    }

    #[test]
    fn systemctl_output_order_and_extra_properties_do_not_matter() {
        let notify = parse_systemd_notify(
            "NotifyAccess=all\nRestart=always\nType=notify\nExecStart={ path=/usr/bin/temps }\n",
            true,
        )
        .expect("both properties are present");
        assert_eq!(notify.service_type, "notify");
        assert_eq!(notify.notify_access, "all");
    }

    #[test]
    fn a_missing_property_is_not_guessed_at() {
        // `systemctl show` on an unknown unit answers with the properties it
        // knows and omits the rest. Filling in systemd's default would claim
        // the unit was read when it was not.
        assert_eq!(parse_systemd_notify("Type=notify\n", true), None);
        assert_eq!(parse_systemd_notify("NotifyAccess=main\n", true), None);
        assert_eq!(parse_systemd_notify("", true), None);
    }

    #[test]
    fn the_notify_socket_is_recorded_separately_from_the_unit() {
        let notify = parse_systemd_notify("Type=notify\nNotifyAccess=main\n", false)
            .expect("both properties are present");
        assert!(!notify.notify_socket);
        assert!(
            !notify.accepts_main_pid(),
            "a unit that declares notify but gave this process no socket cannot be notified"
        );
    }

    #[test]
    fn proc_sizes_are_read_in_kilobytes() {
        let meminfo = "MemTotal:        2041234 kB\nMemFree:          102400 kB\n\
                       MemAvailable:    1048576 kB\nBuffers:           12345 kB\n";
        assert_eq!(meminfo_kib(meminfo, "MemAvailable"), Some(1_048_576 * 1024));
        assert_eq!(meminfo_kib(meminfo, "MemTotal"), Some(2_041_234 * 1024));
        let status = "Name:\ttemps\nVmPeak:\t 1234567 kB\nVmRSS:\t  409600 kB\nThreads:\t42\n";
        assert_eq!(meminfo_kib(status, "VmRSS"), Some(409_600 * 1024));
    }

    #[test]
    fn a_size_without_the_kb_unit_is_refused() {
        // `/proc/self/status` reports `Threads:` and other counts with no
        // unit; reading one as kilobytes would invent memory that is not
        // there and let a handoff start on a host that cannot hold it.
        assert_eq!(meminfo_kib("Threads:\t42\n", "Threads"), None);
        assert_eq!(
            meminfo_kib("HugePages_Total:    0\n", "HugePages_Total"),
            None
        );
        assert_eq!(
            meminfo_kib("MemAvailable:  not-a-number kB\n", "MemAvailable"),
            None
        );
        assert_eq!(meminfo_kib("VmRSS:\n", "VmRSS"), None);
    }

    #[test]
    fn a_key_that_is_a_prefix_of_another_is_not_matched() {
        // `MemAvailable` must not be answered by `MemTotal`, and `VmRSS` must
        // not be answered by `VmRSSAnon`-style keys a newer kernel adds.
        let meminfo = "MemTotalSwap:  1024 kB\nMemAvailableHuge:  2048 kB\n";
        assert_eq!(meminfo_kib(meminfo, "MemAvailable"), None);
        assert_eq!(meminfo_kib(meminfo, "MemTotal"), None);
    }
}
