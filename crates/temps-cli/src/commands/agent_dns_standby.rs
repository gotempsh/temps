// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps agent dns-standby`: the node's standby resolver, which answers
//! containers' DNS while the agent is stopped, restarting or upgrading.
//! The agent starts it (`temps_node_agent::dns_standby`); nobody runs it by
//! hand.

use std::path::PathBuf;

use temps_node_agent::dns_standby::{run_standby, StandbyError};

#[derive(clap::Args)]
pub struct AgentDnsStandbyCommand {
    /// The control socket the agent arms the standby through
    #[arg(long, value_name = "PATH")]
    pub socket: PathBuf,
}

impl AgentDnsStandbyCommand {
    pub fn execute(&self) -> anyhow::Result<()> {
        // One worker: the standby idles while the agent runs and answers a
        // node's DNS only while it does not.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        match runtime.block_on(run_standby(&self.socket)) {
            Ok(()) => Ok(()),
            Err(error @ StandbyError::AlreadyRunning { .. }) => {
                tracing::info!("{error}");
                Ok(())
            }
            Err(error) => Err(anyhow::anyhow!("{error}")),
        }
    }
}
