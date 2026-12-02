// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The address Temps Cloud serves a hosted control plane's console under, as
//! the `cloud-oidc.json` bootstrap file supplies it (ADR-045 Amendment 3), and
//! what became of it.

use serde::Deserialize;
use temps_config::{CloudExternalUrl, ConfigService};
use temps_core::route_table::RouteTableRefresher;

/// What the bootstrap file's `external_url` did. Files without the field --
/// and every self-hosted instance, which never gets a file -- change nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuppliedExternalUrl {
    /// The file names no address.
    NotSupplied,
    /// The file names one; not yet applied. Only
    /// [`crate::console_oidc_bootstrap::apply_console_oidc_bootstrap_file_with`]
    /// returns this.
    Requested { url: String },
    /// `external_url` was unset, or what Cloud supplied before, and is now this.
    Applied {
        previous: Option<String>,
        url: String,
    },
    /// Already this address.
    Unchanged,
    /// The operator set another one; it stands.
    OperatorChose,
    /// Something else on this instance answers at the hostname.
    HostnameInUse {
        hostname: String,
        claimed_by: String,
    },
    /// Not an address to use.
    Refused { reason: String },
    /// Saving it failed.
    Failed { reason: String },
}

#[derive(Deserialize)]
struct RawSuppliedUrl {
    #[serde(default)]
    external_url: Option<serde_json::Value>,
}

/// The address the bootstrap file's bytes name. Anything wrong with it is its
/// own: the sign-in half of the file still applies.
pub(crate) fn supplied_external_url(bytes: &[u8]) -> SuppliedExternalUrl {
    let raw = serde_json::from_slice::<RawSuppliedUrl>(bytes)
        .ok()
        .and_then(|raw| raw.external_url);
    match raw {
        None => SuppliedExternalUrl::NotSupplied,
        Some(serde_json::Value::String(url)) => SuppliedExternalUrl::Requested { url },
        Some(_) => SuppliedExternalUrl::Refused {
            reason: "it is not a string".to_string(),
        },
    }
}

/// `raw` as the origin to store: `https://<host name>` and nothing else.
fn https_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    let Some(url::Host::Domain(host)) = url.host() else {
        return None;
    };
    let origin = format!("https://{host}");
    // Parsing drops a default port, an empty query and an empty path's slash,
    // so compare with what was sent rather than with the parsed parts.
    (raw == origin || raw == format!("{origin}/")).then_some(origin)
}

/// Save the address the file named. Never fails the bootstrap.
pub(crate) async fn apply_supplied_external_url(
    config: &ConfigService,
    route_table: &dyn RouteTableRefresher,
    raw: &str,
) -> SuppliedExternalUrl {
    let Some(url) = https_origin(raw) else {
        return SuppliedExternalUrl::Refused {
            reason: format!("{raw:?} is not a bare https origin (https://<host name>)"),
        };
    };
    let host = url.strip_prefix("https://").unwrap_or(&url);
    let application_use = route_table
        .application_serving_host(host)
        .await
        .map_err(|error| error.to_string());
    match config.apply_cloud_external_url(&url, application_use).await {
        Ok(CloudExternalUrl::Applied { previous }) => {
            SuppliedExternalUrl::Applied { previous, url }
        }
        Ok(CloudExternalUrl::Unchanged) => SuppliedExternalUrl::Unchanged,
        Ok(CloudExternalUrl::OperatorChose) => SuppliedExternalUrl::OperatorChose,
        Ok(CloudExternalUrl::HostnameInUse {
            hostname,
            claimed_by,
        }) => SuppliedExternalUrl::HostnameInUse {
            hostname,
            claimed_by,
        },
        Err(error) => SuppliedExternalUrl::Failed {
            reason: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_names_an_address_only_as_a_string() {
        let of = |json: &str| supplied_external_url(json.as_bytes());
        assert_eq!(
            of(r#"{"external_url":"https://plane.console.example.com"}"#),
            SuppliedExternalUrl::Requested {
                url: "https://plane.console.example.com".to_string()
            }
        );
        for json in [
            r#"{"issuer":"https://c"}"#,
            r#"{"external_url":null}"#,
            "not json",
        ] {
            assert_eq!(of(json), SuppliedExternalUrl::NotSupplied, "{json}");
        }
        assert!(matches!(
            of(r#"{"external_url":7}"#),
            SuppliedExternalUrl::Refused { .. }
        ));
    }

    #[test]
    fn only_a_bare_https_origin_is_stored() {
        let origin = "https://plane.console.example.com";
        for raw in [origin.to_string(), format!("{origin}/")] {
            assert_eq!(https_origin(&raw).as_deref(), Some(origin), "{raw}");
        }
        for raw in [
            "http://plane.console.example.com",
            "https://plane.console.example.com:8443",
            "https://plane.console.example.com/path",
            "https://plane.console.example.com?x=1",
            "https://plane.console.example.com#x",
            "https://user@plane.console.example.com",
            "https://192.0.2.1",
            "plane.console.example.com",
            "",
        ] {
            assert_eq!(https_origin(raw), None, "{raw}");
        }
    }
}
