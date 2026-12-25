// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Notifications Plugin implementation for the Temps plugin system
//!
//! This plugin provides notification services including:
//! - NotificationService for sending notifications through various providers
//! - Email, Slack, and other notification provider management
//! - HTTP handlers for notification provider CRUD operations
//! - OpenAPI documentation for notification endpoints

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use tracing::debug;
use utoipa::openapi::OpenApi;
use utoipa::OpenApi as OpenApiTrait;

use crate::{
    digest::{DigestScheduler, DigestService},
    handlers::{configure_routes, NotificationProvidersApiDoc, NotificationState},
    security_events::{
        self, security_event_queue, SecurityEventDispatcher, SecurityEventWorker,
        SecurityNotificationSettingsService, SecurityNotificationState,
        SecurityNotificationsApiDoc, SECURITY_EVENT_QUEUE_CAPACITY,
    },
    services::{NotificationPreferencesService, NotificationService},
    NotificationRoutingService,
};

/// Notifications Plugin for managing notification providers and services
pub struct NotificationsPlugin;

impl NotificationsPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for NotificationsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for NotificationsPlugin {
    fn name(&self) -> &'static str {
        "notifications"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();
            let encryption_service = context.require_service::<temps_core::EncryptionService>();
            let cloud_service = context.require_service::<temps_cloud::CloudService>();

            // Create NotificationService
            let notification_service = Arc::new(NotificationService::new_with_cloud(
                db.clone(),
                encryption_service.clone(),
                cloud_service,
            ));
            context.register_service(notification_service.clone());
            // Linking Temps Cloud and switching its notifications decides who
            // receives security notifications, like editing a provider.
            let cloud_security_destination: Arc<
                dyn temps_core::security_events::CloudSecurityDestination,
            > = notification_service.clone();
            context.register_service(cloud_security_destination);

            let notification_routing_service =
                Arc::new(NotificationRoutingService::new(db.clone()));
            context.register_service(notification_routing_service.clone());

            // Register the notification service as the trait object directly
            // This avoids double-wrapping since the plugin system will wrap it in Arc
            let dyn_notification_service: Arc<dyn temps_core::notifications::NotificationService> =
                notification_service.clone();
            context.register_service(dyn_notification_service.clone());

            // Create NotificationPreferencesService
            let notification_preferences_service =
                Arc::new(NotificationPreferencesService::new(db.clone()));
            context.register_service(notification_preferences_service.clone());

            // Create DigestService
            let digest_service =
                Arc::new(DigestService::new(db.clone(), notification_service.clone()));
            context.register_service(digest_service.clone());

            // Get audit service for logging write operations
            let audit_service = context.require_service::<dyn temps_core::AuditLogger>();

            // Security event notifications: the audit writer offers stored
            // rows to this queue, and one background task turns them into
            // notifications. Installed before any request can be audited.
            let audit_event_tap = context.require_service::<temps_core::AuditEventTap>();
            let (security_event_sink, security_event_receiver, security_event_stats) =
                security_event_queue(SECURITY_EVENT_QUEUE_CAPACITY);
            audit_event_tap
                .install(security_event_sink)
                .map_err(|error| PluginError::PluginRegistrationFailed {
                    plugin_name: "notifications".to_string(),
                    error: error.to_string(),
                })?;
            let security_notification_settings =
                Arc::new(SecurityNotificationSettingsService::new(db.clone()));
            let security_event_worker = SecurityEventWorker::spawn(
                SecurityEventDispatcher::new(
                    db.clone(),
                    security_notification_settings.clone(),
                    notification_service.clone(),
                    security_event_stats.clone(),
                ),
                security_event_receiver,
            );
            // Held by the registry for the life of the process; dropping it
            // stops the task.
            context.register_service(Arc::new(security_event_worker));
            context.register_service(Arc::new(SecurityNotificationState::new(
                security_notification_settings,
                notification_service.clone(),
                security_event_stats,
                // The writer itself: a settings change writes its record
                // inside the settings transaction.
                context.require_service::<temps_audit::AuditService>(),
            )));

            // Create NotificationState for handlers
            let notification_state = Arc::new(NotificationState::new(
                notification_service.clone(),
                notification_routing_service,
                notification_preferences_service.clone(),
                digest_service.clone(),
                audit_service,
            ));
            context.register_service(notification_state);

            // Start the weekly digest scheduler
            let mut scheduler = DigestScheduler::new(
                digest_service.clone(),
                notification_preferences_service.clone(),
            );
            scheduler.start();
            context.register_service(Arc::new(scheduler));

            debug!("Notifications plugin services registered successfully");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // Get the notification state
        let notification_state = context.require_service::<NotificationState>();
        // Resolved here, after every plugin registered its services.
        let notification_state = Arc::new(
            notification_state
                .as_ref()
                .clone()
                .with_project_access_checker(
                    context.get_service::<dyn temps_core::ProjectAccessChecker>(),
                ),
        );

        // Build notification routes using the existing configure_routes function
        let routes = configure_routes().with_state(notification_state).merge(
            security_events::handlers::configure_routes()
                .with_state(context.require_service::<SecurityNotificationState>()),
        );

        Some(PluginRoutes::new(routes))
    }

    fn openapi_schema(&self) -> Option<OpenApi> {
        let mut schema = <NotificationProvidersApiDoc as OpenApiTrait>::openapi();
        schema.merge(<SecurityNotificationsApiDoc as OpenApiTrait>::openapi());
        Some(schema)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_notifications_plugin_name() {
        let notifications_plugin = NotificationsPlugin::new();
        assert_eq!(notifications_plugin.name(), "notifications");
    }

    #[tokio::test]
    async fn test_notifications_plugin_default() {
        let notifications_plugin = NotificationsPlugin;
        assert_eq!(notifications_plugin.name(), "notifications");
    }
}
