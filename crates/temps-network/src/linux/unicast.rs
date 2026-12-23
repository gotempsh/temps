// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Runs the overlay unicast plans of [`crate::overlay_unicast`] against the
//! host kernel.

use crate::error::NetworkError;
use crate::overlay_unicast::{self, Devices, KernelCommand};
use ipnet::Ipv4Net;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::{debug, info};

/// How long one `ip` or `bridge` command may take. Each is a single netlink
/// request that answers in milliseconds; one still running after this is
/// stuck, and holding bootstrap or a peer update behind it would stall the
/// node's overlay.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Run `commands` in order, stopping at the first failure. A delete whose
/// object is already gone counts as done.
pub async fn apply(commands: &[KernelCommand]) -> crate::Result<()> {
    for command in commands {
        run(command).await?;
    }
    Ok(())
}

/// Give the bridge its subnet-derived MAC unless it already has it. The
/// kernel announces the change with a gratuitous ARP (`arp_notify`), so
/// local containers move their gateway entry to the new MAC at once.
pub async fn ensure_bridge_mac(devices: Devices<'_>, local_cidr: Ipv4Net) -> crate::Result<()> {
    let path = format!("/sys/class/net/{}/address", devices.bridge);
    let current = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| NetworkError::Io {
            op: "read_bridge_mac",
            path: path.clone(),
            reason: e.to_string(),
        })?;
    let Some(command) = overlay_unicast::bridge_mac_update(devices, local_cidr, &current) else {
        return Ok(());
    };
    super::sysctl::enable_arp_notify(devices.bridge)?;
    run(&command).await?;
    info!(
        bridge = %devices.bridge,
        previous = %current.trim(),
        mac = %overlay_unicast::bridge_mac(local_cidr),
        "overlay bridge now uses the MAC derived from its subnet"
    );
    Ok(())
}

/// This node's IPv4 ARP table, as the kernel prints it.
pub async fn read_arp_table() -> crate::Result<String> {
    const PATH: &str = "/proc/net/arp";
    tokio::fs::read_to_string(PATH)
        .await
        .map_err(|e| NetworkError::Io {
            op: "read_arp_table",
            path: PATH.into(),
            reason: e.to_string(),
        })
}

/// Make the kernel resolve each of `gateways` by sending it an empty
/// datagram to the discard port (9): resolving the address is the point,
/// the datagram itself is dropped or answered with an ICMP error. Best
/// effort; one packet per gateway not resolved yet, per reconcile.
pub async fn resolve_gateways(gateways: &[std::net::Ipv4Addr]) {
    if gateways.is_empty() {
        return;
    }
    let socket = match tokio::net::UdpSocket::bind(("0.0.0.0", 0)).await {
        Ok(socket) => socket,
        Err(error) => {
            debug!(%error, "could not open a socket to resolve peer gateways");
            return;
        }
    };
    for gateway in gateways {
        if let Err(error) = socket.send_to(&[], (*gateway, 9)).await {
            debug!(%gateway, %error, "could not send a resolution datagram to a peer gateway");
        }
    }
}

async fn run(command: &KernelCommand) -> crate::Result<()> {
    run_program(command.program.as_str(), command, COMMAND_TIMEOUT).await
}

/// Run `command` as `program`, killing it if it outlives `timeout`.
async fn run_program(
    program: &str,
    command: &KernelCommand,
    timeout: Duration,
) -> crate::Result<()> {
    let child = Command::new(program)
        .args(&command.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| NetworkError::OverlayCommand {
            command: command.to_string(),
            reason: format!("could not start {program}: {e}"),
        })?;
    // On timeout the future, and with it the child, is dropped: kill_on_drop
    // ends the process.
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| NetworkError::OverlayCommand {
            command: command.to_string(),
            reason: format!("did not finish within {timeout:?} and was killed"),
        })?
        .map_err(|e| NetworkError::OverlayCommand {
            command: command.to_string(),
            reason: format!("waiting for {program}: {e}"),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if command.failure_is_absence(&stderr) {
        debug!(command = %command, "already absent");
        return Ok(());
    }
    Err(NetworkError::OverlayCommand {
        command: command.to_string(),
        reason: format!("{}: {}", output.status, stderr.trim()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_that_outlives_its_timeout_is_killed_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("still-running");
        // Stands in for a stuck `bridge`: it would leave the marker behind if
        // it were still running a second later.
        let stuck = KernelCommand {
            args: vec![
                "-c".to_string(),
                format!("sleep 1; touch '{}'", marker.display()),
            ],
            ..overlay_unicast::flood_entry("vx-test0", "192.0.2.1".parse().unwrap())
        };
        let started = std::time::Instant::now();
        let error = run_program("sh", &stuck, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "it was not waited for"
        );
        let message = error.to_string();
        assert!(message.contains("did not finish within 200ms"), "{message}");
        assert!(
            message.contains("`bridge -c"),
            "names the command: {message}"
        );

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !marker.exists(),
            "the timed-out command kept running after it was reported"
        );
    }

    #[tokio::test]
    async fn a_failing_delete_of_something_absent_succeeds() {
        let command = KernelCommand {
            args: vec![
                "-c".to_string(),
                "echo 'RTNETLINK answers: No such process' >&2; exit 2".to_string(),
            ],
            ..overlay_unicast::remove_flood_entry("vx-test0", "192.0.2.1".parse().unwrap())
        };
        run_program("sh", &command, COMMAND_TIMEOUT).await.unwrap();
        let install = KernelCommand {
            args: command.args.clone(),
            ..overlay_unicast::flood_entry("vx-test0", "192.0.2.1".parse().unwrap())
        };
        assert!(run_program("sh", &install, COMMAND_TIMEOUT).await.is_err());
    }
}
