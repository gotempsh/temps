// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Automatic bans (ADR 066, D9): acting on a proposal without waiting for
//! an approval, for a time that grows with every ban.
//!
//! Off by default. While `shield.auto_ban.enabled` is on, each learning pass
//! bans the pending addresses whose events of the last hour hold one exploit
//! attempt, or `probe_threshold` probes for leaked secrets. Only events after
//! the address's last ban ended count, so what was sent during a ban never
//! starts the next one.
//!
//! | | |
//! |---|---|
//! | How long | `first_ban_minutes`, times `backoff_multiplier` per ban in a row, up to `max_ban_minutes` |
//! | Starting over | `forget_after_days` after the last ban ended, or when an admin lifts one |
//! | Never banned | addresses on a private network, of a CDN or trusted proxy, with an operator allow entry, or that somebody signed in to the console from lately ([`Protected`]) |
//! | Challenged instead of blocked | addresses many people share, and clients that look like a browser, an app's web view or a search engine's crawler |
//!
//! The last row is what keeps the rule from being turned on visitors: any
//! page can make its own visitors' browsers request `/.env` here or link a
//! crawler to it, and behind a VPN exit one scanner shares its address with
//! everybody else. A person passes the challenge and a crawler whose address
//! verifies is let through it; a scanner does neither, whatever it says it
//! is. Only a client that claims to be none of them is blocked.
//!
//! A ban is kept beside the admin's decision on the `shield_observed` row,
//! never over it: approving, rejecting or allowing an address always wins.

use std::collections::HashSet;
use std::net::IpAddr;

use ipnetwork::IpNetwork;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};
use serde::Serialize;
use temps_config::ShieldAutoBanSettings;
use temps_core::known_proxies::is_shared_egress;
use temps_core::security_events::{
    SECOND_FACTOR_SIGN_IN_OPERATION, SIGN_IN_OPERATION, SIGN_IN_PENDING_FIELD,
};
use temps_core::ways_in::cidr_is_private;
use temps_shield::{browsers, crawlers, signatures, ListVerdict};
use tracing::warn;

use crate::bunny_ips::BUNNY_TRUST;
use crate::cloudflare_ips::CLOUDFLARE_TRUST;

/// Most addresses one pass bans, those with the most exploits first. The
/// next pass, half a minute later, takes the rest.
pub(super) const MAX_BANS_PER_PASS: u64 = 500;
/// Most pending addresses one pass weighs, the most recently seen first.
const MAX_CANDIDATES: i64 = 10_000;
/// Distinct (User-Agent, JA4) pairs read per address, to tell a browser. An
/// address with this many may have more, unread, and is challenged.
pub(super) const MAX_CLIENTS: usize = 16;
/// Of each User-Agent; the browser's name comes well before.
pub(super) const MAX_AGENT_CHARS: usize = 256;
/// An address somebody signed in to the console from this lately is not
/// banned.
const SIGNED_IN_WITHIN_DAYS: i32 = 30;
/// Most operator allow entries read; a scope holds at most 500.
const MAX_ALLOWED: i64 = 1_000;

/// What `shield_events.signature` holds for a probe rather than an exploit
/// (D8).
pub(crate) fn probe_signatures() -> Vec<String> {
    signatures::SIGNATURES
        .iter()
        .filter(|signature| signature.recon())
        .map(|signature| signature.cve.unwrap_or(signature.id).to_string())
        .collect()
}

/// A pending address that may be banned now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub id: i64,
    pub ip: IpAddr,
    /// Bans in a row so far; 0 once the last one is forgotten.
    pub offences: u32,
    /// Only events after this count, in Unix milliseconds.
    pub since_ms: i64,
}

/// What a candidate's events since then say about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Offence {
    pub exploits: u64,
    pub probes: u64,
    /// The User-Agent and JA4 (empty when there was none) of each client
    /// that sent them, at most [`MAX_CLIENTS`].
    pub clients: Vec<(String, String)>,
}

/// One automatic ban, as it is written and audited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ban {
    #[serde(skip)]
    pub id: i64,
    pub subject: String,
    /// `block` or `challenge`.
    pub verdict: &'static str,
    /// Which ban in a row this is, from 1.
    pub offence: u32,
    pub minutes: u32,
}

/// The ban `offence` earns `candidate`, if any.
pub(super) fn decide(
    settings: &ShieldAutoBanSettings,
    candidate: &Candidate,
    offence: &Offence,
) -> Option<Ban> {
    if offence.exploits == 0 && offence.probes < u64::from(settings.probe_threshold) {
        return None;
    }
    // A block is lifted for nobody, so it is kept for an address where
    // nothing could be a person or a search engine. With as many clients as
    // are read there may be one more that is, so that is not known.
    let challenged = is_shared_egress(candidate.ip)
        || offence.clients.len() >= MAX_CLIENTS
        || offence.clients.iter().any(|(user_agent, ja4)| {
            looks_like_a_browser(user_agent, ja4) || crawlers::claimed(user_agent).is_some()
        });
    let verdict = if challenged {
        ListVerdict::Challenge
    } else {
        ListVerdict::Block
    };
    let number = candidate.offences.saturating_add(1);
    Some(Ban {
        id: candidate.id,
        subject: candidate.ip.to_canonical().to_string(),
        verdict: verdict.as_str(),
        offence: number,
        minutes: settings.ban_minutes(number),
    })
}

/// Whether a client may be somebody's browser: its fingerprint is one, or
/// its User-Agent claims one, or the web view of an app, and the fingerprint
/// does not say otherwise.
fn looks_like_a_browser(user_agent: &str, ja4: &str) -> bool {
    browsers::is_known_browser(ja4)
        || ((browsers::claimed_browser(user_agent).is_some()
            || browsers::claimed_web_view(user_agent))
            && (ja4.is_empty() || browsers::tool_behind(ja4).is_none()))
}

/// The addresses a rule never bans, however they behave.
pub(crate) struct Protected {
    /// Trusted reverse proxies and platform-wide operator allow entries.
    networks: Vec<IpNetwork>,
    signed_in: HashSet<IpAddr>,
}

impl Protected {
    /// What protects any of `addresses`.
    pub(crate) async fn load<C: ConnectionTrait>(
        conn: &C,
        trusted_proxies: &[String],
        addresses: &[IpAddr],
    ) -> Result<Self, DbErr> {
        let mut networks = Vec::new();
        for proxy in trusted_proxies {
            match proxy.trim().parse::<IpNetwork>() {
                Ok(network) => networks.push(network),
                Err(error) => {
                    warn!(proxy = %proxy, %error, "Skipping a trusted proxy that does not parse")
                }
            }
        }
        let allowed = conn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT network::text AS network FROM shield_operator_entries \
                 WHERE scope = 'platform' AND verdict = 'allow' AND network IS NOT NULL \
                   AND (expires_at IS NULL OR expires_at > now()) LIMIT $1",
                [MAX_ALLOWED.into()],
            ))
            .await?;
        for row in allowed {
            let network: String = row.try_get("", "network")?;
            match network.parse::<IpNetwork>() {
                Ok(network) => networks.push(network),
                Err(error) => {
                    warn!(network = %network, %error, "Skipping an operator allow entry that does not parse")
                }
            }
        }
        let texts: Vec<String> = addresses
            .iter()
            .map(|ip| ip.to_canonical().to_string())
            .collect();
        let rows = conn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT g.ip_address FROM ip_geolocations g \
                 WHERE g.ip_address IN (SELECT jsonb_array_elements_text($1::jsonb)) \
                   AND EXISTS (SELECT 1 FROM audit_logs a WHERE a.ip_address_id = g.id \
                       AND (a.operation_type = $4 \
                            OR (a.operation_type = $3 AND strpos(a.data, $5) = 0)) \
                       AND a.audit_date > now() - make_interval(days => $2))",
                [
                    serde_json::to_value(&texts)
                        .map_err(|e| DbErr::Custom(e.to_string()))?
                        .into(),
                    SIGNED_IN_WITHIN_DAYS.into(),
                    // A sign-in completed with a second factor is recorded
                    // under the second.
                    SIGN_IN_OPERATION.into(),
                    SECOND_FACTOR_SIGN_IN_OPERATION.into(),
                    // A row that names a step still to be completed (a
                    // second factor, a password change) signed nobody in.
                    // The payload is the compact JSON the audit log writes,
                    // so a step that is named reads `"pending_step":"…"`.
                    format!("\"{SIGN_IN_PENDING_FIELD}\":\"").into(),
                ],
            ))
            .await?;
        let mut signed_in = HashSet::with_capacity(rows.len());
        for row in rows {
            if let Ok(ip) = row.try_get::<String>("", "ip_address")?.parse::<IpAddr>() {
                signed_in.insert(ip.to_canonical());
            }
        }
        Ok(Self {
            networks,
            signed_in,
        })
    }

    pub(crate) fn covers(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        ip.is_unspecified()
            || ip.is_multicast()
            || cidr_is_private(&ip.to_string()) != Some(false)
            || CLOUDFLARE_TRUST.is_cloudflare(ip)
            || BUNNY_TRUST.is_bunny(ip)
            || self.signed_in.contains(&ip)
            || self.networks.iter().any(|network| network.contains(ip))
    }
}

/// Those of `addresses` an admin has decided on. The rule bans only what
/// still waits for a decision, so it leaves these alone until theirs expires.
pub(crate) async fn decided<C: ConnectionTrait>(
    conn: &C,
    addresses: &[IpAddr],
) -> Result<HashSet<IpAddr>, DbErr> {
    let texts: Vec<String> = addresses
        .iter()
        .map(|ip| ip.to_canonical().to_string())
        .collect();
    let rows = conn
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT subject FROM shield_observed \
             WHERE kind = 'ip' AND status <> 'pending' AND expires_at > now() \
               AND subject IN (SELECT jsonb_array_elements_text($1::jsonb))",
            [serde_json::to_value(&texts)
                .map_err(|e| DbErr::Custom(e.to_string()))?
                .into()],
        ))
        .await?;
    let mut decided = HashSet::with_capacity(rows.len());
    for row in rows {
        if let Ok(ip) = row.try_get::<String>("", "subject")?.parse::<IpAddr>() {
            decided.insert(ip.to_canonical());
        }
    }
    Ok(decided)
}

/// Pending addresses proposed for a block, not banned now, with evidence
/// newer than their last ban and inside the window.
pub(super) async fn candidates<C: ConnectionTrait>(
    conn: &C,
    settings: &ShieldAutoBanSettings,
    window_start_ms: i64,
) -> Result<Vec<Candidate>, DbErr> {
    let rows = conn
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, subject, \
                 CASE WHEN banned_until > now() - make_interval(days => $2) \
                     THEN offences ELSE 0 END AS offences, \
                 GREATEST($1::bigint, \
                     ceil(extract(epoch FROM banned_until) * 1000)::bigint) AS since_ms \
             FROM shield_observed \
             WHERE kind = 'ip' AND status = 'pending' AND verdict = 'block' \
               AND expires_at > now() \
               AND (banned_until IS NULL OR banned_until <= now()) \
               AND last_seen > GREATEST(banned_until, \
                   to_timestamp(0) + $1 * interval '1 millisecond') \
             ORDER BY last_seen DESC LIMIT $3",
            [
                window_start_ms.into(),
                i32::try_from(settings.forget_after_days)
                    .unwrap_or(i32::MAX)
                    .into(),
                MAX_CANDIDATES.into(),
            ],
        ))
        .await?;
    let mut candidates = Vec::with_capacity(rows.len());
    for row in rows {
        // Learning wrote it from an address; anything else is not one.
        let Ok(ip) = row.try_get::<String>("", "subject")?.parse::<IpAddr>() else {
            continue;
        };
        candidates.push(Candidate {
            id: row.try_get("", "id")?,
            ip,
            offences: u32::try_from(row.try_get::<i32>("", "offences")?).unwrap_or(0),
            since_ms: row.try_get("", "since_ms")?,
        });
    }
    Ok(candidates)
}

/// Writes the bans. They were decided from rows read earlier, outside this
/// transaction: a row an admin decided meanwhile, or another control plane
/// banned, is left alone. The returned bans are the ones that took effect.
pub(super) async fn store(txn: &DatabaseTransaction, bans: Vec<Ban>) -> Result<Vec<Ban>, DbErr> {
    #[derive(Serialize)]
    struct Row<'a> {
        id: i64,
        verdict: &'a str,
        offence: u32,
        minutes: u32,
    }
    if bans.is_empty() {
        return Ok(bans);
    }
    let rows: Vec<Row<'_>> = bans
        .iter()
        .map(|ban| Row {
            id: ban.id,
            verdict: ban.verdict,
            offence: ban.offence,
            minutes: ban.minutes,
        })
        .collect();
    let stored: HashSet<i64> = txn
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE shield_observed o SET \
                 banned_at = now(), \
                 banned_until = now() + make_interval(mins => b.minutes), \
                 ban_verdict = b.verdict, \
                 offences = b.offence, \
                 expires_at = GREATEST(o.expires_at, now() + make_interval(mins => b.minutes)) \
             FROM jsonb_to_recordset($1::jsonb) \
                 AS b(id bigint, verdict text, offence int, minutes int) \
             WHERE o.id = b.id AND o.status = 'pending' \
               AND (o.banned_until IS NULL OR o.banned_until <= now()) \
             RETURNING o.id",
            [serde_json::to_value(&rows)
                .map_err(|e| DbErr::Custom(e.to_string()))?
                .into()],
        ))
        .await?
        .iter()
        .map(|row| row.try_get("", "id"))
        .collect::<Result<_, _>>()?;
    Ok(bans
        .into_iter()
        .filter(|ban| stored.contains(&ban.id))
        .collect())
}

/// Ends every automatic ban: what turning the setting off does. How often an
/// address was banned stays, for when it is turned on again.
pub(super) async fn lift_all(txn: &DatabaseTransaction) -> Result<u64, DbErr> {
    Ok(txn
        .execute(Statement::from_string(
            DatabaseBackend::Postgres,
            "UPDATE shield_observed SET banned_until = now() \
             WHERE status = 'pending' AND banned_until > now()",
        ))
        .await?
        .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHROME: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";
    const IOS_WEB_VIEW: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) \
                                AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
    const CHROME_JA4: &str = "t13d1516h2_8daaf6152771_02713d6af862";
    const CURL_JA4: &str = "t13d3012h2_1d37bd780c83_882d495ac381";
    const UNKNOWN_JA4: &str = "t13d1311h2_f57a46bbacb6_ab7e3b40a677";

    fn candidate(ip: &str, offences: u32) -> Candidate {
        Candidate {
            id: 1,
            ip: ip.parse().unwrap(),
            offences,
            since_ms: 0,
        }
    }

    fn by(clients: &[(&str, &str)]) -> Offence {
        Offence {
            exploits: 1,
            probes: 0,
            clients: clients
                .iter()
                .map(|(agent, ja4)| (agent.to_string(), ja4.to_string()))
                .collect(),
        }
    }

    fn verdict(ip: &str, offence: &Offence) -> &'static str {
        decide(
            &ShieldAutoBanSettings::default(),
            &candidate(ip, 0),
            offence,
        )
        .unwrap()
        .verdict
    }

    #[test]
    fn one_exploit_or_enough_probes_bans() {
        let settings = ShieldAutoBanSettings::default();
        let who = candidate("45.33.40.7", 0);
        let probes = |probes| Offence {
            probes,
            ..Offence::default()
        };
        assert_eq!(decide(&settings, &who, &probes(4)), None);
        let ban = decide(&settings, &who, &probes(5)).unwrap();
        assert_eq!(
            (ban.verdict, ban.offence, ban.minutes),
            ("block", 1, settings.first_ban_minutes)
        );
        assert!(decide(&settings, &who, &by(&[])).is_some());
    }

    #[test]
    fn each_ban_in_a_row_backs_off_further() {
        let settings = ShieldAutoBanSettings {
            first_ban_minutes: 10,
            backoff_multiplier: 3,
            max_ban_minutes: 60,
            ..ShieldAutoBanSettings::default()
        };
        let minutes: Vec<u32> = (0..4)
            .map(|offences| {
                decide(&settings, &candidate("45.33.40.7", offences), &by(&[]))
                    .unwrap()
                    .minutes
            })
            .collect();
        assert_eq!(minutes, [10, 30, 60, 60]);
    }

    /// A page can make its visitors' browsers send a probe, so whatever
    /// could be a browser is challenged; a tool that only says so is not.
    #[test]
    fn what_may_be_a_browser_is_challenged_not_blocked() {
        let ip = "45.33.40.7";
        assert_eq!(verdict(ip, &by(&[(CHROME, CHROME_JA4)])), "challenge");
        assert_eq!(verdict(ip, &by(&[("curl/8.5.0", CHROME_JA4)])), "challenge");
        assert_eq!(verdict(ip, &by(&[(CHROME, "")])), "challenge");
        assert_eq!(verdict(ip, &by(&[(CHROME, UNKNOWN_JA4)])), "challenge");
        // One browser among scanners is enough: somebody shares the address.
        assert_eq!(
            verdict(ip, &by(&[("curl/8.5.0", CURL_JA4), (CHROME, CHROME_JA4)])),
            "challenge"
        );
        assert_eq!(verdict(ip, &by(&[(CHROME, CURL_JA4)])), "block");
        assert_eq!(verdict(ip, &by(&[("curl/8.5.0", "")])), "block");
        assert_eq!(verdict(ip, &by(&[("", UNKNOWN_JA4)])), "block");
    }

    /// A page opened inside an app is somebody reading it, though its
    /// User-Agent names no browser.
    #[test]
    fn an_apps_web_view_is_challenged_not_blocked() {
        let ip = "45.33.40.7";
        assert_eq!(verdict(ip, &by(&[(IOS_WEB_VIEW, "")])), "challenge");
        assert_eq!(
            verdict(ip, &by(&[(IOS_WEB_VIEW, UNKNOWN_JA4)])),
            "challenge"
        );
        // A tool's fingerprint under it says otherwise.
        assert_eq!(verdict(ip, &by(&[(IOS_WEB_VIEW, CURL_JA4)])), "block");
    }

    /// Anybody can link a search engine to an exploit path. A challenge is
    /// lifted for a crawler whose address verifies and a block never is, so
    /// what claims one is challenged: the real one keeps indexing and one
    /// that only says so stays out.
    #[test]
    fn what_claims_a_search_crawler_is_challenged_not_blocked() {
        let ip = "45.33.40.7";
        for crawler in [
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
            "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; bingbot/2.0; \
             +http://www.bing.com/bingbot.htm) Chrome/141.0.0.0 Safari/537.36",
        ] {
            assert_eq!(verdict(ip, &by(&[(crawler, "")])), "challenge");
            assert_eq!(verdict(ip, &by(&[(crawler, UNKNOWN_JA4)])), "challenge");
            assert_eq!(verdict(ip, &by(&[(crawler, CURL_JA4)])), "challenge");
        }
        // A bot nobody verifies is a tool like any other.
        assert_eq!(
            verdict(ip, &by(&[("Mozilla/5.0 (compatible; examplebot/1.0)", "")])),
            "block"
        );
    }

    /// Only so many clients are read. An address with that many may have a
    /// browser among those that were not, so it is challenged.
    #[test]
    fn more_clients_than_are_read_is_challenged() {
        let ip = "45.33.40.7";
        let tools = |count: usize| -> Vec<(String, &'static str)> {
            (0..count)
                .map(|n| (format!("scanner/{n}"), CURL_JA4))
                .collect()
        };
        let by_tools = |count: usize| {
            let tools = tools(count);
            let clients: Vec<(&str, &str)> =
                tools.iter().map(|(ua, ja4)| (ua.as_str(), *ja4)).collect();
            verdict(ip, &by(&clients))
        };
        assert_eq!(by_tools(MAX_CLIENTS - 1), "block");
        assert_eq!(by_tools(MAX_CLIENTS), "challenge");
    }

    #[test]
    fn an_address_many_people_share_is_challenged() {
        assert_eq!(
            verdict("104.28.1.1", &by(&[("curl/8.5.0", CURL_JA4)])),
            "challenge"
        );
    }

    #[test]
    fn proxies_private_and_signed_in_addresses_are_protected() {
        let protected = Protected {
            networks: vec!["45.33.41.0/24".parse().unwrap()],
            signed_in: HashSet::from(["45.33.42.7".parse().unwrap()]),
        };
        for ip in [
            "10.0.0.5",
            "100.64.0.1",
            "127.0.0.1",
            "::1",
            "fd00::1",
            "0.0.0.0",
            "::ffff:192.168.1.1",
            // A CDN's edge: the visitor behind it is not known.
            "104.16.0.1",
            "45.33.41.200",
            "45.33.42.7",
            "::ffff:45.33.42.7",
        ] {
            assert!(protected.covers(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["45.33.40.7", "45.33.42.8", "2600:3c00::7"] {
            assert!(!protected.covers(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn probes_are_told_from_exploits_as_events_name_them() {
        let probes = probe_signatures();
        assert!(probes.iter().any(|s| s == "secrets-probe"));
        assert!(!probes.iter().any(|s| s == "CVE-2021-41773"));
    }
}
