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

/// The canonical form of a DNS name, the one a live `domains` row is stored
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

/// Whether `name` can be stored: ASCII only. PostgreSQL's `lower()` and
/// ASCII lowercasing disagree beyond ASCII, and no TLS client asks for such
/// a name; an international name is stored as punycode (`xn--...`).
pub fn is_storable_name(name: &str) -> bool {
    name.is_ascii()
}

/// The rows that are live: every row but a superseded duplicate. A live row
/// is the only one stored under its lowercase name (the database enforces
/// it); a superseded row is never served, exported, renewed or issued for.
pub fn live() -> sea_orm::sea_query::SimpleExpr {
    Column::SupersededAt.is_null()
}

/// The live rows stored under any of `names` (any spelling; each is
/// normalized), in the form the unique index on live names serves. Every
/// lookup of a certificate row by name goes through here.
pub fn live_named<I, S>(names: I) -> sea_orm::Condition
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    use sea_orm::sea_query::{Expr, Func};
    let names: Vec<String> = names
        .into_iter()
        .map(|name| normalize_name(name.as_ref()))
        .filter(|name| !name.is_empty() && is_storable_name(name))
        .collect();
    sea_orm::Condition::all()
        .add(Expr::expr(Func::lower(Expr::col((Entity, Column::Domain)))).is_in(names))
        .add(live())
        .add(Expr::cust(
            r#"octet_length("domains"."domain") = length("domains"."domain")"#,
        ))
}

/// Every row stored under `name`, live or a duplicate set aside for it,
/// whatever its spelling: a duplicate keeps the spelling it had, trailing
/// dots and surrounding whitespace included, so it is matched the way the
/// migration that set it aside grouped the rows. PostgreSQL normalizes both
/// sides, so a row left as it was for not being ASCII is found too. An ASCII
/// name and one beyond it are never the same: `lower()` turns some letters
/// into ASCII ones, and asking for one must not find the other.
pub fn any_named(name: &str) -> sea_orm::sea_query::SimpleExpr {
    use sea_orm::sea_query::Expr;
    Expr::cust_with_values(
        r#"lower(regexp_replace("domains"."domain", '^[[:space:]]+|[.[:space:]]+$', '', 'g')) = lower(regexp_replace($1, '^[[:space:]]+|[.[:space:]]+$', '', 'g')) AND (octet_length("domains"."domain") = length("domains"."domain")) = (octet_length($1) = length($1))"#,
        [name.to_string()],
    )
}

/// The upsert target for a live row by name: the unique index on live
/// names (`uq_domains_live_name`), so an insert of a name that already has a
/// live row updates that row, never a superseded one.
pub fn live_name_conflict() -> sea_orm::sea_query::OnConflict {
    use sea_orm::sea_query::{Expr, Func, OnConflict};
    let mut conflict = OnConflict::new();
    conflict
        .expr(Func::lower(Expr::col(Column::Domain)))
        .target_and_where(Expr::cust(
            "superseded_at IS NULL AND octet_length(domain) = length(domain)",
        ));
    conflict
}

/// The live row stored under `name`, if any.
pub async fn find_live<C: ConnectionTrait>(db: &C, name: &str) -> Result<Option<Model>, DbErr> {
    Entity::find().filter(live_named([name])).one(db).await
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
    /// When this row was found to duplicate another row's name (differing
    /// only in case) and set aside: it is never served, exported, renewed or
    /// issued for, and only listed so it can be deleted. `None` for a live
    /// row. Permanent: nothing clears it.
    pub superseded_at: Option<DBDateTime>,
    /// The row kept instead, for the "Duplicate of" label. `None` on a live
    /// row, and on a superseded one whose live row was deleted since.
    pub superseded_by_id: Option<i32>,
    /// The spelling this row had before it was stored lowercase. `None` for
    /// a row that never had another.
    pub original_domain: Option<String>,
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

    #[test]
    fn a_name_is_normalized_to_the_form_live_rows_are_stored_under() {
        assert_eq!(normalize_name("App.Example.COM"), "app.example.com");
        assert_eq!(normalize_name("  app.example.com. . "), "app.example.com");
        assert_eq!(normalize_name("*.Example.com."), "*.example.com");
        assert_eq!(normalize_name(""), "");
        // Only ASCII is lowercased; such names are refused before storing.
        assert_eq!(normalize_name("BÜCHER.de"), "bÜcher.de");
        assert!(!is_storable_name("bÜcher.de"));
        assert!(is_storable_name("xn--bcher-kva.de"));
    }

    #[test]
    fn a_live_lookup_drops_names_no_live_row_can_have() {
        use sea_orm::{DbBackend, EntityTrait, QueryFilter, QueryTrait};
        let sql = Entity::find()
            .filter(live_named(["App.Example.com.", "bücher.de", " "]))
            .build(DbBackend::Postgres)
            .to_string();
        assert!(sql.contains("'app.example.com'"), "{sql}");
        assert!(!sql.contains("bücher"), "{sql}");
        assert!(sql.contains(r#""superseded_at" IS NULL"#), "{sql}");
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
            superseded_at: None,
            superseded_by_id: None,
            original_domain: None,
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
            superseded_at: None,
            superseded_by_id: None,
            original_domain: None,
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
