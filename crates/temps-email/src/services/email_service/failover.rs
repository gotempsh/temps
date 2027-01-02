// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sending one email through its domain's providers, in order.
//!
//! The next provider is tried only when the one before surely did not send the
//! email: it refused it, or could not be asked at all. After an answer that
//! leaves that open (a timeout, a cut connection, a server error) no other
//! provider is tried, then or later, because the email may be on its way.
//! What each provider answered is kept with the email, and an attempt is
//! recorded before it starts wherever another process could take the email
//! over, so a restart cannot forget one.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::*;

/// No further provider is tried once sending took this long: an application is
/// waiting for the answer.
const FAILOVER_WINDOW: Duration = Duration::from_secs(60);
/// Attempts kept with an email.
const MAX_RECORDED: usize = 20;
/// Longest provider answer kept with an attempt.
const MAX_ERROR_CHARS: usize = 500;

/// What came of handing an email to one provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryAttemptOutcome {
    /// The provider was asked, and its answer is not recorded yet. It stays so
    /// when Temps stopped at that moment.
    Started,
    /// The provider accepted the email.
    Accepted,
    /// The provider did not accept it.
    Refused,
    /// The provider may have accepted it.
    Unclear,
    /// The provider was not asked.
    Skipped,
}

/// One provider's part in sending an email.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DeliveryAttempt {
    pub provider_id: i32,
    /// Name of the provider at the time
    #[schema(example = "Backup SES")]
    pub provider_name: String,
    /// `ses`, `scaleway` or `smtp`
    #[schema(example = "ses")]
    pub provider_type: String,
    pub outcome: DeliveryAttemptOutcome,
    /// What the provider answered, or why it was skipped
    pub error: Option<String>,
    /// Calls made to the provider, counting the immediate retry
    pub calls: u32,
    #[schema(value_type = String, example = "2026-12-03T10:30:00Z")]
    pub at: chrono::DateTime<Utc>,
}

/// The attempts recorded with `email`, oldest first.
pub(crate) fn recorded_attempts(email: &emails::Model) -> Vec<DeliveryAttempt> {
    read_attempts(email.delivery_attempts.as_ref())
}

fn read_attempts(stored: Option<&serde_json::Value>) -> Vec<DeliveryAttempt> {
    let Some(stored) = stored else {
        return Vec::new();
    };
    serde_json::from_value(stored.clone()).unwrap_or_else(|error| {
        warn!(%error, "Unreadable delivery attempts of an email");
        Vec::new()
    })
}

/// Whether one of the `stored` attempts at an email may have sent it without
/// Temps knowing.
pub(super) fn may_have_been_sent(stored: Option<&serde_json::Value>) -> bool {
    maybe_sent_by(&read_attempts(stored)).is_some()
}

/// The last provider of `attempts` that may have sent the email.
fn maybe_sent_by(attempts: &[DeliveryAttempt]) -> Option<i32> {
    use DeliveryAttemptOutcome::{Started, Unclear};
    attempts
        .iter()
        .rev()
        .find(|attempt| matches!(attempt.outcome, Started | Unclear))
        .map(|attempt| attempt.provider_id)
}

/// The attempts of an email: those of earlier sends and the ones made now.
struct Attempts {
    all: Vec<DeliveryAttempt>,
    /// How many of them, the last ones, were made now.
    now: usize,
    /// The fallback providers could not be read, so there may be more to ask.
    fallbacks_unread: bool,
}

impl Attempts {
    fn of(email: &emails::Model) -> Self {
        Self {
            all: recorded_attempts(email),
            now: 0,
            fallbacks_unread: false,
        }
    }

    /// The provider that may have sent the email already, if one may.
    fn may_have_sent(&self) -> Option<i32> {
        maybe_sent_by(&self.all)
    }

    /// The route of a provider that may have sent the email already and that the
    /// domain no longer uses.
    fn gone(&self, provider_id: i32) -> Route {
        let attempt = self
            .all
            .iter()
            .rev()
            .find(|attempt| attempt.provider_id == provider_id);
        let name = attempt.map_or_else(
            || format!("Email provider {provider_id}"),
            |attempt| attempt.provider_name.clone(),
        );
        Route {
            provider_id,
            provider_type: attempt
                .map(|attempt| attempt.provider_type.clone())
                .unwrap_or_default(),
            via: Err(Some(format!(
                "'{name}' may have sent this email already and the domain no longer uses it. \
                 No other provider sends it, so that nobody gets it twice"
            ))),
            name,
        }
    }

    fn add(&mut self, route: &Route, outcome: DeliveryAttemptOutcome, error: Option<&str>) {
        if self.all.len() >= MAX_RECORDED {
            // One that may have sent the email decides who may send it next.
            let oldest = self.all.iter().position(|attempt| {
                matches!(
                    attempt.outcome,
                    DeliveryAttemptOutcome::Refused | DeliveryAttemptOutcome::Skipped
                )
            });
            self.all.remove(oldest.unwrap_or(0));
        }
        self.all.push(DeliveryAttempt {
            provider_id: route.provider_id,
            provider_name: route.name.clone(),
            provider_type: route.provider_type.clone(),
            outcome,
            error: error.map(shortened),
            calls: 0,
            at: Utc::now(),
        });
        self.now = (self.now + 1).min(self.all.len());
    }

    /// Record the answer to the attempt added last.
    fn answered(&mut self, outcome: DeliveryAttemptOutcome, error: Option<&str>, calls: u32) {
        if let Some(attempt) = self.all.last_mut() {
            attempt.outcome = outcome;
            attempt.error = error.map(shortened);
            attempt.calls = calls;
        }
    }

    fn made_now(&self) -> &[DeliveryAttempt] {
        &self.all[self.all.len() - self.now..]
    }

    /// What every provider asked now answered, for a person.
    fn summary(&self) -> String {
        self.made_now()
            .iter()
            .map(|attempt| {
                let error = attempt.error.as_deref().unwrap_or("no reason given");
                format!("{}: {error}", attempt.provider_name)
            })
            .chain(self.fallbacks_unread.then(|| {
                "Fallback providers: not asked, because Temps could not read them".to_string()
            }))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn to_json(&self) -> Result<serde_json::Value, EmailError> {
        Ok(serde_json::to_value(&self.all)?)
    }
}

fn shortened(error: &str) -> String {
    match error.char_indices().nth(MAX_ERROR_CHARS) {
        Some((end, _)) => format!("{}…", &error[..end]),
        None => error.to_string(),
    }
}

/// Whether `error`, from a provider's `send`, proves the email was not sent.
/// An error not known to prove it does not.
fn surely_not_sent(error: &EmailError) -> bool {
    match error {
        EmailError::SendFailed {
            may_have_accepted, ..
        } => !may_have_accepted,
        // The message could not be built, so nothing was sent.
        EmailError::AwsSes(_) | EmailError::Smtp(_) => true,
        _ => false,
    }
}

/// `error` without the words of the provider, for an email whose history keeps
/// no recipient: an answer can name the address it refuses.
fn without_its_words(error: &EmailError, provider_type: &str) -> EmailError {
    let may_have_accepted = !surely_not_sent(error);
    let retryable = matches!(
        error,
        EmailError::SendFailed {
            retryable: true,
            ..
        }
    );
    let message = if may_have_accepted {
        UNCLEAR_WITHHELD
    } else if retryable {
        "it refused the email for now, for example because too many were sent. What it answered \
         is not kept, because it can name the recipient"
    } else {
        "it refused the email. What it answered is not kept, because it can name the recipient"
    };
    EmailError::SendFailed {
        provider: provider_type.to_string(),
        retryable,
        may_have_accepted,
        message: message.to_string(),
    }
}

const UNCLEAR_WITHHELD: &str = "the provider may have sent the email. What it answered is not \
                                kept, because it can name the recipient";

/// One provider of a domain, and how to send through it or why not.
struct Route {
    provider_id: i32,
    name: String,
    provider_type: String,
    via: Result<Box<dyn EmailProvider>, Option<String>>,
}

/// What another process could hold of an email while it is being sent, renewed
/// before every provider call.
pub(super) enum Hold<'a> {
    /// A first send without a project: nobody else can send it.
    Nobody,
    Resend(&'a ResendAttempt),
    /// The fence of a project email once it was claimed.
    Project(Option<chrono::DateTime<Utc>>),
}

/// What came of trying the providers.
pub(super) enum Delivery {
    /// No provider could be asked: why, and the attempts to keep.
    NotAsked {
        reason: Option<String>,
        attempts: Option<serde_json::Value>,
    },
    Answered(Answered),
    /// Another attempt owns the email now; its state.
    TakenOver(SendEmailResponse),
}

/// The outcome of an email at least one provider was asked to send.
pub(super) struct Answered {
    pub outcome: ProviderDeliveryOutcome,
    pub record: DeliveryRecord,
}

/// What is kept with the email about how it was sent.
#[derive(Debug, Clone, Default)]
pub(super) struct DeliveryRecord {
    /// The provider asked last.
    pub provider_id: Option<i32>,
    pub attempt_count: Option<i32>,
    pub attempts: Option<serde_json::Value>,
}

impl DeliveryRecord {
    pub(super) fn apply(self, email: &mut emails::ActiveModel) {
        email.provider_id = Set(self.provider_id);
        email.attempt_count = Set(self.attempt_count);
        if let Some(attempts) = self.attempts {
            email.delivery_attempts = Set(Some(attempts));
        }
    }
}

impl EmailService {
    /// Hand `request` to the providers of `domain` until one accepts it or may
    /// have. Each fallback is read right before it is asked, so one that was
    /// removed, switched off or given other credentials meanwhile is not used
    /// as it was.
    pub(super) async fn deliver(
        &self,
        email: &emails::Model,
        domain: &email_domains::Model,
        request: &ProviderSendRequest,
        hold: &mut Hold<'_>,
        history: History,
    ) -> Result<Delivery, EmailError> {
        let began = Instant::now();
        let mut attempts = Attempts::of(email);
        // One that may have sent it is the only one that may send it again.
        let bound_to = attempts.may_have_sent();
        let mut first = Some(match bound_to.filter(|id| *id != domain.provider_id) {
            Some(provider_id) => self
                .next_fallback(domain, |id| id == provider_id)
                .await?
                .unwrap_or_else(|| attempts.gone(provider_id)),
            None => self.primary_route(domain).await,
        });
        let mut had_a_turn = Vec::new();

        let mut refusal: Option<(EmailError, i32)> = None;
        let mut calls = 0;
        loop {
            let route = match first.take() {
                Some(route) => route,
                None if bound_to.is_some() => break,
                None => match self
                    .next_fallback(domain, |id| !had_a_turn.contains(&id))
                    .await
                {
                    Ok(Some(route)) => route,
                    Ok(None) => break,
                    // Nobody was asked yet, so it fails as if nothing happened.
                    Err(error) if refusal.is_none() => return Err(error),
                    Err(error) => {
                        error!(email_id = %email.id, domain_id = domain.id, %error, "Failed to read the fallback providers of an email domain");
                        attempts.fallbacks_unread = true;
                        break;
                    }
                },
            };
            had_a_turn.push(route.provider_id);
            let provider = match &route.via {
                Ok(provider) => provider.as_ref(),
                Err(reason) => {
                    attempts.add(&route, DeliveryAttemptOutcome::Skipped, reason.as_deref());
                    continue;
                }
            };
            if refusal.is_some() && began.elapsed() >= FAILOVER_WINDOW {
                attempts.add(
                    &route,
                    DeliveryAttemptOutcome::Skipped,
                    Some("Not asked: the providers before it took too long to answer"),
                );
                continue;
            }
            attempts.add(&route, DeliveryAttemptOutcome::Started, None);
            match self.take_hold(email, hold, attempts.to_json()?).await {
                Ok(None) => {}
                Ok(Some(taken_over)) => return Ok(Delivery::TakenOver(taken_over)),
                // Nobody was asked yet, so it fails as if nothing happened.
                Err(error) if refusal.is_none() => return Err(error),
                Err(error) => {
                    error!(email_id = %email.id, provider_id = route.provider_id, %error, "Failed to start sending through a fallback email provider");
                    attempts.answered(
                        DeliveryAttemptOutcome::Skipped,
                        Some("Not asked: Temps could not record the attempt"),
                        0,
                    );
                    break;
                }
            }

            let (outcome, made) = send_with_retry(provider, request).await;
            calls += made;
            let outcome = match (history, outcome) {
                (History::Withheld, ProviderDeliveryOutcome::Rejected(error)) => {
                    ProviderDeliveryOutcome::Rejected(without_its_words(
                        &error,
                        &route.provider_type,
                    ))
                }
                (History::Withheld, ProviderDeliveryOutcome::Unknown(_)) => {
                    ProviderDeliveryOutcome::Unknown(UNCLEAR_WITHHELD.to_string())
                }
                (_, outcome) => outcome,
            };
            let record = |attempts: &Attempts| -> Result<DeliveryRecord, EmailError> {
                Ok(DeliveryRecord {
                    provider_id: Some(route.provider_id),
                    attempt_count: i32::try_from(calls).ok(),
                    attempts: Some(attempts.to_json()?),
                })
            };
            match outcome {
                ProviderDeliveryOutcome::Accepted(_) => {
                    attempts.answered(DeliveryAttemptOutcome::Accepted, None, made);
                    if route.provider_id != domain.provider_id {
                        warn!(
                            email_id = %email.id,
                            domain = %domain.domain,
                            provider_id = route.provider_id,
                            primary_provider_id = domain.provider_id,
                            "A fallback provider sent an email"
                        );
                    }
                    let record = record(&attempts)?;
                    return Ok(Delivery::Answered(Answered { outcome, record }));
                }
                ProviderDeliveryOutcome::Unknown(ref reason) => {
                    attempts.answered(DeliveryAttemptOutcome::Unclear, Some(reason), made);
                    let record = record(&attempts)?;
                    return Ok(Delivery::Answered(Answered { outcome, record }));
                }
                ProviderDeliveryOutcome::Rejected(error) => {
                    let not_sent = surely_not_sent(&error);
                    let answer = if not_sent {
                        DeliveryAttemptOutcome::Refused
                    } else {
                        DeliveryAttemptOutcome::Unclear
                    };
                    attempts.answered(answer, Some(&error.to_string()), made);
                    refusal = Some((error, route.provider_id));
                    if !not_sent {
                        break;
                    }
                }
            }
        }

        let several = attempts.made_now().len() > 1 || attempts.fallbacks_unread;
        let Some((error, provider_id)) = refusal else {
            let reason = match attempts.made_now() {
                [only] => only.error.clone(),
                _ => Some(format!(
                    "No email provider could send it. {}",
                    attempts.summary()
                )),
            };
            return Ok(Delivery::NotAsked {
                reason,
                // The reason of a single provider is the email's own error.
                attempts: several.then(|| attempts.to_json()).transpose()?,
            });
        };
        let error = if several {
            EmailError::NoProviderAccepted {
                answers: attempts.summary(),
            }
        } else {
            error
        };
        Ok(Delivery::Answered(Answered {
            outcome: ProviderDeliveryOutcome::Rejected(error),
            record: DeliveryRecord {
                provider_id: Some(provider_id),
                attempt_count: i32::try_from(calls).ok(),
                attempts: Some(attempts.to_json()?),
            },
        }))
    }

    /// Claim the email, or renew the claim, right before a provider is asked,
    /// and record `attempts`. `Some` is the state of an email another attempt
    /// took over.
    async fn take_hold(
        &self,
        email: &emails::Model,
        hold: &mut Hold<'_>,
        attempts: serde_json::Value,
    ) -> Result<Option<SendEmailResponse>, EmailError> {
        match hold {
            Hold::Nobody => Ok(None),
            Hold::Resend(attempt) => {
                let claim = attempt.current();
                let sending = self
                    .begin_resend_delivery(email.id, claim, attempts)
                    .await?;
                attempt.replace(sending);
                Ok(None)
            }
            Hold::Project(fence) => {
                match self
                    .claim_project_email_delivery(email, *fence, attempts)
                    .await?
                {
                    DeliveryClaim::Acquired(token) => {
                        *fence = Some(token);
                        Ok(None)
                    }
                    DeliveryClaim::Return(state) => Ok(Some(state)),
                }
            }
        }
    }

    /// The domain's own provider. Why it cannot send is worded as the error a
    /// captured email shows.
    async fn primary_route(&self, domain: &email_domains::Model) -> Route {
        let unverified = (domain.status != "verified").then(|| {
            format!(
                "Domain '{}' not verified (status: {})",
                domain.domain, domain.status
            )
        });
        let provider = match self.provider_service.get(domain.provider_id).await {
            Ok(provider) => provider,
            Err(error) => {
                info!(
                    domain = %domain.domain,
                    provider_id = domain.provider_id,
                    %error,
                    "The provider of an email domain cannot be read"
                );
                return Route {
                    provider_id: domain.provider_id,
                    name: format!("Email provider {}", domain.provider_id),
                    provider_type: String::new(),
                    via: Err(unverified),
                };
            }
        };
        self.route(provider, unverified).await
    }

    /// The first fallback provider of `domain` that is `wanted`, as it is now.
    async fn next_fallback(
        &self,
        domain: &email_domains::Model,
        wanted: impl Fn(i32) -> bool,
    ) -> Result<Option<Route>, EmailError> {
        let fallbacks = self.domain_service.fallbacks(domain.id).await?;
        let Some((fallback, provider)) = fallbacks
            .into_iter()
            .find(|(fallback, _)| wanted(fallback.provider_id))
        else {
            return Ok(None);
        };
        let unverified = (fallback.status != "verified").then(|| {
            format!(
                "Domain '{}' not verified at this provider (status: {})",
                domain.domain, fallback.status
            )
        });
        Ok(Some(self.route(provider, unverified).await))
    }

    async fn route(&self, provider: email_providers::Model, unverified: Option<String>) -> Route {
        let via = if let Some(reason) = unverified {
            Err(Some(reason))
        } else if !provider.is_active {
            // An inactive provider must never be used for delivery.
            Err(Some(format!("Email provider {} is inactive", provider.id)))
        } else {
            self.provider_service
                .create_provider_instance(&provider)
                .await
                .map_err(|error| Some(format!("Provider unavailable: {error}")))
        };
        Route {
            provider_id: provider.id,
            name: provider.name,
            provider_type: provider.provider_type,
            via,
        }
    }
}

#[cfg(test)]
mod tests;
