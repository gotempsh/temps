// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the planner carries about a deployment's variables beside their
//! values: which are public, which are secret, and what the injected
//! deployment token may be used for.

use std::collections::{BTreeSet, HashMap};

use crate::services::credential_delivery::SecretVariables;
use crate::services::deployment_token_service::DeploymentTokenService;
use crate::services::env_resolver::{
    insert_deployment_token, telemetry_credential, telemetry_token_for_deploy,
    without_deployment_token, InjectedDeploymentToken, TelemetryCredential,
};

/// Values the planner knows to be public: the project's variables that are
/// not marked secret, and the platform's own non-secret values (the bind
/// address, the browser Sentry DSN and tunnel, the API and OTLP endpoints,
/// asset prefixes). A build argument may be sent to a worker build only when
/// its final value is the one recorded here, so a secret source that sets the
/// same name later -- a secrets-manager binding, a linked service, a platform
/// token -- keeps it on the control plane.
///
/// Deliberately not `Debug`: it holds values.
#[derive(Default)]
pub(super) struct PublicBuildValues(HashMap<String, String>);

impl PublicBuildValues {
    pub(super) fn record(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.insert(name.into(), value.into());
    }

    /// Record each of `names` with its current value in `env`. Only for
    /// names the platform itself just set unconditionally: a name it merely
    /// defaults (`or_insert`) may hold a project's secret value instead.
    pub(super) fn record_present(&mut self, env: &HashMap<String, String>, names: &[&str]) {
        for name in names {
            if let Some(value) = env.get(*name) {
                self.record(*name, value.clone());
            }
        }
    }

    /// The names in `build_args` whose values may be sent to a worker build,
    /// sorted. Never a `BUILDKIT_*` argument (the cache namespace travels on
    /// its own) or the `.npmrc` credentials.
    pub(super) fn worker_build_arg_keys(
        &self,
        build_args: &HashMap<String, String>,
    ) -> Vec<String> {
        let mut keys: Vec<String> = build_args
            .iter()
            .filter(|(name, value)| self.0.get(name.as_str()) == Some(*value))
            .map(|(name, _)| name.clone())
            .filter(|name| {
                temps_deployer::build_protocol::is_worker_build_arg_name(name)
                    && !matches!(name.as_str(), "NPM_TOKEN" | "NPM_RC")
            })
            .collect();
        keys.sort();
        keys
    }
}

/// How gathering a deployment's variables gets its deployment token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeploymentTokenAccess {
    /// A deploy: the environment's injected token, minted when there is
    /// none.
    MintIfMissing,
    /// Recomputing a running deployment's variables (a job cron's import on
    /// a worker): only the injected token that exists. A deleted one is not
    /// replaced and a withheld one is not injected.
    ExistingOnly,
}

impl DeploymentTokenAccess {
    /// Put the environment's `TEMPS_API_TOKEN` into `env`, minted only by a
    /// deploy. Without a usable one, `env` keeps what the project set.
    pub(super) async fn inject_token(
        self,
        tokens: &DeploymentTokenService,
        env: &mut HashMap<String, String>,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> InjectedDeploymentToken {
        let outcome = match self {
            Self::MintIfMissing => Some(
                tokens
                    .get_or_create_deployment_token(
                        project_id,
                        Some(environment_id),
                        Some(deployment_id),
                    )
                    .await,
            ),
            Self::ExistingOnly => tokens
                .find_token_to_inject(project_id, Some(environment_id))
                .await
                .transpose(),
        };
        let Some(outcome) = outcome else {
            tracing::info!(
                project_id,
                environment_id,
                deployment_id,
                "The environment has no usable injected deployment token, and none is minted \
                 outside a deploy; TEMPS_API_TOKEN is left as the project set it"
            );
            return without_deployment_token(env);
        };
        insert_deployment_token(env, outcome, project_id, environment_id)
    }

    /// What the OTLP exporter authenticates with: the environment's telemetry
    /// token, minted only by a deploy, or what `injected` leaves it.
    pub(super) async fn telemetry_credential(
        self,
        tokens: &DeploymentTokenService,
        injected: &InjectedDeploymentToken,
        project_id: i32,
        environment_id: i32,
    ) -> TelemetryCredential {
        let outcome = match self {
            Self::MintIfMissing => {
                telemetry_token_for_deploy(tokens, injected, project_id, environment_id).await
            }
            Self::ExistingOnly => {
                tokens
                    .find_telemetry_token(project_id, environment_id)
                    .await
            }
        };
        telemetry_credential(
            outcome,
            injected.otel_token.clone(),
            project_id,
            environment_id,
        )
    }
}

/// What `gather_environment_variables` resolves, before the deployment's own
/// variables are added. Carries secret values: never log them.
pub(super) struct GatheredVariables {
    pub(super) values: HashMap<String, String>,
    pub(super) public: PublicBuildValues,
    /// The ones marked secret, with the value that was marked.
    pub(super) secrets: SecretVariables,
    /// See [`DeploymentVariables::token_uploads_source_maps`].
    pub(super) token_uploads_source_maps: bool,
    /// What the deployment's log says about its Temps API token.
    pub(super) token_notice: Option<&'static str>,
}

/// A deployment's resolved variables, with the record of which of their
/// values are public.
pub(super) struct DeploymentVariables {
    pub(super) values: HashMap<String, String>,
    pub(super) public: PublicBuildValues,
    /// The ones marked secret.
    pub(super) secret_names: BTreeSet<String>,
    /// Whether the injected `TEMPS_API_TOKEN` may default `SENTRY_AUTH_TOKEN`
    /// for the build's source-map upload, which requires `source_maps:write`.
    pub(super) token_uploads_source_maps: bool,
}
