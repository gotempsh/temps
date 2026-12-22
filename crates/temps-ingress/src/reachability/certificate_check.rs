// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Can visitors open the address securely?
//!
//! DNS pointing at Temps says a visitor arrives; it does not say the HTTPS
//! handshake works. For an address whose TLS ends at this Temps (the control
//! plane's proxy or a worker's direct ingress), this reads the certificate
//! that listener would serve for the name from what Temps stores, with no
//! network ([`Listener`]). The control plane's proxy serves the row named
//! exactly like the address, else the one-label wildcard covering it, else
//! the wildcard named after the address when its certificate lists the
//! address (`example.com` from `*.example.com`), each only when it holds a
//! certificate and its key ([`temps_entities::domains::wildcard_covering`]
//! and [`temps_entities::domains::base_name_wildcard`], the proxy's own
//! rule).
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
//! needs: the rows of an environment's names, without their keys, and with
//! only the one fact the judgment needs from a wildcard's certificate.

use std::collections::HashMap;
use std::net::IpAddr;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryFilter, QueryOrder,
    QuerySelect,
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
    /// For a wildcard row (`*.example.com`): whether its certificate also
    /// lists the base name (`example.com`), which the proxy then serves from
    /// it. Always false for a row named exactly.
    pub lists_base_name: bool,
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
    /// The wildcard row the proxy would serve it from: the one-label
    /// wildcard covering it, or the wildcard named after it when that
    /// certificate lists it.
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
        let exact = named(host);
        let covering = domains::wildcard_covering(host).and_then(|name| named(&name));
        // The proxy reads the exact row before the base-name wildcard and
        // keeps whichever it found under the host's own name, so a servable
        // exact row is always what a visitor gets, expired or not: the
        // base-name wildcard counts only when there is none.
        let base_name = domains::base_name_wildcard(host)
            .and_then(|name| named(&name))
            .filter(|row| row.lists_base_name)
            .filter(|_| !exact.as_ref().is_some_and(|row| row.served));
        // The proxy falls through to the base-name wildcard only when the
        // covering one cannot answer a handshake.
        let wildcard = match (covering, base_name) {
            (Some(covering), Some(base_name)) if !covering.served && base_name.served => {
                Some(base_name)
            }
            (Some(covering), _) => Some(covering),
            (None, base_name) => base_name,
        };
        Self {
            exact,
            wildcard,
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

/// Every name whose row the judgment of `hosts` reads: each host, the
/// one-label wildcard covering it, and the wildcard named after it.
pub fn names_to_read(hosts: &[String]) -> Vec<String> {
    let mut names: Vec<String> = hosts
        .iter()
        .flat_map(|host| {
            std::iter::once(host.clone())
                .chain(domains::wildcard_covering(host))
                .chain(domains::base_name_wildcard(host))
        })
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

/// A `domains` row without its key, which the judgment does not need: only
/// whether both are stored. The certificate is read only to learn whether a
/// wildcard lists its base name, then dropped.
#[derive(Debug, Clone, FromQueryResult)]
struct CertificateRow {
    domain: String,
    status: String,
    served: bool,
    expiration_time: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
    last_error: Option<String>,
    certificate: Option<String>,
}

/// The stored certificate rows the judgment of `hosts` reads, by name: one
/// query, however many addresses.
pub async fn stored_certificates(
    db: &DatabaseConnection,
    hosts: &[String],
) -> Result<Vec<(String, StoredCertificate)>, DbErr> {
    let names: Vec<String> = names_to_read(hosts)
        .iter()
        .map(|name| domains::normalize_name(name))
        .collect();
    let rows = domains::Entity::find()
        .select_only()
        .column(domains::Column::Domain)
        .column(domains::Column::Status)
        .column(domains::Column::ExpirationTime)
        .column(domains::Column::UpdatedAt)
        .column(domains::Column::LastError)
        .column(domains::Column::Certificate)
        .column_as(
            domains::Column::Certificate
                .is_not_null()
                .and(domains::Column::PrivateKey.is_not_null()),
            "served",
        )
        .filter(domains::stored_under_any_spelling(names.iter().cloned()))
        .order_by_asc(domains::Column::Id)
        .into_model::<CertificateRow>()
        .all(db)
        .await?;
    // Each name judged by the row the proxy serves for it
    // (`domains::pick_by_name`): a legacy row stored with capitals counts,
    // under the name it serves; several such rows serve nothing.
    // A row equals at most one of the distinct canonical names ignoring
    // case, so no row is picked twice.
    let picked: Vec<CertificateRow> = names
        .iter()
        .filter_map(|name| {
            domains::pick_by_name(name, rows.iter(), |row| row.domain.as_str())
                .one()
                .map(|row| CertificateRow {
                    domain: name.clone(),
                    ..row.clone()
                })
        })
        .collect();
    Ok(picked
        .into_iter()
        .map(|row| {
            let lists_base_name = row.domain.strip_prefix("*.").is_some_and(|base| {
                row.certificate.as_deref().is_some_and(|pem| {
                    temps_core::certificate_names::pem_leaf_lists_dns_name(pem, base)
                })
            });
            (
                row.domain,
                StoredCertificate {
                    status: row.status,
                    served: row.served,
                    expires: row.expiration_time,
                    updated_at: row.updated_at,
                    failure: row.last_error,
                    lists_base_name,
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
mod tests;
