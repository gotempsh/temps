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

/// Display label for the "no referrer" bucket. Applied only when a response is
/// built ([`label_referrer_value`]); queries group on the raw (empty) key so a
/// real hostname can never merge into it.
pub const NO_REFERRER_LABEL: &str = "Direct";

/// Upper bound on hosts bound into one query.
const MAX_SITE_HOSTS: usize = 500;

/// Lowercase and strip trailing dots, matching `is_same_site`'s normalisation.
fn normalize(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Normalise, drop empties, de-duplicate and cap a list of site hosts.
pub fn normalize_site_hosts<I, S>(hosts: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = hosts
        .into_iter()
        .map(|h| normalize(h.as_ref()))
        .filter(|h| !h.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out.truncate(MAX_SITE_HOSTS);
    out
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
    fn normalize_dedups_lowercases_and_caps() {
        assert_eq!(
            hosts(&["Example.Test.", "example.test", ""]),
            vec!["example.test".to_string()]
        );
        let many: Vec<String> = (0..MAX_SITE_HOSTS + 50)
            .map(|i| format!("h{i}.test"))
            .collect();
        assert_eq!(normalize_site_hosts(many).len(), MAX_SITE_HOSTS);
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
