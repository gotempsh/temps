// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which tag an image source deploys (ADR-140 D2).
//!
//! `tag` follows one tag and reacts to its digest moving. The other three
//! choose among the repository's tags: the highest semantic version inside a
//! range, the tag that sorts last, or the tag with the largest number. An
//! optional pattern narrows the candidates and, through its first capture
//! group, names the part of the tag that is compared.

use std::cmp::Ordering;

use regex::{Regex, RegexBuilder};
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use utoipa::ToSchema;

use crate::image_ref::is_valid_tag;

/// Longest pattern accepted. A tag is at most 128 characters; a pattern that
/// needs more than this to describe one is not describing a tag.
pub const MAX_PATTERN_LENGTH: usize = 256;
/// Longest version requirement accepted.
pub const MAX_RANGE_LENGTH: usize = 128;
/// Compiled-program limit for a pattern. The `regex` crate matches in linear
/// time; this bounds the memory a pattern can ask for.
const PATTERN_SIZE_LIMIT: usize = 256 * 1024;

/// How a source chooses its tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    /// Follow one tag; deploy when its digest changes.
    Tag,
    /// The highest semantic version that satisfies a range.
    Semver,
    /// The tag that sorts last.
    Alphabetical,
    /// The tag with the largest number.
    Numerical,
}

impl PolicyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tag => "tag",
            Self::Semver => "semver",
            Self::Alphabetical => "alphabetical",
            Self::Numerical => "numerical",
        }
    }

    /// The kind a stored `policy` column names.
    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "tag" => Some(Self::Tag),
            "semver" => Some(Self::Semver),
            "alphabetical" => Some(Self::Alphabetical),
            "numerical" => Some(Self::Numerical),
            _ => None,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("Policy 'tag' needs the tag to follow (for example 'latest')")]
    MissingTag,

    #[error(
        "Tag '{tag}' is not a valid image tag: use 1 to 128 letters, digits, '_', '.' or '-', \
         not starting with '.' or '-'"
    )]
    InvalidTag { tag: String },

    #[error("Policy 'semver' needs a version range (for example '>=1.0.0, <2.0.0' or '*')")]
    MissingRange,

    #[error("Version range '{range}' is not valid: {reason}")]
    InvalidRange { range: String, reason: String },

    #[error("Field '{field}' does not apply to policy '{policy}'; remove it")]
    UnexpectedField {
        field: &'static str,
        policy: &'static str,
    },

    #[error("Tag pattern is {length} characters long; the limit is {limit}")]
    PatternTooLong { length: usize, limit: usize },

    #[error("Tag pattern is not a valid regular expression: {reason}")]
    InvalidPattern { reason: String },

    #[error("Stored policy '{policy}' of image source {source_id} is not one this version knows")]
    UnknownStoredPolicy { source_id: i32, policy: String },
}

/// A tag filter. The whole tag must match; the first capture group, when the
/// pattern has one and it took part in the match, is the text compared.
#[derive(Debug, Clone)]
pub struct TagPattern {
    regex: Regex,
}

impl TagPattern {
    pub fn compile(pattern: &str) -> Result<Self, PolicyError> {
        if pattern.len() > MAX_PATTERN_LENGTH {
            return Err(PolicyError::PatternTooLong {
                length: pattern.len(),
                limit: MAX_PATTERN_LENGTH,
            });
        }
        // Anchored here so `v\d+` cannot match in the middle of an unrelated
        // tag. The wrapper is non-capturing: the pattern's own first group
        // stays group 1.
        let regex = RegexBuilder::new(&format!("^(?:{pattern})$"))
            .size_limit(PATTERN_SIZE_LIMIT)
            .build()
            .map_err(|error| PolicyError::InvalidPattern {
                reason: match error {
                    regex::Error::CompiledTooBig(_) => {
                        "the pattern is too large once compiled".to_string()
                    }
                    other => other.to_string(),
                },
            })?;
        Ok(Self { regex })
    }

    /// The text to compare for `tag`, or `None` when the tag does not match.
    fn key<'t>(&self, tag: &'t str) -> Option<&'t str> {
        let captures = self.regex.captures(tag)?;
        Some(captures.get(1).map_or(tag, |group| group.as_str()))
    }
}

/// A validated policy, ready to choose a tag.
#[derive(Debug, Clone)]
pub enum Policy {
    Tag(String),
    Semver {
        range: VersionReq,
        pattern: Option<TagPattern>,
    },
    Alphabetical {
        pattern: Option<TagPattern>,
    },
    Numerical {
        pattern: Option<TagPattern>,
    },
}

impl Policy {
    /// Validate a policy as written. Fields that do not belong to the kind
    /// are refused rather than ignored, so a stored row never carries a value
    /// that looks like it means something.
    pub fn compile(
        kind: PolicyKind,
        tag: Option<&str>,
        semver_range: Option<&str>,
        tag_pattern: Option<&str>,
    ) -> Result<Self, PolicyError> {
        fn present(value: Option<&str>) -> Option<&str> {
            value.map(str::trim).filter(|value| !value.is_empty())
        }
        let (tag, semver_range, tag_pattern) =
            (present(tag), present(semver_range), present(tag_pattern));
        let unexpected = |field: &'static str| PolicyError::UnexpectedField {
            field,
            policy: kind.as_str(),
        };

        if kind != PolicyKind::Tag && tag.is_some() {
            return Err(unexpected("tag"));
        }
        if kind != PolicyKind::Semver && semver_range.is_some() {
            return Err(unexpected("semver_range"));
        }
        let pattern = || tag_pattern.map(TagPattern::compile).transpose();

        match kind {
            PolicyKind::Tag => {
                if tag_pattern.is_some() {
                    return Err(unexpected("tag_pattern"));
                }
                let tag = tag.ok_or(PolicyError::MissingTag)?;
                if !is_valid_tag(tag) {
                    return Err(PolicyError::InvalidTag {
                        tag: tag.to_string(),
                    });
                }
                Ok(Self::Tag(tag.to_string()))
            }
            PolicyKind::Semver => {
                let range = semver_range.ok_or(PolicyError::MissingRange)?;
                if range.len() > MAX_RANGE_LENGTH {
                    return Err(PolicyError::InvalidRange {
                        range: range.chars().take(32).collect(),
                        reason: format!("it is longer than {MAX_RANGE_LENGTH} characters"),
                    });
                }
                let parsed =
                    VersionReq::parse(range).map_err(|error| PolicyError::InvalidRange {
                        range: range.to_string(),
                        reason: error.to_string(),
                    })?;
                Ok(Self::Semver {
                    range: parsed,
                    pattern: pattern()?,
                })
            }
            PolicyKind::Alphabetical => Ok(Self::Alphabetical {
                pattern: pattern()?,
            }),
            PolicyKind::Numerical => Ok(Self::Numerical {
                pattern: pattern()?,
            }),
        }
    }

    /// The single tag a `tag` policy follows; `None` when the policy has to
    /// see the repository's tag list.
    pub fn fixed_tag(&self) -> Option<&str> {
        match self {
            Self::Tag(tag) => Some(tag),
            Self::Semver { .. } | Self::Alphabetical { .. } | Self::Numerical { .. } => None,
        }
    }

    /// Choose among `tags`. `None` when nothing qualifies. Ties (two tags
    /// with the same version or number) go to the tag that sorts last, so the
    /// choice does not depend on the order the registry listed them in.
    pub fn select<'t>(&self, tags: &'t [String]) -> Option<&'t str> {
        match self {
            Self::Tag(tag) => tags.iter().map(String::as_str).find(|t| t == tag),
            Self::Semver { range, pattern } => best(tags, pattern.as_ref(), |key| {
                let version = Version::parse(key.strip_prefix(['v', 'V']).unwrap_or(key)).ok()?;
                range.matches(&version).then_some(version)
            }),
            Self::Alphabetical { pattern } => {
                best(tags, pattern.as_ref(), |key| Some(key.to_string()))
            }
            Self::Numerical { pattern } => best(tags, pattern.as_ref(), number_of),
        }
    }
}

/// The rank of a number written in digits, of any length: a build number or
/// a timestamp may not fit an integer type. Without its leading zeros, a
/// longer number is the larger one, and two of the same length compare as
/// text. `None` for anything but digits.
fn number_of(key: &str) -> Option<(usize, String)> {
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let digits = key.trim_start_matches('0');
    Some((digits.len(), digits.to_string()))
}

/// The tag whose key ranks highest, among the tags that match `pattern` and
/// for which `rank` yields a key.
fn best<'t, K: Ord>(
    tags: &'t [String],
    pattern: Option<&TagPattern>,
    rank: impl Fn(&str) -> Option<K>,
) -> Option<&'t str> {
    let mut winner: Option<(K, &'t str)> = None;
    for tag in tags {
        if !is_valid_tag(tag) {
            continue;
        }
        let key = match pattern {
            Some(pattern) => match pattern.key(tag) {
                Some(key) => key,
                None => continue,
            },
            None => tag.as_str(),
        };
        let Some(rank) = rank(key) else {
            continue;
        };
        let better = match &winner {
            None => true,
            Some((best_rank, best_tag)) => match rank.cmp(best_rank) {
                Ordering::Greater => true,
                Ordering::Equal => tag.as_str() > *best_tag,
                Ordering::Less => false,
            },
        };
        if better {
            winner = Some((rank, tag.as_str()));
        }
    }
    winner.map(|(_, tag)| tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(|tag| tag.to_string()).collect()
    }

    fn compile(
        kind: PolicyKind,
        tag: Option<&str>,
        range: Option<&str>,
        pattern: Option<&str>,
    ) -> Policy {
        Policy::compile(kind, tag, range, pattern).expect("valid policy")
    }

    #[test]
    fn tag_policy_follows_one_tag_and_never_lists() {
        let policy = compile(PolicyKind::Tag, Some(" latest "), None, None);
        assert_eq!(policy.fixed_tag(), Some("latest"));
        assert_eq!(policy.select(&tags(&["v1", "latest"])), Some("latest"));
        assert_eq!(policy.select(&tags(&["v1"])), None);
    }

    #[test]
    fn tag_policy_validation() {
        assert_eq!(
            Policy::compile(PolicyKind::Tag, None, None, None).err(),
            Some(PolicyError::MissingTag)
        );
        assert_eq!(
            Policy::compile(PolicyKind::Tag, Some("  "), None, None).err(),
            Some(PolicyError::MissingTag)
        );
        assert!(matches!(
            Policy::compile(PolicyKind::Tag, Some("a/b"), None, None),
            Err(PolicyError::InvalidTag { .. })
        ));
        assert_eq!(
            Policy::compile(PolicyKind::Tag, Some("latest"), Some("*"), None).err(),
            Some(PolicyError::UnexpectedField {
                field: "semver_range",
                policy: "tag"
            })
        );
        assert_eq!(
            Policy::compile(PolicyKind::Tag, Some("latest"), None, Some("v.*")).err(),
            Some(PolicyError::UnexpectedField {
                field: "tag_pattern",
                policy: "tag"
            })
        );
    }

    #[test]
    fn semver_takes_the_highest_version_in_range() {
        let policy = compile(PolicyKind::Semver, None, Some(">=1.2.0, <2.0.0"), None);
        assert_eq!(policy.fixed_tag(), None);
        assert_eq!(
            policy.select(&tags(&[
                "1.2.0",
                "v1.10.0",
                "1.9.9",
                "2.0.0",
                "latest",
                "1.11.0-rc.1",
                "0.9.0",
            ])),
            Some("v1.10.0"),
            "numeric, not lexical, ordering; pre-releases and out-of-range versions excluded"
        );
        assert_eq!(policy.select(&tags(&["latest", "main", "3.0.0"])), None);
    }

    #[test]
    fn semver_star_ignores_prereleases_and_non_versions() {
        let policy = compile(PolicyKind::Semver, None, Some("*"), None);
        assert_eq!(
            policy.select(&tags(&["1.0.0", "2.0.0-beta.1", "sha-abc", "1.5"])),
            Some("1.0.0")
        );
    }

    #[test]
    fn semver_with_a_capture_group_compares_the_captured_version() {
        let policy = compile(
            PolicyKind::Semver,
            None,
            Some("^1"),
            Some(r"release-(\d+\.\d+\.\d+)-amd64"),
        );
        assert_eq!(
            policy.select(&tags(&[
                "release-1.2.0-amd64",
                "release-1.3.0-arm64",
                "release-1.2.5-amd64",
                "1.9.0",
            ])),
            Some("release-1.2.5-amd64")
        );
    }

    #[test]
    fn equal_versions_resolve_the_same_way_whatever_the_listing_order() {
        let policy = compile(PolicyKind::Semver, None, Some("*"), None);
        assert_eq!(policy.select(&tags(&["1.0.0", "v1.0.0"])), Some("v1.0.0"));
        assert_eq!(policy.select(&tags(&["v1.0.0", "1.0.0"])), Some("v1.0.0"));
    }

    #[test]
    fn semver_validation() {
        assert_eq!(
            Policy::compile(PolicyKind::Semver, None, None, None).err(),
            Some(PolicyError::MissingRange)
        );
        assert!(matches!(
            Policy::compile(PolicyKind::Semver, None, Some("not a range"), None),
            Err(PolicyError::InvalidRange { .. })
        ));
        assert!(matches!(
            Policy::compile(PolicyKind::Semver, None, Some(&"1".repeat(200)), None),
            Err(PolicyError::InvalidRange { .. })
        ));
        assert_eq!(
            Policy::compile(PolicyKind::Semver, Some("latest"), Some("*"), None).err(),
            Some(PolicyError::UnexpectedField {
                field: "tag",
                policy: "semver"
            })
        );
    }

    #[test]
    fn numerical_orders_by_number_not_by_text() {
        let policy = compile(
            PolicyKind::Numerical,
            None,
            None,
            Some(r"main-[0-9a-f]+-(\d+)"),
        );
        assert_eq!(
            policy.select(&tags(&[
                "main-aaaa-9",
                "main-bbbb-100",
                "main-cccc-20",
                "dev-dddd-999",
                "main-eeee-x",
            ])),
            Some("main-bbbb-100")
        );

        let bare = compile(PolicyKind::Numerical, None, None, None);
        assert_eq!(bare.select(&tags(&["9", "10", "latest"])), Some("10"));
        assert_eq!(bare.select(&tags(&["latest"])), None);
    }

    /// A number too large for an integer still ranks as a number: it is not
    /// passed over for a smaller one, and it is found when it is alone.
    #[test]
    fn numerical_ranks_numbers_of_any_length() {
        let bare = compile(PolicyKind::Numerical, None, None, None);
        assert_eq!(
            bare.select(&tags(&[
                "18446744073709551615",
                "18446744073709551616",
                "9999999999999999999",
            ])),
            Some("18446744073709551616")
        );
        assert_eq!(
            bare.select(&tags(&["20261223101500123456789"])),
            Some("20261223101500123456789")
        );
        // Leading zeros do not make a number larger, and equal numbers go to
        // the tag that sorts last, as every tie does.
        assert_eq!(bare.select(&tags(&["0100", "99", "000"])), Some("0100"));
        assert_eq!(bare.select(&tags(&["7", "007", "6"])), Some("7"));
        assert_eq!(bare.select(&tags(&["0", "000"])), Some("000"));
        assert_eq!(bare.select(&tags(&["-1", "1.0", "1e3", "v2"])), None);
    }

    #[test]
    fn alphabetical_takes_the_tag_that_sorts_last() {
        let policy = compile(
            PolicyKind::Alphabetical,
            None,
            None,
            Some(r"\d{4}-\d{2}-\d{2}"),
        );
        assert_eq!(
            policy.select(&tags(&["2026-01-31", "2026-11-02", "latest", "2026-02-01"])),
            Some("2026-11-02")
        );
    }

    #[test]
    fn a_pattern_must_match_the_whole_tag() {
        let policy = compile(PolicyKind::Alphabetical, None, None, Some("v1"));
        assert_eq!(policy.select(&tags(&["v10", "xv1", "v1"])), Some("v1"));
    }

    #[test]
    fn an_alternation_cannot_escape_the_anchors() {
        let policy = compile(PolicyKind::Alphabetical, None, None, Some("a|b"));
        assert_eq!(policy.select(&tags(&["ab", "zb", "a"])), Some("a"));
    }

    #[test]
    fn invalid_tags_from_a_registry_are_never_selected() {
        let policy = compile(PolicyKind::Alphabetical, None, None, None);
        assert_eq!(
            policy.select(&tags(&["zzz/../etc", "-zz", "abc"])),
            Some("abc")
        );
    }

    #[test]
    fn pattern_validation() {
        assert!(matches!(
            Policy::compile(PolicyKind::Numerical, None, None, Some("(")),
            Err(PolicyError::InvalidPattern { .. })
        ));
        assert_eq!(
            Policy::compile(PolicyKind::Numerical, None, None, Some(&"a".repeat(257))).err(),
            Some(PolicyError::PatternTooLong {
                length: 257,
                limit: 256
            })
        );
        // Counted repetition that compiles to a large program is refused by
        // the size limit instead of being allowed to allocate.
        assert!(matches!(
            Policy::compile(
                PolicyKind::Numerical,
                None,
                None,
                Some(r"(?:\pL{1000}){1000}")
            ),
            Err(PolicyError::InvalidPattern { .. })
        ));
    }

    #[test]
    fn stored_policy_names_round_trip() {
        for kind in [
            PolicyKind::Tag,
            PolicyKind::Semver,
            PolicyKind::Alphabetical,
            PolicyKind::Numerical,
        ] {
            assert_eq!(PolicyKind::from_stored(kind.as_str()), Some(kind));
        }
        assert_eq!(PolicyKind::from_stored("newest"), None);
    }
}
