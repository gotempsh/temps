// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Runs the overlay unicast plans of [`crate::overlay_unicast`] against the
//! host kernel.

use crate::error::NetworkError;
use crate::overlay_unicast::{self, Devices, KernelCommand};
use ipnet::Ipv4Net;
use std::process::Stdio;
use tokio::process::Command;
use tracing::{debug, info};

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

async fn run(command: &KernelCommand) -> crate::Result<()> {
    let output = Command::new(command.program.as_str())
        .args(&command.args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| NetworkError::OverlayCommand {
            command: command.to_string(),
            reason: format!("could not start {}: {e}", command.program.as_str()),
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
