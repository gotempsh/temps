// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which networks an administrator has signed in from.
//!
//! A network is the autonomous system the address is announced from together
//! with its country, when the audit path resolved them: an internet provider
//! hands the same person many addresses, and telling every one apart would
//! bury the sign-in that matters. Without that data (no GeoIP database, a
//! private address) the network is the address prefix: /24 for IPv4, /48 for
//! IPv6.
//!
//! State is bounded: [`MAX_REMEMBERED_NETWORKS_PER_ACCOUNT`] networks per
//! account, and only for administrators. When an account is at the limit the
//! least recently seen network is forgotten, so it is reported again if the
//! account returns to it later.

use std::net::IpAddr;
use std::sync::Arc;

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use temps_core::AuditedNetwork;

/// Networks remembered per account. A person rarely signs in from more than
/// a handful (home, office, mobile carrier, a VPN or two); sixteen leaves
/// room for travel without an old one being forgotten and reported again.
pub const MAX_REMEMBERED_NETWORKS_PER_ACCOUNT: u64 = 16;

const IPV4_PREFIX_BITS: u32 = 24;
const IPV6_PREFIX_BITS: u32 = 48;

/// What identifies the network `ip_address` belongs to, or `None` when it is
/// not an IP address.
pub fn network_key(ip_address: &str, network: Option<&AuditedNetwork>) -> Option<String> {
    let address: IpAddr = ip_address.trim().parse().ok()?;
    if let Some(asn_number) = network.and_then(|network| network.asn_number) {
        let country = network
            .and_then(|network| network.country_code.as_deref())
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .unwrap_or("--");
        return Some(format!("as{asn_number}:{}", country.to_ascii_uppercase()));
    }
    Some(match address.to_canonical() {
        IpAddr::V4(v4) => {
            let prefix = u32::from(v4) & (u32::MAX << (32 - IPV4_PREFIX_BITS));
            format!("{}/{IPV4_PREFIX_BITS}", std::net::Ipv4Addr::from(prefix))
        }
        IpAddr::V6(v6) => {
            let prefix = u128::from(v6) & (u128::MAX << (128 - IPV6_PREFIX_BITS));
            format!("{}/{IPV6_PREFIX_BITS}", std::net::Ipv6Addr::from(prefix))
        }
    })
}

/// `ip_address` with what is known of where it is, for a notification:
/// `203.0.113.9 (Lisbon, Portugal; AS64500 Example Networks)`.
pub fn describe_origin(ip_address: &str, network: Option<&AuditedNetwork>) -> String {
    let Some(network) = network else {
        return ip_address.to_string();
    };
    let present = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let place = [present(&network.city), present(&network.country)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");
    let operator = match (network.asn_number, present(&network.asn_organization)) {
        (Some(number), Some(organization)) => format!("AS{number} {organization}"),
        (Some(number), None) => format!("AS{number}"),
        (None, Some(organization)) => organization,
        (None, None) => String::new(),
    };
    let known = [place, operator]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if known.is_empty() {
        ip_address.to_string()
    } else {
        format!("{ip_address} ({known})")
    }
}

/// Remembers the networks each account signed in from.
pub struct SignInNetworkService {
    db: Arc<DatabaseConnection>,
}

impl SignInNetworkService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Whether `network_key` is remembered for the account. A remembered
    /// network is marked as seen now; a new one is not stored, which is
    /// [`Self::remember`]'s to do once its notification was delivered.
    pub async fn is_known(&self, user_id: i32, network_key: &str) -> Result<bool, DbErr> {
        let refreshed = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE user_sign_in_networks SET last_seen_at = now()
                 WHERE user_id = $1 AND network_key = $2",
                [user_id.into(), network_key.into()],
            ))
            .await?;
        Ok(refreshed.rows_affected() > 0)
    }

    /// Remember `network_key` for the account and forget the least recently
    /// seen networks beyond [`MAX_REMEMBERED_NETWORKS_PER_ACCOUNT`].
    ///
    /// Calls for one account are serialized by a database lock, so the limit
    /// holds however many processes remember networks at once. An account
    /// deleted in the meantime has nothing to remember, and that is not an
    /// error. Deleting an account only marks it and forgets its networks, so
    /// the account is locked while its network is stored: the two cannot
    /// pass each other and leave the network behind.
    pub async fn remember(&self, user_id: i32, network_key: &str) -> Result<(), DbErr> {
        let txn = self.db.begin().await?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended('user-sign-in-networks', $1::bigint))",
            [i64::from(user_id).into()],
        ))
        .await?;
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO user_sign_in_networks (user_id, network_key, first_seen_at, last_seen_at)
             SELECT id, $2, now(), now() FROM users WHERE id = $1 AND deleted_at IS NULL FOR SHARE
             ON CONFLICT (user_id, network_key) DO UPDATE SET last_seen_at = EXCLUDED.last_seen_at",
            [user_id.into(), network_key.into()],
        ))
        .await?;
        // Selected by the account the sign-in belongs to, which the audit row
        // names; another account's networks are never touched.
        txn.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"DELETE FROM user_sign_in_networks
               WHERE user_id = $1 AND network_key IN (
                   SELECT network_key FROM user_sign_in_networks
                   WHERE user_id = $1
                   ORDER BY last_seen_at DESC, network_key ASC
                   OFFSET $2
               )"#,
            [
                user_id.into(),
                (MAX_REMEMBERED_NETWORKS_PER_ACCOUNT as i64).into(),
            ],
        ))
        .await?;
        txn.commit().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ColumnTrait, FromQueryResult, QueryOrder};
    use sea_orm::{EntityTrait, PaginatorTrait, QueryFilter};
    use temps_entities::user_sign_in_networks;
    use temps_test_utils::TestDatabase;

    fn located(asn_number: Option<i32>, country_code: Option<&str>) -> AuditedNetwork {
        AuditedNetwork {
            country: Some("Portugal".to_string()),
            country_code: country_code.map(str::to_string),
            city: Some("Lisbon".to_string()),
            asn_number,
            asn_organization: Some("Example Networks".to_string()),
        }
    }

    #[test]
    fn a_known_autonomous_system_and_country_identify_the_network() {
        let network = located(Some(64500), Some("pt"));
        assert_eq!(
            network_key("203.0.113.9", Some(&network)).as_deref(),
            Some("as64500:PT")
        );
        // Another address of the same provider in the same country is the
        // same network; the same provider in another country is not.
        assert_eq!(
            network_key("198.51.100.200", Some(&network)),
            network_key("203.0.113.9", Some(&network))
        );
        assert_eq!(
            network_key("203.0.113.9", Some(&located(Some(64500), Some("ES")))).as_deref(),
            Some("as64500:ES")
        );
        assert_eq!(
            network_key("203.0.113.9", Some(&located(Some(64500), None))).as_deref(),
            Some("as64500:--")
        );
    }

    #[test]
    fn without_an_autonomous_system_the_address_prefix_identifies_the_network() {
        assert_eq!(
            network_key("203.0.113.9", None).as_deref(),
            Some("203.0.113.0/24")
        );
        assert_eq!(
            network_key("203.0.113.250", Some(&located(None, Some("PT")))).as_deref(),
            Some("203.0.113.0/24")
        );
        assert_eq!(
            network_key("2001:db8:1234:5678::1", None).as_deref(),
            Some("2001:db8:1234::/48")
        );
        // An IPv4 address written as IPv6 is the IPv4 network.
        assert_eq!(
            network_key("::ffff:203.0.113.9", None).as_deref(),
            Some("203.0.113.0/24")
        );
    }

    #[test]
    fn something_that_is_not_an_address_has_no_network() {
        assert_eq!(network_key("unknown", None), None);
        assert_eq!(
            network_key("", Some(&located(Some(64500), Some("PT")))),
            None
        );
    }

    #[test]
    fn the_origin_names_the_place_and_the_operator_when_known() {
        assert_eq!(
            describe_origin("203.0.113.9", Some(&located(Some(64500), Some("PT")))),
            "203.0.113.9 (Lisbon, Portugal; AS64500 Example Networks)"
        );
        assert_eq!(describe_origin("203.0.113.9", None), "203.0.113.9");
        assert_eq!(
            describe_origin("10.0.0.4", Some(&AuditedNetwork::default())),
            "10.0.0.4"
        );
    }

    async fn test_db() -> Option<TestDatabase> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping sign-in network test: database unavailable");
            return None;
        }
        Some(TestDatabase::with_migrations().await.unwrap())
    }

    async fn insert_user(db: &DatabaseConnection, email: &str) -> i32 {
        #[derive(FromQueryResult)]
        struct Inserted {
            id: i32,
        }
        Inserted::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO users (name, email, email_verified, must_change_password, mfa_enabled, created_at, updated_at) \
             VALUES ($1, $2, true, false, false, now(), now()) RETURNING id",
            [email.into(), email.into()],
        ))
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .id
    }

    async fn remembered(db: &DatabaseConnection, user_id: i32) -> Vec<String> {
        user_sign_in_networks::Entity::find()
            .filter(user_sign_in_networks::Column::UserId.eq(user_id))
            .order_by_asc(user_sign_in_networks::Column::NetworkKey)
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.network_key)
            .collect()
    }

    /// A sign-in whose notification is delivered: whether the network was
    /// new, remembering it when it was.
    async fn is_new(service: &SignInNetworkService, user_id: i32, network_key: &str) -> bool {
        if service.is_known(user_id, network_key).await.unwrap() {
            return false;
        }
        service.remember(user_id, network_key).await.unwrap();
        true
    }

    /// Asking whether a network is known never makes it known: until its
    /// notification is delivered, every sign-in from it is still new.
    #[tokio::test]
    async fn a_network_stays_new_until_it_is_remembered() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let db = test.connection_arc();
        let user = insert_user(db.as_ref(), "waiting@example.test").await;
        let service = SignInNetworkService::new(db.clone());

        assert!(!service.is_known(user, "as64500:PT").await.unwrap());
        assert!(!service.is_known(user, "as64500:PT").await.unwrap());
        service.remember(user, "as64500:PT").await.unwrap();
        assert!(service.is_known(user, "as64500:PT").await.unwrap());

        // An account deleted before its network was remembered.
        service.remember(user + 1000, "as64500:PT").await.unwrap();
        assert!(remembered(db.as_ref(), user + 1000).await.is_empty());

        // One marked as deleted, which keeps its row, like one that was
        // deleted while its sign-in waited to be notified.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE users SET deleted_at = now() WHERE id = $1",
            [user.into()],
        ))
        .await
        .unwrap();
        service.remember(user, "as64501:PT").await.unwrap();
        assert_eq!(remembered(db.as_ref(), user).await, ["as64500:PT"]);
        drop(service);
        test.cleanup().await;
    }

    /// A sign-in remembered while its account is being deleted waits for the
    /// deletion, and then stores nothing.
    #[tokio::test]
    async fn a_sign_in_waits_for_the_deletion_of_its_account() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let db = test.connection_arc();
        let user = insert_user(db.as_ref(), "leaving@example.test").await;
        let service = SignInNetworkService::new(db.clone());

        let deletion = db.begin().await.unwrap();
        deletion
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE users SET deleted_at = now() WHERE id = $1",
                [user.into()],
            ))
            .await
            .unwrap();
        let mut sign_in = Box::pin(service.remember(user, "as64500:PT"));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut sign_in)
                .await
                .is_err(),
            "the network was stored while the account was being deleted"
        );
        deletion.commit().await.unwrap();
        sign_in.await.unwrap();
        assert!(remembered(db.as_ref(), user).await.is_empty());
        drop(service);
        test.cleanup().await;
    }

    /// Several processes remembering networks for one account at once still
    /// leave no more than the limit.
    #[tokio::test]
    async fn concurrent_sign_ins_keep_the_limit() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let db = test.connection_arc();
        let user = insert_user(db.as_ref(), "busy@example.test").await;
        let networks = MAX_REMEMBERED_NETWORKS_PER_ACCOUNT * 3;
        futures::future::join_all((0..networks).map(|index| {
            // Its own service, as another process would have.
            let service = SignInNetworkService::new(db.clone());
            async move {
                service
                    .remember(user, &format!("as{}:PT", 64500 + index))
                    .await
                    .unwrap();
            }
        }))
        .await;

        assert_eq!(
            remembered(db.as_ref(), user).await.len() as u64,
            MAX_REMEMBERED_NETWORKS_PER_ACCOUNT
        );
        test.cleanup().await;
    }

    #[tokio::test]
    async fn a_network_is_new_once_per_account() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let db = test.connection_arc();
        let first = insert_user(db.as_ref(), "first@example.test").await;
        let second = insert_user(db.as_ref(), "second@example.test").await;
        let service = SignInNetworkService::new(db.clone());

        assert!(is_new(&service, first, "as64500:PT").await);
        assert!(!is_new(&service, first, "as64500:PT").await);
        // The same network is still new for another account.
        assert!(is_new(&service, second, "as64500:PT").await);
        assert!(is_new(&service, first, "as64501:PT").await);

        assert_eq!(
            remembered(db.as_ref(), first).await,
            vec!["as64500:PT", "as64501:PT"]
        );
        drop(service);
        test.cleanup().await;
    }

    /// The bound: an account never keeps more than the limit, the least
    /// recently seen network is the one forgotten, a forgotten network is
    /// new again, and another account's networks are left alone.
    #[tokio::test]
    async fn an_account_remembers_a_bounded_number_of_networks() {
        let Some(mut test) = test_db().await else {
            return;
        };
        let db = test.connection_arc();
        let user = insert_user(db.as_ref(), "traveller@example.test").await;
        let neighbour = insert_user(db.as_ref(), "neighbour@example.test").await;
        let service = SignInNetworkService::new(db.clone());
        assert!(is_new(&service, neighbour, "198.51.100.0/24").await);

        let limit = MAX_REMEMBERED_NETWORKS_PER_ACCOUNT as usize;
        for index in 0..limit {
            assert!(is_new(&service, user, &format!("as{}:PT", 64500 + index)).await);
            // Distinct, ordered `last_seen_at` values without sleeping.
            db.execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE user_sign_in_networks SET last_seen_at = now() - make_interval(secs => $1) \
                 WHERE user_id = $2 AND network_key = $3",
                [
                    ((limit - index) as f64 * 60.0).into(),
                    user.into(),
                    format!("as{}:PT", 64500 + index).into(),
                ],
            ))
            .await
            .unwrap();
        }
        assert_eq!(remembered(db.as_ref(), user).await.len(), limit);

        // A sign-in from the oldest network refreshes it, so the second
        // oldest becomes the one to forget.
        assert!(!is_new(&service, user, "as64500:PT").await);
        assert!(is_new(&service, user, "as64999:PT").await);

        let kept = remembered(db.as_ref(), user).await;
        assert_eq!(kept.len(), limit);
        assert!(kept.contains(&"as64500:PT".to_string()));
        assert!(kept.contains(&"as64999:PT".to_string()));
        assert!(!kept.contains(&"as64501:PT".to_string()));

        // Forgotten, so it is new again; still never more than the limit.
        assert!(is_new(&service, user, "as64501:PT").await);
        assert_eq!(
            user_sign_in_networks::Entity::find()
                .filter(user_sign_in_networks::Column::UserId.eq(user))
                .count(db.as_ref())
                .await
                .unwrap(),
            MAX_REMEMBERED_NETWORKS_PER_ACCOUNT
        );
        assert_eq!(
            remembered(db.as_ref(), neighbour).await,
            vec!["198.51.100.0/24"]
        );
        drop(service);
        test.cleanup().await;
    }
}
