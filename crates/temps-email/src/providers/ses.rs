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
use aws_smithy_runtime_api::client::{
    interceptors::context::InterceptorContext,
    retries::classifiers::{ClassifyRetry, RetryAction},
};
use serde::{Deserialize, Serialize};
use tracing::{debug, error};

use super::traits::{
    answer_leaves_acceptance_open, DnsRecord, DnsRecordStatus, DomainIdentity,
    DomainIdentityDetails, EmailProvider, EmailProviderType, ProviderDomainIdentity,
    SendEmailRequest, SendEmailResponse, VerificationStatus, DEFAULT_MAIL_FROM_SUBDOMAIN,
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
        may_have_accepted: false,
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
///
/// The SDK repeats a failed call by itself and returns the error of its last
/// try. [`NeverSendTwice`] makes that the only one that can be unclear.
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
                may_have_accepted: false,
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
                may_have_accepted: answer_leaves_acceptance_open(
                    service_err.raw().status().as_u16(),
                ),
                message: details,
            }
        }
        _ => EmailError::ProviderDeliveryUnknown(format!(
            "AWS SES request returned an indeterminate transport result: {details}"
        )),
    }
}

/// Keeps the SDK from repeating a send that may have gone through. By itself it
/// repeats a call after a cut connection, a timeout or a server error, up to
/// three times, and each of them could be delivered.
#[derive(Debug)]
struct NeverSendTwice;

impl ClassifyRetry for NeverSendTwice {
    fn name(&self) -> &'static str {
        "NeverSendTwice"
    }

    fn classify_retry(&self, context: &InterceptorContext) -> RetryAction {
        let surely_not_sent = match context.response() {
            Some(response) => !answer_leaves_acceptance_open(response.status().as_u16()),
            None => context
                .output_or_error()
                .and_then(|result| result.err())
                .and_then(|error| error.as_connector_error())
                .is_some_and(|error| never_connected(error)),
        };
        if surely_not_sent {
            // The SDK decides, as it does for any other call.
            RetryAction::NoActionIndicated
        } else {
            RetryAction::RetryForbidden
        }
    }
}

/// Whether `error` came before there was a connection to send anything over.
fn never_connected(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |error| error.source()).any(|error| {
        error
            .downcast_ref::<hyper_util::client::legacy::Error>()
            .is_some_and(|error| error.is_connect())
    })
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

        let sent = send_request
            .customize()
            .config_override(
                aws_sdk_sesv2::config::Config::builder().retry_classifier(NeverSendTwice),
            )
            .send()
            .await;
        let result = sent.map_err(|error| {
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
mod tests;
