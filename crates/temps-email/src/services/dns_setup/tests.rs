// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Automatic email DNS setup against a zone that already holds records.

use super::set_up_dns_records;
use crate::handlers::types::SetupDnsResponse;
use crate::providers::{DnsRecord as EmailDnsRecord, DnsRecordStatus};
use std::sync::Mutex;
use temps_dns::errors::DnsError;
use temps_dns::providers::{
    DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord, DnsRecordContent,
    DnsRecordRequest, DnsRecordType, DnsZone,
};

const ZONE: &str = "example.com";
const SPF: &str = "v=spf1 include:mail.example.net ~all";

/// A zone in memory: one ID per value, and an update replaces the value its
/// ID names, like Cloudflare.
#[derive(Default)]
struct InMemoryZone {
    records: Mutex<Vec<DnsRecord>>,
    next_id: Mutex<u32>,
    /// `create`/`update`/`delete` calls, in order.
    writes: Mutex<Vec<String>>,
    /// Creates are applied, and their answers never arrive.
    loses_answers: bool,
}

impl InMemoryZone {
    fn with(records: &[(&str, DnsRecordContent)]) -> Self {
        let zone = Self::default();
        for (name, content) in records {
            zone.store(name, content.clone());
        }
        zone
    }

    fn store(&self, name: &str, content: DnsRecordContent) -> DnsRecord {
        let mut next_id = self.next_id.lock().unwrap();
        *next_id += 1;
        let record = DnsRecord {
            id: Some(format!("record-{next_id}")),
            zone: ZONE.to_string(),
            name: name.to_string(),
            fqdn: temps_dns::providers::record_fqdn(name, ZONE),
            content,
            ttl: 300,
            proxied: false,
            metadata: Default::default(),
        };
        self.records.lock().unwrap().push(record.clone());
        record
    }

    /// Change how the record holding `value` is served.
    fn edit(self, value: &str, change: impl FnOnce(&mut DnsRecord)) -> Self {
        {
            let mut records = self.records.lock().unwrap();
            change(
                records
                    .iter_mut()
                    .find(|record| record.content.to_value_string() == value)
                    .expect("the zone holds the value"),
            );
        }
        self
    }

    /// Every value at `name`, as text, in insertion order.
    fn values(&self, name: &str) -> Vec<String> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.name == name)
            .map(|record| record.content.to_value_string())
            .collect()
    }

    fn writes(&self) -> Vec<String> {
        self.writes.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DnsProvider for InMemoryZone {
    fn provider_type(&self) -> DnsProviderType {
        DnsProviderType::Cloudflare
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
    async fn get_zone(&self, _: &str) -> Result<Option<DnsZone>, DnsError> {
        Ok(None)
    }
    async fn list_records(&self, _: &str) -> Result<Vec<DnsRecord>, DnsError> {
        Ok(self.records.lock().unwrap().clone())
    }
    async fn get_record(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Option<DnsRecord>, DnsError> {
        Ok(self
            .get_records(domain, name, record_type)
            .await?
            .into_iter()
            .next())
    }
    async fn create_record(
        &self,
        _: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        self.writes
            .lock()
            .unwrap()
            .push(format!("create {}", request.name));
        let record = self.store(&request.name, request.content);
        if self.loses_answers {
            return Err(DnsError::WriteUnconfirmed {
                reason: "no answer in time".into(),
            });
        }
        Ok(record)
    }
    async fn update_record(
        &self,
        _: &str,
        record_id: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        self.writes
            .lock()
            .unwrap()
            .push(format!("update {}", request.name));
        let mut records = self.records.lock().unwrap();
        let record = records
            .iter_mut()
            .find(|record| record.id.as_deref() == Some(record_id))
            .ok_or_else(|| DnsError::RecordNotFound(record_id.to_string()))?;
        record.content = request.content;
        Ok(record.clone())
    }
    async fn delete_record(&self, _: &str, record_id: &str) -> Result<(), DnsError> {
        self.writes
            .lock()
            .unwrap()
            .push(format!("delete {record_id}"));
        self.records
            .lock()
            .unwrap()
            .retain(|record| record.id.as_deref() != Some(record_id));
        Ok(())
    }
}

fn txt(content: &str) -> DnsRecordContent {
    DnsRecordContent::TXT {
        content: content.to_string(),
    }
}

fn email_record(
    record_type: &str,
    name: &str,
    value: &str,
    priority: Option<u16>,
) -> EmailDnsRecord {
    EmailDnsRecord {
        record_type: record_type.to_string(),
        name: name.to_string(),
        value: value.to_string(),
        priority,
        status: DnsRecordStatus::Pending,
    }
}

fn mx(priority: u16, target: &str) -> DnsRecordContent {
    DnsRecordContent::MX {
        priority,
        target: target.to_string(),
    }
}

fn cname(target: &str) -> DnsRecordContent {
    DnsRecordContent::CNAME {
        target: target.to_string(),
    }
}

fn spf_record() -> EmailDnsRecord {
    email_record("TXT", ZONE, SPF, None)
}

fn mx_record() -> EmailDnsRecord {
    email_record("MX", "send.example.com", "feedback.example.net", Some(10))
}

fn dkim_record() -> EmailDnsRecord {
    email_record(
        "CNAME",
        "sel1._domainkey.example.com",
        "sel1.dkim.example.net",
        None,
    )
}

async fn setup(zone: &InMemoryZone, records: &[EmailDnsRecord]) -> SetupDnsResponse {
    set_up_dns_records(zone, ZONE, ZONE, records).await.into()
}

#[tokio::test]
async fn a_verification_txt_survives_spf_setup() {
    let zone = InMemoryZone::with(&[("@", txt("site-verification=abc123"))]);

    let response = setup(&zone, &[spf_record()]).await;

    assert!(response.success, "{}", response.message);
    assert_eq!(response.records_created, 1);
    assert_eq!(zone.values("@"), ["site-verification=abc123", SPF]);
}

#[tokio::test]
async fn several_txt_values_survive_spf_setup() {
    let zone = InMemoryZone::with(&[
        ("@", txt("site-verification=abc123")),
        ("@", txt("other-service=def456")),
        ("www", txt("unrelated name")),
    ]);

    let response = setup(&zone, &[spf_record()]).await;

    assert!(response.success, "{}", response.message);
    assert_eq!(
        zone.values("@"),
        ["site-verification=abc123", "other-service=def456", SPF]
    );
    assert_eq!(zone.values("www"), ["unrelated name"]);
}

#[tokio::test]
async fn records_already_in_place_are_not_written_or_called_created() {
    let zone = InMemoryZone::with(&[
        ("@", txt("site-verification=abc123")),
        ("@", txt(SPF)),
        ("send", mx(10, "feedback.example.net.")),
        ("sel1._domainkey", cname("sel1.dkim.example.net.")),
    ]);

    let response = setup(&zone, &[spf_record(), mx_record(), dkim_record()]).await;

    assert!(response.success, "{}", response.message);
    assert_eq!((response.records_created, response.total_records), (0, 3));
    assert!(zone.writes().is_empty(), "{:?}", zone.writes());
    assert!(
        response.message.contains("already in place"),
        "{}",
        response.message
    );
    for message in response
        .results
        .iter()
        .map(|result| &result.message)
        .chain([&response.message])
    {
        assert!(!message.to_lowercase().contains("created"), "{message}");
    }
}

#[tokio::test]
async fn another_spf_policy_is_kept_and_reported_with_what_to_merge() {
    let theirs = "v=spf1 include:_spf.example.org -all";
    let zone = InMemoryZone::with(&[("@", txt(theirs))]);

    let response = setup(&zone, &[spf_record()]).await;

    assert!(!response.success);
    assert_eq!(response.records_created, 0);
    assert_eq!(zone.values("@"), [theirs]);
    assert!(zone.writes().is_empty(), "{:?}", zone.writes());
    let result = &response.results[0];
    assert!(!result.success);
    assert!(
        result.message.starts_with("Not created"),
        "{}",
        result.message
    );
    assert!(result.message.contains(theirs), "{}", result.message);
    assert!(
        result.message.contains("add include:mail.example.net"),
        "{}",
        result.message
    );
}

#[tokio::test]
async fn another_mx_is_kept_and_reported() {
    let zone = InMemoryZone::with(&[("send", mx(5, "mx.example.org"))]);

    let response = setup(&zone, &[mx_record()]).await;

    assert!(!response.success);
    assert_eq!(zone.values("send"), ["5 mx.example.org"]);
    let message = &response.results[0].message;
    assert!(message.contains("5 mx.example.org"), "{message}");
    assert!(message.contains("10 feedback.example.net"), "{message}");
}

/// The provider needs exactly one MX at this name to accept it, so the right
/// one next to another is not in place.
#[tokio::test]
async fn the_needed_mx_next_to_another_is_not_in_place() {
    let zone = InMemoryZone::with(&[
        ("send", mx(5, "mx.example.org")),
        ("send", mx(10, "feedback.example.net")),
    ]);

    let response = setup(&zone, &[mx_record()]).await;

    assert!(!response.success, "{}", response.message);
    let message = &response.results[0].message;
    assert!(message.contains("5 mx.example.org"), "{message}");
    assert!(zone.writes().is_empty(), "{:?}", zone.writes());
    assert_eq!(
        zone.values("send"),
        ["5 mx.example.org", "10 feedback.example.net"]
    );
}

/// A proxied or disabled record holds the value without publishing it.
#[tokio::test]
async fn a_matching_record_without_its_effect_is_not_in_place() {
    let target = "sel1.dkim.example.net";
    let zone = || InMemoryZone::with(&[("sel1._domainkey", cname(target))]);
    let disable = |record: &mut DnsRecord| {
        record.metadata.insert("disabled".into(), "true".into());
    };
    for (zone, setting) in [
        (
            zone().edit(target, |record| record.proxied = true),
            "Turn off proxying",
        ),
        (zone().edit(target, disable), "Enable that record"),
    ] {
        let response = setup(&zone, &[dkim_record()]).await;

        assert!(!response.success, "{}", response.message);
        assert_eq!(response.records_created, 0);
        let message = &response.results[0].message;
        assert!(message.contains(setting), "{message}");
        assert!(zone.writes().is_empty(), "{:?}", zone.writes());
    }
}

/// Setup says "in place" exactly when the live check would verify the same
/// zone, so a domain never waits on a policy nobody will accept.
#[tokio::test]
async fn setup_and_the_live_check_agree_on_spf() {
    for (published, in_place) in [
        (vec![SPF], true),
        (vec!["site-verification=abc123", SPF], true),
        (vec!["V=SPF1 mx +include:MAIL.Example.net -all"], true),
        // Two policies: a receiver uses neither.
        (vec![SPF, "v=spf1 mx -all"], false),
        // Nothing after `all` is applied.
        (vec!["v=spf1 mx -all include:mail.example.net"], false),
        (vec!["v=spf1 -include:mail.example.net ~all"], false),
        (
            vec!["v=spf1 include:mail.example.net.example.org ~all"],
            false,
        ),
    ] {
        let values: Vec<_> = published.iter().map(|value| ("@", txt(value))).collect();
        let zone = InMemoryZone::with(&values);

        let response = setup(&zone, &[spf_record()]).await;

        assert_eq!(response.success, in_place, "{published:?}");
        assert!(zone.writes().is_empty(), "{:?}", zone.writes());
        let live = crate::dns::spf_status(published.iter().copied(), SPF);
        assert_eq!(live == DnsRecordStatus::Verified, in_place, "{published:?}");
    }
}

/// The record may be there: saying "not created" would have it added twice.
#[tokio::test]
async fn a_write_whose_answer_was_lost_is_not_reported_as_not_created() {
    let zone = InMemoryZone {
        loses_answers: true,
        ..Default::default()
    };

    let response = setup(&zone, &[spf_record()]).await;

    assert!(!response.success);
    assert_eq!(response.records_created, 0);
    let message = &response.results[0].message;
    assert!(message.starts_with("Could not confirm"), "{message}");
    for message in [message, &response.message] {
        assert!(!message.to_lowercase().contains("not created"), "{message}");
    }
    assert!(
        response.message.contains("1 could not be confirmed"),
        "{}",
        response.message
    );

    // Running it again, as the message says, finds the record.
    let again = setup(&zone, &[spf_record()]).await;
    assert!(again.success, "{}", again.message);
    assert_eq!(zone.values("@"), [SPF]);
}

#[tokio::test]
async fn a_dkim_cname_with_another_target_is_kept_and_reported() {
    let zone = InMemoryZone::with(&[("sel1._domainkey", cname("old.example.org"))]);

    let response = setup(&zone, &[dkim_record()]).await;

    assert!(!response.success);
    assert_eq!(zone.values("sel1._domainkey"), ["old.example.org"]);
    let message = &response.results[0].message;
    assert!(message.contains("old.example.org"), "{message}");
}

/// One record that cannot be created does not stop the others, and each is
/// counted as what happened to it.
#[tokio::test]
async fn the_other_records_go_ahead_and_the_counts_stay_true() {
    let zone = InMemoryZone::with(&[
        ("@", txt("v=spf1 include:_spf.example.org -all")),
        ("send", mx(10, "feedback.example.net")),
    ]);

    let response = setup(&zone, &[spf_record(), mx_record(), dkim_record()]).await;

    assert!(!response.success);
    assert_eq!((response.records_created, response.total_records), (1, 3));
    let succeeded: Vec<bool> = response.results.iter().map(|r| r.success).collect();
    assert_eq!(succeeded, [false, true, true]);
    assert_eq!(zone.writes(), ["create sel1._domainkey"]);
    assert_eq!(zone.values("sel1._domainkey"), ["sel1.dkim.example.net"]);
    assert_eq!(
        response.message,
        "Created 1 of 3 DNS records for example.com; 1 already in place; 1 not created. Some records may need manual configuration."
    );
}

#[tokio::test]
async fn an_empty_zone_gets_every_record() {
    let zone = InMemoryZone::default();

    let response = setup(&zone, &[spf_record(), mx_record(), dkim_record()]).await;

    assert!(response.success, "{}", response.message);
    assert_eq!((response.records_created, response.total_records), (3, 3));
    assert_eq!(zone.writes().len(), 3);
}

/// A DMARC policy applies to the whole domain, so it is left to the operator.
#[tokio::test]
async fn a_dmarc_record_is_not_created() {
    let zone = InMemoryZone::default();
    let dmarc = email_record("TXT", "_dmarc.example.com", "v=DMARC1; p=quarantine", None);
    let response = setup(&zone, &[spf_record(), dmarc]).await;
    assert_eq!((response.total_records, response.records_created), (1, 1));
    assert!(response.success);
    assert!(zone.values("_dmarc").is_empty());
}
