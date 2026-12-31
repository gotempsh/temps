// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The notice to an account's previous address when the lookup of the email
//! providers fails or finds none.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};

use super::AuthService;

/// What the lookup of the enabled email providers answers.
#[derive(Clone, Copy)]
enum Providers {
    Absent,
    Unreadable,
}

struct Emails {
    providers: Providers,
    sent: Mutex<Vec<EmailMessage>>,
}

#[async_trait]
impl NotificationService for Emails {
    async fn send_email(&self, message: EmailMessage) -> Result<(), NotificationError> {
        self.sent.lock().unwrap().push(message);
        Ok(())
    }

    async fn send_transactional_email(
        &self,
        message: EmailMessage,
    ) -> Result<(), NotificationError> {
        self.send_email(message).await
    }

    async fn send_notification(
        &self,
        _notification: NotificationData,
    ) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }

    async fn is_email_provider_configured(&self) -> Result<bool, NotificationError> {
        match self.providers {
            Providers::Absent => Ok(false),
            Providers::Unreadable => Err(NotificationError::ConfigurationError(
                "Failed to count enabled email providers: connection lost".to_string(),
            )),
        }
    }

    async fn is_account_email_configured(&self) -> Result<bool, NotificationError> {
        self.is_email_provider_configured().await
    }
}

fn auth_over(providers: Providers) -> (AuthService, Arc<Emails>) {
    let emails = Arc::new(Emails {
        providers,
        sent: Mutex::new(Vec::new()),
    });
    let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
    let auth = AuthService::new(
        Arc::new(db),
        emails.clone(),
        crate::mfa_guard::test_support::encryption(),
    );
    (auth, emails)
}

/// Providers that could not be read are not providers that do not exist: the
/// error reaches the caller, which logs that the notice was not sent.
#[tokio::test]
async fn a_failed_provider_lookup_is_reported_and_not_read_as_no_provider() {
    let (auth, emails) = auth_over(Providers::Unreadable);

    let told = auth.tell_previous_address("old@example.test", true).await;

    let error = told.expect_err("the lookup failed, so nothing says mail is not set up");
    assert!(
        matches!(&error, NotificationError::ConfigurationError(reason) if reason.contains("connection lost")),
        "{error}"
    );
    assert!(emails.sent.lock().unwrap().is_empty());
}

/// An instance confirmed to have no email provider has nobody to send
/// through, and that is not a failure.
#[tokio::test]
async fn without_an_email_provider_the_notice_is_skipped_quietly() {
    let (auth, emails) = auth_over(Providers::Absent);

    auth.tell_previous_address("old@example.test", true)
        .await
        .expect("no provider is not an error");

    assert!(emails.sent.lock().unwrap().is_empty());
}

/// The reset form and the status endpoint keep refusing mail features while
/// the lookup fails, as they did.
#[tokio::test]
async fn mail_features_stay_unavailable_while_the_lookup_fails() {
    let (auth, _emails) = auth_over(Providers::Unreadable);

    assert!(auth.is_email_configured().await.is_err());
    assert!(auth.is_account_email_configured().await.is_err());
}
