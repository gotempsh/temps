// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Does the app open at an address that is not public?
//!
//! An instance on a company network, a VPN, a home server or a laptop serves
//! its apps at names that resolve to a private address, or to the computer
//! itself. DNS alone cannot say whether such an address works, so Temps opens
//! it, from the server, the way a visitor there does: the name's own answer,
//! the listener behind it, the certificate where HTTPS is used, and an answer
//! that comes from this environment's app.
//!
//! What a success says, and no more: it opens on the network the address is
//! on, as seen from this server ([`ReachExtent::Network`]), or on the
//! computer Temps runs on ([`ReachExtent::ThisComputer`]). It is not "open
//! from the internet", so [`AddressReachability::state`] keeps its meaning
//! and the result is a field of its own. Another subnet or a VPN client was
//! not checked, and the reason says so.
//!
//! The check cannot be used to look around the network behind this server. A
//! project member chooses the names, so:
//!
//! - it dials only this server's own addresses ([`Targets::own`]): its
//!   network interfaces, loopback, and what the hosts an administrator set
//!   for the instance resolve to. A name that resolves to any other machine
//!   is not dialed, and the answer says only that it was not checked;
//! - it dials only a fixed list of ports: the ones Temps itself listens on,
//!   the external URL's, which an administrator set, and 80 and 443;
//! - the addresses are pinned, no proxy is used, and no body is read;
//! - no redirect is ever followed. A redirect to HTTPS on the same host only
//!   says that the URL it names decides, and only when that URL is one of the
//!   list, which is asked anyway. What a `Location` names never adds a port;
//! - the request is signed for the host ([`temps_core::probe_auth`]), and
//!   only this instance's proxy can say that the app answered. What another
//!   server on those ports says is never repeated.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::header::{HeaderMap, LOCATION};
use temps_core::environment_address::ReachExtent;
use temps_core::probe_auth::{self, ResponseSource};
use temps_core::worker_ingress::{address_scope, AddressScope};
use url::Url;

use super::compute::{is_local_only, Resolution, INGRESS_SETUP_PATH, UNCHECKED_FROM_HERE};
use super::forward_check::{causes, tls_failure, TEMPS_ANSWER_HEADER};
use super::model::{
    ActionKind, AddressReachability, Audience, InternalReach, InternalState, ReachAction,
    ReachState,
};
use super::probe_cache::ProbeMode;

/// How long one URL may take to answer. The server asks itself, so an answer
/// that takes longer is one a visitor would not wait for either. All the URLs
/// of one address take twice this at most: the first is asked alone, and the
/// others together, so a port that swallows packets does not keep the next
/// one from being asked.
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
/// Right after a deployment the route can be a moment behind it.
const ROUTE_RETRIES: u32 = 2;
const ROUTE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// What the proxy's private listener marks its refusals with.
const PRIVATE_INGRESS_HEADER: &str = "x-temps-private-ingress";

/// The scheme and port the console and the project page link an app with.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LinkBase {
    pub https: bool,
    /// `None` for the scheme's own port.
    pub port: Option<u16>,
}

/// Where this instance answers, from its own configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Targets {
    /// The addresses that are this server's. Nothing else is dialed.
    pub own: Vec<IpAddr>,
    /// How apps are linked to; asked first, because it is what people open.
    pub link: LinkBase,
    /// The proxy's plain HTTP port.
    pub http_port: u16,
    /// The proxy's HTTPS port, when it has one.
    pub https_port: Option<u16>,
    /// The environment is asleep: asking would wake it, so it is not asked.
    pub asleep: bool,
}

/// One address's question: what to dial, and at which URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub host: String,
    pub ips: Vec<IpAddr>,
    /// The name also resolves to private addresses of other machines, which
    /// are not dialed: what does not open here may open there.
    pub elsewhere: bool,
    /// The name also resolves to loopback, which is not dialed when there is
    /// a network address to ask: an answer there would say nothing about the
    /// network, and nobody could tell the two apart.
    pub loopback_left_out: bool,
    /// The only URLs that are ever requested.
    pub urls: Vec<String>,
    /// Only a sign-in page in front of the app is a right answer.
    pub signed_in: bool,
}

impl Question {
    /// What tells this question from another about the same host.
    pub fn key(&self) -> String {
        format!(
            "{}\n{:?}\n{}\n{}\n{}\n{}",
            self.host,
            self.ips,
            self.elsewhere,
            self.loopback_left_out,
            self.urls.join(" "),
            self.signed_in
        )
    }

    /// Who opens an address answered at these IPs.
    fn extent(&self) -> ReachExtent {
        if self.ips.iter().all(IpAddr::is_loopback) {
            ReachExtent::ThisComputer
        } else {
            ReachExtent::Network
        }
    }
}

/// What the check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InternalProbe {
    /// The app answered at `url`.
    Opens { url: String },
    /// It did not open, and why, as a sentence without its full stop.
    Fails(Failure),
    /// The environment is asleep, and the check does not wake it.
    Asleep,
    /// Temps could not tell; why, as a sentence without its full stop.
    Unchecked(String),
}

/// Why the app does not open, worst news last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Nothing accepted the connection or answered in time.
    Silent { url: String },
    /// Something that is not this instance's proxy answered.
    AnotherApp { url: String },
    /// This instance answered with its console or API.
    Console { url: String },
    /// This instance's proxy has no route for the host.
    NoRoute { url: String },
    /// It redirects to another host, which is not followed.
    Redirects { url: String },
    /// The route is there and no instance of the app is.
    NoBackend { url: String },
    /// The app answers without the sign-in the address is meant to have.
    NoSignIn { url: String },
    /// The certificate offered there is refused.
    Certificate { url: String, why: String },
}

impl Failure {
    /// Which of several failures says the most about what to fix.
    fn weight(&self) -> u8 {
        match self {
            Failure::Silent { .. } => 0,
            Failure::AnotherApp { .. } => 1,
            Failure::Console { .. } => 2,
            Failure::Redirects { .. } => 3,
            Failure::NoRoute { .. } => 4,
            Failure::NoBackend { .. } => 5,
            Failure::Certificate { .. } => 6,
            Failure::NoSignIn { .. } => 7,
        }
    }

    fn why(&self) -> String {
        match self {
            Failure::Silent { url } => format!("nothing answers at {url} on this server"),
            Failure::AnotherApp { url } => {
                format!("something other than Temps answers at {url} on this server")
            }
            Failure::Console { url } => {
                format!("the Temps console answers at {url}, not this app")
            }
            Failure::NoRoute { url } => format!("Temps answers at {url}, but with no app for it"),
            Failure::Redirects { url } => format!("{url} redirects to another host"),
            Failure::NoBackend { url } => {
                format!("Temps answers at {url}, but no instance of the app is running")
            }
            Failure::NoSignIn { url } => {
                format!("{url} opens the app without asking anyone to sign in")
            }
            Failure::Certificate { url, why } => format!("{url} does not open: {why}"),
        }
    }

    fn action(&self) -> Option<ReachAction> {
        match self {
            Failure::Silent { .. } | Failure::AnotherApp { .. } => Some(
                ReachAction::new(
                    ActionKind::OpenIngress,
                    "Check which address and port the Temps proxy listens on",
                )
                .with_href(INGRESS_SETUP_PATH),
            ),
            Failure::Console { .. } => Some(
                ReachAction::new(
                    ActionKind::OpenIngress,
                    "Set the external URL to the port apps are served on",
                )
                .with_href("/settings"),
            ),
            Failure::NoRoute { .. } | Failure::NoBackend { .. } => {
                Some(ReachAction::new(ActionKind::Deploy, "Deploy it again"))
            }
            Failure::Certificate { .. } => Some(
                ReachAction::new(
                    ActionKind::OpenIngress,
                    "Add a certificate that the computers on this network trust",
                )
                .with_href("/domains"),
            ),
            Failure::NoSignIn { .. } => Some(ReachAction::new(
                ActionKind::MakeReachable,
                "Set up the sign-in again",
            )),
            Failure::Redirects { .. } => None,
        }
    }
}

/// Whether the verdict is one the check is for: an address that anyone, or
/// anyone who signs in, may open, and that is not known to be open from the
/// internet. Private and tailnet addresses have checks of their own.
pub fn applies(verdict: &AddressReachability, deployed: bool) -> bool {
    deployed
        && matches!(verdict.audience, Audience::Public | Audience::SignedIn)
        && matches!(
            verdict.state,
            ReachState::Unknown | ReachState::NotReachable
        )
}

/// Whether the name itself settles where it points, without a lookup:
/// `localhost` and the names under it are the computer they are opened on
/// (RFC 6761). `localho.st` is an ordinary name, and has to be looked up.
fn is_localhost_name(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .len()
            .checked_sub(".localhost".len())
            .and_then(|at| host.get(at..))
            .is_some_and(|end| end.eq_ignore_ascii_case(".localhost"))
}

/// What such a name resolves to, `None` for any other. Both loopback
/// addresses: a browser may use either, and the proxy may listen on one only.
pub fn localhost_resolution(host: &str) -> Option<Resolution> {
    is_localhost_name(host)
        .then(|| Resolution::Ips(vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()]))
}

/// What to ask about `host`, or what is said without asking. `None` when a
/// public address is among the answers, or there is no answer at all: the
/// check says nothing about those.
pub fn question(
    host: &str,
    audience: Audience,
    resolution: &Resolution,
    targets: &Targets,
) -> Option<Result<Question, String>> {
    let ips = match resolution {
        Resolution::Ips(ips) if !ips.is_empty() => ips,
        Resolution::Failed(error) if is_local_only(host) => {
            return Some(Err(format!("{host} could not be looked up: {error}")))
        }
        Resolution::NoRecord | Resolution::Ips(_) if is_local_only(host) => {
            return Some(Err(format!(
                "{host} did not resolve on this server, which a name like it needs an internet \
                 connection for"
            )))
        }
        Resolution::Ips(_) | Resolution::NoRecord | Resolution::Failed(_) | Resolution::Skipped => {
            return None
        }
    };
    if ips
        .iter()
        .any(|ip| address_scope(*ip) == AddressScope::Public)
    {
        return None;
    }
    // Loopback is this server's whatever its interfaces say.
    let own: Vec<IpAddr> = ips
        .iter()
        .copied()
        .filter(|ip| ip.is_loopback() || (targets.own.contains(ip) && is_inside(*ip)))
        .collect();
    if own.is_empty() {
        return Some(Err(
            "it does not point at an address of this server, so Temps did not open it".to_string(),
        ));
    }
    let elsewhere = own.len() < ips.len();
    let (loopback, network): (Vec<IpAddr>, Vec<IpAddr>) =
        own.into_iter().partition(IpAddr::is_loopback);
    let loopback_left_out = !loopback.is_empty() && !network.is_empty();
    Some(Ok(Question {
        host: host.to_string(),
        elsewhere,
        loopback_left_out,
        ips: if network.is_empty() {
            loopback
        } else {
            network
        },
        urls: candidate_urls(host, targets),
        signed_in: audience == Audience::SignedIn,
    }))
}

/// Whether an address is one of a private network, not of the internet.
fn is_inside(ip: IpAddr) -> bool {
    matches!(
        address_scope(ip),
        AddressScope::Private | AddressScope::Cgnat
    )
}

/// `scheme://host[:port]/`, without the scheme's own port.
fn url_of(https: bool, host: &str, port: u16) -> String {
    let (scheme, usual) = if https { ("https", 443) } else { ("http", 80) };
    let host = match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
        _ => host.to_string(),
    };
    if port == usual {
        format!("{scheme}://{host}/")
    } else {
        format!("{scheme}://{host}:{port}/")
    }
}

/// The URLs the app may open at, the one apps are linked with first. Each is
/// a port this instance listens on, or the usual one of its scheme.
fn candidate_urls(host: &str, targets: &Targets) -> Vec<String> {
    let usual = if targets.link.https { 443 } else { 80 };
    let mut urls = vec![url_of(
        targets.link.https,
        host,
        targets.link.port.unwrap_or(usual),
    )];
    let mut add = |url: String| {
        if !urls.contains(&url) {
            urls.push(url);
        }
    };
    add(url_of(true, host, 443));
    if let Some(port) = targets.https_port {
        add(url_of(true, host, port));
    }
    add(url_of(false, host, 80));
    add(url_of(false, host, targets.http_port));
    urls
}

/// What one URL answered.
enum Answer {
    Opens,
    /// A redirect to this URL, HTTPS on the same host.
    UseHttps(String),
    Fails(Failure),
    /// The environment fell asleep since it was last looked at. The proxy
    /// does not wake it for this check.
    Asleep,
    /// A rule of this instance refused the check: it says nothing about who
    /// else gets in.
    Refused(String),
}

/// Judge one answer. Only this instance's proxy is believed about what
/// answered; the status of anything else is not looked at.
fn classify(
    url: &str,
    host: &str,
    signed_in: bool,
    is_redirect: bool,
    headers: &HeaderMap,
) -> Answer {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let from_temps = headers.contains_key(TEMPS_ANSWER_HEADER);
    let source = text(probe_auth::RESPONSE_SOURCE_HEADER).and_then(ResponseSource::parse);
    let at = || url.to_string();
    match source {
        Some(ResponseSource::Application | ResponseSource::NoStaticFile) if signed_in => {
            Answer::Fails(Failure::NoSignIn { url: at() })
        }
        Some(
            ResponseSource::Application
            | ResponseSource::NoStaticFile
            | ResponseSource::SignIn
            | ResponseSource::Password,
        ) => Answer::Opens,
        Some(ResponseSource::NoRoute) => Answer::Fails(Failure::NoRoute { url: at() }),
        Some(ResponseSource::NoBackend) => Answer::Fails(Failure::NoBackend { url: at() }),
        Some(ResponseSource::Asleep) => Answer::Asleep,
        Some(ResponseSource::Platform) => Answer::Fails(Failure::Console { url: at() }),
        Some(
            ResponseSource::AccessRules
            | ResponseSource::RateLimit
            | ResponseSource::Shield
            | ResponseSource::EdgeRule,
        ) => Answer::Refused(format!(
            "an access rule of this environment refused the check at {url}"
        )),
        None if from_temps && is_redirect => {
            let target = text(LOCATION.as_str())
                .and_then(|to| Url::parse(url).ok().and_then(|base| base.join(to).ok()));
            match target {
                Some(target)
                    if target.scheme() == "https"
                        && target
                            .host_str()
                            .is_some_and(|to| to.eq_ignore_ascii_case(host)) =>
                {
                    Answer::UseHttps(url_of(true, host, target.port().unwrap_or(443)))
                }
                _ => Answer::Fails(Failure::Redirects { url: at() }),
            }
        }
        // The listener for private addresses serves only those.
        None if headers.contains_key(PRIVATE_INGRESS_HEADER) => {
            Answer::Fails(Failure::NoRoute { url: at() })
        }
        None if from_temps => Answer::Fails(Failure::Console { url: at() }),
        None => Answer::Fails(Failure::AnotherApp { url: at() }),
    }
}

/// Ask the URLs of one address, in order, until the app answers.
pub async fn probe(question: &Question, key: &str, mode: ProbeMode) -> InternalProbe {
    let client = match client(question) {
        Ok(client) => client,
        Err(error) => return InternalProbe::Unchecked(format!("no HTTP client: {error}")),
    };
    probe_with(&client, question, key, mode).await
}

fn client(question: &Question) -> Result<reqwest::Client, reqwest::Error> {
    pinned(temps_core::http_client::client_builder(), question).build()
}

/// The limits every probe has: one deadline, no proxy, no redirect followed,
/// and no address but the ones already checked.
fn pinned(builder: reqwest::ClientBuilder, question: &Question) -> reqwest::ClientBuilder {
    // The port of a pinned address is not used: the URL's is.
    let addresses: Vec<SocketAddr> = question
        .ips
        .iter()
        .map(|ip| SocketAddr::new(*ip, 0))
        .collect();
    builder
        .timeout(PROBE_TIMEOUT)
        .user_agent("Temps-Reachability/1.0")
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(&question.host, &addresses)
}

async fn probe_with(
    client: &reqwest::Client,
    question: &Question,
    key: &str,
    mode: ProbeMode,
) -> InternalProbe {
    let attempts = match mode {
        ProbeMode::Fresh => ROUTE_RETRIES,
        ProbeMode::Cached => 0,
    };
    let mut left = attempts;
    loop {
        match ask_all(client, question, key).await {
            InternalProbe::Fails(Failure::NoRoute { .. }) if left > 0 => {
                left -= 1;
                tokio::time::sleep(ROUTE_RETRY_DELAY).await;
            }
            answer => return answer,
        }
    }
}

/// Every URL of the list, each asked once. The first is the one apps are
/// linked with and usually settles it; the others are asked only when it does
/// not, at the same time.
async fn ask_all(client: &reqwest::Client, question: &Question, key: &str) -> InternalProbe {
    let Some((first, others)) = question.urls.split_first() else {
        return InternalProbe::Unchecked("there was no URL to open".to_string());
    };
    let answer = ask(client, question, key, first).await;
    match answer {
        Answer::Opens => return InternalProbe::Opens { url: first.clone() },
        Answer::Asleep => return InternalProbe::Asleep,
        Answer::UseHttps(_) | Answer::Fails(_) | Answer::Refused(_) => {}
    }
    let mut answers = vec![answer];
    answers.extend(
        futures::future::join_all(others.iter().map(|url| ask(client, question, key, url))).await,
    );
    settle(&question.urls, answers)
}

/// What the answers of `urls`, in the same order, say together.
fn settle(urls: &[String], answers: Vec<Answer>) -> InternalProbe {
    let mut worst: Option<Failure> = None;
    let mut refused: Option<String> = None;
    let mut asleep = false;
    for (url, answer) in urls.iter().zip(answers) {
        match answer {
            Answer::Opens => return InternalProbe::Opens { url: url.clone() },
            Answer::Asleep => asleep = true,
            // It says no more than the URL it leads to, which has an answer
            // of its own here.
            Answer::UseHttps(to) if to != *url && urls.contains(&to) => {}
            // A visitor is sent there and may well get in, but it is a port
            // this check does not dial. Which one is not repeated: the
            // `Location` is not proof that Temps wrote it.
            Answer::UseHttps(to) if to != *url => {
                refused.get_or_insert(format!(
                    "{url} redirects to a port that is not one of this instance's, so Temps did \
                     not open it"
                ));
            }
            Answer::UseHttps(_) => {
                refused.get_or_insert(format!("{url} redirects to itself"));
            }
            Answer::Refused(why) => {
                refused.get_or_insert(why);
            }
            Answer::Fails(failure) => worst = heavier(worst, failure),
        }
    }
    if asleep {
        return InternalProbe::Asleep;
    }
    if let Some(why) = refused {
        return InternalProbe::Unchecked(why);
    }
    match worst {
        Some(failure) => InternalProbe::Fails(failure),
        None => InternalProbe::Unchecked("its URLs only redirect to each other".to_string()),
    }
}

/// The failure to report: the first of the ones that say the most.
fn heavier(current: Option<Failure>, next: Failure) -> Option<Failure> {
    match current {
        Some(current) if current.weight() >= next.weight() => Some(current),
        _ => Some(next),
    }
}

async fn ask(client: &reqwest::Client, question: &Question, key: &str, url: &str) -> Answer {
    let sent = client
        .head(url)
        .header(
            probe_auth::HEADER,
            probe_auth::sign(key, &question.host, probe_auth::now()),
        )
        // Take the route a visitor takes, the redirect to HTTPS included.
        .header(probe_auth::AS_VISITOR_HEADER, "1")
        .header("cache-control", "no-cache, no-store")
        .send()
        .await;
    match sent {
        Ok(response) => classify(
            url,
            &question.host,
            question.signed_in,
            response.status().is_redirection(),
            response.headers(),
        ),
        Err(error) => match tls_failure(&causes(&error)) {
            Some(why) => Answer::Fails(Failure::Certificate {
                url: url.to_string(),
                why: why.to_string(),
            }),
            None => Answer::Fails(Failure::Silent {
                url: url.to_string(),
            }),
        },
    }
}

/// The verdict once the check has answered. The state keeps its meaning,
/// "the people the address is for can open it", so an address that opens
/// here is still not reported as open from the internet: what was found is
/// in [`AddressReachability::internal`], and in the reason.
///
/// An address DNS points inside that does not open there either is settled
/// as not reachable: there is nobody left who could open it.
pub fn judged(
    mut verdict: AddressReachability,
    question: Result<Question, String>,
    probe: Option<InternalProbe>,
) -> AddressReachability {
    let host = verdict.address.clone();
    let private_dns = verdict.private_dns.is_some();
    let told = verdict
        .reason
        .strip_suffix(UNCHECKED_FROM_HERE)
        .unwrap_or(&verdict.reason)
        .to_string();
    let loopback_left_out = matches!(&question, Ok(question) if question.loopback_left_out);
    let (extent, elsewhere, found) = match question {
        Ok(question) => (
            Some(question.extent()),
            question.elsewhere,
            probe.unwrap_or_else(|| InternalProbe::Unchecked("it was not asked".to_string())),
        ),
        Err(why) => (None, false, InternalProbe::Unchecked(why)),
    };
    let found = match found {
        // An address without its sign-in is wrong wherever else it opens.
        InternalProbe::Fails(failure)
            if elsewhere && !matches!(failure, Failure::NoSignIn { .. }) =>
        {
            InternalProbe::Unchecked(format!(
                "{}, and it also resolves to addresses of other machines, which Temps does not \
                 open",
                failure.why()
            ))
        }
        InternalProbe::Asleep => InternalProbe::Unchecked(
            "the environment is asleep, and its next visitor wakes it".to_string(),
        ),
        found => found,
    };
    match (found, extent) {
        (InternalProbe::Opens { url }, Some(extent)) => {
            let mut reason = match extent {
                ReachExtent::ThisComputer if elsewhere => {
                    format!("{host} opens on the computer Temps runs on: Temps opened {url} on it.")
                }
                ReachExtent::ThisComputer => format!(
                    "{host} opens on the computer Temps runs on, and only there: Temps opened \
                     {url} on it."
                ),
                ReachExtent::Network | ReachExtent::Internet => {
                    let networks = verdict
                        .private_dns
                        .as_ref()
                        .map(|dns| format!(" ({})", dns.ranges.join(", ")))
                        .unwrap_or_default();
                    format!(
                        "{host} opens on this server's network{networks}: Temps opened {url} \
                         from the server. Other networks and VPN clients were not checked, and \
                         its DNS here gives no address for the internet."
                    )
                }
            };
            if elsewhere {
                reason.push_str(
                    " It also resolves to addresses of other machines, which were not checked.",
                );
            }
            verdict.reason.clone_from(&reason);
            // Nothing is missing: making it public is an offer.
            verdict.action = Some(ReachAction::new(
                ActionKind::MakeReachable,
                "Make it public",
            ));
            verdict.internal = Some(InternalReach {
                state: InternalState::Reachable,
                extent: Some(extent),
                url: Some(url),
                reason,
                action: None,
            });
        }
        (InternalProbe::Opens { .. }, None) => {}
        (InternalProbe::Fails(failure), extent) => {
            let mut why = failure.why();
            if loopback_left_out {
                why.push_str(
                    ". Temps asked its network address, not the loopback one it also resolves to",
                );
            }
            let reason = format!("Temps tried to open {host} from this server: {why}.");
            verdict.reason = format!("{told} It does not open there either: {why}.");
            if private_dns {
                verdict.state = ReachState::NotReachable;
            }
            verdict.internal = Some(InternalReach {
                state: InternalState::NotReachable,
                extent,
                url: None,
                reason,
                action: failure.action(),
            });
        }
        // `Asleep` was put into words above.
        (InternalProbe::Asleep, _) => {}
        (InternalProbe::Unchecked(why), extent) => {
            let reason = format!("Temps could not check {host} from this server: {why}.");
            if verdict.reason != told {
                verdict.reason = format!("{told} {reason}");
            }
            verdict.internal = Some(InternalReach {
                state: InternalState::NotChecked,
                extent,
                url: None,
                reason,
                action: None,
            });
        }
    }
    verdict
}

#[cfg(test)]
mod tests;
