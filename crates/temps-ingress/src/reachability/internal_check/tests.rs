// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::{Arc, Mutex};

use reqwest::header::HeaderValue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::super::compute::{address_reachability, AddressFacts, AddressInput};
use super::super::model::AddressSource;
use super::*;

const KEY: &str = "test-key";
const HOST: &str = "app.example.test";
const LAN: &str = "192.168.1.20";
const OTHER_LAN: &str = "192.168.1.99";
const TAILNET: &str = "100.64.0.7";

fn ip(value: &str) -> IpAddr {
    value.parse().expect("test IP")
}

fn targets() -> Targets {
    Targets {
        own: vec![ip(LAN), ip(TAILNET), ip("127.0.0.1")],
        link: LinkBase {
            https: false,
            port: Some(8080),
        },
        http_port: 8080,
        https_port: None,
        asleep: false,
    }
}

fn input(host: &str) -> AddressInput {
    AddressInput {
        address: host.to_string(),
        audience: Audience::Public,
        source: AddressSource::CustomDomain,
        custom_domain_id: Some(1),
        private: None,
    }
}

/// What reachability says of `host` before this check, from its DNS alone.
fn verdict(host: &str, ips: &[&str]) -> (AddressReachability, Resolution) {
    let resolution = Resolution::Ips(ips.iter().map(|value| ip(value)).collect());
    let verdict = address_reachability(
        &AddressFacts {
            input: input(host),
            tunnel: None,
            resolution: resolution.clone(),
            temps_managed_dns: false,
            private: None,
        },
        &[],
        true,
        "production",
    );
    (verdict, resolution)
}

/// The verdict once the check found `probe`.
fn after(host: &str, ips: &[&str], probe: InternalProbe) -> AddressReachability {
    let (verdict, resolution) = verdict(host, ips);
    assert!(applies(&verdict, true), "{host} is one the check is for");
    let asked = question(host, Audience::Public, &resolution, &targets()).expect("a question");
    assert!(asked.is_ok(), "{asked:?}");
    judged(verdict, asked, Some(probe))
}

fn opens(url: &str) -> InternalProbe {
    InternalProbe::Opens { url: url.into() }
}

// ── What is asked ───────────────────────────────────────────────────────────

/// A private DNS name, a name under a wildcard on a private address, split
/// DNS (this server gets the inside answer) and an address with its IP in
/// the name all resolve to a LAN address of this server, and are asked there.
#[test]
fn a_name_that_resolves_to_this_servers_lan_address_is_asked() {
    for host in [
        HOST,
        "app-production.apps.example.test",
        "app.192.168.1.20.sslip.example",
        LAN,
    ] {
        let asked = question(
            host,
            Audience::Public,
            &Resolution::Ips(vec![ip(LAN)]),
            &targets(),
        )
        .expect("asked")
        .expect("dialed");
        assert_eq!(asked.ips, vec![ip(LAN)]);
        assert_eq!(asked.extent(), ReachExtent::Network);
        assert_eq!(asked.urls[0], format!("http://{host}:8080/"));
    }
}

/// A tailnet name on this server's own tailnet address is on a network too.
#[test]
fn a_tailnet_address_of_this_server_is_a_network() {
    let asked = question(
        "server.tailnet.example",
        Audience::Public,
        &Resolution::Ips(vec![ip(TAILNET)]),
        &targets(),
    )
    .expect("asked")
    .expect("dialed");
    assert_eq!(asked.extent(), ReachExtent::Network);
}

/// A project member picks the names. One that resolves to another machine,
/// to a worker's address, to this network's metadata service or to anything
/// else that is not this server is never dialed.
#[test]
fn an_address_that_is_not_this_servers_is_never_dialed() {
    for other in [
        OTHER_LAN,
        "10.0.0.5",
        "169.254.169.254",
        "0.0.0.0",
        "fd00::9",
        "::ffff:10.0.0.5",
    ] {
        let asked = question(
            HOST,
            Audience::Public,
            &Resolution::Ips(vec![ip(other)]),
            &targets(),
        );
        assert_eq!(
            asked,
            Some(Err(
                "it does not point at an address of this server, so Temps did not open it".into()
            )),
            "{other}"
        );
    }
    // Among several answers only this server's own is dialed.
    let mixed = question(
        HOST,
        Audience::Public,
        &Resolution::Ips(vec![ip(OTHER_LAN), ip(LAN)]),
        &targets(),
    )
    .expect("asked")
    .expect("dialed");
    assert_eq!(mixed.ips, vec![ip(LAN)]);
    assert!(mixed.elsewhere, "and the other is known not to be asked");
}

/// A name that resolves to loopback and to this server's LAN address: only
/// the LAN address is dialed, so an app that listens on loopback alone is
/// never reported as open on the network.
#[test]
fn loopback_does_not_answer_for_the_network() {
    let (before, resolution) = verdict(HOST, &["127.0.0.1", LAN]);
    let asked = question(HOST, Audience::Public, &resolution, &targets())
        .expect("asked")
        .expect("dialed");
    assert_eq!(asked.ips, vec![ip(LAN)]);
    assert_eq!(asked.extent(), ReachExtent::Network);
    assert!(!asked.elsewhere, "both are this server's");

    let url = "http://app.example.test:8080/".to_string();
    let found = judged(
        before,
        Ok(asked),
        Some(InternalProbe::Fails(Failure::Silent { url })),
    );
    assert_eq!(found.state, ReachState::NotReachable);
    assert!(
        found
            .reason
            .ends_with("not the loopback one it also resolves to."),
        "{}",
        found.reason
    );
}

/// Link-local addresses are on this server's interfaces as well, and are
/// not addresses a name should be opened at.
#[test]
fn a_link_local_address_is_not_dialed_even_when_it_is_this_servers() {
    let mut own = targets();
    own.own.push(ip("169.254.10.1"));
    assert!(matches!(
        question(
            HOST,
            Audience::Public,
            &Resolution::Ips(vec![ip("169.254.10.1")]),
            &own
        ),
        Some(Err(_))
    ));
}

/// A public answer among them: whether the address is open is a question
/// for the public checks.
#[test]
fn a_public_answer_is_not_this_checks() {
    for resolution in [
        Resolution::Ips(vec![ip("93.184.215.14")]),
        Resolution::Ips(vec![ip(LAN), ip("93.184.215.14")]),
        Resolution::NoRecord,
        Resolution::Skipped,
        Resolution::Failed("timed out".into()),
    ] {
        assert_eq!(
            question(HOST, Audience::Public, &resolution, &targets()),
            None,
            "{resolution:?}"
        );
    }
}

/// `localho.st` is an ordinary name: without a lookup that answers, nothing
/// is claimed about it, not even on this computer.
#[test]
fn localho_st_has_to_resolve_and_localhost_does_not() {
    assert!(!is_localhost_name("app.localho.st"));
    assert!(is_localhost_name("localhost"));
    assert!(is_localhost_name("app.localhost."));
    assert!(!is_localhost_name("notlocalhost"));
    assert!(matches!(
        question(
            "app.localho.st",
            Audience::Public,
            &Resolution::NoRecord,
            &targets()
        ),
        Some(Err(why)) if why.contains("did not resolve")
    ));
    let asked = question(
        "app.localho.st",
        Audience::Public,
        &Resolution::Ips(vec![ip("127.0.0.1")]),
        &targets(),
    )
    .expect("asked")
    .expect("dialed");
    assert_eq!(asked.extent(), ReachExtent::ThisComputer);
}

/// A `localhost` name is both loopback addresses: an app that listens on the
/// IPv6 one only opens at it.
#[tokio::test]
async fn a_localhost_name_opens_on_either_loopback_address() {
    assert_eq!(localhost_resolution(HOST), None);
    assert_eq!(localhost_resolution("app.localho.st"), None);
    let Ok(listener) = TcpListener::bind("[::1]:0").await else {
        eprintln!("skipped: this machine has no IPv6 loopback");
        return;
    };
    let port = listener.local_addr().expect("address").port();
    serve_on(listener, |_| {
        reply("200 OK", &format!("{SOURCE}: application\r\n"))
    });
    let host = "app.localhost";
    let resolution = localhost_resolution(host).expect("a localhost name");
    let mut asked = question(host, Audience::Public, &resolution, &targets())
        .expect("asked")
        .expect("dialed");
    assert_eq!(asked.extent(), ReachExtent::ThisComputer);
    let url = format!("http://{host}:{port}/");
    asked.urls = vec![url.clone()];
    assert_eq!(
        probe(&asked, KEY, ProbeMode::Cached).await,
        InternalProbe::Opens { url }
    );
}

/// An environment that fell asleep after the check decided to look: the
/// proxy says so instead of waking it, and nothing is claimed.
#[tokio::test]
async fn an_environment_that_fell_asleep_is_not_checked() {
    let (port, heads) = serve(|_| {
        reply(
            "503 Service Unavailable",
            &format!("{SOURCE}: asleep\r\n{TEMPS_ANSWER_HEADER}: 1\r\n"),
        )
    })
    .await;
    let urls = vec![
        format!("http://{HOST}:{port}/"),
        format!("http://{HOST}:{port}/other"),
    ];
    let found = probe(&at(urls), KEY, ProbeMode::Fresh).await;
    assert_eq!(found, InternalProbe::Asleep);
    assert_eq!(heads.lock().expect("heads").len(), 1, "asked once");

    let verdict = after(HOST, &[LAN], InternalProbe::Asleep);
    let internal = verdict.internal.expect("said");
    assert_eq!(internal.state, InternalState::NotChecked);
    assert!(internal.reason.contains("asleep"), "{}", internal.reason);
}

/// The fix the console shows as a button is named like one.
#[test]
fn a_missing_sign_in_is_fixed_by_a_button_with_a_short_name() {
    let url = "http://app.example.test/".to_string();
    let action = Failure::NoSignIn { url }.action().expect("a fix");
    assert_eq!(action.kind, ActionKind::MakeReachable);
    assert!(
        action.label.split_whitespace().count() <= 3,
        "{}",
        action.label
    );
}

/// The link people click is asked first; the other listeners follow, each
/// once. With the console on its own port, the external URL's port is not
/// where apps are served, and the proxy's port is still asked.
#[test]
fn the_link_is_asked_first_and_then_only_this_instances_ports() {
    let mut on_https = targets();
    on_https.link = LinkBase {
        https: true,
        port: None,
    };
    on_https.https_port = Some(8443);
    assert_eq!(
        candidate_urls(HOST, &on_https),
        vec![
            "https://app.example.test/",
            "https://app.example.test:8443/",
            "http://app.example.test/",
            "http://app.example.test:8080/",
        ]
    );
    let mut console_port = targets();
    console_port.link.port = Some(8081);
    assert_eq!(
        candidate_urls(HOST, &console_port),
        vec![
            "http://app.example.test:8081/",
            "https://app.example.test/",
            "http://app.example.test/",
            "http://app.example.test:8080/",
        ]
    );
    assert_eq!(url_of(false, "fd00::7", 8080), "http://[fd00::7]:8080/");
}

/// Only addresses anyone (or anyone who signs in) may open are asked, only
/// with something deployed, and never one already known to be public.
#[test]
fn the_check_is_for_deployed_addresses_that_are_not_known_to_be_public() {
    let (unknown, _) = verdict(HOST, &[LAN]);
    assert!(applies(&unknown, true));
    assert!(!applies(&unknown, false));
    for state in [ReachState::Reachable, ReachState::Checking] {
        let mut other = unknown.clone();
        other.state = state;
        assert!(!applies(&other, true), "{state:?}");
    }
    for audience in [
        Audience::Private,
        Audience::TailnetUsers,
        Audience::Unsupported,
    ] {
        let mut other = unknown.clone();
        other.audience = audience;
        assert!(!applies(&other, true), "{audience:?}");
    }
}

// ── What an answer means ────────────────────────────────────────────────────

fn answered(headers: &[(&'static str, &'static str)], redirect: bool, signed_in: bool) -> Answer {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(*name, HeaderValue::from_static(value));
    }
    classify("http://app.example.test/", HOST, signed_in, redirect, &map)
}

const SOURCE: &str = probe_auth::RESPONSE_SOURCE_HEADER;

#[test]
fn only_this_instances_proxy_can_say_the_app_answered() {
    for source in ["application", "no-static-file", "sign-in", "password"] {
        let headers: &[_] = &[(SOURCE, source), (TEMPS_ANSWER_HEADER, "1")];
        assert!(
            matches!(answered(headers, false, false), Answer::Opens),
            "{source}"
        );
    }
    assert!(matches!(
        answered(&[], false, false),
        Answer::Fails(Failure::AnotherApp { .. })
    ));
    assert!(matches!(
        answered(&[(SOURCE, "no-route")], false, false),
        Answer::Fails(Failure::NoRoute { .. })
    ));
    assert!(matches!(
        answered(&[(SOURCE, "no-backend")], false, false),
        Answer::Fails(Failure::NoBackend { .. })
    ));
    for headers in [
        &[(SOURCE, "platform")][..],
        &[(TEMPS_ANSWER_HEADER, "1")][..],
    ] {
        assert!(matches!(
            answered(headers, false, false),
            Answer::Fails(Failure::Console { .. })
        ));
    }
    for source in ["access-rules", "rate-limit", "shield", "edge-rule"] {
        let headers = [(SOURCE, source)];
        assert!(
            matches!(answered(&headers, false, false), Answer::Refused(_)),
            "{source}"
        );
    }
    assert!(matches!(
        answered(
            &[
                (TEMPS_ANSWER_HEADER, "1"),
                (PRIVATE_INGRESS_HEADER, "no-route")
            ],
            false,
            false
        ),
        Answer::Fails(Failure::NoRoute { .. })
    ));
}

/// An address for people who sign in is right only with the sign-in there.
#[test]
fn a_signed_in_address_needs_its_sign_in() {
    assert!(matches!(
        answered(&[(SOURCE, "sign-in")], false, true),
        Answer::Opens
    ));
    assert!(matches!(
        answered(&[(SOURCE, "application")], false, true),
        Answer::Fails(Failure::NoSignIn { .. })
    ));
}

#[test]
fn only_a_redirect_to_https_on_the_same_host_is_followed() {
    let redirect =
        |to: &'static str| answered(&[(TEMPS_ANSWER_HEADER, "1"), ("location", to)], true, false);
    assert!(matches!(
        redirect("https://app.example.test/"),
        Answer::UseHttps(url) if url == "https://app.example.test/"
    ));
    assert!(matches!(
        redirect("https://APP.example.test:8443/somewhere?else"),
        Answer::UseHttps(url) if url == "https://app.example.test:8443/"
    ));
    for elsewhere in [
        "https://other.example.test/",
        "http://app.example.test:9000/",
        "http://10.0.0.5/",
        "ftp://app.example.test/",
        "/login",
    ] {
        assert!(
            matches!(
                redirect(elsewhere),
                Answer::Fails(Failure::Redirects { .. })
            ),
            "{elsewhere}"
        );
    }
    // Another server's redirect is not even looked at.
    assert!(matches!(
        answered(&[("location", "https://app.example.test/")], true, false),
        Answer::Fails(Failure::AnotherApp { .. })
    ));
}

// ── The verdict ─────────────────────────────────────────────────────────────

/// It opens on the network, and nothing more is claimed: not the internet
/// (`state`), not other networks, not VPN clients.
#[test]
fn an_address_that_opens_on_the_lan_is_reachable_on_the_network_only() {
    let found = after(HOST, &[LAN], opens("http://app.example.test:8080/"));

    assert_eq!(
        found.state,
        ReachState::Unknown,
        "not open from the internet"
    );
    let internal = found.internal.as_ref().expect("checked");
    assert_eq!(internal.state, InternalState::Reachable);
    assert_eq!(internal.extent, Some(ReachExtent::Network));
    assert_eq!(
        internal.url.as_deref(),
        Some("http://app.example.test:8080/")
    );
    assert_eq!(found.reach_extent(), Some(ReachExtent::Network));
    assert_eq!(
        found.reason,
        "app.example.test opens on this server's network (192.168.0.0/16): Temps opened \
         http://app.example.test:8080/ from the server. Other networks and VPN clients were \
         not checked, and its DNS here gives no address for the internet."
    );
    assert_eq!(
        found.action.map(|action| action.label),
        Some("Make it public".to_string())
    );
}

/// `localho.st`, `localhost`, and any name that answers with loopback open on
/// the computer Temps runs on and are never reported for a network.
#[test]
fn a_loopback_address_is_reachable_on_this_computer_only() {
    for host in ["app.localho.st", "app.localhost", "app.lvh.example"] {
        let url = format!("http://{host}:8080/");
        let found = after(host, &["127.0.0.1"], opens(&url));
        assert_eq!(found.state, ReachState::NotReachable, "{host}");
        assert_eq!(
            found.reach_extent(),
            Some(ReachExtent::ThisComputer),
            "{host}"
        );
        assert!(found.reason.contains("only there"), "{}", found.reason);
    }
}

/// A private address is not reachable for being private: what does not open
/// there is not reachable at all, with why and what to do.
#[test]
fn an_address_that_does_not_open_inside_is_not_reachable_with_the_reason() {
    let url = || "http://app.example.test:8080/".to_string();
    for (failure, says, offers) in [
        (
            Failure::Silent { url: url() },
            "nothing answers at http://app.example.test:8080/ on this server",
            true,
        ),
        (
            Failure::AnotherApp { url: url() },
            "something other than Temps answers",
            true,
        ),
        (
            Failure::Console { url: url() },
            "the Temps console answers",
            true,
        ),
        (Failure::NoRoute { url: url() }, "with no app for it", true),
        (
            Failure::NoBackend { url: url() },
            "no instance of the app is running",
            true,
        ),
        (
            Failure::Certificate {
                url: "https://app.example.test/".into(),
                why: "its certificate is not from an authority browsers trust".into(),
            },
            "https://app.example.test/ does not open: its certificate is not from an authority",
            true,
        ),
        (
            Failure::Redirects { url: url() },
            "redirects to another host",
            false,
        ),
    ] {
        let found = after(HOST, &[LAN], InternalProbe::Fails(failure));
        assert_eq!(found.state, ReachState::NotReachable);
        assert!(!found.nothing_set_up);
        assert_eq!(found.reach_extent(), None);
        assert!(found.reason.contains(says), "{}", found.reason);
        assert!(!found.reason.contains("can't check it from here"));
        let internal = found.internal.expect("checked");
        assert_eq!(internal.state, InternalState::NotReachable);
        assert_eq!(internal.url, None);
        assert_eq!(internal.action.is_some(), offers, "{says}");
    }
}

/// An app on a worker, reached at the worker's own private address: Temps
/// does not dial it, and says it was not checked, not that it works.
#[test]
fn an_address_that_was_not_checked_claims_nothing() {
    let (before, resolution) = verdict(HOST, &[OTHER_LAN]);
    let asked = question(HOST, Audience::Public, &resolution, &targets()).expect("said");
    let found = judged(before, asked, None);
    assert_eq!(found.state, ReachState::Unknown);
    assert_eq!(found.reach_extent(), None);
    assert!(
        found.reason.ends_with(
            "Temps could not check app.example.test from this server: it does not point at an \
             address of this server, so Temps did not open it."
        ),
        "{}",
        found.reason
    );
    assert_eq!(
        found.internal.map(|internal| internal.state),
        Some(InternalState::NotChecked)
    );
}

/// The name resolves to this server and to another machine, and only this
/// server was asked. That the app is not here does not say it opens nowhere:
/// the other machine was not checked, so nothing is settled.
#[test]
fn what_does_not_open_here_may_open_on_the_other_machine_the_name_points_at() {
    let judge = |ips: &[&str], probe: InternalProbe| {
        let (before, resolution) = verdict(HOST, ips);
        let asked = question(HOST, Audience::Public, &resolution, &targets()).expect("a question");
        judged(before, asked, Some(probe))
    };
    let url = || "http://app.example.test:8080/".to_string();
    let both = judge(
        &[LAN, OTHER_LAN],
        InternalProbe::Fails(Failure::Silent { url: url() }),
    );
    assert_eq!(both.state, ReachState::Unknown);
    let internal = both.internal.expect("said");
    assert_eq!(internal.state, InternalState::NotChecked);
    assert!(
        both.reason
            .contains("nothing answers at http://app.example.test:8080/ on this server")
            && both.reason.contains("addresses of other machines"),
        "{}",
        both.reason
    );
    assert!(!internal.reason.contains(OTHER_LAN), "{}", internal.reason);

    // Without the other machine the same failure settles it.
    let alone = judge(&[LAN], InternalProbe::Fails(Failure::Silent { url: url() }));
    assert_eq!(alone.state, ReachState::NotReachable);

    // It opening here is said with what was not checked.
    let opened = judge(&[LAN, OTHER_LAN], opens(&url()));
    assert_eq!(opened.reach_extent(), Some(ReachExtent::Network));
    assert!(
        opened.reason.ends_with("which were not checked."),
        "{}",
        opened.reason
    );
    let loopback = judge(&["127.0.0.1", OTHER_LAN], opens(&url()));
    assert_eq!(loopback.reach_extent(), Some(ReachExtent::ThisComputer));
    assert!(
        !loopback.reason.contains("only there"),
        "{}",
        loopback.reason
    );

    // Letting people in without the sign-in is wrong wherever else it opens.
    let open_to_all = judge(
        &[LAN, OTHER_LAN],
        InternalProbe::Fails(Failure::NoSignIn { url: url() }),
    );
    assert_eq!(open_to_all.state, ReachState::NotReachable);
}

// ── Over a socket ───────────────────────────────────────────────────────────

type Heads = Arc<Mutex<Vec<String>>>;

/// A server on loopback that answers every request with `answer(head)`.
async fn serve(answer: impl Fn(&str) -> String + Send + Sync + 'static) -> (u16, Heads) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    (port, serve_on(listener, answer))
}

fn serve_on(
    listener: TcpListener,
    answer: impl Fn(&str) -> String + Send + Sync + 'static,
) -> Heads {
    let heads: Heads = Arc::default();
    let seen = Arc::clone(&heads);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte).await {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            if head.is_empty() {
                continue;
            }
            let reply = answer(&head);
            seen.lock().expect("heads").push(head);
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    heads
}

fn reply(status: &str, headers: &str) -> String {
    format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n")
}

/// The proxy, as far as this check can tell: the app's answer to a request
/// signed for the host, no source to anyone else.
fn proxy_answer(head: &str) -> String {
    let token = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case(probe_auth::HEADER)
                .then_some(value)
        })
        .unwrap_or_default();
    if probe_auth::verify(KEY, HOST, token, probe_auth::now()) {
        reply(
            "200 OK",
            &format!("{SOURCE}: application\r\n{TEMPS_ANSWER_HEADER}: 1\r\n"),
        )
    } else {
        reply("200 OK", "")
    }
}

/// `HOST` on loopback, at these URLs.
fn at(urls: Vec<String>) -> Question {
    Question {
        host: HOST.into(),
        ips: vec![ip("127.0.0.1")],
        elsewhere: false,
        loopback_left_out: false,
        urls,
        signed_in: false,
    }
}

#[tokio::test]
async fn it_opens_when_the_apps_own_answer_comes_back() {
    let (port, heads) = serve(proxy_answer).await;
    let url = format!("http://{HOST}:{port}/");
    let found = probe(&at(vec![url.clone()]), KEY, ProbeMode::Cached).await;
    assert_eq!(found, InternalProbe::Opens { url });

    let heads = heads.lock().expect("heads").clone();
    assert_eq!(heads.len(), 1);
    let head = heads[0].to_ascii_lowercase();
    assert!(head.starts_with("head / http/1.1\r\n"), "{head}");
    assert!(head.contains(&format!("host: {HOST}:{port}\r\n")));
    assert!(head.contains(&format!("{}: 1\r\n", probe_auth::AS_VISITOR_HEADER)));
}

/// Another program on the port answers 200 to everything, and even sets the
/// header that says Temps answered, without the key to know what to say.
#[tokio::test]
async fn an_answer_from_another_app_is_not_this_apps() {
    let (port, _) = serve(|_| reply("200 OK", "Server: other\r\n")).await;
    let url = format!("http://{HOST}:{port}/");
    assert_eq!(
        probe(&at(vec![url.clone()]), KEY, ProbeMode::Cached).await,
        InternalProbe::Fails(Failure::AnotherApp { url })
    );
}

/// With another key the proxy does not answer as this instance's.
#[tokio::test]
async fn another_instances_proxy_is_another_app() {
    let (port, _) = serve(proxy_answer).await;
    let url = format!("http://{HOST}:{port}/");
    assert_eq!(
        probe(&at(vec![url.clone()]), "another-key", ProbeMode::Cached).await,
        InternalProbe::Fails(Failure::AnotherApp { url })
    );
}

/// The console answers on the port apps are linked with; the app is on the
/// proxy's own port, and the URL that works is the one reported.
#[tokio::test]
async fn the_console_on_its_own_port_does_not_hide_the_app() {
    let (console, _) = serve(|_| reply("200 OK", "")).await;
    let (app, _) = serve(proxy_answer).await;
    let works = format!("http://{HOST}:{app}/");
    assert_eq!(
        probe(
            &at(vec![format!("http://{HOST}:{console}/"), works.clone()]),
            KEY,
            ProbeMode::Cached
        )
        .await,
        InternalProbe::Opens { url: works }
    );
}

#[tokio::test]
async fn an_address_nothing_listens_on_is_silent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let url = format!("http://{HOST}:{port}/");
    assert_eq!(
        probe(&at(vec![url.clone()]), KEY, ProbeMode::Cached).await,
        InternalProbe::Fails(Failure::Silent { url })
    );
}

/// A redirect to another host ends the check, and that host is not asked:
/// it could be any machine this server can reach.
#[tokio::test]
async fn a_redirect_to_another_host_is_not_followed() {
    let (other, asked) = serve(proxy_answer).await;
    let (port, _) = serve(move |_| {
        reply(
            "302 Found",
            &format!("{TEMPS_ANSWER_HEADER}: 1\r\nLocation: http://127.0.0.1:{other}/\r\n"),
        )
    })
    .await;
    let url = format!("http://{HOST}:{port}/");
    assert_eq!(
        probe(&at(vec![url.clone()]), KEY, ProbeMode::Cached).await,
        InternalProbe::Fails(Failure::Redirects { url })
    );
    assert!(asked.lock().expect("heads").is_empty());
}

/// A listener sends the check to HTTPS on another port of the same host. The
/// host is this server, but the port is not one of the list, so whatever
/// listens there is never asked, and the answer says it was not checked.
#[tokio::test]
async fn a_redirect_never_leads_to_a_port_that_is_not_on_the_list() {
    let (other, asked) = serve(proxy_answer).await;
    let (port, _) = serve(move |_| {
        reply(
            "301 Moved Permanently",
            &format!("{TEMPS_ANSWER_HEADER}: 1\r\nLocation: https://{HOST}:{other}/\r\n"),
        )
    })
    .await;
    let url = format!("http://{HOST}:{port}/");
    let found = probe(&at(vec![url.clone()]), KEY, ProbeMode::Cached).await;
    let InternalProbe::Unchecked(why) = found else {
        panic!("{found:?}");
    };
    assert!(
        why.starts_with(&format!("{url} redirects to a port")),
        "{why}"
    );
    assert!(!why.contains(&other.to_string()), "{why}");
    assert!(asked.lock().expect("heads").is_empty());
}

/// A listener that accepts and never answers, as a port a firewall drops
/// looks to the check.
async fn swallow() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    let holding = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    (port, holding)
}

/// Two ports that never answer do not keep the third from being asked, nor
/// hide what another one said, and it all ends within two timeouts.
#[tokio::test]
async fn ports_that_never_answer_do_not_hide_the_others() {
    let (first, _first) = swallow().await;
    let (second, _second) = swallow().await;
    let url = |port: u16| format!("http://{HOST}:{port}/");
    let started = std::time::Instant::now();

    let (app, _) = serve(proxy_answer).await;
    let (no_route, _) = serve(|_| reply("404 Not Found", &format!("{SOURCE}: no-route\r\n"))).await;
    let silent = vec![url(first), url(second)];
    let with = |port: u16| at([silent.clone(), vec![url(port)]].concat());
    let (opens, fails) = (with(app), with(no_route));
    let (opened, failed) = tokio::join!(
        probe(&opens, KEY, ProbeMode::Cached),
        probe(&fails, KEY, ProbeMode::Cached),
    );
    assert_eq!(opened, InternalProbe::Opens { url: url(app) });
    assert_eq!(
        failed,
        InternalProbe::Fails(Failure::NoRoute { url: url(no_route) })
    );
    assert!(
        started.elapsed() < PROBE_TIMEOUT * 2 + Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

/// Right after a deployment the route can be a moment behind it: a fresh
/// check asks again, a read from the cache's own refresh does not wait.
#[tokio::test]
async fn a_fresh_check_waits_for_a_route_that_is_a_moment_late() {
    let calls = Arc::new(Mutex::new(0));
    let count = Arc::clone(&calls);
    let (port, _) = serve(move |head| {
        let mut calls = count.lock().expect("calls");
        *calls += 1;
        if *calls == 1 {
            reply("404 Not Found", &format!("{SOURCE}: no-route\r\n"))
        } else {
            proxy_answer(head)
        }
    })
    .await;
    let url = format!("http://{HOST}:{port}/");
    assert_eq!(
        probe(&at(vec![url.clone()]), KEY, ProbeMode::Fresh).await,
        InternalProbe::Opens { url: url.clone() }
    );
    *calls.lock().expect("calls") = 0;
    assert_eq!(
        probe(&at(vec![url.clone()]), KEY, ProbeMode::Cached).await,
        InternalProbe::Fails(Failure::NoRoute { url })
    );
}

/// The proxy's HTTPS listener on loopback, with a certificate for `HOST`
/// that no system trusts, and that certificate.
async fn serve_tls() -> (u16, reqwest::Certificate) {
    temps_core::tls_provider::install_default();
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![HOST.to_string()]).expect("certificate");
    let key = rustls_pki_types::PrivateKeyDer::try_from(signing_key.serialize_der()).expect("key");
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .expect("TLS configuration");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            // A client that does not trust the certificate ends it here.
            let Ok(mut stream) = acceptor.accept(stream).await else {
                continue;
            };
            let mut head = vec![0_u8; 4096];
            let read = stream.read(&mut head).await.unwrap_or(0);
            let answer = proxy_answer(&String::from_utf8_lossy(&head[..read]));
            let _ = stream.write_all(answer.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (
        port,
        reqwest::Certificate::from_pem(cert.pem().as_bytes()).expect("root"),
    )
}

/// Plain HTTP is redirected to HTTPS, where the certificate is one this
/// server does not trust: a visitor meets a warning, so it does not open,
/// and the certificate is the reason given, not the redirect.
#[tokio::test]
async fn an_untrusted_certificate_behind_the_redirect_is_the_reason() {
    let (tls, root) = serve_tls().await;
    let (port, _) = serve(move |_| {
        reply(
            "301 Moved Permanently",
            &format!("{TEMPS_ANSWER_HEADER}: 1\r\nLocation: https://{HOST}:{tls}/\r\n"),
        )
    })
    .await;
    let https = format!("https://{HOST}:{tls}/");
    let question = at(vec![format!("http://{HOST}:{port}/"), https.clone()]);
    assert_eq!(
        probe(&question, KEY, ProbeMode::Cached).await,
        InternalProbe::Fails(Failure::Certificate {
            url: https.clone(),
            why: "its certificate is not from an authority browsers trust".into()
        })
    );
    // Trusted, the same address opens over HTTPS.
    let trusting = pinned(reqwest::Client::builder(), &question)
        .add_root_certificate(root)
        .build()
        .expect("client");
    assert_eq!(
        probe_with(&trusting, &question, KEY, ProbeMode::Cached).await,
        InternalProbe::Opens { url: https }
    );
}
