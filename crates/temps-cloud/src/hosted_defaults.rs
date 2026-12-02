// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The address Temps Cloud serves a hosted control plane's console under
//! (ADR-124): asked for on the management channel, checked here, and written
//! to `external_url` while the operator has not chosen one.
//!
//! Cloud's word is not taken for it. The host Cloud names must be the one this
//! plane's own console sign-in was provisioned for: its first label is the
//! client id of the Cloud-managed sign-in provider, which a plane gets from
//! its bootstrap file. Without that provider Temps Cloud does not host this
//! instance and nothing is written.

use std::future::Future;
use std::sync::Arc;

use temps_auth::oidc_service::OidcService;
use temps_cloud_client::HostedDefaultsSink;
use temps_cloud_protocol::HostedDefaults;
use temps_config::{CloudExternalUrl, ConfigService};
use temps_core::AuditLogger;
use tokio::sync::Mutex;

use crate::handler::record_external_url_supplied_audit;

/// Why an address Cloud supplied is not one to use.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SuppliedUrlError {
    #[error("it is not a URL: {reason}")]
    Unparsable { reason: String },
    #[error("it is not a bare https origin (https://<host>)")]
    WrongShape,
    #[error("its host {host:?} is not this plane's console host, {client_id:?} under a domain")]
    AnotherHost { host: String, client_id: String },
}

/// `raw` as the origin to store, if it is the console host of the plane whose
/// Cloud-managed sign-in provider has `client_id`.
fn plane_origin(raw: &str, client_id: &str) -> Result<String, SuppliedUrlError> {
    let url = url::Url::parse(raw).map_err(|error| SuppliedUrlError::Unparsable {
        reason: error.to_string(),
    })?;
    let Some(url::Host::Domain(host)) = url.host() else {
        return Err(SuppliedUrlError::WrongShape);
    };
    let origin = format!("https://{host}");
    // Parsing drops a default port, an empty query and an empty path's slash,
    // so compare with what was sent rather than with the parsed parts.
    if raw != origin && raw != format!("{origin}/") {
        return Err(SuppliedUrlError::WrongShape);
    }
    let domain = host
        .split_once('.')
        .filter(|(label, _)| !client_id.is_empty() && label.eq_ignore_ascii_case(client_id))
        .map(|(_, domain)| domain);
    // A domain has at least two labels: `<client id>.localhost` is nobody's
    // console.
    if !domain.is_some_and(|domain| domain.split('.').filter(|l| !l.is_empty()).count() >= 2) {
        return Err(SuppliedUrlError::AnotherHost {
            host: host.to_string(),
            client_id: client_id.to_string(),
        });
    }
    Ok(origin)
}

/// Applies Cloud's answer through [`ConfigService`].
pub struct HostedDefaultsAdapter {
    applier: Arc<Applier>,
    applying: Arc<Mutex<()>>,
}

struct Applier {
    config: Arc<ConfigService>,
    oidc: Arc<OidcService>,
    audit: Arc<dyn AuditLogger>,
}

impl HostedDefaultsAdapter {
    pub fn new(
        config: Arc<ConfigService>,
        oidc: Arc<OidcService>,
        audit: Arc<dyn AuditLogger>,
    ) -> Self {
        Self {
            applier: Arc::new(Applier {
                config,
                oidc,
                audit,
            }),
            applying: Arc::default(),
        }
    }
}

#[async_trait::async_trait]
impl HostedDefaultsSink for HostedDefaultsAdapter {
    async fn apply(&self, defaults: &HostedDefaults) -> bool {
        let applier = self.applier.clone();
        let defaults = defaults.clone();
        to_completion(
            &self.applying,
            async move { applier.apply(&defaults).await },
        )
        .await
    }
}

/// Run `work` in a task of its own, so a caller that stops waiting does not
/// drop it between its write and the audit record of it. One at a time:
/// `false` while an earlier one is still running, for the caller to ask again.
async fn to_completion(
    running: &Arc<Mutex<()>>,
    work: impl Future<Output = bool> + Send + 'static,
) -> bool {
    let Ok(guard) = running.clone().try_lock_owned() else {
        tracing::debug!("an earlier answer from Temps Cloud is still being applied");
        return false;
    };
    let task = tokio::spawn(async move {
        let _guard = guard;
        work.await
    });
    match task.await {
        Ok(settled) => settled,
        Err(error) => {
            tracing::error!(%error, "applying Temps Cloud's address defaults failed");
            false
        }
    }
}

impl Applier {
    async fn apply(&self, defaults: &HostedDefaults) -> bool {
        let Some(raw) = defaults.external_url.as_deref() else {
            tracing::debug!("Temps Cloud supplies no address for this instance");
            return true;
        };
        let provider = match self.oidc.managed_cloud_provider().await {
            Ok(Some(provider)) => provider,
            Ok(None) => {
                tracing::warn!(
                    "Temps Cloud supplied an external URL, but this instance has no \
                     Cloud-managed sign-in to check it against; not using it"
                );
                return true;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "could not read the Cloud-managed sign-in provider to check the external \
                     URL Temps Cloud supplied; will ask again"
                );
                return false;
            }
        };
        let url = match plane_origin(raw, &provider.client_id) {
            Ok(url) => url,
            Err(error) => {
                tracing::warn!(
                    external_url = raw,
                    %error,
                    "refused the external URL Temps Cloud supplied"
                );
                return true;
            }
        };
        match self.config.apply_cloud_external_url(&url).await {
            Ok(CloudExternalUrl::Applied { previous }) => {
                tracing::info!(
                    external_url = %url,
                    previous = previous.as_deref().unwrap_or(""),
                    "external URL set to the address Temps Cloud serves this control plane under"
                );
                record_external_url_supplied_audit(self.audit.as_ref(), previous, &url).await;
                true
            }
            Ok(CloudExternalUrl::Unchanged) => true,
            Ok(CloudExternalUrl::HostnameInUse { hostname }) => {
                tracing::warn!(
                    hostname,
                    "Temps Cloud's address for this control plane is attached to a status page; \
                     not using it as the external URL"
                );
                true
            }
            Ok(CloudExternalUrl::OperatorChose) => {
                tracing::debug!("the operator set an external URL; Temps Cloud's is not used");
                true
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "could not save the external URL Temps Cloud supplied; will ask again"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: &str = "0b9c3a52-5f0e-4a0e-9d7e-2f6f1f3f7c11";

    #[tokio::test]
    async fn an_application_outlives_a_caller_that_stops_waiting() {
        let running = Arc::new(Mutex::new(()));
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let work = async move {
            let _ = held.await;
            let _ = done.send(());
            true
        };
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            to_completion(&running, work),
        )
        .await;
        assert!(waited.is_err(), "the caller gave up");

        // Meanwhile another one does not start.
        assert!(!to_completion(&running, async { true }).await);

        release
            .send(())
            .expect("the work is still there to release");
        finished.await.expect("the work ran to its end");
        // And then it does.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !to_completion(&running, async { true }).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("free again");
    }

    #[test]
    fn only_this_planes_console_origin_is_accepted() {
        let origin = format!("https://{CLIENT}.console.example.com");
        for raw in [origin.clone(), format!("{origin}/")] {
            assert_eq!(
                plane_origin(&raw, CLIENT).as_deref(),
                Ok(origin.as_str()),
                "{raw}"
            );
        }
        for (raw, client) in [
            // Another plane's console, and an unrelated host.
            (
                "https://7d1f4a0c-1111-4222-8333-444455556666.console.example.com".to_string(),
                CLIENT,
            ),
            ("https://console.example.com".to_string(), CLIENT),
            (format!("https://evil-{CLIENT}.example.com"), CLIENT),
            (format!("https://example.com.{CLIENT}"), CLIENT),
            // No domain of its own under the label.
            (format!("https://{CLIENT}.localhost"), CLIENT),
            (format!("https://{CLIENT}."), CLIENT),
            (format!("https://{CLIENT}"), CLIENT),
            // An empty client id matches nothing.
            ("https://.console.example.com".to_string(), ""),
            ("https://console.example.com".to_string(), ""),
        ] {
            assert!(
                matches!(
                    plane_origin(&raw, client),
                    Err(SuppliedUrlError::AnotherHost { .. } | SuppliedUrlError::Unparsable { .. })
                ),
                "{raw}"
            );
        }
        for raw in [
            format!("http://{CLIENT}.console.example.com"),
            format!("https://{CLIENT}.console.example.com:8443"),
            format!("https://{CLIENT}.console.example.com/path"),
            format!("https://{CLIENT}.console.example.com?x=1"),
            format!("https://{CLIENT}.console.example.com#x"),
            format!("https://user@{CLIENT}.console.example.com"),
            "https://192.0.2.1".to_string(),
        ] {
            assert_eq!(
                plane_origin(&raw, CLIENT),
                Err(SuppliedUrlError::WrongShape),
                "{raw}"
            );
        }
        assert!(matches!(
            plane_origin("not a url", CLIENT),
            Err(SuppliedUrlError::Unparsable { .. })
        ));
    }
}
