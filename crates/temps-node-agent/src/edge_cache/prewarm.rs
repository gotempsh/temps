// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deploy-time pre-warming (ADR-119 D3).
//!
//! When the route snapshot gives a host a deployment this node has not
//! warmed, the node asks the control plane for that deployment's immutable
//! assets and fetches each from the backend it already routes to, so the
//! first visitor finds them in the cache. The app's own headers still
//! decide whether each is stored.
//!
//! Runs off the request path, one deployment at a time, a few fetches at
//! once. A deployment whose manifest cannot be fetched is tried again on
//! the next pass; one with no recorded assets fills on demand. One the
//! control plane does not call live is asked about again, and assets the
//! cache had no room for are fetched again, for a few passes
//! ([`RETRY_PASSES`]) before they are left to fill on demand.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use temps_core::worker_ingress::{
    PrewarmManifest, PREWARM_MAX_ASSET_BYTES, PREWARM_MAX_BYTES, PREWARM_MAX_PATHS,
};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use super::{EdgeCache, EncodingClass, FillJob, FillOutcome, Scheme, FILL_CONCURRENCY};
use crate::route_store::SharedRouteStore;

/// How often the routes are compared with what was warmed when no snapshot
/// arrived. Also the retry interval for a manifest that could not be
/// fetched.
const RECHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Most hosts warmed in one pass. The rest wait for the next one, so a
/// node that restarts in front of many apps warms them over a few minutes
/// instead of all at once.
const MAX_HOSTS_PER_PASS: usize = 64;
/// Passes on which a host is tried again for a reason that may pass:
///
/// - the control plane answers that its deployment is not live. The route
///   snapshot and that answer are read at different moments, so right
///   after a deploy or a rollback they can disagree for a while; counting
///   the first answer as final would leave a deployment that is live a
///   moment later never warmed;
/// - the cache had no room for some of its assets
///   ([`FillOutcome::NoRoom`]): slow clients held the memory, and give it
///   back when their responses end.
///
/// Bounded, so a route to a deployment that never is "live" (no
/// environment's current one), or a cache that stays full, costs a few
/// requests and then none. A deployment given up on as not live is not
/// counted as warmed: the next change of the routes asks about it again
/// ([`Warmed`]), so one that is live by then, after a rollback for
/// instance, is warmed after all.
pub const RETRY_PASSES: u8 = 5;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest manifest body read: a thousand paths fit many times over.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// How the node reaches the control plane for manifests.
#[derive(Clone)]
pub struct PrewarmConfig {
    pub control_plane_url: String,
    /// A client that trusts the control plane (the cluster CA when pinned).
    pub client: reqwest::Client,
    pub node_id: i32,
    pub node_token: String,
}

/// One host to warm: where it points now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrewarmTarget {
    pub host: String,
    pub deployment_id: i32,
    /// `ip:port` of each backend.
    pub backends: Vec<String>,
}

/// Why a manifest was not obtained.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The control plane does not serve a manifest for the deployment: it
    /// is not, or not yet, the live deployment of an environment.
    #[error("the control plane has no pre-warm manifest for deployment {deployment_id}")]
    NotAvailable { deployment_id: i32 },
    #[error(
        "could not fetch the pre-warm manifest for deployment {deployment_id} from {url}: {reason}"
    )]
    Fetch {
        deployment_id: i32,
        url: String,
        reason: String,
    },
    #[error(
        "the pre-warm manifest for deployment {deployment_id} is larger than {MAX_MANIFEST_BYTES} bytes"
    )]
    TooLarge { deployment_id: i32 },
    #[error("the pre-warm manifest for deployment {deployment_id} could not be read: {reason}")]
    Malformed { deployment_id: i32, reason: String },
}

async fn fetch_manifest(
    config: &PrewarmConfig,
    deployment_id: i32,
) -> Result<PrewarmManifest, ManifestError> {
    let url = format!(
        "{}/api/internal/nodes/{}/ingress/prewarm/{}",
        config.control_plane_url.trim_end_matches('/'),
        config.node_id,
        deployment_id
    );
    let fetch = |reason: String| ManifestError::Fetch {
        deployment_id,
        url: url.clone(),
        reason,
    };
    let response = config
        .client
        .get(&url)
        .timeout(MANIFEST_TIMEOUT)
        .bearer_auth(&config.node_token)
        .send()
        .await
        .map_err(|error| fetch(error.to_string()))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(ManifestError::NotAvailable { deployment_id });
    }
    if !status.is_success() {
        return Err(fetch(format!("the control plane answered {status}")));
    }
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| fetch(error.to_string()))?;
        if body.len() + chunk.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge { deployment_id });
        }
        body.extend_from_slice(&chunk);
    }
    let manifest: PrewarmManifest =
        serde_json::from_slice(&body).map_err(|error| ManifestError::Malformed {
            deployment_id,
            reason: error.to_string(),
        })?;
    if manifest.deployment_id != deployment_id {
        return Err(ManifestError::Malformed {
            deployment_id,
            reason: format!("it is for deployment {}", manifest.deployment_id),
        });
    }
    Ok(manifest)
}

/// The paths of a manifest this node will fetch: well-formed, within the
/// per-asset limit, and within the count and byte limits in total, whatever
/// the control plane sent.
fn paths_to_fetch(manifest: &PrewarmManifest) -> Vec<&str> {
    let mut total = 0i64;
    let mut paths = Vec::new();
    for asset in &manifest.assets {
        if paths.len() >= PREWARM_MAX_PATHS {
            break;
        }
        let path = asset.path.as_str();
        // A path, not a URL: one leading slash, no host, nothing a backend
        // would read as a different request line.
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.chars().any(|c| c.is_control() || c == ' ')
        {
            continue;
        }
        if asset.size_bytes < 0 || asset.size_bytes > PREWARM_MAX_ASSET_BYTES {
            continue;
        }
        if total.saturating_add(asset.size_bytes) > PREWARM_MAX_BYTES {
            break;
        }
        total += asset.size_bytes;
        paths.push(path);
    }
    paths
}

/// What fetching a set of assets came to.
struct Fetched {
    stored: u64,
    /// Unreachable, not cacheable, too large: not worth another try.
    failed: u64,
    /// Paths the cache had no room for just then.
    no_room: Vec<String>,
}

/// Fetch `paths` for `target` and count what was stored and what will not
/// be. Paths the cache had no room for are returned, counted as neither.
async fn warm(
    cache: &EdgeCache,
    upstream: &reqwest::Client,
    target: &PrewarmTarget,
    paths: Vec<String>,
) -> Fetched {
    let jobs = paths.into_iter().map(|path| {
        let job = FillJob::new(
            // What visitors use; the plain listener fills on demand.
            Scheme::Https,
            &target.host,
            Some(target.deployment_id),
            &path,
            EncodingClass::BROWSER,
            target.backends.clone(),
        );
        (path, job)
    });
    let outcomes: Vec<(String, FillOutcome)> = futures::stream::iter(jobs)
        .map(|(path, job)| async move { (path, cache.fill(upstream, &job).await) })
        .buffer_unordered(FILL_CONCURRENCY)
        .collect()
        .await;
    let mut fetched = Fetched {
        stored: 0,
        failed: 0,
        no_room: Vec::new(),
    };
    for (path, outcome) in outcomes {
        match outcome {
            FillOutcome::Stored => fetched.stored += 1,
            FillOutcome::NoRoom => fetched.no_room.push(path),
            FillOutcome::NotStored(_)
            | FillOutcome::TooLarge
            | FillOutcome::Unreachable
            | FillOutcome::Superseded => fetched.failed += 1,
        }
    }
    cache
        .counters
        .prewarmed
        .fetch_add(fetched.stored, Ordering::Relaxed);
    cache
        .counters
        .prewarm_failed
        .fetch_add(fetched.failed, Ordering::Relaxed);
    fetched
}

/// What one pass did, for tests and the debug log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    pub hosts_warmed: usize,
    /// Hosts left for the next pass: over the per-pass limit, their
    /// manifest could not be fetched, their deployment is not live yet, or
    /// the cache had no room for some of their assets.
    pub hosts_waiting: usize,
    pub stored: u64,
    pub failed: u64,
}

/// Which deployment each host was last warmed for, and for which it is
/// still being asked about. Bounded by the number of routed hosts: a host
/// that leaves the snapshot is forgotten.
#[derive(Default)]
pub struct Warmed {
    done: HashMap<String, i32>,
    /// Hosts being tried again, at most [`RETRY_PASSES`] times each.
    retrying: HashMap<String, Retry>,
    /// Hosts whose deployment was still not live after [`RETRY_PASSES`],
    /// with the routes' revision when they were given up on
    /// ([`crate::route_store::RouteStore::prewarm_revision`]). Not warmed:
    /// they are asked about again once the routes change, even when they
    /// change back to the same deployment before a pass sees them.
    not_live: HashMap<String, (i32, u64)>,
}

/// A host that gets another pass, and why.
struct Retry {
    deployment_id: i32,
    /// Passes spent on it so far.
    passes: u8,
    /// The paths the cache had no room for, the only ones fetched again.
    /// Empty while the control plane says the deployment is not live.
    no_room: Vec<String>,
}

impl Warmed {
    /// Give `target` another pass, for `no_room` (or, when empty, because
    /// its deployment is not live). `false` once it has had
    /// [`RETRY_PASSES`]: it is forgotten, for the caller to settle.
    fn try_again(&mut self, target: &PrewarmTarget, no_room: Vec<String>) -> bool {
        let passes = match self.retrying.get(&target.host) {
            Some(retry) if retry.deployment_id == target.deployment_id => {
                retry.passes.saturating_add(1)
            }
            _ => 1,
        };
        if passes >= RETRY_PASSES {
            self.retrying.remove(&target.host);
            return false;
        }
        self.retrying.insert(
            target.host.clone(),
            Retry {
                deployment_id: target.deployment_id,
                passes,
                no_room,
            },
        );
        true
    }

    fn settle(&mut self, target: &PrewarmTarget) {
        self.retrying.remove(&target.host);
        self.not_live.remove(&target.host);
        self.done.insert(target.host.clone(), target.deployment_id);
    }

    /// Stop asking about `target` until the routes change: its deployment
    /// is still not live. Not recorded as warmed.
    fn give_up_until_routes_change(&mut self, target: &PrewarmTarget, revision: u64) {
        self.retrying.remove(&target.host);
        self.done.remove(&target.host);
        self.not_live
            .insert(target.host.clone(), (target.deployment_id, revision));
    }
}

/// What the control plane said about one deployment, within one pass.
#[derive(Clone)]
enum Asked {
    Manifest(Arc<PrewarmManifest>),
    NotLive,
    Failed,
}

/// Warm every host whose deployment changed since it was last warmed.
pub async fn pass(
    cache: &EdgeCache,
    store: &SharedRouteStore,
    upstream: &reqwest::Client,
    config: &PrewarmConfig,
    warmed: &mut Warmed,
) -> PassReport {
    let mut report = PassReport::default();
    if !store.edge_cache_enabled() {
        // Turned off: forget, so turning it back on warms again.
        warmed.done.clear();
        warmed.retrying.clear();
        warmed.not_live.clear();
        return report;
    }
    // Read before the targets: a change in between makes the next pass ask
    // again, never the other way round.
    let revision = store.prewarm_revision();
    let targets = store.prewarm_targets();
    let routed: HashSet<&str> = targets.iter().map(|target| target.host.as_str()).collect();
    warmed.done.retain(|host, _| routed.contains(host.as_str()));
    warmed
        .retrying
        .retain(|host, _| routed.contains(host.as_str()));
    // Given up on while the routes were as they are now, and only then.
    warmed.not_live.retain(|host, (_, given_up_at)| {
        routed.contains(host.as_str()) && *given_up_at == revision
    });

    // One manifest per deployment per pass, however many hosts share it.
    let mut manifests: HashMap<i32, Asked> = HashMap::new();
    let mut unreachable = false;
    // Hosts dealt with in this pass, warmed or asked about.
    let mut handled = 0;
    for target in targets.iter() {
        if warmed.done.get(&target.host) == Some(&target.deployment_id)
            || warmed
                .not_live
                .get(&target.host)
                .is_some_and(|(deployment_id, _)| *deployment_id == target.deployment_id)
        {
            continue;
        }
        if handled >= MAX_HOSTS_PER_PASS {
            report.hosts_waiting += 1;
            continue;
        }
        // Assets the cache had no room for on an earlier pass: those alone
        // are fetched again, with no manifest to ask for.
        let left_over = warmed
            .retrying
            .get(&target.host)
            .filter(|retry| retry.deployment_id == target.deployment_id)
            .map(|retry| retry.no_room.clone())
            .filter(|paths| !paths.is_empty());
        let (paths, truncated) = match left_over {
            Some(paths) => (paths, false),
            None => {
                let asked = match manifests.get(&target.deployment_id) {
                    Some(known) => known.clone(),
                    // One failed call is enough to know the control plane
                    // is not answering: the rest of this pass asks it
                    // nothing.
                    None if unreachable => Asked::Failed,
                    None => {
                        let asked = match fetch_manifest(config, target.deployment_id).await {
                            Ok(manifest) => Asked::Manifest(Arc::new(manifest)),
                            Err(ManifestError::NotAvailable { .. }) => Asked::NotLive,
                            Err(error) => {
                                warn!(
                                    deployment_id = target.deployment_id,
                                    %error,
                                    "edge cache pre-warm skipped for now; it will be retried"
                                );
                                unreachable = matches!(error, ManifestError::Fetch { .. });
                                Asked::Failed
                            }
                        };
                        manifests.insert(target.deployment_id, asked.clone());
                        asked
                    }
                };
                match asked {
                    Asked::Manifest(manifest) => (
                        paths_to_fetch(&manifest)
                            .into_iter()
                            .map(str::to_string)
                            .collect(),
                        manifest.truncated,
                    ),
                    Asked::Failed => {
                        report.hosts_waiting += 1;
                        continue;
                    }
                    Asked::NotLive => {
                        handled += 1;
                        if warmed.try_again(target, Vec::new()) {
                            // Not recorded as warmed: the next pass asks
                            // again.
                            report.hosts_waiting += 1;
                        } else {
                            // Still not live: it fills on demand until the
                            // routes change, and is not counted as warmed.
                            debug!(
                                host = %target.host,
                                deployment_id = target.deployment_id,
                                "edge cache pre-warm paused until the routes change: the deployment is not live"
                            );
                            warmed.give_up_until_routes_change(target, revision);
                        }
                        continue;
                    }
                }
            }
        };
        handled += 1;
        let asked_for = paths.len();
        let fetched = warm(cache, upstream, target, paths).await;
        if asked_for > 0 {
            info!(
                host = %target.host,
                deployment_id = target.deployment_id,
                stored = fetched.stored,
                failed = fetched.failed,
                no_room = fetched.no_room.len(),
                truncated,
                "edge cache pre-warmed a deployment"
            );
        }
        report.stored += fetched.stored;
        report.failed += fetched.failed;
        if !fetched.no_room.is_empty() {
            let left = fetched.no_room.len() as u64;
            if warmed.try_again(target, fetched.no_room) {
                // The memory comes back when the responses holding it end:
                // those assets are fetched again on the next pass.
                report.hosts_waiting += 1;
                continue;
            }
            // Still no room: they fill on demand, and count as not warmed.
            cache
                .counters
                .prewarm_failed
                .fetch_add(left, Ordering::Relaxed);
            report.failed += left;
        }
        warmed.settle(target);
        report.hosts_warmed += 1;
    }
    report
}

/// Pre-warm on every snapshot change, and on an interval, until `stop`.
pub async fn run(
    cache: Arc<EdgeCache>,
    store: SharedRouteStore,
    upstream: reqwest::Client,
    config: PrewarmConfig,
    stop: Arc<Notify>,
) {
    let mut warmed = Warmed::default();
    let mut changes = store.subscribe_prewarm();
    loop {
        // What is about to be read counts as seen.
        changes.borrow_and_update();
        let report = pass(&cache, &store, &upstream, &config, &mut warmed).await;
        if report != PassReport::default() {
            debug!(?report, "edge cache pre-warm pass");
        }
        // Hosts left over are picked up quickly; otherwise wait for a new
        // snapshot or the interval.
        let wait = if report.hosts_waiting > 0 && report.hosts_warmed > 0 {
            Duration::from_secs(1)
        } else {
            RECHECK_INTERVAL
        };
        tokio::select! {
            _ = stop.notified() => break,
            changed = changes.changed() => if changed.is_err() {
                break;
            },
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_core::worker_ingress::PrewarmAsset;

    fn manifest(assets: Vec<(&str, i64)>) -> PrewarmManifest {
        PrewarmManifest {
            deployment_id: 9,
            assets: assets
                .into_iter()
                .map(|(path, size_bytes)| PrewarmAsset {
                    path: path.to_string(),
                    size_bytes,
                })
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn only_well_formed_paths_are_fetched() {
        let manifest = manifest(vec![
            ("/_next/static/a.js", 10),
            ("_next/static/no-slash.js", 10),
            ("//other-host.example/x.js", 10),
            ("/has space.js", 10),
            ("/line\r\nbreak.js", 10),
            ("/assets/b.css", 10),
        ]);
        assert_eq!(
            paths_to_fetch(&manifest),
            vec!["/_next/static/a.js", "/assets/b.css"]
        );
    }

    /// The node applies the limits itself, whatever the control plane sent.
    #[test]
    fn the_limits_hold_whatever_the_manifest_lists() {
        let oversized = manifest(vec![
            ("/big.js", PREWARM_MAX_ASSET_BYTES + 1),
            ("/negative.js", -1),
            ("/ok.js", PREWARM_MAX_ASSET_BYTES),
        ]);
        assert_eq!(paths_to_fetch(&oversized), vec!["/ok.js"]);

        let many: Vec<(String, i64)> = (0..PREWARM_MAX_PATHS + 50)
            .map(|index| (format!("/a/{index}.js"), 1))
            .collect();
        let many = manifest(
            many.iter()
                .map(|(path, size)| (path.as_str(), *size))
                .collect(),
        );
        assert_eq!(paths_to_fetch(&many).len(), PREWARM_MAX_PATHS);

        let each = PREWARM_MAX_ASSET_BYTES;
        let fit = (PREWARM_MAX_BYTES / each) as usize;
        let heavy: Vec<(String, i64)> = (0..fit + 5)
            .map(|index| (format!("/h/{index}.js"), each))
            .collect();
        let heavy = manifest(
            heavy
                .iter()
                .map(|(path, size)| (path.as_str(), *size))
                .collect(),
        );
        assert_eq!(paths_to_fetch(&heavy).len(), fit);
    }
}
