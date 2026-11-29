// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Say in the deploy log when the app was given an address for Temps it
//! cannot reach from inside its container.

use temps_deployment_logs::LogLevel;
use tracing::{info, warn};

use super::MarkDeploymentCompleteJob;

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
