// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Geo Plugin implementation for the Temps plugin system
//!
//! This plugin provides geolocation services including:
//! - GeoIpService for IP geolocation
//! - IpAddressService for IP address management and tracking
//! - GeoSettingsService for the refresh policy, encrypted MaxMind key and
//!   recorded freshness metadata, all read from `AppSettings::geo`
//! - A scheduled job that re-downloads the database and hot-swaps it in

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use temps_core::plugin::{
    PluginContext, PluginError, PluginRoutes, ServiceRegistrationContext, TempsPlugin,
};
use utoipa::OpenApi;

use crate::settings_service::GeoSettingsService;
use crate::{handlers, refresh, AppState, GeoIpService, IpAddressService};

/// Geo Plugin for managing geolocation and IP address services
pub struct GeoPlugin;

impl GeoPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for GeoPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl TempsPlugin for GeoPlugin {
    fn name(&self) -> &'static str {
        "geo"
    }

    fn register_services<'a>(
        &'a self,
        context: &'a ServiceRegistrationContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), PluginError>> + Send + 'a>> {
        Box::pin(async move {
            // Get required dependencies from the service registry
            let db = context.require_service::<sea_orm::DatabaseConnection>();

            // A missing GeoLite2-City.mmdb does not hold up registration: the
            // proxy registers this plugin before it binds its listeners, so
            // waiting here would refuse every request to every application.
            // The service starts without locations, and the file watcher below
            // loads the file when it arrives: `temps serve` downloads it in the
            // background (`download_missing_geolite2_databases` in temps-cli), and a
            // standalone `temps proxy` gets it from the console process or the
            // operator. Until `startup_download_deadline`, which starts here,
            // whatever decides by location asks
            // `GeoIpService::location_pending_for` instead of letting the
            // visitor through unplaced.
            let use_mock = crate::geoip_service::geo_mock_requested();
            refresh::startup_download_deadline();

            // Create GeoIpService
            let geo_ip_service = Arc::new(GeoIpService::new().map_err(|e| {
                PluginError::PluginRegistrationFailed {
                    plugin_name: "geo".to_string(),
                    error: e.to_string(),
                }
            })?);
            context.register_service(geo_ip_service.clone());

            // Unconditional, and deliberately outside the match below: this is
            // the only thing that keeps a **split-role** deployment (ADR-017)
            // current. There, `temps proxy` is its own OS process with its own
            // reader, and it has no `EncryptionService`, so it never spawns the
            // refresh job and never learns that the console process replaced
            // the `.mmdb` -- it served the database it opened at boot until
            // restarted. The watcher needs nothing but the filesystem: no
            // license key, no network, no settings. In the monolith it is a
            // no-op, because there the refresh already swapped the one reader
            // both registries share. Skipped in mock mode, which has no file.
            if !use_mock {
                refresh::spawn_db_file_watcher(geo_ip_service.clone());
            }

            // Every geo knob lives on the settings row, so the refresh policy,
            // the encrypted MaxMind key and the recorded freshness metadata
            // are all reached through these two services rather than the
            // environment. `EncryptionService` is genuinely optional here:
            // `temps-proxy`'s `setup_proxy_plugins` registers only
            // ConfigPlugin+GeoPlugin in a deliberately minimal context (the
            // hot-path proxy never touches settings/encryption), so this
            // plugin must keep working -- with plain GeoIpService lookups and
            // no refresh job -- when it isn't present, rather than panicking
            // the proxy on every startup. The full console context always has
            // it, so `require_service` still applies wherever the settings
            // service is actually used downstream.
            let config_service = context.require_service::<temps_config::ConfigService>();
            let encryption_service = context.get_service::<temps_core::EncryptionService>();

            let ip_address_service = match encryption_service {
                Some(encryption_service) => {
                    let settings_service =
                        Arc::new(GeoSettingsService::new(config_service, encryption_service));
                    context.register_service(settings_service.clone());

                    // Keep the database current without a restart. Skipped in
                    // mock mode, which has no file to replace.
                    // `spawn_refresh_job` is idempotent per process, so the
                    // console API and proxy registries do not each start a
                    // downloader. The job re-reads the settings each tick, so
                    // nothing is captured here.
                    if !use_mock {
                        refresh::spawn_refresh_job(
                            geo_ip_service.clone(),
                            settings_service.clone(),
                        );
                    }

                    Arc::new(IpAddressService::with_settings(
                        db.clone(),
                        geo_ip_service.clone(),
                        settings_service,
                    ))
                }
                None => {
                    tracing::debug!(
                        "EncryptionService not available in this plugin context; geo settings, \
                         the scheduled MaxMind refresh and GeoSettingsService are disabled here \
                         (expected in the proxy's minimal context, not the console's)"
                    );
                    Arc::new(IpAddressService::new(db.clone(), geo_ip_service.clone()))
                }
            };
            context.register_service(ip_address_service);

            tracing::debug!("Geo plugin services registered successfully");
            Ok(())
        })
    }

    fn configure_routes(&self, context: &PluginContext) -> Option<PluginRoutes> {
        // Get GeoIpService from service registry
        let geo_ip_service = context.require_service::<GeoIpService>();
        let geo_settings_service = context.require_service::<GeoSettingsService>();

        // Create AppState for handlers
        let app_state = Arc::new(AppState {
            geo_ip_service: geo_ip_service.clone(),
            geo_settings_service,
        });

        // Configure routes (plugin system adds /api prefix)
        let routes = handlers::configure_routes().with_state(app_state);

        Some(PluginRoutes::new(routes))
    }

    fn openapi_schema(&self) -> Option<utoipa::openapi::OpenApi> {
        Some(handlers::ApiDoc::openapi())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proxy registers this plugin before it binds its listeners, so a
    /// missing database must not hold registration up, whoever is or is not
    /// downloading it. It used to wait 30 s here.
    #[tokio::test]
    async fn registration_does_not_wait_for_a_missing_database() {
        if refresh::city_db_path().exists() {
            println!("this machine has a city database where the test looks; skipping");
            return;
        }
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let config = Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgresql://test".to_string(),
                None,
                None,
            )
            .expect("valid test server config"),
        );
        let context = ServiceRegistrationContext::new();
        context.register_service(db.clone());
        context.register_service(Arc::new(temps_config::ConfigService::new(config, db)));

        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            GeoPlugin::new().register_services(&context),
        )
        .await
        .expect("registration waited for the missing database")
        .expect("a missing database is not an error");

        // It runs without locations, and says that they may still come.
        let service = context.require_service::<GeoIpService>();
        let visitor: std::net::IpAddr = "8.8.8.8".parse().unwrap();
        assert!(matches!(
            service.geolocate(visitor).await,
            Err(crate::GeoIpError::DatabaseNotLoaded { .. })
        ));
        assert!(service.location_pending_for(visitor));
        assert!(!service.location_pending_for("10.0.0.5".parse().unwrap()));
    }

    #[tokio::test]
    async fn test_geo_plugin_name() {
        let geo_plugin = GeoPlugin::new();
        assert_eq!(geo_plugin.name(), "geo");
    }

    #[tokio::test]
    async fn test_geo_plugin_default() {
        let geo_plugin = GeoPlugin;
        assert_eq!(geo_plugin.name(), "geo");
    }
}
