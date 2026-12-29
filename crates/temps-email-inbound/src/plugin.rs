// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Plugin registration for receiving email.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::DatabaseConnection;
use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use temps_core::{AuditLogger, JobQueue};
use temps_email::ProviderService;
use temps_email_tracking::SnsVerifier;
use tracing::{debug, error, warn};
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::handlers::{configure_public_routes, configure_routes, InboundApiDoc, InboundAppState};
use crate::services::{
    AwsFactory, DnsMxResolver, HealthService, InboundStatsService, IngestQueue, IngestService,
    MailboxService, MxResolver, ProbeService, RecoveryService, RetentionService, SdkAwsFactory,
    SetupService,
};

const PLUGIN_NAME: &str = "email-inbound";

/// How often expired received mail, unrouted log entries and probes are
/// deleted.
const RETENTION_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// How often buckets marked by a failed retention change are written again
/// (one indexed query when none is marked).
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How often buckets are compared with the mail Temps took in.
const RECOVERY_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Receiving email through AWS SES. Must be registered after the email
/// plugin, whose `ProviderService` it uses.
pub struct EmailInboundPlugin;

impl EmailInboundPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for EmailInboundPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for EmailInboundPlugin {
    fn name(&self) -> &'static str {
        PLUGIN_NAME
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let db = context.require_service::<DatabaseConnection>();
            let provider_service = context.require_service::<ProviderService>();
            let jobs = context.require_service::<dyn JobQueue>();
            let aws: Arc<dyn AwsFactory> = Arc::new(SdkAwsFactory::new(provider_service.clone()));
            let mx: Arc<dyn MxResolver> = Arc::new(DnsMxResolver);

            context.register_service(Arc::new(SetupService::new(
                db.clone(),
                provider_service.clone(),
                aws.clone(),
                mx.clone(),
            )));
            context.register_service(Arc::new(MailboxService::new(
                db.clone(),
                provider_service.clone(),
                aws.clone(),
            )));
            context.register_service(Arc::new(InboundStatsService::new(db.clone())));
            context.register_service(Arc::new(HealthService::new(
                db.clone(),
                provider_service.clone(),
                aws.clone(),
                mx,
            )));
            context.register_service(Arc::new(ProbeService::new(
                db.clone(),
                provider_service.clone(),
                aws.clone(),
            )));
            context.register_service(Arc::new(RecoveryService::new(
                db.clone(),
                provider_service.clone(),
                aws.clone(),
            )));
            let ingest = Arc::new(IngestService::new(db.clone(), provider_service, aws, jobs));
            context.register_service(IngestQueue::start(ingest));
            context.register_service(Arc::new(RetentionService::new(db)));
            let verifier =
                SnsVerifier::new().map_err(|error| PluginError::PluginRegistrationFailed {
                    plugin_name: PLUGIN_NAME.to_string(),
                    error: error.to_string(),
                })?;
            context.register_service(Arc::new(InboundSnsVerifier(Arc::new(verifier))));

            debug!("Email inbound plugin services registered");
            Ok(())
        })
    }

    fn initialize_plugin_services<'a>(
        &'a self,
        context: &'a PluginContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            let setup = context.require_service::<SetupService>();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    if let Err(error) = setup.reconcile_retention().await {
                        warn!(
                            %error,
                            "Inbound bucket expiration reconcile failed; retrying next interval"
                        );
                    }
                }
            });
            let retention = context.require_service::<RetentionService>();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(RETENTION_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    if let Err(error) = retention.run_once().await {
                        warn!(%error, "Inbound email retention run failed; retrying next interval");
                    }
                }
            });
            let recovery = context.require_service::<RecoveryService>();
            tokio::spawn(async move {
                // The first tick is immediate: mail that came while this
                // instance was down is looked for right away.
                let mut tick = tokio::time::interval(RECOVERY_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    if let Err(error) = recovery.run_once().await {
                        error!(
                            %error,
                            "Looking for received mail without a notification failed; retrying \
                             next interval"
                        );
                    }
                }
            });
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = app_state(context);
        Some(PluginRoutes::new(configure_routes().with_state(state)))
    }

    fn configure_public_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        let state = app_state(context);
        Some(PluginRoutes::new(
            configure_public_routes().with_state(state),
        ))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        Some(<InboundApiDoc as OpenApiTrait>::openapi())
    }
}

/// This plugin's own SNS verifier (with its own certificate cache), kept
/// apart from the tracking plugin's under a distinct type.
struct InboundSnsVerifier(Arc<SnsVerifier>);

fn app_state(context: &PluginContext) -> Arc<InboundAppState> {
    Arc::new(InboundAppState {
        setup_service: context.require_service::<SetupService>(),
        mailbox_service: context.require_service::<MailboxService>(),
        health_service: context.require_service::<HealthService>(),
        stats_service: context.require_service::<InboundStatsService>(),
        probe_service: context.require_service::<ProbeService>(),
        ingest_queue: context.require_service::<IngestQueue>(),
        sns_verifier: context.require_service::<InboundSnsVerifier>().0.clone(),
        config_service: context.require_service::<temps_config::ConfigService>(),
        audit_service: context.require_service::<dyn AuditLogger>(),
        project_access_checker: context.get_service::<dyn temps_core::ProjectAccessChecker>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openapi_lists_every_route() {
        let doc = EmailInboundPlugin::new()
            .openapi_schema()
            .expect("the plugin documents its API");
        let paths: Vec<&str> = doc.paths.paths.keys().map(String::as_str).collect();
        for expected in [
            "/email-inbound/capability",
            "/email-inbound/setup/plan",
            "/email-inbound/domains",
            "/email-inbound/domains/{id}",
            "/email-inbound/domains/{id}/recheck",
            "/email-inbound/domains/{id}/health",
            "/email-inbound/domains/{id}/round-trip",
            "/email-inbound/domains/{id}/round-trip/{probe_id}",
            "/email-inbound/domains/{id}/unrouted",
            "/email-inbound/domains/{id}/addresses",
            "/email-inbound/addresses",
            "/email-inbound/addresses/{id}",
            "/email-inbound/messages",
            "/email-inbound/messages/{id}",
            "/email-inbound/messages/{id}/attachments/{attachment_id}",
            "/t/webhook/ses-inbound",
        ] {
            assert!(
                paths.contains(&expected),
                "{expected} missing from {paths:?}"
            );
        }
    }
}
