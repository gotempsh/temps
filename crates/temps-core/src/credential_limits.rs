// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Extension point for server-wide limits on API keys and project tokens
//! somebody made.
//!
//! This server sets no such limit itself: a credential may live as long as
//! its maker asks, and one nobody used for 90 days is pointed out in the
//! lists ([`CredentialLimits::default`]). An optional plugin (for example one
//! implementing server-wide credential limits) registers a
//! [`CredentialLimitsProvider`] through the service registry, and the
//! services that make, extend and rotate credentials then apply whatever it
//! returns. They ask it in the same operation, so a limit applies to the next
//! credential the moment the provider reports it.
//!
//! [`CredentialLimitsSlot`] exists because `register_services` runs in
//! plugin-registration order: the services are built, with their provider,
//! before a later plugin can register one. Startup registers the slot first,
//! the services hold it as their provider, and once every plugin has
//! registered, the plugin that owns the API key routes moves an optional
//! `get_service::<dyn CredentialLimitsProvider>()` into it (never
//! `require_service`: a binary without such a plugin keeps the defaults).
//! Same two-phase handoff as [`RetentionResolverSlot`](crate::RetentionResolverSlot).
//!
//! **A provider that cannot answer refuses the operation.** Reading its error
//! as "no limit" would issue a credential the limits forbid, so creating,
//! extending and rotating fail until it answers again. Existing credentials
//! are never cut off by a limit: one outside it is pointed out, and keeps
//! working until somebody changes it.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The most days either day count of [`CredentialLimits`] is meant to take:
/// ten years.
pub const CREDENTIAL_LIMIT_MAX_DAYS: u32 = 3650;

/// Days without use after which a credential is pointed out, unless a
/// provider says otherwise.
pub const DEFAULT_UNUSED_WARNING_DAYS: u32 = 90;

/// The life a rotated secret gets when an expiry is required, the credential
/// had none, and no longest lifetime says how long: what an API key gets
/// when it is created without one (ADR-137), so that rotating a key that
/// never expired does not hand out a longer life than making a new one.
pub const ROTATED_WITHOUT_EXPIRY_DAYS: u32 = 90;

/// How far past the limit a requested expiry may fall: the client computes
/// "90 days from now" with its own clock.
const CLOCK_TOLERANCE_MINUTES: i64 = 10;

/// The limits in force for API keys and project tokens somebody made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CredentialLimits {
    /// The most days a credential may live, counted from its creation.
    /// `null` for no limit. Implies `require_expiry`.
    #[schema(minimum = 1, maximum = 3650)]
    pub max_lifetime_days: Option<u32>,
    /// A credential that would never expire is refused.
    pub require_expiry: bool,
    /// Credentials not used for this many days are pointed out. `null` to
    /// not point any out. It stops nothing.
    #[schema(minimum = 1, maximum = 3650)]
    pub unused_warning_days: Option<u32>,
}

impl Default for CredentialLimits {
    fn default() -> Self {
        Self {
            max_lifetime_days: None,
            require_expiry: false,
            unused_warning_days: Some(DEFAULT_UNUSED_WARNING_DAYS),
        }
    }
}

impl CredentialLimits {
    /// Whether a credential without an expiry is refused.
    pub fn expiry_required(&self) -> bool {
        self.require_expiry || self.max_lifetime_days.is_some()
    }

    /// The latest expiry of a credential created at `created_at`, `None`
    /// without a limit. A count too large for the calendar reads as the end
    /// of it, which limits nothing.
    pub fn latest_expiry(&self, created_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.max_lifetime_days.map(|days| {
            created_at
                .checked_add_signed(Duration::days(i64::from(days)))
                .unwrap_or(DateTime::<Utc>::MAX_UTC)
        })
    }

    /// A live credential expiring after this is outside the limits at `now`.
    pub fn latest_reported_expiry(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.latest_expiry(now).map(with_clock_tolerance)
    }

    /// The latest allowed expiry when `expires_at` is past it.
    pub fn exceeded_by(
        &self,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        self.latest_expiry(created_at)
            .filter(|latest| expires_at > with_clock_tolerance(*latest))
    }

    /// `expires_at`, or the latest one allowed when that is earlier. For an
    /// expiry the server picks itself.
    pub fn clamp(&self, created_at: DateTime<Utc>, expires_at: DateTime<Utc>) -> DateTime<Utc> {
        self.latest_expiry(created_at)
            .map_or(expires_at, |latest| latest.min(expires_at))
    }

    /// The expiry of a secret rotated at `now` on a credential the limits
    /// cover, which expired at `current`: no later than a credential made
    /// now could. One that never expired gets an expiry when one is required,
    /// the longest lifetime or, without one, [`ROTATED_WITHOUT_EXPIRY_DAYS`]:
    /// rotation is not refused, and the old secret stops working either way.
    pub fn rotated_expiry(
        &self,
        now: DateTime<Utc>,
        current: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        match current {
            Some(expires_at) => Some(self.clamp(now, expires_at)),
            None if self.expiry_required() => {
                Some(self.latest_expiry(now).unwrap_or_else(|| {
                    now + Duration::days(i64::from(ROTATED_WITHOUT_EXPIRY_DAYS))
                }))
            }
            None => None,
        }
    }

    /// Whether a live credential is outside the limits at `now`: it never
    /// expires although it has to, or it still has longer to live than one
    /// made now could.
    pub fn is_exceeded_at(&self, expires_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        match expires_at {
            None => self.expiry_required(),
            Some(expires_at) => self.exceeded_by(now, expires_at).is_some(),
        }
    }

    /// Whether a credential counts as unused at `now`. `since` is the last
    /// use of its secret or, for one never used, when that secret was made:
    /// the last rotation, else the creation. Not the last edit, or renaming
    /// a key nobody uses would hide it for another warning period.
    pub fn is_unused_at(&self, since: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        self.unused_since(now).is_some_and(|cutoff| since < cutoff)
    }

    /// Credentials not used since then are pointed out.
    pub fn unused_since(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.unused_warning_days.map(|days| {
            now.checked_sub_signed(Duration::days(i64::from(days)))
                .unwrap_or(DateTime::<Utc>::MIN_UTC)
        })
    }
}

fn with_clock_tolerance(latest: DateTime<Utc>) -> DateTime<Utc> {
    latest
        .checked_add_signed(Duration::minutes(CLOCK_TOLERANCE_MINUTES))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// A [`CredentialLimitsProvider`] could not say which limits are in force.
/// `reason` is the provider's own account of why, shown as it is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the limits for API keys and project tokens could not be read ({reason}), so no \
     credential is created, extended or rotated until they can"
)]
pub struct CredentialLimitsError {
    pub reason: String,
}

impl CredentialLimitsError {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

/// Says which limits are in force for credentials somebody makes.
///
/// This server never implements it beyond [`CredentialLimitsSlot`], which
/// answers with [`CredentialLimits::default`] until a plugin's provider is
/// moved into it. See the module-level note.
#[async_trait]
pub trait CredentialLimitsProvider: Send + Sync {
    /// The limits in force now. Called once per operation that makes,
    /// extends, rotates or lists credentials, so an implementation may read
    /// its store each time. An error refuses the operation: a provider that
    /// cannot answer must never read as "no limit".
    async fn limits(&self) -> Result<CredentialLimits, CredentialLimitsError>;
}

/// Deferred-registration handle for a [`CredentialLimitsProvider`].
///
/// It is itself the provider the credential services hold. Empty, it answers
/// with [`CredentialLimits::default`]; after [`Self::set`], with whatever the
/// provider a plugin registered returns.
///
/// **Write-once:** only the first [`Self::set`] takes effect, so a second
/// plugin cannot replace limits that are already in force.
#[derive(Default)]
pub struct CredentialLimitsSlot {
    provider: OnceLock<Arc<dyn CredentialLimitsProvider>>,
}

impl CredentialLimitsSlot {
    /// A slot no provider has claimed: the defaults apply.
    pub fn new() -> Self {
        Self::default()
    }

    /// A slot that answers with `provider` from the start. For a process
    /// without the plugin lifecycle, and for tests.
    pub fn with_provider(provider: Arc<dyn CredentialLimitsProvider>) -> Self {
        let slot = Self::new();
        slot.set(provider);
        slot
    }

    /// Move a plugin's provider in, once. Returns `false`, and changes
    /// nothing, when one is already there.
    pub fn set(&self, provider: Arc<dyn CredentialLimitsProvider>) -> bool {
        self.provider.set(provider).is_ok()
    }

    /// Whether a provider was moved in.
    pub fn is_claimed(&self) -> bool {
        self.provider.get().is_some()
    }
}

#[async_trait]
impl CredentialLimitsProvider for CredentialLimitsSlot {
    async fn limits(&self) -> Result<CredentialLimits, CredentialLimitsError> {
        match self.provider.get() {
            Some(provider) => provider.limits().await,
            None => Ok(CredentialLimits::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capped(days: u32) -> CredentialLimits {
        CredentialLimits {
            max_lifetime_days: Some(days),
            ..CredentialLimits::default()
        }
    }

    struct Fixed(Result<CredentialLimits, CredentialLimitsError>);

    #[async_trait]
    impl CredentialLimitsProvider for Fixed {
        async fn limits(&self) -> Result<CredentialLimits, CredentialLimitsError> {
            self.0.clone()
        }
    }

    #[test]
    fn the_schema_states_the_days_a_limit_takes() {
        let schema =
            serde_json::to_value(<CredentialLimits as utoipa::PartialSchema>::schema()).unwrap();
        for field in ["max_lifetime_days", "unused_warning_days"] {
            let days = &schema["properties"][field];
            assert_eq!(days["minimum"].as_f64(), Some(1.0), "{field}: {days}");
            assert_eq!(
                days["maximum"].as_f64(),
                Some(f64::from(CREDENTIAL_LIMIT_MAX_DAYS)),
                "{field}: {days}"
            );
        }
    }

    #[test]
    fn the_defaults_limit_nothing_and_point_out_ninety_unused_days() {
        let limits = CredentialLimits::default();
        let now = Utc::now();
        assert!(!limits.expiry_required());
        assert_eq!(limits.latest_expiry(now), None);
        assert!(!limits.is_exceeded_at(None, now));
        assert!(!limits.is_exceeded_at(Some(now + Duration::days(9000)), now));
        assert_eq!(limits.unused_warning_days, Some(90));
    }

    #[test]
    fn a_maximum_also_requires_an_expiry() {
        let now = Utc::now();
        assert!(capped(30).expiry_required());
        assert!(capped(30).is_exceeded_at(None, now));
        assert!(!capped(30).is_exceeded_at(Some(now + Duration::days(30)), now));
        assert!(capped(30).is_exceeded_at(Some(now + Duration::days(31)), now));
        let required = CredentialLimits {
            require_expiry: true,
            ..CredentialLimits::default()
        };
        assert!(required.is_exceeded_at(None, now));
        assert!(!required.is_exceeded_at(Some(now + Duration::days(9000)), now));
    }

    #[test]
    fn a_rotated_secret_expires_when_an_expiry_is_required() {
        let now = Utc::now();
        let required = CredentialLimits {
            require_expiry: true,
            ..CredentialLimits::default()
        };
        // No longest lifetime says how long, so it gets what a new key does.
        assert_eq!(
            required.rotated_expiry(now, None),
            Some(now + Duration::days(i64::from(ROTATED_WITHOUT_EXPIRY_DAYS)))
        );
        // An expiry it already has is kept, however far away.
        let far = now + Duration::days(9000);
        assert_eq!(required.rotated_expiry(now, Some(far)), Some(far));
        // A longest lifetime bounds both.
        let latest = now + Duration::days(30);
        assert_eq!(capped(30).rotated_expiry(now, None), Some(latest));
        assert_eq!(capped(30).rotated_expiry(now, Some(far)), Some(latest));
        let sooner = now + Duration::days(3);
        assert_eq!(capped(30).rotated_expiry(now, Some(sooner)), Some(sooner));
        // Without a limit nothing changes.
        let open = CredentialLimits::default();
        assert_eq!(open.rotated_expiry(now, None), None);
        assert_eq!(open.rotated_expiry(now, Some(far)), Some(far));
    }

    #[test]
    fn the_limit_counts_from_creation_and_forgives_a_fast_clock_only() {
        let created = Utc::now() - Duration::days(20);
        let latest = created + Duration::days(30);
        assert_eq!(capped(30).exceeded_by(created, latest), None);
        assert_eq!(
            capped(30).exceeded_by(created, latest + Duration::minutes(5)),
            None
        );
        assert_eq!(
            capped(30).exceeded_by(created, latest + Duration::hours(1)),
            Some(latest)
        );
        assert_eq!(
            capped(30).clamp(created, latest + Duration::days(1)),
            latest
        );
        let earlier = created + Duration::days(3);
        assert_eq!(capped(30).clamp(created, earlier), earlier);
    }

    #[test]
    fn unused_counts_whole_days_and_none_switches_it_off() {
        let now = Utc::now();
        let limits = CredentialLimits::default();
        assert!(limits.is_unused_at(now - Duration::days(91), now));
        assert!(!limits.is_unused_at(now - Duration::days(89), now));
        let off = CredentialLimits {
            unused_warning_days: None,
            ..CredentialLimits::default()
        };
        assert!(!off.is_unused_at(now - Duration::days(3000), now));
    }

    /// A provider is not this crate's code. A day count no calendar holds
    /// must not panic the request that applies it.
    #[test]
    fn a_day_count_past_the_calendar_limits_nothing_instead_of_panicking() {
        let now = Utc::now();
        let absurd = CredentialLimits {
            max_lifetime_days: Some(u32::MAX),
            require_expiry: false,
            unused_warning_days: Some(u32::MAX),
        };
        let far = now + Duration::days(9000);
        assert_eq!(absurd.exceeded_by(now, far), None);
        assert_eq!(absurd.clamp(now, far), far);
        assert!(!absurd.is_exceeded_at(Some(far), now));
        assert!(!absurd.is_unused_at(now - Duration::days(9000), now));
        assert_eq!(
            absurd.latest_reported_expiry(now),
            Some(DateTime::<Utc>::MAX_UTC)
        );
    }

    #[tokio::test]
    async fn a_slot_nobody_claimed_answers_with_the_defaults() {
        let slot = CredentialLimitsSlot::new();
        assert!(!slot.is_claimed());
        assert_eq!(slot.limits().await, Ok(CredentialLimits::default()));
    }

    #[tokio::test]
    async fn a_claimed_slot_answers_with_its_provider() {
        let slot = CredentialLimitsSlot::new();
        assert!(slot.set(Arc::new(Fixed(Ok(capped(30))))));
        assert!(slot.is_claimed());
        assert_eq!(slot.limits().await, Ok(capped(30)));
    }

    #[tokio::test]
    async fn a_second_provider_does_not_replace_the_first() {
        let slot = CredentialLimitsSlot::with_provider(Arc::new(Fixed(Ok(capped(30)))));
        assert!(!slot.set(Arc::new(Fixed(Ok(CredentialLimits::default())))));
        assert_eq!(slot.limits().await, Ok(capped(30)));
    }

    #[tokio::test]
    async fn a_provider_that_cannot_answer_is_an_error_not_the_defaults() {
        let slot = CredentialLimitsSlot::with_provider(Arc::new(Fixed(Err(
            CredentialLimitsError::new("the store is down"),
        ))));
        let error = slot.limits().await.unwrap_err();
        assert!(error.to_string().contains("the store is down"), "{error}");
    }
}
