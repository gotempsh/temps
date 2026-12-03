// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

fn release(tag: &str, body: Option<&str>) -> GitHubRelease {
    serde_json::from_value(serde_json::json!({
        "tag_name": tag, "prerelease": false, "draft": false,
        "assets": [{"name": "temps-linux-amd64.tar.gz", "browser_download_url": "https://example.invalid/asset", "size": 1}],
        "html_url": "https://example.invalid/notes", "body": body,
    })).unwrap()
}

/// From the tags alone: a newer release that fixes what `current` has.
fn security_update(release: &GitHubRelease, current: &str) -> bool {
    is_newer_version(&release.tag_name, current) && fixes(release, current)
}

/// For a release known to be newer, with no publish dates.
fn fixes(release: &GitHubRelease, current: &str) -> bool {
    release.is_security_update_when_newer(current, &ReleaseDates::default())
}

#[test]
fn release_marker_is_explicit_and_backwards_compatible() {
    assert!(!release("v1.2.0", None).is_security_release());
    assert!(!release("v1.2.0", Some("Security improvements")).is_security_release());
    let release = release(
        "v1.2.0",
        Some("Release notes\n<!-- temps-security-release -->\n"),
    );
    assert!(release.is_security_release());
    assert!(security_update(&release, "v1.1.0"));
    assert!(!security_update(&release, "v1.2.0"));
    assert!(!security_update(&release, "v1.3.0"));
}

#[test]
fn newer_release_does_not_inherit_a_fix_from_a_backport() {
    let selected = pick_installable_release_for_channel(
        vec![
            release("v1.1.5", Some("<!-- temps-security-release -->")),
            release("v1.2.0", None),
        ],
        UpgradeChannel::Stable,
        "linux-amd64",
    )
    .unwrap();
    assert_eq!(selected.tag_name, "v1.2.0");
    assert!(!security_update(&selected, "v1.1.4"));
}

#[test]
fn selected_release_can_explicitly_declare_affected_ranges() {
    let release = release(
        "v1.3.0",
        Some("<!-- temps-security-affects: v1.1.0..v1.1.5, v1.2.0..v1.2.2 -->"),
    );
    assert!(security_update(&release, "v1.1.0"));
    assert!(security_update(&release, "v1.1.4"));
    assert!(!security_update(&release, "v1.1.5"));
    assert!(security_update(&release, "v1.2.1"));
    assert!(!security_update(&release, "v1.2.2"));
    assert!(!security_update(&release, "v1.0.0"));
}

#[test]
fn malformed_or_future_fixed_bounds_cannot_claim_an_available_fix() {
    let release = release("v1.2.0", Some("<!-- temps-security-release -->\n<!-- temps-security-affects: invalid..v1.2.0, v1.1.0..v1.3.0 -->"));
    assert!(!security_update(&release, "v1.1.1"));
}

#[test]
fn security_ranges_still_apply_to_a_nightly() {
    // Bounds on the other release line: semver is all there is to place them.
    let stable = release(
        "v0.1.0",
        Some("<!-- temps-security-affects: v0.1.0-beta.60..v0.1.0 -->"),
    );
    assert!(fixes(&stable, "v0.1.0-nightly.20261128.4e35ef2b2"));
    assert!(security_update(&stable, "v0.1.0-beta.65"));

    // Fixed in the release on offer, whose label sorts below the nightly's.
    let beta = release(
        "v0.1.0-beta.67",
        Some("<!-- temps-security-affects: v0.1.0-beta.60..v0.1.0-beta.67 -->"),
    );
    assert!(fixes(&beta, "v0.1.0-nightly.20261128.4e35ef2b2"));

    // The same bound written without its `v`.
    let bare = release(
        "v0.1.0-beta.67",
        Some("<!-- temps-security-affects: v0.1.0-beta.60..0.1.0-beta.67 -->"),
    );
    assert!(fixes(&bare, "v0.1.0-nightly.20261128.4e35ef2b2"));

    // A nightly built after v0.1.0, and the patch that fixes v0.1.0.
    let patch = release(
        "v0.1.1",
        Some("<!-- temps-security-affects: v0.1.0..v0.1.1 -->"),
    );
    assert!(fixes(&patch, "v0.1.0-nightly.20261220.aaaa1111"));
    assert!(!security_update(&patch, "v0.0.9"));
}

#[test]
fn a_security_range_may_start_at_a_nightly() {
    let stable = release(
        "v0.1.0",
        Some("<!-- temps-security-affects: v0.1.0-nightly.20261101.aaaa1111..v0.1.0 -->"),
    );
    assert!(stable.is_security_release());
    assert!(fixes(&stable, "v0.1.0-nightly.20261128.4e35ef2b2"));
    assert!(!fixes(&stable, "v0.1.0-nightly.20261031.bbbb2222"));
}

#[test]
fn a_nightly_does_not_claim_a_fix_the_next_stable_release_makes() {
    let nightly = release(
        "v0.1.0-nightly.20261202.bbbb2222",
        Some("<!-- temps-security-affects: v0.1.0-nightly.20261101.aaaa1111..v0.1.0 -->"),
    );
    assert!(!security_update(
        &nightly,
        "v0.1.0-nightly.20261128.cccc3333"
    ));
    assert!(!fixes(&nightly, "v0.1.0-beta.65"));
}

fn published(tag: &str, published_at: &str, body: Option<&str>) -> GitHubRelease {
    let mut release = release(tag, body);
    release.published_at = Some(
        chrono::DateTime::parse_from_rfc3339(published_at)
            .unwrap()
            .with_timezone(&chrono::Utc),
    );
    release
}

#[test]
fn a_fix_from_an_earlier_beta_still_marks_the_next_one_for_a_nightly() {
    let range = Some("<!-- temps-security-affects: v0.1.0-beta.60..v0.1.0-beta.66 -->");
    let fixed = published("v0.1.0-beta.66", "2026-11-30T10:00:00Z", range);
    let offered = published("v0.1.0-beta.67", "2026-12-02T10:00:00Z", range);
    let dates = ReleaseDates::of(&[fixed.clone(), offered.clone()]);

    // Built before the fix: both releases are security updates for it.
    let affected = "v0.1.0-nightly.20261128.4e35ef2b2";
    assert!(fixed.is_security_update_when_newer(affected, &dates));
    assert!(offered.is_security_update_when_newer(affected, &dates));
    // Built after the fix was published: an ordinary update.
    let fixed_already = "v0.1.0-nightly.20261201.21b4e1f50";
    assert!(!offered.is_security_update_when_newer(fixed_already, &dates));
    // Same day, or no date for the fix: report it rather than hide it.
    let same_day = "v0.1.0-nightly.20261130.27995f045";
    assert!(offered.is_security_update_when_newer(same_day, &dates));
    assert!(fixes(&offered, fixed_already));
    // Within the beta line nothing is guessed.
    assert!(offered.is_security_update_when_newer("v0.1.0-beta.65", &dates));
    assert!(!offered.is_security_update_when_newer("v0.1.0-beta.66", &dates));
}

#[test]
fn a_nightly_built_after_the_fixed_stable_release_contains_the_fix() {
    let range = Some("<!-- temps-security-affects: v0.1.0-beta.60..v0.1.0 -->");
    let stable = published("v0.1.0", "2026-12-06T10:00:00Z", range);
    let later = published(
        "v0.1.0-nightly.20261208.aaaa1111",
        "2026-12-08T05:00:00Z",
        range,
    );
    let earlier = published(
        "v0.1.0-nightly.20261204.bbbb2222",
        "2026-12-04T05:00:00Z",
        range,
    );
    let dates = ReleaseDates::of(&[stable, later.clone(), earlier.clone()]);
    let current = "v0.1.0-nightly.20261128.4e35ef2b2";
    assert!(later.is_security_update_when_newer(current, &dates));
    assert!(!earlier.is_security_update_when_newer(current, &dates));
}

#[test]
fn a_range_from_a_nightly_to_a_beta_is_kept() {
    // Semver sorts every `nightly.*` above every `beta.*`, which made this
    // range look empty.
    let beta = release(
        "v0.1.0-beta.67",
        Some("<!-- temps-security-affects: v0.1.0-nightly.20261101.aaaa1111..v0.1.0-beta.67 -->"),
    );
    assert!(fixes(&beta, "v0.1.0-nightly.20261128.4e35ef2b2"));
    assert!(!fixes(&beta, "v0.1.0-nightly.20261031.bbbb2222"));
    // An inverted range within one line is still dropped.
    let inverted = release(
        "v0.1.0-beta.67",
        Some("<!-- temps-security-affects: v0.1.0-beta.67..v0.1.0-beta.60 -->"),
    );
    assert!(!inverted.is_security_release());
}

#[test]
fn a_nightly_does_not_claim_a_fix_from_an_unpublished_beta() {
    let nightly = published(
        "v0.1.0-nightly.20261205.aaaa1111",
        "2026-12-05T05:00:00Z",
        Some("<!-- temps-security-affects: v0.1.0-beta.60..v0.1.0-beta.68 -->"),
    );
    let current = "v0.1.0-nightly.20261128.4e35ef2b2";
    let before = ReleaseDates::of(std::slice::from_ref(&nightly));
    assert!(!nightly.is_security_update_when_newer(current, &before));
    // Once beta.68 is out, a nightly built after it does contain the fix.
    let fixed = published("v0.1.0-beta.68", "2026-12-04T10:00:00Z", None);
    let after = ReleaseDates::of(&[nightly.clone(), fixed]);
    assert!(nightly.is_security_update_when_newer(current, &after));
}
