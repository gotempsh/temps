// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The real shell-outs behind [`FirewallHost`] (Linux only).

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use super::{ChainListing, CommandOutcome, FirewallCommandError, FirewallHost};
use crate::linux::firewall::{classify_chain_probe, ChainProbe};

/// `firewall-cmd --reload` rebuilds the whole ruleset; on a busy host that
/// takes a few seconds. Everything else returns at once.
const FIREWALL_CMD_TIMEOUT: Duration = Duration::from_secs(60);
const IPTABLES_LIST_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct SystemFirewall;

#[async_trait::async_trait]
impl FirewallHost for SystemFirewall {
    async fn list_input(&self, backend: &'static str) -> ChainListing {
        let run = Command::new(backend)
            .args(["-w", "5", "-S", "INPUT"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(IPTABLES_LIST_TIMEOUT, run).await {
            Err(_) => ChainListing::Failed(FirewallCommandError::TimedOut {
                command: format!("{backend} -S INPUT"),
                seconds: IPTABLES_LIST_TIMEOUT.as_secs(),
            }),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => ChainListing::Absent,
            Ok(Err(error)) => ChainListing::Failed(FirewallCommandError::Spawn {
                command: format!("{backend} -S INPUT"),
                reason: error.to_string(),
            }),
            Ok(Ok(output)) => match classify_chain_probe(
                output.status.code(),
                &String::from_utf8_lossy(&output.stderr),
            ) {
                ChainProbe::Present => {
                    ChainListing::Present(String::from_utf8_lossy(&output.stdout).into_owned())
                }
                ChainProbe::Absent | ChainProbe::NoBinary => ChainListing::Absent,
                ChainProbe::Failed(reason) => {
                    ChainListing::Failed(FirewallCommandError::Rejected {
                        command: format!("{backend} -S INPUT"),
                        reason,
                    })
                }
            },
        }
    }

    async fn restore(
        &self,
        backend: &'static str,
        batch: &str,
    ) -> Result<(), FirewallCommandError> {
        crate::resolver_access::restore(backend, batch)
            .await
            .map_err(|reason| FirewallCommandError::Rejected {
                command: format!("{backend}-restore -w --noflush"),
                reason,
            })
    }

    async fn firewall_cmd(&self, args: &[String]) -> CommandOutcome {
        let run = Command::new("firewall-cmd")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        let command = || format!("firewall-cmd {}", args.join(" "));
        match tokio::time::timeout(FIREWALL_CMD_TIMEOUT, run).await {
            Err(_) => CommandOutcome::Failed(FirewallCommandError::TimedOut {
                command: command(),
                seconds: FIREWALL_CMD_TIMEOUT.as_secs(),
            }),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                CommandOutcome::Missing
            }
            Ok(Err(error)) => CommandOutcome::Failed(FirewallCommandError::Spawn {
                command: command(),
                reason: error.to_string(),
            }),
            Ok(Ok(output)) => CommandOutcome::Exited {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
        }
    }
}
