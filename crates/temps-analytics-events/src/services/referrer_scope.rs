// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Self-referral handling shared by the Postgres and ClickHouse read paths.
//!
//! A referrer that is the project's own site (same host, or a subdomain of it,
//! or its parent) is navigation inside the site, not an acquisition source.
//! Channel classification already treats it as `Direct` through
//! [`temps_analytics::is_same_site`]; this module applies the *same* rule when
//! the referrer breakdown is built, at query time, so the stored events keep
//! their raw `referrer_hostname`.
//!
//! The site's hosts are the project's custom domains, its environment domains
//! and, per event, the event's own `hostname` column.

use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, JoinType, QueryFilter, QuerySelect, RelationTrait,
};
use temps_entities::{environment_domains, environments, project_custom_domains};

use super::events_service::EventsError;
use crate::types::PropertyBreakdownFilters;

/// Display label for the "no referrer" bucket. Applied only when a response is
/// built ([`label_referrer_value`]); queries group on the raw (empty) key so a
/// real hostname can never merge into it.
pub const NO_REFERRER_LABEL: &str = "Direct";

/// Lowercase, strip trailing dots and a leading wildcard label, matching
/// `is_same_site`'s normalisation. A custom domain may be a wildcard
/// (`*.example.test`); its site is the base host, since every host it serves
/// is a subdomain of it.
fn normalize(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    let host = host.strip_prefix("*.").unwrap_or(host);
    host.to_ascii_lowercase()
}

/// Normalise, drop empties and de-duplicate a list of site hosts, then drop
/// every host that is a subdomain of another listed host.
///
/// Dropping those is exact, not a cap: a referrer that is the same site as
/// `app.example.test` is the same site as `example.test` (equal, a subdomain,
/// or a parent of it), so `example.test` alone excludes it. No host is ever
/// discarded for size; the list covers every configured domain.
pub fn normalize_site_hosts<I, S>(hosts: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut all: Vec<String> = hosts
        .into_iter()
        .map(|h| normalize(h.as_ref()))
        .filter(|h| !h.is_empty())
        .collect();
    all.sort();
    all.dedup();
    let set: std::collections::HashSet<&str> = all.iter().map(String::as_str).collect();
    // A host is redundant when a suffix after one of its dots (a parent
    // domain) is itself listed: O(labels) per host, linear overall.
    let redundant = |host: &str| {
        host.match_indices('.')
            .any(|(i, _)| set.contains(&host[i + 1..]))
    };
    all.iter().filter(|h| !redundant(h)).cloned().collect()
}

/// ClickHouse's default `max_query_size` (bytes of query text it will parse).
const CH_DEFAULT_MAX_QUERY_SIZE: usize = 262_144;

/// The `max_query_size` a ClickHouse query needs once `hosts` are inlined
/// into `sql` as an `Array(String)` literal, or `None` when the default is
/// enough. The client inlines binds into the query text, so a project with
/// thousands of domains would otherwise fail to parse instead of being
/// filtered. Upper bound: every byte escaped, plus quotes and a comma each.
pub fn ch_max_query_size_for(sql: &str, hosts: &[String]) -> Option<usize> {
    let hosts_bytes: usize = hosts.iter().map(|h| 2 * h.len() + 3).sum();
    // `[` `]` plus headroom for the query's other small, fixed-width binds.
    let needed = sql.len() + hosts_bytes + 2 + 4096;
    (needed > CH_DEFAULT_MAX_QUERY_SIZE).then_some(needed)
}

/// True when `referrer` is the same site as any of `site_hosts`.
/// Reference implementation of the rule the SQL fragments below encode.
pub fn is_self_referral(referrer: &str, site_hosts: &[String]) -> bool {
    site_hosts
        .iter()
        .any(|host| temps_analytics::is_same_site(referrer, host))
}

/// Map the raw (empty / NULL) no-referrer key to its display label.
pub fn label_referrer_value(raw: String) -> String {
    if raw.is_empty() {
        NO_REFERRER_LABEL.to_string()
    } else {
        raw
    }
}

/// [`label_referrer_value`] when `is_referrer`, otherwise the value untouched.
pub fn label_if_referrer(is_referrer: bool, raw: String) -> String {
    if is_referrer {
        label_referrer_value(raw)
    } else {
        raw
    }
}

/// Whether a property breakdown drops same-site referrers.
///
/// It does for the referrer breakdown itself and for any breakdown filtered
/// to one named referrer (the pages under a referrer row), so the drill-down
/// counts the same population as the row it opened from. It does not when
/// drilling down from a channel, whose overview already counted those
/// visitors, nor for the "Direct" filter, which has no referrer to compare.
pub fn excludes_self_referrals(
    groups_by_referrer: bool,
    filters: &PropertyBreakdownFilters,
) -> bool {
    filters.channel.is_none()
        && (groups_by_referrer
            || filters
                .referrer
                .as_deref()
                .is_some_and(|r| r != NO_REFERRER_LABEL))
}

/// [`load_site_hosts`] when `enabled`, otherwise no hosts and no query.
pub async fn load_site_hosts_if(
    enabled: bool,
    db: &DatabaseConnection,
    project_id: i32,
) -> Result<Vec<String>, EventsError> {
    if enabled {
        load_site_hosts(db, project_id).await
    } else {
        Ok(Vec::new())
    }
}

/// Postgres `AND`-able condition keeping rows whose referrer is NOT same-site.
///
/// `hosts_param` is the 1-based index of a `text[]` parameter holding
/// [`normalize_site_hosts`]. The event's own `e.hostname` is checked as well.
/// Dot-boundary comparison uses `right()`/`length()` rather than `LIKE`, so
/// `_` and `%` in a host are never wildcards.
pub fn pg_exclude_self_referrals(hosts_param: usize) -> String {
    format!(
        r#"(NULLIF(e.referrer_hostname, '') IS NULL OR NOT EXISTS (
            SELECT 1
            FROM unnest(array_append(${hosts_param}::text[], lower(rtrim(e.hostname, '.')))) AS d(host)
            CROSS JOIN LATERAL (SELECT lower(rtrim(e.referrer_hostname, '.')) AS ref) r
            WHERE d.host <> '' AND r.ref <> ''
              AND (r.ref = d.host
                   OR right(r.ref, length(d.host) + 1) = '.' || d.host
                   OR right(d.host, length(r.ref) + 1) = '.' || r.ref)
        ))"#
    )
}

/// ClickHouse `AND`-able condition; takes one `Array(String)` bind
/// ([`normalize_site_hosts`]) and also checks the event's own `hostname`.
pub const CH_EXCLUDE_SELF_REFERRALS: &str = r#"(referrer_hostname = '' OR NOT arrayExists(
                      h -> h != ''
                           AND (lower(trim(TRAILING '.' FROM referrer_hostname)) = h
                                OR endsWith(lower(trim(TRAILING '.' FROM referrer_hostname)), concat('.', h))
                                OR endsWith(h, concat('.', lower(trim(TRAILING '.' FROM referrer_hostname))))),
                      arrayPushBack(?, lower(trim(TRAILING '.' FROM hostname)))))"#;

/// The hosts that make up a project's own site.
pub async fn load_site_hosts(
    db: &DatabaseConnection,
    project_id: i32,
) -> Result<Vec<String>, EventsError> {
    let custom: Vec<String> = project_custom_domains::Entity::find()
        .select_only()
        .column(project_custom_domains::Column::Domain)
        .filter(project_custom_domains::Column::ProjectId.eq(project_id))
        .into_tuple()
        .all(db)
        .await?;
    let env: Vec<String> = environment_domains::Entity::find()
        .select_only()
        .column(environment_domains::Column::Domain)
        .join(
            JoinType::InnerJoin,
            environment_domains::Relation::Environment.def(),
        )
        .filter(environments::Column::ProjectId.eq(project_id))
        .into_tuple()
        .all(db)
        .await?;
    Ok(normalize_site_hosts(custom.into_iter().chain(env)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(h: &[&str]) -> Vec<String> {
        normalize_site_hosts(h.iter().copied())
    }

    #[test]
    fn matches_same_host_subdomain_and_parent() {
        let h = hosts(&["example.test"]);
        assert!(is_self_referral("example.test", &h));
        assert!(is_self_referral("updates.example.test", &h));
        assert!(is_self_referral("A.B.Example.Test.", &h));
        let sub = hosts(&["app.example.test"]);
        assert!(is_self_referral("example.test", &sub));
    }

    #[test]
    fn requires_a_dot_boundary() {
        let h = hosts(&["example.test"]);
        assert!(!is_self_referral("notexample.test", &h));
        assert!(!is_self_referral("example.test.evil.invalid", &h));
        assert!(!is_self_referral("google.com", &h));
    }

    #[test]
    fn empty_referrer_or_hosts_never_match() {
        assert!(!is_self_referral("", &hosts(&["example.test"])));
        assert!(!is_self_referral("example.test", &hosts(&["", " ", "."])));
    }

    #[test]
    fn normalize_dedups_and_lowercases() {
        assert_eq!(
            hosts(&["Example.Test.", "example.test", ""]),
            vec!["example.test".to_string()]
        );
    }

    /// No host is dropped for size: with 550 sibling domains configured, a
    /// referral from the last one to the first is still excluded.
    #[test]
    fn every_configured_host_is_kept_past_any_count() {
        let many: Vec<String> = (0..550).map(|i| format!("h{i:03}.test")).collect();
        let h = normalize_site_hosts(&many);
        assert_eq!(h.len(), 550);
        assert!(is_self_referral("h549.test", &h));
        assert!(is_self_referral("www.h549.test", &h));
    }

    /// A wildcard custom domain is the site of every host under it.
    #[test]
    fn wildcard_domain_covers_its_subdomains() {
        let h = hosts(&["*.example.test"]);
        assert_eq!(h, vec!["example.test".to_string()]);
        // Event on app.example.test, referred by blog.example.test: the
        // per-event hostname alone does not match a sibling, the wildcard does.
        assert!(!temps_analytics::is_same_site(
            "blog.example.test",
            "app.example.test"
        ));
        assert!(is_self_referral("blog.example.test", &h));
        assert!(!is_self_referral("example.test.evil.invalid", &h));
        assert!(!is_self_referral("notexample.test", &h));
    }

    /// Dropping subdomains of a listed host is exact: for every referrer, the
    /// reduced list decides the same as the full one.
    #[test]
    fn folding_subdomains_into_a_listed_parent_is_exact() {
        let raw = [
            "example.test",
            "app.example.test",
            "a.b.example.test",
            "*.other.test",
            "x.other.test",
            "solo.invalid",
            "deep.solo.invalid",
        ];
        let reduced = hosts(&raw);
        assert_eq!(reduced, vec!["example.test", "other.test", "solo.invalid"]);
        let full: Vec<String> = raw.iter().map(|h| normalize(h)).collect();
        for referrer in [
            "example.test",
            "b.example.test",
            "z.a.b.example.test",
            "test",
            "other.test",
            "y.other.test",
            "invalid",
            "deep.solo.invalid",
            "solo.invalid",
            "notexample.test",
            "google.com",
            "",
        ] {
            assert_eq!(
                is_self_referral(referrer, &reduced),
                is_self_referral(referrer, &full),
                "referrer {referrer:?}"
            );
        }
    }

    #[test]
    fn ch_query_size_is_raised_only_when_the_hosts_need_it() {
        let sql = "SELECT 1 WHERE NOT has(?, x)";
        assert_eq!(ch_max_query_size_for(sql, &hosts(&["example.test"])), None);
        let many: Vec<String> = (0..20_000)
            .map(|i| format!("host-{i}.example.invalid"))
            .collect();
        let needed = ch_max_query_size_for(sql, &many).expect("20k hosts exceed the default");
        let literal: usize = many.iter().map(|h| h.len() + 3).sum();
        assert!(needed > sql.len() + literal);
    }

    #[test]
    fn self_referrals_are_dropped_for_the_referrer_view_and_its_drill_down() {
        let gate = |groups_by_referrer, channel: Option<&str>, referrer: Option<&str>| {
            let filters = PropertyBreakdownFilters {
                channel: channel.map(str::to_string),
                referrer: referrer.map(str::to_string),
                ..Default::default()
            };
            excludes_self_referrals(groups_by_referrer, &filters)
        };
        // The referrer breakdown.
        assert!(gate(true, None, None));
        // Pages under one referrer row: same population as that row.
        assert!(gate(false, None, Some("search.example.invalid")));
        // Drill-down from a channel keeps what the channel overview counted.
        assert!(!gate(true, Some("referral"), None));
        assert!(!gate(false, Some("referral"), Some("a.example.test")));
        // No referrer to compare, and no referrer involved at all.
        assert!(!gate(false, None, Some(NO_REFERRER_LABEL)));
        assert!(!gate(false, None, None));
    }

    #[test]
    fn no_referrer_label_applies_only_to_empty_key() {
        assert_eq!(label_referrer_value(String::new()), "Direct");
        assert_eq!(label_referrer_value("google.com".into()), "google.com");
    }

    #[test]
    fn label_if_referrer_leaves_other_columns_alone() {
        assert_eq!(label_if_referrer(false, String::new()), "");
        assert_eq!(label_if_referrer(true, String::new()), "Direct");
    }

    #[test]
    fn pg_condition_uses_given_param_and_boundary_checks() {
        let sql = pg_exclude_self_referrals(7);
        assert!(sql.contains("$7::text[]"));
        assert!(sql.contains("'.' || d.host"));
        assert!(sql.contains("e.hostname"));
        assert!(!sql.contains("LIKE"));
    }

    #[test]
    fn ch_condition_binds_one_array_and_checks_both_directions() {
        assert_eq!(CH_EXCLUDE_SELF_REFERRALS.matches('?').count(), 1);
        assert!(CH_EXCLUDE_SELF_REFERRALS.contains("endsWith(h, concat('.'"));
        assert!(CH_EXCLUDE_SELF_REFERRALS.contains("concat('.', h)"));
    }
}
