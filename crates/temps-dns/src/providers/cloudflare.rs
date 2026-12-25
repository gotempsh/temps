// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cloudflare DNS provider implementation
//!
//! This provider uses the Cloudflare API to manage DNS records.
//! It requires an API Token with Zone:DNS:Edit permissions.

use async_trait::async_trait;
use cloudflare::endpoints::{dns, zones};
use cloudflare::framework::{
    auth::Credentials, client::async_api::Client, client::ClientConfig, Environment,
};
use std::collections::HashMap;
use tracing::{debug, info, warn};

use super::credentials::CloudflareCredentials;
use super::traits::{
    decode_txt_presentation, DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord,
    DnsRecordContent, DnsRecordRequest, DnsRecordType, DnsZone,
};
use crate::errors::DnsError;
use cloudflare::framework::endpoint::{serialize_query, spec::EndpointSpec, Method};
use cloudflare::framework::response::{ApiFailure, ApiSuccess};

/// Map a Cloudflare API failure to a [`DnsError`], surfacing 401/403 as
/// [`DnsError::PermissionDenied`] so callers can distinguish "token lacks zone
/// access" from a generic API error or a missing zone.
fn map_cf_error(context: &str, error: ApiFailure) -> DnsError {
    if let ApiFailure::Error(status, _) = &error {
        let code = status.as_u16();
        if code == 401 || code == 403 {
            return DnsError::PermissionDenied(format!(
                "{context}: Cloudflare token lacks required permissions (HTTP {code}): {error:?}"
            ));
        }
    }
    DnsError::ApiError(format!("{context}: {error:?}"))
}

/// Map the failure of a write: [`DnsError::WriteUnconfirmed`] when no usable
/// answer to it came back.
fn map_cf_write_error(context: &str, error: ApiFailure) -> DnsError {
    let unconfirmed = match &error {
        ApiFailure::Error(status, _) => status.is_server_error(),
        ApiFailure::Invalid(error) => !error.is_connect(),
    };
    DnsError::unanswered(unconfirmed, format!("{context}: {error:?}"))
}

/// Query string for listing the records of one type at one name.
///
/// `cloudflare` 0.14 can only express a record-type filter as a whole
/// `DnsContent` value flattened into the query string, so a "CNAME" filter is
/// sent as `type=CNAME&content=` (an `A` filter as `content=0.0.0.0`).
/// Cloudflare applies that placeholder as a content filter, so an existing
/// record never matches and callers that create "when nothing is found"
/// collide with it (HTTP 400). This sends the type on its own.
#[derive(serde::Serialize)]
struct ListRecordsByTypeParams<'a> {
    name: &'a str,
    #[serde(rename = "type")]
    record_type: &'a str,
    page: u32,
    per_page: u32,
}

/// `GET zones/{id}/dns_records?name=..&type=..` without a content filter.
///
/// The server filters by type, so the response never contains a record the
/// crate's `DnsContent` cannot deserialize (e.g. a CAA record at the same
/// name), which would otherwise fail the whole page.
struct ListRecordsByType<'a> {
    zone_identifier: &'a str,
    params: ListRecordsByTypeParams<'a>,
}

impl EndpointSpec for ListRecordsByType<'_> {
    type JsonResponse = Vec<dns::dns::DnsRecord>;
    type ResponseType = ApiSuccess<Self::JsonResponse>;

    fn method(&self) -> Method {
        Method::GET
    }

    fn path(&self) -> String {
        format!("zones/{}/dns_records", self.zone_identifier)
    }

    #[inline]
    fn query(&self) -> Option<String> {
        serialize_query(&self.params)
    }
}

fn map_cf_delete_error(record_id: &str, error: ApiFailure) -> DnsError {
    if matches!(&error, ApiFailure::Error(status, _) if status.as_u16() == 404) {
        return DnsError::RecordNotFound(record_id.to_string());
    }
    map_cf_error("Failed to delete record", error)
}

/// Hard cap on pages read by any listing; reaching it is an error, never a
/// silently truncated result.
const MAX_PAGES: u32 = 1000;
/// Deepest name for which candidate parent zones are probed.
const MAX_ZONE_LABELS: usize = 16;

/// The pagination totals Cloudflare reports in `result_info`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PageInfo {
    per_page: Option<u64>,
    total_count: Option<u64>,
    total_pages: Option<u64>,
}

impl PageInfo {
    fn from_result_info(result_info: Option<&serde_json::Value>) -> Self {
        let field = |name: &str| {
            result_info
                .and_then(|info| info.get(name))
                .and_then(serde_json::Value::as_u64)
        };
        Self {
            per_page: field("per_page"),
            total_count: field("total_count"),
            total_pages: field("total_pages"),
        }
    }
}

/// Decide whether another page has to be fetched after `page`, and fail
/// closed when Cloudflare's own totals show the collected set is incomplete.
///
/// * `page_count` is the raw number of items on this page.
/// * `collected` is the raw number of items across all pages so far
///   (before any client-side filtering).
///
/// When `total_pages`/`total_count` are reported they decide continuation,
/// so a server that clamps `per_page` below what was requested is still read
/// to the end. Without totals, a full page (measured against the page size
/// the server says it used) means more may follow.
fn more_pages(
    context: &str,
    page: u32,
    requested_per_page: u32,
    page_count: usize,
    collected: usize,
    info: &PageInfo,
) -> Result<bool, DnsError> {
    let effective_per_page = info
        .per_page
        .filter(|per_page| *per_page > 0)
        .unwrap_or(u64::from(requested_per_page));
    let more = match (info.total_pages, info.total_count) {
        (Some(total_pages), _) => u64::from(page) < total_pages,
        (None, Some(total_count)) => (collected as u64) < total_count,
        (None, None) => page_count as u64 >= effective_per_page,
    };
    if more && page_count == 0 {
        return Err(DnsError::ApiError(format!(
            "{context}: Cloudflare returned empty page {page} but reported more results (total_pages={:?}, total_count={:?}); refusing a partial result",
            info.total_pages, info.total_count
        )));
    }
    if !more {
        if let Some(total_count) = info.total_count {
            if (collected as u64) < total_count {
                return Err(DnsError::ApiError(format!(
                    "{context}: Cloudflare reported {total_count} results but only {collected} were returned across {page} page(s) (per_page={effective_per_page}); refusing a partial result"
                )));
            }
        }
    }
    Ok(more)
}

/// Normalized `domain` followed by each parent suffix that could be a zone,
/// longest first (`a.b.example.co.uk`, `b.example.co.uk`, `example.co.uk`,
/// `co.uk`). A bare TLD is never probed for a multi-label name.
fn zone_candidates(domain: &str) -> Result<Vec<String>, DnsError> {
    let normalized = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = normalized.split('.').collect();
    if normalized.is_empty() || labels.iter().any(|label| label.is_empty()) {
        return Err(DnsError::Validation(format!(
            "Cloudflare zone lookup requires a valid domain name, got '{domain}'"
        )));
    }
    if labels.len() > MAX_ZONE_LABELS {
        return Err(DnsError::Validation(format!(
            "Cloudflare zone lookup for '{normalized}' has {} labels; at most {MAX_ZONE_LABELS} are supported",
            labels.len()
        )));
    }
    let last = labels.len().saturating_sub(1).max(1);
    Ok((0..last).map(|start| labels[start..].join(".")).collect())
}

/// Cloudflare DNS provider
pub struct CloudflareProvider {
    client: Client,
    /// Stored credentials for reference (e.g., account_id)
    #[allow(dead_code)] // injected but not used yet
    credentials: CloudflareCredentials,
}

impl CloudflareProvider {
    /// Create a new Cloudflare provider with the given credentials
    pub fn new(credentials: CloudflareCredentials) -> Result<Self, DnsError> {
        Self::with_environment(credentials, Environment::Production)
    }

    fn with_environment(
        credentials: CloudflareCredentials,
        environment: Environment,
    ) -> Result<Self, DnsError> {
        let cf_credentials = Credentials::UserAuthToken {
            token: credentials.api_token.clone(),
        };

        let client =
            Client::new(cf_credentials, ClientConfig::default(), environment).map_err(|e| {
                DnsError::InvalidCredentials(format!("Failed to create client: {:?}", e))
            })?;

        Ok(Self {
            client,
            credentials,
        })
    }

    fn public_zone(zone: zones::zone::Zone) -> DnsZone {
        DnsZone {
            id: zone.id,
            name: zone.name,
            status: Self::status_to_string(&zone.status),
            nameservers: zone.name_servers,
            metadata: HashMap::new(),
        }
    }

    /// The zone named exactly `name`, using the API's `name` filter.
    ///
    /// Several exact matches (a token spanning accounts can see the same
    /// name more than once) resolve only when exactly one of them is
    /// active; otherwise the lookup fails closed.
    async fn find_zone_exact(&self, name: &str) -> Result<Option<DnsZone>, DnsError> {
        let endpoint = zones::zone::ListZones {
            params: zones::zone::ListZonesParams {
                name: Some(name.to_string()),
                per_page: Some(50),
                ..Default::default()
            },
        };
        let response = self
            .client
            .request(&endpoint)
            .await
            .map_err(|e| map_cf_error(&format!("Failed to look up zone {name}"), e))?;
        let mut matches: Vec<zones::zone::Zone> = response
            .result
            .into_iter()
            .filter(|zone| zone.name.trim_end_matches('.').eq_ignore_ascii_case(name))
            .collect();
        if matches.len() > 1 {
            let ids: Vec<String> = matches.iter().map(|zone| zone.id.clone()).collect();
            let mut active: Vec<zones::zone::Zone> = matches
                .into_iter()
                .filter(|zone| matches!(zone.status, zones::zone::Status::Active))
                .collect();
            if active.len() != 1 {
                return Err(DnsError::ApiError(format!(
                    "Cloudflare returned {} zones named {name} (ids {ids:?}) and {} of them are active; refusing to pick one",
                    ids.len(),
                    active.len()
                )));
            }
            matches = std::mem::take(&mut active);
        }
        Ok(matches.pop().map(Self::public_zone))
    }

    /// Resolve the most specific Cloudflare zone containing `domain`, trying
    /// the domain itself and then each parent suffix. Unlike taking the last
    /// two labels, this finds `example.co.uk` and delegated sub-zones such
    /// as `sub.example.com`.
    async fn resolve_zone(&self, domain: &str) -> Result<DnsZone, DnsError> {
        let candidates = zone_candidates(domain)?;
        for candidate in &candidates {
            if let Some(zone) = self.find_zone_exact(candidate).await? {
                debug!(
                    "Resolved {} to Cloudflare zone {} ({})",
                    domain, zone.name, zone.id
                );
                return Ok(zone);
            }
        }
        Err(DnsError::ZoneNotFound(domain.to_string()))
    }

    /// Convert Cloudflare zone status to string
    fn status_to_string(status: &zones::zone::Status) -> String {
        match status {
            zones::zone::Status::Active => "active".to_string(),
            zones::zone::Status::Pending => "pending".to_string(),
            zones::zone::Status::Initializing => "initializing".to_string(),
            zones::zone::Status::Moved => "moved".to_string(),
            zones::zone::Status::Deleted => "deleted".to_string(),
            zones::zone::Status::Deactivated => "deactivated".to_string(),
        }
    }

    /// Convert Cloudflare DNS content to our DnsRecordContent
    fn convert_cf_content(content: &dns::dns::DnsContent) -> Option<DnsRecordContent> {
        match content {
            dns::dns::DnsContent::A { content } => Some(DnsRecordContent::A {
                address: content.to_string(),
            }),
            dns::dns::DnsContent::AAAA { content } => Some(DnsRecordContent::AAAA {
                address: content.to_string(),
            }),
            dns::dns::DnsContent::CNAME { content } => Some(DnsRecordContent::CNAME {
                target: content.clone(),
            }),
            // Cloudflare returns TXT content as it was entered: bare, or as
            // quoted character-strings.
            dns::dns::DnsContent::TXT { content } => Some(DnsRecordContent::TXT {
                content: if content.len() >= 2 && content.starts_with('"') && content.ends_with('"')
                {
                    decode_txt_presentation(content)
                } else {
                    content.clone()
                },
            }),
            dns::dns::DnsContent::MX { content, priority } => Some(DnsRecordContent::MX {
                priority: *priority,
                target: content.clone(),
            }),
            dns::dns::DnsContent::NS { content } => Some(DnsRecordContent::NS {
                nameserver: content.clone(),
            }),
            dns::dns::DnsContent::SRV { content } => {
                // SRV records have format: priority weight port target
                let parts: Vec<&str> = content.split_whitespace().collect();
                if parts.len() >= 4 {
                    Some(DnsRecordContent::SRV {
                        priority: parts[0].parse().unwrap_or(0),
                        weight: parts[1].parse().unwrap_or(0),
                        port: parts[2].parse().unwrap_or(0),
                        target: parts[3].to_string(),
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Convert our DnsRecordContent to Cloudflare DNS content
    fn to_cf_content(content: &DnsRecordContent) -> Result<dns::dns::DnsContent, DnsError> {
        match content {
            DnsRecordContent::A { address } => {
                let ip: std::net::Ipv4Addr = address.parse().map_err(|e| {
                    DnsError::Validation(format!("Invalid IPv4 address '{}': {}", address, e))
                })?;
                Ok(dns::dns::DnsContent::A { content: ip })
            }
            DnsRecordContent::AAAA { address } => {
                let ip: std::net::Ipv6Addr = address.parse().map_err(|e| {
                    DnsError::Validation(format!("Invalid IPv6 address '{}': {}", address, e))
                })?;
                Ok(dns::dns::DnsContent::AAAA { content: ip })
            }
            DnsRecordContent::CNAME { target } => Ok(dns::dns::DnsContent::CNAME {
                content: target.clone(),
            }),
            DnsRecordContent::TXT { content } => Ok(dns::dns::DnsContent::TXT {
                content: content.clone(),
            }),
            DnsRecordContent::MX { priority, target } => Ok(dns::dns::DnsContent::MX {
                priority: *priority,
                content: target.clone(),
            }),
            DnsRecordContent::NS { nameserver } => Ok(dns::dns::DnsContent::NS {
                content: nameserver.clone(),
            }),
            DnsRecordContent::SRV {
                priority,
                weight,
                port,
                target,
            } => Ok(dns::dns::DnsContent::SRV {
                content: format!("{} {} {} {}", priority, weight, port, target),
            }),
            // CAA and PTR are not directly supported by the cloudflare crate
            DnsRecordContent::CAA { .. } => Err(DnsError::NotSupported(
                "CAA records are not directly supported via Cloudflare API client".to_string(),
            )),
            DnsRecordContent::PTR { .. } => Err(DnsError::NotSupported(
                "PTR records are not directly supported via Cloudflare API client".to_string(),
            )),
        }
    }

    /// Convert Cloudflare record to our DnsRecord
    fn convert_cf_record(record: &dns::dns::DnsRecord, zone_name: &str) -> Option<DnsRecord> {
        let content = Self::convert_cf_content(&record.content)?;

        // Extract the subdomain name from FQDN
        let name = if record.name == zone_name {
            "@".to_string()
        } else {
            record
                .name
                .strip_suffix(&format!(".{}", zone_name))
                .unwrap_or(&record.name)
                .to_string()
        };

        Some(DnsRecord {
            id: Some(record.id.clone()),
            zone: zone_name.to_string(),
            name,
            fqdn: record.name.clone(),
            content,
            ttl: record.ttl,
            proxied: record.proxied,
            // When it last changed: what tells a record edited after a plan
            // was made (ADR 064 D4).
            metadata: HashMap::from([(
                crate::providers::METADATA_MODIFIED_ON.to_string(),
                record.modified_on.to_rfc3339(),
            )]),
        })
    }

    /// Cloudflare's `type` query value for `record_type`.
    ///
    /// CAA and PTR are not modelled by the `cloudflare` crate, so a lookup for
    /// them could not deserialize its own response; refuse it up front, the
    /// same way [`Self::to_cf_content`] refuses to create one.
    fn list_type_param(record_type: DnsRecordType) -> Result<&'static str, DnsError> {
        match record_type {
            DnsRecordType::A => Ok("A"),
            DnsRecordType::AAAA => Ok("AAAA"),
            DnsRecordType::CNAME => Ok("CNAME"),
            DnsRecordType::TXT => Ok("TXT"),
            DnsRecordType::MX => Ok("MX"),
            DnsRecordType::NS => Ok("NS"),
            DnsRecordType::SRV => Ok("SRV"),
            DnsRecordType::CAA | DnsRecordType::PTR => Err(DnsError::NotSupported(format!(
                "{record_type} record lookups are not supported via the Cloudflare API client"
            ))),
        }
    }

    /// Keep only the records of `record_type`. The server already filters by
    /// type; this guards the result if it ever returns more.
    fn retain_record_type(records: &mut Vec<DnsRecord>, record_type: DnsRecordType) {
        records.retain(|record| record.content.record_type() == record_type);
    }
}

#[async_trait]
impl DnsProvider for CloudflareProvider {
    fn provider_type(&self) -> DnsProviderType {
        DnsProviderType::Cloudflare
    }

    fn capabilities(&self) -> DnsProviderCapabilities {
        DnsProviderCapabilities {
            a_record: true,
            aaaa_record: true,
            cname_record: true,
            txt_record: true,
            mx_record: true,
            ns_record: true,
            srv_record: true,
            caa_record: false, // Not directly supported by cloudflare crate
            proxy: true,
            auto_ssl: true,
            wildcard: true,
            flat_hostnames: true,
        }
    }

    async fn test_connection(&self) -> Result<bool, DnsError> {
        match self.list_zones().await {
            Ok(_) => {
                info!("Cloudflare API connection test successful");
                Ok(true)
            }
            // Cloudflare answered 401/403: the token is rejected or lacks
            // zone access. Say so, with the status, instead of the generic
            // "connection test failed" the caller substitutes for `false`.
            Err(DnsError::PermissionDenied(message)) => {
                warn!("Cloudflare API connection test failed: {}", message);
                Err(DnsError::InvalidCredentials(message))
            }
            Err(e) => {
                warn!("Cloudflare API connection test failed: {}", e);
                Ok(false)
            }
        }
    }

    async fn list_zones(&self) -> Result<Vec<DnsZone>, DnsError> {
        const PAGE_SIZE: u32 = 50;
        let mut zones_found = Vec::new();
        for page in 1..=MAX_PAGES {
            let endpoint = zones::zone::ListZones {
                params: zones::zone::ListZonesParams {
                    page: Some(page),
                    per_page: Some(PAGE_SIZE),
                    ..Default::default()
                },
            };
            let response = self
                .client
                .request(&endpoint)
                .await
                .map_err(|e| map_cf_error("Failed to list zones", e))?;
            let info = PageInfo::from_result_info(response.result_info.as_ref());
            let count = response.result.len();
            zones_found.extend(response.result.into_iter().map(Self::public_zone));
            if !more_pages(
                "Cloudflare zone listing",
                page,
                PAGE_SIZE,
                count,
                zones_found.len(),
                &info,
            )? {
                return Ok(zones_found);
            }
        }
        Err(DnsError::ApiError(format!(
            "Cloudflare zone listing exceeded {MAX_PAGES} pages; refusing a partial result"
        )))
    }

    async fn get_zone(&self, domain: &str) -> Result<Option<DnsZone>, DnsError> {
        match self.resolve_zone(domain).await {
            Ok(zone) => Ok(Some(zone)),
            Err(DnsError::ZoneNotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn list_records(&self, domain: &str) -> Result<Vec<DnsRecord>, DnsError> {
        let zone = self.resolve_zone(domain).await?;
        let context = format!("Cloudflare DNS record listing for zone {}", zone.name);

        const PAGE_SIZE: u32 = 100;
        let mut records = Vec::new();
        let mut collected = 0usize;
        for page in 1..=MAX_PAGES {
            let endpoint = dns::dns::ListDnsRecords {
                zone_identifier: &zone.id,
                params: dns::dns::ListDnsRecordsParams {
                    page: Some(page),
                    per_page: Some(PAGE_SIZE),
                    ..Default::default()
                },
            };
            let response = self.client.request(&endpoint).await.map_err(|e| {
                map_cf_error(&format!("Failed to list records in zone {}", zone.name), e)
            })?;
            let info = PageInfo::from_result_info(response.result_info.as_ref());
            let count = response.result.len();
            collected += count;
            records.extend(
                response
                    .result
                    .iter()
                    .filter_map(|record| Self::convert_cf_record(record, &zone.name)),
            );
            if !more_pages(&context, page, PAGE_SIZE, count, collected, &info)? {
                return Ok(records);
            }
        }
        Err(DnsError::ApiError(format!(
            "{context} exceeded {MAX_PAGES} pages; refusing a partial result"
        )))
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

    async fn get_records(
        &self,
        domain: &str,
        name: &str,
        record_type: DnsRecordType,
    ) -> Result<Vec<DnsRecord>, DnsError> {
        let zone = self.resolve_zone(domain).await?;
        let fqdn = if name == "@" || name.is_empty() {
            zone.name.clone()
        } else {
            format!("{}.{}", name, zone.name)
        };
        let type_param = Self::list_type_param(record_type)?;
        let context = format!(
            "Cloudflare DNS record set {record_type} {fqdn} in zone {}",
            zone.name
        );
        const PAGE_SIZE: u32 = 100;
        let mut records = Vec::new();
        let mut collected = 0usize;
        for page in 1..=MAX_PAGES {
            let endpoint = ListRecordsByType {
                zone_identifier: &zone.id,
                params: ListRecordsByTypeParams {
                    name: &fqdn,
                    record_type: type_param,
                    page,
                    per_page: PAGE_SIZE,
                },
            };
            let response = self
                .client
                .request(&endpoint)
                .await
                .map_err(|error| map_cf_error(&format!("Failed to get {context}"), error))?;
            let info = PageInfo::from_result_info(response.result_info.as_ref());
            let count = response.result.len();
            collected += count;
            records.extend(
                response
                    .result
                    .iter()
                    .filter_map(|record| Self::convert_cf_record(record, &zone.name)),
            );
            if !more_pages(&context, page, PAGE_SIZE, count, collected, &info)? {
                Self::retain_record_type(&mut records, record_type);
                return Ok(records);
            }
        }
        Err(DnsError::ApiError(format!(
            "{context} exceeded {MAX_PAGES} pages; refusing a partial result"
        )))
    }

    async fn create_record(
        &self,
        domain: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        let zone = self.resolve_zone(domain).await?;

        let cf_content = Self::to_cf_content(&request.content)?;

        // Determine the name to use
        let record_name = if request.name == "@" || request.name.is_empty() {
            &zone.name
        } else {
            &request.name
        };

        let params = dns::dns::CreateDnsRecordParams {
            name: record_name,
            content: cf_content,
            ttl: request.ttl,
            priority: None,
            proxied: Some(request.proxied),
        };

        let endpoint = dns::dns::CreateDnsRecord {
            zone_identifier: &zone.id,
            params,
        };

        let response = self
            .client
            .request(&endpoint)
            .await
            .map_err(|e| map_cf_write_error("Failed to create record", e))?;

        Self::convert_cf_record(&response.result, &zone.name).ok_or_else(|| {
            DnsError::unanswered(true, format!(
                "Cloudflare answered the creation of {} '{}' in zone {} with a record temps cannot read",
                request.content.record_type(),
                request.name,
                zone.name
            ))
        })
    }

    async fn update_record(
        &self,
        domain: &str,
        record_id: &str,
        request: DnsRecordRequest,
    ) -> Result<DnsRecord, DnsError> {
        let zone = self.resolve_zone(domain).await?;

        let cf_content = Self::to_cf_content(&request.content)?;

        let record_name = if request.name == "@" || request.name.is_empty() {
            &zone.name
        } else {
            &request.name
        };

        let params = dns::dns::UpdateDnsRecordParams {
            name: record_name,
            content: cf_content,
            ttl: Some(request.ttl.unwrap_or(1)), // 1 = auto in Cloudflare
            proxied: Some(request.proxied),
        };

        let endpoint = dns::dns::UpdateDnsRecord {
            zone_identifier: &zone.id,
            identifier: record_id,
            params,
        };

        let response = self
            .client
            .request(&endpoint)
            .await
            .map_err(|e| map_cf_write_error("Failed to update record", e))?;

        Self::convert_cf_record(&response.result, &zone.name)
            .ok_or_else(|| DnsError::ApiError("Failed to convert updated record".to_string()))
    }

    async fn delete_record(&self, domain: &str, record_id: &str) -> Result<(), DnsError> {
        let zone = self.resolve_zone(domain).await?;

        let endpoint = dns::dns::DeleteDnsRecord {
            zone_identifier: &zone.id,
            identifier: record_id,
        };

        self.client
            .request(&endpoint)
            .await
            .map_err(|error| map_cf_delete_error(record_id, error))?;

        info!(
            "Deleted DNS record {} from zone {} ({})",
            record_id, zone.name, zone.id
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::RecordAddition;
    use cloudflare::framework::response::ApiErrors;

    mod addition;

    #[test]
    fn delete_not_found_is_typed_for_idempotent_callers() {
        let error = map_cf_delete_error(
            "record-42",
            ApiFailure::Error(reqwest::StatusCode::NOT_FOUND, ApiErrors::default()),
        );

        assert!(matches!(error, DnsError::RecordNotFound(id) if id == "record-42"));
    }

    // ==================== Helper function tests ====================

    #[test]
    fn zone_candidates_are_longest_first() {
        assert_eq!(zone_candidates("example.com").unwrap(), vec!["example.com"]);
        assert_eq!(
            zone_candidates("Deep.Sub.Example.COM.").unwrap(),
            vec!["deep.sub.example.com", "sub.example.com", "example.com"]
        );
        // Multi-label public suffixes are probed through to the registrable
        // zone instead of being cut to the last two labels.
        assert_eq!(
            zone_candidates("app.example.co.uk").unwrap(),
            vec!["app.example.co.uk", "example.co.uk", "co.uk"]
        );
        assert_eq!(zone_candidates("localhost").unwrap(), vec!["localhost"]);
        for invalid in ["", ".", "a..example.com"] {
            assert!(matches!(
                zone_candidates(invalid),
                Err(DnsError::Validation(_))
            ));
        }
        let deep = format!("{}example.com", "a.".repeat(MAX_ZONE_LABELS));
        assert!(matches!(
            zone_candidates(&deep),
            Err(DnsError::Validation(_))
        ));
    }

    // ==================== Pagination completeness tests ====================

    fn info(per_page: u64, total_count: Option<u64>, total_pages: Option<u64>) -> PageInfo {
        PageInfo {
            per_page: Some(per_page),
            total_count,
            total_pages,
        }
    }

    #[test]
    fn page_info_parses_result_info() {
        let value = serde_json::json!({"page":1,"per_page":50,"count":50,"total_count":120,"total_pages":3});
        assert_eq!(
            PageInfo::from_result_info(Some(&value)),
            info(50, Some(120), Some(3))
        );
        assert_eq!(PageInfo::from_result_info(None), PageInfo::default());
    }

    #[test]
    fn more_pages_follows_reported_totals() {
        // Server clamped per_page to 50 although 100 was requested: a short
        // page must not end the listing while total_pages says more remain.
        assert!(more_pages("ctx", 1, 100, 50, 50, &info(50, Some(120), Some(3))).unwrap());
        assert!(more_pages("ctx", 2, 100, 50, 100, &info(50, Some(120), Some(3))).unwrap());
        assert!(!more_pages("ctx", 3, 100, 20, 120, &info(50, Some(120), Some(3))).unwrap());
        // Only total_count reported.
        assert!(more_pages("ctx", 1, 100, 50, 50, &info(50, Some(120), None)).unwrap());
        // No totals: fall back to the page size the server says it used.
        assert!(more_pages("ctx", 1, 100, 50, 50, &info(50, None, None)).unwrap());
        assert!(!more_pages("ctx", 1, 100, 49, 49, &info(50, None, None)).unwrap());
        assert!(!more_pages("ctx", 1, 100, 99, 99, &PageInfo::default()).unwrap());
        assert!(more_pages("ctx", 1, 100, 100, 100, &PageInfo::default()).unwrap());
        // Records added between pages may push the count above the total.
        assert!(!more_pages("ctx", 1, 100, 3, 3, &info(100, Some(2), Some(1))).unwrap());
    }

    #[test]
    fn more_pages_rejects_incomplete_results() {
        let short = more_pages(
            "zone example.com",
            2,
            100,
            10,
            110,
            &info(100, Some(150), Some(2)),
        )
        .unwrap_err();
        assert!(
            matches!(&short, DnsError::ApiError(m)
                if m.contains("zone example.com") && m.contains("150") && m.contains("110")),
            "{short}"
        );
        let empty = more_pages(
            "zone example.com",
            2,
            100,
            0,
            100,
            &info(100, Some(150), None),
        )
        .unwrap_err();
        assert!(matches!(empty, DnsError::ApiError(m) if m.contains("empty page 2")));
    }

    // ==================== Mocked API tests ====================

    use serde_json::json;
    use wiremock::{
        matchers::{method, path, query_param, query_param_is_missing},
        Mock, MockServer, ResponseTemplate,
    };

    fn mock_provider(server: &MockServer) -> CloudflareProvider {
        CloudflareProvider::with_environment(
            CloudflareCredentials {
                api_token: "test-token".into(),
                account_id: None,
            },
            Environment::Custom(format!("{}/", server.uri())),
        )
        .unwrap()
    }

    fn zone_json(id: &str, name: &str, status: &str) -> serde_json::Value {
        json!({
            "id": id, "name": name, "status": status, "type": "full",
            "account": {"id": "account-1", "name": "Test account"},
            "activated_on": "2024-01-01T00:00:00Z",
            "created_on": "2024-01-01T00:00:00Z",
            "modified_on": "2024-01-01T00:00:00Z",
            "development_mode": 0,
            "meta": {"custom_certificate_quota": 0, "page_rule_quota": 3, "phishing_detected": false},
            "name_servers": ["ns1.example.net", "ns2.example.net"],
            "owner": {"type": "user", "id": null, "email": null},
            "paused": false,
            "permissions": []
        })
    }

    fn record_json(id: &str, name: &str) -> serde_json::Value {
        json!({
            "id": id, "name": name, "type": "A", "content": "192.0.2.1",
            "ttl": 1, "proxied": false, "proxiable": true, "meta": {},
            "created_on": "2024-01-01T00:00:00Z", "modified_on": "2024-01-01T00:00:00Z"
        })
    }

    fn envelope(
        result: Vec<serde_json::Value>,
        result_info: serde_json::Value,
    ) -> serde_json::Value {
        json!({"success": true, "errors": [], "messages": [], "result": result, "result_info": result_info})
    }

    async fn mount_zone(server: &MockServer, name: &str, zones: Vec<serde_json::Value>) {
        let count = zones.len();
        Mock::given(method("GET"))
            .and(path("/zones"))
            .and(query_param("name", name))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
                zones,
                json!({"page":1,"per_page":50,"count":count,"total_count":count,"total_pages":1}),
            )))
            .mount(server)
            .await;
    }

    /// Each value has its own ID here: adding is a create, and no request
    /// touches the values already at the name.
    #[tokio::test]
    async fn adding_a_txt_value_next_to_others_only_creates() {
        let spf = "v=spf1 include:mail.example.net ~all";
        let txt = |id: &str, content: &str| {
            let mut record = record_json(id, "example.com");
            record["type"] = json!("TXT");
            record["content"] = json!(content);
            record
        };
        let request = || DnsRecordRequest {
            name: "@".into(),
            content: DnsRecordContent::TXT {
                content: spf.into(),
            },
            ttl: Some(300),
            proxied: false,
        };
        for (existing, creates) in [
            (vec!["\"site-verification=abc123\"", "other=def456"], 1),
            // Cloudflare returns TXT content with or without quotes.
            (
                vec![
                    "site-verification=abc123",
                    "\"v=spf1 include:mail.example.net ~all\"",
                ],
                0,
            ),
            (vec!["\"v=spf1 mx -all\""], 0),
        ] {
            let server = MockServer::start().await;
            mount_zone(
                &server,
                "example.com",
                vec![zone_json("zone-1", "example.com", "active")],
            )
            .await;
            let count = existing.len();
            let records = existing
                .iter()
                .enumerate()
                .map(|(index, content)| txt(&format!("theirs-{index}"), content))
                .collect();
            Mock::given(method("GET"))
                .and(path("/zones/zone-1/dns_records"))
                .and(query_param("type", "TXT"))
                .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
                    records,
                    json!({"page":1,"per_page":100,"count":count,"total_count":count,"total_pages":1}),
                )))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/zones/zone-1/dns_records"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "success": true, "errors": [], "messages": [], "result": txt("ours", spf)
                })))
                .expect(creates)
                .mount(&server)
                .await;

            let result = mock_provider(&server)
                .add_record_keeping_existing("example.com", request())
                .await;

            match creates {
                1 => assert!(matches!(result, Ok(RecordAddition::Added(_))), "{result:?}"),
                _ if existing.len() == 2 => assert!(
                    matches!(result, Ok(RecordAddition::AlreadyPresent(_))),
                    "{result:?}"
                ),
                _ => assert!(
                    matches!(result, Err(DnsError::RecordConflict { .. })),
                    "{result:?}"
                ),
            }
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests
                    .iter()
                    .all(|r| matches!(r.method.as_str(), "GET" | "POST")),
                "an existing record was written to"
            );
        }
    }

    /// A token Cloudflare rejects fails the connection test as invalid
    /// credentials that keep the HTTP status, so the failure is reported as
    /// an authentication problem rather than a generic connection failure.
    #[tokio::test]
    async fn a_rejected_token_fails_the_connection_test_as_invalid_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/zones"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "success": false,
                "errors": [{"code": 10000, "message": "Authentication error"}],
                "messages": [],
                "result": null
            })))
            .mount(&server)
            .await;
        let error = mock_provider(&server)
            .test_connection()
            .await
            .expect_err("a rejected token must fail the test");
        let DnsError::InvalidCredentials(message) = &error else {
            panic!("expected InvalidCredentials, got {error:?}");
        };
        assert!(message.contains("HTTP 401"), "{message}");
        assert_eq!(
            temps_core::telemetry::OperationFailureCode::classify(message),
            temps_core::telemetry::OperationFailureCode::Authentication
        );
        assert!(!message.contains("test-token"), "{message}");
    }

    /// Any other failure keeps the previous answer: the test did not pass.
    #[tokio::test]
    async fn an_unavailable_api_still_reports_a_failed_connection_test() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/zones"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        assert!(!mock_provider(&server).test_connection().await.unwrap());
    }

    #[tokio::test]
    async fn resolves_longest_matching_zone_including_multi_label_suffixes() {
        let server = MockServer::start().await;
        mount_zone(&server, "app.example.co.uk", vec![]).await;
        mount_zone(
            &server,
            "example.co.uk",
            vec![zone_json("zone-uk", "example.co.uk", "active")],
        )
        .await;
        let provider = mock_provider(&server);
        let zone = provider
            .get_zone("app.example.co.uk")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (zone.id.as_str(), zone.name.as_str()),
            ("zone-uk", "example.co.uk")
        );

        // A delegated sub-zone wins over its parent.
        mount_zone(
            &server,
            "sub.example.com",
            vec![zone_json("zone-sub", "sub.example.com", "active")],
        )
        .await;
        mount_zone(
            &server,
            "example.com",
            vec![zone_json("zone-parent", "example.com", "active")],
        )
        .await;
        let zone = provider.get_zone("sub.example.com").await.unwrap().unwrap();
        assert_eq!(zone.id, "zone-sub");

        // Nothing found anywhere.
        mount_zone(&server, "missing.example", vec![]).await;
        assert!(provider
            .get_zone("missing.example")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn ambiguous_zone_names_fail_closed() {
        let server = MockServer::start().await;
        mount_zone(
            &server,
            "example.com",
            vec![
                zone_json("zone-a", "example.com", "active"),
                zone_json("zone-b", "example.com", "active"),
            ],
        )
        .await;
        let error = mock_provider(&server)
            .get_zone("example.com")
            .await
            .unwrap_err();
        assert!(matches!(&error, DnsError::ApiError(m) if m.contains("2 zones named example.com")));

        // One active zone plus a stale pending copy resolves to the active one.
        let server = MockServer::start().await;
        mount_zone(
            &server,
            "example.com",
            vec![
                zone_json("zone-pending", "example.com", "pending"),
                zone_json("zone-active", "example.com", "active"),
            ],
        )
        .await;
        let zone = mock_provider(&server)
            .get_zone("example.com")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(zone.id, "zone-active");
    }

    #[tokio::test]
    async fn record_listing_follows_clamped_pages_and_rejects_short_totals() {
        let server = MockServer::start().await;
        mount_zone(
            &server,
            "example.com",
            vec![zone_json("zone-1", "example.com", "active")],
        )
        .await;
        // The server clamps per_page to 1 and reports two pages.
        for (page, id) in [("1", "rec-1"), ("2", "rec-2")] {
            Mock::given(method("GET"))
                .and(path("/zones/zone-1/dns_records"))
                .and(query_param("page", page))
                .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
                    vec![record_json(id, &format!("{id}.example.com"))],
                    json!({"page":page.parse::<u32>().unwrap(),"per_page":1,"count":1,"total_count":2,"total_pages":2}),
                )))
                .expect(1)
                .mount(&server)
                .await;
        }
        let records = mock_provider(&server)
            .list_records("example.com")
            .await
            .unwrap();
        assert_eq!(records.len(), 2);

        // A final page that leaves the reported total unmet is refused.
        let server = MockServer::start().await;
        mount_zone(
            &server,
            "example.com",
            vec![zone_json("zone-1", "example.com", "active")],
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/zones/zone-1/dns_records"))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
                vec![record_json("rec-1", "www.example.com")],
                json!({"page":1,"per_page":100,"count":1,"total_count":5,"total_pages":1}),
            )))
            .mount(&server)
            .await;
        let provider = mock_provider(&server);
        let error = provider
            .get_records("example.com", "www", DnsRecordType::A)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, DnsError::ApiError(m) if m.contains("www.example.com") && m.contains("reported 5")),
            "{error}"
        );
        assert!(provider.list_records("example.com").await.is_err());
    }

    // ==================== Status conversion tests ====================

    #[test]
    fn test_status_to_string() {
        assert_eq!(
            CloudflareProvider::status_to_string(&zones::zone::Status::Active),
            "active"
        );
        assert_eq!(
            CloudflareProvider::status_to_string(&zones::zone::Status::Pending),
            "pending"
        );
        assert_eq!(
            CloudflareProvider::status_to_string(&zones::zone::Status::Initializing),
            "initializing"
        );
        assert_eq!(
            CloudflareProvider::status_to_string(&zones::zone::Status::Moved),
            "moved"
        );
        assert_eq!(
            CloudflareProvider::status_to_string(&zones::zone::Status::Deleted),
            "deleted"
        );
        assert_eq!(
            CloudflareProvider::status_to_string(&zones::zone::Status::Deactivated),
            "deactivated"
        );
    }

    // ==================== Record lookup filter tests ====================

    fn cf_record(content: DnsRecordContent) -> DnsRecord {
        DnsRecord {
            id: Some("rec".to_string()),
            zone: "example.com".to_string(),
            name: "app".to_string(),
            fqdn: "app.example.com".to_string(),
            content,
            ttl: 1,
            proxied: true,
            metadata: HashMap::new(),
        }
    }

    #[test]
    fn test_list_params_send_type_without_placeholder_content_filter() {
        // Regression: a CNAME lookup used to send `type=CNAME&content=`, which
        // Cloudflare treats as "content equals the empty string", so an
        // existing record was never found and re-publishing collided (400).
        let params = ListRecordsByTypeParams {
            name: "app.example.com",
            record_type: CloudflareProvider::list_type_param(DnsRecordType::CNAME).unwrap(),
            page: 1,
            per_page: 100,
        };
        let query = serialize_query(&params).expect("query serializes");
        assert!(
            !query.contains("content"),
            "unexpected content filter: {query}"
        );
        assert!(query.contains("type=CNAME"), "{query}");
        assert!(query.contains("name=app.example.com"), "{query}");
        assert!(query.contains("page=1"), "{query}");
        assert!(query.contains("per_page=100"), "{query}");
    }

    #[test]
    fn test_list_type_param_refuses_unmodelled_types() {
        for record_type in [DnsRecordType::CAA, DnsRecordType::PTR] {
            let error = CloudflareProvider::list_type_param(record_type).unwrap_err();
            assert!(
                matches!(&error, DnsError::NotSupported(m) if m.contains(&record_type.to_string())),
                "{error}"
            );
        }
        assert_eq!(
            CloudflareProvider::list_type_param(DnsRecordType::AAAA).unwrap(),
            "AAAA"
        );
    }

    #[test]
    fn test_retain_record_type_keeps_only_requested_type() {
        let mut records = vec![
            cf_record(DnsRecordContent::CNAME {
                target: "tunnel.cfargotunnel.com".to_string(),
            }),
            cf_record(DnsRecordContent::TXT {
                content: "marker".to_string(),
            }),
            cf_record(DnsRecordContent::A {
                address: "1.2.3.4".to_string(),
            }),
        ];
        CloudflareProvider::retain_record_type(&mut records, DnsRecordType::CNAME);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].content.record_type(), DnsRecordType::CNAME);
    }

    #[tokio::test]
    async fn get_records_sends_no_content_filter_and_keeps_matches_across_pages() {
        // End to end: the first page holds only another record type, the
        // second holds the CNAME. Both requests must send `type` but omit
        // `content` (the placeholder filter that caused the 400), and the
        // client-side type guard must run after every page is read, not end
        // pagination early.
        let server = MockServer::start().await;
        mount_zone(
            &server,
            "example.com",
            vec![zone_json("zone-1", "example.com", "active")],
        )
        .await;
        let cname = json!({
            "id": "rec-cname", "name": "app.example.com", "type": "CNAME",
            "content": "tunnel.cfargotunnel.com",
            "ttl": 1, "proxied": true, "proxiable": true, "meta": {},
            "created_on": "2024-01-01T00:00:00Z", "modified_on": "2024-01-01T00:00:00Z"
        });
        for (page, record) in [("1", record_json("rec-a", "app.example.com")), ("2", cname)] {
            Mock::given(method("GET"))
                .and(path("/zones/zone-1/dns_records"))
                .and(query_param("name", "app.example.com"))
                .and(query_param("type", "CNAME"))
                .and(query_param("page", page))
                .and(query_param_is_missing("content"))
                .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
                    vec![record],
                    json!({"page":page.parse::<u32>().unwrap(),"per_page":1,"count":1,"total_count":2,"total_pages":2}),
                )))
                .expect(1)
                .mount(&server)
                .await;
        }

        let records = mock_provider(&server)
            .get_records("example.com", "app", DnsRecordType::CNAME)
            .await
            .unwrap();

        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].id.as_deref(), Some("rec-cname"));
        assert_eq!(records[0].content.record_type(), DnsRecordType::CNAME);
        // `expect(1)` on both pages is verified when `server` drops.
    }

    /// A CAA record the `cloudflare` crate cannot deserialize. Cloudflare only
    /// returns it when the request does not filter by type.
    fn caa_record_json() -> serde_json::Value {
        json!({
            "id": "rec-caa", "name": "app.example.com", "type": "CAA",
            "content": "0 issue \"letsencrypt.org\"",
            "ttl": 1, "proxied": false, "proxiable": false, "meta": {},
            "created_on": "2024-01-01T00:00:00Z", "modified_on": "2024-01-01T00:00:00Z"
        })
    }

    /// Serve `app.example.com` the way Cloudflare does: an unfiltered listing
    /// contains the CAA record (which the crate cannot parse), a `type=A`
    /// listing contains only `a_records`.
    async fn mount_name_with_caa(server: &MockServer, a_records: Vec<serde_json::Value>) {
        mount_zone(
            server,
            "example.com",
            vec![zone_json("zone-1", "example.com", "active")],
        )
        .await;
        let count = a_records.len();
        Mock::given(method("GET"))
            .and(path("/zones/zone-1/dns_records"))
            .and(query_param("name", "app.example.com"))
            .and(query_param("type", "A"))
            .and(query_param_is_missing("content"))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
                a_records,
                json!({"page":1,"per_page":100,"count":count,"total_count":count,"total_pages":1}),
            )))
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zones/zone-1/dns_records"))
            .and(query_param("name", "app.example.com"))
            .and(query_param_is_missing("type"))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope(
                vec![caa_record_json(), record_json("rec-a", "app.example.com")],
                json!({"page":1,"per_page":100,"count":2,"total_count":2,"total_pages":1}),
            )))
            .expect(0)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn get_records_finds_matching_record_beside_an_unmodelled_caa_record() {
        let server = MockServer::start().await;
        mount_name_with_caa(&server, vec![record_json("rec-a", "app.example.com")]).await;

        let records = mock_provider(&server)
            .get_records("example.com", "app", DnsRecordType::A)
            .await
            .unwrap();

        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].id.as_deref(), Some("rec-a"));
    }

    #[tokio::test]
    async fn get_records_is_empty_not_an_error_when_only_a_caa_record_exists() {
        let server = MockServer::start().await;
        mount_name_with_caa(&server, vec![]).await;

        let records = mock_provider(&server)
            .get_records("example.com", "app", DnsRecordType::A)
            .await
            .unwrap();

        assert!(records.is_empty(), "{records:?}");
    }

    #[tokio::test]
    async fn get_records_refuses_unmodelled_type_without_calling_the_api() {
        let server = MockServer::start().await;
        mount_zone(
            &server,
            "example.com",
            vec![zone_json("zone-1", "example.com", "active")],
        )
        .await;
        let error = mock_provider(&server)
            .get_records("example.com", "app", DnsRecordType::CAA)
            .await
            .unwrap_err();
        assert!(matches!(error, DnsError::NotSupported(_)), "{error}");
    }

    #[test]
    fn test_retain_record_type_no_match_is_empty() {
        let mut records = vec![cf_record(DnsRecordContent::TXT {
            content: "marker".to_string(),
        })];
        CloudflareProvider::retain_record_type(&mut records, DnsRecordType::CNAME);
        assert!(records.is_empty());
    }

    // ==================== to_cf_content tests ====================

    #[test]
    fn test_to_cf_content_a_record() {
        let content = DnsRecordContent::A {
            address: "1.2.3.4".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        assert!(matches!(cf_content, dns::dns::DnsContent::A { .. }));
    }

    #[test]
    fn test_to_cf_content_a_record_invalid_ip() {
        let content = DnsRecordContent::A {
            address: "not-an-ip".to_string(),
        };
        let result = CloudflareProvider::to_cf_content(&content);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DnsError::Validation(_)));
    }

    #[test]
    fn test_to_cf_content_aaaa_record() {
        let content = DnsRecordContent::AAAA {
            address: "2001:db8::1".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        assert!(matches!(cf_content, dns::dns::DnsContent::AAAA { .. }));
    }

    #[test]
    fn test_to_cf_content_aaaa_record_invalid_ip() {
        let content = DnsRecordContent::AAAA {
            address: "not-an-ipv6".to_string(),
        };
        let result = CloudflareProvider::to_cf_content(&content);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DnsError::Validation(_)));
    }

    #[test]
    fn test_to_cf_content_cname_record() {
        let content = DnsRecordContent::CNAME {
            target: "www.example.com".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        match cf_content {
            dns::dns::DnsContent::CNAME { content } => {
                assert_eq!(content, "www.example.com");
            }
            _ => panic!("Expected CNAME content"),
        }
    }

    #[test]
    fn test_to_cf_content_txt_record() {
        let content = DnsRecordContent::TXT {
            content: "v=spf1 include:_spf.google.com ~all".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        match cf_content {
            dns::dns::DnsContent::TXT { content } => {
                assert_eq!(content, "v=spf1 include:_spf.google.com ~all");
            }
            _ => panic!("Expected TXT content"),
        }
    }

    #[test]
    fn test_to_cf_content_txt_record_empty() {
        let content = DnsRecordContent::TXT {
            content: "".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        match cf_content {
            dns::dns::DnsContent::TXT { content } => {
                assert_eq!(content, "");
            }
            _ => panic!("Expected TXT content"),
        }
    }

    #[test]
    fn test_to_cf_content_mx_record() {
        let content = DnsRecordContent::MX {
            priority: 10,
            target: "mail.example.com".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        match cf_content {
            dns::dns::DnsContent::MX { priority, content } => {
                assert_eq!(priority, 10);
                assert_eq!(content, "mail.example.com");
            }
            _ => panic!("Expected MX content"),
        }
    }

    #[test]
    fn test_to_cf_content_mx_record_high_priority() {
        let content = DnsRecordContent::MX {
            priority: 65535,
            target: "backup.example.com".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        match cf_content {
            dns::dns::DnsContent::MX { priority, content } => {
                assert_eq!(priority, 65535);
                assert_eq!(content, "backup.example.com");
            }
            _ => panic!("Expected MX content"),
        }
    }

    #[test]
    fn test_to_cf_content_ns_record() {
        let content = DnsRecordContent::NS {
            nameserver: "ns1.example.com".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        match cf_content {
            dns::dns::DnsContent::NS { content } => {
                assert_eq!(content, "ns1.example.com");
            }
            _ => panic!("Expected NS content"),
        }
    }

    #[test]
    fn test_to_cf_content_srv_record() {
        let content = DnsRecordContent::SRV {
            priority: 10,
            weight: 5,
            port: 5060,
            target: "sip.example.com".to_string(),
        };
        let cf_content = CloudflareProvider::to_cf_content(&content).unwrap();
        match cf_content {
            dns::dns::DnsContent::SRV { content } => {
                assert_eq!(content, "10 5 5060 sip.example.com");
            }
            _ => panic!("Expected SRV content"),
        }
    }

    #[test]
    fn test_to_cf_content_caa_not_supported() {
        let content = DnsRecordContent::CAA {
            flags: 0,
            tag: "issue".to_string(),
            value: "letsencrypt.org".to_string(),
        };
        let result = CloudflareProvider::to_cf_content(&content);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DnsError::NotSupported(_)));
    }

    #[test]
    fn test_to_cf_content_ptr_not_supported() {
        let content = DnsRecordContent::PTR {
            target: "host.example.com".to_string(),
        };
        let result = CloudflareProvider::to_cf_content(&content);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), DnsError::NotSupported(_)));
    }

    // ==================== convert_cf_content tests ====================

    #[test]
    fn test_convert_cf_content_a_record() {
        let cf_content = dns::dns::DnsContent::A {
            content: std::net::Ipv4Addr::new(192, 0, 2, 1),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_some());
        if let Some(DnsRecordContent::A { address }) = result {
            assert_eq!(address, "192.0.2.1");
        } else {
            panic!("Expected A record");
        }
    }

    #[test]
    fn test_convert_cf_content_aaaa_record() {
        let cf_content = dns::dns::DnsContent::AAAA {
            content: "2001:db8::1".parse().unwrap(),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_some());
        if let Some(DnsRecordContent::AAAA { address }) = result {
            assert_eq!(address, "2001:db8::1");
        } else {
            panic!("Expected AAAA record");
        }
    }

    #[test]
    fn test_convert_cf_content_cname_record() {
        let cf_content = dns::dns::DnsContent::CNAME {
            content: "www.example.com".to_string(),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_some());
        if let Some(DnsRecordContent::CNAME { target }) = result {
            assert_eq!(target, "www.example.com");
        } else {
            panic!("Expected CNAME record");
        }
    }

    #[test]
    fn test_convert_cf_content_txt_record() {
        let cf_content = dns::dns::DnsContent::TXT {
            content: "v=spf1 -all".to_string(),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_some());
        if let Some(DnsRecordContent::TXT { content }) = result {
            assert_eq!(content, "v=spf1 -all");
        } else {
            panic!("Expected TXT record");
        }
    }

    #[test]
    fn test_convert_cf_content_mx_record() {
        let cf_content = dns::dns::DnsContent::MX {
            priority: 10,
            content: "mail.example.com".to_string(),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_some());
        if let Some(DnsRecordContent::MX { priority, target }) = result {
            assert_eq!(priority, 10);
            assert_eq!(target, "mail.example.com");
        } else {
            panic!("Expected MX record");
        }
    }

    #[test]
    fn test_convert_cf_content_ns_record() {
        let cf_content = dns::dns::DnsContent::NS {
            content: "ns1.example.com".to_string(),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_some());
        if let Some(DnsRecordContent::NS { nameserver }) = result {
            assert_eq!(nameserver, "ns1.example.com");
        } else {
            panic!("Expected NS record");
        }
    }

    #[test]
    fn test_convert_cf_content_srv_record() {
        let cf_content = dns::dns::DnsContent::SRV {
            content: "10 5 5060 sip.example.com".to_string(),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_some());
        if let Some(DnsRecordContent::SRV {
            priority,
            weight,
            port,
            target,
        }) = result
        {
            assert_eq!(priority, 10);
            assert_eq!(weight, 5);
            assert_eq!(port, 5060);
            assert_eq!(target, "sip.example.com");
        } else {
            panic!("Expected SRV record");
        }
    }

    #[test]
    fn test_convert_cf_content_srv_record_invalid_format() {
        // SRV with less than 4 parts should return None
        let cf_content = dns::dns::DnsContent::SRV {
            content: "10 5".to_string(),
        };
        let result = CloudflareProvider::convert_cf_content(&cf_content);
        assert!(result.is_none());
    }

    // ==================== Capabilities tests ====================

    #[test]
    fn test_cloudflare_credentials_creation() {
        let creds = CloudflareCredentials {
            api_token: "test_token".to_string(),
            account_id: Some("account123".to_string()),
        };

        assert_eq!(creds.api_token, "test_token");
        assert_eq!(creds.account_id, Some("account123".to_string()));
    }

    #[test]
    fn test_cloudflare_credentials_without_account_id() {
        let creds = CloudflareCredentials {
            api_token: "test_token".to_string(),
            account_id: None,
        };

        assert_eq!(creds.api_token, "test_token");
        assert!(creds.account_id.is_none());
    }

    // ==================== Provider instance tests ====================

    #[test]
    fn test_cloudflare_provider_creation_success() {
        let creds = CloudflareCredentials {
            api_token: "test_token_12345".to_string(),
            account_id: None,
        };

        let result = CloudflareProvider::new(creds);
        assert!(result.is_ok());
    }

    #[test]
    fn test_cloudflare_provider_type() {
        let creds = CloudflareCredentials {
            api_token: "test_token".to_string(),
            account_id: None,
        };
        let provider = CloudflareProvider::new(creds).unwrap();

        assert_eq!(provider.provider_type(), DnsProviderType::Cloudflare);
    }

    #[test]
    fn test_cloudflare_capabilities() {
        let creds = CloudflareCredentials {
            api_token: "test_token".to_string(),
            account_id: None,
        };
        let provider = CloudflareProvider::new(creds).unwrap();

        let caps = provider.capabilities();

        assert!(caps.a_record);
        assert!(caps.aaaa_record);
        assert!(caps.cname_record);
        assert!(caps.txt_record);
        assert!(caps.mx_record);
        assert!(caps.ns_record);
        assert!(caps.srv_record);
        assert!(!caps.caa_record); // Not directly supported by cloudflare crate
        assert!(caps.proxy); // Cloudflare supports proxying
        assert!(caps.auto_ssl);
        assert!(caps.wildcard);
        assert!(caps.flat_hostnames); // Cloudflare benefits from flat hostnames (Universal SSL)
    }

    // ==================== Round-trip conversion tests ====================

    #[test]
    fn test_a_record_roundtrip() {
        let original = DnsRecordContent::A {
            address: "192.0.2.1".to_string(),
        };

        let cf_content = CloudflareProvider::to_cf_content(&original).unwrap();
        let back = CloudflareProvider::convert_cf_content(&cf_content).unwrap();

        if let DnsRecordContent::A { address } = back {
            assert_eq!(address, "192.0.2.1");
        } else {
            panic!("Expected A record");
        }
    }

    #[test]
    fn test_aaaa_record_roundtrip() {
        let original = DnsRecordContent::AAAA {
            address: "2001:db8::1".to_string(),
        };

        let cf_content = CloudflareProvider::to_cf_content(&original).unwrap();
        let back = CloudflareProvider::convert_cf_content(&cf_content).unwrap();

        if let DnsRecordContent::AAAA { address } = back {
            assert_eq!(address, "2001:db8::1");
        } else {
            panic!("Expected AAAA record");
        }
    }

    #[test]
    fn test_txt_record_roundtrip() {
        let original = DnsRecordContent::TXT {
            content: "v=spf1 include:_spf.google.com ~all".to_string(),
        };

        let cf_content = CloudflareProvider::to_cf_content(&original).unwrap();
        let back = CloudflareProvider::convert_cf_content(&cf_content).unwrap();

        if let DnsRecordContent::TXT { content } = back {
            assert_eq!(content, "v=spf1 include:_spf.google.com ~all");
        } else {
            panic!("Expected TXT record");
        }
    }

    #[test]
    fn test_mx_record_roundtrip() {
        let original = DnsRecordContent::MX {
            priority: 10,
            target: "mail.example.com".to_string(),
        };

        let cf_content = CloudflareProvider::to_cf_content(&original).unwrap();
        let back = CloudflareProvider::convert_cf_content(&cf_content).unwrap();

        if let DnsRecordContent::MX { priority, target } = back {
            assert_eq!(priority, 10);
            assert_eq!(target, "mail.example.com");
        } else {
            panic!("Expected MX record");
        }
    }

    #[test]
    fn test_cname_record_roundtrip() {
        let original = DnsRecordContent::CNAME {
            target: "www.example.com".to_string(),
        };

        let cf_content = CloudflareProvider::to_cf_content(&original).unwrap();
        let back = CloudflareProvider::convert_cf_content(&cf_content).unwrap();

        if let DnsRecordContent::CNAME { target } = back {
            assert_eq!(target, "www.example.com");
        } else {
            panic!("Expected CNAME record");
        }
    }

    #[test]
    fn test_ns_record_roundtrip() {
        let original = DnsRecordContent::NS {
            nameserver: "ns1.example.com".to_string(),
        };

        let cf_content = CloudflareProvider::to_cf_content(&original).unwrap();
        let back = CloudflareProvider::convert_cf_content(&cf_content).unwrap();

        if let DnsRecordContent::NS { nameserver } = back {
            assert_eq!(nameserver, "ns1.example.com");
        } else {
            panic!("Expected NS record");
        }
    }
}
