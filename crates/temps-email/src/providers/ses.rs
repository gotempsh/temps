// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! AWS SES email provider implementation

use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_sesv2::{
    config::{Credentials, Region},
    error::ProvideErrorMetadata,
    primitives::Blob,
    types::{
        Attachment, AttachmentContentDisposition, AttachmentContentTransferEncoding, Body, Content,
        Destination, EmailContent, IdentityType, Message, MessageHeader,
    },
    Client,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, error};

use super::traits::{
    DnsRecord, DnsRecordStatus, DomainIdentity, DomainIdentityDetails, EmailProvider,
    EmailProviderType, ProviderDomainIdentity, SendEmailRequest, SendEmailResponse,
    VerificationStatus, DEFAULT_MAIL_FROM_SUBDOMAIN,
};
use crate::attachments::EmailAttachment;
use crate::dns::DnsVerifier;
use crate::errors::EmailError;

/// One attached file as SES takes it. Files with a content id are inline when
/// there is an HTML body to show them. SES defaults to 7-bit transfer
/// encoding, which would corrupt every file that is not plain ASCII.
fn ses_attachment(file: &EmailAttachment, has_html: bool) -> Result<Attachment, EmailError> {
    let disposition = if has_html && file.content_id().is_some() {
        AttachmentContentDisposition::Inline
    } else {
        AttachmentContentDisposition::Attachment
    };
    Attachment::builder()
        .file_name(file.filename())
        .content_type(file.content_type())
        .set_content_id(file.content_id().map(str::to_string))
        .content_disposition(disposition)
        .content_transfer_encoding(AttachmentContentTransferEncoding::Base64)
        .raw_content(Blob::new(file.content().to_vec()))
        .build()
        .map_err(|e| EmailError::AwsSes(format!("Failed to build an attachment: {e}")))
}

/// The headers `email` adds, as SES takes them.
///
/// SES refuses the whole email when a header has no value, so one without is
/// left out. It also refuses one that is too long, or one header too many,
/// with an error that does not say which; that is checked here, before any
/// request.
fn ses_headers(email: &SendEmailRequest) -> Result<Vec<MessageHeader>, EmailError> {
    // Encoding only makes a value longer, so a value already too long is
    // refused without encoding it.
    for (name, value) in email.headers.iter().flatten() {
        if !value.is_empty() {
            check_ses_header_length(name, value)?;
        }
    }
    let headers: Vec<_> = email
        .header_list("ses")?
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect();
    if headers.len() > MAX_SES_HEADERS {
        return Err(ses_header_refusal(format!(
            "The email has {} headers, counting the In-Reply-To and References of a reply; \
             Amazon SES accepts {MAX_SES_HEADERS}",
            headers.len()
        )));
    }
    headers
        .into_iter()
        .map(|(name, value)| {
            check_ses_header_length(&name, &value)?;
            MessageHeader::builder()
                .name(&name)
                .value(value)
                .build()
                .map_err(|e| EmailError::AwsSes(format!("Failed to build the {name} header: {e}")))
        })
        .collect()
}

fn check_ses_header_length(name: &str, value: &str) -> Result<(), EmailError> {
    if name.len() <= MAX_SES_HEADER_NAME_CHARS && name.len() + value.len() <= MAX_SES_HEADER_CHARS {
        return Ok(());
    }
    let shown: String = name.chars().take(MAX_SES_HEADER_NAME_CHARS).collect();
    Err(ses_header_refusal(format!(
        "The header {shown} is too long for Amazon SES, which accepts \
         {MAX_SES_HEADER_NAME_CHARS} characters for a name and \
         {MAX_SES_HEADER_CHARS} for a name and its value together"
    )))
}

fn ses_header_refusal(message: String) -> EmailError {
    EmailError::SendFailed {
        provider: "ses".to_string(),
        retryable: false,
        message,
    }
}

/// Most headers SES accepts in one email.
const MAX_SES_HEADERS: usize = 15;
/// Longest header name SES accepts.
const MAX_SES_HEADER_NAME_CHARS: usize = 126;
/// Longest header SES accepts, name and value together.
const MAX_SES_HEADER_CHARS: usize = 996;

/// AWS error codes that mean the credentials themselves are wrong, so no retry
/// and no later call can ever succeed with them.
///
/// `UnrecognizedClientException` is the one SESv2 actually returns for an
/// access key AWS has never seen -- the others are the forms other AWS
/// services and signing paths use for the same condition. `AccessDenied` is
/// deliberately absent: it proves the key reached AWS and was authenticated,
/// it simply lacks one permission.
const SES_CREDENTIAL_REJECTION_CODES: &[&str] = &[
    "UnrecognizedClientException",
    "InvalidClientTokenId",
    "SignatureDoesNotMatch",
    "AuthFailure",
    "InvalidAccessKeyId",
    "InvalidSignatureException",
    "ExpiredToken",
    "ExpiredTokenException",
];

/// Ceiling on one SES API operation, retries included.
///
/// The SDK's default behaviour bounds the TCP connect only, so an endpoint
/// that accepts the connection and then never answers would hold the caller
/// (a provider save, a domain setup, a test email) open forever.
pub(crate) const SES_OPERATION_TIMEOUT_SECONDS: u64 = 30;

/// Ceiling on establishing the connection to the SES endpoint.
const SES_CONNECT_TIMEOUT_SECONDS: u64 = 10;

/// Build the SDK configuration every SES client in this crate uses, with an
/// explicit operation deadline.
async fn load_ses_config(
    credentials: &SesCredentials,
    region: &str,
    credentials_source: &'static str,
    operation_timeout: std::time::Duration,
) -> aws_config::SdkConfig {
    let creds = Credentials::new(
        &credentials.access_key_id,
        &credentials.secret_access_key,
        None,
        None,
        credentials_source,
    );

    let timeouts = aws_config::timeout::TimeoutConfig::builder()
        .connect_timeout(std::time::Duration::from_secs(SES_CONNECT_TIMEOUT_SECONDS))
        .operation_timeout(operation_timeout)
        .build();

    let mut config_builder = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new(region.to_string()))
        .credentials_provider(creds)
        .timeout_config(timeouts);

    // A custom endpoint URL (e.g. LocalStack or another AWS-compatible service).
    if let Some(ref endpoint_url) = credentials.endpoint_url {
        config_builder = config_builder.endpoint_url(endpoint_url);
    }

    config_builder.load().await
}

/// Whether an AWS error code means "these credentials are wrong".
fn is_ses_credential_rejection(code: &str) -> bool {
    SES_CREDENTIAL_REJECTION_CODES.contains(&code)
}

/// Turn an SES SDK error from a domain-management call into a typed
/// `EmailError`.
///
/// `Display` on an `SdkError` prints the bare string "service error", which
/// tells an operator nothing about what AWS refused; the AWS error code lives
/// in the response metadata. Credentials AWS rejected become
/// `InvalidCredentials` so the caller gets a 4xx naming the cause instead of
/// an opaque 500.
fn map_ses_api_error<E>(operation: &str, error: &aws_sdk_sesv2::error::SdkError<E>) -> EmailError
where
    E: std::fmt::Display + std::fmt::Debug + ProvideErrorMetadata,
{
    if matches!(error, aws_sdk_sesv2::error::SdkError::TimeoutError(_)) {
        return EmailError::ProviderTimeout {
            provider: "ses".to_string(),
            operation: operation.to_string(),
            timeout_secs: SES_OPERATION_TIMEOUT_SECONDS,
        };
    }

    let code = error.code().unwrap_or_default();
    let details = extract_ses_error_details(error);

    if is_ses_credential_rejection(code) {
        return EmailError::InvalidCredentials {
            provider_type: "ses".to_string(),
            reason: format!(
                "AWS rejected the credentials ({code}) while {operation}. \
                 Check the access key ID and secret access key: {details}"
            ),
        };
    }

    if code.is_empty() {
        EmailError::AwsSes(format!("Failed while {operation}: {details}"))
    } else {
        EmailError::AwsSes(format!("Failed while {operation} ({code}): {details}"))
    }
}

/// Extract detailed error information from AWS SES SDK errors
fn extract_ses_error_details<E: std::fmt::Display + std::fmt::Debug>(
    e: &aws_sdk_sesv2::error::SdkError<E>,
) -> String {
    use aws_sdk_sesv2::error::SdkError;

    match e {
        SdkError::ServiceError(service_err) => {
            // Get the underlying service error message
            let err = service_err.err();
            format!("{}", err)
        }
        SdkError::TimeoutError(_) => {
            "Request timed out. Please check your network connection and try again.".to_string()
        }
        SdkError::DispatchFailure(dispatch_err) => {
            if dispatch_err.is_io() {
                "Network error: Unable to connect to AWS SES. Please verify your network connection and credentials.".to_string()
            } else if dispatch_err.is_timeout() {
                "Connection timed out. Please try again.".to_string()
            } else if dispatch_err.is_user() {
                format!("Configuration error: {:?}", dispatch_err)
            } else {
                format!("Connection failed: {:?}", dispatch_err)
            }
        }
        SdkError::ConstructionFailure(_) => {
            "Invalid request configuration. Please check your email parameters.".to_string()
        }
        SdkError::ResponseError(resp_err) => {
            format!("Unexpected response from AWS: {:?}", resp_err)
        }
        _ => {
            // Fallback to the debug representation for unknown errors
            format!("{:?}", e)
        }
    }
}

/// Classify the result of an SES `send_email` call with retryability information.
///
/// Unlike the generic `map_ses_send_error`, this function has access to the
/// concrete `SendEmailError` variants so it can distinguish retryable throttles
/// (TooManyRequestsException, LimitExceededException) from permanent rejections
/// (MessageRejected, SendingPausedException, AccountSuspendedException, etc.).
///
/// The retryability classification uses typed enum variant matching, never
/// string-matching on error message text.
fn classify_ses_send_retryability(
    error: aws_sdk_sesv2::error::SdkError<aws_sdk_sesv2::operation::send_email::SendEmailError>,
) -> EmailError {
    use aws_sdk_sesv2::error::SdkError;

    let details = extract_ses_error_details(&error);
    match &error {
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => {
            EmailError::ProviderDeliveryUnknown(format!(
                "AWS SES request may have been accepted: {details}"
            ))
        }
        SdkError::ConstructionFailure(_) => {
            // Request was never sent — definitively not accepted, configuration error.
            EmailError::SendFailed {
                provider: "ses".to_string(),
                retryable: false,
                message: details,
            }
        }
        SdkError::ServiceError(service_err) => {
            // TooManyRequestsException and LimitExceededException are transient
            // throttles; every other service error is a definitive rejection.
            let retryable = service_err.err().is_too_many_requests_exception()
                || service_err.err().is_limit_exceeded_exception();
            EmailError::SendFailed {
                provider: "ses".to_string(),
                retryable,
                message: details,
            }
        }
        _ => EmailError::ProviderDeliveryUnknown(format!(
            "AWS SES request returned an indeterminate transport result: {details}"
        )),
    }
}

fn require_ses_message_id(message_id: Option<&str>) -> Result<String, EmailError> {
    message_id.map(str::to_owned).ok_or_else(|| {
        EmailError::ProviderDeliveryUnknown(
            "AWS SES accepted the request but returned no message ID".to_string(),
        )
    })
}

/// A loopback stand-in for the AWS SES API, shared by the whole test binary.
///
/// `ProviderService::create`/`update` verify credentials against the real SES
/// API before persisting them, so tests that build a provider would otherwise
/// depend on reaching AWS over the network: offline they fail with
/// `ProviderUnreachable`, and online AWS answers the documentation's example
/// key with `UnrecognizedClientException`. Pointing `endpoint_url` -- the hook
/// that already exists for LocalStack -- at this stand-in makes them hermetic.
///
/// It answers every request with `200 {}`, which is all `GetAccount` needs.
/// Deliberately a plain OS thread rather than a `tokio::spawn`: each
/// `#[tokio::test]` owns its runtime, so a task started by the first test to
/// ask for the endpoint would be cancelled when that runtime is dropped and
/// every later test would meet a closed port.
#[cfg(test)]
pub(crate) fn ses_test_endpoint() -> String {
    use std::io::{Read, Write};

    static ENDPOINT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

    ENDPOINT
        .get_or_init(|| {
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind the SES stand-in");
            let port = listener
                .local_addr()
                .expect("SES stand-in local address")
                .port();

            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    std::thread::spawn(move || {
                        let mut discard = [0_u8; 8192];
                        let _ = stream.read(&mut discard);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\n\
                              content-type: application/json\r\n\
                              x-amzn-requestid: 00000000-0000-0000-0000-000000000000\r\n\
                              content-length: 2\r\n\
                              connection: close\r\n\r\n{}",
                        );
                        let _ = stream.flush();
                    });
                }
            });

            format!("http://127.0.0.1:{port}")
        })
        .clone()
}

/// AWS SES credentials configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SesCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    /// Optional custom endpoint URL (for LocalStack or other AWS-compatible services)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
}

/// Verify that the given SES credentials are accepted by AWS.
///
/// Calls `GetAccount` — a no-parameter, read-only operation that returns
/// account-level info (sandbox status, enforcement status, etc.). It creates
/// no resources and has no side effects. This is intentionally NOT routed
/// through `SesProvider::new()` because that method calls
/// `create_configuration_set()` as a side effect, which would be wrong to
/// trigger just to check credentials.
///
/// Authentication failure codes recognised:
/// - `InvalidClientTokenId` — the access key ID does not exist.
/// - `SignatureDoesNotMatch` — the secret access key is wrong.
/// - `AuthFailure` / `InvalidAccessKeyId` — alternate AWS forms.
///
/// `AccessDenied` for `ses:GetAccount` is treated as **success**: the key is
/// valid, it simply lacks this particular permission. Narrowly-scoped SES
/// policies (send-only) frequently omit `ses:GetAccount`.
///
/// `SdkError::DispatchFailure` becomes `EmailError::ProviderUnreachable` and
/// `SdkError::TimeoutError` becomes `EmailError::ProviderTimeout`, to tell
/// network failures apart from credential rejections.
pub(crate) async fn verify_ses_credentials(
    credentials: &SesCredentials,
    region: &str,
) -> Result<(), EmailError> {
    verify_ses_credentials_within(
        credentials,
        region,
        std::time::Duration::from_secs(SES_OPERATION_TIMEOUT_SECONDS),
    )
    .await
}

/// `verify_ses_credentials` with an explicit operation deadline, so tests can
/// exercise the timeout path without waiting the production budget.
async fn verify_ses_credentials_within(
    credentials: &SesCredentials,
    region: &str,
    operation_timeout: std::time::Duration,
) -> Result<(), EmailError> {
    use aws_sdk_sesv2::error::SdkError;

    let config =
        load_ses_config(credentials, region, "temps-email-verify", operation_timeout).await;
    let client = Client::new(&config);

    match client.get_account().send().await {
        Ok(_) => Ok(()),
        Err(SdkError::DispatchFailure(e)) => Err(EmailError::ProviderUnreachable {
            provider_type: "ses".to_string(),
            reason: format!(
                "could not connect to AWS SES in region '{}'. \
                 Verify that the Temps server can reach the AWS SES endpoint: {:?}",
                region, e
            ),
        }),
        Err(SdkError::TimeoutError(_)) => Err(EmailError::ProviderTimeout {
            provider: "ses".to_string(),
            operation: format!(
                "checking the credentials against AWS SES in region '{region}'; \
                 verify that the Temps server can reach the AWS SES endpoint"
            ),
            timeout_secs: operation_timeout.as_secs(),
        }),
        Err(SdkError::ServiceError(service_err)) => {
            let code = service_err.err().meta().code().unwrap_or_default();
            if is_ses_credential_rejection(code) {
                Err(EmailError::InvalidCredentials {
                    provider_type: "ses".to_string(),
                    reason: format!(
                        "AWS rejected the credentials ({}). \
                         Check the access key ID and secret access key: {}",
                        code,
                        service_err.err()
                    ),
                })
            } else {
                // Any other service error (AccessDenied for ses:GetAccount,
                // TooManyRequests, etc.) means the key reached AWS and was
                // processed — treat as valid credentials.
                Ok(())
            }
        }
        // ResponseError or ConstructionFailure — the key reached AWS so it
        // works; treat as valid.
        Err(_) => Ok(()),
    }
}

/// Default configuration set name for SES event tracking. Shared with the
/// event-tracking auto-setup service, which attaches the SNS event
/// destination to this same set so every send (they all pass through it —
/// see `send_email`) reports bounces/complaints/deliveries.
pub(crate) const DEFAULT_CONFIGURATION_SET: &str = "temps-tracking";

/// AWS SES provider implementation
pub struct SesProvider {
    client: Client,
    region: String,
    /// SES Configuration Set name for event notifications (bounces, complaints, deliveries).
    /// Auto-created with default name "temps-tracking" on first use.
    configuration_set_name: String,
}

impl SesProvider {
    /// Create a new SES provider with the given credentials
    pub async fn new(credentials: &SesCredentials, region: &str) -> Result<Self, EmailError> {
        let config = load_ses_config(
            credentials,
            region,
            "temps-email",
            std::time::Duration::from_secs(SES_OPERATION_TIMEOUT_SECONDS),
        )
        .await;

        let client = Client::new(&config);

        // Auto-create the configuration set (idempotent — ignores AlreadyExists)
        let config_set_name = DEFAULT_CONFIGURATION_SET.to_string();
        if let Err(e) = client
            .create_configuration_set()
            .configuration_set_name(&config_set_name)
            .send()
            .await
        {
            let err_str = format!("{}", e);
            // AlreadyExists is expected — ignore it
            if !err_str.contains("AlreadyExists") && !err_str.contains("already exists") {
                debug!(
                    "Could not create SES configuration set '{}': {} (non-fatal)",
                    config_set_name, err_str
                );
            }
        }

        Ok(Self {
            client,
            region: region.to_string(),
            configuration_set_name: config_set_name,
        })
    }

    /// Get the AWS region
    pub fn region(&self) -> &str {
        &self.region
    }
}

#[async_trait]
impl EmailProvider for SesProvider {
    /// Create identity with split architecture (Resend-like):
    /// - Root domain: DKIM records (allows sending FROM @domain.com)
    /// - send.domain.com: SPF + MX records (handles bounces via Custom MAIL FROM)
    async fn create_identity(&self, domain: &str) -> Result<DomainIdentity, EmailError> {
        debug!(
            "Creating SES identity for domain: {} with split architecture",
            domain
        );

        let mail_from_subdomain = DEFAULT_MAIL_FROM_SUBDOMAIN;
        let mail_from_domain = format!("{}.{}", mail_from_subdomain, domain);

        // Step 1: Create email identity for the ROOT domain in SES
        let result = self
            .client
            .create_email_identity()
            .email_identity(domain)
            .send()
            .await
            .map_err(|e| map_ses_api_error(&format!("creating the identity for '{domain}'"), &e))?;

        // Step 2: Configure Custom MAIL FROM domain (send.domain.com)
        // This enables the split architecture where bounces go to the subdomain
        debug!(
            "Configuring Custom MAIL FROM: {} for domain: {}",
            mail_from_domain, domain
        );

        if let Err(e) = self
            .client
            .put_email_identity_mail_from_attributes()
            .email_identity(domain)
            .mail_from_domain(&mail_from_domain)
            .send()
            .await
        {
            // Log but don't fail - MAIL FROM can be configured later
            error!(
                "Failed to configure Custom MAIL FROM (will retry on verify): {}",
                e
            );
        }

        // Extract DKIM attributes - these go on the ROOT domain
        let dkim_attributes = result.dkim_attributes();

        // DKIM records: CNAME records on ROOT domain pointing to amazonses.com
        let dkim_records: Vec<DnsRecord> =
            if let Some(tokens) = dkim_attributes.as_ref().and_then(|a| a.tokens.as_ref()) {
                tokens
                    .iter()
                    .map(|token| DnsRecord {
                        record_type: "CNAME".to_string(),
                        name: format!("{}._domainkey.{}", token, domain),
                        value: format!("{}.dkim.amazonses.com", token),
                        priority: None,
                        status: DnsRecordStatus::Pending,
                    })
                    .collect()
            } else {
                Vec::new()
            };

        // SPF record: Goes on the MAIL FROM subdomain (send.domain.com)
        let spf_record = Some(DnsRecord {
            record_type: "TXT".to_string(),
            name: mail_from_domain.clone(),
            value: "v=spf1 include:amazonses.com ~all".to_string(),
            priority: None,
            status: DnsRecordStatus::Pending,
        });

        // MX record: Goes on the MAIL FROM subdomain (send.domain.com) for bounce handling
        let mx_record = Some(DnsRecord {
            record_type: "MX".to_string(),
            name: mail_from_domain.clone(),
            value: format!("feedback-smtp.{}.amazonses.com", self.region),
            priority: Some(10),
            status: DnsRecordStatus::Pending,
        });

        Ok(DomainIdentity {
            provider_identity_id: domain.to_string(),
            spf_record,
            dkim_records,
            dkim_selector: None, // SES uses its own selectors
            mx_record,
            mail_from_subdomain: Some(mail_from_subdomain.to_string()),
        })
    }

    async fn verify_identity(
        &self,
        domain: &str,
        _provider_identity_id: Option<&str>,
    ) -> Result<VerificationStatus, EmailError> {
        debug!("Verifying SES identity for domain: {}", domain);

        let result = self
            .client
            .get_email_identity()
            .email_identity(domain)
            .send()
            .await
            .map_err(|e| map_ses_api_error(&format!("reading the identity for '{domain}'"), &e))?;

        // Check if identity is verified
        let verified = result.verified_for_sending_status();

        if verified {
            Ok(VerificationStatus::Verified)
        } else {
            // Check DKIM status
            if let Some(dkim_attrs) = result.dkim_attributes() {
                match dkim_attrs.status() {
                    Some(status) => {
                        let status_str = status.as_str();
                        match status_str {
                            "SUCCESS" => Ok(VerificationStatus::Verified),
                            "PENDING" => Ok(VerificationStatus::Pending),
                            "FAILED" => Ok(VerificationStatus::Failed(
                                "DKIM verification failed".to_string(),
                            )),
                            "TEMPORARY_FAILURE" => Ok(VerificationStatus::TemporaryFailure),
                            "NOT_STARTED" => Ok(VerificationStatus::NotStarted),
                            _ => Ok(VerificationStatus::Pending),
                        }
                    }
                    None => Ok(VerificationStatus::NotStarted),
                }
            } else {
                Ok(VerificationStatus::NotStarted)
            }
        }
    }

    async fn get_identity_details(
        &self,
        domain: &str,
        _provider_identity_id: Option<&str>,
    ) -> Result<DomainIdentityDetails, EmailError> {
        debug!("Getting SES identity details for domain: {}", domain);

        let result = self
            .client
            .get_email_identity()
            .email_identity(domain)
            .send()
            .await
            .map_err(|e| map_ses_api_error(&format!("reading the identity for '{domain}'"), &e))?;

        // Get the configured MAIL FROM subdomain (default to "send" if not set)
        let mail_from_subdomain = result
            .mail_from_attributes()
            .map(|attrs| {
                let full_domain = &attrs.mail_from_domain;
                if full_domain.is_empty() {
                    DEFAULT_MAIL_FROM_SUBDOMAIN.to_string()
                } else {
                    // Extract subdomain from "send.domain.com" -> "send"
                    full_domain
                        .strip_suffix(&format!(".{}", domain))
                        .unwrap_or(DEFAULT_MAIL_FROM_SUBDOMAIN)
                        .to_string()
                }
            })
            .unwrap_or_else(|| DEFAULT_MAIL_FROM_SUBDOMAIN.to_string());

        let mail_from_domain = format!("{}.{}", mail_from_subdomain, domain);

        // Determine overall verification status
        let verified = result.verified_for_sending_status();
        let overall_status = if verified {
            VerificationStatus::Verified
        } else if let Some(dkim_attrs) = result.dkim_attributes() {
            match dkim_attrs.status() {
                Some(status) => match status.as_str() {
                    "SUCCESS" => VerificationStatus::Verified,
                    "PENDING" => VerificationStatus::Pending,
                    "FAILED" => VerificationStatus::Failed("DKIM verification failed".to_string()),
                    "TEMPORARY_FAILURE" => VerificationStatus::TemporaryFailure,
                    "NOT_STARTED" => VerificationStatus::NotStarted,
                    _ => VerificationStatus::Pending,
                },
                None => VerificationStatus::NotStarted,
            }
        } else {
            VerificationStatus::NotStarted
        };

        // Create DNS verifier for record verification
        let dns_verifier = DnsVerifier::new();

        // Build DKIM records with DNS-verified status
        // DKIM CNAME records go on the ROOT domain
        let mut dkim_records: Vec<DnsRecord> = Vec::new();
        if let Some(tokens) = result
            .dkim_attributes()
            .and_then(|attrs| attrs.tokens.as_ref())
        {
            for token in tokens {
                let dkim_name = format!("{}._domainkey.{}", token, domain);
                let dkim_value = format!("{}.dkim.amazonses.com", token);

                // Verify DKIM CNAME record via DNS lookup
                let dkim_status = dns_verifier
                    .verify_cname_record(&dkim_name, &dkim_value)
                    .await;

                dkim_records.push(DnsRecord {
                    record_type: "CNAME".to_string(),
                    name: dkim_name,
                    value: dkim_value,
                    priority: None,
                    status: dkim_status,
                });
            }
        }

        // SPF record - goes on MAIL FROM subdomain (send.domain.com)
        let spf_value = "v=spf1 include:amazonses.com ~all";
        let spf_status = dns_verifier
            .verify_spf_record(&mail_from_domain, spf_value)
            .await;
        let spf_record = Some(DnsRecord {
            record_type: "TXT".to_string(),
            name: mail_from_domain.clone(),
            value: spf_value.to_string(),
            priority: None,
            status: spf_status,
        });

        // MX record for bounce handling - goes on MAIL FROM subdomain (send.domain.com)
        let mx_value = format!("feedback-smtp.{}.amazonses.com", self.region);
        let mx_status = dns_verifier
            .verify_mx_record(&mail_from_domain, &mx_value, Some(10))
            .await;
        let mx_record = Some(DnsRecord {
            record_type: "MX".to_string(),
            name: mail_from_domain,
            value: mx_value,
            priority: Some(10),
            status: mx_status,
        });

        Ok(DomainIdentityDetails {
            overall_status,
            spf_record,
            dkim_records,
            mx_record,
            mail_from_subdomain: Some(mail_from_subdomain),
            manages_dns_records: true,
        })
    }

    async fn delete_identity(
        &self,
        domain: &str,
        _provider_identity_id: Option<&str>,
    ) -> Result<(), EmailError> {
        debug!("Deleting SES identity for domain: {}", domain);

        self.client
            .delete_email_identity()
            .email_identity(domain)
            .send()
            .await
            .map_err(|e| map_ses_api_error(&format!("deleting the identity for '{domain}'"), &e))?;

        Ok(())
    }

    async fn send(&self, email: &SendEmailRequest) -> Result<SendEmailResponse, EmailError> {
        debug!("Sending email via SES from: {}", email.from);

        // Build the from address with optional display name
        let from_address = if let Some(ref name) = email.from_name {
            format!("{} <{}>", name, email.from)
        } else {
            email.from.clone()
        };

        // Build destination
        let mut destination = Destination::builder();
        destination = destination.set_to_addresses(Some(email.to.clone()));

        if let Some(ref cc) = email.cc {
            destination = destination.set_cc_addresses(Some(cc.clone()));
        }
        if let Some(ref bcc) = email.bcc {
            destination = destination.set_bcc_addresses(Some(bcc.clone()));
        }

        // Build email body
        let mut body_builder = Body::builder();

        if let Some(ref html) = email.html {
            body_builder =
                body_builder.html(Content::builder().data(html).build().map_err(|e| {
                    EmailError::AwsSes(format!("Failed to build HTML content: {}", e))
                })?);
        }

        if let Some(ref text) = email.text {
            body_builder =
                body_builder.text(Content::builder().data(text).build().map_err(|e| {
                    EmailError::AwsSes(format!("Failed to build text content: {}", e))
                })?);
        }

        let headers = ses_headers(email)?;

        let attachments = email
            .attachments
            .iter()
            .map(|file| ses_attachment(file, email.html.is_some()))
            .collect::<Result<Vec<_>, _>>()?;

        // Build the message
        let message = Message::builder()
            .set_headers((!headers.is_empty()).then_some(headers))
            .set_attachments((!attachments.is_empty()).then_some(attachments))
            .subject(
                Content::builder()
                    .data(&email.subject)
                    .build()
                    .map_err(|e| EmailError::AwsSes(format!("Failed to build subject: {}", e)))?,
            )
            .body(body_builder.build())
            .build();

        // Build email content
        let content = EmailContent::builder().simple(message).build();

        // Send the email
        let mut send_request = self
            .client
            .send_email()
            .from_email_address(&from_address)
            .destination(destination.build())
            .content(content);

        // Add reply-to if specified
        if let Some(ref reply_to) = email.reply_to {
            send_request = send_request.reply_to_addresses(reply_to);
        }

        // Attach SES Configuration Set for event notifications (bounces, complaints, deliveries)
        send_request = send_request.configuration_set_name(&self.configuration_set_name);

        let result = send_request.send().await.map_err(|error| {
            let mapped = classify_ses_send_retryability(error);
            error!("Failed to send email via SES: {mapped}");
            mapped
        })?;

        let message_id = require_ses_message_id(result.message_id())?;

        debug!("Email sent successfully, message_id: {}", message_id);

        Ok(SendEmailResponse { message_id })
    }

    fn provider_type(&self) -> EmailProviderType {
        EmailProviderType::Ses
    }

    async fn list_identities(&self) -> Result<Vec<ProviderDomainIdentity>, EmailError> {
        debug!("Listing SES domain identities");

        // A single page is enough for an interactive "pick a domain to
        // import" picker — see the equivalent comment on Scaleway's
        // `list_identities` for the same reasoning.
        let result = self
            .client
            .list_email_identities()
            .page_size(100)
            .send()
            .await
            .map_err(|e| map_ses_api_error("listing the registered email identities", &e))?;

        Ok(result
            .email_identities()
            .iter()
            // SES also returns individual verified sender *addresses*
            // (IdentityType::EmailAddress) alongside domains -- only domains
            // are relevant to a "pick a domain to import" picker.
            .filter(|identity| identity.identity_type() == Some(&IdentityType::Domain))
            .filter_map(|identity| {
                identity.identity_name().map(|name| ProviderDomainIdentity {
                    domain: name.to_string(),
                    provider_identity_id: name.to_string(),
                    status: ses_verification_status_to_status(identity.verification_status()),
                })
            })
            .collect())
    }
}

/// Maps AWS's per-identity verification status to the provider-agnostic
/// type. Pure and free of I/O so it's unit-testable without live AWS
/// credentials.
fn ses_verification_status_to_status(
    status: Option<&aws_sdk_sesv2::types::VerificationStatus>,
) -> VerificationStatus {
    match status {
        Some(aws_sdk_sesv2::types::VerificationStatus::Success) => VerificationStatus::Verified,
        Some(aws_sdk_sesv2::types::VerificationStatus::Pending) => VerificationStatus::Pending,
        Some(aws_sdk_sesv2::types::VerificationStatus::Failed) => {
            VerificationStatus::Failed("SES identity verification failed".to_string())
        }
        Some(aws_sdk_sesv2::types::VerificationStatus::TemporaryFailure) => {
            VerificationStatus::TemporaryFailure
        }
        Some(aws_sdk_sesv2::types::VerificationStatus::NotStarted) | None => {
            VerificationStatus::NotStarted
        }
        // Forward-compat: a status SES added after this SDK was generated.
        Some(_) => VerificationStatus::NotStarted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::task::JoinHandle;

    /// Serve one canned AWS error response on loopback and return its base URL.
    ///
    /// `SesCredentials::endpoint_url` exists for LocalStack, which makes the
    /// real SDK error-parsing path reachable in a unit test: the SDK sees a
    /// genuine AWS error shape rather than a hand-built error value.
    async fn serve_one_aws_error(status_line: &str, error_type: &str) -> (String, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback listener");
        let port = listener.local_addr().expect("local addr").port();

        let handle = tokio::spawn({
            let status_line = status_line.to_string();
            let error_type = error_type.to_string();
            async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    // Read just enough of the request that the client is not
                    // writing into a closed socket when we reply.
                    let mut discard = [0_u8; 4096];
                    let _ = stream.read(&mut discard).await;

                    let body = format!(
                        "{{\"__type\":\"{error_type}\",\"message\":\"The security token included in the request is invalid.\"}}"
                    );
                    let response = format!(
                        "HTTP/1.1 {status_line}\r\n\
                         content-type: application/json\r\n\
                         x-amzn-errortype: {error_type}\r\n\
                         x-amzn-requestid: 00000000-0000-0000-0000-000000000000\r\n\
                         content-length: {}\r\n\
                         connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                }
            }
        });

        (format!("http://127.0.0.1:{port}"), handle)
    }

    /// Accept one `SendEmail` call and return its JSON body.
    async fn capture_send(
        email: &SendEmailRequest,
    ) -> (Result<SendEmailResponse, EmailError>, serde_json::Value) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback listener");
        let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut request = Vec::new();
                let (head, body) = loop {
                    let mut chunk = [0_u8; 16 * 1024];
                    let read = stream.read(&mut chunk).await.expect("read the request");
                    assert!(read > 0, "the request ended early");
                    request.extend_from_slice(&chunk[..read]);
                    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map_or(0, |value| value.trim().parse().expect("content-length"));
                    if request.len() >= end + 4 + length {
                        break (head, request[end + 4..].to_vec());
                    }
                };
                let answer = br#"{"MessageId":"ses-1"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n",
                    answer.len()
                );
                stream.write_all(response.as_bytes()).await.expect("answer");
                stream.write_all(answer).await.expect("answer");
                // The provider creates its configuration set first.
                if head.starts_with("post /v2/email/outbound-emails") {
                    return serde_json::from_slice(&body).expect("a JSON body");
                }
            }
        });
        let provider = SesProvider::new(
            &SesCredentials {
                access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                secret_access_key: "secret".to_string(),
                endpoint_url: Some(endpoint),
            },
            "eu-west-1",
        )
        .await
        .expect("build the provider");
        let result = provider.send(email).await;
        (result, server.await.expect("the stand-in server"))
    }

    fn text_email() -> SendEmailRequest {
        SendEmailRequest {
            from: "sender@example.com".to_string(),
            from_name: None,
            to: vec!["recipient@example.net".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "Re: subject".to_string(),
            html: None,
            text: Some("body".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_reply_carries_in_reply_to_and_references() {
        let (result, body) = capture_send(&SendEmailRequest {
            in_reply_to: Some("<second@example.net>".to_string()),
            references: Some(vec![
                "<first@example.net>".to_string(),
                "<second@example.net>".to_string(),
            ]),
            ..text_email()
        })
        .await;

        assert_eq!(result.expect("sent").message_id, "ses-1");
        assert_eq!(
            body["Content"]["Simple"]["Headers"],
            serde_json::json!([
                { "Name": "In-Reply-To", "Value": "<second@example.net>" },
                { "Name": "References", "Value": "<first@example.net> <second@example.net>" },
            ])
        );
    }

    #[tokio::test]
    async fn custom_headers_are_sent_after_the_reply_headers() {
        let (result, body) = capture_send(&SendEmailRequest {
            in_reply_to: Some("<first@example.net>".to_string()),
            headers: Some(std::collections::HashMap::from([
                ("X-Temps-Order".to_string(), "42".to_string()),
                ("X-Temps-Campaign".to_string(), "été".to_string()),
                ("X-Temps-Empty".to_string(), String::new()),
            ])),
            ..text_email()
        })
        .await;

        assert_eq!(result.expect("sent").message_id, "ses-1");
        assert_eq!(
            body["Content"]["Simple"]["Headers"],
            serde_json::json!([
                { "Name": "In-Reply-To", "Value": "<first@example.net>" },
                { "Name": "X-Temps-Campaign", "Value": "=?utf-8?b?w6l0w6k=?=" },
                { "Name": "X-Temps-Order", "Value": "42" },
            ])
        );
    }

    #[test]
    fn a_header_ses_would_refuse_is_named_before_any_request() {
        let with = |name: &str, value: String| SendEmailRequest {
            headers: Some(std::collections::HashMap::from([(name.to_string(), value)])),
            ..text_email()
        };
        let name = "X-Temps-Trace";
        assert!(ses_headers(&with(name, "x".repeat(996 - name.len()))).is_ok());
        for (email, expected) in [
            (with(name, "x".repeat(997 - name.len())), name),
            (
                with(&format!("X-Temps-{}", "a".repeat(119)), "1".to_string()),
                "X-Temps-aaa",
            ),
            (with("Bcc", "victim@example.net".to_string()), "not allowed"),
        ] {
            match ses_headers(&email) {
                Err(EmailError::SendFailed {
                    retryable: false,
                    message,
                    ..
                }) => assert!(message.contains(expected), "{message}"),
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_empty_header_is_left_out_however_long_its_name() {
        let email = SendEmailRequest {
            headers: Some(std::collections::HashMap::from([(
                format!("X-Temps-{}", "a".repeat(200)),
                String::new(),
            )])),
            ..text_email()
        };
        assert!(ses_headers(&email).expect("accepted").is_empty());
    }

    #[test]
    fn a_value_too_long_once_encoded_is_refused() {
        // 800 bytes fit as they are, but not as encoded words.
        let email = SendEmailRequest {
            headers: Some(std::collections::HashMap::from([(
                "X-Temps-Note".to_string(),
                "é".repeat(400),
            )])),
            ..text_email()
        };
        let refusal = ses_headers(&email).expect_err("too long").to_string();
        assert!(refusal.contains("X-Temps-Note"), "{refusal}");
    }

    #[test]
    fn more_headers_than_ses_accepts_are_refused_before_any_request() {
        let reply_with = |custom: usize| {
            let mut headers: std::collections::HashMap<_, _> = (0..custom)
                .map(|n| (format!("X-Temps-{n}"), "1".to_string()))
                .collect();
            // Left out of the message, so it does not count.
            headers.insert("X-Temps-Empty".to_string(), String::new());
            SendEmailRequest {
                in_reply_to: Some("<first@example.net>".to_string()),
                references: Some(vec!["<first@example.net>".to_string()]),
                headers: Some(headers),
                ..text_email()
            }
        };
        assert_eq!(ses_headers(&reply_with(13)).expect("accepted").len(), 15);
        match ses_headers(&reply_with(14)) {
            Err(EmailError::SendFailed {
                retryable: false,
                message,
                ..
            }) => assert!(message.contains("16 headers"), "{message}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_email_that_answers_nothing_sends_no_headers() {
        let (_, body) = capture_send(&text_email()).await;
        let simple = &body["Content"]["Simple"];
        assert!(simple.get("Headers").is_none(), "{body}");
        assert!(simple.get("Attachments").is_none(), "{body}");
    }

    #[tokio::test]
    async fn files_are_sent_with_their_type_and_an_encoding_that_keeps_every_byte() {
        let mut email = text_email();
        email.html = Some("<img src=\"cid:logo\">".to_string());
        email.attachments = vec![
            EmailAttachment::new(1, "report.pdf", "application/pdf", None, "%PDF".into())
                .expect("a file"),
            EmailAttachment::new(2, "logo.png", "image/png", Some("logo"), "png".into())
                .expect("a file"),
        ];
        let (result, body) = capture_send(&email).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            body["Content"]["Simple"]["Attachments"],
            serde_json::json!([
                {
                    "RawContent": "JVBERg==",
                    "ContentDisposition": "ATTACHMENT",
                    "FileName": "report.pdf",
                    "ContentTransferEncoding": "BASE64",
                    "ContentType": "application/pdf",
                },
                {
                    "RawContent": "cG5n",
                    "ContentDisposition": "INLINE",
                    "FileName": "logo.png",
                    "ContentId": "logo",
                    "ContentTransferEncoding": "BASE64",
                    "ContentType": "image/png",
                },
            ])
        );

        // Without HTML nothing shows the image, so it must not be hidden.
        email.html = None;
        let (_, body) = capture_send(&email).await;
        assert_eq!(
            body["Content"]["Simple"]["Attachments"][1]["ContentDisposition"],
            "ATTACHMENT"
        );
    }

    /// AWS answers a bogus access key with `UnrecognizedClientException`, which
    /// is the code the provider-test path already surfaced. Creating the
    /// provider must refuse those credentials rather than storing them active.
    #[tokio::test]
    async fn unrecognized_client_exception_is_an_invalid_credential_rejection() {
        let (endpoint, server) =
            serve_one_aws_error("403 Forbidden", "UnrecognizedClientException").await;

        let result = verify_ses_credentials(
            &SesCredentials {
                access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                secret_access_key: "invalid".to_string(),
                endpoint_url: Some(endpoint),
            },
            "eu-west-1",
        )
        .await;

        server.abort();

        match result {
            Err(EmailError::InvalidCredentials {
                ref provider_type,
                ref reason,
            }) => {
                assert_eq!(provider_type, "ses");
                assert!(
                    reason.contains("UnrecognizedClientException"),
                    "the rejection must name the AWS error code, got {reason:?}"
                );
            }
            other => {
                panic!("a key AWS does not recognise must be refused at save time, got {other:?}")
            }
        }
    }

    /// Adding a domain with credentials AWS rejects must name the cause. The
    /// bug was `Display` on an `SdkError`, which prints the bare string
    /// "service error" -- so the operator saw "Failed to create identity:
    /// service error" with a 500 and no hint that the key was the problem.
    #[tokio::test]
    async fn create_identity_names_the_aws_code_for_rejected_credentials() {
        let (endpoint, server) =
            serve_one_aws_error("403 Forbidden", "UnrecognizedClientException").await;

        let provider = SesProvider::new(
            &SesCredentials {
                access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                secret_access_key: "invalid".to_string(),
                endpoint_url: Some(endpoint),
            },
            "eu-west-1",
        )
        .await
        .expect("building the client must not require a reachable AWS");

        let result = provider.create_identity("mail.example.org").await;
        server.abort();

        match result {
            Err(EmailError::InvalidCredentials { ref reason, .. }) => {
                assert!(
                    reason.contains("UnrecognizedClientException"),
                    "the failure must name the AWS error code, got {reason:?}"
                );
                assert!(
                    !reason.contains("service error"),
                    "'service error' is the useless Display of SdkError, got {reason:?}"
                );
            }
            other => panic!("expected a typed credential rejection, got {other:?}"),
        }
    }

    /// A service error that is not about credentials still has to carry its AWS
    /// code rather than collapsing to "service error".
    #[tokio::test]
    async fn create_identity_names_the_aws_code_for_other_service_errors() {
        let (endpoint, server) =
            serve_one_aws_error("400 Bad Request", "BadRequestException").await;

        let provider = SesProvider::new(
            &SesCredentials {
                access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                secret_access_key: "secret".to_string(),
                endpoint_url: Some(endpoint),
            },
            "eu-west-1",
        )
        .await
        .expect("building the client must not require a reachable AWS");

        let result = provider.create_identity("mail.example.org").await;
        server.abort();

        match result {
            Err(EmailError::AwsSes(ref message)) => {
                assert!(
                    message.contains("BadRequestException"),
                    "the failure must name the AWS error code, got {message:?}"
                );
                assert!(
                    message.contains("mail.example.org"),
                    "the failure must name what it was doing, got {message:?}"
                );
            }
            other => panic!("expected a typed SES error, got {other:?}"),
        }
    }

    /// An SES endpoint that accepts the connection and never answers must not
    /// hold a provider save open: the check gives up with a typed timeout that
    /// names what it was doing.
    #[tokio::test]
    async fn credential_check_times_out_when_ses_never_answers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback listener");
        let port = listener.local_addr().expect("local addr").port();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                // Keep every connection open without ever replying.
                held.push(stream);
            }
        });

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            verify_ses_credentials_within(
                &SesCredentials {
                    access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                    secret_access_key: "secret".to_string(),
                    endpoint_url: Some(format!("http://127.0.0.1:{port}")),
                },
                "eu-west-1",
                std::time::Duration::from_secs(1),
            ),
        )
        .await
        .expect("the credential check must return on its own, not hang until the guard fires");
        server.abort();

        match outcome {
            Err(EmailError::ProviderTimeout {
                ref provider,
                ref operation,
                timeout_secs,
            }) => {
                assert_eq!(provider, "ses");
                assert_eq!(timeout_secs, 1);
                assert!(
                    operation.contains("eu-west-1"),
                    "the timeout must name the region it waited on, got {operation:?}"
                );
            }
            other => panic!("expected a typed SES timeout, got {other:?}"),
        }
    }

    /// The production client carries an explicit operation deadline; the SDK
    /// default bounds the connect only.
    #[tokio::test]
    async fn ses_clients_are_built_with_an_operation_deadline() {
        let config = load_ses_config(
            &SesCredentials {
                access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                secret_access_key: "secret".to_string(),
                endpoint_url: Some("http://127.0.0.1:9".to_string()),
            },
            "eu-west-1",
            "temps-email-test",
            std::time::Duration::from_secs(SES_OPERATION_TIMEOUT_SECONDS),
        )
        .await;
        let timeouts = config
            .timeout_config()
            .expect("the SES config must carry a timeout configuration");
        assert_eq!(
            timeouts.operation_timeout(),
            Some(std::time::Duration::from_secs(
                SES_OPERATION_TIMEOUT_SECONDS
            ))
        );
    }

    /// A key that reaches AWS and is merely denied this one read-only call is
    /// still a working key: narrowly-scoped send-only policies routinely omit
    /// `ses:GetAccount`, so the provider must still be accepted.
    #[tokio::test]
    async fn access_denied_for_get_account_still_accepts_the_credentials() {
        let (endpoint, server) =
            serve_one_aws_error("403 Forbidden", "AccessDeniedException").await;

        let result = verify_ses_credentials(
            &SesCredentials {
                access_key_id: "AKIAEXAMPLEKEY000000".to_string(),
                secret_access_key: "secret".to_string(),
                endpoint_url: Some(endpoint),
            },
            "eu-west-1",
        )
        .await;

        server.abort();

        assert!(
            result.is_ok(),
            "AccessDenied on ses:GetAccount must not reject a valid key, got {result:?}"
        );
    }

    #[test]
    fn successful_response_without_message_id_is_delivery_unknown() {
        let result = require_ses_message_id(None);

        assert!(matches!(
            result,
            Err(EmailError::ProviderDeliveryUnknown(reason))
                if reason.contains("returned no message ID")
        ));
    }

    #[test]
    fn ses_construction_failure_is_non_retryable_send_failed() {
        use aws_sdk_sesv2::error::SdkError;

        let error: SdkError<aws_sdk_sesv2::operation::send_email::SendEmailError> =
            SdkError::construction_failure(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "missing required field",
            ));
        let result = classify_ses_send_retryability(error);
        assert!(
            matches!(
                result,
                EmailError::SendFailed {
                    retryable: false,
                    ..
                }
            ),
            "ConstructionFailure must be non-retryable SendFailed, got: {result:?}"
        );
    }

    #[test]
    fn ses_timeout_error_is_delivery_unknown() {
        use aws_sdk_sesv2::error::SdkError;

        let error: SdkError<aws_sdk_sesv2::operation::send_email::SendEmailError> =
            SdkError::timeout_error(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out",
            ));
        let result = classify_ses_send_retryability(error);
        assert!(
            matches!(result, EmailError::ProviderDeliveryUnknown(_)),
            "TimeoutError must be ProviderDeliveryUnknown (ambiguous), got: {result:?}"
        );
    }

    #[test]
    fn test_ses_credentials_serialization() {
        let creds = SesCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            endpoint_url: None,
        };

        let json = serde_json::to_string(&creds).unwrap();
        assert!(json.contains("access_key_id"));
        assert!(json.contains("secret_access_key"));
        // endpoint_url should not be serialized when None
        assert!(!json.contains("endpoint_url"));

        let deserialized: SesCredentials = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.access_key_id, creds.access_key_id);
    }

    #[test]
    fn test_ses_credentials_with_endpoint_serialization() {
        let creds = SesCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            endpoint_url: Some("http://localhost:4566".to_string()),
        };

        let json = serde_json::to_string(&creds).unwrap();
        assert!(json.contains("endpoint_url"));
        assert!(json.contains("http://localhost:4566"));

        let deserialized: SesCredentials = serde_json::from_str(&json).unwrap();
        assert_eq!(
            deserialized.endpoint_url,
            Some("http://localhost:4566".to_string())
        );
    }

    // ── ses_verification_status_to_status ────────────────────────────────────

    #[test]
    fn ses_verification_status_to_status_maps_success_to_verified() {
        assert!(matches!(
            ses_verification_status_to_status(Some(
                &aws_sdk_sesv2::types::VerificationStatus::Success
            )),
            VerificationStatus::Verified
        ));
    }

    #[test]
    fn ses_verification_status_to_status_maps_failed_with_reason() {
        match ses_verification_status_to_status(Some(
            &aws_sdk_sesv2::types::VerificationStatus::Failed,
        )) {
            VerificationStatus::Failed(_) => {}
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn ses_verification_status_to_status_defaults_missing_to_not_started() {
        assert!(matches!(
            ses_verification_status_to_status(None),
            VerificationStatus::NotStarted
        ));
    }
}
