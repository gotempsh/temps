// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

struct Stalled;

#[async_trait]
impl NotificationProvider for Stalled {
    async fn initialize(&mut self, _db: Arc<DatabaseConnection>) -> Result<()> {
        Ok(())
    }

    async fn send(&self, _notification: &Notification) -> Result<()> {
        std::future::pending().await
    }

    async fn health_check(&self) -> Result<bool> {
        std::future::pending().await
    }
}

fn stalled(provider_id: Option<i32>) -> BoundedProvider {
    BoundedProvider {
        provider_id,
        provider_type: "webhook".to_string(),
        limit: Duration::from_secs(180),
        inner: Box::new(Stalled),
    }
}

/// The clock is paused: it jumps to the limit as soon as nothing else can run.
#[tokio::test(start_paused = true)]
async fn a_provider_that_never_returns_is_given_up() {
    let notification = Notification::new("Alert", "Something broke");
    let provider = stalled(Some(7));

    let sent = provider.send(&notification).await.unwrap_err();
    assert!(
        matches!(
            &sent,
            NotificationError::DeliveryTimeout(DeliveryTimeout {
                provider_id: Some(7),
                may_have_been_delivered: true,
                ..
            })
        ),
        "{sent:?}"
    );
    assert_eq!(
        sent.to_string(),
        "webhook notification provider 7 timed out after 180s while delivering to its \
         destination; the destination may already have accepted the message, so sending it again \
         can deliver it twice"
    );
    assert!(provider.send_test(&notification).await.is_err());
    assert!(
        !provider.health_check().await.unwrap(),
        "a provider that does not answer is unhealthy"
    );

    let unnamed = stalled(None).send(&notification).await.unwrap_err();
    assert!(
        unnamed
            .to_string()
            .starts_with("webhook notification provider timed out after 180s"),
        "{unnamed}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_step_ends_at_its_own_limit_or_at_the_deadline() {
    let second = Duration::from_secs(1);
    let deadline = Deadline::after(second * 10);
    let never = || std::future::pending::<()>();

    assert_eq!(deadline.run(second, async { 5 }).await, Ok(5));
    assert_eq!(
        deadline.run(second * 6, never()).await,
        Err(Elapsed {
            limit: second * 6,
            started: true
        })
    );
    assert_eq!(
        deadline.run(second * 6, never()).await,
        Err(Elapsed {
            limit: second * 10,
            started: true
        }),
        "only four seconds were left"
    );
    assert_eq!(
        deadline.run(second * 6, async { 5 }).await,
        Err(Elapsed {
            limit: second * 10,
            started: false
        }),
        "nothing starts after the deadline"
    );
}

/// A provider's own limits must end a stalled delivery before the one on the
/// whole delivery does, which knows neither the step nor who was served.
#[test]
fn provider_limits_fit_inside_the_limit_on_a_delivery() {
    let http = HttpLimits::default();
    let smtp = crate::smtp::SmtpLimits::default();
    let webhook = RESOLVE_TIMEOUT + Duration::from_secs(crate::services::MAX_WEBHOOK_TIMEOUT_SECS);
    assert!(webhook < DELIVERY_TIMEOUT);
    assert!(RESOLVE_TIMEOUT + http.request < DELIVERY_TIMEOUT);
    assert!(RECIPIENTS_TIMEOUT < DELIVERY_TIMEOUT);
    assert!(ADMIN_LOOKUP_TIMEOUT + smtp.delivery < DELIVERY_TIMEOUT);
    assert!(smtp.address < smtp.open);
    assert!(smtp.open + smtp.message < smtp.delivery);
}
