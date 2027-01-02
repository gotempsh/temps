// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::eval::{CompiledPatterns, FlagRule, FlagSnapshot, FlagValueType, RuleServe};

fn delivered(key: &str, client_visible: bool, rate: f64) -> DeliveredFlag {
    DeliveredFlag {
        snapshot: FlagSnapshot {
            key: key.to_string(),
            value_type: FlagValueType::Bool,
            default_value: serde_json::json!(false),
            enabled: true,
            environment_value: None,
            salt: "a1b2c3".into(),
            variants: Vec::new(),
            rules: vec![FlagRule {
                description: None,
                conditions: vec![crate::eval::RuleCondition {
                    attribute: "country".into(),
                    operator: crate::eval::ConditionOperator::Eq,
                    value: Some(crate::eval::ConditionValue::Single(AttributeValue::String(
                        "DE".into(),
                    ))),
                }],
                rollout_percentage: None,
                serve: RuleServe::Value {
                    value: serde_json::json!(true),
                },
            }],
        },
        patterns: CompiledPatterns::default(),
        client_visible,
        exposure_sample_rate: rate,
    }
}

fn environment() -> EnvironmentFlags {
    EnvironmentFlags::new(
        1,
        10,
        vec![
            delivered("public.flag", true, 0.0),
            delivered("server.only", false, 0.0),
        ],
    )
}

/// R5.3: a server-only flag must be indistinguishable from a missing one
/// on the unauthenticated surface, in bulk and by name.
#[test]
fn client_surfaces_never_evaluate_server_only_flags() {
    let env = environment();
    let ctx = EvalContext::default();

    let bulk: Vec<String> = evaluate_visible(&env, true, None, &ctx)
        .into_iter()
        .map(|(flag, _)| flag.snapshot.key.clone())
        .collect();
    assert_eq!(bulk, vec!["public.flag".to_string()]);

    let named = evaluate_visible(&env, true, Some(&["server.only".to_string()]), &ctx);
    assert!(named.is_empty());

    let response = single_response(&env, true, "server.only", &ctx);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = single_response(&env, true, "never.existed", &ctx);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn server_surfaces_see_every_flag() {
    let env = environment();
    let all = evaluate_visible(&env, false, None, &EvalContext::default());
    assert_eq!(all.len(), 2);
}

#[test]
fn explicit_attributes_override_implicit_ones() {
    let mut implicit = EvalContext {
        key: Some("cookie-visitor".into()),
        ..EvalContext::default()
    };
    implicit
        .attributes
        .insert("country".into(), AttributeValue::String("US".into()));
    let mut explicit = EvalContext {
        key: Some("user-42".into()),
        ..EvalContext::default()
    };
    explicit
        .attributes
        .insert("country".into(), AttributeValue::String("DE".into()));

    let merged = merge(implicit, explicit);
    assert_eq!(merged.key.as_deref(), Some("user-42"));
    assert_eq!(
        merged.attributes.get("country"),
        Some(&AttributeValue::String("DE".into()))
    );
}

#[test]
fn an_empty_explicit_key_does_not_erase_the_visitor() {
    let implicit = EvalContext {
        key: Some("cookie-visitor".into()),
        attributes: HashMap::new(),
    };
    let explicit = EvalContext {
        key: Some(String::new()),
        attributes: HashMap::new(),
    };
    assert_eq!(
        merge(implicit, explicit).key.as_deref(),
        Some("cookie-visitor")
    );
}

#[test]
fn oversized_contexts_are_rejected() {
    let mut ctx = EvalContext::default();
    for i in 0..=MAX_CONTEXT_ATTRIBUTES {
        ctx.attributes
            .insert(format!("a{i}"), AttributeValue::Bool(true));
    }
    assert!(check_context(&ctx).is_err());

    let long_value = EvalContext {
        key: None,
        attributes: HashMap::from([(
            "a".to_string(),
            AttributeValue::String("x".repeat(MAX_ATTRIBUTE_VALUE_LEN + 1)),
        )]),
    };
    assert!(check_context(&long_value).is_err());

    let long_key = EvalContext {
        key: Some("k".repeat(MAX_SUBJECT_KEY_LEN + 1)),
        attributes: HashMap::new(),
    };
    assert!(check_context(&long_key).is_err());
}

#[test]
fn exposure_is_off_by_default_and_needs_a_subject() {
    assert!(!should_record_exposure(
        &delivered("f", true, 0.0),
        Some("v1")
    ));
    assert!(!should_record_exposure(&delivered("f", true, 1.0), None));
    assert!(should_record_exposure(
        &delivered("f", true, 1.0),
        Some("v1")
    ));
}

#[test]
fn exposure_sampling_is_stable_and_proportional() {
    let flag = delivered("f", true, 0.1);
    let sampled = (0..20_000)
        .filter(|i| should_record_exposure(&flag, Some(&format!("v{i}"))))
        .count();
    let pct = sampled as f64 / 20_000.0 * 100.0;
    assert!((9.0..11.0).contains(&pct), "10% sampling produced {pct}%");
    assert_eq!(
        should_record_exposure(&flag, Some("v7")),
        should_record_exposure(&flag, Some("v7"))
    );
}

#[test]
fn ofrep_context_maps_targeting_key_and_scalars() {
    let request: OfrepEvaluationRequest = serde_json::from_value(serde_json::json!({
        "context": {
            "targetingKey": "user-1",
            "country": "DE",
            "seats": 5,
            "beta": true,
            "nested": {"ignored": 1},
            "list": [1, 2]
        }
    }))
    .unwrap();
    let ctx = ofrep_context(&request);
    assert_eq!(ctx.key.as_deref(), Some("user-1"));
    assert_eq!(ctx.attributes.len(), 3);
    assert_eq!(ctx.attributes["seats"], AttributeValue::Number(5.0));
}

#[test]
fn ofrep_reasons_follow_the_protocol_vocabulary() {
    assert_eq!(
        ofrep_reason(&EvalReason::RuleMatch { index: 0 }),
        "TARGETING_MATCH"
    );
    assert_eq!(
        ofrep_reason(&EvalReason::PercentageRollout { index: 0 }),
        "SPLIT"
    );
    assert_eq!(ofrep_reason(&EvalReason::EnvironmentValue), "STATIC");
    assert_eq!(ofrep_reason(&EvalReason::Disabled), "DISABLED");
    assert_eq!(ofrep_reason(&EvalReason::Default), "DEFAULT");
}

#[test]
fn the_bulk_etag_changes_with_the_context() {
    let a = EvalContext {
        key: Some("u1".into()),
        attributes: HashMap::new(),
    };
    let b = EvalContext {
        key: Some("u2".into()),
        attributes: HashMap::new(),
    };
    assert_eq!(bulk_etag("d", &a), bulk_etag("d", &a));
    assert_ne!(bulk_etag("d", &a), bulk_etag("d", &b));
    assert_ne!(bulk_etag("d", &a), bulk_etag("e", &a));
}

/// A key that embeds what looks like an encoded attribute must not share
/// a tag with the shorter key plus that attribute.
#[test]
fn the_bulk_etag_frames_every_field() {
    let mut attributes = HashMap::new();
    attributes.insert("plan".to_string(), AttributeValue::String("pro".into()));
    let split = EvalContext {
        key: Some("u".into()),
        attributes,
    };
    let joined = EvalContext {
        key: Some("u\u{0}plan\u{1}\"pro\"".into()),
        attributes: HashMap::new(),
    };
    assert_ne!(bulk_etag("d", &split), bulk_etag("d", &joined));

    let absent = EvalContext {
        key: None,
        attributes: HashMap::new(),
    };
    let empty = EvalContext {
        key: Some(String::new()),
        attributes: HashMap::new(),
    };
    assert_ne!(bulk_etag("d", &absent), bulk_etag("d", &empty));
}

#[test]
fn empty_and_whitespace_bodies_are_an_empty_request() {
    let parsed: PublicFlagsRequest = parse_body(&Bytes::from_static(b"  ")).unwrap();
    assert!(parsed.key.is_none() && parsed.attributes.is_empty());
    assert!(parse_body::<PublicFlagsRequest>(&Bytes::from_static(b"{nope")).is_err());
}

fn browser_request(client_ip: &str, visitor_cookie: Option<&str>) -> RequestMetadata {
    RequestMetadata {
        ip_address: client_ip.to_string(),
        user_agent: "Mozilla/5.0 (flags subject test)".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: visitor_cookie.map(str::to_string),
        session_id_cookie: visitor_cookie.map(|_| "session-from-cookie".to_string()),
        base_url: "https://site.example.test".to_string(),
        scheme: "https".to_string(),
        host: "site.example.test".to_string(),
        is_secure: true,
    }
}

#[test]
fn the_country_is_pending_only_while_the_location_database_is_expected() {
    let missing = std::path::Path::new("/nonexistent/temps-geo.mmdb");
    let geo = |wait| {
        GeoIpService::open(
            missing,
            missing,
            std::time::Instant::now() + std::time::Duration::from_secs(wait),
        )
        .unwrap()
    };
    let visitor = browser_request("8.8.8.8", None);
    assert!(country_is_pending(Some(&geo(600)), &visitor));
    assert!(!country_is_pending(Some(&geo(0)), &visitor));
    assert!(!country_is_pending(None, &visitor));
    // No database can place a private address, so nothing is coming.
    let private = browser_request("10.0.0.5", None);
    assert!(!country_is_pending(Some(&geo(600)), &private));
}

/// A flag that targets a country must not be evaluated for a visitor whose
/// country is only not known yet: the rule would be skipped and the value
/// meant for everyone else served. Every other read is answered.
#[test]
fn only_a_read_that_needs_the_country_waits_for_it() {
    let mut disabled = delivered("disabled.flag", true, 0.0);
    disabled.snapshot.enabled = false;
    let mut plan = delivered("plan.flag", true, 0.0);
    plan.snapshot.rules[0].conditions[0].attribute = "plan".into();
    let others = EnvironmentFlags::new(
        1,
        10,
        vec![disabled, plan, delivered("server.only", false, 0.0)],
    );
    let env = EnvironmentFlags::new(
        1,
        10,
        vec![delivered("public.flag", true, 0.0), {
            let mut plan = delivered("plan.flag", true, 0.0);
            plan.snapshot.rules[0].conditions[0].attribute = "plan".into();
            plan
        }],
    );
    let unplaced = EvalContext::default();
    let status = |env: &EnvironmentFlags, pending, keys: Option<&[&str]>, ctx| {
        let keys = keys.map(|k| k.iter().map(|k| k.to_string()).collect::<Vec<_>>());
        refuse_while_country_is_pending(env, pending, keys.as_deref(), ctx)
            .map(|response| response.status())
    };
    let refused = Some(StatusCode::SERVICE_UNAVAILABLE);

    assert_eq!(status(&env, true, None, &unplaced), refused);
    assert_eq!(
        status(&env, true, Some(&["public.flag"]), &unplaced),
        refused
    );
    assert_eq!(status(&env, false, None, &unplaced), None);
    // Another flag, or one that does not exist (answered 404).
    assert_eq!(status(&env, true, Some(&["plan.flag"]), &unplaced), None);
    assert_eq!(status(&env, true, Some(&["unknown"]), &unplaced), None);
    // Disabled, without a country, or not for browsers to know about.
    assert_eq!(status(&others, true, None, &unplaced), None);
    assert_eq!(
        status(&others, true, Some(&["server.only"]), &unplaced),
        None
    );
    // The page sent the country itself.
    let mut placed = EvalContext::default();
    placed
        .attributes
        .insert("country".into(), AttributeValue::String("DE".into()));
    assert_eq!(status(&env, true, None, &placed), None);
}

fn half_rollout() -> crate::eval::FlagSnapshot {
    let mut flag = delivered("new-checkout", true, 1.0).snapshot;
    flag.environment_value = Some(serde_json::json!(false));
    flag.rules[0].conditions.clear();
    flag.rules[0].rollout_percentage = Some(50.0);
    flag
}

/// The implicit subject is whatever `anonymous_subject` found, not the
/// cookie: a cookieless project's request still has one, so a 50%
/// rollout buckets it instead of skipping the rule for everyone.
#[tokio::test]
async fn a_cookieless_subject_reaches_a_partial_rollout() {
    let metadata = browser_request("203.0.113.5", None);
    let subject = AnonymousSubject {
        visitor_id: Some("cl_daily_visitor".to_string()),
        session_id: None,
    };
    let ctx = implicit_context(
        &metadata,
        &subject,
        "site.example.test",
        3,
        "production",
        None,
        None,
    )
    .await;
    assert_eq!(ctx.key.as_deref(), Some("cl_daily_visitor"));
    assert_eq!(
        ctx.attributes.get("visitor_id"),
        Some(&AttributeValue::String("cl_daily_visitor".into()))
    );
    assert!(!ctx.attributes.contains_key("session_id"));
    // Half of the daily visitors land in the rollout; without a subject
    // none would.
    let mut in_rollout = 0;
    for i in 0..40 {
        let subject = AnonymousSubject {
            visitor_id: Some(format!("cl_daily_visitor_{i}")),
            session_id: None,
        };
        let ctx = implicit_context(
            &metadata,
            &subject,
            "site.example.test",
            3,
            "production",
            None,
            None,
        )
        .await;
        if crate::eval::evaluate(&half_rollout(), &ctx).reason
            == (EvalReason::PercentageRollout { index: 0 })
        {
            in_rollout += 1;
        }
    }
    assert!(
        (5..=35).contains(&in_rollout),
        "a 50% rollout must bucket cookieless visitors, got {in_rollout} of 40"
    );

    let none = implicit_context(
        &metadata,
        &AnonymousSubject::default(),
        "site.example.test",
        3,
        "production",
        None,
        None,
    )
    .await;
    assert_eq!(
        crate::eval::evaluate(&half_rollout(), &none).reason,
        EvalReason::EnvironmentValue
    );
}

fn test_cookieless_identity(db: Arc<sea_orm::DatabaseConnection>) -> CookielessIdentity {
    CookielessIdentity::new(
        db,
        Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("valid test key"),
        ),
    )
}

/// A cookieless project's anonymous subject is today's derived visitor:
/// the same for one client all day, different for another client, and
/// never the stale cookie a browser still sends. A persistent project's
/// is its cookies.
#[tokio::test]
async fn the_anonymous_subject_follows_the_identity_mode() {
    let mut test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) => {
            println!("Database not available, skipping test: {}", e);
            return;
        }
    };
    let cookieless = test_cookieless_identity(test_db.connection_arc());

    let first = anonymous_subject(
        &cookieless,
        7,
        AnalyticsIdentityMode::Cookieless,
        &browser_request("203.0.113.5", Some("stale-cookie-visitor")),
    )
    .await;
    let again = anonymous_subject(
        &cookieless,
        7,
        AnalyticsIdentityMode::Cookieless,
        &browser_request("203.0.113.5", None),
    )
    .await;
    let other = anonymous_subject(
        &cookieless,
        7,
        AnalyticsIdentityMode::Cookieless,
        &browser_request("198.51.100.9", None),
    )
    .await;
    let derived = cookieless
        .visitor_id(7, "203.0.113.5", "Mozilla/5.0 (flags subject test)")
        .await
        .expect("deriving the visitor must succeed");
    assert_eq!(first.visitor_id.as_deref(), Some(derived.as_str()));
    assert_eq!(first.session_id, None, "a flag check derives no session");
    assert_eq!(first, again, "one client keeps its subject through the day");
    assert_ne!(first.visitor_id, other.visitor_id);

    let persistent = anonymous_subject(
        &cookieless,
        7,
        AnalyticsIdentityMode::Persistent,
        &browser_request("203.0.113.5", Some("cookie-visitor")),
    )
    .await;
    assert_eq!(
        persistent,
        AnonymousSubject {
            visitor_id: Some("cookie-visitor".to_string()),
            session_id: Some("session-from-cookie".to_string()),
        }
    );
    test_db.cleanup().await;
}
