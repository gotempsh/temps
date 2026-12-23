// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long an API key or a project token made by hand may live.
//!
//! Stored as `credential_policy` in the settings document. The services that
//! make and extend credentials read it from the database in the same
//! operation ([`CredentialPolicy::load`]), not from the settings cache, so a
//! limit applies to the next key everywhere the moment it is saved, also in
//! the commands that open the database themselves.
//!
//! No limit is set until an administrator sets one, and setting one changes
//! no existing credential: those outside it are reported.

use chrono::{DateTime, Duration, Utc};
use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, QuerySelect, Set, TransactionTrait};
use serde::{Deserialize, Serialize};
use temps_entities::settings;
use utoipa::ToSchema;

use crate::AppSettings;

/// The key of [`CredentialPolicy`] in the settings document.
pub const CREDENTIAL_POLICY_KEY: &str = "credential_policy";

/// The most days any of the policy's fields takes: ten years.
pub const CREDENTIAL_POLICY_MAX_DAYS: u32 = 3650;

/// Days without use after which a credential is pointed out, unless changed.
pub const DEFAULT_UNUSED_WARNING_DAYS: u32 = 90;

/// The life a rotated secret gets when an expiry is required, the credential
/// had none, and no longest lifetime says how long: what an API key gets
/// when it is created without one.
pub const ROTATED_WITHOUT_EXPIRY_DAYS: u32 = 365;

/// How far past the limit a requested expiry may fall: the client computes
/// "90 days from now" with its own clock.
const CLOCK_TOLERANCE_MINUTES: i64 = 10;

/// Server-wide limits for API keys and project tokens made by hand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct CredentialPolicy {
    /// The most days a credential may live, counted from its creation.
    /// `null` for no limit. Implies `require_expiry`.
    #[schema(minimum = 1, maximum = 3650)]
    pub max_lifetime_days: Option<u32>,
    /// Refuse a credential that would never expire.
    pub require_expiry: bool,
    /// Point out credentials that were not used for this many days. `null`
    /// to not point any out. It stops nothing.
    #[schema(minimum = 1, maximum = 3650)]
    pub unused_warning_days: Option<u32>,
}

impl Default for CredentialPolicy {
    fn default() -> Self {
        Self {
            max_lifetime_days: None,
            require_expiry: false,
            unused_warning_days: Some(DEFAULT_UNUSED_WARNING_DAYS),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialPolicyError {
    #[error("Database error while accessing the credential policy: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("{field} is {value}; use 1 to {CREDENTIAL_POLICY_MAX_DAYS} days, or null for none")]
    DaysOutOfRange { field: &'static str, value: u32 },

    /// Written around the API. Reading it as "no limit" would drop a limit an
    /// administrator set, so nothing is issued until it is saved again.
    #[error(
        "the stored credential policy cannot be read ({reason}); save it again in the API key \
         settings, or with `temps apikeys policy set` naming all three limits"
    )]
    Malformed { reason: String },

    /// Other limits were stored after the caller read the ones it changed.
    /// Writing would put back what someone else just replaced.
    #[error(
        "the credential policy changed since it was read: it is now ({stored}), not \
         ({expected}); read it again and repeat the change"
    )]
    Changed {
        expected: Box<CredentialPolicy>,
        stored: Box<CredentialPolicy>,
    },
}

impl std::fmt::Display for CredentialPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let days = |days: Option<u32>| days.map_or_else(|| "none".to_string(), |d| d.to_string());
        write!(
            f,
            "max_lifetime_days {}, require_expiry {}, unused_warning_days {}",
            days(self.max_lifetime_days),
            self.require_expiry,
            days(self.unused_warning_days)
        )
    }
}

impl CredentialPolicy {
    /// Check what an administrator sent.
    pub fn validated(self) -> Result<Self, CredentialPolicyError> {
        for (field, value) in [
            ("max_lifetime_days", self.max_lifetime_days),
            ("unused_warning_days", self.unused_warning_days),
        ] {
            if let Some(value) = value {
                if value == 0 || value > CREDENTIAL_POLICY_MAX_DAYS {
                    return Err(CredentialPolicyError::DaysOutOfRange { field, value });
                }
            }
        }
        Ok(self)
    }

    /// The policy in a stored settings document; the default when there is
    /// none.
    pub fn from_document(document: &serde_json::Value) -> Result<Self, CredentialPolicyError> {
        match document.get(CREDENTIAL_POLICY_KEY) {
            None | Some(serde_json::Value::Null) => Ok(Self::default()),
            Some(section) => serde_json::from_value(section.clone()).map_err(|error| {
                CredentialPolicyError::Malformed {
                    reason: error.to_string(),
                }
            }),
        }
    }

    /// The policy as stored now.
    pub async fn load<C: ConnectionTrait>(db: &C) -> Result<Self, CredentialPolicyError> {
        match settings::Entity::find_by_id(1).one(db).await? {
            Some(row) => Self::from_document(&row.data),
            None => Ok(Self::default()),
        }
    }

    /// Store `self` over whatever is stored, readable or not. See
    /// [`CredentialPolicy::store_replacing`].
    pub async fn store<C: ConnectionTrait + TransactionTrait>(
        self,
        db: &C,
    ) -> Result<(Option<Self>, Self), CredentialPolicyError> {
        self.store_replacing(db, None).await
    }

    /// Store `self`, rewriting only its own key under the row lock. Returns
    /// what was stored before (`None` when that could not be read) and what
    /// is stored now.
    ///
    /// `replaces` is the policy the caller read and worked this one out
    /// from. When the stored one is no longer that, nothing is written:
    /// a change made from an old read would undo the limits someone else
    /// stored in between. `None` replaces whatever is there, which is also
    /// how limits that cannot be read are repaired.
    pub async fn store_replacing<C: ConnectionTrait + TransactionTrait>(
        self,
        db: &C,
        replaces: Option<&Self>,
    ) -> Result<(Option<Self>, Self), CredentialPolicyError> {
        let after = self.validated()?;
        let malformed = |reason: String| CredentialPolicyError::Malformed { reason };
        let value = serde_json::to_value(&after).map_err(|error| malformed(error.to_string()))?;
        let transaction = db.begin().await?;
        let existing = settings::Entity::find_by_id(1)
            .lock_exclusive()
            .one(&transaction)
            .await?;
        let now = Utc::now();
        let mut document = existing
            .as_ref()
            .map(|model| model.data.clone())
            .unwrap_or_else(|| AppSettings::default().to_json());
        let before = match replaces {
            Some(expected) => {
                let stored = Self::from_document(&document)?;
                if stored != *expected {
                    return Err(CredentialPolicyError::Changed {
                        expected: Box::new(expected.clone()),
                        stored: Box::new(stored),
                    });
                }
                Some(stored)
            }
            None => Self::from_document(&document).ok(),
        };
        document
            .as_object_mut()
            .ok_or_else(|| malformed("the settings row is not a JSON object".to_string()))?
            .insert(CREDENTIAL_POLICY_KEY.to_string(), value);
        if let Some(model) = existing {
            let mut active: settings::ActiveModel = model.into();
            active.data = Set(document);
            active.updated_at = Set(now);
            active.update(&transaction).await?;
        } else {
            settings::ActiveModel {
                id: Set(1),
                data: Set(document),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(&transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok((before, after))
    }

    /// Whether a credential without an expiry is refused.
    pub fn expiry_required(&self) -> bool {
        self.require_expiry || self.max_lifetime_days.is_some()
    }

    /// The latest expiry of a credential created at `created_at`, `None`
    /// without a limit.
    pub fn latest_expiry(&self, created_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.max_lifetime_days
            .map(|days| created_at + Duration::days(i64::from(days)))
    }

    /// A live credential expiring after this is outside the policy at `now`.
    pub fn latest_reported_expiry(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.latest_expiry(now)
            .map(|latest| latest + Duration::minutes(CLOCK_TOLERANCE_MINUTES))
    }

    /// The latest allowed expiry when `expires_at` is past it.
    pub fn exceeded_by(
        &self,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        self.latest_expiry(created_at)
            .filter(|latest| expires_at > *latest + Duration::minutes(CLOCK_TOLERANCE_MINUTES))
    }

    /// `expires_at`, or the latest one allowed when that is earlier. For an
    /// expiry Temps picks itself.
    pub fn clamp(&self, created_at: DateTime<Utc>, expires_at: DateTime<Utc>) -> DateTime<Utc> {
        self.latest_expiry(created_at)
            .map_or(expires_at, |latest| latest.min(expires_at))
    }

    /// The expiry of a secret rotated at `now` on a credential the policy
    /// covers, which expired at `current`: no later than a credential made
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

    /// Whether a live credential is outside the policy at `now`: it never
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
        self.unused_warning_days
            .map(|days| now - Duration::days(i64::from(days)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use serde_json::json;

    fn capped(days: u32) -> CredentialPolicy {
        CredentialPolicy {
            max_lifetime_days: Some(days),
            ..CredentialPolicy::default()
        }
    }

    #[test]
    fn the_schema_states_the_days_the_server_accepts() {
        let schema =
            serde_json::to_value(<CredentialPolicy as utoipa::PartialSchema>::schema()).unwrap();
        for field in ["max_lifetime_days", "unused_warning_days"] {
            let days = &schema["properties"][field];
            assert_eq!(days["minimum"].as_f64(), Some(1.0), "{field}: {days}");
            assert_eq!(
                days["maximum"].as_f64(),
                Some(f64::from(CREDENTIAL_POLICY_MAX_DAYS)),
                "{field}: {days}"
            );
        }
    }

    fn row(data: serde_json::Value) -> settings::Model {
        settings::Model {
            id: 1,
            data,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn an_installation_without_the_policy_limits_nothing() {
        let policy = CredentialPolicy::from_document(&json!({})).unwrap();
        let now = Utc::now();
        assert!(!policy.expiry_required());
        assert_eq!(policy.latest_expiry(now), None);
        assert!(!policy.is_exceeded_at(None, now));
        assert!(!policy.is_exceeded_at(Some(now + Duration::days(9000)), now));
        assert_eq!(policy.unused_warning_days, Some(90));
        assert_eq!(
            crate::AppSettings::from_json(json!({})).credential_policy,
            policy
        );
    }

    #[test]
    fn a_maximum_also_requires_an_expiry() {
        let now = Utc::now();
        assert!(capped(30).expiry_required());
        assert!(capped(30).is_exceeded_at(None, now));
        assert!(!capped(30).is_exceeded_at(Some(now + Duration::days(30)), now));
        assert!(capped(30).is_exceeded_at(Some(now + Duration::days(31)), now));
        let required = CredentialPolicy {
            require_expiry: true,
            ..CredentialPolicy::default()
        };
        assert!(required.is_exceeded_at(None, now));
        assert!(!required.is_exceeded_at(Some(now + Duration::days(9000)), now));
    }

    #[test]
    fn a_rotated_secret_expires_when_an_expiry_is_required() {
        let now = Utc::now();
        let required = CredentialPolicy {
            require_expiry: true,
            ..CredentialPolicy::default()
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
        let open = CredentialPolicy::default();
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
    fn unused_counts_whole_days_and_null_switches_it_off() {
        let now = Utc::now();
        let policy = CredentialPolicy::default();
        assert!(policy.is_unused_at(now - Duration::days(91), now));
        assert!(!policy.is_unused_at(now - Duration::days(89), now));
        let off = CredentialPolicy::from_document(
            &json!({"credential_policy": {"unused_warning_days": null}}),
        )
        .unwrap();
        assert!(!off.is_unused_at(now - Duration::days(3000), now));
    }

    #[test]
    fn zero_and_absurd_day_counts_are_refused_by_name() {
        for value in [0, CREDENTIAL_POLICY_MAX_DAYS + 1] {
            let error = capped(value).validated().unwrap_err();
            assert!(error.to_string().contains("max_lifetime_days"), "{error}");
            let error = CredentialPolicy {
                unused_warning_days: Some(value),
                ..CredentialPolicy::default()
            }
            .validated()
            .unwrap_err();
            assert!(error.to_string().contains("unused_warning_days"), "{error}");
        }
        assert!(capped(CREDENTIAL_POLICY_MAX_DAYS).validated().is_ok());
    }

    #[tokio::test]
    async fn a_policy_that_does_not_parse_is_an_error_not_no_limit() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row(
                json!({"credential_policy": {"max_lifetime_days": "ninety"}}),
            )]])
            .into_connection();
        let error = CredentialPolicy::load(&db).await.unwrap_err();
        assert!(
            matches!(error, CredentialPolicyError::Malformed { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_failed_read_is_an_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
            .into_connection();
        assert!(matches!(
            CredentialPolicy::load(&db).await,
            Err(CredentialPolicyError::Database(_))
        ));
    }

    #[tokio::test]
    async fn storing_it_rewrites_only_its_own_key() {
        let stored = row(json!({"external_url": "https://kept.example.com", "unknown": [1]}));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored.clone()], vec![stored]])
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();
        let (before, after) = capped(90).store(&db).await.unwrap();
        assert_eq!(before, Some(CredentialPolicy::default()));
        assert_eq!(after, capped(90));
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("kept.example.com"), "{log}");
        assert!(log.contains("unknown"), "{log}");
        assert!(log.contains("max_lifetime_days"), "{log}");
        assert!(log.contains("FOR UPDATE"), "{log}");
    }

    #[tokio::test]
    async fn a_change_made_from_an_old_read_is_not_written() {
        // Another administrator stored 30 days after this caller read "no
        // limit" and changed only the warning.
        let stored = row(json!({"credential_policy": capped(30)}));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored]])
            .into_connection();
        let read = CredentialPolicy::default();
        let change = CredentialPolicy {
            unused_warning_days: Some(30),
            ..read.clone()
        };

        let error = change.store_replacing(&db, Some(&read)).await.unwrap_err();

        match &error {
            CredentialPolicyError::Changed { expected, stored } => {
                assert_eq!(**expected, read);
                assert_eq!(**stored, capped(30));
            }
            other => panic!("expected Changed, got {other}"),
        }
        assert!(
            error.to_string().contains("max_lifetime_days 30"),
            "{error}"
        );
        let log = format!("{:?}", db.into_transaction_log());
        assert!(log.contains("FOR UPDATE"), "{log}");
        assert!(!log.contains("UPDATE \"settings\""), "{log}");
    }

    #[tokio::test]
    async fn a_change_made_from_the_stored_policy_is_written() {
        let stored = row(json!({"credential_policy": capped(30)}));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored.clone()], vec![stored]])
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let (before, after) = capped(90)
            .store_replacing(&db, Some(&capped(30)))
            .await
            .unwrap();

        assert_eq!(before, Some(capped(30)));
        assert_eq!(after, capped(90));
    }

    #[tokio::test]
    async fn a_change_that_names_a_read_does_not_replace_an_unreadable_policy() {
        let stored = row(json!({"credential_policy": {"max_lifetime_days": "ninety"}}));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stored]])
            .into_connection();

        let error = capped(90)
            .store_replacing(&db, Some(&CredentialPolicy::default()))
            .await
            .unwrap_err();

        assert!(
            matches!(error, CredentialPolicyError::Malformed { .. }),
            "{error}"
        );
        let log = format!("{:?}", db.into_transaction_log());
        assert!(!log.contains("UPDATE \"settings\""), "{log}");
    }
}
