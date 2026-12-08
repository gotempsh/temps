// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Short issue IDs (`SLUG-12`) and resolving issues from commit messages
//! ("Fixes SLUG-12").
//!
//! The number is allocated per project by a database trigger when a group
//! is inserted (migration `m20261209_000001_error_group_short_ids`); this
//! module formats it with the project slug, parses it back, and finds the
//! references a commit message makes.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
use temps_core::jobs::PushedCommit;

use super::super::types::{ErrorGroupDomain, ErrorTrackingError};
use super::activity::{ActivityDetails, ActivityKind};
use super::count_event::clear_ignore_users_many;
use super::GroupWorkflowService;

/// Longest commit message read for references; the rest is ignored.
pub const MAX_COMMIT_MESSAGE_CHARS: usize = 16 * 1024;
/// Most references acted on per push, so one push cannot resolve a whole
/// project's issues.
pub const MAX_REFERENCES_PER_PUSH: usize = 50;

/// `SLUG-12`: the project slug in upper case, a dash, the number.
pub fn format_short_id(slug: &str, number: i32) -> String {
    format!("{}-{number}", slug.to_uppercase())
}

/// Split `SLUG-12` into its upper-cased prefix and number. The prefix may
/// itself contain dashes and digits (`MY-APP-2-12` is `MY-APP-2`, 12).
pub fn parse_short_id(text: &str) -> Option<(String, i32)> {
    let text = text.trim();
    let (prefix, number) = text.rsplit_once('-')?;
    if prefix.is_empty()
        || !prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        || number.is_empty()
        || !number.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let number: i32 = number.parse().ok().filter(|n| *n > 0)?;
    Some((prefix.to_uppercase(), number))
}

/// The pattern of a closing keyword followed by one or more IDs separated by
/// commas or "and": `Fixes APP-1`, `closes: APP-1, APP-2 and APP-3`. `None`
/// only if the literal pattern failed to compile, which every parsing test
/// would catch.
fn fix_reference_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:fix(?:e[sd])?|resolve[sd]?|close[sd]?)\b:?\s+((?:[a-z0-9][a-z0-9-]*-\d+)(?:\s*(?:,|\band\b)\s*[a-z0-9][a-z0-9-]*-\d+)*)",
        )
        .ok()
    })
    .as_ref()
}

/// Every `(PREFIX, number)` a message closes, in order, without duplicates.
pub fn parse_fix_references(message: &str) -> Vec<(String, i32)> {
    let message: String = message.chars().take(MAX_COMMIT_MESSAGE_CHARS).collect();
    let mut found = Vec::new();
    let Some(pattern) = fix_reference_regex() else {
        return found;
    };
    for capture in pattern.captures_iter(&message) {
        let Some(list) = capture.get(1) else { continue };
        for part in list.as_str().split(',') {
            for id in part.split_whitespace() {
                if id.eq_ignore_ascii_case("and") {
                    continue;
                }
                if let Some(reference) = parse_short_id(id) {
                    if !found.contains(&reference) {
                        found.push(reference);
                    }
                }
            }
        }
    }
    found
}

/// Slugs of `project_ids`, in one query.
pub(crate) async fn project_slugs<C: ConnectionTrait>(
    db: &C,
    project_ids: &[i32],
) -> Result<HashMap<i32, String>, ErrorTrackingError> {
    if project_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, slug FROM projects WHERE id = ANY($1)",
            [project_ids.to_vec().into()],
        ))
        .await?;
    rows.into_iter()
        .map(|row| Ok((row.try_get("", "id")?, row.try_get("", "slug")?)))
        .collect()
}

/// Fill `short_id` on every group of a page, with one slug query.
pub(crate) async fn attach_short_ids<C: ConnectionTrait>(
    db: &C,
    groups: &mut [ErrorGroupDomain],
) -> Result<(), ErrorTrackingError> {
    let mut project_ids: Vec<i32> = groups
        .iter()
        .filter(|g| g.short_id_number.is_some())
        .map(|g| g.project_id)
        .collect();
    project_ids.sort_unstable();
    project_ids.dedup();
    let slugs = project_slugs(db, &project_ids).await?;
    for group in groups {
        group.short_id = match (group.short_id_number, slugs.get(&group.project_id)) {
            (Some(number), Some(slug)) => Some(format_short_id(slug, number)),
            _ => None,
        };
    }
    Ok(())
}

/// The upper-cased prefix and number a search box text names, when it is a
/// short ID. A search matches a group by it only when the prefix is the
/// group's project slug: numbers are per project, so `WEB-12` must never
/// find `API-12`.
pub fn search_short_id(search: &str) -> Option<(String, i32)> {
    parse_short_id(search)
}

/// SQL condition, for alias `g`, that a group is the short ID with the
/// prefix in parameter `$prefix` and the number in `$number`.
pub(crate) fn short_id_condition(prefix: usize, number: usize) -> String {
    format!(
        "(g.short_id_number = ${number} AND EXISTS (SELECT 1 FROM projects p \
         WHERE p.id = g.project_id AND upper(p.slug) = ${prefix}))"
    )
}

/// A group a pushed commit resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedByCommit {
    pub group_id: i32,
    /// `SLUG-12`, as the message named it.
    pub short_id: String,
    /// The SHA of the commit whose message named the group.
    pub commit: String,
    /// The release the group is resolved in: the commit the push deployed,
    /// which carries the fix.
    pub release: String,
}

/// The numbers a push closes in the project whose short IDs start with
/// `prefix`, each with the first commit that names it, in push order and
/// capped at [`MAX_REFERENCES_PER_PUSH`]. References to other projects'
/// IDs are ignored.
pub fn references_for_project(prefix: &str, commits: &[PushedCommit]) -> Vec<(i32, String)> {
    let prefix = prefix.to_uppercase();
    let mut found: Vec<(i32, String)> = Vec::new();
    for commit in commits {
        let sha = commit.sha.trim();
        if sha.is_empty() {
            continue;
        }
        for (reference_prefix, number) in parse_fix_references(&commit.message) {
            if reference_prefix != prefix || found.iter().any(|(n, _)| *n == number) {
                continue;
            }
            if found.len() == MAX_REFERENCES_PER_PUSH {
                return found;
            }
            found.push((number, sha.to_owned()));
        }
    }
    found
}

impl GroupWorkflowService {
    /// Resolve the groups of `project_id` that the messages of a push to its
    /// main branch close ("Fixes SLUG-12"), in the release of the commit the
    /// push deployed (`deployed_commit`): only an event from that release or
    /// a newer one reopens the group. Not the release of the commit that
    /// names it: in a push of several commits only the newest is deployed,
    /// and its deployment can be created before this runs, so a release for
    /// an earlier commit, first seen now, would sort after the deployment
    /// that carries the fix and that deployment's events could never reopen
    /// the group. A push to any other branch, or a tag, resolves
    /// nothing, so a fix counts once it lands, as with issues closed by a
    /// merge.
    ///
    /// Groups already resolved, and groups merged into another, are left
    /// alone; numbers that name no group are ignored. Each resolved group
    /// gets a `resolved_by_commit` activity entry with the commit, and the
    /// deployed commit is registered as a release (at its deployment's time
    /// when one exists), so a later release can be ordered against it even
    /// before the fix release reports an event. At
    /// most five statements whatever the push holds, the writes in one
    /// transaction.
    pub async fn resolve_from_commits(
        &self,
        project_id: i32,
        branch: Option<&str>,
        deployed_commit: &str,
        commits: &[PushedCommit],
    ) -> Result<Vec<ResolvedByCommit>, ErrorTrackingError> {
        let Some(branch) = branch.filter(|_| !commits.is_empty()) else {
            return Ok(Vec::new());
        };
        let Some(project) = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT slug, main_branch FROM projects WHERE id = $1",
                [project_id.into()],
            ))
            .await?
        else {
            // The project was deleted after the push was queued.
            return Ok(Vec::new());
        };
        let slug: String = project.try_get("", "slug")?;
        let main_branch: String = project.try_get("", "main_branch")?;
        if branch != main_branch {
            return Ok(Vec::new());
        }
        let slug = &slug;
        let references = references_for_project(slug, commits);
        if references.is_empty() {
            return Ok(Vec::new());
        }
        let (numbers, shas): (Vec<i32>, Vec<String>) = references.into_iter().unzip();
        // A push always names the commit it deployed; fall back to the
        // naming commit for one that does not.
        let releases: Vec<String> = shas
            .iter()
            .map(|sha| {
                if deployed_commit.is_empty() {
                    sha.clone()
                } else {
                    deployed_commit.to_owned()
                }
            })
            .collect();

        // A commit resolves a group once. A redelivered webhook, or a later
        // push that carries the same commit, must not resolve a group that
        // has regressed since: its `resolved_by_commit` activity, written in
        // the same transaction as the resolve, records that it was applied.
        let tx = self.db.begin().await?;
        let rows = tx
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE error_groups g SET status = 'resolved', updated_at = NOW(), \
                   status_changed_at = NOW(), ignore_until = NULL, ignore_until_event_count = NULL, \
                   ignore_until_user_count = NULL, ignore_user_count = 0, ignore_forever = FALSE, \
                   resolved_in_next_release = FALSE, resolved_in_release_after_id = NULL, \
                   resolved_in_release = refs.release \
                 FROM unnest($2::int[], $3::text[], $4::text[]) AS refs(n, sha, release) \
                 WHERE g.project_id = $1 AND g.short_id_number = refs.n \
                   AND g.merged_into_group_id IS NULL AND g.status <> 'resolved' \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM error_group_activity a \
                       WHERE a.error_group_id = g.id AND a.kind = $5 \
                         AND a.details->>'commit' = refs.sha) \
                 RETURNING g.id, g.short_id_number, refs.sha, refs.release",
                [
                    project_id.into(),
                    numbers.into(),
                    shas.into(),
                    releases.into(),
                    ActivityKind::ResolvedByCommit.as_str().into(),
                ],
            ))
            .await?;
        let mut resolved = Vec::with_capacity(rows.len());
        for row in rows {
            let number: i32 = row.try_get("", "short_id_number")?;
            resolved.push(ResolvedByCommit {
                group_id: row.try_get("", "id")?,
                short_id: format_short_id(slug, number),
                commit: row.try_get("", "sha")?,
                release: row.try_get("", "release")?,
            });
        }
        if resolved.is_empty() {
            tx.commit().await?;
            return Ok(resolved);
        }
        let group_ids: Vec<i32> = resolved.iter().map(|r| r.group_id).collect();
        clear_ignore_users_many(&tx, &group_ids).await?;
        // Without the release row, no newer release compares against the
        // fix and the group would never reopen.
        let fix_releases: Vec<String> = resolved.iter().map(|r| r.release.clone()).collect();
        super::next_release::register_releases(&tx, project_id, &fix_releases).await?;
        let details = resolved
            .iter()
            .map(|r| {
                serde_json::to_string(&ActivityDetails {
                    status: Some("resolved".into()),
                    release: Some(r.release.clone()),
                    commit: Some(r.commit.clone()),
                    short_id: Some(r.short_id.clone()),
                    ..ActivityDetails::default()
                })
                .map_err(|error| {
                    ErrorTrackingError::Validation(format!(
                        "activity details for error group {} do not serialize: {error}",
                        r.group_id
                    ))
                })
            })
            .collect::<Result<Vec<String>, _>>()?;
        tx.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_activity (project_id, error_group_id, kind, actor_user_id, details) \
             SELECT $1, a.id, $2, NULL, a.details::jsonb FROM unnest($3::int[], $4::text[]) AS a(id, details)",
            [
                project_id.into(),
                ActivityKind::ResolvedByCommit.as_str().into(),
                group_ids.into(),
                details.into(),
            ],
        ))
        .await?;
        tx.commit().await?;
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_ids_format_and_parse_back() {
        assert_eq!(format_short_id("my-app", 12), "MY-APP-12");
        assert_eq!(parse_short_id("MY-APP-12"), Some(("MY-APP".into(), 12)));
        assert_eq!(parse_short_id("my-app-2-7"), Some(("MY-APP-2".into(), 7)));
        assert_eq!(parse_short_id("APP-0"), None);
        assert_eq!(parse_short_id("APP-"), None);
        assert_eq!(parse_short_id("-12"), None);
        assert_eq!(parse_short_id("APP 12"), None);
        assert_eq!(parse_short_id("APP-99999999999"), None);
    }

    #[test]
    fn closing_keywords_are_case_insensitive() {
        for message in [
            "Fixes APP-12",
            "fixed app-12",
            "FIX APP-12",
            "Resolves APP-12",
            "resolved: APP-12",
            "Closes APP-12",
            "closed APP-12 in the parser",
        ] {
            assert_eq!(
                parse_fix_references(message),
                vec![("APP".into(), 12)],
                "{message}"
            );
        }
    }

    #[test]
    fn several_ids_in_one_message_are_all_found_once() {
        let refs = parse_fix_references(
            "Handle empty carts\n\nFixes APP-1, APP-2 and APP-3.\nAlso closes OTHER-9; fixes APP-1",
        );
        assert_eq!(
            refs,
            vec![
                ("APP".into(), 1),
                ("APP".into(), 2),
                ("APP".into(), 3),
                ("OTHER".into(), 9)
            ]
        );
    }

    #[test]
    fn mentions_without_a_closing_keyword_do_not_count() {
        assert!(parse_fix_references("See APP-12 for context").is_empty());
        assert!(parse_fix_references("prefixes APP-12").is_empty());
        assert!(parse_fix_references("Fixes the login page").is_empty());
    }

    fn commit(sha: &str, message: &str) -> PushedCommit {
        PushedCommit {
            sha: sha.into(),
            message: message.into(),
        }
    }

    #[test]
    fn a_push_keeps_only_this_projects_ids_with_the_first_commit_naming_each() {
        let commits = [
            commit("aaa111", "Fixes APP-1 and OTHER-2"),
            commit("bbb222", "closes app-3, APP-1"),
            commit("", "Fixes APP-9"),
        ];
        assert_eq!(
            references_for_project("app", &commits),
            vec![(1, "aaa111".to_string()), (3, "bbb222".to_string())]
        );
        assert!(references_for_project("OTHER-APP", &commits).is_empty());
    }

    #[test]
    fn a_push_acts_on_a_bounded_number_of_ids() {
        let ids: Vec<String> = (1..=MAX_REFERENCES_PER_PUSH + 10)
            .map(|n| format!("APP-{n}"))
            .collect();
        let commits = [commit("ccc333", &format!("Fixes {}", ids.join(", ")))];
        assert_eq!(
            references_for_project("APP", &commits).len(),
            MAX_REFERENCES_PER_PUSH
        );
    }

    #[test]
    fn a_search_for_a_short_id_names_its_number() {
        assert_eq!(search_short_id("app-42"), Some(("APP".to_string(), 42)));
        assert_eq!(search_short_id("timeout"), None);
    }
}
