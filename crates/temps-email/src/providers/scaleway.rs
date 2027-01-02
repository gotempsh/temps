// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Scaleway Transactional Email provider implementation

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{debug, error};

use super::traits::{
    answer_leaves_acceptance_open, DnsRecord, DnsRecordStatus, DomainIdentity,
    DomainIdentityDetails, EmailProvider, EmailProviderType, ProviderDomainIdentity,
    SendEmailRequest, SendEmailResponse, VerificationStatus,
};
use crate::dns::DnsVerifier;
use crate::errors::EmailError;

/// Scaleway TEM credentials configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScalewayCredentials {
    pub api_key: String,
    pub project_id: String,
}

/// Verify that the given Scaleway credentials are accepted by the TEM API.
///
/// Makes a single authenticated read-only GET request to list domains for the
/// project (page_size=1). This validates the API key, project ID, and region
/// together without creating any resources.
///
/// Returns:
/// - `Ok(())` if credentials are accepted (even if the project has no domains yet).
/// - `Err(EmailError::InvalidCredentials)` if the API key or project access is
///   definitively rejected (HTTP 401 or 403).
/// - `Err(EmailError::ProviderUnreachable)` if the API could not be contacted
///   (network/DNS error or an unexpected HTTP status from the API).
pub(crate) async fn verify_scaleway_credentials(
    credentials: &ScalewayCredentials,
    region: &str,
) -> Result<(), EmailError> {
    let client = temps_core::http_client::client_builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|source| EmailError::ScalewayClientBuild { source })?;

    let url = format!("{}/regions/{}/domains", ScalewayProvider::BASE_URL, region);

    let response = client
        .get(&url)
        .query(&[
            ("project_id", credentials.project_id.as_str()),
            ("page_size", "1"),
        ])
        .header("X-Auth-Token", &credentials.api_key)
        .send()
        .await
        .map_err(|e| {
            let reason = if e.is_connect() {
                format!(
                    "could not connect to Scaleway API at {}. \
                     Verify that the Temps server can reach api.scaleway.com on port 443: {}",
                    url, e
                )
            } else if e.is_timeout() {
                format!(
                    "connection to Scaleway API timed out after 10 s. \
                     Verify that the Temps server can reach api.scaleway.com on port 443: {}",
                    e
                )
            } else {
                format!("network error reaching Scaleway API: {}", e)
            };
            EmailError::ProviderUnreachable {
                provider_type: "scaleway".to_string(),
                reason,
            }
        })?;

    match response.status() {
        s if s.is_success() => Ok(()),
        reqwest::StatusCode::UNAUTHORIZED => {
            let body = response.text().await.unwrap_or_else(|_| String::new());
            Err(EmailError::InvalidCredentials {
                provider_type: "scaleway".to_string(),
                reason: format!(
                    "the API key was rejected (HTTP 401). \
                     Check that the key is valid and has Transactional Email permissions. \
                     Scaleway error: {}",
                    body.trim()
                ),
            })
        }
        reqwest::StatusCode::FORBIDDEN => {
            let body = response.text().await.unwrap_or_else(|_| String::new());
            Err(EmailError::InvalidCredentials {
                provider_type: "scaleway".to_string(),
                reason: format!(
                    "access denied (HTTP 403). The API key does not have access to \
                     Transactional Email in project '{}'. \
                     Verify the project ID and that the key has the \
                     'transactional_email:write' permission. \
                     Scaleway error: {}",
                    credentials.project_id,
                    body.trim()
                ),
            })
        }
        reqwest::StatusCode::NOT_FOUND => Err(EmailError::InvalidCredentials {
            provider_type: "scaleway".to_string(),
            reason: format!(
                "region '{}' was not found on the Scaleway Transactional Email API. \
                     Valid regions are: fr-par, nl-ams.",
                region
            ),
        }),
        s => {
            let body = response.text().await.unwrap_or_else(|_| String::new());
            Err(EmailError::ProviderUnreachable {
                provider_type: "scaleway".to_string(),
                reason: format!(
                    "unexpected response from Scaleway API (HTTP {}): {}",
                    s,
                    body.trim()
                ),
            })
        }
    }
}

/// Scaleway TEM provider implementation
pub struct ScalewayProvider {
    client: Client,
    api_key: String,
    project_id: String,
    region: String,
}

impl ScalewayProvider {
    const BASE_URL: &'static str = "https://api.scaleway.com/transactional-email/v1alpha1";

    /// Create a new Scaleway provider with the given credentials
    pub fn new(credentials: &ScalewayCredentials, region: &str) -> Result<Self, EmailError> {
        let client = temps_core::http_client::client_builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|source| EmailError::ScalewayClientBuild { source })?;

        Ok(Self {
            client,
            api_key: credentials.api_key.clone(),
            project_id: credentials.project_id.clone(),
            region: region.to_string(),
        })
    }

    /// Get the Scaleway region
    pub fn region(&self) -> &str {
        &self.region
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}/regions/{}{}", Self::BASE_URL, self.region, path)
    }

    /// The body of the "send an email" call for `email`.
    fn send_request(
        &self,
        email: &SendEmailRequest,
    ) -> Result<ScalewaySendEmailRequest, EmailError> {
        // Scaleway has no field for a content id, so the HTML would show a
        // broken image; better to say so than to deliver that.
        if let Some(index) = email
            .attachments
            .iter()
            .position(|file| file.content_id().is_some())
        {
            return Err(EmailError::SendFailed {
                provider: "scaleway".to_string(),
                retryable: false,
                may_have_accepted: false,
                message: format!(
                    "Scaleway cannot show attached files inside the HTML body, and attachment \
                     {} has a content_id. Send it without one, or link to the image instead",
                    index + 1
                ),
            });
        }
        Ok(ScalewaySendEmailRequest {
            project_id: self.project_id.clone(),
            from: ScalewayEmailAddress {
                email: email.from.clone(),
                name: email.from_name.clone(),
            },
            to: email
                .to
                .iter()
                .map(|e| ScalewayEmailAddress {
                    email: e.clone(),
                    name: None,
                })
                .collect(),
            cc: email.cc.as_ref().map(|addrs| {
                addrs
                    .iter()
                    .map(|e| ScalewayEmailAddress {
                        email: e.clone(),
                        name: None,
                    })
                    .collect()
            }),
            bcc: email.bcc.as_ref().map(|addrs| {
                addrs
                    .iter()
                    .map(|e| ScalewayEmailAddress {
                        email: e.clone(),
                        name: None,
                    })
                    .collect()
            }),
            subject: email.subject.clone(),
            html: email.html.clone(),
            text: email.text.clone(),
            additional_headers: email
                .header_list("scaleway")?
                .into_iter()
                .map(|(key, value)| ScalewayHeader { key, value })
                .collect(),
            attachments: email
                .attachments
                .iter()
                .map(|file| ScalewayAttachment {
                    name: file.filename().to_string(),
                    content_type: file.content_type().to_string(),
                    content: STANDARD.encode(file.content()),
                })
                .collect(),
        })
    }
}

// Scaleway API response types

/// A single ready-to-publish DNS name/value pair from Scaleway's `records` object.
/// These are the full, ready-to-configure values Scaleway's console displays,
/// as opposed to the flat `spf_config`/`dkim_config` snippet fields.
#[derive(Debug, Deserialize)]
struct ScalewayRecordEntry {
    name: String,
    value: String,
}

/// The nested `records` object in Scaleway domain responses, containing
/// full ready-to-publish DNS records (not just the fragment/snippet fields).
#[derive(Debug, Deserialize)]
struct ScalewayDomainRecords {
    /// Full SPF record value (e.g. `v=spf1 include:_spf.tem.scaleway.com ~all`)
    spf: Option<ScalewayRecordEntry>,
    /// DKIM TXT record. Its name carries Scaleway's selector
    /// (`<selector>._domainkey.<domain>`), which is what Scaleway's own check
    /// resolves — never assume a fixed selector.
    dkim: Option<ScalewayRecordEntry>,
    /// Required blackhole MX record (e.g. `10 blackhole.tem.scaleway.com`)
    mx: Option<ScalewayRecordEntry>,
}

#[derive(Debug, Deserialize)]
struct ScalewayDomainResponse {
    id: String,
    name: String,
    status: String,
    /// Raw SPF snippet (`include:…` only). Prefer `records.spf.value` when present.
    spf_config: Option<String>,
    dkim_config: Option<String>,
    last_error: Option<String>,
    /// Ready-to-publish DNS records. Present on all current API responses.
    records: Option<ScalewayDomainRecords>,
}

#[derive(Debug, Deserialize)]
struct ScalewayListDomainsResponse {
    domains: Vec<ScalewayDomainResponse>,
}

/// The error for a send Scaleway answered with `status`. 429 is transient and
/// tried again. Other 4xx rejections are definitive (bad recipient, quota
/// exceeded on account level, etc.), and after a 5xx the email may be on its
/// way, so neither is.
fn scaleway_send_rejection(status: reqwest::StatusCode, body: &str) -> EmailError {
    EmailError::SendFailed {
        provider: "scaleway".to_string(),
        retryable: status == reqwest::StatusCode::TOO_MANY_REQUESTS,
        may_have_accepted: answer_leaves_acceptance_open(status.as_u16()),
        message: scaleway_send_rejection_message(status, body),
    }
}

/// Maps a single domain from Scaleway's list response to the provider-agnostic
/// summary type. Pure and free of I/O so it's unit-testable without a live
/// Scaleway connection — see the `send()` status-classification tests below
/// for the same pattern.
/// Error text for a rejected Scaleway send. The raw body is kept, and the
/// "checked domain" rejection gets the two things that actually cause it: the
/// sender's domain isn't one Scaleway has checked (DKIM/SPF not yet validated
/// on Scaleway's side), or the From address is on a different domain than the
/// one registered (e.g. `@example.com` when `send.example.com` is registered).
fn scaleway_send_rejection_message(status: reqwest::StatusCode, body: &str) -> String {
    let mut message = format!("Scaleway rejected send (HTTP {status}): {body}");
    if body.contains("checked domain") {
        message.push_str(
            ". The From address must use the exact domain registered in Scaleway (a \
             subdomain like send.example.com does not cover example.com), and Scaleway \
             must have checked it: its SPF and DKIM records must match what the domain \
             page shows. Run Verify DNS on the domain to see which record is missing.",
        );
    }
    message
}

/// The DKIM record Scaleway checks for this domain, as `(name, value)`.
///
/// Scaleway publishes the authoritative record in `records.dkim`; its selector
/// is not a fixed string (it was once assumed to be `scw`, which made Temps
/// verify a record Scaleway never looks at). The flat `dkim_config` value is
/// only a fallback for responses without `records`, paired with the project-ID
/// selector Scaleway uses.
fn scaleway_dkim_record(
    domain_response: &ScalewayDomainResponse,
    domain: &str,
    project_id: &str,
) -> Option<(String, String)> {
    if let Some(dkim) = domain_response
        .records
        .as_ref()
        .and_then(|r| r.dkim.as_ref())
    {
        return Some((
            dkim.name.trim_end_matches('.').to_string(),
            dkim.value.clone(),
        ));
    }
    domain_response
        .dkim_config
        .as_ref()
        .map(|value| (format!("{project_id}._domainkey.{domain}"), value.clone()))
}

/// The selector part of a `<selector>._domainkey.<domain>` record name.
fn dkim_selector_from_name(name: &str) -> Option<String> {
    name.split_once("._domainkey.")
        .map(|(selector, _)| selector.to_string())
}

/// Scaleway keeps a revoked domain as its own record (with `revoked_at`), and
/// adding the same name again creates a second record with a new ID.
const SCALEWAY_REVOKED_STATUS: &str = "revoked";

/// Map a Scaleway TEM domain status onto Temps' verification states.
///
/// Every status in Scaleway's `Domain.Status` enum is handled explicitly so a
/// terminal state (`revoked`, `locked`) is reported as a failure with a reason
/// instead of reading as "not started" — a revoked domain can never send again.
fn scaleway_verification_status(status: &str, last_error: Option<&str>) -> VerificationStatus {
    match status {
        "checked" | "verified" => VerificationStatus::Verified,
        "pending" | "unchecked" | "autoconfiguring" => VerificationStatus::Pending,
        "invalid" => {
            VerificationStatus::Failed(last_error.unwrap_or("DNS verification failed").to_string())
        }
        "locked" => VerificationStatus::Failed(
            last_error
                .unwrap_or("Scaleway has locked this domain; contact Scaleway support to unlock it")
                .to_string(),
        ),
        SCALEWAY_REVOKED_STATUS => VerificationStatus::Failed(
            "This domain was revoked in Scaleway and can no longer send. Add it again in \
             Scaleway and import the new domain."
                .to_string(),
        ),
        _ => VerificationStatus::NotStarted,
    }
}

/// Domains offered by the import picker. Revoked records are dropped: they can
/// never send again, and a domain that was revoked and re-added would otherwise
/// be listed twice under the same name, with the stale identity first.
fn importable_domains(domains: Vec<ScalewayDomainResponse>) -> Vec<ProviderDomainIdentity> {
    domains
        .into_iter()
        .filter(|domain| domain.status != SCALEWAY_REVOKED_STATUS)
        .map(scaleway_domain_to_identity)
        .collect()
}

fn scaleway_domain_to_identity(domain: ScalewayDomainResponse) -> ProviderDomainIdentity {
    let status = scaleway_verification_status(&domain.status, domain.last_error.as_deref());
    ProviderDomainIdentity {
        domain: domain.name,
        provider_identity_id: domain.id,
        status,
    }
}

#[derive(Debug, Deserialize)]
struct ScalewayEmailResponse {
    emails: Vec<ScalewayEmailInfo>,
}

#[derive(Debug, Deserialize)]
struct ScalewayEmailInfo {
    id: String,
    message_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct ScalewayCreateDomainRequest {
    project_id: String,
    domain_name: String,
}

#[derive(Serialize)]
struct ScalewaySendEmailRequest {
    project_id: String,
    from: ScalewayEmailAddress,
    to: Vec<ScalewayEmailAddress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cc: Option<Vec<ScalewayEmailAddress>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bcc: Option<Vec<ScalewayEmailAddress>>,
    subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    additional_headers: Vec<ScalewayHeader>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<ScalewayAttachment>,
}

#[derive(Serialize)]
struct ScalewayAttachment {
    name: String,
    #[serde(rename = "type")]
    content_type: String,
    /// Base64
    content: String,
}

#[derive(Debug, Serialize)]
struct ScalewayHeader {
    key: String,
    value: String,
}

#[derive(Debug, Serialize)]
struct ScalewayEmailAddress {
    email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

/// Split a Scaleway MX record value like `"10 blackhole.tem.scaleway.com"` into
/// `(priority, host)`. Falls back to `(None, raw_value)` when the format is
/// not `"<u16> <host>"` so no data is silently lost.
fn parse_scaleway_mx_value(raw: &str) -> (Option<u16>, String) {
    if let Some((priority_str, host)) = raw.split_once(' ') {
        if let Ok(priority) = priority_str.parse::<u16>() {
            return (Some(priority), host.to_string());
        }
    }
    (None, raw.to_string())
}

/// Import requests and previously stored identities share this boundary.
/// Build request paths only with the canonical UUID rendered by the parser.
/// The raw value is left out of the error: it may be arbitrary stored input.
fn scaleway_domain_id(raw: &str, operation: &str, domain: &str) -> Result<uuid::Uuid, EmailError> {
    uuid::Uuid::parse_str(raw).map_err(|_| {
        EmailError::Scaleway(format!(
            "Cannot {operation} domain '{domain}': the stored Scaleway domain ID is not a valid UUID"
        ))
    })
}

/// Verify that a Scaleway identity's own domain name matches the domain the
/// caller asked for. Without this check, a stale or mistyped
/// `provider_identity_id` (e.g. reused from a different domain) would
/// silently bind DNS records and verification status computed for someone
/// else's Scaleway identity to the requested domain.
fn check_identity_domain_matches(
    identity_id: impl std::fmt::Display,
    identity_domain: &str,
    requested_domain: &str,
) -> Result<(), EmailError> {
    if identity_domain.eq_ignore_ascii_case(requested_domain) {
        Ok(())
    } else {
        Err(EmailError::Scaleway(format!(
            "Scaleway identity '{}' belongs to domain '{}', not '{}'. \
             Refusing to bind a mismatched domain-to-identity pair.",
            identity_id, identity_domain, requested_domain
        )))
    }
}

#[async_trait]
impl EmailProvider for ScalewayProvider {
    async fn create_identity(&self, domain: &str) -> Result<DomainIdentity, EmailError> {
        debug!("Creating Scaleway identity for domain: {}", domain);

        let request = ScalewayCreateDomainRequest {
            project_id: self.project_id.clone(),
            domain_name: domain.to_string(),
        };

        let response = self
            .client
            .post(self.api_url("/domains"))
            .header("X-Auth-Token", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to create domain: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to create domain ({}): {}",
                status, body
            )));
        }

        let domain_response: ScalewayDomainResponse = response
            .json()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to parse domain response: {}", e)))?;
        let dkim_record = scaleway_dkim_record(&domain_response, domain, &self.project_id);

        // Prefer records.spf (full publishable record) over the raw spf_config snippet,
        // which is only the include:… fragment and not a valid SPF record on its own.
        let spf_record = if let Some(records_spf) = domain_response
            .records
            .as_ref()
            .and_then(|r| r.spf.as_ref())
        {
            Some(DnsRecord {
                record_type: "TXT".to_string(),
                name: records_spf.name.clone(),
                value: records_spf.value.clone(),
                priority: None,
                status: DnsRecordStatus::Pending,
            })
        } else {
            // Fallback: wrap the snippet in a minimal valid SPF record so the
            // user always gets a publishable value, even if records is absent.
            domain_response.spf_config.map(|spf_snippet| DnsRecord {
                record_type: "TXT".to_string(),
                name: domain.to_string(),
                value: format!("v=spf1 {} ~all", spf_snippet),
                priority: None,
                status: DnsRecordStatus::Pending,
            })
        };

        let dkim_selector = dkim_record
            .as_ref()
            .and_then(|(name, _)| dkim_selector_from_name(name));
        let dkim_records = dkim_record
            .map(|(name, value)| {
                vec![DnsRecord {
                    record_type: "TXT".to_string(),
                    name,
                    value,
                    priority: None,
                    status: DnsRecordStatus::Pending,
                }]
            })
            .unwrap_or_default();

        // Scaleway requires a blackhole MX record for domain verification.
        let mx_record = domain_response
            .records
            .as_ref()
            .and_then(|r| r.mx.as_ref())
            .map(|records_mx| {
                let (priority, host) = parse_scaleway_mx_value(&records_mx.value);
                DnsRecord {
                    record_type: "MX".to_string(),
                    name: records_mx.name.clone(),
                    value: host,
                    priority,
                    status: DnsRecordStatus::Pending,
                }
            });

        Ok(DomainIdentity {
            provider_identity_id: domain_response.id,
            spf_record,
            dkim_records,
            dkim_selector,
            mx_record,
            mail_from_subdomain: None,
        })
    }

    async fn verify_identity(
        &self,
        domain: &str,
        provider_identity_id: Option<&str>,
    ) -> Result<VerificationStatus, EmailError> {
        debug!("Verifying Scaleway identity for domain: {}", domain);

        let identity_id = provider_identity_id.ok_or_else(|| {
            EmailError::Scaleway(format!(
                "Cannot verify domain '{}': no Scaleway domain UUID is stored. \
                 The domain may not have completed initial provisioning.",
                domain
            ))
        })?;
        let identity_id = scaleway_domain_id(identity_id, "verify", domain)?;

        // Confirm the UUID still belongs to this domain before triggering a
        // provider-side check against it — the check is a side-effecting call
        // on Scaleway's identity, so a stale or mistyped `provider_identity_id`
        // must be rejected before it reaches a different domain's identity,
        // the same way `delete_identity` validates before its revoke call.
        let precheck_response = self
            .client
            .get(self.api_url(&format!("/domains/{}", identity_id)))
            .header("X-Auth-Token", &self.api_key)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to get domain: {}", e)))?;

        if !precheck_response.status().is_success() {
            let status = precheck_response.status();
            let body = precheck_response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to get domain ({}) before check: {}",
                status, body
            )));
        }

        let precheck_domain: ScalewayDomainResponse = precheck_response
            .json()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to parse domain response: {}", e)))?;

        check_identity_domain_matches(identity_id, &precheck_domain.name, domain)?;

        // Now trigger the check
        let check_response = self
            .client
            .post(self.api_url(&format!("/domains/{}/check", identity_id)))
            .header("X-Auth-Token", &self.api_key)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to check domain: {}", e)))?;

        if !check_response.status().is_success() {
            let status = check_response.status();
            let body = check_response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to check domain ({}): {}",
                status, body
            )));
        }

        // Then get the domain status
        let response = self
            .client
            .get(self.api_url(&format!("/domains/{}", identity_id)))
            .header("X-Auth-Token", &self.api_key)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to get domain: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to get domain ({}): {}",
                status, body
            )));
        }

        let domain_response: ScalewayDomainResponse = response
            .json()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to parse domain response: {}", e)))?;

        check_identity_domain_matches(identity_id, &domain_response.name, domain)?;

        Ok(scaleway_verification_status(
            &domain_response.status,
            domain_response.last_error.as_deref(),
        ))
    }

    async fn get_identity_details(
        &self,
        domain: &str,
        provider_identity_id: Option<&str>,
    ) -> Result<DomainIdentityDetails, EmailError> {
        debug!("Getting Scaleway identity details for domain: {}", domain);

        let identity_id = provider_identity_id.ok_or_else(|| {
            EmailError::Scaleway(format!(
                "Cannot get details for domain '{}': no Scaleway domain UUID is stored. \
                 The domain may not have completed initial provisioning.",
                domain
            ))
        })?;
        let identity_id = scaleway_domain_id(identity_id, "get details for", domain)?;

        // Get the domain status from Scaleway
        let response = self
            .client
            .get(self.api_url(&format!("/domains/{}", identity_id)))
            .header("X-Auth-Token", &self.api_key)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to get domain: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to get domain ({}): {}",
                status, body
            )));
        }

        let domain_response: ScalewayDomainResponse = response
            .json()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to parse domain response: {}", e)))?;

        check_identity_domain_matches(identity_id, &domain_response.name, domain)?;
        let dkim_record = scaleway_dkim_record(&domain_response, domain, &self.project_id);

        // Determine overall verification status
        let overall_status = scaleway_verification_status(
            &domain_response.status,
            domain_response.last_error.as_deref(),
        );

        // Verify records via DNS lookup for accurate per-record status
        let dns_verifier = DnsVerifier::new();

        // Build SPF record — prefer records.spf (full publishable record) over the
        // raw spf_config snippet, which is only the include:… fragment, wrapped
        // here in a minimal valid policy. The live policy is checked against the
        // value the user is told to publish, never against a constant.
        let spf = match domain_response
            .records
            .as_ref()
            .and_then(|r| r.spf.as_ref())
        {
            Some(record) => Some((record.name.clone(), record.value.clone())),
            None => domain_response
                .spf_config
                .map(|snippet| (domain.to_string(), format!("v=spf1 {snippet} ~all"))),
        };
        let spf_record = match spf {
            Some((name, value)) => Some(DnsRecord {
                status: dns_verifier.verify_spf_record(domain, &value).await,
                record_type: "TXT".to_string(),
                name,
                value,
                priority: None,
            }),
            None => None,
        };

        // Build DKIM record with DNS-verified status
        let dkim_records = match dkim_record {
            Some((dkim_name, dkim)) => {
                let dkim_status = dns_verifier.verify_txt_record(&dkim_name, &dkim).await;
                vec![DnsRecord {
                    record_type: "TXT".to_string(),
                    name: dkim_name,
                    value: dkim,
                    priority: None,
                    status: dkim_status,
                }]
            }
            None => Vec::new(),
        };

        // Scaleway requires a blackhole MX record for domain verification.
        let mx_record = if let Some(records_mx) =
            domain_response.records.as_ref().and_then(|r| r.mx.as_ref())
        {
            let (priority, host) = parse_scaleway_mx_value(&records_mx.value);
            let mx_status = dns_verifier
                .verify_mx_record(&records_mx.name, &host, priority)
                .await;
            Some(DnsRecord {
                record_type: "MX".to_string(),
                name: records_mx.name.clone(),
                value: host,
                priority,
                status: mx_status,
            })
        } else {
            None
        };

        Ok(DomainIdentityDetails {
            overall_status,
            spf_record,
            dkim_records,
            mx_record,
            mail_from_subdomain: None,
            manages_dns_records: true,
        })
    }

    async fn delete_identity(
        &self,
        domain: &str,
        provider_identity_id: Option<&str>,
    ) -> Result<(), EmailError> {
        debug!("Deleting Scaleway identity for domain: {}", domain);

        let identity_id = provider_identity_id.ok_or_else(|| {
            EmailError::Scaleway(format!(
                "Cannot delete domain '{}': no Scaleway domain UUID is stored. \
                 The domain may not have completed initial provisioning.",
                domain
            ))
        })?;
        let identity_id = scaleway_domain_id(identity_id, "delete", domain)?;

        // Deletion is destructive and irreversible, so confirm the UUID still
        // belongs to this domain before sending it — a stale or mistyped
        // `provider_identity_id` must never delete a different domain's
        // provider-side identity. See `check_identity_domain_matches`.
        let get_response = self
            .client
            .get(self.api_url(&format!("/domains/{}", identity_id)))
            .header("X-Auth-Token", &self.api_key)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to get domain: {}", e)))?;

        if !get_response.status().is_success() {
            let status = get_response.status();
            let body = get_response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to get domain ({}) before delete: {}",
                status, body
            )));
        }

        let domain_response: ScalewayDomainResponse = get_response
            .json()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to parse domain response: {}", e)))?;

        check_identity_domain_matches(identity_id, &domain_response.name, domain)?;

        // Scaleway's TEM API has no DELETE handler on /domains/{id} (it
        // 405s); domain removal is a POST to /domains/{id}/revoke instead —
        // see the Go SDK's RevokeDomain.
        let response = self
            .client
            .post(self.api_url(&format!("/domains/{}/revoke", identity_id)))
            .header("X-Auth-Token", &self.api_key)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to delete domain: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to delete domain ({}): {}",
                status, body
            )));
        }

        Ok(())
    }

    async fn send(&self, email: &SendEmailRequest) -> Result<SendEmailResponse, EmailError> {
        debug!("Sending email via Scaleway from: {}", email.from);

        let request = self.send_request(email)?;

        let response = self
            .client
            .post(self.api_url("/emails"))
            .header("X-Auth-Token", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                EmailError::ProviderDeliveryUnknown(format!(
                    "Scaleway request may have been accepted: {e}"
                ))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            error!("Failed to send email via Scaleway ({}): {}", status, body);
            return Err(scaleway_send_rejection(status, &body));
        }

        let email_response: ScalewayEmailResponse = response.json().await.map_err(|e| {
            EmailError::ProviderDeliveryUnknown(format!(
                "Scaleway accepted the request but returned an unreadable response: {e}"
            ))
        })?;

        let message_id = email_response
            .emails
            .first()
            .and_then(|e| e.message_id.clone())
            .or_else(|| email_response.emails.first().map(|e| e.id.clone()))
            .ok_or_else(|| {
                EmailError::ProviderDeliveryUnknown(
                    "Scaleway accepted the request but returned no message ID".to_string(),
                )
            })?;

        debug!("Email sent successfully, message_id: {}", message_id);

        Ok(SendEmailResponse { message_id })
    }

    fn provider_type(&self) -> EmailProviderType {
        EmailProviderType::Scaleway
    }

    async fn list_identities(&self) -> Result<Vec<ProviderDomainIdentity>, EmailError> {
        debug!("Listing Scaleway domains for project {}", self.project_id);

        // A single page is enough for an interactive "pick a domain to
        // import" picker — self-hosted TEM projects registering more than
        // 100 domains are not the case this UI is built for, and the
        // alternative (looping every page up front) risks an unbounded
        // number of requests for an operation triggered on every page load.
        let response = self
            .client
            .get(self.api_url("/domains"))
            .query(&[
                ("project_id", self.project_id.as_str()),
                ("page_size", "100"),
            ])
            .header("X-Auth-Token", &self.api_key)
            .send()
            .await
            .map_err(|e| EmailError::Scaleway(format!("Failed to list domains: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(EmailError::Scaleway(format!(
                "Failed to list domains ({}): {}",
                status, body
            )));
        }

        let list_response: ScalewayListDomainsResponse = response.json().await.map_err(|e| {
            EmailError::Scaleway(format!("Failed to parse domain list response: {}", e))
        })?;

        Ok(importable_domains(list_response.domains))
    }
}

#[cfg(test)]
mod tests;
