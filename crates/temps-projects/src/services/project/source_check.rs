// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The source a write was checked against (ADR-136).
//!
//! A change of source waits for a second person while approvals are on. The
//! handler decides that from the project as it read it; a write that took
//! the row lock later could otherwise apply a decision made against a source
//! that has changed since: a save that needed no approval writing back the
//! source an approved change just replaced, or an approved change landing
//! over a newer one. Each source write compares the locked row with this
//! and refuses on a difference. An approved request also carries the whole
//! project state it was held against, and a write made in one transaction
//! compares that too, so it never lands over a newer edit of any setting.

use temps_entities::projects;
use temps_entities::source_type::SourceType;

use super::super::types::{Project, ProjectError};

/// Where a project's code comes from, as a request was checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedSource {
    pub source_type: SourceType,
    pub git_provider_connection_id: Option<i32>,
    pub git_url: Option<String>,
    /// Whether the URL is cloned rather than the owner and name.
    pub is_public_repo: bool,
    pub repo_owner: String,
    pub repo_name: String,
    pub main_branch: String,
    /// [`build_state`] when the decision read it: a write that names the
    /// build settings could otherwise put back the ones an approved change
    /// just replaced.
    pub build_state: Option<String>,
    /// For a replayed approval, the [`project_state`] it was held against.
    pub held_state: Option<String>,
}

/// Which parts of the project a comparison covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceParts {
    /// The source, and the held state when there is one: for a write made
    /// in one transaction, or the first read of one made in several.
    All,
    /// The source alone, for a later step of a save made in several
    /// transactions, whose own earlier steps have changed other settings.
    SourceOnly,
}

/// Fingerprint of a project's settings: what the source-changing requests
/// write. Bookkeeping that moves on its own (when it was last updated or
/// deployed, the webhook Temps registered, the provider type resolved from
/// the connection, whether a plugin runs it) is left out, so a deploy does
/// not make an approval stale, and a locked row gives the same fingerprint
/// as the joined read the approval gate made.
pub fn project_state(project: &Project) -> String {
    match serde_json::to_value(project) {
        Ok(settings) => settings_state(settings),
        Err(_) => temps_core::state_fingerprint(project),
    }
}

/// Fingerprint of how a project's code is turned into what runs: the root
/// directory, the preset and its settings (build and install commands,
/// Dockerfile, Compose file).
pub fn build_state(project: &Project) -> String {
    temps_core::state_fingerprint(&(
        &project.directory,
        &project.preset,
        &project.preset_config,
        project.pull_only_root_directory,
    ))
}

/// [`project_state`] of a project's settings as JSON.
pub fn settings_state(mut settings: serde_json::Value) -> String {
    if let Some(fields) = settings.as_object_mut() {
        for volatile in [
            "updated_at",
            "last_deployment",
            "gitlab_webhook_id",
            "github_webhook_id",
            "git_provider_type",
            "is_plugin",
        ] {
            fields.remove(volatile);
        }
    }
    temps_core::state_fingerprint(&settings)
}

impl CheckedSource {
    pub fn of_project(project: &Project) -> Self {
        Self {
            source_type: project.source_type,
            git_provider_connection_id: project.git_provider_connection_id,
            git_url: project.git_url.clone().filter(|url| !url.is_empty()),
            is_public_repo: project.is_public_repo,
            repo_owner: project.repo_owner.clone().unwrap_or_default(),
            repo_name: project.repo_name.clone().unwrap_or_default(),
            main_branch: project.main_branch.clone(),
            build_state: None,
            held_state: None,
        }
    }

    pub(super) fn of_row(row: &projects::Model) -> Self {
        Self {
            source_type: row.source_type,
            git_provider_connection_id: row.git_provider_connection_id,
            git_url: row.git_url.clone().filter(|url| !url.is_empty()),
            is_public_repo: row.is_public_repo,
            repo_owner: row.repo_owner.clone(),
            repo_name: row.repo_name.clone(),
            main_branch: row.main_branch.clone(),
            build_state: None,
            held_state: None,
        }
    }

    /// Refuse when the locked row's source differs from this one, or, for
    /// [`SourceParts::All`], its state differs from the held one.
    pub(super) fn ensure_unchanged(
        &self,
        locked: &projects::Model,
        parts: SourceParts,
    ) -> Result<(), ProjectError> {
        let mut now = Self::of_row(locked);
        now.held_state = self.held_state.clone();
        now.build_state = self.build_state.clone();
        let source_unchanged = &now == self;
        let current = || super::ProjectService::map_db_project_to_project(locked.clone());
        // Compared by every step: a save writes these in its last step only,
        // so no step of the same save has changed them before.
        let build_unchanged = self
            .build_state
            .as_ref()
            .is_none_or(|checked| &build_state(&current()) == checked);
        let state_unchanged = match (&self.held_state, parts) {
            (Some(held), SourceParts::All) => &project_state(&current()) == held,
            _ => true,
        };
        if source_unchanged && build_unchanged && state_unchanged {
            Ok(())
        } else {
            Err(ProjectError::SourceChangedWhileSaving {
                project_id: locked.id,
            })
        }
    }
}

/// [`CheckedSource::ensure_unchanged`] when the caller checked a source.
pub(super) fn ensure_source_unchanged(
    checked: Option<&CheckedSource>,
    locked: &projects::Model,
    parts: SourceParts,
) -> Result<(), ProjectError> {
    checked.map_or(Ok(()), |checked| checked.ensure_unchanged(locked, parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> projects::Model {
        projects::Model {
            id: 5,
            source_type: SourceType::Git,
            git_provider_connection_id: Some(4),
            git_url: Some(String::new()),
            repo_owner: "example-owner".to_string(),
            repo_name: "example-repository".to_string(),
            main_branch: "main".to_string(),
            ..super::super::tests::project_for_hosting_lock_test("checked-source")
        }
    }

    #[test]
    fn the_same_source_passes_and_an_empty_url_counts_as_none() {
        let checked = CheckedSource {
            git_url: None,
            ..CheckedSource::of_row(&row())
        };
        assert!(checked.ensure_unchanged(&row(), SourceParts::All).is_ok());
    }

    #[test]
    fn each_part_of_the_source_is_compared() {
        let checked = CheckedSource::of_row(&row());
        type Change = (&'static str, fn(&mut projects::Model));
        let changes: [Change; 7] = [
            ("type", |row| row.source_type = SourceType::DockerImage),
            ("connection", |row| row.git_provider_connection_id = Some(9)),
            ("url", |row| {
                row.git_url = Some("https://git.example.test/a/b.git".to_string())
            }),
            ("which repository is cloned", |row| {
                row.is_public_repo = !row.is_public_repo
            }),
            ("owner", |row| row.repo_owner = "other-owner".to_string()),
            ("repository", |row| row.repo_name = "other".to_string()),
            ("branch", |row| row.main_branch = "release".to_string()),
        ];
        for (part, change) in changes {
            let mut locked = row();
            change(&mut locked);
            assert!(
                matches!(
                    checked.ensure_unchanged(&locked, SourceParts::All),
                    Err(ProjectError::SourceChangedWhileSaving { project_id: 5 })
                ),
                "{part}"
            );
        }
    }

    #[test]
    fn a_held_state_is_compared_by_a_whole_write_only() {
        // One row: the fixture stamps the time it was built.
        let row = row();
        let held = project_state(&super::super::ProjectService::map_db_project_to_project(
            row.clone(),
        ));
        let checked = CheckedSource {
            held_state: Some(held),
            ..CheckedSource::of_row(&row)
        };
        assert!(checked.ensure_unchanged(&row, SourceParts::All).is_ok());
        // A newer edit of a setting outside the source.
        let mut edited = row.clone();
        edited.directory = "services/api".to_string();
        assert!(matches!(
            checked.ensure_unchanged(&edited, SourceParts::All),
            Err(ProjectError::SourceChangedWhileSaving { project_id: 5 })
        ));
        // A later step of a save made in several transactions compares the
        // source only: the save's own earlier steps changed other settings.
        assert!(checked
            .ensure_unchanged(&edited, SourceParts::SourceOnly)
            .is_ok());
        // Bookkeeping never makes it stale.
        let mut deployed = row.clone();
        deployed.updated_at += chrono::Duration::hours(1);
        deployed.github_webhook_id = Some(77);
        assert!(checked
            .ensure_unchanged(&deployed, SourceParts::All)
            .is_ok());
    }

    #[test]
    fn checked_build_settings_are_compared_by_every_step() {
        let row = row();
        let checked = CheckedSource {
            build_state: Some(build_state(
                &super::super::ProjectService::map_db_project_to_project(row.clone()),
            )),
            ..CheckedSource::of_row(&row)
        };
        for parts in [SourceParts::All, SourceParts::SourceOnly] {
            assert!(checked.ensure_unchanged(&row, parts).is_ok());
            let mut moved = row.clone();
            moved.directory = "services/other".to_string();
            assert!(checked.ensure_unchanged(&moved, parts).is_err());
            let mut rebuilt = row.clone();
            rebuilt.preset = temps_entities::preset::Preset::Static;
            assert!(checked.ensure_unchanged(&rebuilt, parts).is_err());
        }
    }

    #[test]
    fn nothing_checked_compares_nothing() {
        let mut locked = row();
        locked.main_branch = "release".to_string();
        assert!(ensure_source_unchanged(None, &locked, SourceParts::All).is_ok());
    }
}
