// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the credential behind a request may do to API keys (ADR-137).
//!
//! A key limited to some networks, or to a lifetime, could shed the limit by
//! acting on keys: clear its own list, extend its own expiry, or issue or
//! rotate a key that has neither. So an API key never gets a key that can do
//! more than itself, on any path that returns a secret or changes a row:
//!
//! - it can narrow a list of allowed networks, never widen or clear one;
//! - it can move an expiry later only up to its own;
//! - a key it issues or rotates is held to its networks and its expiry.
//!
//! A person signed in to the console may widen a list, after the step-up any
//! other sensitive action asks for.

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use temps_core::source_networks::AllowedSources;
use temps_entities::api_keys;

use super::ApiKeyServiceError;

/// Who asks for a change to an API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyCaller {
    /// Whether the caller may change an agent key's expiry or networks.
    pub is_admin: bool,
    pub credential: CallerCredential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerCredential {
    /// A browser session. `widening_confirmed` once its step-up passed.
    Session { widening_confirmed: bool },
    /// The API key with this id: bounded by its own row.
    ApiKey(i32),
    /// Any other machine credential: it cannot confirm a widening.
    Machine,
}

impl KeyCaller {
    /// The caller behind `auth`.
    pub fn from_auth(auth: &temps_authz::AuthContext) -> Self {
        let credential = match (auth.api_key_id(), auth.is_session()) {
            (Some(key_id), _) => CallerCredential::ApiKey(key_id),
            (None, true) => CallerCredential::Session {
                widening_confirmed: false,
            },
            (None, false) => CallerCredential::Machine,
        };
        Self {
            is_admin: auth.is_admin(),
            credential,
        }
    }

    /// A person in a browser session whose step-up verification passed.
    pub fn confirmed_session(is_admin: bool) -> Self {
        Self {
            is_admin,
            credential: CallerCredential::Session {
                widening_confirmed: true,
            },
        }
    }

    /// The same caller after its step-up verification.
    pub(crate) fn with_widening_confirmed(self) -> Self {
        let credential = match self.credential {
            CallerCredential::Session { .. } => CallerCredential::Session {
                widening_confirmed: true,
            },
            other => other,
        };
        Self { credential, ..self }
    }

    pub(crate) fn api_key_id(&self) -> Option<i32> {
        match self.credential {
            CallerCredential::ApiKey(key_id) => Some(key_id),
            CallerCredential::Session { .. } | CallerCredential::Machine => None,
        }
    }

    /// Whether this caller may replace `stored` with `requested`, both in
    /// canonical form, on key `api_key_id`.
    pub(crate) fn check_networks(
        &self,
        api_key_id: i32,
        stored: Option<&[String]>,
        requested: Option<&[String]>,
    ) -> Result<(), ApiKeyServiceError> {
        let widens =
            !AllowedSources::from_stored(stored).covers(&AllowedSources::from_stored(requested));
        if !widens {
            return Ok(());
        }
        match self.credential {
            CallerCredential::Session {
                widening_confirmed: true,
            } => Ok(()),
            CallerCredential::Session {
                widening_confirmed: false,
            } => Err(ApiKeyServiceError::NetworksWideningUnconfirmed { api_key_id }),
            CallerCredential::ApiKey(_) | CallerCredential::Machine => {
                Err(ApiKeyServiceError::NetworksWidenedByMachine { api_key_id })
            }
        }
    }
}

/// The limits of the API key that issues, rotates or extends another key.
#[derive(Debug, Clone)]
pub(crate) struct CallerBounds {
    api_key_id: i32,
    allowed_cidrs: Option<Vec<String>>,
    expires_at: Option<DateTime<Utc>>,
    /// Who issued this key, when not the account it belongs to.
    created_by_user_id: Option<i32>,
}

impl CallerBounds {
    /// The caller's current row, locked until `txn` ends; `None` when no API
    /// key is calling. Without the lock, limiting or revoking the caller
    /// could commit between this read and the issued key's own commit, which
    /// would then keep the limits the caller no longer has.
    ///
    /// Take every other lock the transaction needs on a project, an
    /// environment or a vault first: deleting those locks them before the
    /// keys they own. A transaction that also locks a key it changes uses
    /// [`lock_target_and_caller`] instead.
    pub(crate) async fn lock<C: sea_orm::ConnectionTrait>(
        txn: &C,
        caller_key_id: Option<i32>,
    ) -> Result<Option<Self>, ApiKeyServiceError> {
        let Some(api_key_id) = caller_key_id else {
            return Ok(None);
        };
        let row = api_keys::Entity::find_by_id(api_key_id)
            .lock_shared()
            .one(txn)
            .await?;
        Self::from_row(api_key_id, row.as_ref()).map(Some)
    }

    /// Refuses a caller deleted or revoked since it authenticated: it issues
    /// nothing.
    fn from_row(
        api_key_id: i32,
        row: Option<&api_keys::Model>,
    ) -> Result<Self, ApiKeyServiceError> {
        let key = row.filter(|key| key.is_active).ok_or_else(|| {
            ApiKeyServiceError::Unauthorized(format!("API key {api_key_id} is no longer active"))
        })?;
        Ok(Self {
            api_key_id,
            allowed_cidrs: key.allowed_cidrs.clone(),
            expires_at: key.expires_at,
            created_by_user_id: key.created_by_user_id,
        })
    }

    fn networks_exceeded(&self) -> ApiKeyServiceError {
        ApiKeyServiceError::NetworksExceedCaller {
            caller_key_id: self.api_key_id,
            allowed: self.allowed_cidrs.clone().unwrap_or_default().join(", "),
        }
    }

    /// The networks of a key this one issues. `requested` is `None` when the
    /// request did not mention them, which inherits this key's own, and
    /// `Some(None)` when it asked for no restriction.
    pub(crate) fn networks_for_issued(
        &self,
        requested: Option<Option<Vec<String>>>,
    ) -> Result<Option<Vec<String>>, ApiKeyServiceError> {
        let Some(requested) = requested else {
            return Ok(self.allowed_cidrs.clone());
        };
        let own = AllowedSources::from_stored(self.allowed_cidrs.as_deref());
        if !own.covers(&AllowedSources::from_stored(requested.as_deref())) {
            return Err(self.networks_exceeded());
        }
        Ok(requested)
    }

    /// The networks of a key this one rotates: the part of `stored` this key
    /// may be used from too, since it receives the new secret.
    pub(crate) fn networks_for_rotated(
        &self,
        stored: Option<&[String]>,
    ) -> Result<Option<Vec<String>>, ApiKeyServiceError> {
        let own = AllowedSources::from_stored(self.allowed_cidrs.as_deref());
        let stored_sources = AllowedSources::from_stored(stored);
        if own.covers(&stored_sources) {
            return Ok(stored.map(<[String]>::to_vec));
        }
        match own.intersection(&stored_sources) {
            Some(shared)
                if !shared.is_empty()
                    && shared.len() <= temps_core::source_networks::MAX_ALLOWED_CIDRS =>
            {
                Ok(Some(shared))
            }
            Some(_) | None => Err(self.networks_exceeded()),
        }
    }

    /// Who a key this one issues for `owner_user_id` records as its creator.
    ///
    /// `creator_user_id` is the caller, when they issue it for somebody else.
    /// Whoever issued this key holds its secret and may be the one asking, so
    /// a key made with it records them (ADR-136). When both would have to be
    /// recorded, the key has room for one, and the one left out could approve
    /// what the new key asks for: refused.
    pub(crate) fn creator_of_issued(
        &self,
        owner_user_id: i32,
        creator_user_id: Option<i32>,
    ) -> Result<Option<i32>, ApiKeyServiceError> {
        let Some(creator_user_id) = creator_user_id else {
            return Ok(self.created_by_user_id);
        };
        match self.created_by_user_id {
            Some(key_creator_id)
                if key_creator_id != creator_user_id && key_creator_id != owner_user_id =>
            {
                Err(ApiKeyServiceError::CallingKeyIssuedByAnother {
                    calling_key_id: self.api_key_id,
                    key_creator_id,
                    owner_user_id,
                })
            }
            Some(_) | None => Ok(Some(creator_user_id)),
        }
    }

    /// Who `target` records as its creator once this key has rotated it, and
    /// whoever issued this key may have learned the new secret (ADR-136).
    pub(crate) fn creator_of_rotated(
        &self,
        target: &api_keys::Model,
    ) -> Result<Option<i32>, ApiKeyServiceError> {
        match (self.created_by_user_id, target.created_by_user_id) {
            (Some(caller_creator_id), Some(key_creator_id))
                if caller_creator_id != key_creator_id =>
            {
                Err(ApiKeyServiceError::RotationDropsKeyCreator {
                    api_key_id: target.id,
                    key_creator_id,
                    calling_key_id: self.api_key_id,
                    caller_creator_id,
                })
            }
            (caller_creator_id, key_creator_id) => Ok(caller_creator_id.or(key_creator_id)),
        }
    }

    /// Whether this key still lives after `moment`; one without an expiry
    /// always does.
    pub(crate) fn outlives(&self, moment: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|own| own > moment)
    }

    /// Refuses `requested` when it outlives this key.
    pub(crate) fn check_expiry(&self, requested: DateTime<Utc>) -> Result<(), ApiKeyServiceError> {
        match self.expires_at {
            Some(latest) if requested > latest => Err(ApiKeyServiceError::ExpiryExceedsCaller {
                caller_key_id: self.api_key_id,
                latest,
            }),
            Some(_) | None => Ok(()),
        }
    }

    /// `expiry`, brought forward to this key's own when it is later. A key
    /// without an expiry (`None`) outlives every key that has one.
    pub(crate) fn capped_expiry(&self, expiry: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
        match (expiry, self.expires_at) {
            (Some(expiry), Some(own)) => Some(expiry.min(own)),
            (expiry, own) => expiry.or(own),
        }
    }
}

/// Locks `user_id`'s key `target_id` for a change, and the calling key for its
/// limits, both until `txn` ends. Rows are locked in ascending id order, so
/// two keys that change each other wait instead of deadlocking, and a key that
/// changes itself is locked once.
pub(crate) async fn lock_target_and_caller<C: sea_orm::ConnectionTrait>(
    txn: &C,
    user_id: i32,
    target_id: i32,
    caller_key_id: Option<i32>,
) -> Result<(api_keys::Model, Option<CallerBounds>), ApiKeyServiceError> {
    let caller_first = caller_key_id.filter(|id| *id < target_id);
    let mut bounds = CallerBounds::lock(txn, caller_first).await?;
    let target = api_keys::Entity::find_by_id(target_id)
        .filter(api_keys::Column::UserId.eq(user_id))
        .lock_exclusive()
        .one(txn)
        .await?
        .ok_or_else(|| {
            ApiKeyServiceError::NotFound(format!(
                "API key {target_id} not found for user {user_id}"
            ))
        })?;
    if caller_key_id == Some(target_id) {
        bounds = Some(CallerBounds::from_row(target_id, Some(&target))?);
    } else if caller_first.is_none() {
        bounds = CallerBounds::lock(txn, caller_key_id).await?;
    }
    Ok((target, bounds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn list(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| entry.to_string()).collect()
    }

    fn bounds(networks: Option<&[&str]>, expires_at: Option<DateTime<Utc>>) -> CallerBounds {
        CallerBounds {
            api_key_id: 7,
            allowed_cidrs: networks.map(list),
            expires_at,
            created_by_user_id: None,
        }
    }

    fn caller(credential: CallerCredential) -> KeyCaller {
        KeyCaller {
            is_admin: true,
            credential,
        }
    }

    #[test]
    fn only_a_confirmed_session_widens_a_list_and_anyone_narrows_one() {
        let stored = list(&["203.0.113.0/24"]);
        let narrower = list(&["203.0.113.16/28"]);
        let wider = list(&["203.0.112.0/23"]);
        let key = caller(CallerCredential::ApiKey(7));
        let machine = caller(CallerCredential::Machine);
        let session = caller(CallerCredential::Session {
            widening_confirmed: false,
        });

        for who in [key, machine, session] {
            who.check_networks(9, Some(&stored), Some(&narrower))
                .expect("narrowing");
            who.check_networks(9, Some(&stored), Some(&stored))
                .expect("the same list");
            who.check_networks(9, None, Some(&stored))
                .expect("restricting an unrestricted key");
        }
        for requested in [Some(wider.as_slice()), None] {
            for who in [key, machine] {
                assert!(matches!(
                    who.check_networks(9, Some(&stored), requested),
                    Err(ApiKeyServiceError::NetworksWidenedByMachine { api_key_id: 9 })
                ));
                // There is no step-up for a machine to pass.
                assert!(who
                    .with_widening_confirmed()
                    .check_networks(9, Some(&stored), requested)
                    .is_err());
            }
            assert!(matches!(
                session.check_networks(9, Some(&stored), requested),
                Err(ApiKeyServiceError::NetworksWideningUnconfirmed { api_key_id: 9 })
            ));
            session
                .with_widening_confirmed()
                .check_networks(9, Some(&stored), requested)
                .expect("after the step-up");
        }
    }

    #[test]
    fn an_issued_key_gets_the_caller_s_networks_or_a_part_of_them() {
        let restricted = bounds(Some(&["203.0.113.0/24"]), None);
        assert_eq!(
            restricted.networks_for_issued(None).expect("inherited"),
            Some(list(&["203.0.113.0/24"]))
        );
        assert_eq!(
            restricted
                .networks_for_issued(Some(Some(list(&["203.0.113.9/32"]))))
                .expect("a part of them"),
            Some(list(&["203.0.113.9/32"]))
        );
        for requested in [None, Some(list(&["203.0.113.9/32", "198.51.100.0/24"]))] {
            assert!(matches!(
                restricted.networks_for_issued(Some(requested)),
                Err(ApiKeyServiceError::NetworksExceedCaller {
                    caller_key_id: 7,
                    ..
                })
            ));
        }
        // A key without a list limits nobody.
        assert_eq!(
            bounds(None, None).networks_for_issued(Some(None)).unwrap(),
            None
        );
    }

    #[test]
    fn a_rotated_key_keeps_only_what_the_caller_shares() {
        let restricted = bounds(Some(&["203.0.113.0/24", "2001:db8::/32"]), None);
        assert_eq!(
            restricted.networks_for_rotated(None).unwrap(),
            Some(list(&["203.0.113.0/24", "2001:db8::/32"])),
            "an unrestricted key gets the caller's list"
        );
        assert_eq!(
            restricted
                .networks_for_rotated(Some(&list(&["203.0.112.0/23", "2001:db8:7::/48"])))
                .unwrap(),
            Some(list(&["203.0.113.0/24", "2001:db8:7::/48"]))
        );
        assert!(
            restricted
                .networks_for_rotated(Some(&list(&["198.51.100.0/24"])))
                .is_err(),
            "nothing shared: the rotation is refused, not left open"
        );
        let stored = list(&["198.51.100.0/24"]);
        assert_eq!(
            bounds(None, None)
                .networks_for_rotated(Some(&stored))
                .unwrap(),
            Some(stored)
        );
    }

    #[test]
    fn nothing_outlives_the_caller() {
        let own = Utc::now() + Duration::days(10);
        let limited = bounds(None, Some(own));
        limited.check_expiry(own).expect("as long as itself");
        assert!(matches!(
            limited.check_expiry(own + Duration::seconds(1)),
            Err(ApiKeyServiceError::ExpiryExceedsCaller { caller_key_id: 7, latest }) if latest == own
        ));
        assert_eq!(limited.capped_expiry(None), Some(own));
        assert_eq!(
            limited.capped_expiry(Some(own + Duration::days(1))),
            Some(own)
        );
        let sooner = own - Duration::days(1);
        assert_eq!(limited.capped_expiry(Some(sooner)), Some(sooner));

        let unlimited = bounds(None, None);
        unlimited.check_expiry(own).expect("no expiry of its own");
        assert_eq!(unlimited.capped_expiry(None), None);
        assert_eq!(unlimited.capped_expiry(Some(own)), Some(own));
    }

    /// Two people know a key somebody else issued: whoever asks with it, and
    /// the one who issued it. A key made with it for a third person records
    /// one, so the other could approve what it asks for.
    #[test]
    fn a_key_for_somebody_else_is_not_issued_with_a_key_a_third_person_made() {
        const ISSUER: i32 = 1;
        const CALLER: i32 = 2;
        const OWNER: i32 = 3;
        let made_by = |created_by_user_id| CallerBounds {
            created_by_user_id,
            ..bounds(None, None)
        };

        let error = made_by(Some(ISSUER))
            .creator_of_issued(OWNER, Some(CALLER))
            .expect_err("the issuer would be left out");
        assert!(
            matches!(
                error,
                ApiKeyServiceError::CallingKeyIssuedByAnother {
                    calling_key_id: 7,
                    key_creator_id: ISSUER,
                    owner_user_id: OWNER,
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_problem().status_code,
            axum::http::StatusCode::FORBIDDEN
        );

        // Nobody is left out when the caller made the key, or its issuer is
        // the account the new key is for.
        for created_by in [None, Some(CALLER), Some(OWNER)] {
            assert_eq!(
                made_by(created_by)
                    .creator_of_issued(OWNER, Some(CALLER))
                    .expect("both are recorded"),
                Some(CALLER),
                "{created_by:?}"
            );
        }
        // A key for the caller's own account records who issued this one.
        assert_eq!(
            made_by(Some(ISSUER))
                .creator_of_issued(CALLER, None)
                .expect("the issuer is recorded"),
            Some(ISSUER)
        );
    }
}
