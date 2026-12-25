// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Creating the DNS records of a sending domain through a DNS provider.

use temps_dns::errors::DnsError;
use temps_dns::providers::{DnsProvider, DnsRecordContent, DnsRecordRequest, RecordAddition};
use tracing::{info, warn};

use crate::providers::DnsRecord as EmailDnsRecord;

/// What setup did with one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupOutcome {
    Created,
    AlreadyPresent,
    /// It was sent, and the provider's answer was lost.
    Unconfirmed,
    NotCreated,
}

impl SetupOutcome {
    /// Whether the record is known to be there and to have its effect.
    pub fn is_in_place(self) -> bool {
        matches!(self, Self::Created | Self::AlreadyPresent)
    }
}

/// One record of a [`DnsSetup`].
#[derive(Debug, Clone)]
pub struct RecordSetup {
    pub record_type: String,
    pub name: String,
    pub outcome: SetupOutcome,
    /// What happened, and what is left to do, for the operator.
    pub message: String,
}

/// What setup did with the DNS records of a sending domain.
#[derive(Debug, Clone)]
pub struct DnsSetup {
    pub email_domain: String,
    pub records: Vec<RecordSetup>,
}

impl DnsSetup {
    pub fn count(&self, outcome: SetupOutcome) -> u32 {
        self.records
            .iter()
            .filter(|record| record.outcome == outcome)
            .count() as u32
    }

    pub fn is_complete(&self) -> bool {
        self.records
            .iter()
            .all(|record| record.outcome.is_in_place())
    }

    /// The whole setup in a sentence.
    pub fn summary(&self) -> String {
        let email_domain = &self.email_domain;
        let total = self.records.len() as u32;
        let created = self.count(SetupOutcome::Created);
        let already_present = self.count(SetupOutcome::AlreadyPresent);
        if created == total {
            return format!("Successfully created all {total} DNS records for {email_domain}");
        }
        if already_present == total {
            return format!("All {total} DNS records for {email_domain} were already in place; nothing was changed");
        }
        let mut summary = format!("Created {created} of {total} DNS records for {email_domain}");
        if already_present > 0 {
            summary.push_str(&format!("; {already_present} already in place"));
        }
        let unconfirmed = self.count(SetupOutcome::Unconfirmed);
        if unconfirmed > 0 {
            summary.push_str(&format!("; {unconfirmed} could not be confirmed"));
        }
        let missing = self.count(SetupOutcome::NotCreated);
        if missing > 0 {
            summary.push_str(&format!(
                "; {missing} not created. Some records may need manual configuration"
            ));
        }
        summary.push('.');
        summary
    }
}

/// Create the DNS `records` of `email_domain` in the zone `base_domain`, each
/// in turn; one that cannot be created does not stop the others.
///
/// DMARC is left out. Unlike SPF, DKIM and MX it isn't additive: publishing
/// `_dmarc.<root-domain>` sets a policy for the *entire* domain, which can
/// affect mail from senders other than Temps if their SPF or DKIM alignment
/// isn't clean. The operator adds it once they know it is safe.
pub async fn set_up_dns_records(
    provider: &dyn DnsProvider,
    base_domain: &str,
    email_domain: &str,
    records: &[EmailDnsRecord],
) -> DnsSetup {
    let mut setup = DnsSetup {
        email_domain: email_domain.to_string(),
        records: Vec::with_capacity(records.len()),
    };
    for record in records.iter().filter(|r| !r.name.starts_with("_dmarc.")) {
        setup
            .records
            .push(create_dns_record(provider, base_domain, record).await);
    }
    info!("{}", setup.summary());
    setup
}

/// Create a single DNS record using the provider, and what came of it: a
/// record that was already there succeeds without being written.
///
/// Nothing proves that temps owns what the name already holds, so existing
/// values are never replaced or changed. A record that would conflict with
/// one is reported instead, with what is there and what to do.
async fn create_dns_record(
    provider: &dyn DnsProvider,
    base_domain: &str,
    record: &EmailDnsRecord,
) -> RecordSetup {
    let finish = |outcome: SetupOutcome, message: String| RecordSetup {
        record_type: record.record_type.clone(),
        name: record.name.clone(),
        outcome,
        message,
    };

    // Convert the record type and value to DNS provider format
    let content = match record.record_type.to_uppercase().as_str() {
        "TXT" => DnsRecordContent::TXT {
            content: record.value.clone(),
        },
        "CNAME" => DnsRecordContent::CNAME {
            target: record.value.clone(),
        },
        "MX" => DnsRecordContent::MX {
            priority: record.priority.unwrap_or(10),
            target: record.value.clone(),
        },
        _ => {
            warn!(
                "Unsupported record type for automatic setup: {}",
                record.record_type
            );
            let message = format!(
                "Unsupported record type: {}. Please configure manually.",
                record.record_type
            );
            return finish(SetupOutcome::NotCreated, message);
        }
    };

    // Convert the record name to relative format (remove base domain suffix if present)
    let relative_name = if record.name.ends_with(base_domain) {
        let without_suffix = record
            .name
            .trim_end_matches(base_domain)
            .trim_end_matches('.');
        if without_suffix.is_empty() {
            "@".to_string()
        } else {
            without_suffix.to_string()
        }
    } else {
        record.name.clone()
    };

    let request = DnsRecordRequest {
        name: relative_name.clone(),
        content,
        ttl: Some(300), // 5 minutes TTL
        proxied: false,
    };

    match provider
        .add_record_keeping_existing(base_domain, request)
        .await
    {
        Ok(RecordAddition::Added(_)) => {
            info!(
                "Successfully created {} record for {} in {}",
                record.record_type, record.name, base_domain
            );
            let message = format!("Successfully created {} record", record.record_type);
            finish(SetupOutcome::Created, message)
        }
        Ok(RecordAddition::AlreadyPresent(_)) => {
            info!(
                "{} record for {} is already in {}",
                record.record_type, record.name, base_domain
            );
            let message = format!(
                "{} record already in place; nothing was changed",
                record.record_type
            );
            finish(SetupOutcome::AlreadyPresent, message)
        }
        Err(DnsError::WriteUnconfirmed { reason }) => {
            warn!(
                "Creation of {} record for {} was not confirmed: {}",
                record.record_type, record.name, reason
            );
            let message = format!(
                "Could not confirm whether the {} record was created: {reason}. Run the setup again to check: a record that is already in place is not added twice",
                record.record_type
            );
            finish(SetupOutcome::Unconfirmed, message)
        }
        Err(e) => {
            warn!(
                "Failed to create {} record for {}: {}",
                record.record_type, record.name, e
            );
            finish(SetupOutcome::NotCreated, format!("Not created: {e}"))
        }
    }
}

#[cfg(test)]
mod tests;
