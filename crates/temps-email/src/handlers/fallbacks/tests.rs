// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The fallback providers of a domain, through the router, with stand-ins for
//! the providers.

use axum::http::StatusCode;
use sea_orm::{ConnectionTrait, EntityTrait, QueryOrder, TransactionTrait};
use serde_json::{json, Value};
use temps_authz::{Permission, Role};
use temps_entities::{email_domain_fallbacks, email_domains};

use crate::handlers::access_tests::{custom_key, session, Env, StandIn};
use crate::services::MAX_FALLBACK_PROVIDERS;

/// A domain at a provider of its own, and another provider to fall back to.
struct Setup {
    env: Env,
    aws: StandIn,
    domain: email_domains::Model,
    other: i32,
}

impl Setup {
    /// `None` when no container runtime is available.
    async fn new() -> Option<Self> {
        let env = Env::new().await?;
        let aws = StandIn::start();
        let own = env.ses_provider(&aws).await;
        let other = env.ses_provider(&aws).await;
        let domain = env.domain(own, "mail.example.test", "verified").await;
        Some(Self {
            env,
            aws,
            domain,
            other,
        })
    }

    fn uri(&self, rest: &str) -> String {
        format!("/email-domains/{}/fallback-providers{rest}", self.domain.id)
    }

    async fn call(
        &self,
        role: Role,
        method: &str,
        rest: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.env
            .call(Some(session(role)), method, &self.uri(rest), body)
            .await
    }

    async fn add(&self, provider_id: i32) -> (StatusCode, Value) {
        let body = json!({ "provider_id": provider_id });
        self.call(Role::User, "POST", "", Some(body)).await
    }

    async fn stored(&self) -> Vec<email_domain_fallbacks::Model> {
        email_domain_fallbacks::Entity::find()
            .order_by_asc(email_domain_fallbacks::Column::Position)
            .all(self.env.db.db.as_ref())
            .await
            .unwrap()
    }

    async fn stored_ids(&self) -> Vec<i32> {
        let rows = self.stored().await;
        rows.into_iter().map(|row| row.provider_id).collect()
    }
}

#[tokio::test]
async fn changing_fallback_providers_needs_credentials_and_permission() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    setup.add(setup.other).await;
    let connections = setup.aws.connections();
    let before = setup.stored().await;
    let one = format!("/{}", setup.other);
    let add = json!({ "provider_id": setup.other });
    for (method, rest, body) in [
        ("GET", "", None),
        ("POST", "", Some(add)),
        ("PUT", "", Some(json!({ "provider_ids": [setup.other] }))),
        ("POST", format!("{one}/verify").as_str(), None),
        ("DELETE", one.as_str(), None),
    ] {
        let uri = setup.uri(rest);
        let (status, _) = setup.env.call(None, method, &uri, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        // A reader sees them and changes nothing.
        let expected = if method == "GET" {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        let (status, answer) = setup.call(Role::Reader, method, rest, body).await;
        assert_eq!(status, expected, "{method} {uri}: {answer}");
    }
    assert_eq!(setup.aws.connections(), connections);
    assert_eq!(setup.stored().await, before);
    assert_eq!(
        setup.env.audit.operations(),
        ["EMAIL_DOMAIN_FALLBACK_ADDED"]
    );
}

fn ends_with_z(date: &Value) -> bool {
    date.as_str().is_some_and(|date| date.ends_with('Z'))
}

#[tokio::test]
async fn a_provider_is_added_with_the_records_it_needs_and_sends_nothing_yet() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let (status, added) = setup.add(setup.other).await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["provider_id"], setup.other);
    assert_eq!(added["provider_type"], "ses");
    assert_eq!(added["status"], "pending");
    assert_eq!(added["provider_is_active"], true);
    assert!(ends_with_z(&added["created_at"]), "{added}");
    let records = added["dns_records"].as_array().unwrap();
    assert!(
        records
            .iter()
            .any(|record| record["value"] == "v=spf1 include:amazonses.com ~all"),
        "{added}"
    );
    let audit = setup.env.audit.last("EMAIL_DOMAIN_FALLBACK_ADDED");
    assert_eq!(audit["domain_id"], setup.domain.id);
    assert_eq!(audit["provider_id"], setup.other);

    let (status, listed) = setup.call(Role::User, "GET", "", None).await;
    assert_eq!((status, listed), (StatusCode::OK, json!([added])));
}

#[tokio::test]
async fn a_provider_the_domain_uses_is_refused_before_it_is_contacted() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    setup.add(setup.other).await;
    let connections = setup.aws.connections();
    for used in [setup.domain.provider_id, setup.other] {
        let (status, problem) = setup.add(used).await;
        assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    }
    let (status, problem) = setup.add(987_654).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(problem["detail"].as_str().unwrap().contains("987654"));
    assert_eq!(setup.aws.connections(), connections);
    assert_eq!(setup.stored_ids().await, [setup.other]);
}

#[tokio::test]
async fn a_domain_has_a_limited_number_of_fallback_providers() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    for _ in 0..MAX_FALLBACK_PROVIDERS {
        let provider = setup.env.ses_provider(&setup.aws).await;
        let (status, answer) = setup.add(provider).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
    }
    let (status, problem) = setup.add(setup.other).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(setup.stored().await.len(), MAX_FALLBACK_PROVIDERS);
}

/// The second of two requests for the same provider must not remove the
/// registration the first one stored.
#[tokio::test]
async fn adding_a_provider_twice_at_once_stores_it_once() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let ((first, _), (second, _)) = tokio::join!(setup.add(setup.other), setup.add(setup.other));
    let mut answers = [first, second];
    answers.sort();
    assert_eq!(answers, [StatusCode::CREATED, StatusCode::CONFLICT]);
    assert_eq!(setup.stored_ids().await, [setup.other]);
}

#[tokio::test]
async fn the_order_names_every_fallback_provider_once() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let third = setup.env.ses_provider(&setup.aws).await;
    setup.add(setup.other).await;
    setup.add(third).await;
    assert_eq!(setup.stored_ids().await, [setup.other, third]);
    for wrong in [
        vec![],
        vec![third],
        vec![third, third],
        vec![third, setup.other, setup.domain.provider_id],
    ] {
        let body = json!({ "provider_ids": wrong });
        let (status, problem) = setup.call(Role::User, "PUT", "", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{wrong:?}: {problem}");
    }
    assert_eq!(setup.stored_ids().await, [setup.other, third]);

    let body = json!({ "provider_ids": [third, setup.other] });
    let (status, ordered) = setup.call(Role::User, "PUT", "", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{ordered}");
    assert_eq!(ordered[0]["provider_id"], third);
    assert_eq!(setup.stored_ids().await, [third, setup.other]);
    let audit = setup.env.audit.last("EMAIL_DOMAIN_FALLBACKS_ORDERED");
    assert_eq!(audit["provider_ids"], json!([third, setup.other]));
}

/// An SMTP relay cannot tell who controls a domain, so someone else has to
/// answer for it, as for the domain's own provider.
#[tokio::test]
async fn only_an_administrator_verifies_a_fallback_on_an_smtp_relay() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let relay = StandIn::start();
    let smtp = setup.env.smtp_provider(&relay).await;
    let existing = json!({ "provider_id": smtp, "existing": true });
    let (status, problem) = setup.call(Role::User, "POST", "", Some(existing)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");

    let (status, added) = setup.add(smtp).await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["status"], "pending");
    let verify = format!("/{smtp}/verify");
    let (status, problem) = setup.call(Role::User, "POST", &verify, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(setup.stored().await[0].status, "pending");

    let (status, verified) = setup.call(Role::Admin, "POST", &verify, None).await;
    assert_eq!(status, StatusCode::OK, "{verified}");
    assert_eq!(verified["status"], "verified");
    assert!(ends_with_z(&verified["last_verified_at"]), "{verified}");
    let stored = setup.stored().await;
    assert!(stored[0].trust_confirmed_at.is_some());
    let audit = setup.env.audit.last("EMAIL_DOMAIN_FALLBACK_VERIFIED");
    assert_eq!(audit["status"], "verified");
}

#[tokio::test]
async fn a_removed_provider_keeps_the_domain_unless_asked() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let kept = setup.env.ses_provider(&setup.aws).await;
    setup.add(setup.other).await;
    setup.add(kept).await;
    let one = format!("/{}", setup.other);

    let connections = setup.aws.connections();
    let (status, _) = setup.call(Role::User, "DELETE", &one, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(setup.aws.connections(), connections);
    assert_eq!(setup.stored_ids().await, [kept]);
    let (status, _) = setup.call(Role::User, "DELETE", &one, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    setup.add(setup.other).await;
    let connections = setup.aws.connections();
    let asked = format!("{one}?delete_from_provider=true");
    let (status, _) = setup.call(Role::Admin, "DELETE", &asked, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(setup.aws.connections() > connections);

    // The provider cannot be reached: removed here, and the caller is told.
    setup
        .env
        .db
        .db
        .execute_unprepared(&format!(
            "UPDATE email_providers SET credentials = 'unreadable' WHERE id = {kept}"
        ))
        .await
        .unwrap();
    let asked = format!("/{kept}?delete_from_provider=true");
    let (status, problem) = setup.call(Role::Admin, "DELETE", &asked, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{problem}");
    assert!(setup.stored().await.is_empty());
    let removals = setup.env.audit.operations();
    let removals = removals
        .iter()
        .filter(|operation| *operation == "EMAIL_DOMAIN_FALLBACK_REMOVED");
    assert_eq!(removals.count(), 3);
}

/// Deleting the domain at the provider also stops whoever sends through it
/// outside Temps, so changing the fallbacks is not enough for it.
/// Whoever adds it back meanwhile would be left with a domain that is deleted
/// at the provider and verified here.
#[tokio::test]
async fn a_provider_is_not_added_back_while_its_domain_is_being_deleted() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    setup.add(setup.other).await;
    let verified = "UPDATE email_domain_fallbacks SET status = 'verified'";
    let db = &setup.env.db.db;
    db.execute_unprepared(verified).await.unwrap();

    setup.aws.keep_waiting(true);
    let connections = setup.aws.connections();
    let rest = format!("/{}?delete_from_provider=true", setup.other);
    let (removed, ()) = tokio::join!(setup.call(Role::Admin, "DELETE", &rest, None), async {
        let asked = async {
            while setup.aws.connections() == connections {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), asked)
            .await
            .expect("the provider is asked to delete the domain");
        let stored = setup.stored().await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, "pending");
        let existing = json!({ "provider_id": setup.other, "existing": true });
        let (status, _) = setup.call(Role::User, "POST", "", Some(existing)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        setup.aws.keep_waiting(false);
    });
    assert_eq!(removed.0, StatusCode::NO_CONTENT);
    assert!(setup.stored().await.is_empty());
}

/// What a provider said about a registration says nothing about the one that
/// replaced it while the answer was on its way.
#[tokio::test]
async fn verifying_does_not_verify_a_registration_made_meanwhile() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let relay = StandIn::start();
    let smtp = setup.env.smtp_provider(&relay).await;
    setup.add(smtp).await;
    let replacing = setup.env.db.db.begin().await.unwrap();
    replacing
        .execute_unprepared(
            "SELECT 1 FROM email_domains FOR UPDATE; \
             DELETE FROM email_domain_fallbacks",
        )
        .await
        .unwrap();
    let verify = format!("/{smtp}/verify");
    let mut verifying = Box::pin(setup.call(Role::Admin, "POST", &verify, None));
    let waits = tokio::time::timeout(std::time::Duration::from_secs(1), &mut verifying).await;
    assert!(waits.is_err(), "it did not wait: {waits:?}");
    replacing
        .execute_unprepared(&format!(
            "INSERT INTO email_domain_fallbacks (domain_id, provider_id, position, created_at) \
             VALUES ({}, {smtp}, 0, clock_timestamp())",
            setup.domain.id
        ))
        .await
        .unwrap();
    replacing.commit().await.unwrap();
    let (status, problem) = verifying.await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    assert_eq!(setup.stored().await[0].status, "pending");
}

#[tokio::test]
async fn deleting_a_domain_at_a_fallback_needs_the_permission_to_delete() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    setup.add(setup.other).await;
    let connections = setup.aws.connections();
    let uri = setup.uri(&format!("/{}", setup.other));
    let writer = || Some(custom_key(vec![Permission::EmailDomainsWrite]));
    let asked = format!("{uri}?delete_from_provider=true");
    let (status, problem) = setup.env.call(writer(), "DELETE", &asked, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(setup.aws.connections(), connections);
    assert_eq!(setup.stored_ids().await, [setup.other]);

    let (status, _) = setup.env.call(writer(), "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(setup.stored().await.is_empty());
}

#[tokio::test]
async fn an_unknown_domain_or_fallback_is_not_found() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let admin = || Some(session(Role::Admin));
    let add = json!({ "provider_id": setup.other });
    let order = json!({ "provider_ids": [] });
    for (method, rest, body) in [
        ("GET", "", None),
        ("POST", "", Some(add)),
        ("PUT", "", Some(order)),
        ("POST", "/1/verify", None),
        ("DELETE", "/1", None),
    ] {
        let uri = format!("/email-domains/987654/fallback-providers{rest}");
        let (status, problem) = setup.env.call(admin(), method, &uri, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        assert!(problem["detail"].as_str().unwrap().contains("987654"));
    }
    let verify = format!("/{}/verify", setup.other);
    let (status, _) = setup.call(Role::Admin, "POST", &verify, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(setup.env.audit.operations().is_empty());
}

/// A browser or CLI that gives up drops the request. The change and its audit
/// record still happen, both.
#[tokio::test]
async fn a_change_finishes_after_its_client_left() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    setup.add(setup.other).await;
    let third = setup.env.ses_provider(&setup.aws).await;
    let one = format!("/{}", setup.other);
    for (method, rest, body, operation) in [
        (
            "POST",
            "",
            Some(json!({ "provider_id": third })),
            "EMAIL_DOMAIN_FALLBACK_ADDED",
        ),
        (
            "PUT",
            "",
            Some(json!({ "provider_ids": [third, setup.other] })),
            "EMAIL_DOMAIN_FALLBACKS_ORDERED",
        ),
        (
            "POST",
            format!("{one}/verify").as_str(),
            None,
            "EMAIL_DOMAIN_FALLBACK_VERIFIED",
        ),
        (
            "DELETE",
            one.as_str(),
            None,
            "EMAIL_DOMAIN_FALLBACK_REMOVED",
        ),
    ] {
        let audited = setup.env.audit.operations().len();
        let lock = setup.env.db.db.begin().await.unwrap();
        lock.execute_unprepared(
            "SELECT 1 FROM email_domains FOR UPDATE; \
             SELECT 1 FROM email_domain_fallbacks FOR UPDATE",
        )
        .await
        .unwrap();
        let waiting = setup.call(Role::User, method, rest, body);
        let left = tokio::time::timeout(std::time::Duration::from_secs(1), waiting).await;
        assert!(left.is_err(), "{method} {rest} did not wait: {left:?}");
        lock.rollback().await.unwrap();

        let finished = async {
            while setup.env.audit.operations().len() == audited {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), finished)
            .await
            .unwrap_or_else(|_| panic!("{method} {rest} stopped with its client"));
        assert_eq!(setup.env.audit.operations()[audited..], [operation]);
    }
    assert_eq!(setup.stored_ids().await, [third]);
}

/// A change that cannot be answered for is not made: an error must not hide
/// one that was, and that no audit record mentions.
#[tokio::test]
async fn a_change_whose_result_cannot_be_read_is_not_made() {
    let Some(setup) = Setup::new().await else {
        return;
    };
    let unreadable = setup.env.ses_provider(&setup.aws).await;
    let third = setup.env.ses_provider(&setup.aws).await;
    setup.add(setup.other).await;
    setup.add(unreadable).await;
    setup
        .env
        .db
        .db
        .execute_unprepared(&format!(
            "UPDATE email_domain_fallbacks SET dns_records = '{{}}' \
             WHERE provider_id = {unreadable}"
        ))
        .await
        .unwrap();
    let before = setup.stored().await;
    let audited = setup.env.audit.operations();
    for (method, rest, body) in [
        ("POST", String::new(), Some(json!({ "provider_id": third }))),
        (
            "PUT",
            String::new(),
            Some(json!({ "provider_ids": [unreadable, setup.other] })),
        ),
        ("POST", format!("/{}/verify", setup.other), None),
    ] {
        let (status, problem) = setup.call(Role::User, method, &rest, body).await;
        assert!(status.is_server_error(), "{method} {rest}: {problem}");
        assert_eq!(setup.stored().await, before, "{method} {rest}");
    }
    assert_eq!(setup.env.audit.operations(), audited);
}
