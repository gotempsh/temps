// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;

/// Domain status: certificate present and serving normally.
pub const STATUS_ACTIVE: &str = "active";

/// Domain status: a valid certificate is still present and MUST keep being served,
/// but the most recent renewal attempt failed. This is a degraded-but-serving state
/// so operators can be alerted before the existing certificate actually expires.
pub const STATUS_ACTIVE_RENEWAL_FAILED: &str = "active_renewal_failed";

/// The set of domain statuses for which a stored certificate should be served by the
/// proxy / synced to edge nodes. Any query that loads certificates for serving MUST
/// filter on this set (not a bare `= "active"`), otherwise a domain with a valid cert
/// whose renewal failed would silently stop serving HTTPS.
pub const CERT_SERVING_STATUSES: [&str; 2] = [STATUS_ACTIVE, STATUS_ACTIVE_RENEWAL_FAILED];

/// The one-label wildcard row that covers `host` when no row is named
/// exactly `host`: `app.example.com` is covered by `*.example.com`, and by
/// no wildcard further up. `None` for a single label.
///
/// Together with [`base_name_wildcard`], the one rule for "which stored
/// certificate is served for this name", shared by the proxy's certificate
/// loader, its HTTPS-redirect cache, the edge's certificate store, the
/// certificate service and reachability, so they cannot disagree. The order
/// is: the row named exactly `host`, then this row, then the
/// [`base_name_wildcard`] row when its certificate lists `host`.
pub fn wildcard_covering(host: &str) -> Option<String> {
    let (_, parent) = host.split_once('.')?;
    if parent.is_empty() {
        None
    } else {
        Some(format!("*.{parent}"))
    }
}

/// The wildcard row named after `host` itself: `example.com` →
/// `*.example.com`. Temps orders a wildcard certificate with its base name
/// as a second name, so this row can serve `host` too, but only when its
/// certificate lists `host`: an imported wildcard certificate may not.
/// Check with `temps_core::certificate_names` before serving or counting it.
/// `None` for a single label, which no certificate authority issues a
/// wildcard under.
pub fn base_name_wildcard(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.');
    let (label, parent) = host.split_once('.')?;
    if label.is_empty() || parent.is_empty() || label == "*" {
        None
    } else {
        Some(format!("*.{host}"))
    }
}

/// The canonical form of a DNS name, the one a `domains` row is stored
/// under: surrounding whitespace trimmed, trailing dots (and whitespace
/// between them) stripped until stable, ASCII-lowercased. A wildcard prefix
/// (`*.`) is kept. Idempotent.
pub fn normalize_name(name: &str) -> String {
    let mut normalized = name.trim();
    loop {
        let trimmed = normalized.trim_end_matches('.').trim_end();
        if trimmed == normalized {
            break;
        }
        normalized = trimmed;
    }
    normalized.to_ascii_lowercase()
}

/// What a name resolves to among the `domains` rows sharing it ignoring
/// case ([`pick_by_name`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameMatch<T> {
    /// No row is stored under any spelling of the name.
    None,
    /// The one row the name means.
    One(T),
    /// No row is stored under the canonical name and several legacy rows
    /// differ from it only in case. Nothing may guess between them: the
    /// proxy serves none of them and every writer refuses.
    Ambiguous { first: String, second: String },
}

impl<T> NameMatch<T> {
    /// The row, when exactly one is meant.
    pub fn one(self) -> Option<T> {
        match self {
            NameMatch::One(row) => Some(row),
            NameMatch::None | NameMatch::Ambiguous { .. } => None,
        }
    }
}

/// The one rule for which `domains` row a hostname means, shared by the
/// proxy (certificates and HTTP-01 challenges), certificate import, ACME
/// orders and reachability so they cannot disagree:
///
/// 1. the row stored under the canonical name ([`normalize_name`]);
/// 2. else the single row whose name equals it ignoring ASCII case (a row
///    written before names were normalized keeps its capitals,
///    `App.Example.com`);
/// 3. else nothing, or [`NameMatch::Ambiguous`] when several legacy rows
///    match: never two rows.
///
/// `rows` are candidates in a stable order (the query's, by id); rows whose
/// name is not the canonical name ignoring case are ignored.
pub fn pick_by_name<T>(
    canonical: &str,
    rows: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
) -> NameMatch<T> {
    let mut legacy: Vec<T> = Vec::new();
    for row in rows {
        let name = name_of(&row);
        if name == canonical {
            return NameMatch::One(row);
        }
        if name.eq_ignore_ascii_case(canonical) {
            legacy.push(row);
        }
    }
    let mut legacy = legacy.into_iter();
    match (legacy.next(), legacy.next()) {
        (None, _) => NameMatch::None,
        (Some(row), None) => NameMatch::One(row),
        (Some(first), Some(second)) => NameMatch::Ambiguous {
            first: name_of(&first).to_string(),
            second: name_of(&second).to_string(),
        },
    }
}

/// Of `rows` (stored rows in a stable order, the query's by id), the one each
/// name means by [`pick_by_name`], keyed by the canonical name: the row the
/// proxy's certificate loader serves for that name, and so the only one a
/// coverage check, the HTTPS-redirect cache or an edge node may count. A
/// name several legacy rows share, none stored in lowercase, means none of
/// them, as the loader serves none.
pub fn served_rows<T>(
    rows: impl IntoIterator<Item = T>,
    name_of: impl Fn(&T) -> &str,
) -> std::collections::HashMap<String, T> {
    let mut by_name: std::collections::HashMap<String, Vec<T>> = std::collections::HashMap::new();
    for row in rows {
        by_name
            .entry(normalize_name(name_of(&row)))
            .or_default()
            .push(row);
    }
    by_name
        .into_iter()
        .filter_map(|(name, rows)| match pick_by_name(&name, rows, &name_of) {
            NameMatch::One(row) => Some((name, row)),
            NameMatch::None | NameMatch::Ambiguous { .. } => None,
        })
        .collect()
}

/// The filter selecting every row any of `canonical_names` could resolve to
/// under [`pick_by_name`]: `lower(domain) IN (...)`. Pass canonical names.
pub fn stored_under_any_spelling<I>(canonical_names: I) -> sea_orm::sea_query::SimpleExpr
where
    I: IntoIterator<Item = String>,
{
    use sea_orm::sea_query::{Expr, Func};
    Expr::expr(Func::lower(Expr::col(Column::Domain))).is_in(canonical_names)
}

/// The `domains` row `name` means, by [`pick_by_name`], in one query.
pub async fn find_by_name<C: ConnectionTrait>(
    db: &C,
    name: &str,
) -> Result<NameMatch<Model>, DbErr> {
    use sea_orm::{QueryOrder, QuerySelect};
    let canonical = normalize_name(name);
    if canonical.is_empty() {
        return Ok(NameMatch::None);
    }
    // The canonical row sorts first; two rows are enough to tell one legacy
    // spelling from several.
    let rows = Entity::find()
        .filter(stored_under_any_spelling([canonical.clone()]))
        .order_by(
            Expr::col(Column::Domain).eq(canonical.clone()),
            sea_orm::Order::Desc,
        )
        .order_by_asc(Column::Id)
        .limit(2)
        .all(db)
        .await?;
    Ok(pick_by_name(&canonical, rows, |row| row.domain.as_str()))
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "domains")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub domain: String,
    pub certificate: Option<String>,
    #[serde(skip_serializing)]
    pub private_key: Option<String>,
    pub expiration_time: Option<DBDateTime>,
    pub last_renewed: Option<DBDateTime>,
    pub status: String,
    pub dns_challenge_token: Option<String>,
    pub dns_challenge_value: Option<String>,
    pub http_challenge_token: Option<String>,
    pub http_challenge_key_authorization: Option<String>,
    pub last_error: Option<String>,
    pub last_error_type: Option<String>,
    pub is_wildcard: bool,
    pub verification_method: String,
    /// On-demand TLS negative cache (ADR-018 §4 Layer 2). When a hostname's
    /// on-demand issuance fails, this is set to `now + exponential_delay`; the
    /// proxy's `certificate_callback` refuses to re-enqueue a job for the same
    /// hostname until this timestamp elapses. `None` means "no active backoff".
    pub on_demand_backoff_until: Option<DBDateTime>,
    /// On-demand issuance failures in a row, which picks the next rung of the
    /// backoff ladder. Written in the same update as `on_demand_backoff_until`
    /// and reset to 0 when a certificate is issued or imported. A serialized
    /// row written before the column existed reads as 0 (no streak).
    #[serde(default)]
    pub on_demand_failure_streak: i32,
    /// When the last on-demand failure in the streak happened; a streak older
    /// than the quiet gap starts over. `None` when there is no streak.
    pub on_demand_last_failure_at: Option<DBDateTime>,
    /// Why the last certificate attempt failed, as a typed cause
    /// (`unreachable`, `dns_lookup`, `upstream_answered`, `rate_limited`, ...;
    /// `temps_domains::CertFailureCause`). Cleared when a certificate is
    /// issued or imported, or a new order starts. `None` for rows that have not failed
    /// since the column was added.
    pub failure_cause: Option<String>,
    pub created_at: DBDateTime,
    pub updated_at: DBDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::custom_routes::Entity")]
    CustomRoutes,
    #[sea_orm(has_many = "super::project_custom_domains::Entity")]
    ProjectCustomDomains,
}

impl Related<super::custom_routes::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::CustomRoutes.def()
    }
}

impl Related<super::project_custom_domains::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ProjectCustomDomains.def()
    }
}

impl ActiveModel {
    /// Forget why earlier certificate attempts failed, for a domain that now
    /// holds a certificate (issued by the CA or imported): the error and its
    /// typed cause, and the on-demand backoff and failure streak, so a later failure starts the
    /// ladder from the bottom. Every path that installs a certificate calls
    /// this, so a new failure field cannot be cleared on one and missed on
    /// another.
    pub fn clear_certificate_failure(&mut self) {
        self.last_error = Set(None);
        self.last_error_type = Set(None);
        self.on_demand_backoff_until = Set(None);
        self.on_demand_failure_streak = Set(0);
        self.on_demand_last_failure_at = Set(None);
        self.failure_cause = Set(None);
    }
}

#[async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now = chrono::Utc::now();

        if insert {
            if self.created_at.is_not_set() {
                self.created_at = Set(now);
            }
            if self.updated_at.is_not_set() {
                self.updated_at = Set(now);
            }
        } else {
            self.updated_at = Set(now);
        }

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each name is served by one row, chosen as the certificate loader
    /// chooses: the canonical row, else the single legacy spelling, else
    /// none when several legacy spellings share it.
    #[test]
    fn each_name_is_served_by_the_row_the_loader_picks() {
        let rows = vec![
            (1, "App.Example.com"),
            (2, "app.example.com"),
            (3, "Legacy.Example.COM"),
            (4, "Twin.Example.com"),
            (5, "TWIN.example.com"),
        ];
        let served = served_rows(rows, |row| row.1);
        assert_eq!(served.get("app.example.com").map(|r| r.0), Some(2));
        assert_eq!(served.get("legacy.example.com").map(|r| r.0), Some(3));
        assert!(!served.contains_key("twin.example.com"), "{served:?}");
        assert_eq!(served.len(), 2);
    }

    #[test]
    fn a_name_is_normalized_to_its_stored_form() {
        assert_eq!(normalize_name(" App.Example.COM. "), "app.example.com");
        assert_eq!(normalize_name("*.Example.com.. ."), "*.example.com");
        assert_eq!(normalize_name("."), "");
        let once = normalize_name("Mixed.Case. ");
        assert_eq!(normalize_name(&once), once);
    }

    #[test]
    fn a_name_means_the_canonical_row_then_one_legacy_row_never_two() {
        let pick =
            |rows: &[&'static str]| pick_by_name("app.example.com", rows.iter().copied(), |r| r);
        assert_eq!(pick(&[]), NameMatch::None);
        assert_eq!(pick(&["other.example.com"]), NameMatch::None);
        assert_eq!(
            pick(&["App.Example.com"]),
            NameMatch::One("App.Example.com")
        );
        // The canonical row wins over a legacy spelling, in any order.
        assert_eq!(
            pick(&["App.Example.com", "app.example.com"]),
            NameMatch::One("app.example.com")
        );
        assert_eq!(
            pick(&["APP.example.com", "App.Example.com"]),
            NameMatch::Ambiguous {
                first: "APP.example.com".to_string(),
                second: "App.Example.com".to_string(),
            }
        );
        assert_eq!(pick(&["APP.example.com", "App.Example.com"]).one(), None);
    }

    #[test]
    fn a_wildcard_covers_exactly_one_label() {
        assert_eq!(
            wildcard_covering("app.example.com").as_deref(),
            Some("*.example.com")
        );
        assert_eq!(
            wildcard_covering("api.app.example.com").as_deref(),
            Some("*.app.example.com")
        );
        assert_eq!(wildcard_covering("example.com").as_deref(), Some("*.com"));
        assert_eq!(wildcard_covering("localhost"), None);
        assert_eq!(wildcard_covering("trailing."), None);
    }

    #[test]
    fn the_base_name_wildcard_is_named_after_the_host() {
        assert_eq!(
            base_name_wildcard("example.com").as_deref(),
            Some("*.example.com")
        );
        assert_eq!(
            base_name_wildcard("app.example.com").as_deref(),
            Some("*.app.example.com")
        );
        assert_eq!(
            base_name_wildcard("example.com.").as_deref(),
            Some("*.example.com")
        );
        assert_eq!(base_name_wildcard("localhost"), None);
        assert_eq!(base_name_wildcard("trailing."), None);
        assert_eq!(base_name_wildcard(".example.com"), None);
        assert_eq!(base_name_wildcard("*.example.com"), None);
    }

    #[test]
    fn serializing_a_domain_leaves_out_its_private_key() {
        let now = chrono::Utc::now();
        let domain = Model {
            id: 1,
            domain: "app.example.com".to_string(),
            certificate: None,
            private_key: Some("stored-private-key".to_string()),
            expiration_time: None,
            last_renewed: None,
            status: "active".to_string(),
            dns_challenge_token: None,
            dns_challenge_value: None,
            http_challenge_token: None,
            http_challenge_key_authorization: None,
            last_error: None,
            last_error_type: None,
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            on_demand_backoff_until: None,
            on_demand_failure_streak: 0,
            on_demand_last_failure_at: None,
            failure_cause: None,
            created_at: now,
            updated_at: now,
        };

        let json = serde_json::to_string(&domain).expect("serializes");

        assert!(!json.contains("stored-private-key"), "{json}");
        assert!(json.contains("app.example.com"), "{json}");
    }

    #[test]
    fn a_serialized_domain_without_the_on_demand_streak_reads_as_no_streak() {
        // Rows serialized by a build before the streak existed (fixtures,
        // payloads from an older node) still deserialize.
        let domain: Model = serde_json::from_value(serde_json::json!({
            "id": 1,
            "domain": "app.example.com",
            "status": "active",
            "is_wildcard": false,
            "verification_method": "http-01",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .expect("a domain without the streak fields deserializes");

        assert_eq!(domain.on_demand_failure_streak, 0);
        assert_eq!(domain.on_demand_last_failure_at, None);
        assert_eq!(domain.failure_cause, None);
    }

    #[test]
    fn clearing_certificate_failure_resets_the_error_its_cause_and_the_on_demand_streak() {
        let now = chrono::Utc::now();
        let failed = Model {
            id: 7,
            domain: "failed.example.com".to_string(),
            certificate: None,
            private_key: None,
            expiration_time: None,
            last_renewed: None,
            status: "on_demand_failed".to_string(),
            dns_challenge_token: None,
            dns_challenge_value: None,
            http_challenge_token: None,
            http_challenge_key_authorization: None,
            last_error: Some("connection refused".to_string()),
            last_error_type: Some("challenge_mismatch".to_string()),
            is_wildcard: false,
            verification_method: "http-01".to_string(),
            on_demand_backoff_until: Some(now + chrono::Duration::hours(4)),
            on_demand_failure_streak: 4,
            on_demand_last_failure_at: Some(now),
            failure_cause: Some("unreachable".to_string()),
            created_at: now,
            updated_at: now,
        };

        let mut active: ActiveModel = failed.into();
        active.clear_certificate_failure();

        assert_eq!(active.last_error, Set(None));
        assert_eq!(active.last_error_type, Set(None));
        assert_eq!(active.on_demand_backoff_until, Set(None));
        assert_eq!(active.on_demand_failure_streak, Set(0));
        assert_eq!(active.on_demand_last_failure_at, Set(None));
        assert_eq!(active.failure_cause, Set(None));
        // Only failure state: the status and the rest are the caller's.
        assert_eq!(
            active.status,
            sea_orm::ActiveValue::Unchanged("on_demand_failed".to_string())
        );
    }
}
