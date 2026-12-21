// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The address record a domain needs before an HTTP-01 challenge can pass:
//! `app.example.com A 203.0.113.10`, pointing the domain at this server.
//!
//! [`DomainAddressRecordService::plan`] says whether a configured DNS
//! provider can write it, and if not, why (no provider, no zone, outside the
//! provider's record scope, a provider that cannot write one record on its
//! own, no detectable public address, a wildcard).
//! [`DomainAddressRecordService::create`] writes it through
//! [`ManagedDnsRecordService::set_managed_record`], the ownership-guarded
//! path every routing record goes through (ADR-031): an existing A, AAAA or
//! CNAME record Temps does not own is never overwritten, and the refusal
//! names the record and what it holds now. There is no second A-record
//! writer here.
//!
//! The value is the server's own detected public address, never one the
//! client sends: whoever can call this can point the domain at this server,
//! not anywhere else.
//!
//! The record is DNS only unless the caller asks for a proxied one: Let's
//! Encrypt validates HTTP-01 over plain HTTP on port 80, and through a CDN
//! proxy that only works when the CDN passes `/.well-known/acme-challenge/`
//! to this server over HTTP.

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use temps_core::server_public_address::ServerPublicAddress;
use temps_dns::errors::DnsError;
use temps_dns::ownership::check_proxy_allowed;
use temps_dns::providers::{
    DnsProviderCapabilities, DnsRecord, DnsRecordContent, DnsRecordRequest, DnsRecordType,
    RecordScope,
};
use temps_dns::services::{DnsProviderService, ManagedDnsRecordService, OwnershipScope};
use temps_entities::domains;
use thiserror::Error;
use utoipa::ToSchema;

/// Where the console sends an operator to add or fix a DNS provider.
pub const DNS_PROVIDERS_SETUP_PATH: &str = "/dns-providers";

/// TTL of the address record: short, so a wrong value is corrected quickly.
const ADDRESS_RECORD_TTL: u32 = 300;

/// The zone a domain's address record would be written in, and the provider
/// that manages it.
#[derive(Debug, Clone)]
pub struct AddressZone {
    pub provider_id: i32,
    pub provider_name: String,
    pub provider_type: String,
    /// The provider zone (`example.com`), lowercase, no trailing dot.
    pub zone: String,
    /// The names this provider may touch, `None` for whole zones.
    pub record_scope: Option<RecordScope>,
    pub capabilities: DnsProviderCapabilities,
    /// The provider writes one record without rewriting the rest of the
    /// zone, which the ownership-guarded write requires (ADR-031).
    /// Namecheap (whole-zone writes) and Manual (no writes) do not.
    pub per_record_writes: bool,
}

/// What [`DomainAddressRecordService`] needs from DNS: which zone covers a
/// name, and the guarded write. Production uses [`ManagedAddressRecords`].
#[async_trait]
pub trait AddressRecordDns: Send + Sync {
    /// Whether any active DNS provider is configured.
    async fn has_active_provider(&self) -> Result<bool, DnsError>;
    /// The most specific verified, auto-managed zone covering `fqdn`.
    async fn zone_for(&self, fqdn: &str) -> Result<Option<AddressZone>, DnsError>;
    /// Write `request`, named relative to `zone`, through the
    /// ownership-guarded managed-record path. Refused with a conflict, before
    /// anything is written, when `fqdn` is no longer in `zone`.
    async fn write(
        &self,
        zone: &str,
        fqdn: &str,
        request: DnsRecordRequest,
        proxied: bool,
    ) -> Result<DnsRecord, DnsError>;
}

/// [`AddressRecordDns`] on the DNS plugin's services.
pub struct ManagedAddressRecords {
    providers: Arc<DnsProviderService>,
    records: Arc<ManagedDnsRecordService>,
}

impl ManagedAddressRecords {
    pub fn new(providers: Arc<DnsProviderService>, records: Arc<ManagedDnsRecordService>) -> Self {
        Self { providers, records }
    }
}

#[async_trait]
impl AddressRecordDns for ManagedAddressRecords {
    async fn has_active_provider(&self) -> Result<bool, DnsError> {
        Ok(!self.providers.list_active().await?.is_empty())
    }

    async fn zone_for(&self, fqdn: &str) -> Result<Option<AddressZone>, DnsError> {
        let Some((provider, managed)) = self.providers.find_provider_for_domain(fqdn).await? else {
            return Ok(None);
        };
        // Building the client decrypts its credentials; it makes no call.
        let instance = self.providers.create_provider_instance(&provider)?;
        Ok(Some(AddressZone {
            provider_id: provider.id,
            provider_name: provider.name.clone(),
            provider_type: provider.provider_type.clone(),
            zone: normalize(&managed.domain),
            record_scope: RecordScope::from_stored(provider.record_scope.as_deref()),
            capabilities: instance.capabilities(),
            per_record_writes: instance.lossless_per_record_writes(),
        }))
    }

    async fn write(
        &self,
        zone: &str,
        fqdn: &str,
        request: DnsRecordRequest,
        proxied: bool,
    ) -> Result<DnsRecord, DnsError> {
        // The generic scope, like a record added on the DNS records page:
        // the operator asked for this record, no workflow is bound to it.
        self.records
            .set_managed_record_in_zone(
                zone,
                fqdn,
                request,
                Some(proxied),
                OwnershipScope::default(),
            )
            .await
    }
}

#[derive(Debug, Error)]
pub enum AddressRecordError {
    #[error("Domain {domain} (ID {domain_id}) is a wildcard: an HTTP-01 challenge cannot validate it, so there is no address record to create. Use a DNS-01 challenge")]
    WildcardDomain { domain_id: i32, domain: String },

    #[error("No DNS provider is configured, so Temps cannot create the {record_type} record for {name}. Add one under DNS providers, or create the record at your DNS host")]
    NoDnsProvider { name: String, record_type: String },

    #[error("No DNS provider manages a zone containing {name} (looked for {looked_for}). Add the zone to a DNS provider, or create the {record_type} record at your DNS host")]
    NoManagedZone {
        name: String,
        record_type: String,
        looked_for: String,
    },

    #[error("DNS provider '{provider}' cannot write the {record_type} record for {name} in zone {zone}: {why}. Create the record at your DNS host, or manage the zone with a provider that writes one record at a time (e.g. Cloudflare, Route 53, PowerDNS)")]
    ProviderCannotWrite {
        name: String,
        record_type: String,
        provider: String,
        zone: String,
        why: &'static str,
    },

    #[error("This server's public address could not be detected, so Temps cannot tell what the address record for {name} should point at. Create the record at your DNS host")]
    PublicAddressUnknown { name: String },

    #[error(transparent)]
    Dns(#[from] DnsError),
}

/// Whether Temps can write a domain's address record through a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AddressRecordAvailability {
    /// A provider manages the zone and the name is in its scope.
    Ready,
    /// No active DNS provider is configured.
    NoProvider,
    /// Providers exist, but none manages a zone containing the name.
    NoZone,
    /// The provider that manages the zone may not touch this name.
    OutsideScope,
    /// The provider cannot write one record on its own: its API rewrites
    /// the whole zone (Namecheap), or it has none (Manual).
    ProviderCannotWrite,
    /// The server could not detect its public address.
    NoPublicAddress,
    /// A wildcard domain cannot use HTTP-01.
    Wildcard,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddressRecordProvider {
    pub id: i32,
    pub name: String,
    pub provider_type: String,
}

/// Whether the record can be proxied (a CDN in front, e.g. Cloudflare's
/// orange cloud), and what the console should say about it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddressRecordProxy {
    /// The provider can proxy this record.
    pub supported: bool,
    /// What Temps writes when the caller does not choose: always DNS only.
    pub default_proxied: bool,
    /// Why DNS only is the default, or why proxying is unavailable.
    pub note: Option<String>,
}

/// The address record a domain needs, and whether Temps can write it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddressRecordPlan {
    pub domain_id: i32,
    /// The record's fully qualified name: the domain.
    #[schema(example = "app.example.com")]
    pub name: String,
    /// `A` for an IPv4 server address, `AAAA` for IPv6.
    #[schema(example = "A")]
    pub record_type: String,
    /// The server's public address, `None` when it cannot be detected.
    #[schema(example = "203.0.113.10")]
    pub value: Option<String>,
    pub availability: AddressRecordAvailability,
    /// Why the record cannot be written automatically; `None` when ready.
    pub reason: Option<String>,
    /// Where to fix it in the console, when a setting would.
    pub setup_path: Option<String>,
    /// The provider that would write the record.
    pub provider: Option<AddressRecordProvider>,
    /// The provider zone the record would be written in.
    #[schema(example = "example.com")]
    pub zone: Option<String>,
    /// The provider's record scope; empty for whole zones.
    pub record_scope: Vec<String>,
    pub proxy: AddressRecordProxy,
}

/// The record Temps wrote.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddressRecordCreated {
    #[schema(example = "app.example.com")]
    pub name: String,
    #[schema(example = "A")]
    pub record_type: String,
    #[schema(example = "203.0.113.10")]
    pub value: String,
    pub proxied: bool,
    pub provider: AddressRecordProvider,
    #[schema(example = "example.com")]
    pub zone: String,
}

pub struct DomainAddressRecordService {
    dns: Arc<dyn AddressRecordDns>,
    public_address: Arc<dyn ServerPublicAddress>,
}

impl DomainAddressRecordService {
    pub fn new(
        dns: Arc<dyn AddressRecordDns>,
        public_address: Arc<dyn ServerPublicAddress>,
    ) -> Self {
        Self {
            dns,
            public_address,
        }
    }

    /// The address record `domain` needs and whether a provider can write it.
    pub async fn plan(&self, domain: &domains::Model) -> Result<AddressRecordPlan, DnsError> {
        Ok(self.resolve(domain).await?.plan)
    }

    /// Write the address record `domain` needs. `proxied` defaults to DNS
    /// only. Refused, with the reason [`Self::plan`] gives, unless the plan
    /// is [`AddressRecordAvailability::Ready`].
    pub async fn create(
        &self,
        domain: &domains::Model,
        proxied: Option<bool>,
    ) -> Result<AddressRecordCreated, AddressRecordError> {
        let Resolved { plan, zone, ip } = self.resolve(domain).await?;
        let (zone, ip) = match (plan.availability, zone, ip) {
            (AddressRecordAvailability::Ready, Some(zone), Some(ip)) => (zone, ip),
            (AddressRecordAvailability::Wildcard, _, _) => {
                return Err(AddressRecordError::WildcardDomain {
                    domain_id: domain.id,
                    domain: domain.domain.clone(),
                })
            }
            (AddressRecordAvailability::NoProvider, _, _) => {
                return Err(AddressRecordError::NoDnsProvider {
                    name: plan.name,
                    record_type: plan.record_type,
                })
            }
            (AddressRecordAvailability::NoZone, _, _) => {
                return Err(AddressRecordError::NoManagedZone {
                    looked_for: zone_candidates(&plan.name).join(", "),
                    name: plan.name,
                    record_type: plan.record_type,
                })
            }
            (AddressRecordAvailability::ProviderCannotWrite, Some(zone), _) => {
                return Err(cannot_write(&zone, &plan.name, &plan.record_type))
            }
            (AddressRecordAvailability::OutsideScope, Some(zone), _) => {
                return Err(DnsError::OutsideRecordScope {
                    operation: "create",
                    name: plan.name,
                    zone: zone.zone,
                    provider: zone.provider_name,
                    scope: plan.record_scope.join(", "),
                }
                .into())
            }
            _ => return Err(AddressRecordError::PublicAddressUnknown { name: plan.name }),
        };

        let relative = relative_name(&plan.name, &zone.zone);
        let proxied = proxied.unwrap_or(plan.proxy.default_proxied);
        if proxied {
            check_proxy_allowed(
                &zone.capabilities,
                &zone.provider_name,
                &zone.zone,
                &relative,
            )?;
        }
        let content = match ip {
            IpAddr::V4(address) => DnsRecordContent::A {
                address: address.to_string(),
            },
            IpAddr::V6(address) => DnsRecordContent::AAAA {
                address: address.to_string(),
            },
        };
        let record = self
            .dns
            .write(
                &zone.zone,
                &plan.name,
                DnsRecordRequest {
                    name: relative,
                    content,
                    ttl: Some(ADDRESS_RECORD_TTL),
                    proxied,
                },
                proxied,
            )
            .await?;

        Ok(AddressRecordCreated {
            name: plan.name,
            record_type: record.content.record_type().to_string(),
            value: record.content.to_value_string(),
            proxied: record.proxied,
            provider: AddressRecordProvider {
                id: zone.provider_id,
                name: zone.provider_name,
                provider_type: zone.provider_type,
            },
            zone: zone.zone,
        })
    }

    async fn resolve(&self, domain: &domains::Model) -> Result<Resolved, DnsError> {
        let name = normalize(&domain.domain);
        let ip = self.public_address.detected_public_ip().await;
        let record_type = match ip {
            Some(IpAddr::V6(_)) => DnsRecordType::AAAA,
            _ => DnsRecordType::A,
        }
        .to_string();
        let mut plan = AddressRecordPlan {
            domain_id: domain.id,
            name: name.clone(),
            record_type: record_type.clone(),
            value: ip.map(|ip| ip.to_string()),
            availability: AddressRecordAvailability::Ready,
            reason: None,
            setup_path: None,
            provider: None,
            zone: None,
            record_scope: Vec::new(),
            proxy: AddressRecordProxy {
                supported: false,
                default_proxied: false,
                note: None,
            },
        };

        if domain.is_wildcard || domain.domain.trim().starts_with("*.") {
            plan.availability = AddressRecordAvailability::Wildcard;
            plan.reason = Some(
                AddressRecordError::WildcardDomain {
                    domain_id: domain.id,
                    domain: domain.domain.clone(),
                }
                .to_string(),
            );
            return Ok(Resolved {
                plan,
                zone: None,
                ip,
            });
        }

        let Some(zone) = self.dns.zone_for(&name).await? else {
            if self.dns.has_active_provider().await? {
                plan.availability = AddressRecordAvailability::NoZone;
                plan.reason = Some(
                    AddressRecordError::NoManagedZone {
                        name: name.clone(),
                        record_type,
                        looked_for: zone_candidates(&name).join(", "),
                    }
                    .to_string(),
                );
            } else {
                plan.availability = AddressRecordAvailability::NoProvider;
                plan.reason = Some(
                    AddressRecordError::NoDnsProvider {
                        name: name.clone(),
                        record_type,
                    }
                    .to_string(),
                );
            }
            plan.setup_path = Some(DNS_PROVIDERS_SETUP_PATH.to_string());
            return Ok(Resolved {
                plan,
                zone: None,
                ip,
            });
        };

        plan.provider = Some(AddressRecordProvider {
            id: zone.provider_id,
            name: zone.provider_name.clone(),
            provider_type: zone.provider_type.clone(),
        });
        plan.zone = Some(zone.zone.clone());
        plan.record_scope = zone
            .record_scope
            .as_ref()
            .map(|scope| scope.entries().to_vec())
            .unwrap_or_default();
        plan.proxy = proxy_option(&zone, &relative_name(&name, &zone.zone));

        if let Some(scope) = zone.record_scope.as_ref().filter(|s| !s.covers(&name)) {
            plan.availability = AddressRecordAvailability::OutsideScope;
            plan.reason = Some(
                DnsError::OutsideRecordScope {
                    operation: "create",
                    name: name.clone(),
                    zone: zone.zone.clone(),
                    provider: zone.provider_name.clone(),
                    scope: scope.describe(),
                }
                .to_string(),
            );
            plan.setup_path = Some(format!("{DNS_PROVIDERS_SETUP_PATH}/{}", zone.provider_id));
        } else if !zone.per_record_writes {
            plan.availability = AddressRecordAvailability::ProviderCannotWrite;
            plan.reason = Some(cannot_write(&zone, &name, &record_type).to_string());
            plan.proxy = AddressRecordProxy {
                supported: false,
                default_proxied: false,
                note: None,
            };
        } else if ip.is_none() {
            plan.availability = AddressRecordAvailability::NoPublicAddress;
            plan.reason =
                Some(AddressRecordError::PublicAddressUnknown { name: name.clone() }.to_string());
        }

        Ok(Resolved {
            plan,
            zone: Some(zone),
            ip,
        })
    }
}

/// Why `zone`'s provider cannot write `name` itself.
fn cannot_write(zone: &AddressZone, name: &str, record_type: &str) -> AddressRecordError {
    let why = if zone.provider_type == "manual" {
        "it is a manual provider, with no API Temps can write through"
    } else {
        "its API can only rewrite the whole zone, so writing this record would also rewrite every other record in it and could drop ones it cannot represent"
    };
    AddressRecordError::ProviderCannotWrite {
        name: name.to_string(),
        record_type: record_type.to_string(),
        provider: zone.provider_name.clone(),
        zone: zone.zone.clone(),
        why,
    }
}

struct Resolved {
    plan: AddressRecordPlan,
    zone: Option<AddressZone>,
    ip: Option<IpAddr>,
}

/// Why the challenge record defaults to DNS only when it can be proxied.
const PROXY_CHALLENGE_NOTE: &str = "Let's Encrypt checks the HTTP-01 challenge over plain HTTP on port 80. Through the provider's proxy that only works if it passes /.well-known/acme-challenge/ to this server over HTTP (no redirect to HTTPS before a certificate exists), so the record is DNS only by default. You can proxy it once the certificate is issued.";

fn proxy_option(zone: &AddressZone, relative: &str) -> AddressRecordProxy {
    if !zone.capabilities.proxy {
        return AddressRecordProxy {
            supported: false,
            default_proxied: false,
            note: None,
        };
    }
    match check_proxy_allowed(
        &zone.capabilities,
        &zone.provider_name,
        &zone.zone,
        relative,
    ) {
        Ok(()) => AddressRecordProxy {
            supported: true,
            default_proxied: false,
            note: Some(PROXY_CHALLENGE_NOTE.to_string()),
        },
        Err(error) => AddressRecordProxy {
            supported: false,
            default_proxied: false,
            note: Some(error.to_string()),
        },
    }
}

fn normalize(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// `name` relative to `zone`: `@` at the apex. Both normalized.
fn relative_name(name: &str, zone: &str) -> String {
    if name == zone {
        return "@".to_string();
    }
    name.strip_suffix(zone)
        .and_then(|head| head.strip_suffix('.'))
        .filter(|head| !head.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| name.to_string())
}

/// The zones a provider could hold `name` in, most specific first, without
/// the top-level domain: `app.apps.example.com` → `app.apps.example.com`,
/// `apps.example.com`, `example.com`.
fn zone_candidates(name: &str) -> Vec<String> {
    let labels: Vec<&str> = name.split('.').filter(|l| !l.is_empty()).collect();
    (0..labels.len().saturating_sub(1))
        .map(|start| labels[start..].join("."))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::sync::Mutex;

    const SERVER_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 10);

    struct FixedAddress(Option<IpAddr>);

    #[async_trait]
    impl ServerPublicAddress for FixedAddress {
        async fn detected_public_ip(&self) -> Option<IpAddr> {
            self.0
        }
    }

    /// A zone at one provider, holding records by (relative name, type).
    /// Its write follows the managed-record contract the service relies on:
    /// an existing record at the name is refused with the conflict
    /// `ManagedDnsRecordService` returns, naming the record and its value.
    struct FakeDns {
        providers: bool,
        zone: Option<AddressZone>,
        records: Mutex<HashMap<(String, String), DnsRecord>>,
        fail_writes: bool,
        writes: Mutex<Vec<(String, DnsRecordRequest, bool)>>,
        /// The zone each write was planned in.
        planned_zones: Mutex<Vec<String>>,
        /// The zone the name resolves to at write time, when a managed zone
        /// was added or removed after the plan.
        zone_at_write: Option<String>,
    }

    impl FakeDns {
        fn cloudflare(zone: &str, scope: Option<&[&str]>) -> Self {
            Self {
                providers: true,
                zone: Some(AddressZone {
                    provider_id: 7,
                    provider_name: "Cloudflare".into(),
                    provider_type: "cloudflare".into(),
                    zone: zone.into(),
                    record_scope: scope.and_then(|s| RecordScope::parse(s).unwrap()),
                    capabilities: DnsProviderCapabilities {
                        a_record: true,
                        aaaa_record: true,
                        cname_record: true,
                        txt_record: true,
                        proxy: true,
                        ..Default::default()
                    },
                    per_record_writes: true,
                }),
                records: Mutex::new(HashMap::new()),
                fail_writes: false,
                writes: Mutex::new(Vec::new()),
                planned_zones: Mutex::new(Vec::new()),
                zone_at_write: None,
            }
        }

        fn without_zone(providers: bool) -> Self {
            Self {
                providers,
                zone: None,
                ..Self::cloudflare("example.com", None)
            }
        }

        fn with_record(self, name: &str, content: DnsRecordContent) -> Self {
            let record_type = content.record_type().to_string();
            self.records.lock().unwrap().insert(
                (name.into(), record_type),
                DnsRecord {
                    id: Some(format!("{name}-existing")),
                    zone: "example.com".into(),
                    name: name.into(),
                    fqdn: format!("{name}.example.com"),
                    content,
                    ttl: 300,
                    proxied: false,
                    metadata: HashMap::new(),
                },
            );
            self
        }
    }

    #[async_trait]
    impl AddressRecordDns for FakeDns {
        async fn has_active_provider(&self) -> Result<bool, DnsError> {
            Ok(self.providers)
        }

        async fn zone_for(&self, _fqdn: &str) -> Result<Option<AddressZone>, DnsError> {
            Ok(self.zone.clone())
        }

        async fn write(
            &self,
            zone: &str,
            fqdn: &str,
            request: DnsRecordRequest,
            proxied: bool,
        ) -> Result<DnsRecord, DnsError> {
            self.planned_zones.lock().unwrap().push(zone.into());
            // `set_managed_record_in_zone`'s contract: a name planned in one
            // zone is not written in another.
            if let Some(now) = self.zone_at_write.as_ref().filter(|now| *now != zone) {
                return Err(DnsError::RecordConflict {
                    domain: now.clone(),
                    name: request.name.clone(),
                    record_type: request.content.record_type().to_string(),
                    reason: format!("{fqdn} is now in zone {now}, not {zone} as planned"),
                });
            }
            self.writes
                .lock()
                .unwrap()
                .push((fqdn.into(), request.clone(), proxied));
            if self.fail_writes {
                return Err(DnsError::ApiError("Cloudflare API returned 500".into()));
            }
            let records = self.records.lock().unwrap();
            for record_type in ["A", "AAAA", "CNAME"] {
                if let Some(existing) = records.get(&(request.name.clone(), record_type.into())) {
                    return Err(DnsError::RecordConflict {
                        domain: "example.com".into(),
                        name: request.name.clone(),
                        record_type: request.content.record_type().to_string(),
                        reason: format!(
                            "an existing record with this name ({}) is not managed by temps, and temps never overwrites a record it does not manage",
                            existing.content.to_value_string()
                        ),
                    });
                }
            }
            Ok(DnsRecord {
                id: Some("new".into()),
                zone: "example.com".into(),
                name: request.name.clone(),
                fqdn: fqdn.into(),
                content: request.content,
                ttl: request.ttl.unwrap_or(300),
                proxied,
                metadata: HashMap::new(),
            })
        }
    }

    fn domain(name: &str) -> domains::Model {
        domains::Model {
            id: 42,
            domain: name.into(),
            certificate: None,
            private_key: None,
            expiration_time: None,
            last_renewed: None,
            status: "challenge_requested".into(),
            dns_challenge_token: None,
            dns_challenge_value: None,
            http_challenge_token: None,
            http_challenge_key_authorization: None,
            last_error: None,
            last_error_type: None,
            is_wildcard: false,
            verification_method: "http-01".into(),
            on_demand_backoff_until: None,
            on_demand_failure_streak: 0,
            on_demand_last_failure_at: None,
            failure_cause: None,
            superseded_at: None,
            superseded_by_id: None,
            original_domain: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn service(dns: FakeDns, ip: Option<IpAddr>) -> (DomainAddressRecordService, Arc<FakeDns>) {
        let dns = Arc::new(dns);
        (
            DomainAddressRecordService::new(dns.clone(), Arc::new(FixedAddress(ip))),
            dns,
        )
    }

    fn server_ip() -> Option<IpAddr> {
        Some(IpAddr::V4(SERVER_IP))
    }

    #[tokio::test]
    async fn creates_the_a_record_dns_only_by_default() {
        let (service, dns) = service(FakeDns::cloudflare("example.com", None), server_ip());

        let created = service
            .create(&domain("app.apps.example.com"), None)
            .await
            .unwrap();

        assert_eq!(created.name, "app.apps.example.com");
        assert_eq!(created.record_type, "A");
        assert_eq!(created.value, "203.0.113.10");
        assert!(!created.proxied);
        assert_eq!(created.zone, "example.com");
        assert_eq!(created.provider.id, 7);
        let writes = dns.writes.lock().unwrap();
        let (fqdn, request, proxied) = &writes[0];
        assert_eq!(fqdn, "app.apps.example.com");
        assert_eq!(request.name, "app.apps");
        assert_eq!(
            request.content,
            DnsRecordContent::A {
                address: "203.0.113.10".into()
            }
        );
        assert!(!proxied);
    }

    #[tokio::test]
    async fn a_proxied_record_is_written_when_asked_and_allowed() {
        let (service, dns) = service(FakeDns::cloudflare("example.com", None), server_ip());

        let created = service
            .create(&domain("App.Example.com."), Some(true))
            .await
            .unwrap();

        assert!(created.proxied);
        assert_eq!(dns.writes.lock().unwrap()[0].1.name, "app");
    }

    #[tokio::test]
    async fn proxying_a_name_below_the_free_certificate_is_refused_before_writing() {
        let (service, dns) = service(FakeDns::cloudflare("example.com", None), server_ip());

        let error = service
            .create(&domain("app.apps.example.com"), Some(true))
            .await
            .unwrap_err();

        assert!(
            matches!(
                error,
                AddressRecordError::Dns(DnsError::ProxiedDepthUnsupported { .. })
            ),
            "{error:?}"
        );
        assert!(dns.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_ipv6_server_address_gets_an_aaaa_record() {
        let ip: IpAddr = "2001:db8::10".parse().unwrap();
        let (service, _) = service(FakeDns::cloudflare("example.com", None), Some(ip));

        let created = service
            .create(&domain("app.example.com"), None)
            .await
            .unwrap();

        assert_eq!(created.record_type, "AAAA");
        assert_eq!(created.value, "2001:db8::10");
    }

    #[tokio::test]
    async fn a_name_outside_the_provider_scope_is_refused_with_the_record_and_scope() {
        let (service, dns) = service(
            FakeDns::cloudflare("example.com", Some(&["apps.example.com"])),
            server_ip(),
        );

        let plan = service.plan(&domain("evilapps.example.com")).await.unwrap();
        assert_eq!(plan.availability, AddressRecordAvailability::OutsideScope);
        assert_eq!(plan.record_scope, vec!["apps.example.com".to_string()]);
        assert_eq!(plan.setup_path.as_deref(), Some("/dns-providers/7"));
        let reason = plan.reason.unwrap();
        assert!(reason.contains("'evilapps.example.com'"), "{reason}");
        assert!(reason.contains("apps.example.com"), "{reason}");

        let error = service
            .create(&domain("evilapps.example.com"), None)
            .await
            .unwrap_err();
        match error {
            AddressRecordError::Dns(DnsError::OutsideRecordScope {
                operation,
                name,
                scope,
                ..
            }) => {
                assert_eq!(operation, "create");
                assert_eq!(name, "evilapps.example.com");
                assert_eq!(scope, "apps.example.com");
            }
            other => panic!("expected OutsideRecordScope, got {other:?}"),
        }
        assert!(dns.writes.lock().unwrap().is_empty());
    }

    /// A provider that rewrites the whole zone (Namecheap) or has no API
    /// (Manual) cannot take the ownership-guarded write: the plan says so,
    /// naming the provider and record, instead of offering a create that
    /// would fail, and create refuses without writing.
    #[tokio::test]
    async fn a_provider_that_cannot_write_one_record_is_reported_not_offered() {
        for (provider_type, why) in [("namecheap", "whole zone"), ("manual", "manual provider")] {
            let mut dns = FakeDns::cloudflare("example.com", None);
            if let Some(zone) = dns.zone.as_mut() {
                zone.provider_name = "Example DNS".into();
                zone.provider_type = provider_type.into();
                zone.per_record_writes = false;
            }
            let (service, dns) = service(dns, server_ip());

            let plan = service.plan(&domain("app.example.com")).await.unwrap();
            assert_eq!(
                plan.availability,
                AddressRecordAvailability::ProviderCannotWrite,
                "{provider_type}"
            );
            assert!(!plan.proxy.supported);
            let reason = plan.reason.unwrap();
            for expected in ["'Example DNS'", "A record for app.example.com", why] {
                assert!(reason.contains(expected), "{expected}: {reason}");
            }

            let error = service
                .create(&domain("app.example.com"), None)
                .await
                .unwrap_err();
            assert!(
                matches!(error, AddressRecordError::ProviderCannotWrite { .. }),
                "{error:?}"
            );
            assert!(dns.writes.lock().unwrap().is_empty());
        }
    }

    /// The record name is relative to the zone the plan found, and the
    /// write is told that zone: if the name has moved to another zone since
    /// (one was added or removed), nothing is written under a name that
    /// would now mean a different record.
    #[tokio::test]
    async fn the_write_is_bound_to_the_zone_the_name_was_planned_in() {
        let (planned, dns) = service(FakeDns::cloudflare("example.com", None), server_ip());
        planned
            .create(&domain("myapp.apps.example.com"), None)
            .await
            .unwrap();
        assert_eq!(
            *dns.planned_zones.lock().unwrap(),
            vec!["example.com".to_string()]
        );
        assert_eq!(dns.writes.lock().unwrap()[0].1.name, "myapp.apps");

        let moved = FakeDns {
            zone_at_write: Some("apps.example.com".into()),
            ..FakeDns::cloudflare("example.com", None)
        };
        let (moved, dns) = service(moved, server_ip());
        let error = moved
            .create(&domain("myapp.apps.example.com"), None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                AddressRecordError::Dns(DnsError::RecordConflict { .. })
            ),
            "{error:?}"
        );
        assert!(dns.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_name_inside_the_provider_scope_is_written() {
        let (service, dns) = service(
            FakeDns::cloudflare("example.com", Some(&["apps.example.com"])),
            server_ip(),
        );

        let plan = service.plan(&domain("app.apps.example.com")).await.unwrap();
        assert_eq!(plan.availability, AddressRecordAvailability::Ready);
        service
            .create(&domain("app.apps.example.com"), None)
            .await
            .unwrap();
        assert_eq!(dns.writes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_existing_record_temps_does_not_own_is_a_conflict_naming_its_value() {
        let (service, _) = service(
            FakeDns::cloudflare("example.com", None).with_record(
                "app",
                DnsRecordContent::A {
                    address: "198.51.100.7".into(),
                },
            ),
            server_ip(),
        );

        let error = service
            .create(&domain("app.example.com"), None)
            .await
            .unwrap_err();

        assert!(
            matches!(
                error,
                AddressRecordError::Dns(DnsError::RecordConflict { .. })
            ),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("'app'"), "{message}");
        assert!(message.contains("198.51.100.7"), "{message}");
    }

    #[tokio::test]
    async fn a_provider_error_is_returned_as_is() {
        let mut dns = FakeDns::cloudflare("example.com", None);
        dns.fail_writes = true;
        let (service, _) = service(dns, server_ip());

        let error = service
            .create(&domain("app.example.com"), None)
            .await
            .unwrap_err();

        assert!(
            matches!(error, AddressRecordError::Dns(DnsError::ApiError(_))),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn no_provider_points_to_the_dns_providers_page() {
        let (service, dns) = service(FakeDns::without_zone(false), server_ip());

        let plan = service.plan(&domain("app.example.com")).await.unwrap();
        assert_eq!(plan.availability, AddressRecordAvailability::NoProvider);
        assert_eq!(plan.setup_path.as_deref(), Some("/dns-providers"));
        assert!(plan
            .reason
            .unwrap()
            .contains("No DNS provider is configured"));

        let error = service
            .create(&domain("app.example.com"), None)
            .await
            .unwrap_err();
        assert!(matches!(error, AddressRecordError::NoDnsProvider { .. }));
        assert!(dns.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn no_managed_zone_says_which_zones_were_looked_for() {
        let (service, _) = service(FakeDns::without_zone(true), server_ip());

        let plan = service.plan(&domain("app.apps.example.com")).await.unwrap();
        assert_eq!(plan.availability, AddressRecordAvailability::NoZone);
        let reason = plan.reason.unwrap();
        assert!(
            reason.contains("looked for app.apps.example.com, apps.example.com, example.com"),
            "{reason}"
        );

        let error = service
            .create(&domain("app.apps.example.com"), None)
            .await
            .unwrap_err();
        assert!(matches!(error, AddressRecordError::NoManagedZone { .. }));
    }

    #[tokio::test]
    async fn an_undetected_public_address_is_refused_without_writing() {
        let (service, dns) = service(FakeDns::cloudflare("example.com", None), None);

        let plan = service.plan(&domain("app.example.com")).await.unwrap();
        assert_eq!(
            plan.availability,
            AddressRecordAvailability::NoPublicAddress
        );
        assert_eq!(plan.value, None);

        let error = service
            .create(&domain("app.example.com"), None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            AddressRecordError::PublicAddressUnknown { .. }
        ));
        assert!(dns.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_wildcard_domain_has_no_http01_address_record() {
        let (service, dns) = service(FakeDns::cloudflare("example.com", None), server_ip());
        let mut wildcard = domain("*.example.com");
        wildcard.is_wildcard = true;

        let plan = service.plan(&wildcard).await.unwrap();
        assert_eq!(plan.availability, AddressRecordAvailability::Wildcard);
        let error = service.create(&wildcard, None).await.unwrap_err();
        assert!(matches!(error, AddressRecordError::WildcardDomain { .. }));
        assert!(dns.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_plan_explains_the_dns_only_default_and_the_depth_limit() {
        let (service, _) = service(FakeDns::cloudflare("example.com", None), server_ip());

        let shallow = service.plan(&domain("app.example.com")).await.unwrap();
        assert!(shallow.proxy.supported);
        assert!(!shallow.proxy.default_proxied);
        assert!(shallow
            .proxy
            .note
            .unwrap()
            .contains("/.well-known/acme-challenge/"));

        let deep = service.plan(&domain("app.apps.example.com")).await.unwrap();
        assert!(!deep.proxy.supported);
        assert!(deep.proxy.note.is_some());
    }

    #[test]
    fn relative_names_and_zone_candidates() {
        assert_eq!(relative_name("example.com", "example.com"), "@");
        assert_eq!(
            relative_name("app.apps.example.com", "example.com"),
            "app.apps"
        );
        assert_eq!(
            zone_candidates("app.apps.example.com"),
            vec!["app.apps.example.com", "apps.example.com", "example.com"]
        );
        assert!(zone_candidates("localhost").is_empty());
    }
}
