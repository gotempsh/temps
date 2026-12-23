// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ordering a nightly build against a deliberate release cut (a beta or a
//! stable release).
//!
//! Semver precedence cannot do it. Prerelease identifiers compare
//! alphabetically, so every `0.1.0-nightly.*` sorts above every
//! `0.1.0-beta.*` whatever their age, and every nightly sorts below the stable
//! `0.1.0` even when it was built from `main` long after that release. Within
//! one line semver is right (`beta.65` < `beta.67` < `0.1.0`, nightlies by
//! date); across lines the evidence, strongest first, is:
//!
//! 1. commit ancestry from GitHub's compare API (one bounded call, made only
//!    when the lines differ, and once per pair of tags);
//! 2. a nightly with the higher core version (`0.2.0-nightly.*` is newer than
//!    `0.1.5`, whatever their dates). The reverse proves nothing: a nightly
//!    takes its core from `main`, which a patch cut from a release branch
//!    does not bump;
//! 3. build time: the build date in a nightly's tag, the publish time of a cut.
//!    A nightly's publish time is not used: a failed release build is re-run
//!    for the same tag, sometimes a day later;
//! 4. a cut with the higher core version, when the build times cannot tell.
//!
//! Without any of them the order is undetermined: nothing is offered, and
//! nothing is installed unless the operator pins the version.

use std::cmp::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;

use super::is_nightly_tag;

/// How long the compare call may take. It runs inside the update check's own
/// timeout, so it must leave room for the release list fetched before it.
pub(super) const COMPARE_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest compare response read. The status-only response is about 15 KB;
/// one listing commits and files runs to megabytes and is refused, so the
/// check falls back to publish times instead of buffering it.
const COMPARE_BODY_LIMIT: usize = 256 * 1024;

/// A page past the last commit. GitHub then answers with the comparison's
/// `status` and counts but no commits and no files, which is all the check
/// needs. A first page carries up to 300 file diffs, about a megabyte here.
/// GitHub does not document this, so nothing depends on it: a response that
/// does list the changes hits [`COMPARE_BODY_LIMIT`] and the check falls back.
pub(super) const COMPARE_EMPTY_PAGE: &str = "per_page=1&page=1000000";

/// The line a tag belongs to: an automated nightly snapshot of `main`, or a
/// deliberate cut (beta or stable). Semver orders tags within a line only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseLine {
    Nightly,
    Cut,
}

impl ReleaseLine {
    pub(crate) fn of(tag: &str) -> Self {
        if is_nightly_tag(tag) {
            Self::Nightly
        } else {
            Self::Cut
        }
    }
}

/// Where the channel's newest release sits in commit history relative to the
/// running build: GitHub's compare status for `current...latest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ancestry {
    /// `latest` contains every commit of `current` and more.
    Ahead,
    /// `current` contains every commit of `latest` and more.
    Behind,
    /// Both tags point at the same commit.
    Identical,
    /// Each has commits the other lacks (a cut from a release branch).
    Diverged,
}

impl Ancestry {
    fn from_compare_status(status: &str) -> Option<Self> {
        match status {
            "ahead" => Some(Self::Ahead),
            "behind" => Some(Self::Behind),
            "identical" => Some(Self::Identical),
            "diverged" => Some(Self::Diverged),
            _ => None,
        }
    }
}

/// What the checker knows, beyond the two tags, about how they are ordered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OrderingEvidence {
    pub(crate) ancestry: Option<Ancestry>,
    /// When the running version's GitHub release was published.
    pub(crate) current_published_at: Option<DateTime<Utc>>,
    /// When the channel's newest release was published.
    pub(crate) latest_published_at: Option<DateTime<Utc>>,
}

/// Does ordering `latest` against `current` need commit ancestry? Only when
/// they are different version tags on different lines.
pub(crate) fn needs_ancestry(current: &str, latest: &str) -> bool {
    current.trim() != latest.trim() && ReleaseLine::of(current) != ReleaseLine::of(latest)
}

/// Order `latest` against `current`, two tags on different lines whose core
/// versions are `latest_core` and `current_core`. `None` when the evidence
/// cannot tell.
pub(crate) fn cross_line_order(
    current: &str,
    latest: &str,
    current_core: (u64, u64, u64),
    latest_core: (u64, u64, u64),
    evidence: &OrderingEvidence,
) -> Option<Ordering> {
    let running_nightly = ReleaseLine::of(current) == ReleaseLine::Nightly;
    match evidence.ancestry {
        Some(Ancestry::Ahead) => return Some(Ordering::Greater),
        Some(Ancestry::Behind) => return Some(Ordering::Less),
        // The cut is this nightly, promoted: the same code under a release
        // version, so a nightly host is offered it. Never the other way, or a
        // host would be sent back and forth between two names for one commit.
        Some(Ancestry::Identical) if running_nightly => return Some(Ordering::Greater),
        Some(Ancestry::Identical) => return Some(Ordering::Equal),
        Some(Ancestry::Diverged) | None => {}
    }
    let order = order_without_ancestry(
        current,
        latest,
        current_core,
        latest_core,
        running_nightly,
        evidence,
    );
    // The running nightly has commits this cut lacks, possibly migrations it
    // already applied. However new the cut is, installing it drops them.
    if evidence.ancestry == Some(Ancestry::Diverged)
        && running_nightly
        && order == Some(Ordering::Greater)
    {
        return None;
    }
    order
}

fn order_without_ancestry(
    current: &str,
    latest: &str,
    current_core: (u64, u64, u64),
    latest_core: (u64, u64, u64),
    running_nightly: bool,
    evidence: &OrderingEvidence,
) -> Option<Ordering> {
    let core_order = latest_core.cmp(&current_core);
    let nightly_core_is_higher = if running_nightly {
        core_order == Ordering::Less
    } else {
        core_order == Ordering::Greater
    };
    if nightly_core_is_higher {
        return Some(core_order);
    }
    let by_time = BuildTime::of(latest, evidence.latest_published_at)
        .zip(BuildTime::of(current, evidence.current_published_at))
        .and_then(|(latest, current)| compare_build_times(latest, current));
    by_time.or((core_order != Ordering::Equal).then_some(core_order))
}

/// When a build was made, as precisely as the checker can rely on.
#[derive(Debug, Clone, Copy)]
enum BuildTime {
    Exact(DateTime<Utc>),
    /// Only the UTC day: a nightly tag's build date.
    Day(NaiveDate),
}

impl BuildTime {
    fn of(tag: &str, published_at: Option<DateTime<Utc>>) -> Option<Self> {
        nightly_build_date(tag)
            .map(Self::Day)
            .or_else(|| published_at.map(Self::Exact))
    }

    fn day(self) -> NaiveDate {
        match self {
            Self::Exact(at) => at.date_naive(),
            Self::Day(day) => day,
        }
    }
}

/// Order two build times; `None` when they tie at the precision known (two
/// builds on the same day when either is known only by its date).
fn compare_build_times(latest: BuildTime, current: BuildTime) -> Option<Ordering> {
    let order = match (latest, current) {
        (BuildTime::Exact(latest), BuildTime::Exact(current)) => latest.cmp(&current),
        (latest, current) => latest.day().cmp(&current.day()),
    };
    (order != Ordering::Equal).then_some(order)
}

/// The UTC build date in a nightly tag, `v0.1.0-nightly.YYYYMMDD.<sha>`.
pub(crate) fn nightly_build_date(tag: &str) -> Option<NaiveDate> {
    let (_, rest) = tag.split_once("-nightly.")?;
    let date = rest.split('.').next()?;
    if date.len() != 8 {
        return None;
    }
    NaiveDate::parse_from_str(date, "%Y%m%d").ok()
}

#[derive(Deserialize)]
struct CompareResponse {
    status: String,
}

/// Asks GitHub how two release tags relate in commit history, and remembers
/// the last answer. Two published tags never change their relation, so a
/// server asks once per new release instead of on every check. One entry is
/// enough: a server compares its own version with the newest release of the
/// channel it tracks. Failures are not kept.
pub(super) struct AncestryClient {
    timeout: Duration,
    last_compared: Mutex<Option<ComparedPair>>,
}

/// The process's client: every update check shares what it remembers.
pub(super) static GITHUB_ANCESTRY: AncestryClient = AncestryClient::new(COMPARE_TIMEOUT);

struct ComparedPair {
    releases_api: String,
    current: String,
    latest: String,
    ancestry: Ancestry,
}

impl ComparedPair {
    fn is_for(&self, releases_api: &str, current: &str, latest: &str) -> bool {
        self.releases_api == releases_api && self.current == current && self.latest == latest
    }
}

impl AncestryClient {
    pub(super) const fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            last_compared: Mutex::new(None),
        }
    }

    /// How `latest` relates to `current`. At most one call, bounded by the
    /// client's timeout and [`COMPARE_BODY_LIMIT`], and none when this pair
    /// was the last one compared. `releases_api` is the repository's
    /// `.../releases` endpoint; the compare endpoint is its sibling.
    pub(super) async fn fetch(
        &self,
        releases_api: &str,
        current: &str,
        latest: &str,
    ) -> anyhow::Result<Ancestry> {
        if let Some(ancestry) = self.remembered(releases_api, current, latest) {
            return Ok(ancestry);
        }
        let ancestry = tokio::time::timeout(
            self.timeout,
            request_ancestry(releases_api, current, latest),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Comparing {current} with {latest} timed out after {:?}",
                self.timeout
            )
        })??;
        *self
            .last_compared
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(ComparedPair {
            releases_api: releases_api.to_string(),
            current: current.to_string(),
            latest: latest.to_string(),
            ancestry,
        });
        Ok(ancestry)
    }

    fn remembered(&self, releases_api: &str, current: &str, latest: &str) -> Option<Ancestry> {
        self.last_compared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|pair| pair.is_for(releases_api, current, latest))
            .map(|pair| pair.ancestry)
    }
}

async fn request_ancestry(
    releases_api: &str,
    current: &str,
    latest: &str,
) -> anyhow::Result<Ancestry> {
    let repository_api = releases_api
        .trim_end_matches('/')
        .strip_suffix("/releases")
        .ok_or_else(|| anyhow::anyhow!("Cannot derive the compare endpoint from {releases_api}"))?;
    // Pushed as one path segment, so a tag can never alter the path.
    let mut url = reqwest::Url::parse(&format!("{repository_api}/compare/")).map_err(|e| {
        anyhow::anyhow!("Failed to build the compare URL for {repository_api}: {e}")
    })?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Failed to build the compare URL for {repository_api}"))?
        .pop_if_empty()
        .push(&format!("{}...{}", current.trim(), latest.trim()));
    url.set_query(Some(COMPARE_EMPTY_PAGE));

    let mut response = temps_core::http_client::client()
        .get(url)
        .header("User-Agent", "temps-self-upgrade")
        .header("Accept", "application/vnd.github.v3+json")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to compare {current} with {latest}: {e}"))?;
    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "GitHub API returned {} when comparing {current} with {latest}",
            response.status()
        ));
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        anyhow::anyhow!("Failed to read the comparison of {current} with {latest}: {e}")
    })? {
        if body.len() + chunk.len() > COMPARE_BODY_LIMIT {
            return Err(anyhow::anyhow!(
                "The comparison of {current} with {latest} is larger than {COMPARE_BODY_LIMIT} bytes"
            ));
        }
        body.extend_from_slice(&chunk);
    }
    let compare: CompareResponse = serde_json::from_slice(&body).map_err(|e| {
        anyhow::anyhow!("Failed to parse the comparison of {current} with {latest}: {e}")
    })?;
    Ancestry::from_compare_status(&compare.status).ok_or_else(|| {
        anyhow::anyhow!(
            "Unknown compare status '{}' for {current} with {latest}",
            compare.status
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rfc3339: &str) -> Option<DateTime<Utc>> {
        Some(
            DateTime::parse_from_rfc3339(rfc3339)
                .expect("valid timestamp")
                .with_timezone(&Utc),
        )
    }

    const CORE: (u64, u64, u64) = (0, 1, 0);

    #[test]
    fn nightly_build_date_reads_the_tag() {
        assert_eq!(
            nightly_build_date("v0.1.0-nightly.20261128.4e35ef2b2"),
            NaiveDate::from_ymd_opt(2026, 11, 28)
        );
        assert_eq!(nightly_build_date("v0.1.0-beta.67"), None);
        assert_eq!(nightly_build_date("v0.1.0-nightly.2026112.abc"), None);
        assert_eq!(nightly_build_date("v0.1.0-nightly.20261399.abc"), None);
    }

    #[test]
    fn needs_ancestry_only_across_lines() {
        assert!(needs_ancestry(
            "v0.1.0-nightly.20261128.4e35ef2b2",
            "v0.1.0-beta.67"
        ));
        assert!(needs_ancestry(
            "v0.1.0-beta.67",
            "v0.1.0-nightly.20261201.aaaa"
        ));
        assert!(needs_ancestry("v0.1.0-nightly.20261201.aaaa", "v0.1.0"));
        assert!(!needs_ancestry("v0.1.0-beta.65", "v0.1.0-beta.67"));
        assert!(!needs_ancestry("v0.1.0-beta.67", "v0.1.0"));
        assert!(!needs_ancestry(
            "v0.1.0-nightly.20261127.aaaa",
            "v0.1.0-nightly.20261128.bbbb"
        ));
    }

    #[test]
    fn ancestry_beats_every_other_signal() {
        // Published earlier and a lower core version, but GitHub says it
        // contains the running build: it is newer.
        let evidence = OrderingEvidence {
            ancestry: Some(Ancestry::Ahead),
            current_published_at: at("2026-12-01T00:00:00Z"),
            latest_published_at: at("2026-11-01T00:00:00Z"),
        };
        assert_eq!(
            cross_line_order(
                "v0.2.0-nightly.20261201.aaaa",
                "v0.1.0-beta.67",
                (0, 2, 0),
                CORE,
                &evidence
            ),
            Some(Ordering::Greater)
        );
        let behind = OrderingEvidence {
            ancestry: Some(Ancestry::Behind),
            ..evidence
        };
        assert_eq!(
            cross_line_order(
                "v0.1.0-beta.67",
                "v0.1.0-nightly.20261128.bbbb",
                CORE,
                CORE,
                &behind
            ),
            Some(Ordering::Less)
        );
        let identical = OrderingEvidence {
            ancestry: Some(Ancestry::Identical),
            ..OrderingEvidence::default()
        };
        assert_eq!(
            cross_line_order(
                "v0.1.0-nightly.20261128.bbbb",
                "v0.1.0-beta.67",
                CORE,
                CORE,
                &identical
            ),
            // The same commit, promoted to a release.
            Some(Ordering::Greater)
        );
        assert_eq!(
            cross_line_order(
                "v0.1.0-beta.67",
                "v0.1.0-nightly.20261128.bbbb",
                CORE,
                CORE,
                &identical
            ),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn diverged_never_drops_the_running_nightlys_commits() {
        let diverged = OrderingEvidence {
            ancestry: Some(Ancestry::Diverged),
            current_published_at: at("2026-11-01T00:00:00Z"),
            latest_published_at: at("2026-12-01T00:00:00Z"),
        };
        // A later maintenance cut of an older line is still older.
        assert_eq!(
            cross_line_order(
                "v0.2.0-nightly.20261101.aaaa",
                "v0.1.5",
                (0, 2, 0),
                (0, 1, 5),
                &diverged
            ),
            Some(Ordering::Less)
        );
        assert_eq!(
            cross_line_order(
                "v0.1.0-nightly.20261101.aaaa",
                "v0.1.0-beta.67",
                CORE,
                CORE,
                &diverged
            ),
            None
        );
        // A patch cut from a release branch, and a nightly of `main` built
        // after it: moving to the nightly channel is an upgrade.
        assert_eq!(
            cross_line_order(
                "v0.1.1",
                "v0.1.1-nightly.20261201.aaaa",
                (0, 1, 1),
                (0, 1, 1),
                &diverged
            ),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn a_cut_with_a_higher_core_is_not_newer_than_a_later_nightly() {
        // `main` still says 0.1.0 when v0.1.1 is cut from a release branch.
        let nightly = "v0.1.0-nightly.20261220.aaaa";
        let cut_first = OrderingEvidence {
            ancestry: None,
            current_published_at: at("2026-12-20T04:00:00Z"),
            latest_published_at: at("2026-12-15T12:00:00Z"),
        };
        assert_eq!(
            cross_line_order(nightly, "v0.1.1", CORE, (0, 1, 1), &cut_first),
            Some(Ordering::Less)
        );
        let cut_later = OrderingEvidence {
            latest_published_at: at("2026-12-22T12:00:00Z"),
            ..cut_first
        };
        assert_eq!(
            cross_line_order(nightly, "v0.1.1", CORE, (0, 1, 1), &cut_later),
            Some(Ordering::Greater)
        );
        // Without dates the core version is all there is.
        assert_eq!(
            cross_line_order(
                nightly,
                "v0.1.1",
                CORE,
                (0, 1, 1),
                &OrderingEvidence::default()
            ),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn a_nightly_is_dated_by_its_tag_not_by_its_publish_time() {
        // Built on 11-28, its release build re-run and published on 12-02.
        let evidence = OrderingEvidence {
            ancestry: None,
            current_published_at: at("2026-12-02T11:56:24Z"),
            latest_published_at: at("2026-12-01T22:05:26Z"),
        };
        assert_eq!(
            cross_line_order(
                "v0.1.0-nightly.20261128.aaaa",
                "v0.1.0-beta.67",
                CORE,
                CORE,
                &evidence
            ),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn a_nightly_and_a_cut_from_the_same_day_cannot_be_ordered_by_time() {
        let later_day = OrderingEvidence {
            latest_published_at: at("2026-12-01T09:00:00Z"),
            ..OrderingEvidence::default()
        };
        assert_eq!(
            cross_line_order(
                "v0.1.0-nightly.20261128.aaaa",
                "v0.1.0-beta.67",
                CORE,
                CORE,
                &later_day
            ),
            Some(Ordering::Greater)
        );
        // Same UTC day: a tag's date says no more than that.
        let same_day = OrderingEvidence {
            latest_published_at: at("2026-11-28T09:00:00Z"),
            ..OrderingEvidence::default()
        };
        assert_eq!(
            cross_line_order(
                "v0.1.0-nightly.20261128.aaaa",
                "v0.1.0-beta.67",
                CORE,
                CORE,
                &same_day
            ),
            None
        );
    }

    #[test]
    fn no_evidence_is_no_order() {
        // A beta whose release is not in the list has no date at all.
        assert_eq!(
            cross_line_order(
                "v0.1.0-beta.67",
                "v0.1.0-nightly.20261201.aaaa",
                CORE,
                CORE,
                &OrderingEvidence::default()
            ),
            None
        );
    }

    #[test]
    fn unknown_compare_status_is_rejected() {
        assert_eq!(
            Ancestry::from_compare_status("ahead"),
            Some(Ancestry::Ahead)
        );
        assert_eq!(Ancestry::from_compare_status("sideways"), None);
    }
}
