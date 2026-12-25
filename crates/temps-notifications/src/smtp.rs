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
use futures::FutureExt;
use lettre::transport::smtp::{
    authentication::{Credentials, DEFAULT_MECHANISMS},
    client::{AsyncSmtpConnection, Tls},
    extension::ClientId,
    Error as SmtpError,
};
use lettre::Message;
use std::collections::VecDeque;
use std::net::SocketAddr;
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
    /// The NOOP before a connection is reused, whose answer changes nothing
    /// for a message.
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
    /// It answered with an error, then ignored the QUIT that lettre sends
    /// before it returns that error. The reason is lost, the refusal is not.
    #[error("the SMTP server refused the message and then stopped answering")]
    RefusedThenSilent,
    #[error("Could not resolve SMTP host {host}: {source}")]
    Unresolved {
        host: String,
        #[source]
        source: std::io::Error,
    },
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
    async fn connect(&self) -> Result<AsyncSmtpConnection, SmtpSendError> {
        let addresses = tokio::net::lookup_host((self.host.as_str(), self.port))
            .await
            .map_err(|source| SmtpSendError::Unresolved {
                host: self.host.clone(),
                source,
            })?;
        let addresses = alternate_families(addresses);
        let hello = ClientId::default();
        let implicit_tls = match &self.tls {
            Tls::Wrapper(parameters) => Some(parameters.clone()),
            Tls::None | Tls::Opportunistic(_) | Tls::Required(_) => None,
        };
        let mut connection = AsyncSmtpConnection::connect_tokio1(
            addresses.as_slice(),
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

/// Order `addresses` so that IPv6 and IPv4 take turns, starting with the family
/// the resolver put first. lettre tries them one after another, and a host can
/// have more addresses of one family than there is time for: when a network
/// drops one family silently, the other must still get its turn.
fn alternate_families(addresses: impl Iterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let addresses: Vec<_> = addresses.collect();
    let ipv6_first = addresses.first().is_some_and(SocketAddr::is_ipv6);
    let (mut next, mut other): (VecDeque<_>, VecDeque<_>) = addresses
        .into_iter()
        .partition(|address| address.is_ipv6() == ipv6_first);
    let mut ordered = Vec::with_capacity(next.len() + other.len());
    while let Some(address) = next.pop_front() {
        ordered.push(address);
        if !other.is_empty() {
            std::mem::swap(&mut next, &mut other);
        }
    }
    ordered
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
            // lettre marks the connection broken when it gives up on it after
            // an error, before it says QUIT and waits for the answer.
            Err(_) if connection.has_broken() => Err(SmtpSendError::RefusedThenSilent),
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

    /// Say goodbye to the server and close the connection, without waiting for
    /// the answer. What became of the messages is known, and a caller whose own
    /// time runs out during the QUIT would lose that. Kept open for the answer,
    /// the connection would count against a server that allows only a few when
    /// the next recipient's is opened.
    pub fn finish(mut self) {
        if let Some(mut connection) = self.connection.take() {
            // One poll writes the QUIT, unless the socket has no room for it.
            let _ = connection.abort().now_or_never();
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
            Ok(Err(SmtpSendError::Refused(error))) if error.is_timeout() => {
                self.mailer.limits.address
            }
            Ok(Err(error)) => return Err(error),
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
