// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! SMTP delivery with a deadline on every step.
//!
//! lettre's own async transport applies its timeout to the TCP connect only: a
//! server that accepts the connection and then says nothing would hold a
//! delivery forever, in the greeting, the TLS handshake, AUTH or after the
//! message. Wrapping that transport in a timeout is not enough either. It
//! returns a connection abandoned halfway through a command to its pool, for
//! the next message to be written into, or waits without a limit for the answer
//! to its QUIT. So a delivery drives one connection itself, reuses it for its
//! recipients, and closes it as soon as a step runs out of time.

use crate::delivery::{Deadline, DeliveryTimeout, RECIPIENTS_TIMEOUT};
use lettre::transport::smtp::{
    authentication::{Credentials, DEFAULT_MECHANISMS},
    client::{AsyncSmtpConnection, Tls},
    extension::ClientId,
    Error as SmtpError,
};
use lettre::Message;
use std::time::Duration;

/// How long each step of an SMTP delivery may take.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SmtpLimits {
    /// One TCP connect attempt. A host with several addresses gets one each,
    /// within `open`.
    pub address: Duration,
    /// Everything before a message can be sent: resolving, connecting, TLS,
    /// the greeting, EHLO and AUTH.
    pub open: Duration,
    /// One message, from MAIL FROM to the answer that accepts it.
    pub message: Duration,
    /// Commands whose answer changes nothing for a message: NOOP and QUIT.
    pub courtesy: Duration,
    /// Every recipient of one delivery together.
    pub delivery: Duration,
}

impl Default for SmtpLimits {
    fn default() -> Self {
        Self {
            address: Duration::from_secs(10),
            open: Duration::from_secs(30),
            message: Duration::from_secs(60),
            courtesy: Duration::from_secs(5),
            delivery: RECIPIENTS_TIMEOUT,
        }
    }
}

/// Where and how an email provider sends.
#[derive(Debug, Clone)]
pub(crate) struct SmtpMailer {
    pub host: String,
    pub port: u16,
    pub tls: Tls,
    pub credentials: Option<Credentials>,
    pub limits: SmtpLimits,
}

/// Why the server did not take a message.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SmtpSendError {
    /// It could not be reached or answered with an error.
    #[error(transparent)]
    Refused(#[from] SmtpError),
    #[error(transparent)]
    TimedOut(#[from] DeliveryTimeout),
}

impl SmtpMailer {
    /// Start a delivery. Its deadline runs from here.
    pub fn session(&self) -> SmtpSession<'_> {
        SmtpSession {
            mailer: self,
            deadline: Deadline::after(self.limits.delivery),
            connection: None,
            unresponsive: None,
        }
    }

    /// Connect, encrypt and authenticate. The caller bounds it.
    async fn connect(&self) -> Result<AsyncSmtpConnection, SmtpError> {
        let hello = ClientId::default();
        let implicit_tls = match &self.tls {
            Tls::Wrapper(parameters) => Some(parameters.clone()),
            Tls::None | Tls::Opportunistic(_) | Tls::Required(_) => None,
        };
        let mut connection = AsyncSmtpConnection::connect_tokio1(
            (self.host.as_str(), self.port),
            Some(self.limits.address),
            &hello,
            implicit_tls,
            None,
        )
        .await?;
        match &self.tls {
            Tls::Opportunistic(parameters) if connection.can_starttls() => {
                connection.starttls(parameters.clone(), &hello).await?;
            }
            Tls::Required(parameters) => {
                connection.starttls(parameters.clone(), &hello).await?;
            }
            Tls::None | Tls::Opportunistic(_) | Tls::Wrapper(_) => {}
        }
        if let Some(credentials) = &self.credentials {
            connection.auth(DEFAULT_MECHANISMS, credentials).await?;
        }
        Ok(connection)
    }

    fn timeout(
        &self,
        activity: &'static str,
        limit: Duration,
        may_have_been_delivered: bool,
    ) -> DeliveryTimeout {
        DeliveryTimeout {
            provider_id: None,
            provider_type: "email".to_string(),
            activity,
            destination: format!("SMTP server {}:{}", self.host, self.port),
            limit,
            may_have_been_delivered,
        }
    }
}

/// One delivery: a connection reused for every recipient while it works.
pub(crate) struct SmtpSession<'a> {
    mailer: &'a SmtpMailer,
    deadline: Deadline,
    connection: Option<AsyncSmtpConnection>,
    /// Set once the server did not even let a connection be opened. The
    /// remaining recipients fail at once instead of each waiting as long.
    unresponsive: Option<DeliveryTimeout>,
}

impl SmtpSession<'_> {
    /// Send one message. Ok means the server accepted it.
    pub async fn send(&mut self, message: &Message) -> Result<(), SmtpSendError> {
        // Taken out of the session, so that it is closed rather than reused
        // when this step fails, runs out of time or is cancelled.
        let mut connection = self.ready_connection().await?;
        let body = message.formatted();
        let sent = self
            .deadline
            .run(
                self.mailer.limits.message,
                connection.send(message.envelope(), &body),
            )
            .await;
        match sent {
            Ok(Ok(_)) => {
                self.connection = Some(connection);
                Ok(())
            }
            Ok(Err(error)) => {
                // The server answered this message; the connection is only
                // unusable if lettre closed it.
                if !connection.has_broken() {
                    self.connection = Some(connection);
                }
                Err(error.into())
            }
            Err(elapsed) => Err(self
                .mailer
                .timeout("sending the message to", elapsed.limit, elapsed.started)
                .into()),
        }
    }

    /// Connect and authenticate without sending anything.
    pub async fn check(&mut self) -> Result<(), SmtpSendError> {
        self.connection = Some(self.ready_connection().await?);
        Ok(())
    }

    /// Say goodbye to the server. What it answers no longer matters, so a
    /// silent one only costs the short limit.
    pub async fn finish(mut self) {
        if let Some(mut connection) = self.connection.take() {
            let _ = tokio::time::timeout(self.mailer.limits.courtesy, connection.abort()).await;
        }
    }

    async fn ready_connection(&mut self) -> Result<AsyncSmtpConnection, SmtpSendError> {
        if let Some(timeout) = &self.unresponsive {
            return Err(timeout.clone().into());
        }
        if let Some(mut connection) = self.connection.take() {
            // Some servers close a connection after a number of messages.
            let alive = self
                .deadline
                .run(self.mailer.limits.courtesy, connection.test_connected())
                .await;
            if alive == Ok(true) {
                return Ok(connection);
            }
        }
        let opened = self
            .deadline
            .run(self.mailer.limits.open, self.mailer.connect())
            .await;
        let limit = match opened {
            Ok(Ok(connection)) => return Ok(connection),
            Ok(Err(error)) if error.is_timeout() => self.mailer.limits.address,
            Ok(Err(error)) => return Err(error.into()),
            Err(elapsed) => elapsed.limit,
        };
        let timeout = self.mailer.timeout("connecting to", limit, false);
        self.unresponsive = Some(timeout.clone());
        Err(timeout.into())
    }
}

#[cfg(test)]
pub(crate) mod test_server;
#[cfg(test)]
mod tests;
