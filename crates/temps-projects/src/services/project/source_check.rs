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
//!
//! Whether anybody had to be asked is itself a decision that can be out of
//! date: checking a repository takes as long as its host likes, and an
//! environment may be protected, or approvals turned on, meanwhile. So a
//! write nobody approved asks again under its own lock, from what it is
//! about to leave ([`ensure_nobody_to_ask`]).

use sea_orm::{ActiveModelTrait, DatabaseConnection, DatabaseTransaction};
use temps_core::Clearance;
use temps_entities::approval_settings;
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
    /// For a replayed approval, its clearance: [`commit`] starts its run.
    pub approved: Option<Box<Clearance>>,
}

/// What the approval gate leaves a write of a project's source to check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SourceCheck {
    /// The gate does not cover this write: Temps makes it itself, or the
    /// request changes nothing a second person is asked about.
    #[default]
    NotGated,
    /// Approvals were off, so nobody was asked.
    ApprovalsOff,
    /// The gate decided from this.
    Against(CheckedSource),
}

/// What the gate settled without asking anybody, that may no longer hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unasked {
    /// Approvals were off.
    Anything,
    /// The request leaves the source as it is, which the write compares, and
    /// no environment was protected, so nobody looked at the build.
    Build,
}

/// There is no approval behind the write whose time could be over.
pub(super) static NO_APPROVAL: Clearance = Clearance::Settled;

impl SourceCheck {
    /// The clearance of the approved change behind the write, when it is one.
    pub(super) fn clearance(&self) -> &Clearance {
        match self {
            Self::NotGated | Self::ApprovalsOff => &NO_APPROVAL,
            Self::Against(checked) => checked.approved.as_deref().unwrap_or(&NO_APPROVAL),
        }
    }

    fn unasked(&self) -> Option<Unasked> {
        match self {
            Self::NotGated => None,
            Self::ApprovalsOff => Some(Unasked::Anything),
            // Only a replayed approval carries the state it was held against,
            // and the build was looked at when its state was kept.
            Self::Against(checked) => (checked.held_state.is_none()
                && checked.build_state.is_none())
            .then_some(Unasked::Build),
        }
    }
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

/// What turns the ref a pipeline names into what runs: where it is fetched
/// from, how it is built and the branch the environment follows. An approval
/// of a deployment only stands for these as they were when it was asked for:
/// the gate compares them, and the pipeline compares them again on the rows
/// it is queued from.
pub fn deploy_state(
    project: &Project,
    environment: &temps_entities::environments::Model,
) -> String {
    let source = CheckedSource::of_project(project);
    temps_core::state_fingerprint(&(
        source.source_type,
        source.git_provider_connection_id,
        &source.git_url,
        source.is_public_repo,
        &source.repo_owner,
        &source.repo_name,
        &source.main_branch,
        build_state(project),
        &environment.branch,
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
            approved: None,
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
            approved: None,
        }
    }

    /// Refuse when the locked row's source differs from this one, or, for
    /// [`SourceParts::All`], its state differs from the held one; and when the
    /// time of the approval behind the write is over.
    pub(super) fn ensure_unchanged(
        &self,
        locked: &projects::Model,
        parts: SourceParts,
    ) -> Result<(), ProjectError> {
        let mut now = Self::of_row(locked);
        now.held_state = self.held_state.clone();
        now.build_state = self.build_state.clone();
        now.approved = self.approved.clone();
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
        if !(source_unchanged && build_unchanged && state_unchanged) {
            return Err(ProjectError::SourceChangedWhileSaving {
                project_id: locked.id,
            });
        }
        if let Some(approved) = &self.approved {
            approved.in_time()?;
        }
        Ok(())
    }
}

/// Begin one transaction of a save `check` covers. Every transaction of such a
/// save begins here and ends in [`commit`].
pub(super) async fn begin(
    db: &DatabaseConnection,
    check: &SourceCheck,
) -> Result<DatabaseTransaction, ProjectError> {
    Ok(approval_settings::begin_cleared(db, check.clearance()).await?)
}

/// Commit one transaction of a save `check` covers. The first of them starts
/// the run of an approved save: one that only waited until its time was over
/// saves nothing, and one that saved something saves the rest.
pub(super) async fn commit(
    transaction: DatabaseTransaction,
    check: &SourceCheck,
) -> Result<(), ProjectError> {
    approval_settings::commit_cleared(transaction, check.clearance()).await
}

/// Save `project` in a transaction of its own, as [`commit`] does.
pub(super) async fn save(
    db: &DatabaseConnection,
    check: &SourceCheck,
    project: projects::ActiveModel,
) -> Result<(), ProjectError> {
    let transaction = begin(db, check).await?;
    project.update(&transaction).await?;
    commit(transaction, check).await
}

/// [`CheckedSource::ensure_unchanged`] when the gate read a source.
pub(super) fn ensure_source_unchanged(
    check: &SourceCheck,
    locked: &projects::Model,
    parts: SourceParts,
) -> Result<(), ProjectError> {
    match check {
        SourceCheck::NotGated | SourceCheck::ApprovalsOff => Ok(()),
        SourceCheck::Against(checked) => checked.ensure_unchanged(locked, parts),
    }
}

/// Order a write of the source with a save that protects one of the project's
/// environments. First in the transaction, before any row lock.
pub(super) async fn order_with_protection(
    transaction: &DatabaseTransaction,
    check: &SourceCheck,
    project_id: i32,
) -> Result<(), ProjectError> {
    if check.unasked().is_some() {
        temps_entities::environments::lock_project_protection(transaction, project_id).await?;
    }
    Ok(())
}

/// Refuse a write nobody was asked about when it needs a second person by now:
/// it turns the locked `before` into `after`, and approvals are on, and that
/// changes the source, or the build of a project with a protected
/// environment. What the gate settled itself is not asked again. The
/// transaction that wrote `after` is rolled back by the error. A write that
/// changes neither reads nothing.
pub(super) async fn ensure_nobody_to_ask(
    transaction: &DatabaseTransaction,
    check: &SourceCheck,
    before: &projects::Model,
    after: &projects::Model,
) -> Result<(), ProjectError> {
    let Some(unasked) = check.unasked() else {
        return Ok(());
    };
    let changes_source = unasked == Unasked::Anything
        && CheckedSource::of_row(before) != CheckedSource::of_row(after);
    let changes_build =
        || !super::build_change::changed_build_settings(before.clone(), after.clone()).is_empty();
    if !changes_source && !changes_build() {
        return Ok(());
    }
    let project_id = before.id;
    let approvals_on = temps_entities::approval_settings::enabled_for_write(transaction).await?;
    if !approvals_on
        || (!changes_source
            && !super::build_change::has_protected_environment(transaction, project_id).await?)
    {
        return Ok(());
    }
    tracing::warn!(
        project_id,
        changes_source,
        "Refused a project save: it needs a second person since the request was checked"
    );
    Err(ProjectError::SourceNeedsSecondPerson { project_id })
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

    /// Its request has been recorded as interrupted by then. Comparing starts
    /// nothing: the save may still wait for a lock. One that has started makes
    /// its later steps all the same.
    #[test]
    fn an_approved_save_is_refused_once_its_time_is_over() {
        let checked = |approved: &temps_core::ApprovedChange| {
            SourceCheck::Against(CheckedSource {
                approved: Some(Box::new(Clearance::approved(approved))),
                ..CheckedSource::of_row(&row())
            })
        };
        let change = || temps_core::ApprovedChange::new(41, "change_project_source");

        let late = change();
        late.run().end();
        assert!(matches!(
            ensure_source_unchanged(&checked(&late), &row(), SourceParts::All),
            Err(ProjectError::Clearance(
                temps_core::ClearanceRefused::RunEnded { request_id: 41, .. }
            ))
        ));

        let in_time = change();
        let check = checked(&in_time);
        assert!(ensure_source_unchanged(&check, &row(), SourceParts::All).is_ok());
        check.clearance().start().unwrap();
        assert!(!in_time.run().end(), "the save has started");
        assert!(ensure_source_unchanged(&check, &row(), SourceParts::SourceOnly).is_ok());
    }

    /// A settings save is several transactions, and the first that commits
    /// starts the run. One that began or committed by itself would save
    /// something after the time was over.
    #[test]
    fn every_write_of_a_settings_save_goes_through_the_check() {
        let source = include_str!("project_settings.rs");
        let from = source.find("ADR-136: a save checked against").unwrap();
        let to = source
            .find("pub async fn update_automatic_deploy(")
            .unwrap();
        let save = &source[from..to];
        for raw in ["self.db.begin()", "txn.commit()", ".update(self.db"] {
            assert!(!save.contains(raw), "{raw}");
        }
        assert!(save.contains("source_check::commit(txn, &checked_source)"));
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
        assert!(ensure_source_unchanged(&SourceCheck::NotGated, &locked, SourceParts::All).is_ok());
    }

    /// What [`ensure_nobody_to_ask`] answers for a write of `after`, with
    /// `stored` in the database and the protected environments it counts.
    async fn asked_again(
        check: &SourceCheck,
        after: &projects::Model,
        approvals_on: Option<bool>,
        protected: Option<i64>,
    ) -> Result<(), ProjectError> {
        use sea_orm::{DatabaseBackend, MockDatabase, TransactionTrait};
        use temps_entities::approval_settings;
        let now = chrono::Utc::now();
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        if let Some(enabled) = approvals_on {
            db = db.append_query_results([vec![approval_settings::Model {
                id: approval_settings::SETTINGS_ROW_ID,
                enabled,
                approver_mfa_min_age_hours: 24,
                request_ttl_hours: 24,
                updated_by: None,
                created_at: now,
                updated_at: now,
            }]]);
        }
        if let Some(count) = protected {
            db = db.append_query_results([vec![std::collections::BTreeMap::from([(
                "num_items",
                sea_orm::Value::from(count),
            )])]]);
        }
        let db = db.into_connection();
        let transaction = db.begin().await.unwrap();
        ensure_nobody_to_ask(&transaction, check, &row(), after).await
    }

    fn against(held: bool, build_seen: bool) -> SourceCheck {
        SourceCheck::Against(CheckedSource {
            held_state: held.then(|| "held".to_string()),
            build_state: build_seen.then(|| "build".to_string()),
            ..CheckedSource::of_row(&row())
        })
    }

    /// The database holds only the answers a case may ask for, so a case
    /// that reads more than it should fails.
    #[tokio::test]
    async fn a_write_nobody_approved_is_asked_about_again() {
        let build = projects::Model {
            directory: "apps/other".to_string(),
            ..row()
        };
        let source = projects::Model {
            repo_name: "other".to_string(),
            ..row()
        };
        let renamed = projects::Model {
            name: "Renamed".to_string(),
            ..row()
        };
        let approvals_off = SourceCheck::ApprovalsOff;
        let unprotected = against(false, false);
        for (check, what, after, approvals_on, protected, refused) in [
            (
                &approvals_off,
                "build, protected",
                &build,
                Some(true),
                Some(1),
                true,
            ),
            (
                &approvals_off,
                "build, not protected",
                &build,
                Some(true),
                Some(0),
                false,
            ),
            (
                &approvals_off,
                "build, still off",
                &build,
                Some(false),
                None,
                false,
            ),
            (&approvals_off, "source", &source, Some(true), None, true),
            (
                &approvals_off,
                "source, still off",
                &source,
                Some(false),
                None,
                false,
            ),
            (&approvals_off, "neither", &renamed, None, None, false),
            (
                &unprotected,
                "build, protected",
                &build,
                Some(true),
                Some(1),
                true,
            ),
            (
                &unprotected,
                "build, not protected",
                &build,
                Some(true),
                Some(0),
                false,
            ),
            (
                &unprotected,
                "build, off by now",
                &build,
                Some(false),
                None,
                false,
            ),
            // The gate read that the source stays, and the write compared it:
            // asking again could refuse the same request for ever.
            (&unprotected, "source", &source, None, None, false),
            (&unprotected, "neither", &renamed, None, None, false),
        ] {
            let result = asked_again(check, after, approvals_on, protected).await;
            match refused {
                true => assert!(
                    matches!(
                        result,
                        Err(ProjectError::SourceNeedsSecondPerson { project_id: 5 })
                    ),
                    "{what}, {check:?}: {result:?}"
                ),
                false => assert!(result.is_ok(), "{what}, {check:?}: {result:?}"),
            }
        }
        // Approved, decided with the build in view, or never a matter for the
        // gate: nothing is read.
        for check in [
            against(true, false),
            against(true, true),
            against(false, true),
            SourceCheck::NotGated,
        ] {
            for after in [&build, &source] {
                assert!(asked_again(&check, after, None, None).await.is_ok());
            }
        }
    }
}
