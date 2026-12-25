// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A DNS provider's record scope ("delegated subdomain"): the names Temps may
//! touch through it, narrower than the zones its token can edit.
//!
//! An operator with `example.com` at Cloudflare who wants Temps to use only
//! `apps.example.com` sets the provider's scope to `apps.example.com`. The
//! zone is still `example.com`: zone lookups, record names and the managed
//! domain all use it, because that is where the provider keeps the records.
//! The scope narrows only which records Temps reads and writes in it:
//!
//! - **Writes** (create, update, delete, upsert, remove) of a record whose
//!   name is not a scope entry or under one are refused with
//!   [`DnsError::OutsideRecordScope`], naming the record and the scope,
//!   before the provider is called. That covers every caller, because every
//!   provider instance comes from `DnsProviderService::create_provider_instance`,
//!   which wraps it in [`ScopedDnsProvider`]: deployment and generated
//!   hostnames, reachability A records, tunnel CNAMEs, ACME DNS-01 TXT
//!   challenges, email DNS records, domain delivery and the console's record
//!   editor. An update or delete by record ID first reads the record, so a
//!   record outside the scope cannot be changed through its ID either.
//! - **Reads** are narrowed the same way: listing a zone returns only the
//!   records in the scope, and asking for one record by a name outside it is
//!   refused rather than answered. Temps then never shows, compares against
//!   or decides from records it is not allowed to manage.
//!
//! "Under" is by whole labels: `apps.example.com` admits `apps.example.com`,
//! `myapp.apps.example.com`, `*.apps.example.com` and
//! `_acme-challenge.myapp.apps.example.com`, and refuses `example.com`,
//! `evilapps.example.com` and `apps.example.com.attacker.test`. Names compare
//! ASCII case-insensitively and ignore a trailing dot, as DNS does.

use async_trait::async_trait;

use super::addition::RecordAddition;
use super::traits::{
    DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord, DnsRecordRequest,
    DnsRecordType, DnsZone,
};
use crate::errors::DnsError;

/// The most entries one provider's scope may list.
pub const MAX_RECORD_SCOPE_ENTRIES: usize = 32;

/// The names a provider may touch: each entry and everything under it.
/// Entries are lowercase DNS names without a trailing dot, deduplicated and
/// sorted, never empty (an empty scope is "no scope": whole zones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordScope {
    entries: Vec<String>,
}

impl RecordScope {
    /// Parse what an operator typed: entries are trimmed, lowercased and
    /// stripped of a trailing dot. `Ok(None)` when nothing is left, which
    /// means "manage whole zones".
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Option<Self>, DnsError> {
        let mut parsed: Vec<String> = Vec::new();
        for raw in entries {
            let raw = raw.as_ref();
            let entry = normalize_name(raw);
            if entry.is_empty() {
                continue;
            }
            if !is_scope_name(&entry) {
                return Err(DnsError::Validation(format!(
                    "Record scope entry '{}' is not a domain name like apps.example.com: use \
                     letters, digits and hyphens in at least two dot-separated labels, without \
                     a wildcard",
                    raw.trim()
                )));
            }
            parsed.push(entry);
        }
        parsed.sort();
        parsed.dedup();
        if parsed.len() > MAX_RECORD_SCOPE_ENTRIES {
            return Err(DnsError::Validation(format!(
                "A record scope lists at most {MAX_RECORD_SCOPE_ENTRIES} domains; {} were given",
                parsed.len()
            )));
        }
        Ok((!parsed.is_empty()).then_some(Self { entries: parsed }))
    }

    /// The scope stored on a provider row, `None` when it has none. Rows are
    /// written through [`Self::parse`]; a stored entry that no longer parses
    /// is kept as it is (lowercased) rather than dropped, so a bad row
    /// narrows what Temps may touch instead of widening it.
    pub fn from_stored(entries: Option<&[String]>) -> Option<Self> {
        let mut entries: Vec<String> = entries?
            .iter()
            .map(|e| normalize_name(e))
            .filter(|e| !e.is_empty())
            .collect();
        entries.sort();
        entries.dedup();
        (!entries.is_empty()).then_some(Self { entries })
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Whether `fqdn` is an entry or under one, by whole labels.
    pub fn covers(&self, fqdn: &str) -> bool {
        let name = normalize_name(fqdn);
        !name.is_empty() && self.entries.iter().any(|entry| name_within(&name, entry))
    }

    /// Whether any name of `zone` can be in the scope: the zone is an entry
    /// or under one, or an entry is under the zone.
    pub fn touches_zone(&self, zone: &str) -> bool {
        let zone = normalize_name(zone);
        self.entries
            .iter()
            .any(|entry| name_within(&zone, entry) || name_within(entry, &zone))
    }

    /// The entries as one line, for messages.
    pub fn describe(&self) -> String {
        self.entries.join(", ")
    }
}

/// Lowercase, trimmed, without a trailing dot.
fn normalize_name(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// `name` is `parent` or under it, by whole labels. Both normalized.
fn name_within(name: &str, parent: &str) -> bool {
    name == parent
        || name
            .strip_suffix(parent)
            .is_some_and(|head| head.ends_with('.') && head.len() > 1)
}

/// A scope entry: a hostname of at least two labels (no wildcard, no
/// underscore labels), each 1-63 letters, digits or inner hyphens.
fn is_scope_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').count() >= 2
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The fully qualified name of record `name` in `zone`: `@` and the empty
/// name are the apex, a name that already ends in the zone is taken as
/// fully qualified, anything else is relative to the zone.
pub fn record_fqdn(name: &str, zone: &str) -> String {
    let name = normalize_name(name);
    let zone = normalize_name(zone);
    if name.is_empty() || name == "@" {
        return zone;
    }
    if name_within(&name, &zone) {
        return name;
    }
    format!("{name}.{zone}")
}

/// Every name a provider may write for record `name` in `zone`. Providers
/// differ: GCP, PowerDNS, Route 53 and most others always append the zone,
/// while Cloudflare's API takes a name that already ends in the zone as
/// fully qualified. So `_acme-challenge.apps.example.com` in `example.com`
/// may land at that name or at `_acme-challenge.apps.example.com.example.com`.
/// A scope check must hold for both, never for a guess at one.
fn written_names(name: &str, zone: &str) -> Vec<String> {
    let normalized = normalize_name(name);
    let zone = normalize_name(zone);
    if normalized.is_empty() || normalized == "@" {
        return vec![zone];
    }
    let appended = format!("{normalized}.{zone}");
    if name_within(&normalized, &zone) {
        vec![normalized, appended]
    } else {
        vec![appended]
    }
}

/// What a provider says a record is called, fully qualified.
fn fqdn_of_record(record: &DnsRecord, zone: &str) -> String {
    if record.fqdn.trim().is_empty() {
        record_fqdn(&record.name, zone)
    } else {
        normalize_name(&record.fqdn)
    }
}

/// A provider that touches only the names in its [`RecordScope`]; see the
/// module documentation for what is refused and what is hidden.
pub struct ScopedDnsProvider {
    inner: Box<dyn DnsProvider>,
    scope: RecordScope,
    /// The provider's name, for the refusal message.
    provider_name: String,
}

impl ScopedDnsProvider {
    pub fn new(inner: Box<dyn DnsProvider>, scope: RecordScope, provider_name: String) -> Self {
        Self {
            inner,
            scope,
            provider_name,
        }
    }

    /// Refuse a write through a provider that can only rewrite the whole
    /// zone: writing one name in the scope would rewrite the names outside
    /// it too. Saving such a scope is refused; this holds for a row written
    /// before that check existed.
    fn ensure_per_record_writes(&self) -> Result<(), DnsError> {
        // Manual has no write API: its own error says so.
        if self.inner.lossless_per_record_writes()
            || self.inner.provider_type() == DnsProviderType::Manual
        {
            return Ok(());
        }
        Err(DnsError::RecordScopeNeedsPerRecordWrites {
            provider: self.provider_name.clone(),
            provider_type: self.inner.provider_type().to_string(),
            scope: self.scope.describe(),
        })
    }

    /// [`Self::ensure_per_record_writes`], then [`Self::check`].
    fn check_write(&self, operation: &'static str, zone: &str, name: &str) -> Result<(), DnsError> {
        self.ensure_per_record_writes()?;
        self.check(operation, zone, name)
    }

    /// Refuse `operation` on `name` in `zone` unless the scope covers it
    /// under every reading a provider may give it ([`written_names`]).
    fn check(&self, operation: &'static str, zone: &str, name: &str) -> Result<(), DnsError> {
        match written_names(name, zone)
            .into_iter()
            .find(|fqdn| !self.scope.covers(fqdn))
        {
            None => Ok(()),
            Some(outside) => Err(self.refusal(operation, zone, outside)),
        }
    }

    fn refusal(&self, operation: &'static str, zone: &str, fqdn: String) -> DnsError {
        DnsError::OutsideRecordScope {
            operation,
            name: fqdn,
            zone: normalize_name(zone),
            provider: self.provider_name.clone(),
            scope: self.scope.describe(),
        }
    }

    /// The record `record_id` is, read from the provider, refused unless it
    /// is in the scope. An ID the zone does not list is not found: Temps
    /// cannot tell where it is, so it does not touch it.
    async fn in_scope_record(
        &self,
        operation: &'static str,
        zone: &str,
        record_id: &str,
    ) -> Result<DnsRecord, DnsError> {
        let record = self
            .inner
            .list_records(zone)
            .await?
            .into_iter()
            .find(|r| r.id.as_deref() == Some(record_id))
            .ok_or_else(|| {
                DnsError::RecordNotFound(format!("record {record_id} in zone {zone}"))
            })?;
        let fqdn = fqdn_of_record(&record, zone);
        if !self.scope.covers(&fqdn) {
            return Err(self.refusal(operation, zone, fqdn));
        }
        Ok(record)
    }
}

#[async_trait]
impl DnsProvider for ScopedDnsProvider {
    fn provider_type(&self) -> DnsProviderType {
        self.inner.provider_type()
    }

    fn capabilities(&self) -> DnsProviderCapabilities {
        self.inner.capabilities()
    }

    fn lossless_per_record_writes(&self) -> bool {
        self.inner.lossless_per_record_writes()
    }

    async fn test_connection(&self) -> Result<bool, DnsError> {
        self.inner.test_connection().await
    }

    // Zones are the provider's, scope or not: the scope narrows records.
    async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
        self.inner.list_zones().await
    }

    async fn get_zone(&self, domain: &str) -> Result<Option<DnsZone>, DnsError> {
        self.inner.get_zone(domain).await
    }

    async fn can_manage_domain(&self, domain: &str) -> bool {
        self.inner.can_manage_domain(domain).await
    }

    async fn check_zone_access(&self, domain: &str) -> Result<(), DnsError> {
        self.inner.check_zone_access(domain).await
    }

    async fn list_records(&self, domain: &str) -> Result<Vec<DnsRecord>, DnsError> {
        Ok(self
            .inner
            .list_records(domain)
            .await?
            .into_iter()
            .filter(|record| self.scope.covers(&fqdn_of_record(record, domain)))
            .collect())
    }

    async fn get_record(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Option<DnsRecord>, DnsError> {
        self.check("read", domain, name)?;
        self.inner.get_record(domain, name, record_type).await
    }

    async fn get_records(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Vec<DnsRecord>, DnsError> {
        self.check("read", domain, name)?;
        self.inner.get_records(domain, name, record_type).await
    }

    async fn create_record(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        self.check_write("create", domain, &request.name)?;
        self.inner.create_record(domain, request).await
    }

    async fn update_record(
        &self,
        domain: &str,
        record_id: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        // Both ends: the record as it is, and the name it would get.
        self.check_write("update", domain, &request.name)?;
        self.in_scope_record("update", domain, record_id).await?;
        self.inner.update_record(domain, record_id, request).await
    }

    async fn delete_record(&self, domain: &str, record_id: &str) -> Result<(), DnsError> {
        self.ensure_per_record_writes()?;
        self.in_scope_record("delete", domain, record_id).await?;
        self.inner.delete_record(domain, record_id).await
    }

    async fn delete_exact_record(&self, domain: &str, record: &DnsRecord) -> Result<(), DnsError> {
        self.ensure_per_record_writes()?;
        let fqdn = fqdn_of_record(record, domain);
        if !self.scope.covers(&fqdn) {
            return Err(self.refusal("delete", domain, fqdn));
        }
        self.inner.delete_exact_record(domain, record).await
    }

    // Delegated, not inherited: the provider's own way of adding a value next
    // to others must be used.
    async fn add_record_keeping_existing(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<RecordAddition, DnsError> {
        self.check_write("create", domain, &request.name)?;
        self.inner
            .add_record_keeping_existing(domain, request)
            .await
    }

    async fn replace_owned_record(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        self.check_write("write", domain, &request.name)?;
        self.inner.replace_owned_record(domain, request).await
    }

    async fn remove_record(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<(), DnsError> {
        self.check_write("delete", domain, name)?;
        self.inner.remove_record(domain, name, record_type).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::traits::DnsRecordContent;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn scope(entries: &[&str]) -> RecordScope {
        RecordScope::parse(entries).unwrap().unwrap()
    }

    #[test]
    fn parse_normalizes_case_trailing_dot_and_duplicates() {
        let parsed = scope(&[" Apps.Example.COM. ", "apps.example.com", "web.example.org"]);
        assert_eq!(
            parsed.entries(),
            [
                "apps.example.com".to_string(),
                "web.example.org".to_string()
            ]
        );
    }

    #[test]
    fn parse_of_nothing_is_no_scope() {
        assert_eq!(RecordScope::parse::<&str>(&[]).unwrap(), None);
        assert_eq!(RecordScope::parse(&["", "  ", "."]).unwrap(), None);
    }

    #[test]
    fn parse_refuses_what_is_not_a_domain_name_and_names_it() {
        for bad in [
            "*.apps.example.com",
            "apps",
            "apps..example.com",
            "-apps.example.com",
            "apps_x.example.com",
            "apps.example.com/x",
        ] {
            let error = RecordScope::parse(&[bad]).unwrap_err();
            assert!(
                matches!(&error, DnsError::Validation(m) if m.contains(bad)),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn parse_bounds_the_number_of_entries() {
        let many: Vec<String> = (0..=MAX_RECORD_SCOPE_ENTRIES)
            .map(|i| format!("s{i}.example.com"))
            .collect();
        assert!(matches!(
            RecordScope::parse(&many),
            Err(DnsError::Validation(m)) if m.contains("at most 32")
        ));
    }

    #[test]
    fn covers_the_scope_itself_and_names_under_it() {
        let s = scope(&["apps.example.com"]);
        for inside in [
            "apps.example.com",
            "myapp.apps.example.com",
            "a.b.apps.example.com",
            "*.apps.example.com",
            "_acme-challenge.myapp.apps.example.com",
            "_acme-challenge.apps.example.com",
            "_temps-owned-a.myapp.apps.example.com",
        ] {
            assert!(s.covers(inside), "{inside} is in the scope");
        }
    }

    #[test]
    fn covers_normalizes_case_and_trailing_dot() {
        let s = scope(&["apps.example.com"]);
        assert!(s.covers("MyApp.Apps.Example.Com."));
        assert!(s.covers("APPS.EXAMPLE.COM"));
    }

    #[test]
    fn refuses_outside_names_and_look_alike_suffixes() {
        let s = scope(&["apps.example.com"]);
        for outside in [
            "example.com",
            "www.example.com",
            "evilapps.example.com",
            "myapp.evilapps.example.com",
            "apps.example.com.attacker.test",
            "apps.example.co",
            "pps.example.com",
            ".apps.example.com",
            "",
            "_acme-challenge.example.com",
        ] {
            assert!(!s.covers(outside), "{outside:?} is outside the scope");
        }
    }

    #[test]
    fn record_fqdn_reads_names_relative_to_the_zone() {
        assert_eq!(record_fqdn("@", "example.com"), "example.com");
        assert_eq!(record_fqdn("", "example.com."), "example.com");
        assert_eq!(
            record_fqdn("myapp.apps", "example.com"),
            "myapp.apps.example.com"
        );
        assert_eq!(
            record_fqdn("MyApp.Apps.Example.Com.", "example.com"),
            "myapp.apps.example.com"
        );
        assert_eq!(
            record_fqdn("_acme-challenge.myapp.apps", "Example.com"),
            "_acme-challenge.myapp.apps.example.com"
        );
    }

    /// A name that already ends in the zone is written as given by some
    /// providers and with the zone appended by others: both must be in the
    /// scope, so `_acme-challenge.apps.example.com` passed relative to
    /// `example.com` cannot land at `….apps.example.com.example.com`.
    #[tokio::test]
    async fn a_name_ending_in_the_zone_is_checked_as_every_provider_writes_it() {
        assert_eq!(
            written_names("_acme-challenge.apps.example.com", "example.com"),
            vec![
                "_acme-challenge.apps.example.com".to_string(),
                "_acme-challenge.apps.example.com.example.com".to_string(),
            ]
        );
        assert_eq!(
            written_names("_acme-challenge.myapp.apps", "Example.com."),
            vec!["_acme-challenge.myapp.apps.example.com".to_string()]
        );
        assert_eq!(
            written_names("@", "example.com"),
            vec!["example.com".to_string()]
        );

        let zone = std::sync::Arc::new(FakeZone::default());
        let provider = ScopedDnsProvider::new(
            Box::new(zone.clone()),
            scope(&["apps.example.com"]),
            "Cloudflare (example)".to_string(),
        );
        let refused = provider
            .replace_owned_record(ZONE, request("_acme-challenge.apps.example.com"))
            .await
            .expect_err("refused");
        assert!(
            matches!(
                &refused,
                DnsError::OutsideRecordScope { name, .. }
                    if name == "_acme-challenge.apps.example.com.example.com"
            ),
            "{refused:?}"
        );
        assert!(zone.writes.lock().unwrap().is_empty());

        // A relative name inside the scope is still written.
        provider
            .replace_owned_record(ZONE, request("_acme-challenge.myapp.apps"))
            .await
            .expect("in scope");
        assert_eq!(zone.writes.lock().unwrap().len(), 1);
    }

    #[test]
    fn touches_zone_by_either_direction() {
        let s = scope(&["apps.example.com"]);
        assert!(s.touches_zone("example.com"));
        assert!(s.touches_zone("apps.example.com"));
        assert!(s.touches_zone("deep.apps.example.com"));
        assert!(!s.touches_zone("example.org"));
        assert!(!s.touches_zone("evilapps.example.com"));
    }

    /// A zone in memory, counting what reached it.
    #[derive(Default)]
    struct FakeZone {
        records: Mutex<Vec<DnsRecord>>,
        writes: Mutex<Vec<String>>,
        /// Answers as a provider that rewrites the whole zone (Namecheap).
        whole_zone_writer: bool,
    }

    fn record(id: &str, name: &str, zone: &str) -> DnsRecord {
        DnsRecord {
            id: Some(id.to_string()),
            zone: zone.to_string(),
            name: name.to_string(),
            fqdn: record_fqdn(name, zone),
            content: DnsRecordContent::A {
                address: "203.0.113.10".to_string(),
            },
            ttl: 300,
            proxied: false,
            metadata: HashMap::new(),
        }
    }

    #[async_trait]
    impl DnsProvider for std::sync::Arc<FakeZone> {
        fn provider_type(&self) -> DnsProviderType {
            if self.whole_zone_writer {
                DnsProviderType::Namecheap
            } else {
                DnsProviderType::Cloudflare
            }
        }
        fn capabilities(&self) -> DnsProviderCapabilities {
            DnsProviderCapabilities::default()
        }
        async fn test_connection(&self) -> Result<bool, DnsError> {
            Ok(true)
        }
        async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
            Ok(Vec::new())
        }
        async fn get_zone(&self, _domain: &str) -> Result<Option<DnsZone>, DnsError> {
            Ok(None)
        }
        async fn list_records(&self, _domain: &str) -> Result<Vec<DnsRecord>, DnsError> {
            Ok(self.records.lock().unwrap().clone())
        }
        async fn get_record(
            &self,
            domain: &str,
            name: &str,
            _record_type: DnsRecordType,
        ) -> Result<Option<DnsRecord>, DnsError> {
            let fqdn = record_fqdn(name, domain);
            Ok(self
                .records
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.fqdn == fqdn)
                .cloned())
        }
        async fn add_record_keeping_existing(
            &self,
            domain: &str,
            request: DnsRecordRequest,
        ) -> Result<RecordAddition, DnsError> {
            self.writes
                .lock()
                .unwrap()
                .push(format!("add {}", request.name));
            Ok(RecordAddition::Added(record("new", &request.name, domain)))
        }
        async fn create_record(
            &self,
            domain: &str,
            request: DnsRecordRequest,
        ) -> Result<DnsRecord, DnsError> {
            self.writes
                .lock()
                .unwrap()
                .push(format!("create {}", request.name));
            Ok(record("new", &request.name, domain))
        }
        async fn update_record(
            &self,
            domain: &str,
            record_id: &str,
            request: DnsRecordRequest,
        ) -> Result<DnsRecord, DnsError> {
            self.writes
                .lock()
                .unwrap()
                .push(format!("update {record_id}"));
            Ok(record(record_id, &request.name, domain))
        }
        async fn delete_record(&self, _domain: &str, record_id: &str) -> Result<(), DnsError> {
            self.writes
                .lock()
                .unwrap()
                .push(format!("delete {record_id}"));
            Ok(())
        }
    }

    const ZONE: &str = "example.com";

    fn scoped() -> (std::sync::Arc<FakeZone>, ScopedDnsProvider) {
        let zone = std::sync::Arc::new(FakeZone::default());
        *zone.records.lock().unwrap() = vec![
            record("apex", "@", ZONE),
            record("www", "www", ZONE),
            record("look-alike", "evilapps", ZONE),
            record("app", "myapp.apps", ZONE),
        ];
        let provider = ScopedDnsProvider::new(
            Box::new(zone.clone()),
            scope(&["apps.example.com"]),
            "Cloudflare (example)".to_string(),
        );
        (zone, provider)
    }

    fn request(name: &str) -> DnsRecordRequest {
        DnsRecordRequest {
            name: name.to_string(),
            content: DnsRecordContent::TXT {
                content: "token".to_string(),
            },
            ttl: Some(60),
            proxied: false,
        }
    }

    fn assert_refused(error: DnsError, name: &str, operation: &str) {
        match &error {
            DnsError::OutsideRecordScope {
                name: refused,
                operation: op,
                scope,
                zone,
                ..
            } => {
                assert_eq!(refused, name);
                assert_eq!(*op, operation);
                assert_eq!(scope, "apps.example.com");
                assert_eq!(zone, ZONE);
            }
            other => panic!("expected OutsideRecordScope for {name}, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains(name), "{message}");
        assert!(message.contains("apps.example.com"), "{message}");
    }

    #[tokio::test]
    async fn writes_inside_the_scope_reach_the_provider() {
        let (zone, provider) = scoped();
        provider
            .create_record(ZONE, request("_acme-challenge.myapp.apps"))
            .await
            .unwrap();
        provider.create_record(ZONE, request("apps")).await.unwrap();
        provider
            .update_record(ZONE, "app", request("myapp.apps"))
            .await
            .unwrap();
        provider.delete_record(ZONE, "app").await.unwrap();
        assert_eq!(
            *zone.writes.lock().unwrap(),
            vec![
                "create _acme-challenge.myapp.apps",
                "create apps",
                "update app",
                "delete app"
            ]
        );
    }

    #[tokio::test]
    async fn writes_outside_the_scope_are_refused_before_the_provider() {
        let (zone, provider) = scoped();
        assert_refused(
            provider
                .create_record(ZONE, request("www"))
                .await
                .unwrap_err(),
            "www.example.com",
            "create",
        );
        assert_refused(
            provider
                .create_record(ZONE, request("evilapps"))
                .await
                .unwrap_err(),
            "evilapps.example.com",
            "create",
        );
        assert_refused(
            provider
                .create_record(ZONE, request("@"))
                .await
                .unwrap_err(),
            "example.com",
            "create",
        );
        assert_refused(
            provider
                .create_record(ZONE, request("_acme-challenge"))
                .await
                .unwrap_err(),
            "_acme-challenge.example.com",
            "create",
        );
        assert_refused(
            provider
                .replace_owned_record(ZONE, request("apps.example.com.attacker.test"))
                .await
                .unwrap_err(),
            "apps.example.com.attacker.test.example.com",
            "write",
        );
        assert_refused(
            provider
                .remove_record(ZONE, "www", DnsRecordType::A)
                .await
                .unwrap_err(),
            "www.example.com",
            "delete",
        );
        assert!(zone.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_record_outside_the_scope_cannot_be_changed_through_its_id() {
        let (zone, provider) = scoped();
        // Moving `www` into the scope is still a change to `www`.
        assert_refused(
            provider
                .update_record(ZONE, "www", request("myapp.apps"))
                .await
                .unwrap_err(),
            "www.example.com",
            "update",
        );
        assert_refused(
            provider
                .delete_record(ZONE, "look-alike")
                .await
                .unwrap_err(),
            "evilapps.example.com",
            "delete",
        );
        assert_refused(
            provider
                .delete_exact_record(ZONE, &record("apex", "@", ZONE))
                .await
                .unwrap_err(),
            "example.com",
            "delete",
        );
        assert!(matches!(
            provider.delete_record(ZONE, "unknown").await,
            Err(DnsError::RecordNotFound(_))
        ));
        assert!(zone.writes.lock().unwrap().is_empty());
    }

    /// The provider's own way of adding is used, inside the scope only.
    #[tokio::test]
    async fn adding_a_value_is_scoped_and_left_to_the_provider() {
        let (zone, provider) = scoped();
        assert_refused(
            provider
                .add_record_keeping_existing(ZONE, request("www"))
                .await
                .unwrap_err(),
            "www.example.com",
            "create",
        );
        assert!(zone.writes.lock().unwrap().is_empty());

        let added = provider
            .add_record_keeping_existing(ZONE, request("myapp.apps"))
            .await
            .unwrap();
        assert!(matches!(added, RecordAddition::Added(_)));
        assert_eq!(*zone.writes.lock().unwrap(), ["add myapp.apps"]);
    }

    #[tokio::test]
    async fn reads_show_only_the_scope() {
        let (_zone, provider) = scoped();
        let listed: Vec<String> = provider
            .list_records(ZONE)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.fqdn)
            .collect();
        assert_eq!(listed, vec!["myapp.apps.example.com"]);
        assert!(provider
            .get_record(ZONE, "myapp.apps", DnsRecordType::A)
            .await
            .unwrap()
            .is_some());
        assert_refused(
            provider
                .get_record(ZONE, "www", DnsRecordType::A)
                .await
                .unwrap_err(),
            "www.example.com",
            "read",
        );
    }

    /// A provider that can only rewrite the whole zone would rewrite the
    /// names outside the scope with any write inside it: every write is
    /// refused before it reaches the provider. Reads still work.
    #[tokio::test]
    async fn a_whole_zone_writer_writes_nothing_even_inside_the_scope() {
        let zone = std::sync::Arc::new(FakeZone {
            whole_zone_writer: true,
            ..FakeZone::default()
        });
        *zone.records.lock().unwrap() = vec![record("app", "myapp.apps", ZONE)];
        let provider = ScopedDnsProvider::new(
            Box::new(zone.clone()),
            scope(&["apps.example.com"]),
            "Namecheap (example)".to_string(),
        );

        let refusals = [
            provider.create_record(ZONE, request("myapp.apps")).await,
            provider
                .replace_owned_record(ZONE, request("myapp.apps"))
                .await,
            provider
                .update_record(ZONE, "app", request("myapp.apps"))
                .await,
        ];
        for refused in refusals {
            assert!(
                matches!(
                    refused,
                    Err(DnsError::RecordScopeNeedsPerRecordWrites { .. })
                ),
                "{refused:?}"
            );
        }
        for refused in [
            provider.delete_record(ZONE, "app").await,
            provider
                .remove_record(ZONE, "myapp.apps", DnsRecordType::TXT)
                .await,
            provider
                .delete_exact_record(ZONE, &record("app", "myapp.apps", ZONE))
                .await,
        ] {
            let error = refused.expect_err("refused");
            assert!(
                matches!(error, DnsError::RecordScopeNeedsPerRecordWrites { .. }),
                "{error:?}"
            );
            assert!(error.to_string().contains("apps.example.com"), "{error}");
        }
        assert!(zone.writes.lock().unwrap().is_empty());
        assert_eq!(provider.list_records(ZONE).await.unwrap().len(), 1);
    }
}
