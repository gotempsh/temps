// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Writing to one account about a change made to it, through whatever
//! provider can send email: an SMTP one, or Cloudflare Email when there is no
//! SMTP one or none accepted the message.

use super::*;

/// How long the SMTP providers have when Cloudflare Email can take over. The
/// caller gives the whole notice a minute, which a mail server that accepts
/// the connection and never answers would otherwise use up.
const SMTP_LIMIT_WITH_ALTERNATIVE: std::time::Duration = std::time::Duration::from_secs(25);

/// The limit of one request to Cloudflare: two fit in what is left of that
/// minute.
const CLOUDFLARE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

impl NotificationService {
    /// Send `message` to exactly the addresses in `message.to`, through the
    /// first provider that accepts it. `false` when no enabled provider sends
    /// email.
    pub(super) async fn send_through_any_email_provider(
        &self,
        message: EmailMessage,
    ) -> std::result::Result<bool, CoreNotificationError> {
        self.send_through_any_email_provider_within(message, SMTP_LIMIT_WITH_ALTERNATIVE)
            .await
    }

    /// [`Self::send_through_any_email_provider`], giving the SMTP providers
    /// `smtp_limit` when there is a Cloudflare Email one to turn to. Without
    /// one they have as long as the caller does.
    async fn send_through_any_email_provider_within(
        &self,
        message: EmailMessage,
        smtp_limit: std::time::Duration,
    ) -> std::result::Result<bool, CoreNotificationError> {
        let smtp = CoreNotificationService::is_email_provider_configured(self).await?;
        let cloudflare = notification_providers::Entity::find()
            .filter(notification_providers::Column::Enabled.eq(true))
            .filter(notification_providers::Column::ProviderType.eq("cloudflare"))
            .order_by_asc(notification_providers::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(|error| CoreNotificationError::ConfigurationError(error.to_string()))?;
        let mut last_error = None;
        if smtp {
            let send = CoreNotificationService::send_transactional_email(self, message.clone());
            let sent = if cloudflare.is_empty() {
                send.await
            } else {
                tokio::time::timeout(smtp_limit, send)
                    .await
                    .unwrap_or_else(|_| {
                        Err(CoreNotificationError::SendError(format!(
                            "no SMTP provider accepted the message within {} s",
                            smtp_limit.as_secs()
                        )))
                    })
            };
            match sent {
                Ok(()) => return Ok(true),
                Err(error) => {
                    if !cloudflare.is_empty() {
                        warn!(%error, "the SMTP providers did not accept an account notice; trying Cloudflare Email");
                    }
                    last_error = Some(error);
                }
            }
        }
        for provider in &cloudflare {
            match self
                .send_message_through_cloudflare(provider, &message)
                .await
            {
                Ok(()) => return Ok(true),
                Err(error) => {
                    warn!(
                        provider_id = provider.id,
                        "a Cloudflare Email provider did not accept an account notice"
                    );
                    last_error = Some(CoreNotificationError::SendError(error.to_string()));
                }
            }
        }
        last_error.map_or(Ok(false), Err)
    }

    /// Send `message` through `provider`, a Cloudflare Email one, to the
    /// addresses in `message.to` and not to the recipients listed on it.
    async fn send_message_through_cloudflare(
        &self,
        provider: &notification_providers::Model,
        message: &EmailMessage,
    ) -> Result<()> {
        let config = self
            .encryption_service
            .decrypt_string(&provider.config)
            .map_err(|error| NotificationError::ConfigDecryption {
                provider_id: Some(provider.id),
                reason: error.to_string(),
            })?;
        let cloudflare: CloudflareProvider =
            serde_json::from_str(&config).map_err(|error| NotificationError::ConfigParse {
                provider_id: Some(provider.id),
                reason: config_parse_reason(&error),
            })?;
        let limits = HttpLimits::with_request(CLOUDFLARE_REQUEST_TIMEOUT);
        let client = limits
            .client_builder()
            .build()
            .map_err(cloudflare_client_error)?;
        // Cloudflare takes an HTML part and a plain one; a message written as
        // plain text is escaped into the first.
        let html = message
            .html_body
            .clone()
            .unwrap_or_else(|| html_escape(&message.body).replace('\n', "<br>\n"));
        let mut last_error = NotificationError::NoTransactionalRecipient;
        let mut accepted = false;
        for address in &message.to {
            match cloudflare
                .post_email(
                    &client,
                    address,
                    &message.subject,
                    &html,
                    &message.body,
                    limits,
                )
                .await
            {
                Ok(()) => accepted = true,
                Err(error) => last_error = error,
            }
        }
        if accepted {
            Ok(())
        } else {
            Err(last_error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn encryption() -> Arc<temps_core::EncryptionService> {
        Arc::new(temps_core::EncryptionService::new_from_password(
            "account-notice-test",
        ))
    }

    fn cloudflare(id: i32, server: &MockServer) -> notification_providers::Model {
        let config = serde_json::json!({
            "account_id": "acct123",
            "api_token": "cf-token",
            "from_address": "temps@example.test",
            "to_addresses": ["alerts@example.test"],
            "api_base": server.uri(),
        });
        notification_providers::Model {
            id,
            name: "Cloudflare".to_string(),
            provider_type: "cloudflare".to_string(),
            config: encryption().encrypt_string(&config.to_string()).unwrap(),
            enabled: true,
            use_for_account_email: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// A database with no SMTP provider and these Cloudflare ones.
    fn service_with(cloudflare: Vec<notification_providers::Model>) -> NotificationService {
        let none = std::collections::BTreeMap::from([("num_items", sea_orm::Value::from(0i64))]);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![none]])
            .append_query_results([cloudflare]);
        NotificationService::new(Arc::new(db.into_connection()), encryption())
    }

    fn notice() -> EmailMessage {
        EmailMessage {
            to: vec!["old@example.test".to_string()],
            subject: "Your account's email address was changed".to_string(),
            body: "It is no longer this one.\n\nAsk <an administrator>.".to_string(),
            html_body: None,
            from: None,
            reply_to: None,
        }
    }

    /// With Cloudflare Email as the only provider that sends email, the
    /// notice goes through it, to the address given and not to the recipients
    /// listed on the provider.
    #[tokio::test]
    async fn an_account_notice_goes_through_cloudflare_without_an_smtp_provider() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/accounts/acct123/email/sending/send"))
            .and(header("authorization", "Bearer cf-token"))
            .and(body_partial_json(serde_json::json!({
                "to": "old@example.test",
                "from": "temps@example.test",
                "text": "It is no longer this one.\n\nAsk <an administrator>.",
                "html": "It is no longer this one.<br>\n<br>\nAsk &lt;an administrator&gt;.",
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let service = service_with(vec![cloudflare(4, &server)]);
        assert!(service.send_account_notice(notice()).await.unwrap());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// One that refuses the message is not the end of it while another can
    /// send it, and the message arrives once.
    #[tokio::test]
    async fn an_account_notice_tries_the_next_provider_and_arrives_once() {
        let refusing = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&refusing)
            .await;
        let accepting = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&accepting)
            .await;

        let service = service_with(vec![
            cloudflare(4, &refusing),
            cloudflare(5, &accepting),
            cloudflare(6, &accepting),
        ]);
        assert!(service.send_account_notice(notice()).await.unwrap());
        assert_eq!(accepting.received_requests().await.unwrap().len(), 1);

        let service = service_with(vec![cloudflare(4, &refusing)]);
        assert!(matches!(
            service.send_account_notice(notice()).await,
            Err(CoreNotificationError::SendError(_))
        ));
    }

    /// A service with one SMTP provider, on `port`, and these Cloudflare ones.
    fn service_with_smtp(
        port: u16,
        cloudflare: Vec<notification_providers::Model>,
    ) -> NotificationService {
        let config = serde_json::json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": port,
            "username": null,
            "password": null,
            "from_address": "temps@example.test",
            "from_name": null,
            "to_addresses": ["alerts@example.test"],
            "tls_mode": "None",
            "starttls_required": false,
            "accept_invalid_certs": false,
        });
        let smtp = notification_providers::Model {
            id: 1,
            name: "SMTP".to_string(),
            provider_type: "email".to_string(),
            config: encryption().encrypt_string(&config.to_string()).unwrap(),
            enabled: true,
            use_for_account_email: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let one = std::collections::BTreeMap::from([("num_items", sea_orm::Value::from(1i64))]);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![one]])
            .append_query_results([cloudflare, vec![smtp]]);
        NotificationService::new(Arc::new(db.into_connection()), encryption())
    }

    /// A mail server that refuses the connection, or accepts it and never
    /// answers, does not keep the notice from Cloudflare Email.
    #[tokio::test]
    async fn an_account_notice_turns_to_cloudflare_when_smtp_fails_or_hangs() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        // The system completes the connection; nobody reads from it.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hanging = silent.local_addr().unwrap().port();
        let refusing = crate::services::tests::refused_smtp_port().await;

        for (sent, port) in [(1, refusing), (2, hanging)] {
            let service = service_with_smtp(port, vec![cloudflare(4, &server)]);
            let limit = std::time::Duration::from_millis(500);
            let notice = service.send_through_any_email_provider_within(notice(), limit);
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(10), notice)
                    .await
                    .expect("a silent mail server holds up the notice")
                    .unwrap()
            );
            assert_eq!(server.received_requests().await.unwrap().len(), sent);
        }
    }

    /// While the mail server accepts the message, Cloudflare Email is not
    /// used: it arrives once.
    #[tokio::test]
    async fn an_account_notice_prefers_smtp() {
        let server = MockServer::start().await;
        let (port, delivered) = crate::services::tests::start_recording_smtp_server().await;
        let service = service_with_smtp(port, vec![cloudflare(4, &server)]);
        assert!(service.send_account_notice(notice()).await.unwrap());
        assert_eq!(*delivered.lock().unwrap(), ["old@example.test"]);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Without a provider that sends email there is nothing to do, which is
    /// not a failure.
    #[tokio::test]
    async fn an_account_notice_without_an_email_provider_is_not_sent() {
        let service = service_with(Vec::new());
        assert!(!service.send_account_notice(notice()).await.unwrap());
    }
}
