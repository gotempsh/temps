// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "Resolve in the next release" (ADR 111, D1.5): ordered releases per
//! project, and the release a group is resolved after.
//!
//! A release is ordered by `released_at`: the creation time of the first
//! Temps deployment that carried it (a git deployment's release is its commit
//! SHA, ADR 033), or the time it was first seen when no deployment matches.
//! Ingest registers each release once per process; a bounded in-memory set of
//! releases already registered keeps that off the per-event path.

use std::sync::Arc;
use std::time::Duration;

use moka::future::Cache;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use super::super::types::ErrorTrackingError;

/// Longest release string Temps orders. Sentry caps a release at 200
/// characters; a longer one is stored on the event but never registered, so it
/// cannot reopen a group resolved in the next release.
pub const MAX_RELEASE_CHARS: usize = 250;

/// Releases remembered as registered, across all projects of this process.
const KNOWN_RELEASES_CAPACITY: u64 = 20_000;

/// Recent deployments whose commit SHA is registered as a release when a group
/// is resolved in the next release, so a release that is deployed but has not
/// reported an event yet still counts as the current one.
const DEPLOYMENTS_SYNCED_ON_RESOLVE: i64 = 20;

/// Releases, most recently seen first, among which the newest is chosen by
/// the release order. Comparing every pair is quadratic, so the candidates
/// are bounded; a release first seen before this many others is no longer
/// a candidate for "current".
const CURRENT_RELEASE_CANDIDATES: i64 = 200;

/// Registers the releases ingest sees.
pub struct ReleaseRegistry {
    db: Arc<DatabaseConnection>,
    known: Cache<(i32, String), ()>,
}

impl ReleaseRegistry {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            known: Cache::builder()
                .max_capacity(KNOWN_RELEASES_CAPACITY)
                .time_to_idle(Duration::from_secs(6 * 3600))
                .build(),
        }
    }

    /// Record `version` for `project_id` if it is new. One statement on the
    /// first sight of a release in this process, nothing afterwards. Called
    /// outside the ingest transaction, so a rolled-back event cannot leave
    /// the set claiming a release that was never written.
    pub async fn observe(
        &self,
        project_id: i32,
        version: Option<&str>,
        deployment_id: Option<i32>,
    ) -> Result<(), ErrorTrackingError> {
        let Some(version) = version.map(str::trim).filter(|v| valid_release(v)) else {
            return Ok(());
        };
        let key = (project_id, version.to_owned());
        if self.known.contains_key(&key) {
            return Ok(());
        }
        register_release(self.db.as_ref(), project_id, version, deployment_id).await?;
        self.known.insert(key, ()).await;
        Ok(())
    }
}

fn valid_release(version: &str) -> bool {
    !version.is_empty() && version.chars().count() <= MAX_RELEASE_CHARS && !version.contains('\0')
}

/// Insert a release unless it is known. `released_at` is the creation time of
/// the first deployment of the project with this commit SHA, else now; the
/// event's own deployment is only a link, never an order, because a DSN can
/// outlive the deployment it was issued for. A known release is left as it
/// is: `DO NOTHING` takes no lock on its row, so a push resolving groups
/// (groups, then releases) cannot deadlock with a console resolve (releases,
/// then groups). A release named before it shipped takes its deployment's
/// time in [`adopt_deployment_order`] instead.
pub(crate) async fn register_release<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    version: &str,
    deployment_id: Option<i32>,
) -> Result<(), ErrorTrackingError> {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO error_releases (project_id, version, released_at, first_seen_at, deployment_id) \
         SELECT $1, $2, COALESCE(d.created_at, NOW()), NOW(), \
                COALESCE(d.id, (SELECT id FROM deployments WHERE id = $3 AND project_id = $1)) \
         FROM (SELECT 1) one \
         LEFT JOIN LATERAL ( \
             SELECT id, created_at FROM deployments \
             WHERE project_id = $1 AND commit_sha = $2 \
             ORDER BY created_at, id LIMIT 1) d ON TRUE \
         ON CONFLICT (project_id, version) DO NOTHING",
        [project_id.into(), version.into(), deployment_id.into()],
    ))
    .await?;
    Ok(())
}

/// [`register_release`] for several versions at once, in one statement.
pub(crate) async fn register_releases<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
    versions: &[String],
) -> Result<(), ErrorTrackingError> {
    if versions.is_empty() {
        return Ok(());
    }
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO error_releases (project_id, version, released_at, first_seen_at, deployment_id) \
         SELECT $1, v.version, COALESCE(d.created_at, NOW()), NOW(), d.id \
         FROM (SELECT DISTINCT version FROM unnest($2::text[]) AS u(version)) v \
         LEFT JOIN LATERAL ( \
             SELECT id, created_at FROM deployments \
             WHERE project_id = $1 AND commit_sha = v.version \
             ORDER BY created_at, id LIMIT 1) d ON TRUE \
         ON CONFLICT (project_id, version) DO NOTHING",
        [project_id.into(), versions.to_vec().into()],
    ))
    .await?;
    Ok(())
}

/// Give the releases an event into a resolved group is compared with the
/// time of the first deployment that carried them, when they were first seen
/// before any did: the fix release the group was resolved in or after, and
/// the event's own release. Without this, a release named in "resolve in
/// release B" before B shipped keeps the time it was named, and an event from
/// a deployment made between the naming and B's deployment looks newer than B
/// and reopens the group. Only rows not yet ordered by a deployment are
/// touched, so once a release is ordered this matches nothing and locks
/// nothing. It runs after ingest has locked the group, the same order
/// (groups, then releases) every path that locks a release row uses.
pub(crate) async fn adopt_deployment_order<C: ConnectionTrait>(
    tx: &C,
    group_id: i32,
    release: Option<&str>,
) -> Result<(), ErrorTrackingError> {
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_releases f SET (released_at, deployment_id, ordered_by_deployment) = ( \
             SELECT d.created_at, d.id, TRUE FROM deployments d \
             WHERE d.project_id = f.project_id AND d.commit_sha = f.version \
             ORDER BY d.created_at, d.id LIMIT 1) \
         FROM error_groups g \
         WHERE g.id = $1 AND g.status = 'resolved' AND f.project_id = g.project_id \
           AND (f.version = g.resolved_in_release OR f.id = g.resolved_in_release_after_id \
                OR f.version = $2) \
           AND NOT f.ordered_by_deployment \
           AND EXISTS (SELECT 1 FROM deployments d \
                       WHERE d.project_id = f.project_id AND d.commit_sha = f.version)",
        [group_id.into(), release.map(str::trim).into()],
    ))
    .await?;
    Ok(())
}

/// Give the project's releases that recent ready deployments carried, and that
/// are not ordered by a deployment yet, the time of the first deployment of
/// their commit. A release named in "resolve in release B" before B shipped
/// keeps the time it was named until then, so a deployment made between the
/// naming and B's own would otherwise rank newer than B and be taken as the
/// current release.
///
/// Runs on its own, committed before the resolve's transaction begins: that
/// transaction reads releases before it locks groups, while ingest locks a
/// group before it updates releases ([`adopt_deployment_order`]). This
/// statement holds release rows only for itself and never waits on a group,
/// so the two cannot deadlock. Only rows not yet ordered are touched, so once
/// they are it matches nothing and locks nothing.
pub(crate) async fn adopt_recent_deployment_order<C: ConnectionTrait>(
    db: &C,
    project_id: i32,
) -> Result<(), ErrorTrackingError> {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_releases f SET (released_at, deployment_id, ordered_by_deployment) = ( \
             SELECT d.created_at, d.id, TRUE FROM deployments d \
             WHERE d.project_id = f.project_id AND d.commit_sha = f.version \
             ORDER BY d.created_at, d.id LIMIT 1) \
         WHERE f.project_id = $1 AND NOT f.ordered_by_deployment \
           AND f.version IN ( \
               SELECT commit_sha FROM deployments \
               WHERE project_id = $1 AND commit_sha IS NOT NULL AND commit_sha <> '' \
                 AND ready_at IS NOT NULL \
               ORDER BY created_at DESC, id DESC LIMIT $2)",
        [project_id.into(), DEPLOYMENTS_SYNCED_ON_RESOLVE.into()],
    ))
    .await?;
    Ok(())
}

/// The newest release of a project, after registering the commit SHAs of its
/// recent deployments that became ready. A group resolved in the next release
/// stays resolved for events from this release and older ones.
///
/// "Newest" is the release order ingest uses to decide whether an event
/// reopens a group (`error_release_cmp`: deployment time, else semantic
/// version, else first seen), so `2.0.0` stays current after an older
/// `1.9.7` reports. Among the recent candidates, a release no other one is
/// newer than wins; ties, and a set the order cannot rank, fall back to the
/// most recently seen.
///
/// Fails with a validation error when the project has no release at all:
/// there is nothing for "the next release" to come after.
pub(crate) async fn current_release<C: ConnectionTrait>(
    tx: &C,
    project_id: i32,
) -> Result<CurrentRelease, ErrorTrackingError> {
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO error_releases (project_id, version, released_at, first_seen_at, deployment_id) \
         SELECT DISTINCT ON (d.commit_sha) d.project_id, d.commit_sha, d.created_at, NOW(), d.id \
         FROM (SELECT project_id, commit_sha, created_at, id FROM deployments \
               WHERE project_id = $1 AND commit_sha IS NOT NULL AND commit_sha <> '' \
                 AND ready_at IS NOT NULL \
               ORDER BY created_at DESC, id DESC LIMIT $2) d \
         ORDER BY d.commit_sha, d.created_at, d.id \
         ON CONFLICT (project_id, version) DO NOTHING",
        [project_id.into(), DEPLOYMENTS_SYNCED_ON_RESOLVE.into()],
    ))
    .await?;
    let row = tx
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "WITH candidates AS ( \
                 SELECT id FROM error_releases WHERE project_id = $1 \
                 ORDER BY released_at DESC, id DESC LIMIT $2) \
             SELECT r.id, r.version FROM error_releases r \
             WHERE r.id IN (SELECT id FROM candidates) \
             ORDER BY NOT EXISTS ( \
                 SELECT 1 FROM error_releases o \
                 WHERE o.id IN (SELECT id FROM candidates) \
                   AND error_release_cmp(o, r) > 0) DESC, \
               r.released_at DESC, r.id DESC \
             LIMIT 1",
            [project_id.into(), CURRENT_RELEASE_CANDIDATES.into()],
        ))
        .await?
        .ok_or_else(|| {
            ErrorTrackingError::Validation(format!(
                "project {project_id} has no release yet, so an error group cannot be \
                 resolved in the next or current release; resolve it instead, name the \
                 release, or send events with a release"
            ))
        })?;
    Ok(CurrentRelease {
        id: row.try_get("", "id")?,
        version: row.try_get("", "version")?,
    })
}

/// How a `resolved` write is tied to releases (ADR 111, D1.5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ReleaseResolution {
    /// Resolved; the next event reopens it.
    #[default]
    Plain,
    /// Resolved after the project's newest release: only an event from a
    /// newer release reopens it.
    NextRelease,
    /// Resolved in the project's newest release: an event from it or a newer
    /// one reopens it.
    CurrentRelease,
    /// Resolved in this release, seen yet or not: an event from it or a
    /// newer one reopens it. The release is registered when it is named.
    InRelease(String),
}

impl ReleaseResolution {
    /// The resolution a request asks for with its three optional fields;
    /// at most one may be set.
    pub fn from_request(
        in_next_release: bool,
        in_current_release: bool,
        in_release: Option<String>,
    ) -> Result<Self, ErrorTrackingError> {
        let in_release = in_release.map(|v| v.trim().to_string());
        let asked = [in_next_release, in_current_release, in_release.is_some()]
            .into_iter()
            .filter(|set| *set)
            .count();
        if asked > 1 {
            return Err(ErrorTrackingError::Validation(
                "set at most one of in_next_release, in_current_release and in_release".into(),
            ));
        }
        if let Some(version) = in_release {
            if !valid_release(&version) {
                return Err(ErrorTrackingError::Validation(format!(
                    "in_release must be a release of 1 to {MAX_RELEASE_CHARS} characters"
                )));
            }
            return Ok(Self::InRelease(version));
        }
        Ok(if in_next_release {
            Self::NextRelease
        } else if in_current_release {
            Self::CurrentRelease
        } else {
            Self::Plain
        })
    }

    /// Release options only go with the `resolved` status.
    pub fn check_for_status(&self, status: &str) -> Result<(), ErrorTrackingError> {
        if *self != Self::Plain && status != "resolved" {
            return Err(ErrorTrackingError::Validation(format!(
                "in_next_release, in_current_release and in_release apply only to status \
                 'resolved', not '{status}'"
            )));
        }
        Ok(())
    }

    /// Order the releases recent deployments carried by their deployment,
    /// before the resolve's transaction reads the current release. Call it on
    /// the connection, not in that transaction; see
    /// [`adopt_recent_deployment_order`].
    pub(crate) async fn prepare<C: ConnectionTrait>(
        &self,
        db: &C,
        project_id: i32,
    ) -> Result<(), ErrorTrackingError> {
        match self {
            Self::NextRelease | Self::CurrentRelease => {
                adopt_recent_deployment_order(db, project_id).await
            }
            Self::Plain | Self::InRelease(_) => Ok(()),
        }
    }

    /// The release a group is resolved after (next release) and the
    /// release it is resolved in (current or named), read in `tx`.
    pub(crate) async fn targets<C: ConnectionTrait>(
        &self,
        tx: &C,
        project_id: i32,
    ) -> Result<(Option<CurrentRelease>, Option<String>), ErrorTrackingError> {
        Ok(match self {
            Self::Plain => (None, None),
            Self::NextRelease => (Some(current_release(tx, project_id).await?), None),
            Self::CurrentRelease => (None, Some(current_release(tx, project_id).await?.version)),
            Self::InRelease(version) => {
                // Known from now on, so a release newer by version or
                // deployment reopens the group before the fix release itself
                // reports; an unseen release that is neither is ordered from
                // this moment.
                register_release(tx, project_id, version, None).await?;
                (None, Some(version.clone()))
            }
        })
    }
}

/// The release a group is resolved after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentRelease {
    pub id: i32,
    pub version: String,
}

/// Version strings of releases by id, for display.
pub(crate) async fn release_versions<C: ConnectionTrait>(
    db: &C,
    ids: &[i32],
) -> Result<std::collections::HashMap<i32, String>, ErrorTrackingError> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let rows = db
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT id, version FROM error_releases WHERE id = ANY($1)",
            [ids.to_vec().into()],
        ))
        .await?;
    rows.into_iter()
        .map(|row| Ok((row.try_get("", "id")?, row.try_get("", "version")?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_strings_are_bounded() {
        assert!(valid_release("v1.2.3"));
        assert!(valid_release(&"a".repeat(MAX_RELEASE_CHARS)));
        assert!(!valid_release(""));
        assert!(!valid_release(&"a".repeat(MAX_RELEASE_CHARS + 1)));
        assert!(!valid_release("v1\0"));
    }
}
