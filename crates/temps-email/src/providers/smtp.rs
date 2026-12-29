// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Generic SMTP relay provider.
//!
//! Unlike the SES/Scaleway providers, SMTP cannot create/verify domain identities
//! (there is no admin API). Domains used with this provider are considered
//! "imported": the user is responsible for setting up DKIM/SPF/MX at the upstream
//! mail server (AWS SES console, Sendgrid dashboard, etc.). We treat such domains
//! as already-verified so the rest of the email pipeline can use them.

use async_trait::async_trait;
use lettre::{
    message::{
        header::{ContentTransferEncoding, ContentType, HeaderName, HeaderValue},
        Attachment, Body, Mailbox, MultiPart, MultiPartBuilder, SinglePart,
    },
    transport::smtp::{
        authentication::Credentials, client::TlsParametersBuilder, Error as SmtpError,
    },
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, error};
use utoipa::ToSchema;

use super::traits::{
    DomainIdentity, DomainIdentityDetails, EmailProvider, EmailProviderType,
    ProviderDomainIdentity, SendEmailRequest, SendEmailResponse, VerificationStatus,
};
use crate::attachments::EmailAttachment;
use crate::errors::EmailError;

/// Ceiling on a whole SMTP session: connect, greeting, EHLO, STARTTLS, AUTH,
/// MAIL/RCPT/DATA and the final reply.
///
/// lettre applies its own builder timeout to the TCP connect only — the SMTP
/// banner is read in `AsyncSmtpConnection::connect_impl` with no deadline, so a
/// relay that completes the handshake and then stays silent would otherwise
/// stall the caller forever. This is the deadline that actually bounds the
/// session; the builder timeout below only shortens the connect phase.
pub(crate) const SMTP_OPERATION_TIMEOUT_SECONDS: u64 = 30;

/// SMTP TLS mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum SmtpEncryption {
    /// STARTTLS — start plain, upgrade to TLS (e.g. AWS SES port 587, Sendgrid).
    #[default]
    Starttls,
    /// Implicit TLS / SMTPS — TLS from the first byte (e.g. port 465).
    Tls,
    /// No encryption at all. Intended for local-testing relays like Mailhog.
    None,
}

/// Generic SMTP credentials. Works with any SMTP relay (AWS SES SMTP,
/// Sendgrid, Mailgun, Postmark, self-hosted Postfix, …).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmtpCredentials {
    /// SMTP host, e.g. `email-smtp.eu-west-1.amazonaws.com`.
    pub host: String,
    /// SMTP port (typically 587 for STARTTLS, 465 for implicit TLS).
    pub port: u16,
    /// SMTP username. Optional — leave empty for unauthenticated relays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// SMTP password / API token. Optional — required when `username` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// TLS mode.
    #[serde(default)]
    pub encryption: SmtpEncryption,
    /// Accept invalid / self-signed certs. Only safe for local testing.
    #[serde(default)]
    pub accept_invalid_certs: bool,
}

/// Generic SMTP provider.
pub struct SmtpProvider {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    host: String,
    /// `host:port`, kept so a timeout can name the endpoint it gave up on.
    endpoint: String,
    /// Deadline for one whole SMTP session (`SMTP_OPERATION_TIMEOUT_SECONDS`).
    session_timeout: std::time::Duration,
}

impl SmtpProvider {
    /// Build a transport from the supplied credentials.
    pub fn new(credentials: &SmtpCredentials) -> Result<Self, EmailError> {
        let host = credentials.host.clone();
        // Loosen TLS on loopback for local testing (mirrors temps-notifications).
        let is_loopback = host == "localhost" || host == "127.0.0.1" || host == "::1";
        let allow_invalid = credentials.accept_invalid_certs || is_loopback;
        let session_timeout = std::time::Duration::from_secs(SMTP_OPERATION_TIMEOUT_SECONDS);

        let transport = match credentials.encryption {
            SmtpEncryption::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host)
                .port(credentials.port)
                .credentials_opt(credentials)
                .timeout(Some(session_timeout))
                .build(),
            SmtpEncryption::Starttls => {
                let tls = TlsParametersBuilder::new(host.clone())
                    .dangerous_accept_invalid_certs(allow_invalid)
                    .dangerous_accept_invalid_hostnames(allow_invalid)
                    .build()
                    .map_err(|e| {
                        EmailError::Smtp(format!("Failed to build TLS parameters: {}", e))
                    })?;
                AsyncSmtpTransport::<Tokio1Executor>::relay(&host)
                    .map_err(|e| {
                        EmailError::Smtp(format!("Failed to build SMTP relay for {}: {}", host, e))
                    })?
                    .port(credentials.port)
                    .tls(lettre::transport::smtp::client::Tls::Required(tls))
                    .credentials_opt(credentials)
                    .timeout(Some(session_timeout))
                    .build()
            }
            SmtpEncryption::Tls => {
                let tls = TlsParametersBuilder::new(host.clone())
                    .dangerous_accept_invalid_certs(allow_invalid)
                    .dangerous_accept_invalid_hostnames(allow_invalid)
                    .build()
                    .map_err(|e| {
                        EmailError::Smtp(format!("Failed to build TLS parameters: {}", e))
                    })?;
                AsyncSmtpTransport::<Tokio1Executor>::relay(&host)
                    .map_err(|e| {
                        EmailError::Smtp(format!("Failed to build SMTP relay for {}: {}", host, e))
                    })?
                    .port(credentials.port)
                    .tls(lettre::transport::smtp::client::Tls::Wrapper(tls))
                    .credentials_opt(credentials)
                    .timeout(Some(session_timeout))
                    .build()
            }
        };

        let endpoint = format!("{}:{}", host, credentials.port);
        Ok(Self {
            transport,
            host,
            endpoint,
            session_timeout,
        })
    }

    /// Host the provider is configured to relay through (used for logging).
    pub fn host(&self) -> &str {
        &self.host
    }
}

/// Tiny extension trait so we can attach credentials in one place above.
trait BuilderExt: Sized {
    fn credentials_opt(self, creds: &SmtpCredentials) -> Self;
}

impl BuilderExt for lettre::transport::smtp::AsyncSmtpTransportBuilder {
    fn credentials_opt(self, creds: &SmtpCredentials) -> Self {
        match (creds.username.as_deref(), creds.password.as_deref()) {
            (Some(u), Some(p)) if !u.is_empty() => {
                self.credentials(Credentials::new(u.to_string(), p.to_string()))
            }
            _ => self,
        }
    }
}

/// Classify a lettre SMTP transport error into a typed `EmailError` with
/// retryability information.
///
/// - `is_permanent()` (5xx SMTP reply): the server definitively rejected the
///   message — non-retryable.
/// - `is_transient()` (4xx SMTP reply): the server signalled a temporary
///   failure (e.g. mailbox busy, service unavailable) — retryable.
/// - All other variants (connection dropped, DNS failure, TLS error, response
///   parse error): genuinely ambiguous — we do not know whether the server
///   received the message, so we return `ProviderDeliveryUnknown` to prevent
///   automatic retry and possible duplicate delivery.
fn classify_smtp_send_error(error: &SmtpError) -> EmailError {
    if error.is_permanent() {
        EmailError::SendFailed {
            provider: "smtp".to_string(),
            retryable: false,
            message: format!("SMTP server permanently rejected: {error}"),
        }
    } else if error.is_transient() {
        EmailError::SendFailed {
            provider: "smtp".to_string(),
            retryable: true,
            message: format!("SMTP transient error (4xx): {error}"),
        }
    } else {
        // Connection, network, TLS, or response-parsing errors are ambiguous:
        // the TCP frame may have reached the server before the failure.
        EmailError::ProviderDeliveryUnknown(format!(
            "SMTP transport failed with ambiguous outcome: {error}"
        ))
    }
}

/// Parse `"name <addr@host>"` or `"addr@host"` into a lettre `Mailbox`.
fn parse_mailbox(address: &str, name: Option<&str>) -> Result<Mailbox, EmailError> {
    let parsed = address
        .parse::<Mailbox>()
        .map_err(|e| EmailError::Smtp(format!("Invalid email address '{}': {}", address, e)))?;
    Ok(Mailbox::new(
        name.map(|n| n.to_string()).or(parsed.name),
        parsed.email,
    ))
}

/// The MIME message for `email`, as it goes to the relay.
fn build_message(email: &SendEmailRequest) -> Result<Message, EmailError> {
    let from = parse_mailbox(&email.from, email.from_name.as_deref())?;

    if email.to.is_empty() {
        return Err(EmailError::Smtp(
            "At least one recipient is required".to_string(),
        ));
    }

    let mut builder = Message::builder()
        .from(from.clone())
        .subject(&email.subject);

    for to in &email.to {
        builder = builder.to(parse_mailbox(to, None)?);
    }
    if let Some(cc) = &email.cc {
        for addr in cc {
            builder = builder.cc(parse_mailbox(addr, None)?);
        }
    }
    if let Some(bcc) = &email.bcc {
        for addr in bcc {
            builder = builder.bcc(parse_mailbox(addr, None)?);
        }
    }
    if let Some(reply_to) = &email.reply_to {
        builder = builder.reply_to(parse_mailbox(reply_to, None)?);
    }
    if let Some(headers) = &email.headers {
        for (name, value) in headers {
            let is_application_metadata = name.len() > "X-Temps-".len()
                && name
                    .get(.."X-Temps-".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("X-Temps-"))
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !value.bytes().any(|byte| byte == b'\r' || byte == b'\n');
            if !is_application_metadata {
                return Err(EmailError::Smtp(
                    "A custom header is not allowed; only single-line X-Temps-* metadata headers are accepted"
                        .to_string(),
                ));
            }
            // lettre rejects malformed header names with an Err — surface that
            // as a typed SMTP error instead of swallowing.
            let header_name = HeaderName::new_from_ascii(name.clone())
                .map_err(|e| EmailError::Smtp(format!("Invalid header name '{}': {}", name, e)))?;
            builder = builder.raw_header(HeaderValue::new(header_name, value.clone()));
        }
    }

    for (name, value) in email.reply_headers() {
        builder = builder.raw_header(HeaderValue::new(
            HeaderName::new_from_ascii_str(name),
            value,
        ));
    }

    // A file with a content id belongs to the HTML that shows it; without
    // HTML it is a file like any other.
    let (inline, files): (Vec<_>, Vec<_>) = email
        .attachments
        .iter()
        .partition(|file| email.html.is_some() && file.content_id().is_some());
    let mut content = message_body(email)?;
    if !inline.is_empty() {
        let related = related_to(&content)?;
        content = Part::Multi(with_files(related, content, &inline, true)?);
    }
    if !files.is_empty() {
        content = Part::Multi(with_files(MultiPart::mixed(), content, &files, false)?);
    }
    match content {
        Part::Single(content_type, body) => builder.header(content_type).body(body),
        Part::Multi(part) => builder.multipart(part),
    }
    .map_err(|e| EmailError::Smtp(format!("Failed to build MIME message: {}", e)))
}

/// A body of one type, or an already assembled multipart.
enum Part {
    Single(ContentType, String),
    Multi(MultiPart),
}

/// The text of the email: HTML, plain text, or both as alternatives.
fn message_body(email: &SendEmailRequest) -> Result<Part, EmailError> {
    let single = |content_type: ContentType, body: &str| {
        SinglePart::builder()
            .header(content_type)
            .body(body.to_string())
    };
    match (email.html.as_deref(), email.text.as_deref()) {
        (Some(html), Some(text)) => Ok(Part::Multi(
            MultiPart::alternative()
                .singlepart(single(ContentType::TEXT_PLAIN, text))
                .singlepart(single(ContentType::TEXT_HTML, html)),
        )),
        (Some(html), None) => Ok(Part::Single(ContentType::TEXT_HTML, html.to_string())),
        (None, Some(text)) => Ok(Part::Single(ContentType::TEXT_PLAIN, text.to_string())),
        (None, None) => Err(EmailError::Smtp(
            "Email must contain either an HTML or text body".to_string(),
        )),
    }
}

/// A `multipart/related` whose root is `content`. RFC 2387 requires it to
/// name the type of that root, which lettre leaves out.
fn related_to(content: &Part) -> Result<MultiPartBuilder, EmailError> {
    let root = match content {
        Part::Single(_, _) => "text/html",
        Part::Multi(_) => "multipart/alternative",
    };
    let boundary = MultiPart::related().build().boundary();
    let content_type = format!("multipart/related; boundary=\"{boundary}\"; type=\"{root}\"");
    let content_type = ContentType::parse(&content_type)
        .map_err(|e| EmailError::Smtp(format!("Invalid content type '{content_type}': {e}")))?;
    Ok(MultiPart::builder().header(content_type))
}

/// `content` followed by `files`, in one multipart of the given kind. `inline`
/// files are shown by the HTML; the others are listed to be opened.
fn with_files(
    kind: MultiPartBuilder,
    content: Part,
    files: &[&EmailAttachment],
    inline: bool,
) -> Result<MultiPart, EmailError> {
    let content = match content {
        Part::Single(content_type, body) => {
            kind.singlepart(SinglePart::builder().header(content_type).body(body))
        }
        Part::Multi(part) => kind.multipart(part),
    };
    files.iter().try_fold(content, |multipart, file| {
        let content_type = ContentType::parse(file.content_type()).map_err(|e| {
            EmailError::Smtp(format!(
                "Invalid attachment content type '{}': {}",
                file.content_type(),
                e
            ))
        })?;
        let part = match file.content_id().filter(|_| inline) {
            Some(id) => Attachment::new_inline_with_name(id.to_string(), file.filename().into()),
            None => Attachment::new(file.filename().into()),
        };
        // Always base64: any other encoding may rewrite line endings, and
        // the file would no longer be the one that was attached.
        let body =
            Body::new_with_encoding(file.content().to_vec(), ContentTransferEncoding::Base64)
                .map_err(|_| {
                    EmailError::Smtp("An attachment could not be encoded as base64".to_string())
                })?;
        Ok(multipart.singlepart(part.body(body, content_type)))
    })
}

#[async_trait]
impl EmailProvider for SmtpProvider {
    /// SMTP has no domain-management API. We accept the domain as-is and treat
    /// it as "imported" — no records to set up, no provider identity to track.
    async fn create_identity(&self, domain: &str) -> Result<DomainIdentity, EmailError> {
        debug!(
            "SMTP provider: registering domain '{}' as imported (no DNS provisioning)",
            domain
        );
        Ok(DomainIdentity {
            provider_identity_id: domain.to_string(),
            spf_record: None,
            dkim_records: Vec::new(),
            dkim_selector: None,
            mx_record: None,
            mail_from_subdomain: None,
        })
    }

    /// Imported SMTP domains have no records we can probe via the provider, so
    /// we report them as verified. The user is responsible for DNS upstream.
    async fn verify_identity(
        &self,
        _domain: &str,
        _provider_identity_id: Option<&str>,
    ) -> Result<VerificationStatus, EmailError> {
        Ok(VerificationStatus::Verified)
    }

    async fn get_identity_details(
        &self,
        _domain: &str,
        _provider_identity_id: Option<&str>,
    ) -> Result<DomainIdentityDetails, EmailError> {
        Ok(DomainIdentityDetails {
            overall_status: VerificationStatus::Verified,
            spf_record: None,
            dkim_records: Vec::new(),
            mx_record: None,
            mail_from_subdomain: None,
            // SMTP has no domain-management API and no records to probe, so
            // an empty spf_record/dkim_records here means "not applicable",
            // not "not yet configured" -- the required-record gate must
            // treat this identity as verified rather than permanently
            // pending. See `resolve_verification_status`'s doc comment.
            manages_dns_records: false,
        })
    }

    /// Nothing to delete upstream — caller still removes the row locally.
    async fn delete_identity(
        &self,
        _domain: &str,
        _provider_identity_id: Option<&str>,
    ) -> Result<(), EmailError> {
        Ok(())
    }

    async fn send(&self, email: &SendEmailRequest) -> Result<SendEmailResponse, EmailError> {
        debug!(
            "Sending email via SMTP relay {} from: {}",
            self.host, email.from
        );

        let message = build_message(email)?;

        let message_id = message
            .headers()
            .get_raw("Message-ID")
            .map(|s| s.trim_matches(|c: char| c == '<' || c == '>').to_string())
            .unwrap_or_else(|| format!("smtp-{}", uuid::Uuid::new_v4()));

        let session = tokio::time::timeout(self.session_timeout, self.transport.send(message))
            .await
            .map_err(|_elapsed| {
                error!(
                    endpoint = %self.endpoint,
                    timeout_secs = self.session_timeout.as_secs(),
                    "SMTP session exceeded its deadline; giving up and closing the connection"
                );
                EmailError::ProviderTimeout {
                    provider: "smtp".to_string(),
                    operation: format!(
                        "sending a message through the SMTP relay {}; the relay accepted the \
                         connection but did not reply in time, check the port and the TLS mode",
                        self.endpoint
                    ),
                    timeout_secs: self.session_timeout.as_secs(),
                }
            })?;
        session.map_err(|e| {
            error!("Failed to send email via SMTP: {}", e);
            classify_smtp_send_error(&e)
        })?;

        debug!("Email sent via SMTP, message_id: {}", message_id);
        Ok(SendEmailResponse { message_id })
    }

    fn provider_type(&self) -> EmailProviderType {
        EmailProviderType::Smtp
    }

    /// SMTP has no domain-management API to list registered domains
    /// against — see the trait doc comment for how callers must handle this.
    async fn list_identities(&self) -> Result<Vec<ProviderDomainIdentity>, EmailError> {
        Err(EmailError::UnsupportedOperation {
            provider_type: "smtp".to_string(),
            operation: "listing registered domains".to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // NOTE: `lettre::transport::smtp::Error` constructors (e.g. `code(...)`,
    // `network(...)`, `connection(...)`) are `pub(crate)` inside the lettre
    // crate and cannot be invoked from external code. Direct unit tests for
    // `classify_smtp_send_error` with specific SMTP reply codes require either
    // a live SMTP server or lettre's internal test helpers. The logic is
    // correct (it delegates to `error.is_permanent()` / `error.is_transient()`
    // which are part of lettre's public API) and is covered end-to-end when
    // SmtpProvider::send() is exercised against a real relay.

    #[test]
    fn test_smtp_credentials_serialization_roundtrip() {
        let creds = SmtpCredentials {
            host: "email-smtp.eu-west-1.amazonaws.com".to_string(),
            port: 587,
            username: Some("AKIAEXAMPLE".to_string()),
            password: Some("smtp-secret".to_string()),
            encryption: SmtpEncryption::Starttls,
            accept_invalid_certs: false,
        };

        let json = serde_json::to_string(&creds).unwrap();
        let back: SmtpCredentials = serde_json::from_str(&json).unwrap();
        assert_eq!(back.host, creds.host);
        assert_eq!(back.port, creds.port);
        assert_eq!(back.username, creds.username);
        assert_eq!(back.password, creds.password);
        assert_eq!(back.encryption, creds.encryption);
        assert!(!back.accept_invalid_certs);
    }

    #[test]
    fn test_smtp_credentials_skips_none_auth() {
        let creds = SmtpCredentials {
            host: "mailhog.local".to_string(),
            port: 1025,
            username: None,
            password: None,
            encryption: SmtpEncryption::None,
            accept_invalid_certs: false,
        };
        let json = serde_json::to_string(&creds).unwrap();
        assert!(!json.contains("username"));
        assert!(!json.contains("password"));
    }

    #[test]
    fn test_smtp_encryption_default_is_starttls() {
        assert_eq!(SmtpEncryption::default(), SmtpEncryption::Starttls);
    }

    #[tokio::test]
    async fn test_new_builds_transport_for_each_encryption_mode() {
        // The transport is built lazily but `relay()` constructs a tokio-aware
        // pool — run inside a tokio runtime so its Drop impl has somewhere to land.
        for enc in [
            SmtpEncryption::Starttls,
            SmtpEncryption::Tls,
            SmtpEncryption::None,
        ] {
            let creds = SmtpCredentials {
                host: "smtp.example.com".to_string(),
                port: 587,
                username: Some("u".to_string()),
                password: Some("p".to_string()),
                encryption: enc,
                accept_invalid_certs: false,
            };
            let provider = SmtpProvider::new(&creds);
            assert!(
                provider.is_ok(),
                "Expected SmtpProvider::new to succeed for {:?}",
                enc
            );
            assert_eq!(provider.unwrap().host(), "smtp.example.com");
        }
    }

    #[tokio::test]
    async fn test_imported_domain_is_auto_verified() {
        let creds = SmtpCredentials {
            host: "smtp.example.com".to_string(),
            port: 587,
            username: None,
            password: None,
            encryption: SmtpEncryption::Starttls,
            accept_invalid_certs: false,
        };
        let provider = SmtpProvider::new(&creds).unwrap();

        let identity = provider.create_identity("example.com").await.unwrap();
        assert_eq!(identity.provider_identity_id, "example.com");
        assert!(identity.spf_record.is_none());
        assert!(identity.dkim_records.is_empty());
        assert!(identity.mx_record.is_none());

        assert!(matches!(
            provider.verify_identity("example.com", None).await.unwrap(),
            VerificationStatus::Verified
        ));

        let details = provider
            .get_identity_details("example.com", None)
            .await
            .unwrap();
        assert!(matches!(
            details.overall_status,
            VerificationStatus::Verified
        ));
        assert!(details.dkim_records.is_empty());

        provider.delete_identity("example.com", None).await.unwrap();
    }

    #[tokio::test]
    async fn test_send_rejects_empty_recipients() {
        let creds = SmtpCredentials {
            host: "smtp.example.com".to_string(),
            port: 587,
            username: None,
            password: None,
            encryption: SmtpEncryption::Starttls,
            accept_invalid_certs: false,
        };
        let provider = SmtpProvider::new(&creds).unwrap();
        let req = SendEmailRequest {
            from: "from@example.com".to_string(),
            from_name: None,
            to: Vec::new(),
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "x".to_string(),
            html: None,
            text: Some("hi".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        };
        let err = provider.send(&req).await.unwrap_err();
        assert!(matches!(err, EmailError::Smtp(_)));
    }

    #[tokio::test]
    async fn test_send_requires_html_or_text_body() {
        let creds = SmtpCredentials {
            host: "smtp.example.com".to_string(),
            port: 587,
            username: None,
            password: None,
            encryption: SmtpEncryption::Starttls,
            accept_invalid_certs: false,
        };
        let provider = SmtpProvider::new(&creds).unwrap();
        let req = SendEmailRequest {
            from: "from@example.com".to_string(),
            from_name: None,
            to: vec!["to@example.com".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "x".to_string(),
            html: None,
            text: None,
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        };
        let err = provider.send(&req).await.unwrap_err();
        match err {
            EmailError::Smtp(msg) => assert!(msg.contains("body")),
            other => panic!("expected Smtp body error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_send_rejects_protected_custom_headers_before_delivery() {
        let creds = SmtpCredentials {
            host: "smtp.example.com".to_string(),
            port: 587,
            username: None,
            password: None,
            encryption: SmtpEncryption::Starttls,
            accept_invalid_certs: false,
        };
        let provider = SmtpProvider::new(&creds).unwrap();
        let req = SendEmailRequest {
            from: "authorized@example.com".to_string(),
            from_name: None,
            to: vec!["recipient@example.com".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "x".to_string(),
            html: None,
            text: Some("hi".to_string()),
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            headers: Some(std::collections::HashMap::from([(
                "From".to_string(),
                "attacker@example.test".to_string(),
            )])),
        };

        let err = provider.send(&req).await.unwrap_err();
        match err {
            EmailError::Smtp(message) => assert!(message.contains("not allowed")),
            other => panic!("expected protected-header error, got {other:?}"),
        }
    }

    fn reply(in_reply_to: Option<&str>, references: &[String]) -> SendEmailRequest {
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
            in_reply_to: in_reply_to.map(str::to_string),
            references: (!references.is_empty()).then(|| references.to_vec()),
            attachments: Vec::new(),
        }
    }

    /// The header block of the message, unfolded.
    fn header_lines(email: &SendEmailRequest) -> Vec<String> {
        let message = String::from_utf8(build_message(email).unwrap().formatted()).unwrap();
        let (headers, _) = message.split_once("\r\n\r\n").unwrap();
        assert!(headers.lines().all(|line| line.len() <= 998), "{headers}");
        headers
            .replace("\r\n ", " ")
            .split("\r\n")
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn a_reply_carries_in_reply_to_and_references() {
        let references = ["<first@example.net>", "<second@example.net>"].map(String::from);
        let lines = header_lines(&reply(Some("<second@example.net>"), &references));
        assert!(
            lines.contains(&"In-Reply-To: <second@example.net>".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"References: <first@example.net> <second@example.net>".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn a_long_conversation_is_folded_without_breaking_an_id() {
        let references: Vec<String> = (0..12)
            .map(|n| format!("<{n:02}{}@example.net>", "x".repeat(50)))
            .collect();
        let lines = header_lines(&reply(None, &references));
        assert!(
            lines.contains(&format!("References: {}", references.join(" "))),
            "{lines:?}"
        );
    }

    #[test]
    fn an_email_that_answers_nothing_has_no_reply_headers() {
        let lines = header_lines(&reply(None, &[]));
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("In-Reply-To") || line.starts_with("References")),
            "{lines:?}"
        );
    }

    /// A relay that completes the TCP handshake and then never writes a
    /// greeting must not stall the caller forever. lettre only applies its
    /// builder timeout to the TCP connect, so the SMTP banner read in
    /// `AsyncSmtpConnection::connect_impl` has no deadline of its own.
    #[tokio::test]
    async fn send_times_out_when_the_relay_never_sends_a_greeting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback listener");
        let port = listener.local_addr().expect("local addr").port();

        // Accept the connection and hold it open without ever writing.
        let accepted = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            // Keep the socket alive for longer than the provider's budget.
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            drop(stream);
        });

        let mut provider = SmtpProvider::new(&SmtpCredentials {
            host: "127.0.0.1".to_string(),
            port,
            username: None,
            password: None,
            encryption: SmtpEncryption::None,
            accept_invalid_certs: true,
        })
        .expect("build the SMTP transport");
        assert_eq!(
            provider.session_timeout.as_secs(),
            SMTP_OPERATION_TIMEOUT_SECONDS,
            "a provider built from stored credentials must carry the session deadline"
        );
        // Shorten the deadline so the test does not wait the full production
        // budget; the code path is the same.
        provider.session_timeout = std::time::Duration::from_secs(1);

        let request = SendEmailRequest {
            from: "sender@example.com".to_string(),
            from_name: None,
            to: vec!["recipient@example.net".to_string()],
            cc: None,
            bcc: None,
            reply_to: None,
            subject: "subject".to_string(),
            html: None,
            text: Some("body".to_string()),
            headers: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        };

        // Generous guard: the provider's own ceiling is far below this, so a
        // provider that honours it returns long before the guard fires.
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            provider.send(&request),
        )
        .await
        .expect("SmtpProvider::send must return on its own, not hang until the test guard fires");

        match outcome {
            Err(EmailError::ProviderTimeout {
                provider: ref provider_name,
                ref operation,
                timeout_secs,
            }) => {
                assert_eq!(provider_name, "smtp");
                assert_eq!(timeout_secs, 1);
                assert!(
                    operation.contains("127.0.0.1") && operation.contains(&port.to_string()),
                    "the timeout must name the host and port it gave up on, got {operation:?}"
                );
            }
            other => panic!("expected a typed SMTP timeout, got {other:?}"),
        }

        accepted.abort();
    }

    fn file(name: &str, kind: &str, id: Option<&str>, content: &'static [u8]) -> EmailAttachment {
        EmailAttachment::new(1, name, kind, id, content.into()).unwrap()
    }

    /// The structure of the message: the type of every part, indented by how
    /// deep it is nested, and the headers that describe a file.
    fn outline(email: &SendEmailRequest) -> (Vec<String>, String) {
        let message = String::from_utf8(build_message(email).unwrap().formatted()).unwrap();
        let mut open: Vec<String> = Vec::new();
        let mut lines = Vec::new();
        for line in message.replace("\r\n ", " ").split("\r\n") {
            if open.iter().any(|b| line == format!("--{b}--")) {
                open.pop();
            }
            let depth = "  ".repeat(open.len());
            if let Some(kind) = line.strip_prefix("Content-Type: ") {
                let kind_only = kind.split(';').next().unwrap();
                lines.push(format!("{depth}{kind_only}"));
                if let Some((_, rest)) = kind.split_once("boundary=\"") {
                    open.push(rest.split('"').next().unwrap().to_string());
                }
            } else if line.starts_with("Content-Disposition:") || line.starts_with("Content-ID:") {
                lines.push(format!("{depth}{line}"));
            }
        }
        (lines, message)
    }

    #[test]
    fn files_follow_the_body_and_inline_images_stay_with_the_html() {
        let mut email = reply(None, &[]);
        email.html = Some("<img src=\"cid:logo\">".to_string());
        email.attachments = vec![
            file("report.csv", "text/csv", None, b"a,b\n1,2\n"),
            file("logo.png", "image/png", Some("logo"), b"\x89PNG"),
        ];
        let (lines, message) = outline(&email);
        assert_eq!(
            lines,
            [
                "multipart/mixed",
                "  multipart/related",
                "    multipart/alternative",
                "      text/plain",
                "      text/html",
                "    Content-ID: <logo>",
                "    Content-Disposition: inline; filename=\"logo.png\"",
                "    image/png",
                "  Content-Disposition: attachment; filename=\"report.csv\"",
                "  text/csv",
            ],
            "{message}"
        );
        // Line endings of a text file are kept: it is sent as base64.
        assert!(message.contains("\r\n\r\nYSxiCjEsMgo=\r\n"), "{message}");
        assert!(message.contains("\r\n\r\niVBORw==\r\n"), "{message}");
    }

    /// RFC 2387, 3.1: without it a reader may list the image as a file.
    #[test]
    fn a_related_part_names_the_type_of_its_root() {
        let mut email = reply(None, &[]);
        email.html = Some("<img src=\"cid:logo\">".to_string());
        email.attachments = vec![file("logo.png", "image/png", Some("logo"), b"\x89PNG")];
        for (text, root) in [
            (Some("t".to_string()), "multipart/alternative"),
            (None, "text/html"),
        ] {
            email.text = text;
            let (lines, message) = outline(&email);
            assert_eq!(lines[0], "multipart/related", "{message}");
            let header = message
                .replace("\r\n ", " ")
                .lines()
                .find(|line| line.starts_with("Content-Type: multipart/related"))
                .unwrap()
                .to_string();
            assert!(header.contains(&format!("type=\"{root}\"")), "{header}");
        }
    }

    #[test]
    fn without_html_every_file_is_an_ordinary_one() {
        let mut email = reply(None, &[]);
        email.attachments = vec![file("logo.png", "image/png", Some("logo"), b"\x89PNG")];
        let (lines, message) = outline(&email);
        assert_eq!(lines[..2], ["multipart/mixed", "  text/plain"], "{message}");
        assert!(
            lines.contains(&"  Content-Disposition: attachment; filename=\"logo.png\"".into()),
            "{message}"
        );
    }

    #[test]
    fn a_file_name_outside_ascii_is_encoded() {
        let mut email = reply(None, &[]);
        email.attachments = vec![file("Übersicht März.pdf", "application/pdf", None, b"%PDF")];
        let (_, message) = outline(&email);
        assert!(message.is_ascii(), "{message}");
        assert!(message.contains("%C3%9Cbersicht"), "{message}");
    }
}
