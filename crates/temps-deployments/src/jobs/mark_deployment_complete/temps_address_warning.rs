// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Say in the deploy log when the app was given an address for Temps it
//! cannot reach from inside its container.

use crate::workflow::WorkflowContext;
use temps_deployment_logs::LogLevel;
use tracing::{info, warn};

use super::MarkDeploymentCompleteJob;

/// Whether this deployment started a container on this machine: the only
/// kind that is handed the instance's external URL as it is. A static
/// deployment runs no container, and one on a worker node may be given the
/// control plane's private address in its place.
pub(super) fn runs_a_container_here(context: &WorkflowContext) -> bool {
    let containers = context
        .get_output::<Vec<String>>("deploy_container", "container_ids")
        .ok()
        .flatten()
        .map(|ids| ids.len())
        .or_else(|| {
            context
                .get_output::<String>("deploy_container", "container_id")
                .ok()
                .flatten()
                .map(|_| 1)
        })
        .unwrap_or(0);
    let node_ids = context
        .get_output::<Vec<Option<i32>>>("deploy_container", "node_ids")
        .ok()
        .flatten()
        .unwrap_or_default();
    (0..containers).any(|index| node_ids.get(index).copied().flatten().is_none())
}

impl MarkDeploymentCompleteJob {
    /// When the address this deployment was given to call Temps
    /// (`TEMPS_API_URL`, also where its telemetry and error reports go)
    /// cannot work from inside a container, end the log with why and how to
    /// fix it. Never fails the deploy.
    pub(super) async fn warn_when_temps_is_unreachable_from_the_app(&self) {
        let Some(config_service) = &self.config_service else {
            return;
        };
        let address = match config_service.workload_api_address().await {
            Ok(address) => address,
            Err(error) => {
                warn!(
                    deployment_id = self.deployment_id,
                    %error,
                    "could not tell whether the deployed app can reach Temps"
                );
                return;
            }
        };
        let lines = address.deploy_log_lines();
        if lines.is_empty() {
            return;
        }
        info!(
            deployment_id = self.deployment_id,
            api_url = %address.api_url,
            "deployed app was given an address for Temps it cannot reach"
        );
        if let (Some(log_id), Some(log_service)) = (&self.log_id, &self.log_service) {
            for line in lines {
                if let Err(error) = log_service
                    .append_structured_log(log_id, LogLevel::Warning, line)
                    .await
                {
                    warn!(
                        deployment_id = self.deployment_id,
                        %error,
                        "could not write the Temps address warning to the deploy log"
                    );
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::runs_a_container_here;
    use crate::test_utils::create_test_context;

    #[test]
    fn only_a_container_started_on_this_machine_is_warned_about() {
        // A static deployment starts no container.
        let context = create_test_context("run".to_string(), 1, 1, 1);
        assert!(!runs_a_container_here(&context));

        // One container, no placement recorded: it runs here.
        let mut context = create_test_context("run".to_string(), 1, 1, 1);
        context
            .set_output("deploy_container", "container_id", "c1")
            .unwrap();
        assert!(runs_a_container_here(&context));

        // Every replica on a worker node: those may be given the control
        // plane's private address, so nothing is claimed about them.
        let mut context = create_test_context("run".to_string(), 1, 1, 1);
        context
            .set_output("deploy_container", "container_ids", vec!["c1", "c2"])
            .unwrap();
        context
            .set_output("deploy_container", "node_ids", vec![Some(4), Some(5)])
            .unwrap();
        assert!(!runs_a_container_here(&context));

        // One replica here, one on a worker.
        context
            .set_output("deploy_container", "node_ids", vec![Some(4), None])
            .unwrap();
        assert!(runs_a_container_here(&context));
    }
}
