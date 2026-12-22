// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Domain management commands via HTTP API
//!
//! Provides CLI commands for managing domains and TLS certificates through the
//! Temps HTTP API. Supports creating domains with ACME challenges (HTTP-01 or DNS-01),
//! managing certificate orders, and importing custom certificates.

use anyhow::Context;
use chrono::{DateTime, Utc};
use clap::{ArgGroup, Args, Subcommand, ValueEnum};
use colored::Colorize;
use sea_orm::{ActiveModelTrait, Set};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use temps_entities::domains;
use temps_schema::establish_connection;
use x509_parser::prelude::*;

use super::api_url::management_api_url;

/// Domain and certificate management commands
#[derive(Args)]
pub struct DomainCommand {
    #[command(subcommand)]
    pub command: DomainSubcommand,
}

#[derive(Subcommand)]
pub enum DomainSubcommand {
    /// Create a new domain and request a TLS certificate via Let's Encrypt
    Add(AddDomainCommand),
    /// List all domains and their certificate status
    #[command(alias = "ls")]
    List(ListDomainsApiCommand),
    /// Show details for a specific domain
    Show(ShowDomainCommand),
    /// Delete a domain
    #[command(alias = "rm")]
    Delete(DeleteDomainCommand),
    /// Import a custom certificate for a domain (direct database access)
    Import(ImportCertificateCommand),
    /// Provision a certificate via HTTP-01 challenge
    Provision(ProvisionDomainCommand),
    /// Show on-demand TLS issuance status for a hostname (ADR-018)
    CertStatus(CertStatusCommand),
    /// Manage ACME certificate orders
    Order(OrderCommand),
}

/// Challenge type for Let's Encrypt validation
#[derive(Clone, ValueEnum, Debug)]
pub enum ChallengeType {
    /// HTTP-01 challenge (requires port 80 accessible)
    #[value(name = "http-01")]
    Http01,
    /// DNS-01 challenge (required for wildcard domains)
    #[value(name = "dns-01")]
    Dns01,
}

impl std::fmt::Display for ChallengeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChallengeType::Http01 => write!(f, "http-01"),
            ChallengeType::Dns01 => write!(f, "dns-01"),
        }
    }
}

// ========================================
// API-based commands
// ========================================

/// Create a new domain and request a TLS certificate
#[derive(Args)]
pub struct AddDomainCommand {
    /// Domain name (e.g., "example.com" or "*.example.com")
    #[arg(long, short = 'd')]
    pub domain: String,

    /// Challenge type for Let's Encrypt validation
    #[arg(long, short = 'c', value_enum)]
    pub challenge: ChallengeType,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,
}

/// List all domains via API
#[derive(Args)]
pub struct ListDomainsApiCommand {
    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,

    /// Only show hostnames in an on-demand TLS state (ADR-018), with
    /// error category and backoff-until columns
    #[arg(long, default_value = "false")]
    pub on_demand: bool,

    /// Output as JSON
    #[arg(long, default_value = "false")]
    pub json: bool,
}

/// Show on-demand TLS issuance status for a hostname
#[derive(Args)]
pub struct CertStatusCommand {
    /// Hostname to inspect (e.g. "myapp.1.2.3.4.sslip.io")
    #[arg(long, short = 'd')]
    pub domain: String,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,

    /// Output as JSON
    #[arg(long, default_value = "false")]
    pub json: bool,
}

/// Show details for a specific domain
#[derive(Args)]
#[command(group(
    ArgGroup::new("domain_identifier")
        .required(true)
        .multiple(false)
        .args(["id", "domain"])
))]
pub struct ShowDomainCommand {
    /// Domain ID (use either --id or --domain)
    #[arg(long)]
    pub id: Option<i32>,

    /// Domain hostname (e.g. example.com)
    #[arg(long, short = 'd')]
    pub domain: Option<String>,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,

    /// Output as JSON
    #[arg(long, default_value = "false")]
    pub json: bool,
}

/// Delete a domain
#[derive(Args)]
pub struct DeleteDomainCommand {
    /// Domain name to delete
    #[arg(long, short = 'd')]
    pub domain: String,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,

    /// Skip confirmation
    #[arg(long, short = 'y', default_value = "false")]
    pub yes: bool,
}

/// Provision a certificate via HTTP-01 challenge
#[derive(Args)]
pub struct ProvisionDomainCommand {
    /// Domain name to provision
    #[arg(long, short = 'd')]
    pub domain: String,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,
}

/// ACME certificate order management
#[derive(Args)]
pub struct OrderCommand {
    #[command(subcommand)]
    pub command: OrderSubcommand,
}

#[derive(Subcommand)]
pub enum OrderSubcommand {
    /// Create (or recreate) an ACME order for a domain
    Create(OrderCreateCommand),
    /// Show ACME order details (includes live challenge validation status)
    Show(OrderShowCommand),
    /// Cancel an ACME order
    Cancel(OrderCancelCommand),
    /// Finalize an ACME order (complete challenge and obtain certificate)
    Finalize(OrderFinalizeCommand),
    /// List all ACME orders
    #[command(alias = "ls")]
    List(OrderListCommand),
}

/// Create a new ACME order
#[derive(Args)]
pub struct OrderCreateCommand {
    /// Domain ID to create order for
    #[arg(long)]
    pub domain_id: i32,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,
}

/// Show ACME order details
#[derive(Args)]
pub struct OrderShowCommand {
    /// Domain ID to show order for
    #[arg(long)]
    pub domain_id: i32,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,

    /// Output as JSON
    #[arg(long, default_value = "false")]
    pub json: bool,
}

/// Cancel an ACME order
#[derive(Args)]
pub struct OrderCancelCommand {
    /// Domain ID to cancel order for
    #[arg(long)]
    pub domain_id: i32,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,

    /// Skip confirmation
    #[arg(long, short = 'y', default_value = "false")]
    pub yes: bool,
}

/// Finalize an ACME order
#[derive(Args)]
pub struct OrderFinalizeCommand {
    /// Domain ID to finalize order for
    #[arg(long)]
    pub domain_id: i32,

    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,
}

/// List all ACME orders
#[derive(Args)]
pub struct OrderListCommand {
    /// Temps API URL
    #[arg(long, env = "TEMPS_API_URL")]
    pub api_url: String,

    /// Temps API token
    #[arg(long, env = "TEMPS_API_TOKEN")]
    pub api_token: String,

    /// Output as JSON
    #[arg(long, default_value = "false")]
    pub json: bool,
}

// ========================================
// Import command (direct database access)
// ========================================

/// Import a custom certificate for a domain
#[derive(Args)]
pub struct ImportCertificateCommand {
    /// Domain name (e.g., "*.localho.st" or "app.example.com")
    #[arg(long, short = 'd')]
    pub domain: String,

    /// Path to the certificate file (PEM format)
    #[arg(long, short = 'c')]
    pub certificate: PathBuf,

    /// Path to the private key file (PEM format)
    #[arg(long, short = 'k')]
    pub private_key: PathBuf,

    /// Database URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    /// When unset, the installed `temps serve` service's URL is used.
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,

    /// Data directory containing the encryption key
    #[arg(long, env = "TEMPS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Overwrite existing certificate for this domain
    #[arg(long, default_value = "false")]
    pub force: bool,
}

// ========================================
// API response types
// ========================================

#[derive(Debug, Deserialize, Serialize)]
struct DomainResponse {
    id: i32,
    domain: String,
    status: String,
    expiration_time: Option<DateTime<Utc>>,
    last_renewed: Option<DateTime<Utc>>,
    dns_challenge_token: Option<String>,
    dns_challenge_value: Option<String>,
    last_error: Option<String>,
    last_error_type: Option<String>,
    is_wildcard: bool,
    verification_method: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    certificate: Option<String>,
    /// On-demand TLS negative-cache deadline (ADR-018). Present once the
    /// backend `DomainResponse` is extended in Layer 7; absent on older
    /// servers, so it is `serde(default)` for forward/backward compat.
    #[serde(default)]
    on_demand_backoff_until: Option<DateTime<Utc>>,
}

/// Latest on-demand TLS issuance attempt for a hostname (ADR-018 §5).
///
/// Returned by the planned Layer 7 endpoint `GET /domains/by-host/{hostname}/cert-status`,
/// which joins the most-recent `on_demand_cert_attempts` row with the current
/// `domains` row state.
#[derive(Debug, Deserialize, Serialize)]
struct CertStatusResponse {
    hostname: String,
    /// Current domain status (`on_demand_pending`, `on_demand_issuing`,
    /// `active`, `on_demand_failed`, ...). `None` when no domain row exists yet.
    status: Option<String>,
    /// Negative-cache deadline; set while in a failed backoff window.
    backoff_until: Option<DateTime<Utc>>,
    /// The most recent attempt row, if any attempts have been recorded.
    last_attempt: Option<CertAttemptResponse>,
}

/// One `on_demand_cert_attempts` row (ADR-018 §5).
#[derive(Debug, Deserialize, Serialize)]
struct CertAttemptResponse {
    id: i32,
    hostname: String,
    trigger: String,
    challenge_served: Option<bool>,
    acme_request_sent: Option<bool>,
    acme_response_status: Option<String>,
    outcome: String,
    error_chain: Option<String>,
    error_category: Option<String>,
    duration_ms: Option<i32>,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Serialize)]
struct DomainChallengeResponse {
    domain: String,
    txt_records: Vec<TxtRecord>,
    status: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct TxtRecord {
    name: String,
    value: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type")]
enum ProvisionApiResponse {
    #[serde(rename = "error")]
    Error(DomainErrorResponse),
    #[serde(rename = "complete")]
    Complete(DomainResponse),
    #[serde(rename = "pending")]
    Pending(DomainChallengeResponse),
}

#[derive(Debug, Deserialize, Serialize)]
struct DomainErrorResponse {
    message: String,
    code: String,
    details: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ListDomainsResponse {
    domains: Vec<DomainResponse>,
}

#[derive(Debug, Deserialize, Serialize)]
struct AcmeOrderResponse {
    id: i32,
    order_url: String,
    domain_id: i32,
    email: String,
    status: String,
    identifiers: serde_json::Value,
    authorizations: Option<serde_json::Value>,
    finalize_url: Option<String>,
    certificate_url: Option<String>,
    error: Option<String>,
    error_type: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    challenge_validation: Option<ChallengeValidationStatus>,
}

/// `GET /domains/{id}/order`: `order` is `null` when the domain has none.
#[derive(Debug, Deserialize, Serialize)]
struct DomainOrderResponse {
    order: Option<AcmeOrderResponse>,
    reason: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ChallengeValidationStatus {
    #[serde(rename = "type")]
    challenge_type: String,
    url: String,
    status: String,
    validated: Option<String>,
    error: Option<ChallengeError>,
    token: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct ChallengeError {
    #[serde(rename = "type")]
    error_type: String,
    detail: String,
    status: i32,
}

#[derive(Debug, Deserialize, Serialize)]
struct ListOrdersResponse {
    orders: Vec<AcmeOrderResponse>,
}

#[derive(Debug, Serialize)]
struct CreateDomainRequest {
    domain: String,
    challenge_type: String,
}

// ========================================
// Command execution
// ========================================

impl DomainCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        let rt = tokio::runtime::Runtime::new()?;

        rt.block_on(async {
            match self.command {
                DomainSubcommand::Add(cmd) => execute_add(cmd).await,
                DomainSubcommand::List(cmd) => execute_list_api(cmd).await,
                DomainSubcommand::Show(cmd) => execute_show(cmd).await,
                DomainSubcommand::Delete(cmd) => execute_delete(cmd).await,
                DomainSubcommand::Import(cmd) => execute_import(cmd).await,
                DomainSubcommand::Provision(cmd) => execute_provision(cmd).await,
                DomainSubcommand::CertStatus(cmd) => execute_cert_status(cmd).await,
                DomainSubcommand::Order(cmd) => match cmd.command {
                    OrderSubcommand::Create(c) => execute_order_create(c).await,
                    OrderSubcommand::Show(c) => execute_order_show(c).await,
                    OrderSubcommand::Cancel(c) => execute_order_cancel(c).await,
                    OrderSubcommand::Finalize(c) => execute_order_finalize(c).await,
                    OrderSubcommand::List(c) => execute_order_list(c).await,
                },
            }
        })
    }
}

// ========================================
// Helper: build API URL
// ========================================

fn api_url(base: &str, path: &str) -> String {
    management_api_url(base, path)
}

// ========================================
// Helper: handle API error responses
// ========================================

async fn handle_api_error(response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    anyhow::anyhow!("API request failed (HTTP {}): {}", status, body)
}

/// Decode a successful API response without hiding the endpoint and response
/// metadata that operators need when the server returns an unexpected body.
/// The body itself is deliberately omitted because domain responses can carry
/// certificate material and live DNS challenge values.
async fn parse_api_response<T: DeserializeOwned>(
    response: reqwest::Response,
    method: &str,
    url: &str,
) -> anyhow::Result<T> {
    let diagnostic_url = diagnostic_api_url(url);
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("missing content-type")
        .to_string();
    let body = response.bytes().await.map_err(|error| {
        anyhow::anyhow!(
            "Failed to read {} {} response (HTTP {}, content-type {}): {}",
            method,
            diagnostic_url,
            status,
            content_type,
            error
        )
    })?;

    serde_json::from_slice(&body).map_err(|error| {
        let hint = if content_type.contains("text/html") {
            " The server returned HTML instead of JSON; verify that --api-url points to the Temps instance (the CLI adds /api automatically)."
        } else {
            ""
        };
        anyhow::anyhow!(
            "Failed to decode {} {} response (HTTP {}, content-type {}): {}.{}",
            method,
            diagnostic_url,
            status,
            content_type,
            error,
            hint
        )
    })
}

/// Preserve the endpoint information needed to diagnose routing problems
/// without echoing URL userinfo, query credentials, or fragments into logs.
fn diagnostic_api_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return "<invalid API URL>".to_string();
    };
    if parsed.set_username("").is_err() {
        return "<redacted API URL>".to_string();
    }
    if parsed.set_password(None).is_err() {
        return "<redacted API URL>".to_string();
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.to_string()
}

// ========================================
// Helper: format API timestamps
// ========================================
//
// The domains API sends every timestamp as an ISO 8601 string, which the
// response types decode straight into `DateTime<Utc>`.

fn format_timestamp(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn format_date(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

// ========================================
// Add domain
// ========================================

async fn execute_add(cmd: AddDomainCommand) -> anyhow::Result<()> {
    let is_wildcard = cmd.domain.starts_with("*.");

    // Enforce dns-01 for wildcard domains
    if is_wildcard {
        if let ChallengeType::Http01 = cmd.challenge {
            return Err(anyhow::anyhow!(
                "Wildcard domains (*.example.com) require DNS-01 challenge. Use --challenge dns-01"
            ));
        }
    }

    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!(
        "{}",
        "   Creating Domain & Requesting Certificate"
            .bright_white()
            .bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!();
    println!(
        "  {} {}",
        "Domain:".bright_white(),
        cmd.domain.bright_cyan()
    );
    println!(
        "  {} {}",
        "Challenge:".bright_white(),
        cmd.challenge.to_string().bright_cyan()
    );
    println!(
        "  {} {}",
        "Type:".bright_white(),
        if is_wildcard { "Wildcard" } else { "Single" }.bright_cyan()
    );
    println!();

    let client = temps_core::http_client::client();
    let url = api_url(&cmd.api_url, "/domains");

    let request = CreateDomainRequest {
        domain: cmd.domain.clone(),
        challenge_type: cmd.challenge.to_string(),
    };

    println!("{} Requesting certificate...", "→".bright_blue());

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .header("Content-Type", "application/json")
        .json(&request)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let domain_resp: DomainResponse = parse_api_response(response, "POST", &url).await?;

    println!(
        "  {} Domain created (ID: {})",
        "✓".bright_green(),
        domain_resp.id
    );

    // Show domain details
    print_domain_details(&domain_resp);

    // Show challenge instructions based on challenge type
    print_challenge_instructions(&cmd.challenge, &domain_resp);

    println!();
    Ok(())
}

// ========================================
// Print challenge instructions (like UI)
// ========================================

fn print_challenge_instructions(challenge_type: &ChallengeType, domain: &DomainResponse) {
    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
    );

    match challenge_type {
        ChallengeType::Dns01 => {
            println!(
                "{}",
                "   DNS-01 Challenge Instructions".bright_yellow().bold()
            );
            println!(
                "{}",
                "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
            );
            println!();
            println!("  Add the following DNS TXT record to verify domain ownership:");
            println!();

            if let (Some(token), Some(value)) =
                (&domain.dns_challenge_token, &domain.dns_challenge_value)
            {
                println!(
                    "  {} {}",
                    "Record Name:".bright_white().bold(),
                    format!("_acme-challenge.{}", domain.domain.trim_start_matches("*."))
                        .bright_cyan()
                );
                println!(
                    "  {} {}",
                    "Record Type:".bright_white().bold(),
                    "TXT".bright_cyan()
                );
                println!(
                    "  {} {}",
                    "Record Value:".bright_white().bold(),
                    value.bright_cyan()
                );
                let _ = token; // token is stored but value is what goes in DNS
            } else {
                println!("  {} Challenge data not yet available.", "ℹ".bright_blue());
                println!(
                    "  {} Use 'temps domain order show --domain-id {}' to check challenge details.",
                    "→".bright_blue(),
                    domain.id
                );
            }

            println!();
            println!(
                "  {} After adding the DNS record:",
                "Next steps:".bright_white().bold()
            );
            println!("    1. Wait for DNS propagation (usually 1-5 minutes)");
            println!(
                "    2. Verify: {}",
                format!(
                    "dig TXT _acme-challenge.{}",
                    domain.domain.trim_start_matches("*.")
                )
                .bright_white()
            );
            println!(
                "    3. Finalize: {}",
                format!("temps domain order finalize --domain-id {}", domain.id).bright_white()
            );
        }
        ChallengeType::Http01 => {
            println!(
                "{}",
                "   HTTP-01 Challenge Instructions".bright_yellow().bold()
            );
            println!(
                "{}",
                "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_yellow()
            );
            println!();
            println!("  The HTTP-01 challenge requires port 80 to be publicly accessible.");
            println!("  Temps will automatically serve the challenge token.");
            println!();
            println!(
                "  {} Ensure your domain {} points to this server.",
                "→".bright_blue(),
                domain.domain.bright_cyan()
            );
            println!();
            println!("  {} Next steps:", "Next steps:".bright_white().bold());
            println!(
                "    1. Verify DNS: {}",
                format!("dig A {}", domain.domain).bright_white()
            );
            println!(
                "    2. Provision: {}",
                format!("temps domain provision -d {}", domain.domain).bright_white()
            );
            println!(
                "    {} Or finalize via order: {}",
                "→".bright_blue(),
                format!("temps domain order finalize --domain-id {}", domain.id).bright_white()
            );
        }
    }
}

// ========================================
// Print domain details
// ========================================

fn print_domain_details(domain: &DomainResponse) {
    println!();
    println!(
        "  {} {}",
        "Domain:".bright_white(),
        domain.domain.bright_cyan()
    );
    println!(
        "  {} {}",
        "ID:".bright_white(),
        domain.id.to_string().bright_cyan()
    );

    let status_colored = match domain.status.as_str() {
        "active" => domain.status.bright_green(),
        // Still serving a valid cert, but renewal failed — warn (yellow), not green/red.
        "active_renewal_failed" => domain.status.bright_yellow(),
        "pending" | "pending_dns" | "pending_validation" | "pending_http" => {
            domain.status.bright_yellow()
        }
        "failed" | "expired" => domain.status.bright_red(),
        _ => domain.status.normal(),
    };
    println!("  {} {}", "Status:".bright_white(), status_colored);
    println!(
        "  {} {}",
        "Type:".bright_white(),
        if domain.is_wildcard {
            "Wildcard"
        } else {
            "Single"
        }
        .bright_cyan()
    );
    println!(
        "  {} {}",
        "Verification:".bright_white(),
        domain.verification_method.bright_cyan()
    );

    if let Some(exp) = domain.expiration_time {
        println!(
            "  {} {}",
            "Expires:".bright_white(),
            format_timestamp(exp).bright_cyan()
        );
    }

    if let Some(ref err) = domain.last_error {
        println!("  {} {}", "Last Error:".bright_white(), err.bright_red());
    }
}

// ========================================
// On-demand TLS helpers (ADR-018)
// ========================================

/// Is this domain status one of the on-demand TLS state-machine states?
fn is_on_demand_status(status: &str) -> bool {
    matches!(
        status,
        "on_demand_pending" | "on_demand_issuing" | "on_demand_failed"
    )
}

/// Colorize an on-demand or standard domain status for terminal output.
fn colorize_domain_status(status: &str) -> colored::ColoredString {
    match status {
        "active" => status.bright_green(),
        // Still serving a valid cert, but renewal failed — warn (yellow), not green/red.
        "active_renewal_failed" => status.bright_yellow(),
        "pending" | "pending_dns" | "pending_validation" | "pending_http" | "on_demand_pending"
        | "on_demand_issuing" => status.bright_yellow(),
        "failed" | "expired" | "on_demand_failed" => status.bright_red(),
        _ => status.normal(),
    }
}

// ========================================
// List domains (API)
// ========================================

async fn execute_list_api(cmd: ListDomainsApiCommand) -> anyhow::Result<()> {
    let client = temps_core::http_client::client();
    let url = api_url(&cmd.api_url, "/domains");

    let response = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let list_resp: ListDomainsResponse = parse_api_response(response, "GET", &url).await?;

    // Filter to on-demand-state hostnames when --on-demand is set.
    let domains: Vec<&DomainResponse> = if cmd.on_demand {
        list_resp
            .domains
            .iter()
            .filter(|d| is_on_demand_status(&d.status))
            .collect()
    } else {
        list_resp.domains.iter().collect()
    };

    if cmd.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&domains)
                .map_err(|e| anyhow::anyhow!("Failed to serialize: {}", e))?
        );
        return Ok(());
    }

    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    let title = if cmd.on_demand {
        "                   On-Demand TLS Certificates"
    } else {
        "                      Domain Certificates"
    };
    println!("{}", title.bright_white().bold());
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!();

    if domains.is_empty() {
        let msg = if cmd.on_demand {
            "No hostnames are in an on-demand TLS state."
        } else {
            "No domains configured."
        };
        println!("  {} {}", "ℹ".bright_blue(), msg);
        println!();
        return Ok(());
    }

    if cmd.on_demand {
        // On-demand view: surface error category + backoff-until (ADR-018 §5).
        println!(
            "  {:<5} {:<40} {:<18} {:<16} {:<20}",
            "ID".bright_white().bold(),
            "HOSTNAME".bright_white().bold(),
            "STATUS".bright_white().bold(),
            "ERROR CATEGORY".bright_white().bold(),
            "BACKOFF UNTIL".bright_white().bold()
        );
        println!("  {}", "─".repeat(100));

        for domain in &domains {
            let error_category = domain
                .last_error_type
                .clone()
                .unwrap_or_else(|| "-".to_string());

            let backoff = domain
                .on_demand_backoff_until
                .map(format_timestamp)
                .unwrap_or_else(|| "-".to_string());

            println!(
                "  {:<5} {:<40} {:<18} {:<16} {:<20}",
                domain.id.to_string().bright_white(),
                domain.domain.bright_cyan(),
                colorize_domain_status(&domain.status),
                error_category,
                backoff
            );
        }

        println!();
        println!(
            "  {} Diagnose a hostname: {}",
            "→".bright_blue(),
            "temps domain cert-status -d <hostname>".bright_white()
        );
        println!();
        return Ok(());
    }

    println!(
        "  {:<5} {:<40} {:<18} {:<12} {:<12}",
        "ID".bright_white().bold(),
        "DOMAIN".bright_white().bold(),
        "STATUS".bright_white().bold(),
        "TYPE".bright_white().bold(),
        "EXPIRES".bright_white().bold()
    );
    println!("  {}", "─".repeat(90));

    for domain in &domains {
        let domain_type = if domain.is_wildcard {
            "wildcard"
        } else {
            "single"
        };

        let expiration = domain
            .expiration_time
            .map(format_date)
            .unwrap_or_else(|| "N/A".to_string());

        println!(
            "  {:<5} {:<40} {:<18} {:<12} {:<12}",
            domain.id.to_string().bright_white(),
            domain.domain.bright_cyan(),
            colorize_domain_status(&domain.status),
            domain_type,
            expiration
        );
    }

    println!();
    Ok(())
}

// ========================================
// Show domain
// ========================================

async fn execute_show(cmd: ShowDomainCommand) -> anyhow::Result<()> {
    let client = temps_core::http_client::client();
    let path = match (cmd.id, cmd.domain.as_deref()) {
        (Some(id), None) => format!("/domains/{id}"),
        (None, Some(domain)) => format!("/domains/by-host/{}", urlencoding::encode(domain)),
        _ => anyhow::bail!("Specify exactly one of --id or --domain"),
    };
    let url = api_url(&cmd.api_url, &path);

    let response = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let domain_resp: DomainResponse = parse_api_response(response, "GET", &url).await?;

    if cmd.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&domain_resp)
                .map_err(|e| anyhow::anyhow!("Failed to serialize: {}", e))?
        );
        return Ok(());
    }

    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!(
        "{}",
        "                      Domain Details".bright_white().bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );

    print_domain_details(&domain_resp);
    println!(
        "  {} {}",
        "Created:".bright_white(),
        format_timestamp(domain_resp.created_at).bright_cyan()
    );
    println!(
        "  {} {}",
        "Updated:".bright_white(),
        format_timestamp(domain_resp.updated_at).bright_cyan()
    );
    if let Some(renewed) = domain_resp.last_renewed {
        println!(
            "  {} {}",
            "Last Renewed:".bright_white(),
            format_timestamp(renewed).bright_cyan()
        );
    }

    println!();
    Ok(())
}

// ========================================
// Delete domain
// ========================================

async fn execute_delete(cmd: DeleteDomainCommand) -> anyhow::Result<()> {
    if !cmd.yes {
        println!(
            "{} Are you sure you want to delete domain '{}'? Use --yes to confirm.",
            "⚠".bright_yellow(),
            cmd.domain.bright_cyan()
        );
        return Ok(());
    }

    let client = temps_core::http_client::client();
    let url = api_url(
        &cmd.api_url,
        &format!("/domains/{}", urlencoding::encode(&cmd.domain)),
    );

    let response = client
        .delete(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    println!(
        "  {} Domain '{}' deleted successfully.",
        "✓".bright_green(),
        cmd.domain.bright_cyan()
    );

    Ok(())
}

// ========================================
// Provision domain (HTTP-01)
// ========================================

/// What to do with a pending provisioning. Without TXT records it is an
/// HTTP-01 challenge: the proxy serves its token, so the only step left is
/// validating the order once the CA can reach the domain.
fn pending_provision_lines(challenge: &DomainChallengeResponse) -> Vec<String> {
    if challenge.txt_records.is_empty() {
        return vec![format!(
            "  {} HTTP-01 challenge started for {}. Once port 80 of this domain reaches the \
             server, validate it with: temps domain order finalize --domain-id <id>",
            "⏳".bright_yellow(),
            challenge.domain.bright_cyan()
        )];
    }
    std::iter::once(format!(
        "  {} Challenge is pending. DNS records needed:",
        "⏳".bright_yellow()
    ))
    .chain(challenge.txt_records.iter().map(|record| {
        format!(
            "    {} {} = {}",
            "TXT".bright_white(),
            record.name.bright_cyan(),
            record.value.bright_white()
        )
    }))
    .collect()
}

async fn execute_provision(cmd: ProvisionDomainCommand) -> anyhow::Result<()> {
    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!(
        "{}",
        "   Provisioning Certificate (HTTP-01)"
            .bright_white()
            .bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!();

    let client = temps_core::http_client::client();
    let url = api_url(
        &cmd.api_url,
        &format!("/domains/{}/provision", urlencoding::encode(&cmd.domain)),
    );

    println!(
        "{} Provisioning certificate for {}...",
        "→".bright_blue(),
        cmd.domain.bright_cyan()
    );

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let provision_resp: ProvisionApiResponse = parse_api_response(response, "POST", &url).await?;

    match provision_resp {
        ProvisionApiResponse::Complete(domain) => {
            println!(
                "  {} Certificate provisioned successfully!",
                "✓".bright_green()
            );
            print_domain_details(&domain);
        }
        ProvisionApiResponse::Pending(challenge) => {
            for line in pending_provision_lines(&challenge) {
                println!("{line}");
            }
        }
        ProvisionApiResponse::Error(err) => {
            println!(
                "  {} Provisioning failed: {}",
                "✗".bright_red(),
                err.message.bright_red()
            );
            if let Some(details) = err.details {
                println!("    {}", details);
            }
        }
    }

    println!();
    Ok(())
}

// ========================================
// Cert status (on-demand TLS, ADR-018)
// ========================================

async fn execute_cert_status(cmd: CertStatusCommand) -> anyhow::Result<()> {
    let client = temps_core::http_client::client();
    let url = api_url(
        &cmd.api_url,
        &format!(
            "/domains/by-host/{}/cert-status",
            urlencoding::encode(&cmd.domain)
        ),
    );

    let response = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let status_resp: CertStatusResponse = parse_api_response(response, "GET", &url).await?;

    if cmd.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status_resp)
                .map_err(|e| anyhow::anyhow!("Failed to serialize: {}", e))?
        );
        return Ok(());
    }

    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!(
        "{}",
        "                 On-Demand TLS Certificate Status"
            .bright_white()
            .bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!();

    println!(
        "  {} {}",
        "Hostname:".bright_white(),
        status_resp.hostname.bright_cyan()
    );

    match status_resp.status.as_deref() {
        Some(status) => {
            println!(
                "  {} {}",
                "Status:".bright_white(),
                colorize_domain_status(status)
            );
        }
        None => {
            println!(
                "  {} {}",
                "Status:".bright_white(),
                "no domain record (never attempted)".bright_yellow()
            );
        }
    }

    if let Some(backoff) = status_resp.backoff_until {
        println!(
            "  {} {}",
            "Backoff Until:".bright_white(),
            format_timestamp(backoff).bright_yellow()
        );
    }

    match status_resp.last_attempt {
        Some(attempt) => {
            println!();
            println!("  {}", "Latest Attempt:".bright_white().bold());

            let outcome_colored = match attempt.outcome.as_str() {
                "issued" => attempt.outcome.bright_green(),
                "failed" => attempt.outcome.bright_red(),
                _ => attempt.outcome.bright_yellow(),
            };
            println!("    {} {}", "Outcome:".bright_white(), outcome_colored);

            println!(
                "    {} {}",
                "When:".bright_white(),
                format_timestamp(attempt.created_at).bright_cyan()
            );
            println!(
                "    {} {}",
                "Trigger:".bright_white(),
                attempt.trigger.bright_cyan()
            );

            if let Some(ref category) = attempt.error_category {
                println!(
                    "    {} {}",
                    "Error Category:".bright_white(),
                    category.bright_red()
                );
            }

            println!(
                "    {} {}",
                "Challenge Served:".bright_white(),
                format_optional_bool(attempt.challenge_served)
            );
            println!(
                "    {} {}",
                "ACME Request Sent:".bright_white(),
                format_optional_bool(attempt.acme_request_sent)
            );

            if let Some(ref acme_status) = attempt.acme_response_status {
                println!(
                    "    {} {}",
                    "ACME Response:".bright_white(),
                    acme_status.bright_cyan()
                );
            }

            if let Some(duration) = attempt.duration_ms {
                println!(
                    "    {} {}ms",
                    "Duration:".bright_white(),
                    duration.to_string().bright_cyan()
                );
            }

            if let Some(ref chain) = attempt.error_chain {
                println!();
                println!("    {}", "Error Chain:".bright_white().bold());
                for line in chain.lines() {
                    println!("      {}", line.bright_red());
                }
            }
        }
        None => {
            println!();
            println!(
                "  {} No on-demand issuance attempts recorded for this hostname.",
                "ℹ".bright_blue()
            );
        }
    }

    println!();
    Ok(())
}

/// Render an `Option<bool>` as a human-readable, colorized cell.
fn format_optional_bool(value: Option<bool>) -> colored::ColoredString {
    match value {
        Some(true) => "yes".bright_green(),
        Some(false) => "no".bright_red(),
        None => "n/a".normal(),
    }
}

// ========================================
// Order: Create
// ========================================

async fn execute_order_create(cmd: OrderCreateCommand) -> anyhow::Result<()> {
    println!();
    println!(
        "{} Creating ACME order for domain ID {}...",
        "→".bright_blue(),
        cmd.domain_id
    );

    let client = temps_core::http_client::client();
    let url = api_url(&cmd.api_url, &format!("/domains/{}/order", cmd.domain_id));

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let challenge_resp: DomainChallengeResponse =
        parse_api_response(response, "POST", &url).await?;

    println!(
        "  {} ACME order created for {}",
        "✓".bright_green(),
        challenge_resp.domain.bright_cyan()
    );
    println!(
        "  {} {}",
        "Status:".bright_white(),
        challenge_resp.status.bright_yellow()
    );

    if !challenge_resp.txt_records.is_empty() {
        println!();
        println!(
            "  {} Add the following DNS TXT record(s):",
            "DNS Records:".bright_white().bold()
        );
        println!();
        for record in &challenge_resp.txt_records {
            println!(
                "    {} {}",
                "Name:".bright_white(),
                record.name.bright_cyan()
            );
            println!(
                "    {} {}",
                "Value:".bright_white(),
                record.value.bright_white()
            );
            println!();
        }
        println!(
            "  {} After DNS propagation, finalize: {}",
            "→".bright_blue(),
            format!("temps domain order finalize --domain-id {}", cmd.domain_id).bright_white()
        );
    }

    println!();
    Ok(())
}

// ========================================
// Order: Show
// ========================================

async fn execute_order_show(cmd: OrderShowCommand) -> anyhow::Result<()> {
    let client = temps_core::http_client::client();
    let url = api_url(&cmd.api_url, &format!("/domains/{}/order", cmd.domain_id));

    let response = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let lookup: DomainOrderResponse = parse_api_response(response, "GET", &url).await?;

    if cmd.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&lookup)
                .map_err(|e| anyhow::anyhow!("Failed to serialize: {}", e))?
        );
        return Ok(());
    }

    let Some(order_resp) = lookup.order else {
        println!();
        println!(
            "  {} {}",
            "No ACME order:".bright_white(),
            lookup
                .reason
                .unwrap_or_else(|| format!("domain ID {} has no ACME order", cmd.domain_id))
                .bright_yellow()
        );
        println!();
        return Ok(());
    };

    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!(
        "{}",
        "                    ACME Order Details"
            .bright_white()
            .bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!();

    println!(
        "  {} {}",
        "Order ID:".bright_white(),
        order_resp.id.to_string().bright_cyan()
    );
    println!(
        "  {} {}",
        "Domain ID:".bright_white(),
        order_resp.domain_id.to_string().bright_cyan()
    );
    println!(
        "  {} {}",
        "Email:".bright_white(),
        order_resp.email.bright_cyan()
    );

    let status_colored = match order_resp.status.as_str() {
        "valid" | "ready" => order_resp.status.bright_green(),
        "pending" | "processing" => order_resp.status.bright_yellow(),
        "invalid" | "expired" | "deactivated" | "revoked" => order_resp.status.bright_red(),
        _ => order_resp.status.normal(),
    };
    println!("  {} {}", "Status:".bright_white(), status_colored);

    println!(
        "  {} {}",
        "Order URL:".bright_white(),
        order_resp.order_url.bright_white()
    );
    println!(
        "  {} {}",
        "Created:".bright_white(),
        format_timestamp(order_resp.created_at).bright_cyan()
    );

    if let Some(expires) = order_resp.expires_at {
        println!(
            "  {} {}",
            "Expires:".bright_white(),
            format_timestamp(expires).bright_cyan()
        );
    }

    if let Some(ref err) = order_resp.error {
        println!("  {} {}", "Error:".bright_white(), err.bright_red());
    }

    // Show challenge validation status
    if let Some(ref validation) = order_resp.challenge_validation {
        println!();
        println!("  {}", "Challenge Validation:".bright_white().bold());

        let validation_status = match validation.status.as_str() {
            "valid" => validation.status.bright_green(),
            "pending" => validation.status.bright_yellow(),
            "invalid" => validation.status.bright_red(),
            _ => validation.status.normal(),
        };

        println!(
            "    {} {}",
            "Type:".bright_white(),
            validation.challenge_type.bright_cyan()
        );
        println!("    {} {}", "Status:".bright_white(), validation_status);
        println!(
            "    {} {}",
            "Token:".bright_white(),
            validation.token.bright_white()
        );

        if let Some(ref validated) = validation.validated {
            println!(
                "    {} {}",
                "Validated:".bright_white(),
                validated.bright_green()
            );
        }

        if let Some(ref err) = validation.error {
            println!(
                "    {} {} ({})",
                "Error:".bright_white(),
                err.detail.bright_red(),
                err.error_type
            );
        }
    }

    println!();
    Ok(())
}

// ========================================
// Order: Cancel
// ========================================

async fn execute_order_cancel(cmd: OrderCancelCommand) -> anyhow::Result<()> {
    if !cmd.yes {
        println!(
            "{} Are you sure you want to cancel the order for domain ID {}? Use --yes to confirm.",
            "⚠".bright_yellow(),
            cmd.domain_id
        );
        return Ok(());
    }

    let client = temps_core::http_client::client();
    let url = api_url(&cmd.api_url, &format!("/domains/{}/order", cmd.domain_id));

    println!(
        "{} Cancelling ACME order for domain ID {}...",
        "→".bright_blue(),
        cmd.domain_id
    );

    let response = client
        .delete(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let domain_resp: DomainResponse = parse_api_response(response, "DELETE", &url).await?;

    println!(
        "  {} Order cancelled for domain '{}'",
        "✓".bright_green(),
        domain_resp.domain.bright_cyan()
    );
    println!(
        "  {} {}",
        "Status:".bright_white(),
        domain_resp.status.bright_yellow()
    );

    println!();
    Ok(())
}

// ========================================
// Order: Finalize
// ========================================

async fn execute_order_finalize(cmd: OrderFinalizeCommand) -> anyhow::Result<()> {
    println!();
    println!(
        "{} Finalizing ACME order for domain ID {}...",
        "→".bright_blue(),
        cmd.domain_id
    );

    let client = temps_core::http_client::client();
    let url = api_url(
        &cmd.api_url,
        &format!("/domains/{}/order/finalize", cmd.domain_id),
    );

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let domain_resp: DomainResponse = parse_api_response(response, "POST", &url).await?;

    match domain_resp.status.as_str() {
        "active" => {
            println!("  {} Certificate issued successfully!", "✓".bright_green());
            print_domain_details(&domain_resp);
        }
        "failed" => {
            println!("  {} Certificate issuance failed.", "✗".bright_red());
            print_domain_details(&domain_resp);
            println!();
            println!(
                "  {} You can recreate the order: {}",
                "→".bright_blue(),
                format!("temps domain order create --domain-id {}", cmd.domain_id).bright_white()
            );
        }
        _ => {
            println!(
                "  {} Order finalized. Current status: {}",
                "ℹ".bright_blue(),
                domain_resp.status.bright_yellow()
            );
            print_domain_details(&domain_resp);
        }
    }

    println!();
    Ok(())
}

// ========================================
// Order: List
// ========================================

async fn execute_order_list(cmd: OrderListCommand) -> anyhow::Result<()> {
    let client = temps_core::http_client::client();
    let url = api_url(&cmd.api_url, "/orders");

    let response = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", cmd.api_token))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to API: {}", e))?;

    if !response.status().is_success() {
        return Err(handle_api_error(response).await);
    }

    let list_resp: ListOrdersResponse = parse_api_response(response, "GET", &url).await?;

    if cmd.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&list_resp.orders)
                .map_err(|e| anyhow::anyhow!("Failed to serialize: {}", e))?
        );
        return Ok(());
    }

    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!(
        "{}",
        "                      ACME Orders".bright_white().bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_cyan()
    );
    println!();

    if list_resp.orders.is_empty() {
        println!("  {} No ACME orders found.", "ℹ".bright_blue());
        println!();
        return Ok(());
    }

    println!(
        "  {:<6} {:<12} {:<15} {:<30} {:<20}",
        "ID".bright_white().bold(),
        "DOMAIN ID".bright_white().bold(),
        "STATUS".bright_white().bold(),
        "EMAIL".bright_white().bold(),
        "CREATED".bright_white().bold()
    );
    println!("  {}", "─".repeat(85));

    for order in &list_resp.orders {
        let status_colored = match order.status.as_str() {
            "valid" | "ready" => order.status.bright_green(),
            "pending" | "processing" => order.status.bright_yellow(),
            "invalid" | "expired" | "deactivated" | "revoked" => order.status.bright_red(),
            _ => order.status.normal(),
        };

        println!(
            "  {:<6} {:<12} {:<15} {:<30} {:<20}",
            order.id.to_string().bright_white(),
            order.domain_id.to_string().bright_cyan(),
            status_colored,
            order.email,
            format_date(order.created_at)
        );
    }

    println!();
    Ok(())
}

// ========================================
// Import certificate (direct database access)
// ========================================

async fn execute_import(cmd: ImportCertificateCommand) -> anyhow::Result<()> {
    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_blue()
    );
    println!(
        "{}",
        "                  Import Custom Certificate"
            .bright_blue()
            .bold()
    );
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_blue()
    );
    println!();

    let database = crate::database_url_source::resolve_database_url(
        cmd.database_url.as_deref(),
        crate::database_url_source::UrlDiscovery::InstalledService,
    )?;
    database.announce_discovery();

    // The server's data directory and key with the server's database: the
    // stored private key must be encrypted with the key the server reads.
    let data_dir = match cmd.data_dir.clone() {
        Some(dir) => dir,
        None => match crate::server_secrets::service_data_dir(&database)? {
            Some(dir) => dir,
            None => get_data_dir(&None)?,
        },
    };
    let key = crate::server_secrets::encryption_key(&data_dir, &database)?;
    key.announce();
    let encryption_service = key.into_encryption()?;

    // Read certificate and private key files
    println!(
        "{} Reading certificate from: {}",
        "→".bright_blue(),
        cmd.certificate.display()
    );
    let certificate_pem = fs::read_to_string(&cmd.certificate).with_context(|| {
        format!(
            "Failed to read certificate file: {}",
            cmd.certificate.display()
        )
    })?;

    println!(
        "{} Reading private key from: {}",
        "→".bright_blue(),
        cmd.private_key.display()
    );
    let private_key_pem = fs::read_to_string(&cmd.private_key).with_context(|| {
        format!(
            "Failed to read private key file: {}",
            cmd.private_key.display()
        )
    })?;

    // Validate certificate format and extract expiration
    let expiration_time = validate_and_parse_certificate(&certificate_pem, &cmd.domain)?;

    // Validate private key format
    validate_private_key(&private_key_pem)?;

    // Encrypt the private key
    println!("{} Encrypting private key...", "→".bright_blue());
    let encrypted_private_key = encryption_service
        .encrypt_string(&private_key_pem)
        .map_err(|e| anyhow::anyhow!("Failed to encrypt private key: {}", e))?;

    // Connect to database
    println!("{} Connecting to database...", "→".bright_blue());
    let db = establish_connection(database.url()).await?;

    let stored = store_imported_certificate(
        db.as_ref(),
        &cmd.domain,
        cmd.force,
        &certificate_pem,
        encrypted_private_key,
        expiration_time,
    )
    .await?;
    let is_wildcard = stored.domain.starts_with("*.");

    println!();
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
    );
    println!("{} Certificate imported successfully!", "✓".bright_green());
    println!(
        "{}",
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━".bright_green()
    );
    println!();
    println!(
        "  {} {}",
        "Domain:".bright_white(),
        stored.domain.bright_cyan()
    );
    println!(
        "  {} {}",
        "Type:".bright_white(),
        if is_wildcard {
            "Wildcard"
        } else {
            "Single domain"
        }
        .bright_cyan()
    );
    println!(
        "  {} {}",
        "Expires:".bright_white(),
        expiration_time
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string()
            .bright_cyan()
    );
    println!("  {} {}", "Status:".bright_white(), "active".bright_green());
    println!();

    Ok(())
}

// ========================================
// Certificate validation helpers
// ========================================

fn get_data_dir(data_dir: &Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = data_dir {
        Ok(dir.clone())
    } else {
        let home = dirs::home_dir()
            .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?;
        Ok(home.join(".temps"))
    }
}

fn validate_and_parse_certificate(
    cert_pem: &str,
    expected_domain: &str,
) -> anyhow::Result<chrono::DateTime<Utc>> {
    // Parse PEM certificate
    let (_, pem) = parse_x509_pem(cert_pem.as_bytes())
        .map_err(|e| anyhow::anyhow!("Failed to parse certificate PEM: {:?}", e))?;

    // Parse X509 certificate
    let (_, cert) = X509Certificate::from_der(&pem.contents)
        .map_err(|e| anyhow::anyhow!("Failed to parse X509 certificate: {:?}", e))?;

    // Get expiration time
    let not_after = cert.validity().not_after;
    let expiration_timestamp = not_after.timestamp();
    let expiration_time = chrono::DateTime::from_timestamp(expiration_timestamp, 0)
        .ok_or_else(|| anyhow::anyhow!("Invalid certificate expiration timestamp"))?;

    // Check if certificate is expired
    if expiration_time < Utc::now() {
        return Err(anyhow::anyhow!(
            "Certificate is already expired (expired on {})",
            expiration_time.format("%Y-%m-%d %H:%M:%S UTC")
        ));
    }

    // Check certificate domains (CN and SANs)
    let mut cert_domains: Vec<String> = Vec::new();

    // Get Common Name
    if let Some(cn) = cert.subject().iter_common_name().next() {
        if let Ok(cn_str) = cn.as_str() {
            cert_domains.push(cn_str.to_string());
        }
    }

    // Get Subject Alternative Names
    if let Ok(Some(san_ext)) = cert.subject_alternative_name() {
        for name in &san_ext.value.general_names {
            if let GeneralName::DNSName(dns) = name {
                cert_domains.push(dns.to_string());
            }
        }
    }

    // Check if expected domain matches certificate
    let domain_matches = cert_domains.iter().any(|cert_domain| {
        if cert_domain == expected_domain {
            return true;
        }
        // Check wildcard matching
        if let Some(cert_suffix) = cert_domain.strip_prefix("*.") {
            if let Some(expected_suffix) = expected_domain.strip_prefix("*.") {
                return cert_suffix == expected_suffix;
            }
            // Check if expected is a subdomain of wildcard
            if let Some(expected_suffix) = expected_domain
                .strip_prefix(|c: char| c != '.')
                .and_then(|s| s.strip_prefix('.'))
            {
                return cert_suffix == expected_suffix;
            }
        }
        false
    });

    if !domain_matches {
        println!(
            "{} Certificate domains: {:?}",
            "⚠".bright_yellow(),
            cert_domains
        );
        println!(
            "{} Expected domain '{}' does not match certificate. Proceeding anyway...",
            "⚠".bright_yellow(),
            expected_domain
        );
    } else {
        println!("{} Certificate domain validated", "✓".bright_green());
    }

    println!(
        "{} Certificate expires: {}",
        "✓".bright_green(),
        expiration_time.format("%Y-%m-%d %H:%M:%S UTC")
    );

    Ok(expiration_time)
}

fn validate_private_key(key_pem: &str) -> anyhow::Result<()> {
    // Basic PEM format validation
    if !key_pem.contains("-----BEGIN") || !key_pem.contains("-----END") {
        return Err(anyhow::anyhow!(
            "Invalid private key format. Expected PEM format with BEGIN/END markers."
        ));
    }

    // Check for common private key types
    let valid_types = [
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----BEGIN EC PRIVATE KEY-----",
        "-----BEGIN ENCRYPTED PRIVATE KEY-----",
    ];

    let has_valid_type = valid_types.iter().any(|t| key_pem.contains(t));
    if !has_valid_type {
        return Err(anyhow::anyhow!(
            "Unsupported private key type. Expected RSA, EC, or PKCS#8 private key in PEM format."
        ));
    }

    println!("{} Private key format validated", "✓".bright_green());
    Ok(())
}

/// The `domains` row a certificate import wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportedDomainRow {
    id: i32,
    domain: String,
    created: bool,
}

/// Store an imported certificate on the `domains` row `requested` names.
///
/// The row is found the way the API finds it and the proxy serves it
/// ([`temps_domains::find_domain_row_by_name`]): the row stored under the
/// canonical lowercase name, else the one legacy row stored with other
/// capitals. An existing row is replaced only with
/// `force`; a new row is stored under the canonical name, as `POST /domains`
/// stores it, so the two never hold one hostname under two spellings.
async fn store_imported_certificate<C: sea_orm::ConnectionTrait + sea_orm::TransactionTrait>(
    db: &C,
    requested: &str,
    force: bool,
    certificate_pem: &str,
    encrypted_private_key: String,
    expiration_time: DateTime<Utc>,
) -> anyhow::Result<ImportedDomainRow> {
    let existing = temps_domains::find_domain_row_by_name(db, requested)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to look up domain '{}': {}", requested, e))?;

    if let Some(existing_domain) = existing {
        if !force {
            return Err(anyhow::anyhow!(
                "Domain '{}' already exists. Use --force to overwrite.",
                existing_domain.domain
            ));
        }

        println!(
            "{} Updating existing domain certificate...",
            "→".bright_yellow()
        );

        let id = existing_domain.id;
        // A legacy row stored with other capitals takes the canonical name
        // in the same update, so every consumer that matches a name exactly
        // finds the certificate under the name it is asked for.
        let txn = db.begin().await?;
        let renamed = temps_domains::take_canonical_name(&txn, &existing_domain)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to rename domain '{}' to its lowercase form: {}",
                    existing_domain.domain,
                    e
                )
            })?;
        let domain = renamed
            .clone()
            .unwrap_or_else(|| existing_domain.domain.clone());
        let mut domain_update: domains::ActiveModel = existing_domain.into();
        if let Some(canonical) = renamed {
            domain_update.domain = Set(canonical);
        }
        domain_update.certificate = Set(Some(certificate_pem.to_string()));
        domain_update.private_key = Set(Some(encrypted_private_key));
        domain_update.expiration_time = Set(Some(expiration_time));
        domain_update.status = Set("active".to_string());
        domain_update.last_renewed = Set(Some(Utc::now()));
        // An imported certificate ends any failed ACME or on-demand streak.
        domain_update.clear_certificate_failure();
        domain_update.verification_method = Set("manual".to_string());
        domain_update.updated_at = Set(Utc::now());

        domain_update.update(&txn).await?;
        txn.commit().await?;
        return Ok(ImportedDomainRow {
            id,
            domain,
            created: false,
        });
    }

    println!(
        "{} Creating new domain with certificate...",
        "→".bright_blue()
    );

    let domain = temps_domains::normalize_domain_name(requested);
    let new_domain = domains::ActiveModel {
        domain: Set(domain.clone()),
        certificate: Set(Some(certificate_pem.to_string())),
        private_key: Set(Some(encrypted_private_key)),
        expiration_time: Set(Some(expiration_time)),
        status: Set("active".to_string()),
        is_wildcard: Set(domain.starts_with("*.")),
        verification_method: Set("manual".to_string()),
        last_renewed: Set(Some(Utc::now())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };

    let row = new_domain.insert(db).await?;
    Ok(ImportedDomainRow {
        id: row.id,
        domain: row.domain,
        created: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `temps domain import` resolves the hostname the way the API does: a
    /// name registered through `POST /domains` (stored lowercase) is the row
    /// it updates under any spelling, never a second row next to it, and a
    /// new row is stored canonical too. An unrelated row stays untouched.
    #[tokio::test]
    async fn certificate_import_updates_the_registered_row_under_any_spelling() {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping certificate import test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.db.as_ref();
        let pending = |name: &str| domains::ActiveModel {
            domain: Set(name.to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        };
        // As `POST /domains` stores `App.Example.TEST`.
        let registered = pending("app.example.test").insert(db).await.unwrap();
        let neighbour = pending("other.example.test").insert(db).await.unwrap();
        let expires = Utc::now() + chrono::Duration::days(30);
        let pem = "-----BEGIN CERTIFICATE-----\nMIIB-test\n-----END CERTIFICATE-----\n";

        let refused = store_imported_certificate(
            db,
            "App.Example.TEST",
            false,
            pem,
            "encrypted".to_string(),
            expires,
        )
        .await
        .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("'app.example.test' already exists"),
            "{refused}"
        );

        let updated = store_imported_certificate(
            db,
            "App.Example.TEST",
            true,
            pem,
            "encrypted".to_string(),
            expires,
        )
        .await
        .unwrap();
        assert_eq!(
            updated,
            ImportedDomainRow {
                id: registered.id,
                domain: "app.example.test".to_string(),
                created: false,
            }
        );
        let rows = domains::Entity::find().all(db).await.unwrap();
        assert_eq!(rows.len(), 2, "no second row was inserted: {rows:?}");
        let row = rows.iter().find(|r| r.id == registered.id).unwrap();
        assert_eq!(row.status, "active");
        assert_eq!(row.verification_method, "manual");
        assert_eq!(row.certificate.as_deref(), Some(pem));
        let untouched = rows.iter().find(|r| r.id == neighbour.id).unwrap();
        assert_eq!(untouched.status, "pending");
        assert!(untouched.certificate.is_none());

        let created = store_imported_certificate(
            db,
            "*.New.Example.TEST.",
            false,
            pem,
            "encrypted".to_string(),
            expires,
        )
        .await
        .unwrap();
        assert!(created.created);
        assert_eq!(created.domain, "*.new.example.test");
        let stored = domains::Entity::find()
            .filter(domains::Column::Domain.eq("*.new.example.test"))
            .one(db)
            .await
            .unwrap()
            .expect("canonical row");
        assert!(stored.is_wildcard);
    }

    /// A certificate imported under the lowercase name onto the only row for
    /// it, a legacy one stored with capitals, is the one the proxy serves
    /// for that name: import and the proxy resolve a name to a row by the
    /// same rule.
    #[tokio::test]
    async fn a_certificate_imported_onto_a_legacy_row_is_served_by_the_proxy() {
        use sea_orm::EntityTrait;

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping legacy import test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.db.as_ref();
        let legacy = domains::ActiveModel {
            domain: Set("Legacy.Example.TEST".to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        // An ACME certificate an earlier order stored under its spelling.
        temps_entities::tls_acme_certificates::ActiveModel {
            domain: Set("Legacy.Example.TEST".to_string()),
            certificate: Set("old acme cert".to_string()),
            private_key: Set("old acme key".to_string()),
            expires_at: Set(Utc::now() + chrono::Duration::days(10)),
            issued_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        let encryption = std::sync::Arc::new(
            temps_core::EncryptionService::new(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .unwrap(),
        );
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["legacy.example.test".to_string()]).unwrap();
        let encrypted_key = encryption
            .encrypt_string(&signing_key.serialize_pem())
            .unwrap();

        let imported = store_imported_certificate(
            db,
            "legacy.example.test",
            true,
            &cert.pem(),
            encrypted_key,
            Utc::now() + chrono::Duration::days(30),
        )
        .await
        .unwrap();
        assert_eq!(imported.id, legacy.id, "the legacy row is the one updated");
        assert!(!imported.created);
        // It takes the canonical name with the certificate, so consumers
        // that match a name exactly find it: one row, spelled in lowercase.
        assert_eq!(imported.domain, "legacy.example.test");
        let rows = domains::Entity::find().all(db).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].id, legacy.id);
        assert_eq!(rows[0].domain, "legacy.example.test");
        assert_eq!(rows[0].verification_method, "manual");
        // Its ACME certificates move with it, so deleting the row later
        // still removes them.
        let acme: Vec<String> = temps_entities::tls_acme_certificates::Entity::find()
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.domain)
            .collect();
        assert_eq!(acme, vec!["legacy.example.test"]);

        let loader =
            temps_proxy::tls_cert_loader::CertificateLoader::new(test_db.db.clone(), encryption);
        let served = loader
            .load_certificate("legacy.example.test")
            .await
            .unwrap()
            .expect("the proxy serves the imported certificate");
        assert_eq!(served.0[0].as_ref(), cert.der().as_ref());
    }

    /// A pending answer without TXT records is an HTTP-01 challenge: the hint
    /// is the order to finalize, never DNS records to add; with records, the
    /// records.
    #[test]
    fn a_pending_http01_challenge_points_at_finalizing_its_order() {
        let pending = |txt_records: Vec<TxtRecord>| DomainChallengeResponse {
            domain: "app.example.com".to_string(),
            txt_records,
            status: "challenge_requested".to_string(),
        };
        let http01 = pending_provision_lines(&pending(vec![])).join("\n");
        assert!(http01.contains("app.example.com"), "{http01}");
        assert!(
            http01.contains("temps domain order finalize --domain-id"),
            "{http01}"
        );
        assert!(!http01.contains("TXT"), "{http01}");

        let dns = pending_provision_lines(&pending(vec![TxtRecord {
            name: "_acme-challenge.app.example.com".to_string(),
            value: "token".to_string(),
        }]))
        .join("\n");
        assert!(dns.contains("DNS records needed"), "{dns}");
        assert!(dns.contains("_acme-challenge.app.example.com"), "{dns}");
        assert!(!dns.contains("finalize"), "{dns}");
    }
    use axum::{
        http::{header, HeaderMap, StatusCode},
        response::{Html, IntoResponse},
        routing::get,
        Json, Router,
    };
    use clap::Parser;

    #[test]
    fn show_accepts_exactly_one_domain_identifier() {
        let common = ["--api-url", "http://127.0.0.1", "--api-token", "test-token"];

        let mut by_domain = vec!["temps", "domain", "show", "--domain", "example.com"];
        by_domain.extend(common);
        assert!(crate::Cli::try_parse_from(by_domain).is_ok());

        let mut by_id = vec!["temps", "domain", "show", "--id", "7"];
        by_id.extend(common);
        assert!(crate::Cli::try_parse_from(by_id).is_ok());

        let mut missing = vec!["temps", "domain", "show"];
        missing.extend(common);
        let missing_error = match crate::Cli::try_parse_from(missing) {
            Ok(_) => panic!("show without an identifier must fail"),
            Err(error) => error,
        };
        assert_eq!(
            missing_error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );

        let mut conflicting = vec![
            "temps",
            "domain",
            "show",
            "--id",
            "7",
            "--domain",
            "example.com",
        ];
        conflicting.extend(common);
        let conflict_error = match crate::Cli::try_parse_from(conflicting) {
            Ok(_) => panic!("show with both identifiers must fail"),
            Err(error) => error,
        };
        assert_eq!(
            conflict_error.kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn diagnostic_urls_redact_credentials_and_query_values() {
        let diagnostic = diagnostic_api_url(
            "https://operator:super-secret@example.com/api/domains?token=query-secret#fragment",
        );

        assert_eq!(diagnostic, "https://example.com/api/domains");
        assert!(!diagnostic.contains("operator"));
        assert!(!diagnostic.contains("super-secret"));
        assert!(!diagnostic.contains("query-secret"));
    }

    #[test]
    fn test_validate_private_key_rsa() {
        let rsa_key = r#"-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7MxszF8Pf0Q3/Y
-----END RSA PRIVATE KEY-----"#;

        assert!(validate_private_key(rsa_key).is_ok());
    }

    #[test]
    fn test_validate_private_key_pkcs8() {
        let pkcs8_key = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDRndVLkklx2zfF
-----END PRIVATE KEY-----"#;

        assert!(validate_private_key(pkcs8_key).is_ok());
    }

    #[test]
    fn test_validate_private_key_ec() {
        let ec_key = r#"-----BEGIN EC PRIVATE KEY-----
MHQCAQEEIBDl5iLbSt9+cjO0XBcY7TPLYJ1YK/sFsYl1qVRkuVQLoAcGBSuBBAAK
-----END EC PRIVATE KEY-----"#;

        assert!(validate_private_key(ec_key).is_ok());
    }

    #[test]
    fn test_validate_private_key_invalid() {
        let invalid_key = "not a valid key";
        assert!(validate_private_key(invalid_key).is_err());
    }

    #[test]
    fn test_validate_private_key_wrong_type() {
        let wrong_type = r#"-----BEGIN CERTIFICATE-----
MIIBkTCB+wIJAKHBfpeg...
-----END CERTIFICATE-----"#;

        assert!(validate_private_key(wrong_type).is_err());
    }

    #[test]
    fn test_challenge_type_display() {
        assert_eq!(ChallengeType::Http01.to_string(), "http-01");
        assert_eq!(ChallengeType::Dns01.to_string(), "dns-01");
    }

    #[test]
    fn test_wildcard_requires_dns01() {
        // Simulating the validation logic from execute_add
        let domain = "*.example.com";
        let is_wildcard = domain.starts_with("*.");
        assert!(is_wildcard);

        // HTTP-01 should be rejected for wildcards
        let challenge = ChallengeType::Http01;
        let should_reject = is_wildcard && matches!(challenge, ChallengeType::Http01);
        assert!(should_reject);

        // DNS-01 should be accepted for wildcards
        let challenge = ChallengeType::Dns01;
        let should_reject = is_wildcard && matches!(challenge, ChallengeType::Http01);
        assert!(!should_reject);
        let _ = challenge;
    }

    #[test]
    fn test_format_timestamp() {
        let at: DateTime<Utc> = "2023-11-14T22:13:20.250Z".parse().unwrap();
        assert_eq!(format_timestamp(at), "2023-11-14 22:13:20 UTC");
    }

    #[test]
    fn test_format_date() {
        let at: DateTime<Utc> = "2023-11-14T22:13:20Z".parse().unwrap();
        assert_eq!(format_date(at), "2023-11-14");
    }

    /// The domains API sends ISO 8601 strings; the epoch-millis numbers older
    /// builds of the CLI expected no longer decode, rather than turning into
    /// a wrong date.
    #[test]
    fn domain_timestamps_decode_from_iso_8601() {
        let domain = |created_at: &str| {
            serde_json::from_str::<DomainResponse>(&format!(
                r#"{{"id":1,"domain":"example.com","status":"active","expiration_time":null,
                    "last_renewed":null,"dns_challenge_token":null,"dns_challenge_value":null,
                    "last_error":null,"last_error_type":null,"is_wildcard":false,
                    "verification_method":"http-01","created_at":{created_at},
                    "updated_at":"2023-11-14T22:13:20Z","certificate":null}}"#
            ))
        };
        let parsed = domain(r#""2023-11-14T22:13:20Z""#).expect("an ISO timestamp decodes");
        assert_eq!(parsed.created_at.timestamp_millis(), 1_700_000_000_000);
        assert!(domain("1700000000000").is_err());

        let order: AcmeOrderResponse = serde_json::from_value(serde_json::json!({
            "id": 2, "order_url": "https://acme.test/order/2", "domain_id": 1,
            "email": "ops@example.com", "status": "pending", "identifiers": [],
            "authorizations": null, "finalize_url": null, "certificate_url": null,
            "error": null, "error_type": null,
            "created_at": "2023-11-14T22:13:20Z", "updated_at": "2023-11-14T22:13:20Z",
            "expires_at": "2023-11-21T22:13:20Z", "challenge_validation": null
        }))
        .expect("an ACME order with ISO timestamps decodes");
        assert_eq!(
            order.expires_at.map(format_date).as_deref(),
            Some("2023-11-21")
        );
    }

    #[test]
    fn test_api_url() {
        assert_eq!(
            api_url("http://localhost:3000", "/domains"),
            "http://localhost:3000/api/domains"
        );
        assert_eq!(
            api_url("http://localhost:3000/api/", "/domains"),
            "http://localhost:3000/api/domains"
        );
    }

    #[test]
    fn test_is_on_demand_status() {
        // On-demand state-machine states pass the filter (ADR-018 §3).
        assert!(is_on_demand_status("on_demand_pending"));
        assert!(is_on_demand_status("on_demand_issuing"));
        assert!(is_on_demand_status("on_demand_failed"));

        // Standard / manual domain states are excluded.
        assert!(!is_on_demand_status("active"));
        assert!(!is_on_demand_status("pending"));
        assert!(!is_on_demand_status("pending_http"));
        assert!(!is_on_demand_status("failed"));
        assert!(!is_on_demand_status("expired"));
        assert!(!is_on_demand_status(""));
    }

    #[test]
    fn test_format_optional_bool() {
        assert_eq!(format_optional_bool(Some(true)).to_string(), "yes");
        assert_eq!(format_optional_bool(Some(false)).to_string(), "no");
        assert_eq!(format_optional_bool(None).to_string(), "n/a");
    }

    #[test]
    fn test_colorize_domain_status_does_not_panic() {
        // Smoke-test all known statuses render some non-empty text.
        for status in [
            "active",
            "pending",
            "pending_http",
            "on_demand_pending",
            "on_demand_issuing",
            "on_demand_failed",
            "failed",
            "expired",
            "weird-unknown",
        ] {
            assert!(!colorize_domain_status(status).to_string().is_empty());
        }
    }

    #[test]
    fn test_cert_status_response_deserializes_without_attempt() {
        // The Layer 7 endpoint may return a hostname with no attempts yet.
        let json = r#"{
            "hostname": "myapp.1.2.3.4.sslip.io",
            "status": "on_demand_pending",
            "backoff_until": null,
            "last_attempt": null
        }"#;
        let parsed: CertStatusResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.hostname, "myapp.1.2.3.4.sslip.io");
        assert_eq!(parsed.status.as_deref(), Some("on_demand_pending"));
        assert!(parsed.backoff_until.is_none());
        assert!(parsed.last_attempt.is_none());
    }

    #[test]
    fn test_cert_status_response_deserializes_with_attempt() {
        let json = r#"{
            "hostname": "myapp.1.2.3.4.sslip.io",
            "status": "on_demand_failed",
            "backoff_until": "2023-11-14T22:13:20Z",
            "last_attempt": {
                "id": 7,
                "hostname": "myapp.1.2.3.4.sslip.io",
                "trigger": "tls_callback",
                "challenge_served": true,
                "acme_request_sent": true,
                "acme_response_status": "urn:ietf:params:acme:error:rateLimited",
                "outcome": "failed",
                "error_chain": "rate limited\n  caused by: too many certificates",
                "error_category": "rate_limited",
                "duration_ms": 4200,
                "created_at": "2023-11-14T22:13:20.500Z"
            }
        }"#;
        let parsed: CertStatusResponse = serde_json::from_str(json).unwrap();
        let attempt = parsed.last_attempt.expect("attempt present");
        assert_eq!(attempt.outcome, "failed");
        assert_eq!(attempt.error_category.as_deref(), Some("rate_limited"));
        assert_eq!(attempt.challenge_served, Some(true));
        assert_eq!(attempt.duration_ms, Some(4200));
        assert_eq!(attempt.created_at.timestamp_millis(), 1_700_000_000_500);
        assert_eq!(
            parsed.backoff_until.map(format_timestamp).as_deref(),
            Some("2023-11-14 22:13:20 UTC")
        );
    }

    #[test]
    fn test_domain_response_on_demand_backoff_defaults_to_none() {
        // Older servers that don't yet return on_demand_backoff_until must
        // still deserialize (serde(default)).
        let json = r#"{
            "id": 1,
            "domain": "myapp.1.2.3.4.sslip.io",
            "status": "on_demand_pending",
            "expiration_time": null,
            "last_renewed": null,
            "dns_challenge_token": null,
            "dns_challenge_value": null,
            "last_error": null,
            "last_error_type": null,
            "is_wildcard": false,
            "verification_method": "http-01",
            "created_at": "2023-11-14T22:13:20Z",
            "updated_at": "2023-11-14T22:13:20Z",
            "certificate": null
        }"#;
        let parsed: DomainResponse = serde_json::from_str(json).unwrap();
        assert!(parsed.on_demand_backoff_until.is_none());
    }

    #[tokio::test]
    async fn domain_list_uses_api_prefix_and_decodes_iso_timestamps_and_pem() {
        async fn domains(headers: HeaderMap) -> impl IntoResponse {
            if headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                != Some("Bearer test-token")
            {
                return StatusCode::UNAUTHORIZED.into_response();
            }

            Json(serde_json::json!({
                "domains": [{
                    "id": 7,
                    "domain": "example.com",
                    "status": "active",
                    "expiration_time": "2026-12-01T05:27:15Z",
                    "last_renewed": "2026-09-02T23:05:47.092Z",
                    "created_at": "2026-09-02T22:58:04.030Z",
                    "updated_at": "2026-09-02T23:05:47.092Z",
                    "certificate": "-----BEGIN CERTIFICATE-----\nMIIB-test-chain\n-----END CERTIFICATE-----\n",
                    "is_wildcard": false,
                    "verification_method": "dns-01"
                }],
                "total": 1,
                "page": 1,
                "page_size": 20
            }))
            .into_response()
        }

        let app = Router::new()
            .route("/api/domains", get(domains))
            // Mirrors the console SPA fallback that previously returned HTTP
            // 200 HTML for the CLI's incorrect `/domains` request.
            .fallback(|| async { Html("<html>Temps console</html>") });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("read test listener address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test router");
        });

        let result = execute_list_api(ListDomainsApiCommand {
            api_url: format!("http://{address}"),
            api_token: "test-token".to_string(),
            on_demand: false,
            json: true,
        })
        .await;

        server.abort();
        assert!(result.is_ok(), "domain list failed: {result:?}");
    }

    #[tokio::test]
    async fn domain_show_by_hostname_uses_encoded_api_route_and_decodes_response() {
        async fn domain_by_host(
            axum::extract::Path(hostname): axum::extract::Path<String>,
        ) -> impl IntoResponse {
            if hostname != "*.example.com" {
                return StatusCode::NOT_FOUND.into_response();
            }
            Json(serde_json::json!({
                "id": 7,
                "domain": hostname,
                "status": "active",
                "expiration_time": "2026-12-01T05:27:15Z",
                "created_at": "2026-09-02T22:58:04.030Z",
                "updated_at": "2026-09-02T23:05:47.092Z",
                "certificate": "-----BEGIN CERTIFICATE-----\nMIIB-test-chain\n-----END CERTIFICATE-----\n",
                "is_wildcard": true,
                "verification_method": "dns-01"
            }))
            .into_response()
        }

        let app = Router::new().route("/api/domains/by-host/{hostname}", get(domain_by_host));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("read test listener address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test router");
        });

        let result = execute_show(ShowDomainCommand {
            id: None,
            domain: Some("*.example.com".to_string()),
            api_url: format!("http://{address}"),
            api_token: "test-token".to_string(),
            json: true,
        })
        .await;

        server.abort();
        assert!(result.is_ok(), "domain show failed: {result:?}");
    }

    #[tokio::test]
    async fn html_decode_error_identifies_endpoint_and_configuration_hint() {
        let app = Router::new().route(
            "/api/domains",
            get(|| async { Html("<html>not JSON</html>") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address = listener.local_addr().expect("read test listener address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test router");
        });

        let error = execute_list_api(ListDomainsApiCommand {
            api_url: format!("http://{address}"),
            api_token: "test-token".to_string(),
            on_demand: false,
            json: true,
        })
        .await
        .expect_err("HTML response must not decode as a domain list");

        server.abort();
        let message = error.to_string();
        assert!(message.contains("GET http://"));
        assert!(message.contains("/api/domains"));
        assert!(message.contains("text/html"));
        assert!(message.contains("CLI adds /api automatically"));
        assert!(
            !message.contains("not JSON"),
            "response body leaked: {message}"
        );
    }
}
