// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether to install the release a download service offers as its newest.

use super::{normalize_release_tag, update_verdict_with, OrderingEvidence, UpdateVerdict};

/// `latest` as a release tag, if it may be installed without being named.
///
/// It becomes part of a download address, so it has to be a plain version.
/// `installed` is the running build's version if it comes from the same service:
/// `latest` then has to be at least as new. Going back takes a version the
/// operator names.
pub(super) fn checked(latest: &str, installed: Option<&str>) -> anyhow::Result<String> {
    let latest = normalize_release_tag(latest)?;
    let Some(installed) = installed else {
        return Ok(latest);
    };
    let installed = normalize_release_tag(installed)?;
    match update_verdict_with(&installed, &latest, &OrderingEvidence::default()) {
        UpdateVerdict::Available | UpdateVerdict::UpToDate => Ok(latest),
        UpdateVerdict::AheadOfChannel
        | UpdateVerdict::Undetermined
        | UpdateVerdict::Incomparable => Err(anyhow::anyhow!(
            "The newest release offered is {latest}, which is not newer than the installed \
             {installed}. Nothing was changed. To install it anyway, name it: --version {latest}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offered_release_is_installed_unless_it_is_older() {
        for (latest, installed, installs) in [
            ("v0.1.0-beta.10", Some("0.1.0-beta.9"), true),
            // The same version again repairs a damaged binary.
            ("v0.1.0-beta.9", Some("0.1.0-beta.9"), true),
            ("v0.1.0", Some("0.1.0-beta.9"), true),
            ("v0.1.0-beta.9", Some("0.1.0-beta.10"), false),
            ("v0.1.0-beta.9", Some("0.1.0"), false),
            // Nothing says which of these two is older.
            (
                "v0.1.0-nightly.20260101.abc1234",
                Some("0.1.0-beta.9"),
                false,
            ),
            // The running build comes from somewhere else.
            ("v0.1.0-beta.9", None, true),
        ] {
            let chosen = checked(latest, installed);
            assert_eq!(chosen.is_ok(), installs, "{latest} over {installed:?}");
            match chosen {
                Ok(tag) => assert_eq!(tag, latest),
                Err(error) => assert!(
                    error.to_string().contains(&format!("--version {latest}")),
                    "{error}"
                ),
            }
        }
    }

    #[test]
    fn only_a_version_becomes_part_of_an_address() {
        for tag in ["v1.0.0/../../x", "v1.0.0?x=1", "../v1.0.0", "", "latest"] {
            assert!(checked(tag, None).is_err(), "{tag}");
        }
    }
}
