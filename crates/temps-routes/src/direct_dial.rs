// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Dial a local container on its Docker network instead of its published port.
//!
//! A container this host runs is reachable two ways from the proxy: through the
//! port Docker published on the host (`127.0.0.1:<host port>`), which passes
//! every request through Docker's userland proxy or its NAT rules, or directly
//! at the container's own address on its Docker network. The direct address
//! skips that hop, which under load costs a large share of a CPU core and of
//! the throughput.
//!
//! The route table gives each local container backend a [`DirectDial`] slot.
//! A Docker watcher (in `temps-deployer`) fills it only after it has connected
//! to the address itself, and clears it as soon as Docker reports the
//! container stopped or left the network. The proxy reads the slot with one
//! atomic load per request and falls back to the published port whenever the
//! slot is empty, so a host whose container networks the proxy cannot reach
//! (Docker Desktop, a firewalled bridge) keeps working exactly as before.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bit marking a [`DirectDial`] slot as holding an address.
const PRESENT: u64 = 1 << 48;
/// The address part of a slot's value: `PRESENT | ipv4 << 16 | port`.
const ADDRESS_MASK: u64 = (1 << 49) - 1;
/// The generation, in the bits above the address, counts the times a slot
/// was cleared, so a probe that started before a clear cannot publish its
/// result after it.
const GENERATION_SHIFT: u32 = 49;

/// Docker accepts any unique prefix of a container ID; the route table and
/// Docker's events may carry the full ID or its short form. Slots are keyed on
/// the short form, which is what `docker ps` shows.
const SHORT_ID_LEN: usize = 12;

/// The short form of a Docker container ID.
pub fn short_container_id(id: &str) -> &str {
    id.get(..SHORT_ID_LEN).unwrap_or(id)
}

/// One container port's verified address on its Docker network.
#[derive(Debug)]
pub struct DirectDial {
    /// The generation in the high bits; below them `PRESENT | ipv4 << 16 |
    /// port`, or no address bits when nothing is verified.
    value: AtomicU64,
    created: Instant,
}

impl Default for DirectDial {
    fn default() -> Self {
        Self {
            value: AtomicU64::new(0),
            created: Instant::now(),
        }
    }
}

fn encode(address: SocketAddrV4) -> u64 {
    PRESENT | (u64::from(u32::from(*address.ip())) << 16) | u64::from(address.port())
}

/// `value` cleared, one generation later.
fn cleared(value: u64) -> u64 {
    ((value >> GENERATION_SHIFT).wrapping_add(1)) << GENERATION_SHIFT
}

/// A slot's state when a probe started: [`DirectDial::set_if_unchanged`]
/// publishes the probe's result only if the slot was not cleared since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectDialVersion(u64);

impl DirectDialVersion {
    /// The address the slot held in this version.
    pub fn address(self) -> Option<SocketAddrV4> {
        decode(self.0)
    }
}

fn decode(value: u64) -> Option<SocketAddrV4> {
    let value = value & ADDRESS_MASK;
    if value & PRESENT == 0 {
        return None;
    }
    // Truncation is the decoding: bits 16..48 are the address, 0..16 the port.
    let ip = Ipv4Addr::from((value >> 16) as u32);
    Some(SocketAddrV4::new(ip, value as u16))
}

impl DirectDial {
    /// The verified address, if any. One atomic load.
    pub fn get(&self) -> Option<SocketAddrV4> {
        decode(self.value.load(Ordering::Acquire))
    }

    /// The slot's state now, taken before looking an address up.
    pub fn version(&self) -> DirectDialVersion {
        DirectDialVersion(self.value.load(Ordering::Acquire))
    }

    /// Clear the slot unless it changed since `seen`, and return the version
    /// to publish against afterwards; `None` when it changed (it was cleared,
    /// or Docker reported something the caller has not seen).
    pub fn clear_if_unchanged(&self, seen: DirectDialVersion) -> Option<DirectDialVersion> {
        let next = cleared(seen.0);
        self.value
            .compare_exchange(seen.0, next, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| DirectDialVersion(next))
    }

    /// Record an address the caller connected to, unless the slot changed
    /// since `seen` (Docker reported the container stopped or moved, or a
    /// request failed on it). Returns whether it was recorded.
    pub fn set_if_unchanged(&self, seen: DirectDialVersion, address: SocketAddrV4) -> bool {
        let next = (seen.0 & !ADDRESS_MASK) | encode(address);
        self.value
            .compare_exchange(seen.0, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Record an address the caller connected to.
    pub fn set(&self, address: SocketAddrV4) {
        let _ = self
            .value
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some((value & !ADDRESS_MASK) | encode(address))
            });
    }

    /// Stop dialling directly until the address is verified again. Also
    /// invalidates every probe started before now.
    pub fn clear(&self) {
        let _ = self
            .value
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(cleared(value))
            });
    }

    /// Clear the slot if it still holds `address`, or holds nothing: a
    /// connect to it failed. Either way the generation advances, so a probe
    /// that started before the failure cannot publish the address after it.
    /// A different address the watcher verified since is kept.
    pub fn forget(&self, address: SocketAddrV4) {
        let _ = self
            .value
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                let held = value & ADDRESS_MASK;
                (held == encode(address) || held & PRESENT == 0).then(|| cleared(value))
            });
    }

    /// How long ago the route table first asked for this slot.
    pub fn age(&self) -> Duration {
        self.created.elapsed()
    }
}

/// A backend's direct-dial slot, with the published port the backend is
/// otherwise reached on: a request whose direct connect fails retries there.
#[derive(Debug, Clone)]
pub struct DirectBackend {
    pub slot: Arc<DirectDial>,
    pub published: SocketAddr,
}

/// The direct address a request was sent to, the slot it came from, and the
/// same replica's published port to retry on.
#[derive(Debug, Clone)]
pub struct DirectDialUsed {
    slot: Arc<DirectDial>,
    address: SocketAddrV4,
    published: SocketAddr,
}

impl DirectDialUsed {
    /// The slot's address, unless the request already failed to connect to it.
    pub fn pick(backend: &DirectBackend, avoid: &[String]) -> Option<Self> {
        let address = backend.slot.get()?;
        if !avoid.is_empty() && avoid.iter().any(|a| a.parse() == Ok(address)) {
            return None;
        }
        Some(Self {
            slot: backend.slot.clone(),
            address,
            published: backend.published,
        })
    }

    pub fn address(&self) -> SocketAddrV4 {
        self.address
    }

    /// The same replica's published port.
    pub fn published(&self) -> SocketAddr {
        self.published
    }

    /// A connect to the address failed: stop using it until the watcher
    /// verifies it again, so the following requests take the published port.
    pub fn connect_failed(&self) {
        self.slot.forget(self.address);
    }
}

/// A slot the route table holds, as the watcher sees it.
#[derive(Debug, Clone)]
pub struct WantedDirectDial {
    /// Short container ID.
    pub container_id: String,
    pub container_port: u16,
    pub slot: Arc<DirectDial>,
    /// The slot's state when [`DirectDialRegistry::wanted`] listed it, before
    /// the watcher looked the container up: what it verifies is published
    /// only if nothing cleared the slot since.
    pub version: DirectDialVersion,
}

/// Every [`DirectDial`] slot on this host, keyed by short container ID and
/// container port. Shared by the route table, which asks for slots when it
/// loads routes, and the Docker watcher, which fills and clears them.
///
/// Bounded by the local container ports the route table routes to: a slot no
/// route references any more is dropped by [`Self::prune`].
#[derive(Debug, Default)]
pub struct DirectDialRegistry {
    slots: parking_lot::Mutex<HashMap<(String, u16), Arc<DirectDial>>>,
    added: tokio::sync::Notify,
}

impl DirectDialRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The slot for `container_port` of `container_id`, created empty on first
    /// use. A new slot wakes the watcher so it is verified without waiting for
    /// its next pass. Called while loading routes, never per request.
    pub fn slot(&self, container_id: &str, container_port: u16) -> Arc<DirectDial> {
        let key = (short_container_id(container_id).to_string(), container_port);
        let mut slots = self.slots.lock();
        if let Some(slot) = slots.get(&key) {
            return slot.clone();
        }
        let slot = Arc::new(DirectDial::default());
        slots.insert(key, slot.clone());
        drop(slots);
        self.added.notify_one();
        slot
    }

    /// Every slot, for the watcher to verify.
    pub fn wanted(&self) -> Vec<WantedDirectDial> {
        self.slots
            .lock()
            .iter()
            .map(|((container_id, container_port), slot)| WantedDirectDial {
                container_id: container_id.clone(),
                container_port: *container_port,
                version: slot.version(),
                slot: slot.clone(),
            })
            .collect()
    }

    /// Clear every slot of a container Docker reports stopped or moved.
    pub fn clear_container(&self, container_id: &str) {
        let id = short_container_id(container_id);
        for ((slot_id, _), slot) in self.slots.lock().iter() {
            if slot_id == id {
                slot.clear();
            }
        }
    }

    /// Clear every slot: the watcher lost track of Docker and cannot tell which
    /// addresses still belong to their container.
    pub fn clear_all(&self) {
        for slot in self.slots.lock().values() {
            slot.clear();
        }
    }

    /// Drop the slots no route references any more whose container is not
    /// running. A slot a route still holds is kept, so the watcher fills the
    /// same slot when the container comes back.
    pub fn prune(&self, running: &HashSet<String>) {
        self.slots.lock().retain(|(container_id, _), slot| {
            Arc::strong_count(slot) > 1 || running.contains(container_id)
        });
    }

    /// Wait until the route table asks for a slot that did not exist.
    pub async fn slot_added(&self) {
        self.added.notified().await;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.slots.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddrV4 {
        s.parse().expect("test address")
    }

    #[test]
    fn a_slot_round_trips_an_address_and_starts_empty() {
        let slot = DirectDial::default();
        assert_eq!(slot.get(), None);
        for a in [
            "172.17.0.2:3000",
            "0.0.0.1:1",
            "255.255.255.255:65535",
            "10.0.0.9:0",
        ] {
            slot.set(addr(a));
            assert_eq!(slot.get(), Some(addr(a)));
        }
        slot.clear();
        assert_eq!(slot.get(), None);
    }

    #[test]
    fn forget_clears_only_the_address_that_failed() {
        let slot = DirectDial::default();
        slot.set(addr("172.18.0.5:8080"));
        slot.forget(addr("172.18.0.4:8080"));
        assert_eq!(slot.get(), Some(addr("172.18.0.5:8080")));
        slot.forget(addr("172.18.0.5:8080"));
        assert_eq!(slot.get(), None);
    }

    #[test]
    fn a_failed_connect_on_an_empty_slot_still_stops_an_older_probe() {
        let slot = DirectDial::default();
        slot.set(addr("172.18.0.5:8080"));
        let dialled = slot.get();
        // Another request already cleared the slot; a probe starts on it.
        slot.forget(addr("172.18.0.5:8080"));
        let probe_saw = slot.version();
        // The first request's connect fails after the probe started.
        slot.forget(dialled.unwrap());
        assert!(!slot.set_if_unchanged(probe_saw, addr("172.18.0.5:8080")));
        assert_eq!(slot.get(), None);
    }

    #[test]
    fn slots_are_shared_by_short_container_id_and_port() {
        let registry = DirectDialRegistry::new();
        let full = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let a = registry.slot(full, 3000);
        let b = registry.slot("0123456789ab", 3000);
        let other_port = registry.slot(full, 3001);
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &other_port));
        assert_eq!(registry.len(), 2);

        a.set(addr("172.17.0.2:3000"));
        other_port.set(addr("172.17.0.2:3001"));
        registry.clear_container(full);
        assert_eq!(a.get(), None);
        assert_eq!(other_port.get(), None);
    }

    #[test]
    fn clear_container_leaves_other_containers_alone() {
        let registry = DirectDialRegistry::new();
        let a = registry.slot("aaaaaaaaaaaa", 3000);
        let b = registry.slot("bbbbbbbbbbbb", 3000);
        a.set(addr("172.17.0.2:3000"));
        b.set(addr("172.17.0.3:3000"));
        registry.clear_container("aaaaaaaaaaaa");
        assert_eq!(a.get(), None);
        assert_eq!(b.get(), Some(addr("172.17.0.3:3000")));
        registry.clear_all();
        assert_eq!(b.get(), None);
    }

    #[test]
    fn prune_keeps_referenced_slots_and_running_containers() {
        let registry = DirectDialRegistry::new();
        let held = registry.slot("aaaaaaaaaaaa", 3000);
        drop(registry.slot("bbbbbbbbbbbb", 3000));
        drop(registry.slot("cccccccccccc", 3000));
        let running = HashSet::from(["cccccccccccc".to_string()]);
        registry.prune(&running);
        let left: HashSet<String> = registry
            .wanted()
            .into_iter()
            .map(|w| w.container_id)
            .collect();
        assert_eq!(
            left,
            HashSet::from(["aaaaaaaaaaaa".to_string(), "cccccccccccc".to_string()])
        );
        drop(held);
    }

    #[test]
    fn pick_skips_an_address_the_request_already_failed_on() {
        let slot = Arc::new(DirectDial::default());
        let backend = DirectBackend {
            slot: slot.clone(),
            published: "127.0.0.1:32768".parse().unwrap(),
        };
        assert!(DirectDialUsed::pick(&backend, &[]).is_none());
        slot.set(addr("172.17.0.2:3000"));
        let used = DirectDialUsed::pick(&backend, &["127.0.0.1:32768".to_string()])
            .expect("an untried address is used");
        assert_eq!(used.address(), addr("172.17.0.2:3000"));
        assert_eq!(used.published(), backend.published);
        assert!(DirectDialUsed::pick(&backend, &["172.17.0.2:3000".to_string()]).is_none());

        used.connect_failed();
        assert_eq!(slot.get(), None);
    }

    #[test]
    fn a_probe_started_before_a_clear_cannot_publish_its_result() {
        let slot = DirectDial::default();
        let seen = slot.version();
        // Docker reports the container stopped while the probe runs.
        slot.clear();
        assert!(!slot.set_if_unchanged(seen, addr("172.17.0.2:3000")));
        assert_eq!(slot.get(), None);

        // A probe started after the clear publishes.
        let seen = slot.version();
        assert!(slot.set_if_unchanged(seen, addr("172.17.0.2:3000")));
        assert_eq!(slot.get(), Some(addr("172.17.0.2:3000")));

        // A failed request forgetting the address invalidates it too.
        let seen = slot.version();
        slot.forget(addr("172.17.0.2:3000"));
        assert!(!slot.set_if_unchanged(seen, addr("172.17.0.2:3000")));
    }

    #[test]
    fn the_generation_wraps_without_touching_the_address() {
        let slot = DirectDial::default();
        for _ in 0..(1u32 << 15) + 3 {
            slot.clear();
        }
        let seen = slot.version();
        assert!(slot.set_if_unchanged(seen, addr("255.255.255.255:65535")));
        assert_eq!(slot.get(), Some(addr("255.255.255.255:65535")));
    }

    #[tokio::test]
    async fn a_new_slot_wakes_the_watcher_and_a_known_one_does_not() {
        let registry = DirectDialRegistry::new();
        let _slot = registry.slot("aaaaaaaaaaaa", 3000);
        tokio::time::timeout(Duration::from_secs(1), registry.slot_added())
            .await
            .expect("a new slot notifies");
        let _again = registry.slot("aaaaaaaaaaaa", 3000);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), registry.slot_added())
                .await
                .is_err(),
            "an existing slot does not notify"
        );
    }
}
