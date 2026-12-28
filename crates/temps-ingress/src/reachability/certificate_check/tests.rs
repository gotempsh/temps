// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

const HOST: &str = "shop.example.com";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-06T12:00:00Z")
        .expect("a date")
        .with_timezone(&Utc)
}

fn direct(source: AddressSource) -> AddressReachability {
    AddressReachability {
        address: HOST.into(),
        audience: Audience::Public,
        source,
        custom_domain_id: None,
        way_in: Some("direct:control-plane".into()),
        state: ReachState::Reachable,
        reason: "DNS points at control-plane (203.0.113.7).".into(),
        action: None,
        network: None,
        nothing_set_up: false,
        private_dns: None,
        internal: None,
        extent: None,
        lost_internet_at: None,
        findings: Vec::new(),
    }
}

fn at_this_server() -> Resolution {
    Resolution::Ips(vec!["203.0.113.7".parse().expect("an address")])
}

const OWN_TLS: Install = Install {
    external_tls: false,
    on_demand: None,
    generated: GeneratedHosts::Https,
    generated_links_https: true,
};

/// The control plane's proxy at 203.0.113.7 and a worker's direct
/// ingress at 203.0.113.20.
fn listeners() -> Vec<DirectIngress> {
    let listener = |name: &str, node_id: Option<i32>, ip: &str| DirectIngress {
        name: name.into(),
        node_id,
        ips: vec![ip.parse().expect("an address")],
        takes_port_80: true,
        check_failed: None,
    };
    vec![
        listener("control-plane", None, "203.0.113.7"),
        listener("worker-1", Some(4), "203.0.113.20"),
    ]
}

fn at_the_worker() -> Resolution {
    Resolution::Ips(vec!["203.0.113.20".parse().expect("an address")])
}

/// A custom domain whose DNS points at the worker.
fn on_the_worker(source: AddressSource) -> AddressReachability {
    let mut verdict = direct(source);
    verdict.way_in = Some("direct:worker-1".into());
    verdict.reason = "DNS points at worker-1 (203.0.113.20).".into();
    verdict
}

fn stored(status: &str, served: bool, expires_in_days: Option<i64>) -> StoredCertificate {
    StoredCertificate {
        status: status.into(),
        served,
        expires: expires_in_days.map(|days| now() + Duration::days(days)),
        // Long ago: nothing is being issued unless a test says so.
        updated_at: now() - Duration::days(30),
        failure: None,
        lists_base_name: false,
    }
}

fn rows(rows: &[(&str, StoredCertificate)]) -> Vec<(String, StoredCertificate)> {
    rows.iter()
        .map(|(name, row)| (name.to_string(), row.clone()))
        .collect()
}

/// The verdict of a custom domain served by this machine, with `rows`
/// stored.
fn verdict_with(stored: &[(&str, StoredCertificate)]) -> AddressReachability {
    let verdict = direct(AddressSource::CustomDomain);
    assert!(applies(&verdict, &at_this_server(), &OWN_TLS));
    let facts = CertificateFacts::for_host(HOST, &rows(stored));
    judged(
        verdict,
        certificate(HOST, &facts, AddressSource::CustomDomain, &OWN_TLS, now()),
    )
}

#[test]
fn a_valid_certificate_leaves_the_address_reachable() {
    let verdict = verdict_with(&[(HOST, stored("active", true, Some(60)))]);
    assert_eq!(verdict, direct(AddressSource::CustomDomain));
}

#[test]
fn no_certificate_for_the_name_is_not_reachable() {
    let verdict = verdict_with(&[]);
    assert_eq!(verdict.state, ReachState::NotReachable);
    assert_eq!(verdict.reason, "No certificate covers shop.example.com.");
    assert_eq!(
        verdict.action.as_ref().and_then(|a| a.href.as_deref()),
        Some("/domains")
    );
    assert!(
        !verdict.nothing_set_up,
        "an outage, not an address to forget"
    );
}

#[test]
fn a_row_without_its_key_is_not_a_certificate() {
    let mut failed = stored("failed", false, None);
    failed.failure = Some("  the name did not resolve  ".into());
    let verdict = verdict_with(&[(HOST, failed)]);
    assert_eq!(verdict.state, ReachState::NotReachable);
    assert_eq!(
        verdict.reason,
        "No certificate covers shop.example.com. The last attempt to issue one failed: the \
         name did not resolve"
    );
}

#[test]
fn an_expired_certificate_is_not_reachable_and_says_when_it_expired() {
    let verdict = verdict_with(&[(HOST, stored("active", true, Some(-6)))]);
    assert_eq!(verdict.state, ReachState::NotReachable);
    assert_eq!(
        verdict.reason,
        "The certificate for shop.example.com expired on 30 November 2026."
    );
    assert_eq!(verdict.way_in.as_deref(), Some("direct:control-plane"));
}

#[test]
fn a_wildcard_covers_one_label_only() {
    let wildcard = stored("active", true, Some(60));
    // `*.example.com` covers `shop.example.com`.
    let covered = verdict_with(&[("*.example.com", wildcard.clone())]);
    assert_eq!(covered.state, ReachState::Reachable);

    // It does not cover a name two labels down.
    let deep = "api.shop.example.com";
    let facts = CertificateFacts::for_host(deep, &rows(&[("*.example.com", wildcard)]));
    assert_eq!(facts, CertificateFacts::default());
    assert_eq!(
        certificate(HOST, &facts, AddressSource::CustomDomain, &OWN_TLS, now()),
        Certificate::Missing { failure: None }
    );
}

#[test]
fn a_certificate_for_another_name_does_not_cover_it() {
    let verdict = verdict_with(&[
        ("www.example.com", stored("active", true, Some(60))),
        ("*.shop.example.com", stored("active", true, Some(60))),
    ]);
    assert_eq!(verdict.state, ReachState::NotReachable);
    assert_eq!(verdict.reason, "No certificate covers shop.example.com.");
}

#[test]
fn an_address_is_judged_by_a_certificate_its_visitors_may_be_given() {
    // The proxy answers with the exact row, unless the wildcard is
    // already in its memory for another name. With an expired exact
    // certificate and a valid wildcard, a visitor may get either: the
    // address is not called broken.
    let verdict = verdict_with(&[
        (HOST, stored("active", true, Some(-1))),
        ("*.example.com", stored("active", true, Some(60))),
    ]);
    assert_eq!(verdict.state, ReachState::Reachable);
    // The other way round too.
    let verdict = verdict_with(&[
        (HOST, stored("active", true, Some(60))),
        ("*.example.com", stored("active", true, Some(-1))),
    ]);
    assert_eq!(verdict.state, ReachState::Reachable);
    // Both expired: whichever is served, the visitor is kept out, and
    // the exact one is the one named.
    let verdict = verdict_with(&[
        (HOST, stored("active", true, Some(-1))),
        ("*.example.com", stored("active", true, Some(-30))),
    ]);
    assert_eq!(verdict.state, ReachState::NotReachable);
    assert_eq!(
        verdict.reason,
        "The certificate for shop.example.com expired on 5 December 2026."
    );
    // The exact one is the one a warning is about when both are fine.
    let mut failing = stored(domains::STATUS_ACTIVE_RENEWAL_FAILED, true, Some(3));
    failing.failure = Some("the order timed out".into());
    let verdict = verdict_with(&[
        (HOST, failing),
        ("*.example.com", stored("active", true, Some(60))),
    ]);
    assert_eq!(verdict.state, ReachState::Reachable);
    assert_eq!(verdict.findings.len(), 1);

    // An exact row with no certificate yet falls through to the wildcard.
    let verdict = verdict_with(&[
        (HOST, stored("pending", false, None)),
        ("*.example.com", stored("active", true, Some(60))),
    ]);
    assert_eq!(verdict.state, ReachState::Reachable);
}

#[test]
fn a_certificate_being_issued_is_checking_never_not_reachable() {
    for status in ISSUING {
        let mut fresh = stored(status, false, None);
        fresh.updated_at = now() - Duration::minutes(2);
        let verdict = verdict_with(&[(HOST, fresh)]);
        assert_eq!(verdict.state, ReachState::Checking, "{status}");
        assert_eq!(
            verdict.reason,
            "A certificate for shop.example.com is being issued."
        );
        assert_eq!(
            verdict.action.as_ref().map(|a| a.kind),
            Some(ActionKind::Wait)
        );
    }
    // A renewal running over an expired certificate, too.
    let mut renewing = stored("challenge_requested", true, Some(-1));
    renewing.updated_at = now() - Duration::minutes(2);
    assert_eq!(
        verdict_with(&[(HOST, renewing)]).state,
        ReachState::Checking
    );
}

#[test]
fn an_order_that_never_finished_is_said_after_its_window() {
    let mut stuck = stored("pending_dns", false, None);
    stuck.updated_at = now() - Duration::minutes(ISSUANCE_WINDOW_MINUTES + 1);
    let verdict = verdict_with(&[(HOST, stuck)]);
    assert_eq!(verdict.state, ReachState::NotReachable);
    assert_eq!(verdict.reason, "No certificate covers shop.example.com.");
}

#[test]
fn a_certificate_about_to_expire_whose_renewal_failed_is_reachable_with_a_warning() {
    let verdict = verdict_with(&[(HOST, stored("active_renewal_failed", true, Some(3)))]);
    assert_eq!(verdict.state, ReachState::Reachable);
    let message = "The certificate for shop.example.com expires on 9 December 2026 and its \
                   last renewal failed.";
    assert!(verdict.reason.ends_with(message), "{}", verdict.reason);
    assert_eq!(verdict.findings.len(), 1);
    assert_eq!(verdict.findings[0].kind, FindingKind::CertificateExpiring);
    assert_eq!(verdict.findings[0].level, FindingLevel::Warning);
    assert_eq!(verdict.findings[0].message, message);

    // With weeks left, a failed renewal is the certificate page's to say.
    let later = verdict_with(&[(HOST, stored("active_renewal_failed", true, Some(30)))]);
    assert_eq!(later, direct(AddressSource::CustomDomain));
    // Close to expiry with a renewal that has not failed is the normal
    // moment a renewal runs.
    let renewing = verdict_with(&[(HOST, stored("active", true, Some(3)))]);
    assert_eq!(renewing, direct(AddressSource::CustomDomain));
}

#[test]
fn a_generated_host_follows_how_the_install_serves_it() {
    let nothing = CertificateFacts::default();
    let generated =
        |install: &Install| certificate(HOST, &nothing, AddressSource::Generated, install, now());
    // On-demand TLS issues it when the name is first needed.
    let on_demand = |zone: &str| Install {
        on_demand: Some(zone.to_string()),
        ..OWN_TLS
    };
    assert_eq!(generated(&on_demand("example.com")), Certificate::Issuing);
    // Only for a name its zone admits. A zone kept from an earlier
    // preview domain admits none of the hosts generated since: no
    // order ever starts for them, so the certificate is missing, not
    // on its way.
    assert_eq!(
        generated(&on_demand("apps.example.org")),
        Certificate::Missing { failure: None }
    );
    assert_eq!(
        certificate(
            "deep.shop.example.com",
            &nothing,
            AddressSource::Generated,
            &on_demand("example.com"),
            now()
        ),
        Certificate::Missing { failure: None },
        "the zone admits its direct subdomains only"
    );
    // Linked over HTTPS with nothing to issue it: no certificate.
    assert_eq!(generated(&OWN_TLS), Certificate::Missing { failure: None });
    // Opened over plain HTTP, never redirected: not an HTTPS address.
    let plain = Install {
        generated: GeneratedHosts::PlainHttp,
        ..OWN_TLS
    };
    assert_eq!(generated(&plain), Certificate::PlainHttp);
    let verdict = direct(AddressSource::Generated);
    assert_eq!(judged(verdict.clone(), generated(&plain)), verdict);
    // And it stays one whatever is stored for its name: visitors open
    // it over plain HTTP, so an expired certificate breaks nothing.
    for stored in [
        stored("active", true, Some(-1)),
        stored("failed", false, None),
    ] {
        let facts = CertificateFacts::for_host(HOST, &rows(&[(HOST, stored.clone())]));
        assert_eq!(
            certificate(HOST, &facts, AddressSource::Generated, &plain, now()),
            Certificate::PlainHttp,
            "{stored:?}"
        );
        // The same certificate on an HTTPS address, or on a custom
        // domain of that install, is judged.
        assert_ne!(
            certificate(HOST, &facts, AddressSource::Generated, &OWN_TLS, now()),
            Certificate::PlainHttp
        );
        assert_ne!(
            certificate(HOST, &facts, AddressSource::CustomDomain, &plain, now()),
            Certificate::PlainHttp
        );
    }
    // Linked over plain HTTP with the proxy's default redirect: plain
    // HTTP until a certificate is stored for the name. From then on
    // the proxy sends visitors on to HTTPS, and an expired certificate
    // there keeps them out.
    let by_default = Install {
        generated: GeneratedHosts::HttpsWhenStored,
        ..OWN_TLS
    };
    assert_eq!(generated(&by_default), Certificate::PlainHttp);
    let with = |stored: StoredCertificate, name: &str| {
        let facts = CertificateFacts::for_host(HOST, &rows(&[(name, stored)]));
        certificate(HOST, &facts, AddressSource::Generated, &by_default, now())
    };
    assert_eq!(
        with(stored("failed", false, None), HOST),
        Certificate::PlainHttp,
        "a row without a certificate redirects nobody"
    );
    assert_eq!(
        with(stored("active", true, Some(60)), HOST),
        Certificate::Valid
    );
    assert!(matches!(
        with(stored("active", true, Some(-1)), HOST),
        Certificate::Expired { .. }
    ));
    assert!(matches!(
        with(stored("active", true, Some(-1)), "*.example.com"),
        Certificate::Expired { .. }
    ));
    // An on-demand attempt that failed is said.
    let failed = CertificateFacts {
        exact: Some(stored("on_demand_failed", false, None)),
        wildcard: None,
        added: None,
        listener: Listener::ControlPlane,
    };
    assert_eq!(
        certificate(
            HOST,
            &failed,
            AddressSource::Generated,
            &on_demand("example.com"),
            now()
        ),
        Certificate::Missing { failure: None }
    );
}

/// The settings an install is read with, through to the verdict: a
/// generated host with nothing stored is being issued only where the
/// proxy would start an order for it.
#[test]
fn a_generated_host_is_being_issued_only_where_on_demand_tls_issues_it() {
    let nothing = CertificateFacts::default();
    let verdict = |settings: &temps_config::AppSettings, host: &str| {
        let install = Install {
            on_demand: settings.on_demand_zone().ok(),
            ..OWN_TLS
        };
        certificate(host, &nothing, AddressSource::Generated, &install, now())
    };
    let missing = Certificate::Missing { failure: None };
    let mut settings = temps_config::AppSettings {
        preview_domain: "example.com".to_string(),
        external_url: Some("https://console.example.org".to_string()),
        ..temps_config::AppSettings::default()
    };
    settings.on_demand_tls.enabled = true;
    settings.on_demand_tls.zone = None;
    // The zone is the preview domain: its direct subdomains are issued.
    assert_eq!(verdict(&settings, HOST), Certificate::Issuing);
    assert_eq!(verdict(&settings, "deep.shop.example.com"), missing);
    // A zone that was set and kept while the preview domain changed
    // admits none of the hosts generated since.
    settings.on_demand_tls.zone = Some("apps.example.org".to_string());
    assert_eq!(verdict(&settings, HOST), missing);
    assert_eq!(
        verdict(&settings, "shop.apps.example.org"),
        Certificate::Issuing
    );
    // A console URL on this machine: nothing is issued at all.
    settings.on_demand_tls.zone = None;
    settings.external_url = Some("http://localhost:8080".to_string());
    assert_eq!(verdict(&settings, HOST), missing);
    // Switched off.
    settings.external_url = Some("https://console.example.org".to_string());
    settings.on_demand_tls.enabled = false;
    assert_eq!(verdict(&settings, HOST), missing);
}

#[test]
fn a_certificate_temps_does_not_serve_is_not_judged() {
    let resolution = at_this_server();
    // A tunnel host: TLS ends at the provider's edge.
    let mut tunnel = direct(AddressSource::TunnelHost);
    tunnel.way_in = Some("tunnel:homelab".into());
    assert!(!applies(&tunnel, &resolution, &OWN_TLS));
    // Behind a CDN, found by asking it.
    for way_in in ["cdn:cloudflare", "cdn:bunny", "forwarded"] {
        let mut fronted = direct(AddressSource::CustomDomain);
        fronted.way_in = Some(way_in.into());
        assert!(!applies(&fronted, &resolution, &OWN_TLS), "{way_in}");
    }
    // A record Temps manages that a CDN proxies resolves to the CDN.
    let mut managed = direct(AddressSource::Generated);
    managed.way_in = Some("direct".into());
    let cloudflare = Resolution::Ips(vec!["104.16.0.1".parse().expect("an address")]);
    assert!(!applies(&managed, &cloudflare, &OWN_TLS));
    assert!(applies(&managed, &resolution, &OWN_TLS));
    // A reverse proxy in front of Temps ends TLS for every address.
    let external = Install {
        external_tls: true,
        ..OWN_TLS
    };
    assert!(!applies(
        &direct(AddressSource::CustomDomain),
        &resolution,
        &external
    ));
    // A private address has checks of its own.
    let mut private = direct(AddressSource::CustomDomain);
    private.audience = Audience::TailnetUsers;
    private.way_in = Some("private:worker-1".into());
    assert!(!applies(&private, &resolution, &OWN_TLS));
}

#[test]
fn an_address_that_is_not_reachable_keeps_its_own_reason() {
    // A name that only opens on this computer stays what it was: a
    // missing certificate there is not what keeps visitors out.
    let mut local = direct(AddressSource::Generated);
    local.address = "shop-production.localho.st".into();
    local.way_in = None;
    local.state = ReachState::NotReachable;
    local.nothing_set_up = true;
    assert!(!applies(&local, &Resolution::Skipped, &OWN_TLS));

    let mut checking = direct(AddressSource::CustomDomain);
    checking.state = ReachState::Checking;
    assert!(!applies(&checking, &at_this_server(), &OWN_TLS));
}

// ── The whole environment ───────────────────────────────────────

#[test]
fn a_tunnel_host_ignores_what_is_stored_here() {
    // No certificate is stored for it, and none is needed: TLS ends at
    // the provider's edge.
    let mut tunnel = direct(AddressSource::TunnelHost);
    tunnel.address = "shop.tunnel.example.com".into();
    tunnel.way_in = Some("tunnel:homelab".into());
    let judged = vec![(tunnel.clone(), Resolution::Skipped)];
    assert!(!served_by_temps(&judged));
    assert_eq!(
        judge_all(judged, &OWN_TLS, &listeners(), &[], &HashMap::new(), now()),
        vec![tunnel]
    );
}

#[test]
fn an_address_behind_a_cdn_ignores_what_is_stored_here() {
    // An expired certificate is stored for the name, but visitors get
    // the CDN's.
    let mut fronted = direct(AddressSource::CustomDomain);
    fronted.way_in = Some("cdn:cloudflare".into());
    let stored = rows(&[(HOST, stored("active", true, Some(-30)))]);
    let judged = vec![(fronted.clone(), at_this_server())];
    assert_eq!(
        judge_all(
            judged,
            &OWN_TLS,
            &listeners(),
            &stored,
            &HashMap::new(),
            now()
        ),
        vec![fronted]
    );
}

#[test]
fn an_address_that_only_opens_on_this_computer_stays_local_only() {
    let mut local = direct(AddressSource::Generated);
    local.address = "shop-production.localho.st".into();
    local.way_in = None;
    local.state = ReachState::NotReachable;
    local.reason = "shop-production.localho.st only resolves to the computer it is opened \
                    on, so nobody else can reach it."
        .into();
    local.nothing_set_up = true;
    let judged = vec![(local.clone(), Resolution::Skipped)];
    assert!(!served_by_temps(&judged), "nothing is read for it");
    assert_eq!(
        judge_all(judged, &OWN_TLS, &listeners(), &[], &HashMap::new(), now()),
        vec![local]
    );
}

#[test]
fn each_address_of_an_environment_is_judged_by_its_own_certificate() {
    let mut generated = direct(AddressSource::Generated);
    generated.address = "shop-production.apps.example.com".into();
    let custom = direct(AddressSource::CustomDomain);
    let stored = rows(&[
        ("*.apps.example.com", stored("active", true, Some(60))),
        (HOST, stored("active", true, Some(-1))),
    ]);
    let judged = vec![
        (generated.clone(), at_this_server()),
        (custom, at_this_server()),
    ];
    assert!(served_by_temps(&judged));
    let judged = judge_all(
        judged,
        &OWN_TLS,
        &listeners(),
        &stored,
        &HashMap::new(),
        now(),
    );
    assert_eq!(judged[0], generated);
    assert_eq!(judged[1].state, ReachState::NotReachable);
}

#[test]
fn a_domain_that_was_just_added_is_checking_until_its_window_closes() {
    let judge = |added_minutes_ago: i64, stored: &[(&str, StoredCertificate)]| {
        let mut custom = direct(AddressSource::CustomDomain);
        custom.custom_domain_id = Some(7);
        let added = HashMap::from([(7, now() - Duration::minutes(added_minutes_ago))]);
        let judged = vec![(custom, at_this_server())];
        assert_eq!(custom_domains_judged(&judged, &OWN_TLS), [7]);
        judge_all(judged, &OWN_TLS, &listeners(), &rows(stored), &added, now()).remove(0)
    };
    // Nothing was asked for it yet: not an outage, and the way to ask.
    let fresh = judge(ISSUANCE_WINDOW_MINUTES - 1, &[]);
    assert_eq!(fresh.state, ReachState::Checking);
    assert_eq!(
        fresh.reason,
        "shop.example.com was just added and has no certificate yet."
    );
    assert_eq!(
        fresh.action.as_ref().and_then(|a| a.href.as_deref()),
        Some("/domains")
    );
    // Once the window closed, the missing certificate is said.
    let stale = judge(ISSUANCE_WINDOW_MINUTES, &[]);
    assert_eq!(stale.state, ReachState::NotReachable);
    assert_eq!(stale.reason, "No certificate covers shop.example.com.");
    // An attempt that already failed is said at once.
    let mut failed = stored("failed", false, None);
    failed.failure = Some("the order timed out".into());
    assert_eq!(judge(1, &[(HOST, failed)]).state, ReachState::NotReachable);
    // A wildcard that covers it serves it from the first minute.
    let covered = judge(1, &[("*.example.com", stored("active", true, Some(60)))]);
    assert_eq!(covered.state, ReachState::Reachable);
    // An expired one is not excused by the domain being new.
    let expired = judge(1, &[("*.example.com", stored("active", true, Some(-1)))]);
    assert_eq!(expired.state, ReachState::NotReachable);
}

#[test]
fn only_the_custom_domains_temps_serves_are_asked_when_they_were_added() {
    let mut served = direct(AddressSource::CustomDomain);
    served.custom_domain_id = Some(7);
    let mut tunnel = direct(AddressSource::CustomDomain);
    tunnel.custom_domain_id = Some(8);
    tunnel.way_in = Some("tunnel:homelab".into());
    let judged = vec![
        (served, at_this_server()),
        (tunnel, at_this_server()),
        (direct(AddressSource::Generated), at_this_server()),
    ];
    assert_eq!(custom_domains_judged(&judged, &OWN_TLS), [7]);
}

#[tokio::test]
async fn when_custom_domains_were_added_is_read_in_one_query_or_none() {
    use sea_orm::{DatabaseBackend, MockDatabase, Value};
    use std::collections::BTreeMap;
    let added = now() - Duration::minutes(3);
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![BTreeMap::from([
            ("id", Value::from(7)),
            ("created_at", Value::from(added)),
        ])]])
        .into_connection();
    // No custom domain: nothing is asked (the one prepared answer stays).
    assert!(custom_domains_added(&db, &[])
        .await
        .expect("no read")
        .is_empty());
    let read = custom_domains_added(&db, &[7]).await.expect("read");
    assert_eq!(read, HashMap::from([(7, added)]));
    assert_eq!(db.into_transaction_log().len(), 1);
}

#[test]
fn the_rows_read_are_each_name_and_the_wildcards_that_can_serve_it() {
    assert_eq!(
        names_to_read(&[
            "shop.example.com".to_string(),
            "www.example.com".to_string(),
            "localhost".to_string(),
        ]),
        [
            "*.example.com",
            "*.shop.example.com",
            "*.www.example.com",
            "localhost",
            "shop.example.com",
            "www.example.com"
        ]
    );
}

/// #2407: the proxy serves a name from the wildcard named after it when that
/// certificate lists the name (Temps orders `*.example.com` with
/// `example.com`), so the address is reachable without a certificate of its
/// own; a wildcard that does not list it leaves it uncovered.
#[test]
fn a_wildcard_that_lists_its_base_name_covers_it() {
    let mut listing = stored("active", true, Some(60));
    listing.lists_base_name = true;
    let covered = verdict_with(&[("*.shop.example.com", listing.clone())]);
    assert_eq!(covered, direct(AddressSource::CustomDomain));

    let omitting = verdict_with(&[("*.shop.example.com", stored("active", true, Some(60)))]);
    assert_eq!(omitting.state, ReachState::NotReachable);
    assert_eq!(omitting.reason, "No certificate covers shop.example.com.");

    // A covering wildcard that cannot answer leaves the base-name one to
    // answer, as in the proxy.
    let keyless = stored("failed", false, None);
    let facts = CertificateFacts::for_host(
        HOST,
        &rows(&[("*.example.com", keyless), ("*.shop.example.com", listing)]),
    );
    assert!(facts.wildcard.as_ref().is_some_and(|row| row.served));
}

/// The proxy serves a stored exact row before the base-name wildcard, so an
/// expired exact certificate is what visitors get even when a valid wildcard
/// lists the name: the address is judged by the exact one.
#[test]
fn a_base_name_wildcard_does_not_hide_an_expired_exact_certificate() {
    let expired = stored("active", true, Some(-3));
    let mut listing = stored("active", true, Some(60));
    listing.lists_base_name = true;
    let both = verdict_with(&[
        (HOST, expired.clone()),
        ("*.shop.example.com", listing.clone()),
    ]);
    assert_eq!(both, verdict_with(&[(HOST, expired)]));
    assert_ne!(both.state, ReachState::Reachable);

    // With no servable exact row, the wildcard still answers.
    let keyless = stored("failed", false, None);
    let facts = CertificateFacts::for_host(
        HOST,
        &rows(&[(HOST, keyless), ("*.shop.example.com", listing)]),
    );
    assert!(facts.wildcard.is_some());
}

/// A worker is never sent a wildcard key, so a base-name wildcard does not
/// cover an address a worker serves.
#[test]
fn a_base_name_wildcard_does_not_cover_an_address_on_a_worker() {
    let mut listing = stored("active", true, Some(60));
    listing.lists_base_name = true;
    let there = judge_all(
        vec![(on_the_worker(AddressSource::CustomDomain), at_the_worker())],
        &OWN_TLS,
        &listeners(),
        &rows(&[("*.shop.example.com", listing)]),
        &HashMap::new(),
        now(),
    )
    .remove(0);
    assert_eq!(there.state, ReachState::NotReachable);
}

#[test]
fn how_generated_hosts_are_opened_follows_the_links_and_the_environment() {
    let plain = Some("http://temps.example.com");
    assert_eq!(
        generated_hosts(plain, None),
        GeneratedHosts::HttpsWhenStored
    );
    // With no console URL the proxy sends every app on to HTTPS, stored
    // certificate or not, unless the environment says never to.
    assert_eq!(generated_hosts(None, None), GeneratedHosts::Https);
    assert_eq!(generated_hosts(Some("  "), None), GeneratedHosts::Https);
    assert_eq!(
        generated_hosts(None, Some(false)),
        GeneratedHosts::PlainHttp
    );
    assert_eq!(
        generated_hosts(plain, Some(false)),
        GeneratedHosts::PlainHttp
    );
    assert_eq!(generated_hosts(plain, Some(true)), GeneratedHosts::Https);
    // Linked over HTTPS, they are HTTPS addresses whatever it says.
    let https = Some("https://temps.example.com");
    assert_eq!(generated_hosts(https, Some(false)), GeneratedHosts::Https);
    assert_eq!(generated_hosts(https, None), GeneratedHosts::Https);
}

#[test]
fn the_wildcard_being_issued_is_checking_too() {
    // No row for the name itself, and an order for the wildcard that
    // covers it started two minutes ago.
    let mut order = stored("pending_dns", false, None);
    order.updated_at = now() - Duration::minutes(2);
    let verdict = verdict_with(&[("*.example.com", order.clone())]);
    assert_eq!(verdict.state, ReachState::Checking);
    // Past its window, the missing certificate is said.
    order.updated_at = now() - Duration::minutes(ISSUANCE_WINDOW_MINUTES + 1);
    let verdict = verdict_with(&[("*.example.com", order.clone())]);
    assert_eq!(verdict.state, ReachState::NotReachable);
    // A valid certificate for the name is what counts, whatever the
    // wildcard's order does.
    order.updated_at = now() - Duration::minutes(2);
    let verdict = verdict_with(&[
        (HOST, stored("active", true, Some(60))),
        ("*.example.com", order),
    ]);
    assert_eq!(verdict, direct(AddressSource::CustomDomain));
}

/// A worker's direct ingress is only ever sent the certificate named
/// exactly like an address it serves: route sync refuses to export a
/// wildcard key to a worker. The same rows that make an address
/// reachable on the control plane leave it without a certificate there.
#[test]
fn a_worker_is_judged_by_the_certificate_named_for_the_address_alone() {
    let judge = |resolution: Resolution, stored: &[(&str, StoredCertificate)]| {
        let verdict = match &resolution {
            at if *at == at_the_worker() => on_the_worker(AddressSource::CustomDomain),
            _ => direct(AddressSource::CustomDomain),
        };
        judge_all(
            vec![(verdict, resolution)],
            &OWN_TLS,
            &listeners(),
            &rows(stored),
            &HashMap::new(),
            now(),
        )
        .remove(0)
    };
    let wildcard = ("*.example.com", stored("active", true, Some(60)));

    // Only the wildcard covers it: the control plane serves that one.
    let here = judge(at_this_server(), std::slice::from_ref(&wildcard));
    assert_eq!(here.state, ReachState::Reachable);
    // The worker is never given it, and the reason says so.
    let there = judge(at_the_worker(), std::slice::from_ref(&wildcard));
    assert_eq!(there.state, ReachState::NotReachable);
    assert_eq!(
        there.reason,
        "No certificate is stored for shop.example.com itself. A wildcard certificate \
         covers it, but the worker that serves shop.example.com is only given a \
         certificate issued for that exact name."
    );
    assert_eq!(
        there.action.as_ref().and_then(|a| a.href.as_deref()),
        Some(CERTIFICATES_PATH)
    );

    // A valid wildcard does not hide the expired certificate the worker
    // answers with.
    let expired = (HOST, stored("active", true, Some(-6)));
    let here = judge(at_this_server(), &[expired.clone(), wildcard.clone()]);
    assert_eq!(here.state, ReachState::Reachable);
    let there = judge(at_the_worker(), &[expired, wildcard.clone()]);
    assert_eq!(there.state, ReachState::NotReachable);
    assert_eq!(
        there.reason,
        "The certificate for shop.example.com expired on 30 November 2026."
    );

    // With its own valid certificate the worker serves it.
    let own = (HOST, stored("active", true, Some(60)));
    let there = judge(at_the_worker(), &[own, wildcard.clone()]);
    assert_eq!(there, on_the_worker(AddressSource::CustomDomain));

    // An order for the wildcard brings the worker nothing; one for the
    // name itself does.
    let mut order = stored("pending_dns", false, None);
    order.updated_at = now() - Duration::minutes(2);
    let there = judge(at_the_worker(), &[("*.example.com", order.clone())]);
    assert_eq!(there.state, ReachState::NotReachable);
    assert_eq!(there.reason, "No certificate covers shop.example.com.");
    let there = judge(at_the_worker(), &[(HOST, order), wildcard.clone()]);
    assert_eq!(there.state, ReachState::Checking);

    // A failed attempt for the name itself is what to look at, even
    // with a wildcard stored.
    let mut failed = stored("failed", false, None);
    failed.failure = Some("the name did not resolve".into());
    let there = judge(at_the_worker(), &[(HOST, failed), wildcard]);
    assert_eq!(
        there.reason,
        "No certificate covers shop.example.com. The last attempt to issue one failed: \
         the name did not resolve"
    );
}

/// A worker is sent a certificate only while its row's status is one
/// that serves. The control plane's proxy keeps answering with a stored
/// certificate whatever the status of its row.
#[test]
fn a_worker_is_sent_a_certificate_only_while_its_row_serves() {
    let with = |listener: Listener, status: &str| {
        let facts =
            CertificateFacts::for_host(HOST, &rows(&[(HOST, stored(status, true, Some(60)))]))
                .served_from(listener);
        certificate(HOST, &facts, AddressSource::CustomDomain, &OWN_TLS, now())
    };
    for serving in domains::CERT_SERVING_STATUSES {
        assert_eq!(
            with(Listener::Worker, serving),
            Certificate::Valid,
            "{serving}"
        );
    }
    // An order that failed long ago, with the earlier certificate kept.
    assert_eq!(with(Listener::ControlPlane, "failed"), Certificate::Valid);
    assert_eq!(
        with(Listener::Worker, "failed"),
        Certificate::Missing { failure: None }
    );
}

/// A worker issues no certificate on demand and never sends plain HTTP
/// on to HTTPS: its generated host is an HTTPS address only when the
/// install links generated hosts over HTTPS.
#[test]
fn a_generated_host_on_a_worker_follows_how_the_worker_serves_it() {
    let nothing = |listener: Listener| CertificateFacts::default().served_from(listener);
    let judge = |listener: Listener, install: &Install| {
        certificate(
            HOST,
            &nothing(listener),
            AddressSource::Generated,
            install,
            now(),
        )
    };
    // Linked over HTTPS, in the zone on-demand TLS issues in: the
    // control plane gets it a certificate at the first visit, a worker
    // never does.
    let on_demand = Install {
        on_demand: Some("example.com".into()),
        ..OWN_TLS
    };
    assert_eq!(
        judge(Listener::ControlPlane, &on_demand),
        Certificate::Issuing
    );
    assert_eq!(
        judge(Listener::Worker, &on_demand),
        Certificate::Missing { failure: None }
    );
    // Linked over plain HTTP on an install whose proxy sends every app
    // on to HTTPS: the worker answers plain HTTP as it is.
    let redirected = Install {
        generated: GeneratedHosts::Https,
        generated_links_https: false,
        ..OWN_TLS
    };
    assert_eq!(
        judge(Listener::ControlPlane, &redirected),
        Certificate::Missing { failure: None }
    );
    assert_eq!(judge(Listener::Worker, &redirected), Certificate::PlainHttp);
    // An expired certificate stored for it changes nothing there.
    let expired =
        CertificateFacts::for_host(HOST, &rows(&[(HOST, stored("active", true, Some(-1)))]))
            .served_from(Listener::Worker);
    assert_eq!(
        certificate(HOST, &expired, AddressSource::Generated, &redirected, now()),
        Certificate::PlainHttp
    );
    // A custom domain is HTTPS wherever it is served.
    assert!(matches!(
        certificate(
            HOST,
            &expired,
            AddressSource::CustomDomain,
            &redirected,
            now()
        ),
        Certificate::Expired { .. }
    ));

    // The same rule when what is stored could not be read: the plain
    // HTTP host stays reachable, the HTTPS one cannot be told about.
    let judged = || vec![(on_the_worker(AddressSource::Generated), at_the_worker())];
    assert_eq!(
        unread(judged(), Some(&redirected), &listeners())[0].state,
        ReachState::Reachable
    );
    assert_eq!(
        unread(judged(), Some(&OWN_TLS), &listeners())[0].state,
        ReachState::Unknown
    );
}

/// Which listener an address is served by is read from where its DNS
/// points, as the address was called reachable: the control plane when
/// the answer names both, and when it names no listener of Temps' own.
#[test]
fn the_listener_is_the_one_dns_points_at() {
    let ips = |addresses: &[&str]| {
        Resolution::Ips(
            addresses
                .iter()
                .map(|ip| ip.parse().expect("an address"))
                .collect(),
        )
    };
    let listeners = listeners();
    assert_eq!(
        Listener::of(&at_this_server(), &listeners),
        Listener::ControlPlane
    );
    assert_eq!(Listener::of(&at_the_worker(), &listeners), Listener::Worker);
    assert_eq!(
        Listener::of(&ips(&["203.0.113.20", "203.0.113.7"]), &listeners),
        Listener::ControlPlane
    );
    assert_eq!(
        Listener::of(&ips(&["198.51.100.9"]), &listeners),
        Listener::ControlPlane
    );
    assert_eq!(
        Listener::of(&Resolution::Skipped, &listeners),
        Listener::ControlPlane
    );
    assert_eq!(Listener::of(&at_the_worker(), &[]), Listener::ControlPlane);
}

#[test]
fn a_signed_in_address_served_here_is_judged_by_its_certificate() {
    let mut signed_in = direct(AddressSource::CustomDomain);
    signed_in.audience = Audience::SignedIn;
    assert!(applies(&signed_in, &at_this_server(), &OWN_TLS));
    // Its gate could not be checked: the request for it failed, which
    // an expired certificate causes. The certificate says why.
    signed_in.state = ReachState::Unknown;
    signed_in.reason = "The sign-in could not be checked.".into();
    let expired = rows(&[(HOST, stored("active", true, Some(-1)))]);
    let judged_all = |stored: &[(String, StoredCertificate)], verdict: &AddressReachability| {
        judge_all(
            vec![(verdict.clone(), at_this_server())],
            &OWN_TLS,
            &listeners(),
            stored,
            &HashMap::new(),
            now(),
        )
        .remove(0)
    };
    let verdict = judged_all(&expired, &signed_in);
    assert_eq!(verdict.state, ReachState::NotReachable);
    assert!(verdict.reason.contains("expired"), "{}", verdict.reason);
    // With a valid certificate, the gate's answer stands.
    let valid = rows(&[(HOST, stored("active", true, Some(60)))]);
    assert_eq!(judged_all(&valid, &signed_in), signed_in);
    // A gate that answered wrongly is what the address reports.
    signed_in.state = ReachState::NotReachable;
    assert!(!applies(&signed_in, &at_this_server(), &OWN_TLS));
    assert_eq!(judged_all(&expired, &signed_in), signed_in);
    // A public address Temps cannot tell about is left alone.
    let mut public = direct(AddressSource::CustomDomain);
    public.state = ReachState::Unknown;
    assert!(!applies(&public, &at_this_server(), &OWN_TLS));
}

#[test]
fn certificates_that_could_not_be_read_leave_the_address_undecided() {
    let custom = direct(AddressSource::CustomDomain);
    let mut tunnel = direct(AddressSource::TunnelHost);
    tunnel.way_in = Some("tunnel:homelab".into());
    let generated = direct(AddressSource::Generated);
    let judged = || {
        vec![
            (custom.clone(), at_this_server()),
            (tunnel.clone(), at_this_server()),
            (generated.clone(), at_this_server()),
        ]
    };
    // Reachable would end an outage its certificate opened.
    let unread_all = unread(judged(), None, &listeners());
    assert_eq!(unread_all[0].state, ReachState::Unknown);
    assert!(
        unread_all[0]
            .reason
            .ends_with("could not be read just now."),
        "{}",
        unread_all[0].reason
    );
    // What is not judged by a certificate stays as it was.
    assert_eq!(unread_all[1], tunnel);
    assert_eq!(unread_all[2].state, ReachState::Unknown);
    let plain = Install {
        generated: GeneratedHosts::PlainHttp,
        ..OWN_TLS
    };
    let unread_plain = unread(judged(), Some(&plain), &listeners());
    assert_eq!(unread_plain[0].state, ReachState::Unknown);
    assert_eq!(unread_plain[2], generated, "opened over plain HTTP");
    let in_front = Install {
        external_tls: true,
        ..OWN_TLS
    };
    assert_eq!(
        unread(judged(), Some(&in_front), &listeners()),
        vec![custom.clone(), tunnel.clone(), generated.clone()]
    );
}

#[test]
fn generated_hosts_are_https_when_the_console_url_is() {
    assert!(generated_hosts_use_https(Some("https://temps.example.com")));
    assert!(generated_hosts_use_https(Some("temps.example.com")));
    assert!(!generated_hosts_use_https(Some("http://temps.example.com")));
    assert!(!generated_hosts_use_https(Some("  ")));
    assert!(!generated_hosts_use_https(None));
}

// ── What is stored ──────────────────────────────────────────────

/// The read against a real database: `served` is true only for a row
/// holding both a certificate and its key, and neither is fetched.
#[tokio::test]
async fn stored_certificates_say_which_rows_can_be_served() {
    use sea_orm::{ActiveModelTrait, Set};
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("no container runtime; skipping: {error}");
            return;
        }
        Err(error) => panic!("could not prepare the test database: {error}"),
    };
    let db = test_db.connection_arc();
    let expires = now() - Duration::days(1);
    let row = |name: &str, certificate: Option<&str>, key: Option<&str>| domains::ActiveModel {
        domain: Set(name.to_string()),
        certificate: Set(certificate.map(str::to_string)),
        private_key: Set(key.map(str::to_string)),
        expiration_time: Set(Some(expires)),
        status: Set("active".to_string()),
        is_wildcard: Set(name.starts_with("*.")),
        verification_method: Set("http".to_string()),
        last_error: Set(Some("the order timed out".to_string())),
        ..Default::default()
    };
    for model in [
        row("shop.example.com", Some("CERT"), Some("KEY")),
        row("*.example.com", Some("CERT"), None),
        row("other.example.org", Some("CERT"), Some("KEY")),
    ] {
        model.insert(db.as_ref()).await.expect("a domain row");
    }

    // Base-name wildcards: one whose certificate lists the base name, one
    // whose certificate does not.
    let certificate_for = |names: &[&str]| {
        let sans: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let ca = temps_core::node_pki::generate_cluster_ca().expect("cluster CA");
        let csr = temps_core::node_pki::generate_node_keypair_csr(names[0], &sans).expect("csr");
        temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
            .expect("sign")
            .cert_pem
    };
    let listing = certificate_for(&["*.shop.example.com", "shop.example.com"]);
    let omitting = certificate_for(&["*.www.example.com"]);
    for model in [
        row("*.shop.example.com", Some(&listing), Some("KEY")),
        row("*.www.example.com", Some(&omitting), Some("KEY")),
    ] {
        model.insert(db.as_ref()).await.expect("a domain row");
    }
    let base_names = stored_certificates(
        db.as_ref(),
        &[
            "shop.example.com".to_string(),
            "www.example.com".to_string(),
        ],
    )
    .await
    .expect("read");
    let lists = |name: &str| {
        base_names
            .iter()
            .find(|(row, _)| row == name)
            .map(|(_, row)| row.lists_base_name)
    };
    assert_eq!(lists("*.shop.example.com"), Some(true));
    assert_eq!(lists("*.www.example.com"), Some(false));
    assert_eq!(lists("shop.example.com"), Some(false));

    let mut rows = stored_certificates(db.as_ref(), &["shop.example.com".to_string()])
        .await
        .expect("read");
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        ["*.example.com", "*.shop.example.com", "shop.example.com"]
    );
    assert!(!rows[0].1.served, "a certificate without its key");
    assert!(rows[1].1.served);
    assert_eq!(rows[1].1.expires, Some(expires));
    assert_eq!(rows[1].1.failure.as_deref(), Some("the order timed out"));

    // The certificate that is served is the exact one, and it expired.
    let facts = CertificateFacts::for_host("shop.example.com", &rows);
    assert_eq!(
        certificate(HOST, &facts, AddressSource::CustomDomain, &OWN_TLS, now()),
        Certificate::Expired { on: expires }
    );
}
