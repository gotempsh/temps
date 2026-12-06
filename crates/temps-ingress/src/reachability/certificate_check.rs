// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Can visitors open the address securely?
//!
//! DNS pointing at Temps says a visitor arrives; it does not say the HTTPS
//! handshake works. For an address whose TLS ends at this Temps (the control
//! plane's proxy or a worker's direct ingress), this reads the certificate
//! that listener would serve for the name from what Temps stores, with no
//! network ([`Listener`]). The control plane's proxy serves the row named
//! exactly like the address, else the one-label wildcard covering it, each
//! only when it holds a certificate and its key
//! ([`temps_entities::domains::wildcard_covering`], the proxy's own rule).
//! A worker is only ever sent the row named exactly like the address, and
//! only while that row's status is one that serves: never a wildcard, whose
//! key would let it answer for every other name of the zone.
//!
//! - no certificate covers the name: not reachable;
//! - the covering certificate expired: not reachable;
//! - one is being issued, or the domain was added within the last
//!   [`ISSUANCE_WINDOW_MINUTES`] minutes: checking, never not reachable;
//! - valid, but it expires within [`EXPIRING_SOON_DAYS`] days and its last
//!   renewal failed: reachable, with a warning.
//!
//! Not judged, because the certificate visitors get is not one Temps serves:
//! a tunnel host (TLS ends at the provider's edge), an address behind a CDN
//! or a reverse proxy in front of Temps, a private address. A generated host
//! that visitors open over plain HTTP is not an HTTPS address at all
//! ([`GeneratedHosts`]).
//!
//! The judgment itself is pure. [`stored_certificates`] is the one read it
//! needs: the rows of an environment's names, without their certificates or
//! keys.

use std::collections::HashMap;
use std::net::IpAddr;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryFilter, QuerySelect,
};
use temps_entities::{domains, project_custom_domains};

use super::compute::{direct_for, DirectIngress, Resolution};
use super::model::{
    ActionKind, AddressReachability, AddressSource, Audience, FindingKind, FindingLevel,
    ReachAction, ReachFinding, ReachState,
};

/// The console page that lists certificates.
pub const CERTIFICATES_PATH: &str = "/domains";

/// How long a certificate may take to be issued before its absence is said.
/// An order waits on DNS and on the certificate authority; one that has not
/// finished by then needs someone to look.
pub const ISSUANCE_WINDOW_MINUTES: i64 = 15;

/// A certificate this close to its expiry whose renewal failed is a warning.
pub const EXPIRING_SOON_DAYS: i64 = 7;

/// Longest part of a stored failure repeated in a reason.
const FAILURE_SHOWN: usize = 200;

/// `domains.status` values of a certificate being issued.
const ISSUING: [&str; 5] = [
    "pending",
    "pending_dns",
    "pending_http",
    "challenge_requested",
    "on_demand_issuing",
];

/// A `domains` row, as far as the judgment needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCertificate {
    pub status: String,
    /// It holds a certificate and its private key: the proxy serves it.
    pub served: bool,
    pub expires: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
    /// Why the last attempt to issue it failed.
    pub failure: Option<String>,
}

/// The listener of Temps that ends TLS for an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Listener {
    /// The control plane's proxy. It reads every stored certificate, a
    /// wildcard included, issues one on demand for a generated host, and
    /// sends plain HTTP on to HTTPS by the install's rule.
    #[default]
    ControlPlane,
    /// A worker's direct ingress. It is sent the certificate named exactly
    /// like an address it serves and no other (route sync refuses to export
    /// a wildcard key to a worker), it issues none itself, and it answers
    /// plain HTTP without sending the visitor on to HTTPS.
    Worker,
}

impl Listener {
    /// The listener the DNS answer of an address points at, by the rule the
    /// address was called reachable with ([`direct_for`]). An answer that
    /// names no listener of Temps' own (a record Temps manages) is taken as
    /// the control plane's.
    pub fn of(resolution: &Resolution, directs: &[DirectIngress]) -> Self {
        match resolution {
            Resolution::Ips(ips)
                if direct_for(directs, ips).is_some_and(|direct| direct.node_id.is_some()) =>
            {
                Self::Worker
            }
            _ => Self::ControlPlane,
        }
    }
}

/// The rows stored for one name, and the listener that would serve them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CertificateFacts {
    /// The row named exactly like the address.
    pub exact: Option<StoredCertificate>,
    /// The one-label wildcard row covering it.
    pub wildcard: Option<StoredCertificate>,
    /// When the address was added, for a custom domain: one added a moment
    /// ago has not had the time to get a certificate.
    pub added: Option<DateTime<Utc>>,
    /// Who ends TLS for the address.
    pub listener: Listener,
}

impl CertificateFacts {
    /// The rows for `host` among `rows`, by name.
    pub fn for_host(host: &str, rows: &[(String, StoredCertificate)]) -> Self {
        let named = |name: &str| {
            rows.iter()
                .find(|(row, _)| row.eq_ignore_ascii_case(name))
                .map(|(_, certificate)| certificate.clone())
        };
        Self {
            exact: named(host),
            wildcard: domains::wildcard_covering(host).and_then(|name| named(&name)),
            added: None,
            listener: Listener::ControlPlane,
        }
    }

    /// The same rows, for an address `listener` ends TLS for.
    pub fn served_from(mut self, listener: Listener) -> Self {
        self.listener = listener;
        self
    }

    /// The same rows, for an address added at `added`.
    pub fn added_at(mut self, added: Option<DateTime<Utc>>) -> Self {
        self.added = added;
        self
    }

    /// The rows the listener looks at: the exact row and the wildcard row,
    /// the exact one first, and for a worker the exact row alone.
    fn rows(&self) -> impl Iterator<Item = &StoredCertificate> {
        let wildcard = match self.listener {
            Listener::ControlPlane => self.wildcard.as_ref(),
            Listener::Worker => None,
        };
        [self.exact.as_ref(), wildcard].into_iter().flatten()
    }

    /// Whether the listener can answer a handshake with `row`. The control
    /// plane's proxy serves any row holding a certificate and its key,
    /// whatever its status. A worker is sent one only while its status is
    /// one that serves (`domains::CERT_SERVING_STATUSES`).
    fn can_serve(&self, row: &StoredCertificate) -> bool {
        row.served
            && match self.listener {
                Listener::ControlPlane => true,
                Listener::Worker => domains::CERT_SERVING_STATUSES.contains(&row.status.as_str()),
            }
    }

    /// A worker serves the address, and the only certificate stored that
    /// covers it is a wildcard, which a worker is never sent.
    fn only_a_wildcard_on_a_worker(&self) -> bool {
        self.listener == Listener::Worker && self.wildcard.as_ref().is_some_and(|row| row.served)
    }

    /// The certificate the address is judged by, among those a handshake
    /// for the name can be answered with (a row holding a certificate and
    /// its key).
    ///
    /// The proxy answers with the exact one, unless the wildcard is already
    /// in its memory for another name of the zone, so with both stored
    /// either may be what a visitor gets. The first that has not expired
    /// is taken, the exact one first: an address is not called broken over
    /// a certificate its visitors may not be given. A worker has the exact
    /// one or none.
    fn served(&self, now: DateTime<Utc>) -> Option<&StoredCertificate> {
        let unexpired = |row: &&StoredCertificate| row.expires.is_none_or(|on| on > now);
        let mut servable = self.rows().filter(|row| self.can_serve(row));
        let first = servable.next()?;
        if unexpired(&first) {
            return Some(first);
        }
        servable.find(unexpired).or(Some(first))
    }
}

/// How visitors open the generated hosts of an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedHosts {
    /// Over HTTPS: their links are HTTPS, or the environment always
    /// redirects plain HTTP to HTTPS.
    Https,
    /// Linked over plain HTTP, with the proxy's default redirect: a request
    /// is sent on to HTTPS when a certificate and its key are stored for
    /// the name, expired or not, and answered over plain HTTP otherwise.
    HttpsWhenStored,
    /// Over plain HTTP: linked that way, and the environment never
    /// redirects.
    PlainHttp,
}

/// What the install and the environment say about who ends TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    /// A reverse proxy in front of Temps ends TLS for every address.
    pub external_tls: bool,
    /// The zone on-demand TLS issues certificates in, when it issues any
    /// (`AppSettings::on_demand_zone`, which the proxy is built from): a
    /// generated host under it gets its certificate when it is first
    /// needed.
    pub on_demand: Option<String>,
    /// How the environment's generated hosts are opened when the control
    /// plane's proxy serves them ([`generated_hosts`]).
    pub generated: GeneratedHosts,
    /// Whether generated hosts are linked over HTTPS
    /// ([`generated_hosts_use_https`]). A worker never sends plain HTTP on
    /// to HTTPS, so that alone says how one it serves is opened.
    pub generated_links_https: bool,
}

impl Install {
    /// How a generated host served by `listener` is opened.
    pub fn generated_on(&self, listener: Listener) -> GeneratedHosts {
        match listener {
            Listener::ControlPlane => self.generated,
            Listener::Worker if self.generated_links_https => GeneratedHosts::Https,
            Listener::Worker => GeneratedHosts::PlainHttp,
        }
    }
}

/// The certificate visitors of an address get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Certificate {
    Valid,
    /// Valid for a few more days, and its last renewal failed.
    Expiring {
        on: DateTime<Utc>,
    },
    Expired {
        on: DateTime<Utc>,
    },
    /// One is being issued.
    Issuing,
    /// The address was added a moment ago and has none yet.
    JustAdded,
    /// None covers the name; why the last attempt failed, when one did.
    Missing {
        failure: Option<String>,
    },
    /// A wildcard certificate covers the name, but a worker serves the
    /// address and is only ever sent one named exactly like it.
    WildcardOnly,
    /// The address is served over plain HTTP: there is none to judge.
    PlainHttp,
}

/// Whether the certificate of this verdict's address is one Temps serves:
/// an address anyone can open, or one behind a sign-in, that is reachable
/// through a listener of Temps' own.
pub fn applies(verdict: &AddressReachability, resolution: &Resolution, install: &Install) -> bool {
    let direct = verdict
        .way_in
        .as_deref()
        .is_some_and(|way_in| way_in == "direct" || way_in.starts_with("direct:"));
    // A record Temps manages can be proxied by a CDN, which then ends TLS.
    let behind_cdn = matches!(
        resolution,
        Resolution::Ips(ips) if ips.iter().any(|ip: &IpAddr| temps_core::known_proxies::known_proxy(*ip).is_some())
    );
    let judged = match verdict.audience {
        Audience::Public => verdict.state == ReachState::Reachable,
        // A signed-in address is asked over HTTPS for its gate. With a
        // certificate that cannot be served that request fails, and says
        // only that the gate could not be checked. A gate that answered
        // wrongly stays what the address reports.
        Audience::SignedIn => {
            matches!(verdict.state, ReachState::Reachable | ReachState::Unknown)
        }
        Audience::Private | Audience::TailnetUsers | Audience::Unsupported => false,
    };
    judged && direct && !install.external_tls && !behind_cdn
}

/// Read the certificate of the address `host` from what is stored.
pub fn certificate(
    host: &str,
    facts: &CertificateFacts,
    source: AddressSource,
    install: &Install,
    now: DateTime<Utc>,
) -> Certificate {
    let within_window = |since: DateTime<Utc>| {
        now.signed_duration_since(since) < Duration::minutes(ISSUANCE_WINDOW_MINUTES)
    };
    let issuing = |row: &StoredCertificate| {
        ISSUING.contains(&row.status.as_str()) && within_window(row.updated_at)
    };
    let generated = source == AddressSource::Generated;
    let served = facts.served(now);
    // A generated host visitors open over plain HTTP works whatever is
    // stored for its name. With the proxy's default, it is one until a
    // certificate is stored for it: from then on plain HTTP is sent on to
    // HTTPS, and an expired certificate there keeps visitors out.
    let plain_http = generated
        && match install.generated_on(facts.listener) {
            GeneratedHosts::Https => false,
            GeneratedHosts::HttpsWhenStored => served.is_none(),
            GeneratedHosts::PlainHttp => true,
        };
    if plain_http {
        return Certificate::PlainHttp;
    }
    // An order for the name itself, or for the wildcard that covers it.
    let being_issued = facts.rows().any(issuing);
    if let Some(row) = served {
        return match row.expires {
            // A renewal that is running may replace it within minutes.
            Some(_) if row.expires.is_some_and(|on| on <= now) && being_issued => {
                Certificate::Issuing
            }
            Some(on) if on <= now => Certificate::Expired { on },
            Some(on)
                if row.status == domains::STATUS_ACTIVE_RENEWAL_FAILED
                    && on.signed_duration_since(now) <= Duration::days(EXPIRING_SOON_DAYS) =>
            {
                Certificate::Expiring { on }
            }
            // Without a recorded expiry there is nothing to hold against it.
            _ => Certificate::Valid,
        };
    }
    if being_issued {
        return Certificate::Issuing;
    }
    let failed = |row: &StoredCertificate| {
        row.failure
            .as_deref()
            .is_some_and(|failure| !failure.trim().is_empty())
    };
    match facts.rows().next() {
        // An attempt for the name itself failed: that is what to look at.
        Some(row) if failed(row) || !facts.only_a_wildcard_on_a_worker() => Certificate::Missing {
            failure: row.failure.clone(),
        },
        Some(_) => Certificate::WildcardOnly,
        // Nothing was asked for it yet, and it was only just added.
        None if facts.added.is_some_and(within_window) => Certificate::JustAdded,
        None if facts.only_a_wildcard_on_a_worker() => Certificate::WildcardOnly,
        // On-demand TLS issues it when the name is first needed, and only
        // for a name its zone admits: the proxy starts no order for any
        // other, so that one has no certificate and none is coming. Only
        // the control plane's proxy issues that way.
        None if generated
            && facts.listener == Listener::ControlPlane
            && install
                .on_demand
                .as_deref()
                .is_some_and(|zone| temps_config::zone_admits(zone, host)) =>
        {
            Certificate::Issuing
        }
        None => Certificate::Missing { failure: None },
    }
}

/// An install where Temps ends TLS itself: what [`served_by_temps`] assumes
/// before the install has been read.
const OWN_LISTENER: Install = Install {
    external_tls: false,
    on_demand: None,
    generated: GeneratedHosts::Https,
    generated_links_https: true,
};

/// Whether any of these verdicts could be about a certificate Temps
/// serves, before anything is read from the database: an install with no
/// such address pays nothing for this check.
pub fn served_by_temps(judged: &[(AddressReachability, Resolution)]) -> bool {
    judged
        .iter()
        .any(|(verdict, resolution)| applies(verdict, resolution, &OWN_LISTENER))
}

/// Judge the certificate of every address it applies to, and leave the
/// others as they are.
pub fn judge_all(
    judged: Vec<(AddressReachability, Resolution)>,
    install: &Install,
    directs: &[DirectIngress],
    rows: &[(String, StoredCertificate)],
    added: &HashMap<i32, DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Vec<AddressReachability> {
    judged
        .into_iter()
        .map(|(verdict, resolution)| {
            if !applies(&verdict, &resolution, install) {
                return verdict;
            }
            let facts = CertificateFacts::for_host(&verdict.address, rows)
                .added_at(
                    verdict
                        .custom_domain_id
                        .and_then(|id| added.get(&id).copied()),
                )
                .served_from(Listener::of(&resolution, directs));
            let certificate = certificate(&verdict.address, &facts, verdict.source, install, now);
            self::judged(verdict, certificate)
        })
        .collect()
}

/// The verdicts when what is stored could not be read. An address whose
/// certificate would have been judged is one Temps cannot tell about just
/// now: left reachable, it would end an outage a certificate opened, and
/// the same certificate would have to be confirmed as broken all over
/// again. `install` is `None` when that could not be read either.
pub fn unread(
    judged: Vec<(AddressReachability, Resolution)>,
    install: Option<&Install>,
    directs: &[DirectIngress],
) -> Vec<AddressReachability> {
    let install = install.unwrap_or(&OWN_LISTENER);
    judged
        .into_iter()
        .map(|(mut verdict, resolution)| {
            let plain_http = verdict.source == AddressSource::Generated
                && install.generated_on(Listener::of(&resolution, directs))
                    == GeneratedHosts::PlainHttp;
            if verdict.state == ReachState::Reachable
                && !plain_http
                && applies(&verdict, &resolution, install)
            {
                verdict.state = ReachState::Unknown;
                verdict.reason = format!(
                    "{} Its certificate could not be read just now.",
                    verdict.reason
                );
            }
            verdict
        })
        .collect()
}

/// Every name whose row the judgment of `hosts` reads: each host and the
/// one-label wildcard covering it.
pub fn names_to_read(hosts: &[String]) -> Vec<String> {
    let mut names: Vec<String> = hosts
        .iter()
        .flat_map(|host| std::iter::once(host.clone()).chain(domains::wildcard_covering(host)))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Whether generated hosts are linked over HTTPS, by the rule their links
/// are built with (`ConfigService::get_deployment_url_by_slug_with_source`):
/// the scheme of the console URL, HTTPS when it names none, and plain HTTP
/// on the proxy's port when no console URL is set.
pub fn generated_hosts_use_https(external_url: Option<&str>) -> bool {
    external_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .is_some_and(|url| !url.to_ascii_lowercase().starts_with("http://"))
}

/// How an environment's generated hosts are opened, from how their links
/// are built ([`generated_hosts_use_https`]) and from the proxy's rule for
/// a visitor who arrives over plain HTTP: what the environment says
/// (`environments.force_https`), and when it says nothing, the proxy's
/// default. That default sends every app on to HTTPS unless the console URL
/// says the install is plain HTTP (`ConfigService::url_scheme_of`, the same
/// function the proxy asks), and on a plain-HTTP install only a host with a
/// certificate stored.
///
/// The proxy can also be started with its redirect off for every host,
/// which is not known here: on such an install a generated host is still
/// judged as the proxy's default would serve it, although it opens over
/// plain HTTP too. An install with a proxy in front that ends TLS says so
/// in its settings, and nothing of it is judged.
pub fn generated_hosts(external_url: Option<&str>, force_https: Option<bool>) -> GeneratedHosts {
    if generated_hosts_use_https(external_url) {
        return GeneratedHosts::Https;
    }
    match force_https {
        Some(true) => GeneratedHosts::Https,
        Some(false) => GeneratedHosts::PlainHttp,
        None if temps_config::ConfigService::url_scheme_of(external_url) == "https" => {
            GeneratedHosts::Https
        }
        None => GeneratedHosts::HttpsWhenStored,
    }
}

/// A `domains` row without its certificate or key, which the judgment does
/// not need: only whether both are stored.
#[derive(Debug, FromQueryResult)]
struct CertificateRow {
    domain: String,
    status: String,
    served: bool,
    expiration_time: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
    last_error: Option<String>,
}

/// The stored certificate rows the judgment of `hosts` reads, by name: one
/// query, however many addresses.
pub async fn stored_certificates(
    db: &DatabaseConnection,
    hosts: &[String],
) -> Result<Vec<(String, StoredCertificate)>, DbErr> {
    let rows = domains::Entity::find()
        .select_only()
        .column(domains::Column::Domain)
        .column(domains::Column::Status)
        .column(domains::Column::ExpirationTime)
        .column(domains::Column::UpdatedAt)
        .column(domains::Column::LastError)
        .column_as(
            domains::Column::Certificate
                .is_not_null()
                .and(domains::Column::PrivateKey.is_not_null()),
            "served",
        )
        .filter(domains::Column::Domain.is_in(names_to_read(hosts)))
        .into_model::<CertificateRow>()
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.domain,
                StoredCertificate {
                    status: row.status,
                    served: row.served,
                    expires: row.expiration_time,
                    updated_at: row.updated_at,
                    failure: row.last_error,
                },
            )
        })
        .collect())
}

/// When a custom domain was added.
#[derive(Debug, FromQueryResult)]
struct CustomDomainAdded {
    id: i32,
    created_at: DateTime<Utc>,
}

/// The custom domains among `judged` whose certificate is judged, by id.
pub fn custom_domains_judged(
    judged: &[(AddressReachability, Resolution)],
    install: &Install,
) -> Vec<i32> {
    judged
        .iter()
        .filter(|(verdict, resolution)| applies(verdict, resolution, install))
        .filter_map(|(verdict, _)| verdict.custom_domain_id)
        .collect()
}

/// When each of the custom domains `ids` was added: one query, and none
/// when there is no custom domain to ask about.
pub async fn custom_domains_added(
    db: &DatabaseConnection,
    ids: &[i32],
) -> Result<HashMap<i32, DateTime<Utc>>, DbErr> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = project_custom_domains::Entity::find()
        .select_only()
        .column(project_custom_domains::Column::Id)
        .column(project_custom_domains::Column::CreatedAt)
        .filter(project_custom_domains::Column::Id.is_in(ids.iter().copied()))
        .into_model::<CustomDomainAdded>()
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.id, row.created_at))
        .collect())
}

fn day(at: DateTime<Utc>) -> String {
    at.format("%-d %B %Y").to_string()
}

fn open_certificates() -> ReachAction {
    ReachAction::new(ActionKind::OpenIngress, "Open certificates").with_href(CERTIFICATES_PATH)
}

/// The verdict once the certificate is known.
pub fn judged(mut verdict: AddressReachability, certificate: Certificate) -> AddressReachability {
    let host = verdict.address.clone();
    match certificate {
        Certificate::Valid | Certificate::PlainHttp => {}
        Certificate::Expiring { on } => {
            let message = format!(
                "The certificate for {host} expires on {} and its last renewal failed.",
                day(on)
            );
            verdict.reason = format!("{} {message}", verdict.reason);
            if verdict.action.is_none() {
                verdict.action = Some(open_certificates());
            }
            verdict.findings.push(ReachFinding {
                kind: FindingKind::CertificateExpiring,
                level: FindingLevel::Warning,
                message,
                action: Some(open_certificates()),
            });
        }
        Certificate::Expired { on } => {
            verdict.state = ReachState::NotReachable;
            verdict.reason = format!("The certificate for {host} expired on {}.", day(on));
            verdict.action = Some(open_certificates());
        }
        Certificate::Issuing => {
            verdict.state = ReachState::Checking;
            verdict.reason = format!("A certificate for {host} is being issued.");
            verdict.action = Some(ReachAction::new(ActionKind::Wait, "Wait a moment"));
        }
        Certificate::JustAdded => {
            verdict.state = ReachState::Checking;
            verdict.reason = format!("{host} was just added and has no certificate yet.");
            verdict.action = Some(open_certificates());
        }
        Certificate::Missing { failure } => {
            verdict.state = ReachState::NotReachable;
            verdict.reason = match failure.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
                Some(failure) => {
                    let shown: String = failure.chars().take(FAILURE_SHOWN).collect();
                    format!(
                        "No certificate covers {host}. The last attempt to issue one failed: \
                         {shown}"
                    )
                }
                None => format!("No certificate covers {host}."),
            };
            verdict.action = Some(open_certificates());
        }
        Certificate::WildcardOnly => {
            verdict.state = ReachState::NotReachable;
            verdict.reason = format!(
                "No certificate is stored for {host} itself. A wildcard certificate covers it, \
                 but the worker that serves {host} is only given a certificate issued for that \
                 exact name."
            );
            verdict.action = Some(open_certificates());
        }
    }
    verdict
}

#[cfg(test)]
mod tests {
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
        let generated = |install: &Install| {
            certificate(HOST, &nothing, AddressSource::Generated, install, now())
        };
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
    fn the_rows_read_are_each_name_and_the_wildcard_covering_it() {
        assert_eq!(
            names_to_read(&[
                "shop.example.com".to_string(),
                "www.example.com".to_string(),
                "localhost".to_string(),
            ]),
            [
                "*.example.com",
                "localhost",
                "shop.example.com",
                "www.example.com"
            ]
        );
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
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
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

        let mut rows = stored_certificates(db.as_ref(), &["shop.example.com".to_string()])
            .await
            .expect("read");
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["*.example.com", "shop.example.com"]);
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
}
