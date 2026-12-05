// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The control plane's cluster resolver, for the PostgreSQL containers the
//! control plane runs itself (ADR-024).
//!
//! A worker's agent gives every service container its node's resolver, and
//! the control plane gives it to the cluster members it runs. A standalone
//! PostgreSQL on the control plane was left on Docker's embedded DNS, which
//! does not answer `*.temps.local`. Its WAL-G reaches a managed object store
//! on a worker only by that store's overlay name: the mesh lockdown drops a
//! container's connections to another node's address, on the control plane
//! as on workers. So the container needs the resolver too.
//!
//! `temps serve` fills one slot with the resolver's address while cluster DNS
//! is enabled and the resolver answers, and registers it here once. Every
//! path that creates or recreates a local PostgreSQL container reads it here,
//! so a recreate on any path keeps the resolver, the way
//! `temps_network::overlay_name::current()` is read. In a process that never
//! registers a slot (a worker's agent), nothing changes.

use std::net::IpAddr;
use std::sync::{Arc, RwLock};

/// The control plane's resolver address, empty while cluster DNS is off or
/// the resolver does not answer. Same shape as `temps_node_dns::OverlayDnsSlot`.
pub type ResolverSlot = Arc<RwLock<Option<IpAddr>>>;

/// Search domain of a container that uses the cluster resolver.
pub const CLUSTER_DNS_SEARCH: &str = "temps.local";

static REGISTERED: RwLock<Option<ResolverSlot>> = RwLock::new(None);

/// Register the slot `temps serve` keeps the resolver's address in.
pub fn register(slot: ResolverSlot) {
    match REGISTERED.write() {
        Ok(mut registered) => *registered = Some(slot),
        Err(poisoned) => *poisoned.into_inner() = Some(slot),
    }
}

/// DNS servers for a PostgreSQL container created on this host now: the
/// cluster resolver, or `None` (Docker's embedded DNS) when there is none.
pub fn local_container_dns() -> Option<Vec<String>> {
    let slot = match REGISTERED.read() {
        Ok(registered) => registered.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }?;
    let resolver = match slot.read() {
        Ok(resolver) => *resolver,
        Err(poisoned) => *poisoned.into_inner(),
    };
    container_dns(resolver)
}

/// DNS servers for a container given the resolver's address. Pure.
pub fn container_dns(resolver: Option<IpAddr>) -> Option<Vec<String>> {
    resolver.map(|resolver| vec![resolver.to_string()])
}

/// Point `host_config` at `dns`, with the cluster search domain, when there
/// is a resolver; leave it on Docker's embedded DNS otherwise.
pub fn apply_to_host_config(
    host_config: &mut bollard::models::HostConfig,
    dns: Option<Vec<String>>,
) {
    if let Some(dns) = dns {
        host_config.dns_search = Some(vec![CLUSTER_DNS_SEARCH.to_string()]);
        host_config.dns = Some(dns);
    }
}

/// Whether a container created with `host_config` lacks the resolver `dns`
/// it would get now. DNS is fixed at creation, so only a recreate adds it.
/// Only a missing resolver counts: a container that has one while there is
/// none now (cluster DNS turned off, or the resolver briefly not answering)
/// is left alone rather than recreated.
pub fn missing_resolver(host_config: &bollard::models::HostConfig, dns: Option<&[String]>) -> bool {
    let Some(dns) = dns else {
        return false;
    };
    let current = host_config.dns.as_deref().unwrap_or_default();
    !dns.iter().all(|server| current.contains(server))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_uses_the_resolver_only_when_there_is_one() {
        let resolver: IpAddr = "172.18.0.1".parse().expect("address");
        assert_eq!(
            container_dns(Some(resolver)),
            Some(vec!["172.18.0.1".to_string()])
        );
        assert_eq!(container_dns(None), None);

        let mut host_config = bollard::models::HostConfig::default();
        apply_to_host_config(&mut host_config, None);
        assert_eq!(host_config.dns, None);
        assert_eq!(host_config.dns_search, None);

        apply_to_host_config(&mut host_config, container_dns(Some(resolver)));
        assert_eq!(host_config.dns, Some(vec!["172.18.0.1".to_string()]));
        assert_eq!(
            host_config.dns_search,
            Some(vec!["temps.local".to_string()])
        );
    }

    /// A container created before the resolver was given to local
    /// PostgreSQL containers is recreated to get it; one that has it, or a
    /// host without a resolver now, is left alone.
    #[test]
    fn only_a_missing_resolver_asks_for_a_recreate() {
        let dns = vec!["172.18.0.1".to_string()];
        let embedded = bollard::models::HostConfig::default();
        assert!(missing_resolver(&embedded, Some(&dns)));
        assert!(!missing_resolver(&embedded, None));

        let with_resolver = bollard::models::HostConfig {
            dns: Some(dns.clone()),
            ..Default::default()
        };
        assert!(!missing_resolver(&with_resolver, Some(&dns)));
        assert!(
            !missing_resolver(&with_resolver, None),
            "a resolver that stopped answering does not recreate the database"
        );

        let elsewhere = bollard::models::HostConfig {
            dns: Some(vec!["10.0.0.53".to_string()]),
            ..Default::default()
        };
        assert!(missing_resolver(&elsewhere, Some(&dns)));
    }

    #[test]
    fn a_registered_slot_is_read_as_it_changes() {
        let slot: ResolverSlot = Arc::new(RwLock::new(None));
        register(Arc::clone(&slot));
        assert_eq!(local_container_dns(), None);
        if let Ok(mut resolver) = slot.write() {
            *resolver = Some("172.18.0.1".parse().expect("address"));
        }
        assert_eq!(local_container_dns(), Some(vec!["172.18.0.1".to_string()]));
    }
}
