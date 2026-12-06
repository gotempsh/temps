// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! [`NetworkManager`] — orchestrates the full per-node networking lifecycle.
//!
//! On Linux, it drives `crate::linux` to manipulate the kernel data plane.
//! On non-Linux it returns [`NetworkError::UnsupportedPlatform`] so the same
//! crate can be linked into the workspace and exercised for unit tests.

use crate::config::{NetworkConfig, NodeAlloc, Peer};
use crate::error::NetworkError;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{info, instrument};
use uuid::Uuid;

/// High-level coordinator for the worker-side network plumbing.
///
/// Construction is cheap and does no I/O; call [`Self::bootstrap`] once on
/// startup, then [`Self::reconcile_peers`] whenever the control plane pushes
/// a new peer list.
///
/// `NetworkManager` is `Send + Sync + Clone` (cheap clone, behaves like
/// `Arc`) so it can be shared across tasks.
#[derive(Clone)]
pub struct NetworkManager {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for NetworkManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkManager")
            .field("bridge_name", &self.inner.config.bridge_name)
            .field(
                "docker_network_name",
                &self.inner.config.docker_network_name,
            )
            .finish_non_exhaustive()
    }
}

struct Inner {
    config: NetworkConfig,
    /// Held by bootstrap, reconcile and teardown from the moment they read
    /// the recorded state until they commit what they applied, so those
    /// calls run one at a time: an overlapping call reads the state the
    /// kernel actually has, never one a concurrent apply is about to change.
    /// Nothing on that path calls back into the manager.
    state: Mutex<State>,
}

/// The kernel work a reconcile drives: [`LinuxKernel`] in production; tests
/// substitute a fake to run reconciles against each other.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
trait Dataplane {
    /// The peers to lay out routed ([`crate::linux::observe_layout`]).
    fn observe_layout(
        &self,
        config: &NetworkConfig,
        peers: &[Peer],
        previously: &HashSet<Uuid>,
    ) -> impl Future<Output = HashSet<Uuid>> + Send;

    /// Apply the diff from `current` to `desired`
    /// ([`crate::linux::reconcile_peers`]).
    fn reconcile(
        &self,
        config: &NetworkConfig,
        alloc: &NodeAlloc,
        current: (&[Peer], &HashSet<Uuid>),
        desired: (&[Peer], &HashSet<Uuid>),
    ) -> impl Future<Output = crate::Result<bool>> + Send;

    /// Rewrite after a partial apply ([`crate::linux::repair_peers`]).
    fn repair(
        &self,
        config: &NetworkConfig,
        alloc: &NodeAlloc,
        seen: &[Peer],
        desired: &[Peer],
        routed: &HashSet<Uuid>,
    ) -> impl Future<Output = crate::Result<()>> + Send;
}

#[cfg(target_os = "linux")]
struct LinuxKernel;

#[cfg(target_os = "linux")]
impl Dataplane for LinuxKernel {
    fn observe_layout(
        &self,
        config: &NetworkConfig,
        peers: &[Peer],
        previously: &HashSet<Uuid>,
    ) -> impl Future<Output = HashSet<Uuid>> + Send {
        crate::linux::observe_layout(config, peers, previously)
    }

    fn reconcile(
        &self,
        config: &NetworkConfig,
        alloc: &NodeAlloc,
        current: (&[Peer], &HashSet<Uuid>),
        desired: (&[Peer], &HashSet<Uuid>),
    ) -> impl Future<Output = crate::Result<bool>> + Send {
        crate::linux::reconcile_peers(config, alloc, current, desired)
    }

    fn repair(
        &self,
        config: &NetworkConfig,
        alloc: &NodeAlloc,
        seen: &[Peer],
        desired: &[Peer],
        routed: &HashSet<Uuid>,
    ) -> impl Future<Output = crate::Result<()>> + Send {
        crate::linux::repair_peers(config, alloc, seen, desired, routed)
    }
}

#[derive(Default)]
struct State {
    /// `Some` after a successful bootstrap.
    alloc: Option<NodeAlloc>,
    /// Last peer list we successfully reconciled to.
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
        )
    )]
    peers: Vec<Peer>,
    /// Last successful firewall installation or drift check. Peer polling is
    /// frequent, but spawning `nft` on every unchanged poll would create
    /// needless production load.
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
        )
    )]
    last_firewall_check: Option<Instant>,
    /// Peers whose kernel state may be half-written: everything involved in
    /// an apply that failed part-way. Non-empty means the next reconcile
    /// repairs in full, even for a peer list equal to `peers`, which a diff
    /// against `peers` alone would take for a no-op.
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
        )
    )]
    unsettled: Vec<Peer>,
    /// Peers this node routes through their gateway: those seen with the
    /// bridge MAC of the routed layout (`crate::overlay_unicast`). The rest
    /// keep the bridged layout an earlier version expects.
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
        )
    )]
    routed: HashSet<Uuid>,
}

/// What a reconcile has to do.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
enum Step {
    /// Nothing changed and nothing is due.
    Skip,
    /// Apply the diff from the recorded peers.
    Diff,
    /// An earlier apply failed part-way: remove whatever any of these peers
    /// may have left and install the desired set in full.
    Repair { seen: Vec<Peer> },
}

#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
fn next_step(
    state: &State,
    desired: &[Peer],
    routed: &HashSet<Uuid>,
    firewall_check_due: bool,
) -> Step {
    if !state.unsettled.is_empty() {
        return Step::Repair {
            seen: kernel_may_hold(state),
        };
    }
    if state.peers == desired && state.routed == *routed && !firewall_check_due {
        return Step::Skip;
    }
    Step::Diff
}

/// After a failed apply from `state.peers` towards `attempted`, any of
/// those peers' entries may be on the kernel, half-written.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
fn record_failure(state: &mut State, attempted: &[Peer]) {
    state.unsettled = union(&kernel_may_hold(state), attempted);
}

/// The peers whose entries the kernel may hold: the recorded ones, and those
/// of any apply that failed part-way. A bootstrap or a repair removes what
/// of them is no longer wanted, which is what lets it clear `unsettled`.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
fn kernel_may_hold(state: &State) -> Vec<Peer> {
    union(&state.unsettled, &state.peers)
}

/// Commit the outcome of a bootstrap towards `peers`, which removed what
/// [`kernel_may_hold`] held and is not in `peers`. A failure may come
/// after kernel work (a replaced VXLAN device without its peer entries), so
/// it is recorded like a failed reconcile: the next reconcile repairs in
/// full even for a peer list equal to the recorded one. Validation errors
/// never reach this, as they come before any kernel work.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
fn commit_bootstrap(
    state: &mut State,
    alloc: NodeAlloc,
    peers: Vec<Peer>,
    applied: crate::Result<HashSet<Uuid>>,
) -> crate::Result<()> {
    match applied {
        Ok(routed) => {
            state.alloc = Some(alloc);
            state.peers = peers;
            state.routed = routed;
            state.unsettled.clear();
            state.last_firewall_check = Some(Instant::now());
            Ok(())
        }
        Err(error) => {
            record_failure(state, &peers);
            Err(error)
        }
    }
}

/// The routed confirmations recorded in `state` that still hold for
/// `peers`: only for a peer whose gateway is unchanged
/// ([`crate::overlay_unicast::confirmations_to_carry`]).
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
fn carried_confirmations(state: &State, peers: &[Peer]) -> HashSet<Uuid> {
    crate::overlay_unicast::confirmations_to_carry(&state.peers, &state.routed, peers)
}

/// `a` followed by the peers of `b` not already in it.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
fn union(a: &[Peer], b: &[Peer]) -> Vec<Peer> {
    let mut all = a.to_vec();
    for peer in b {
        if !all.contains(peer) {
            all.push(peer.clone());
        }
    }
    all
}

#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
    )
)]
const FIREWALL_DRIFT_CHECK_INTERVAL: Duration = Duration::from_secs(60);

impl NetworkManager {
    /// Construct without doing any I/O. The config is validated immediately.
    pub fn new(config: NetworkConfig) -> crate::Result<Self> {
        config.validate()?;
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(State::default()),
            }),
        })
    }

    /// View the current configuration. Useful for diagnostics endpoints.
    pub fn config(&self) -> &NetworkConfig {
        &self.inner.config
    }

    /// Bring the node onto the overlay.
    ///
    /// Idempotent: calling twice with the same args is safe; calling with
    /// changed args returns [`NetworkError::InterfaceConflict`] rather than
    /// silently mutating state — operators should explicitly tear down
    /// first.
    #[instrument(level = "info", skip_all, fields(node = %alloc.node_id, cidr = %alloc.compute_cidr))]
    pub async fn bootstrap(&self, alloc: NodeAlloc, peers: Vec<Peer>) -> crate::Result<()> {
        self.inner.config.validate_with(&alloc, &peers)?;

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (&alloc, &peers);
            return Err(NetworkError::UnsupportedPlatform {
                target: std::env::consts::OS,
            });
        }

        #[cfg(target_os = "linux")]
        {
            // Held until the outcome is committed (see `Inner::state`).
            let mut state = self.inner.state.lock().await;
            let seen = kernel_may_hold(&state);
            let carried = carried_confirmations(&state, &peers);
            let applied =
                crate::linux::bootstrap(&self.inner.config, &alloc, &seen, &peers, &carried).await;
            commit_bootstrap(&mut state, alloc, peers, applied)?;
            info!("network manager bootstrapped");
            Ok(())
        }
    }

    /// Apply a new peer list, computing the minimum diff against the last
    /// successfully reconciled state. Returns `Ok(true)` when at least one
    /// kernel mutation happened, `Ok(false)` for a no-op.
    #[instrument(level = "info", skip_all, fields(peers = peers.len()))]
    pub async fn reconcile_peers(&self, peers: Vec<Peer>) -> crate::Result<bool> {
        #[cfg(not(target_os = "linux"))]
        {
            let alloc = {
                let state = self.inner.state.lock().await;
                state.alloc.clone().ok_or(NetworkError::InvalidConfig {
                    reason: "reconcile_peers called before bootstrap".into(),
                })?
            };
            self.inner.config.validate_with(&alloc, &peers)?;
            return Err(NetworkError::UnsupportedPlatform {
                target: std::env::consts::OS,
            });
        }

        #[cfg(target_os = "linux")]
        self.reconcile_with(&LinuxKernel, peers).await
    }

    /// [`Self::reconcile_peers`] against `kernel`. The state lock is held
    /// from the read of the recorded peers and layout to the commit of what
    /// was applied (see `Inner::state`).
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "the overlay is driven only on Linux; elsewhere only the tests use this"
        )
    )]
    async fn reconcile_with<D: Dataplane>(
        &self,
        kernel: &D,
        peers: Vec<Peer>,
    ) -> crate::Result<bool> {
        let config = &self.inner.config;
        let mut state = self.inner.state.lock().await;
        let alloc = state.alloc.clone().ok_or(NetworkError::InvalidConfig {
            reason: "reconcile_peers called before bootstrap".into(),
        })?;
        config.validate_with(&alloc, &peers)?;

        let carried = carried_confirmations(&state, &peers);
        let routed = kernel.observe_layout(config, &peers, &carried).await;
        let due = state
            .last_firewall_check
            .is_none_or(|checked| checked.elapsed() >= FIREWALL_DRIFT_CHECK_INTERVAL);
        let applied = match next_step(&state, &peers, &routed, due) {
            Step::Skip => return Ok(false),
            Step::Diff => {
                kernel
                    .reconcile(
                        config,
                        &alloc,
                        (&state.peers, &state.routed),
                        (&peers, &routed),
                    )
                    .await
            }
            Step::Repair { seen } => kernel
                .repair(config, &alloc, &seen, &peers, &routed)
                .await
                .map(|()| true),
        };
        match applied {
            Ok(changed) => {
                if !state.unsettled.is_empty() {
                    info!(
                        peers = peers.len(),
                        "repaired the overlay after an apply that failed part-way"
                    );
                }
                state.peers = peers;
                state.routed = routed;
                state.unsettled.clear();
                state.last_firewall_check = Some(Instant::now());
                Ok(changed)
            }
            Err(error) => {
                record_failure(&mut state, &peers);
                Err(error)
            }
        }
    }

    /// Tear down everything this manager set up. Idempotent.
    #[instrument(level = "info", skip_all)]
    pub async fn teardown(&self) -> crate::Result<()> {
        #[cfg(not(target_os = "linux"))]
        {
            return Err(NetworkError::UnsupportedPlatform {
                target: std::env::consts::OS,
            });
        }

        #[cfg(target_os = "linux")]
        {
            // Held until the state is cleared (see `Inner::state`).
            let mut state = self.inner.state.lock().await;
            crate::linux::teardown(&self.inner.config).await?;
            state.alloc = None;
            state.peers.clear();
            state.unsettled.clear();
            state.routed.clear();
            state.last_firewall_check = None;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_validates_config() {
        let mut cfg = NetworkConfig::default();
        cfg.bridge_name.clear();
        let err = NetworkManager::new(cfg).unwrap_err();
        assert!(matches!(err, NetworkError::InvalidConfig { .. }));
    }

    fn peer(id: u128, cidr: &str, underlay: &str) -> Peer {
        Peer {
            node_id: uuid::Uuid::from_u128(id),
            compute_cidr: cidr.parse().unwrap(),
            underlay_address: underlay.parse().unwrap(),
        }
    }

    #[test]
    fn an_unchanged_peer_list_is_skipped_until_the_firewall_check_is_due() {
        let state = State {
            peers: vec![peer(2, "10.244.2.0/24", "192.0.2.12")],
            ..State::default()
        };
        let same = state.peers.clone();
        assert_eq!(next_step(&state, &same, &HashSet::new(), false), Step::Skip);
        assert_eq!(next_step(&state, &same, &HashSet::new(), true), Step::Diff);
        assert_eq!(next_step(&state, &[], &HashSet::new(), false), Step::Diff);
    }

    #[test]
    fn a_peer_newly_seen_routed_is_not_skipped() {
        let p = peer(2, "10.244.2.0/24", "192.0.2.12");
        let state = State {
            peers: vec![p.clone()],
            ..State::default()
        };
        let routed: HashSet<Uuid> = [p.node_id].into_iter().collect();
        assert_eq!(
            next_step(&state, std::slice::from_ref(&p), &routed, false),
            Step::Diff
        );
    }

    #[test]
    fn after_a_failed_apply_an_equal_snapshot_repairs_everything_involved() {
        let kept = peer(2, "10.244.2.0/24", "192.0.2.12");
        let added = peer(3, "10.244.3.0/24", "192.0.2.13");
        let mut state = State {
            peers: vec![kept.clone()],
            ..State::default()
        };
        // Adding `added` failed part-way; the control plane then sends the
        // old list again, which a diff against `peers` calls a no-op.
        record_failure(&mut state, &[kept.clone(), added.clone()]);
        assert_eq!(
            next_step(&state, std::slice::from_ref(&kept), &HashSet::new(), false),
            Step::Repair {
                seen: vec![kept.clone(), added.clone()]
            }
        );

        // A second failure widens what has to be repaired.
        let other = peer(4, "10.244.4.0/24", "192.0.2.14");
        record_failure(&mut state, std::slice::from_ref(&other));
        assert_eq!(state.unsettled, vec![kept.clone(), added, other]);
    }

    fn node_alloc() -> NodeAlloc {
        NodeAlloc {
            node_id: uuid::Uuid::from_u128(1),
            compute_cidr: "10.244.1.0/24".parse().unwrap(),
            bridge_address: "10.244.1.1".parse().unwrap(),
            underlay_address: "192.0.2.11".parse().unwrap(),
        }
    }

    #[test]
    fn a_failed_repeat_bootstrap_makes_the_next_equal_reconcile_repair() {
        let p = peer(2, "10.244.2.0/24", "192.0.2.12");
        let routed: HashSet<Uuid> = [p.node_id].into_iter().collect();
        let mut state = State::default();
        commit_bootstrap(
            &mut state,
            node_alloc(),
            vec![p.clone()],
            Ok(routed.clone()),
        )
        .expect("first bootstrap");
        assert_eq!(
            next_step(&state, std::slice::from_ref(&p), &routed, false),
            Step::Skip
        );

        // The repeat bootstrap replaced the VXLAN device and then failed:
        // the error is returned as it was, and the next reconcile with the
        // same peers rewrites them in full instead of skipping.
        let error = commit_bootstrap(
            &mut state,
            node_alloc(),
            vec![p.clone()],
            Err(NetworkError::InvalidConfig {
                reason: "injected".into(),
            }),
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected"), "{error}");
        assert_eq!(
            next_step(&state, std::slice::from_ref(&p), &routed, false),
            Step::Repair {
                seen: vec![p.clone()]
            }
        );

        // A later successful bootstrap settles it.
        commit_bootstrap(
            &mut state,
            node_alloc(),
            vec![p.clone()],
            Ok(routed.clone()),
        )
        .expect("bootstrap again");
        assert!(state.unsettled.is_empty());
        assert_eq!(
            next_step(&state, std::slice::from_ref(&p), &routed, false),
            Step::Skip
        );
    }

    #[test]
    fn a_bootstrap_after_a_failed_add_removes_what_the_add_left() {
        use crate::overlay_unicast::{self, Devices};
        let devices = Devices {
            bridge: "br-temps0",
            vxlan: "vxlan-temps0",
        };
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        let routed: HashSet<Uuid> = [a.node_id].into_iter().collect();
        let mut state = State::default();
        commit_bootstrap(
            &mut state,
            node_alloc(),
            vec![a.clone()],
            Ok(routed.clone()),
        )
        .expect("bootstrap with A");
        // A reconcile adding B failed after writing B's entries and route.
        record_failure(&mut state, &[a.clone(), b.clone()]);

        // The next bootstrap, with A alone, is planned against everything
        // the kernel may hold, so it removes B's route, unicast entries and
        // broadcast entry before reinstalling A.
        let seen = kernel_may_hold(&state);
        let plan: Vec<String> = overlay_unicast::repair(
            devices,
            Some("10.244.1.1".parse().unwrap()),
            &seen,
            std::slice::from_ref(&a),
            &routed,
        )
        .iter()
        .map(ToString::to_string)
        .collect();
        let b_mac = overlay_unicast::bridge_mac(b.compute_cidr).to_string();
        for removal in [
            "ip route del 10.244.3.0/24 dev br-temps0".to_string(),
            format!("bridge fdb delete {b_mac} dev vxlan-temps0 master"),
            format!("bridge fdb delete {b_mac} dev vxlan-temps0 self"),
            "bridge fdb delete 00:00:00:00:00:00 dev vxlan-temps0 dst 192.0.2.13".to_string(),
        ] {
            assert!(
                plan.contains(&removal),
                "the bootstrap removes `{removal}`: {plan:#?}"
            );
        }
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("del") && line.contains("10.244.2.")),
            "A is kept: {plan:#?}"
        );

        // Having removed them, the bootstrap settles the state.
        commit_bootstrap(
            &mut state,
            node_alloc(),
            vec![a.clone()],
            Ok(routed.clone()),
        )
        .expect("bootstrap with A again");
        assert!(state.unsettled.is_empty());
        assert_eq!(
            next_step(&state, std::slice::from_ref(&a), &routed, false),
            Step::Skip
        );
    }

    #[test]
    fn a_peer_on_a_new_subnet_loses_its_routed_confirmation() {
        let p = peer(2, "10.244.2.0/24", "192.0.2.12");
        let state = State {
            peers: vec![p.clone()],
            routed: [p.node_id].into_iter().collect(),
            ..State::default()
        };
        assert_eq!(
            carried_confirmations(&state, std::slice::from_ref(&p)),
            state.routed
        );
        let resubnetted = peer(2, "10.244.9.0/24", "192.0.2.12");
        assert!(carried_confirmations(&state, &[resubnetted]).is_empty());
    }

    /// A kernel that holds a layout, takes `slow_for` peer lists slowly to
    /// observe, and flags any apply whose "before" is not what it holds.
    #[derive(Default)]
    struct FakeKernel {
        routed: std::sync::Mutex<HashSet<Uuid>>,
        slow_for: usize,
        stale_before: std::sync::atomic::AtomicBool,
    }

    impl Dataplane for FakeKernel {
        async fn observe_layout(
            &self,
            _config: &NetworkConfig,
            peers: &[Peer],
            _previously: &HashSet<Uuid>,
        ) -> HashSet<Uuid> {
            if peers.len() == self.slow_for {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            peers.iter().map(|peer| peer.node_id).collect()
        }

        async fn reconcile(
            &self,
            _config: &NetworkConfig,
            _alloc: &NodeAlloc,
            (_, before): (&[Peer], &HashSet<Uuid>),
            (_, after): (&[Peer], &HashSet<Uuid>),
        ) -> crate::Result<bool> {
            let mut held = self.routed.lock().unwrap();
            if *held != *before {
                self.stale_before
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            *held = after.clone();
            Ok(true)
        }

        async fn repair(
            &self,
            _config: &NetworkConfig,
            _alloc: &NodeAlloc,
            _seen: &[Peer],
            _desired: &[Peer],
            routed: &HashSet<Uuid>,
        ) -> crate::Result<()> {
            *self.routed.lock().unwrap() = routed.clone();
            Ok(())
        }
    }

    #[tokio::test]
    async fn overlapping_reconciles_record_the_layout_last_applied() {
        let mgr = NetworkManager::new(NetworkConfig::default()).unwrap();
        mgr.inner.state.lock().await.alloc = Some(node_alloc());
        let a = peer(2, "10.244.2.0/24", "192.0.2.12");
        let b = peer(3, "10.244.3.0/24", "192.0.2.13");
        // The first reconcile observes slowly; the second starts while it is
        // observing.
        let kernel = FakeKernel {
            slow_for: 1,
            ..FakeKernel::default()
        };
        let first = mgr.reconcile_with(&kernel, vec![a.clone()]);
        let second = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            mgr.reconcile_with(&kernel, vec![a.clone(), b.clone()])
                .await
        };
        let (first, second) = tokio::join!(first, second);
        first.expect("first reconcile");
        second.expect("second reconcile");

        assert!(
            !kernel
                .stale_before
                .load(std::sync::atomic::Ordering::SeqCst),
            "every apply starts from the layout the kernel holds"
        );
        let state = mgr.inner.state.lock().await;
        let held = kernel.routed.lock().unwrap().clone();
        assert_eq!(
            state.routed, held,
            "the recorded layout is the one applied last"
        );
        // Run one at a time, in the order they started.
        assert_eq!(state.peers, vec![a.clone(), b.clone()]);
        assert_eq!(held, [a.node_id, b.node_id].into_iter().collect());
    }

    #[test]
    fn new_accepts_default_config() {
        NetworkManager::new(NetworkConfig::default()).unwrap();
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn bootstrap_returns_unsupported_on_non_linux() {
        use crate::config::Peer;
        use ipnet::Ipv4Net;
        use std::net::{IpAddr, Ipv4Addr};
        use std::str::FromStr;
        use uuid::Uuid;

        let m = NetworkManager::new(NetworkConfig::default()).unwrap();
        let alloc = NodeAlloc {
            node_id: Uuid::nil(),
            compute_cidr: Ipv4Net::from_str("172.20.5.0/24").unwrap(),
            bridge_address: IpAddr::V4(Ipv4Addr::new(172, 20, 5, 1)),
            underlay_address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        };
        let peers: Vec<Peer> = vec![];
        let err = m.bootstrap(alloc, peers).await.unwrap_err();
        assert!(matches!(err, NetworkError::UnsupportedPlatform { .. }));
    }
}
