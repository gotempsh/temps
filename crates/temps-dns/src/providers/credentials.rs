// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! DNS provider credentials
//!
//! This module defines the credential structures for each supported DNS provider.
//! These are stored encrypted in the database.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Cloudflare credentials
///
/// Cloudflare supports two authentication methods:
/// 1. API Token (recommended) - Scoped tokens with specific permissions
/// 2. API Key + Email (legacy) - Global API key with email address
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CloudflareCredentials {
    /// API Token (recommended)
    /// Create at: https://dash.cloudflare.com/profile/api-tokens
    /// Required permissions: Zone:DNS:Edit
    #[schema(example = "your-api-token")]
    pub api_token: String,

    /// Optional: Account ID for multi-account scenarios
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// Bunny DNS account credentials, encrypted at rest.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct BunnyCredentials {
    pub api_key: String,
}

impl std::fmt::Debug for BunnyCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BunnyCredentials")
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

/// Namecheap credentials
///
/// Namecheap requires:
/// - API access enabled on your account (must request access)
/// - Whitelisted IP address(es)
///
/// API Key can be found at: https://ap.www.namecheap.com/settings/tools/apiaccess/
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NamecheapCredentials {
    /// Namecheap username (same as login username)
    #[schema(example = "your-username")]
    pub api_user: String,

    /// API Key from Namecheap dashboard
    #[schema(example = "your-api-key")]
    pub api_key: String,

    /// Client IP address (must be whitelisted in Namecheap)
    /// If not provided, the server's public IP will be used
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,

    /// Use sandbox environment for testing
    #[serde(default)]
    pub sandbox: bool,
}

/// Route53 (AWS) credentials
///
/// AWS credentials for Route53 DNS management.
/// Create an IAM user with Route53FullAccess or a custom policy.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Route53Credentials {
    /// AWS Access Key ID
    #[schema(example = "AKIAIOSFODNN7EXAMPLE")]
    pub access_key_id: String,

    /// AWS Secret Access Key
    #[schema(example = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY")]
    pub secret_access_key: String,

    /// Optional: Session token (for temporary credentials)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,

    /// Optional: AWS Region (defaults to us-east-1)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// DigitalOcean credentials
///
/// DigitalOcean uses a simple API token for authentication.
/// Create at: https://cloud.digitalocean.com/account/api/tokens
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DigitalOceanCredentials {
    /// Personal Access Token with read/write scope
    #[schema(example = "dop_v1_your-token")]
    pub api_token: String,
}

/// deSEC credentials. The token is stored encrypted at rest.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct DeSecCredentials {
    /// deSEC API token with permission to list domains and read/write RRsets
    #[schema(example = "your-desec-api-token")]
    pub api_token: String,
}

impl std::fmt::Debug for DeSecCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeSecCredentials")
            .field("api_token", &"[REDACTED]")
            .finish()
    }
}

/// Google Cloud DNS credentials
///
/// GCP uses service account credentials for authentication.
/// Create a service account with DNS Administrator role.
/// Download the JSON key file from the GCP Console.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GcpCredentials {
    /// Service account email (from JSON key file)
    #[schema(example = "dns-admin@myproject.iam.gserviceaccount.com")]
    pub service_account_email: String,

    /// Private key (PEM format, from JSON key file)
    #[schema(example = "-----BEGIN PRIVATE KEY-----\n...\n-----END PRIVATE KEY-----")]
    pub private_key: String,

    /// GCP Project ID
    #[schema(example = "my-gcp-project")]
    pub project_id: String,
}

/// Azure DNS credentials
///
/// Azure uses service principal (app registration) credentials.
/// Create an app registration with DNS Zone Contributor role.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AzureCredentials {
    /// Azure Tenant ID (Directory ID)
    #[schema(example = "00000000-0000-0000-0000-000000000000")]
    pub tenant_id: String,

    /// Client ID (Application ID)
    #[schema(example = "00000000-0000-0000-0000-000000000000")]
    pub client_id: String,

    /// Client Secret
    #[schema(example = "your-client-secret")]
    pub client_secret: String,

    /// Azure Subscription ID
    #[schema(example = "00000000-0000-0000-0000-000000000000")]
    pub subscription_id: String,

    /// Resource Group name containing DNS zones
    #[schema(example = "my-resource-group")]
    pub resource_group: String,
}

/// PowerDNS Authoritative Server credentials
///
/// PowerDNS authenticates API calls with the static key set by the server's
/// `api-key` setting (`api=yes` and `webserver=yes` must also be enabled).
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct PowerDnsCredentials {
    /// PowerDNS webserver URL, with or without the `/api/v1` path
    #[schema(example = "http://127.0.0.1:8081")]
    pub api_url: String,

    /// Value of the server's `api-key` setting
    #[schema(example = "your-api-key")]
    pub api_key: String,

    /// Server ID in the API path (defaults to `localhost`, the only one a
    /// stock install exposes)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "localhost")]
    pub server_id: Option<String>,
}

impl std::fmt::Debug for PowerDnsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerDnsCredentials")
            .field("api_url", &self.api_url)
            .field("api_key", &"[REDACTED]")
            .field("server_id", &self.server_id)
            .finish()
    }
}

/// Pebble challtestsrv credentials (LOCAL DEV/TEST ONLY)
///
/// `pebble-challtestsrv` has no authentication -- the only thing needed is
/// its management API base URL (default `http://localhost:8055` when run
/// per the upstream Pebble docs). Never point this at anything but a local
/// Pebble test setup: it has no zone ownership model and will claim it can
/// manage any domain.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PebbleCredentials {
    /// Base URL of pebble-challtestsrv's management API
    #[schema(example = "http://localhost:8055")]
    pub management_url: String,
}

/// Unified provider credentials enum
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderCredentials {
    Cloudflare(CloudflareCredentials),
    Bunny(BunnyCredentials),
    Namecheap(NamecheapCredentials),
    Route53(Route53Credentials),
    DigitalOcean(DigitalOceanCredentials),
    DeSec(DeSecCredentials),
    Gcp(GcpCredentials),
    Azure(AzureCredentials),
    #[serde(rename = "powerdns")]
    PowerDns(PowerDnsCredentials),
    Pebble(PebbleCredentials),
}

impl ProviderCredentials {
    /// Get a masked representation of credentials for display
    pub fn masked(&self) -> serde_json::Value {
        match self {
            ProviderCredentials::Bunny(_) => serde_json::json!({"type": "bunny", "api_key": "***"}),
            ProviderCredentials::Cloudflare(c) => {
                serde_json::json!({
                    "type": "cloudflare",
                    "api_token": mask_string(&c.api_token),
                    "account_id": c.account_id.as_ref().map(|s| mask_string(s)),
                })
            }
            ProviderCredentials::Namecheap(c) => {
                serde_json::json!({
                    "type": "namecheap",
                    "api_user": c.api_user.clone(),
                    "api_key": mask_string(&c.api_key),
                    "client_ip": c.client_ip.clone(),
                    "sandbox": c.sandbox,
                })
            }
            ProviderCredentials::Route53(c) => {
                serde_json::json!({
                    "type": "route53",
                    "access_key_id": mask_string(&c.access_key_id),
                    "secret_access_key": "***",
                    "region": c.region.clone(),
                })
            }
            ProviderCredentials::DigitalOcean(c) => {
                serde_json::json!({
                    "type": "digitalocean",
                    "api_token": mask_string(&c.api_token),
                })
            }
            ProviderCredentials::DeSec(c) => {
                serde_json::json!({
                    "type": "desec",
                    "api_token": mask_string(&c.api_token),
                })
            }
            ProviderCredentials::Gcp(c) => {
                serde_json::json!({
                    "type": "gcp",
                    "service_account_email": c.service_account_email.clone(),
                    "private_key": "***",
                    "project_id": c.project_id.clone(),
                })
            }
            ProviderCredentials::Azure(c) => {
                serde_json::json!({
                    "type": "azure",
                    "tenant_id": mask_string(&c.tenant_id),
                    "client_id": mask_string(&c.client_id),
                    "client_secret": "***",
                    "subscription_id": mask_string(&c.subscription_id),
                    "resource_group": c.resource_group.clone(),
                })
            }
            ProviderCredentials::PowerDns(c) => {
                // The URL is configuration, not a secret; the key always is.
                serde_json::json!({
                    "type": "powerdns",
                    "api_url": c.api_url.clone(),
                    "api_key": "***",
                    "server_id": c.server_id.clone(),
                })
            }
            ProviderCredentials::Pebble(c) => {
                // No secret to mask -- the management URL is not sensitive
                // (it only makes sense pointed at a local Pebble instance).
                serde_json::json!({
                    "type": "pebble",
                    "management_url": c.management_url.clone(),
                })
            }
        }
    }
}

/// Mask a string, showing only first 4 and last 4 characters
fn mask_string(s: &str) -> String {
    let characters: Vec<char> = s.chars().collect();
    if characters.len() <= 8 {
        "***".to_string()
    } else {
        format!(
            "{}...{}",
            characters[..4].iter().collect::<String>(),
            characters[characters.len() - 4..]
                .iter()
                .collect::<String>()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mask_string() {
        assert_eq!(mask_string("short"), "***");
        assert_eq!(mask_string("🔐🔐🔐"), "***");
        assert_eq!(mask_string("🔐🔐🔐🔐12345"), "🔐🔐🔐🔐...2345");
        assert_eq!(mask_string("12345678"), "***");
        assert_eq!(mask_string("123456789"), "1234...6789");
        assert_eq!(mask_string("AKIAIOSFODNN7EXAMPLE"), "AKIA...MPLE");
    }

    #[test]
    fn test_cloudflare_credentials_masked() {
        let creds = ProviderCredentials::Cloudflare(CloudflareCredentials {
            api_token: "very-long-api-token-here".to_string(),
            account_id: Some("account-id-12345".to_string()),
        });

        let masked = creds.masked();
        assert_eq!(masked["type"], "cloudflare");
        assert_eq!(masked["api_token"], "very...here");
        assert_eq!(masked["account_id"], "acco...2345");
    }

    #[test]
    fn test_desec_credentials_are_masked() {
        let creds = ProviderCredentials::DeSec(DeSecCredentials {
            api_token: "desec-api-token-long-enough-to-mask".to_string(),
        });

        let masked = creds.masked();
        assert_eq!(masked["type"], "desec");
        assert_eq!(masked["api_token"], "dese...mask");
    }

    #[test]
    fn test_desec_credentials_use_the_api_discriminator_for_storage() {
        let credentials = ProviderCredentials::DeSec(DeSecCredentials {
            api_token: "desec-token".to_string(),
        });

        let value = serde_json::to_value(&credentials).unwrap();
        assert_eq!(value["type"], "desec");
        assert_eq!(
            serde_json::from_value::<ProviderCredentials>(value)
                .unwrap()
                .masked()["type"],
            "desec"
        );
    }

    #[test]
    fn test_namecheap_credentials_serialization() {
        let creds = NamecheapCredentials {
            api_user: "testuser".to_string(),
            api_key: "test-api-key".to_string(),
            client_ip: Some("1.2.3.4".to_string()),
            sandbox: true,
        };

        let json = serde_json::to_string(&creds).unwrap();
        let parsed: NamecheapCredentials = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.api_user, "testuser");
        assert_eq!(parsed.api_key, "test-api-key");
        assert_eq!(parsed.client_ip, Some("1.2.3.4".to_string()));
        assert!(parsed.sandbox);
    }

    #[test]
    fn powerdns_credentials_mask_the_key_and_keep_the_url() {
        let creds = ProviderCredentials::PowerDns(PowerDnsCredentials {
            api_url: "http://10.0.0.5:8081".to_string(),
            api_key: "super-secret-powerdns-key".to_string(),
            server_id: Some("localhost".to_string()),
        });

        let masked = creds.masked();
        assert_eq!(masked["type"], "powerdns");
        assert_eq!(masked["api_url"], "http://10.0.0.5:8081");
        assert_eq!(masked["api_key"], "***");
        assert_eq!(masked["server_id"], "localhost");
        assert!(!masked.to_string().contains("super-secret"));
        assert!(!format!("{creds:?}").contains("super-secret"));
    }

    #[test]
    fn powerdns_credentials_round_trip_with_the_powerdns_tag() {
        let json = r#"{"type":"powerdns","api_url":"http://pdns:8081","api_key":"k"}"#;
        let parsed: ProviderCredentials = serde_json::from_str(json).unwrap();
        match &parsed {
            ProviderCredentials::PowerDns(c) => {
                assert_eq!(c.api_url, "http://pdns:8081");
                assert_eq!(c.server_id, None);
            }
            other => panic!("Expected PowerDNS credentials, got {other:?}"),
        }
        let serialized = serde_json::to_string(&parsed).unwrap();
        assert!(serialized.contains("\"type\":\"powerdns\""));
        assert!(!serialized.contains("server_id"));
    }

    #[test]
    fn test_provider_credentials_tagged_serialization() {
        let creds = ProviderCredentials::Cloudflare(CloudflareCredentials {
            api_token: "test-token".to_string(),
            account_id: None,
        });

        let json = serde_json::to_string(&creds).unwrap();
        assert!(json.contains("\"type\":\"cloudflare\""));

        let parsed: ProviderCredentials = serde_json::from_str(&json).unwrap();
        match parsed {
            ProviderCredentials::Cloudflare(c) => {
                assert_eq!(c.api_token, "test-token");
            }
            _ => panic!("Expected Cloudflare credentials"),
        }
    }
}
