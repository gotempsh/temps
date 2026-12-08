// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Repository files a container keeps mounted.
//!
//! A deployment's checkout is deleted when its workflow ends, but a container
//! keeps its mounts for as long as it exists: everything it mounts has to live
//! somewhere else. Build contexts, `env_file`, `label_file`, `extends` and
//! `include` are read while deploying and need nothing here. What a running
//! container mounts from the checkout is moved when the stack is prepared:
//!
//! - **Read-only content** (a volume every service mounts `:ro` or
//!   `read_only: true`, and `configs`/`secrets` with `file:`) is copied to
//!   `<data dir>/compose-files/<project>/<generation>/files/`. The copy belongs
//!   to that deployment and is removed only once a later deployment is running
//!   and no container, running or stopped, mounts it (see [`generations`]).
//! - **Writable volumes** live in `<data dir>/compose/<project>/binds/`, the
//!   storage relative volumes that are not in the repository already used. It
//!   outlives every deployment. Repository content replaces a volume only while
//!   the whole volume is exactly what Temps last put there (see [`storage`]);
//!   otherwise the whole volume stays as the application left it. A volume that
//!   exists stays mounted whatever becomes of it in the repository.
//!
//! Where a running stack from an earlier version still has its volumes in a
//! checkout, the deployment is refused until the operator copied them (see
//! [`previous`]).
//!
//! Each distinct source gets its own directory, exactly like sources missing
//! from the repository always have. One source inside another is therefore not
//! shared through the outer one, and that is deliberate: a container that can
//! write to the parent of another service's mount source could replace it with
//! a symbolic link, which Docker follows on the host.

mod capture;
#[cfg(test)]
mod crash;
mod fingerprint;
mod generations;
mod nofollow;
pub(super) mod previous;
mod storage;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;
use yaml_serde::{Mapping, Value as YamlValue};

use self::capture::CaptureBudget;
use self::previous::{refuse_old_places, NewVolume, OldPlace, StackState};
use self::storage::Volumes;
use super::diagnostics::{collect_redactable_values, redact_compose_text};
use super::previous_stack::ChangedVolume;
use super::{ComposeDeployRequest, ComposeError, ComposeExecutor};

/// Where the per-deployment copies of read-only content live.
pub(super) const COMPOSE_FILES_DIR: &str = "compose-files";
/// In the data directory, with a directory for every project.
pub(crate) const VOLUME_RECORDS_PATH: &str = "compose-files/.volumes";

/// Written into a generation once its stack starts.
const STARTED_MARKER: &str = "started";
/// Keys of `configs` and `secrets` files. No path starts like this.
const FILE_KEY_PREFIX: &str = "\0file:";
const SEED_PLAN: &str = "seeds.json";
/// Staged copies of what storage is brought up to date with.
const SEEDS_DIR: &str = "seeds";

/// How the content of one relative source reaches containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    /// A copy that belongs to this deployment.
    Generation,
    /// Storage that outlives the deployment.
    Storage,
}

/// Where a source was written in the Compose model.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reference {
    Volume { service: String, index: usize },
    File { section: &'static str, name: String },
    Device { volume: String },
}

impl Reference {
    /// A short name for logs and errors.
    fn describe(&self, source: &str) -> String {
        match self {
            Self::Volume { service, .. } => format!("volume '{source}' of service '{service}'"),
            Self::File { section, name } => {
                let kind = section.trim_end_matches('s');
                format!("{kind} '{name}' (file '{source}')")
            }
            Self::Device { volume } => format!("named volume '{volume}' (device '{source}')"),
        }
    }
}

/// One use of a source.
#[derive(Debug, Clone)]
struct SourceUse {
    reference: Reference,
    /// The container path, for a service volume.
    target: Option<String>,
    read_only: bool,
}

/// Every use of one distinct source.
#[derive(Debug)]
struct Source {
    /// As written in the Compose file.
    written: String,
    uses: Vec<SourceUse>,
    /// The path it names in the repository, wherever the Compose file is.
    directory: String,
    /// Its canonical path in the checkout, when the checkout has it.
    in_checkout: Option<PathBuf>,
}

/// Where a source points in the checkout.
struct Located {
    /// Its path as written, normalized. Storage is named after it.
    key: String,
    directory: String,
    in_checkout: Option<PathBuf>,
}

impl Source {
    fn describe(&self) -> String {
        match self.uses.first() {
            Some(first) => first.reference.describe(&self.written),
            None => format!("'{}'", self.written),
        }
    }

    fn read_only(&self) -> bool {
        self.uses.iter().all(|usage| usage.read_only)
    }

    /// `configs` and `secrets` files are read-only content by definition and
    /// Compose never creates them, so a missing one is left for Compose to
    /// report.
    fn is_file_reference(&self) -> bool {
        self.uses
            .iter()
            .all(|usage| matches!(usage.reference, Reference::File { .. }))
    }
}

/// One volume whose storage is brought up to date when the stack starts, after
/// the previous stack has stopped writing to it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Seed {
    /// As written in the Compose file, for messages.
    written: String,
    /// Name under the project's `binds` directory, and of the staged copy.
    storage: String,
    /// Whether the repository has content for it.
    staged: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SeedPlan {
    seeds: Vec<Seed>,
    /// Where the running stack could write what these volumes start without.
    old_places: Vec<OldPlace>,
}

pub(super) fn storage_error(path: &Path, reason: impl std::fmt::Display) -> ComposeError {
    ComposeError::FileWriteFailed {
        path: path.display().to_string(),
        reason: reason.to_string(),
    }
}

/// Volumes a failed deployment changed and could not put back.
pub(super) struct NotUndone {
    pub error: ComposeError,
    /// The command that does, where there is one.
    pub put_back: Option<String>,
}

impl From<ComposeError> for NotUndone {
    fn from(error: ComposeError) -> Self {
        Self {
            error,
            put_back: None,
        }
    }
}

/// Run blocking filesystem work off the async runtime.
async fn blocking<T, F>(path: &Path, work: F) -> Result<T, ComposeError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ComposeError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| storage_error(path, format!("file copy task failed: {error}")))?
}

impl ComposeExecutor {
    fn binds_dir(&self, project_name: &str) -> PathBuf {
        self.project_dir(project_name).join("binds")
    }

    /// So the commands a refusal prints, which copy files there, work.
    async fn create_binds_dir(&self, project_name: &str) -> Result<(), ComposeError> {
        let binds = self.binds_dir(project_name);
        tokio::fs::create_dir_all(&binds)
            .await
            .map_err(|error| storage_error(&binds, error))
    }

    /// What Temps knows about the project's volumes. Not next to them: a stack
    /// written in Temps runs in the directory above and can mount all of it.
    pub(super) fn volume_records_dir(&self, project_name: &str) -> PathBuf {
        self.data_dir.join(VOLUME_RECORDS_PATH).join(project_name)
    }

    fn volumes(&self, project_name: &str) -> Volumes {
        Volumes::new(
            self.binds_dir(project_name),
            self.volume_records_dir(project_name),
        )
    }

    pub(super) fn compose_files_dir(&self, project_name: &str) -> PathBuf {
        self.data_dir.join(COMPOSE_FILES_DIR).join(project_name)
    }

    pub(super) fn file_generation_dir(&self, project_name: &str, generation: &str) -> PathBuf {
        self.compose_files_dir(project_name).join(generation)
    }

    /// Point every mount of checkout content at storage that outlives the
    /// checkout. Returns the model to write and the warnings the deployment
    /// log should show.
    ///
    /// Runs before Temps writes anything else into the checkout, so what is
    /// copied is the repository's own content. Nothing a running container can
    /// see changes here: the candidate only gets new files of its own.
    pub(super) async fn move_bind_sources_out_of_checkout(
        &self,
        checkout: &Path,
        compose_file: &str,
        request: &ComposeDeployRequest,
        compose_content: &str,
        generation: &str,
    ) -> Result<(String, Vec<String>), ComposeError> {
        Self::validate_service_dir_name(generation)?;
        let mut root = Self::parse_model(compose_content)?;
        let canonical_root = std::fs::canonicalize(checkout)
            .map_err(|error| storage_error(checkout, format!("cannot resolve it: {error}")))?;
        let compose_path = canonical_root.join(compose_file);
        let compose_base = std::fs::canonicalize(compose_path.parent().unwrap_or(&canonical_root))
            .map_err(|error| storage_error(&compose_path, format!("cannot resolve it: {error}")))?;

        let sources = self.checkout_sources(&root, &canonical_root, &compose_base)?;
        let generation_dir = self.file_generation_dir(&request.project_name, generation);
        // A retried attempt reuses nothing from an earlier one.
        remove_tree_if_present(&generation_dir).await?;
        let mut warnings = self.recover_volumes(&request.project_name).await?;
        if sources.is_empty() {
            self.checked_old_places(&request.project_name, &[], &mut warnings)
                .await?;
            return Ok((compose_content.to_string(), warnings));
        }
        let binds = self.binds_dir(&request.project_name);
        let volumes = self.volumes(&request.project_name);
        for path in [&binds, &generation_dir] {
            // Docker splits a short-form bind on ':', so a data directory
            // containing one would mount the wrong path rather than fail.
            if path.to_string_lossy().contains(':') {
                return Err(storage_error(
                    path,
                    "the Temps data directory path contains ':', which Docker treats as a \
                     bind-mount field separator; volumes cannot be mounted from it",
                ));
            }
        }

        let names = storage_names(&sources, &volumes)?;
        let mut placed: Vec<(&str, &Source, String, Disposition)> = Vec::new();
        for (key, source) in &sources {
            let name = names
                .get(key.as_str())
                .cloned()
                .unwrap_or_else(|| Self::stable_bind_name(key));
            // What exists stays mounted: an application may have written it.
            let storage = !source.is_file_reference()
                && (volumes.exists(&name)? || !source.read_only() || source.in_checkout.is_none());
            let disposition = if storage {
                Disposition::Storage
            } else {
                Disposition::Generation
            };
            placed.push((key, source, name, disposition));
        }
        warnings.extend(overlap_warnings(&sources, &placed));

        for (_, source, name, _) in &placed {
            for usage in &source.uses {
                if let Reference::Device { volume } = &usage.reference {
                    self.refuse_volume_in_checkout(
                        &request.project_name,
                        &root,
                        volume,
                        &binds.join(name),
                    )
                    .await?;
                }
            }
        }

        // Read-only ones too: the running stack may be able to write to them.
        let new: Vec<NewVolume<'_>> = placed
            .iter()
            .filter(|(_, source, _, _)| !source.is_file_reference())
            .map(|(key, source, name, _)| NewVolume {
                written: &source.written,
                key,
                services: source
                    .uses
                    .iter()
                    .filter_map(|usage| match &usage.reference {
                        Reference::Volume { service, .. } => {
                            Some((service.as_str(), usage.target.as_deref()?))
                        }
                        Reference::File { .. } | Reference::Device { .. } => None,
                    })
                    .collect(),
                storage: name,
            })
            .collect();
        let old_places = self
            .checked_old_places(&request.project_name, &new, &mut warnings)
            .await?;

        let mut plan = SeedPlan {
            old_places,
            ..SeedPlan::default()
        };
        let mut captures: Vec<(PathBuf, PathBuf, String, Disposition)> = Vec::new();
        for (_, source, name, disposition) in &placed {
            let to = match disposition {
                Disposition::Generation => "files",
                Disposition::Storage => {
                    plan.seeds.push(Seed {
                        written: source.written.clone(),
                        storage: name.clone(),
                        staged: source.in_checkout.is_some(),
                    });
                    SEEDS_DIR
                }
            };
            if let Some(in_checkout) = &source.in_checkout {
                captures.push((
                    in_checkout.clone(),
                    generation_dir.join(to).join(name),
                    source.describe(),
                    *disposition,
                ));
            }
        }

        self.create_private_generation_dir(&request.project_name, &generation_dir)
            .await?;
        self.remember_directories(&volumes, &placed).await?;
        let storage = binds.clone();
        let generation = generation_dir.clone();
        let capture_root = canonical_root.clone();
        let staged = blocking(&generation_dir, move || {
            // Everything is measured before anything is copied, while the
            // previous stack still runs and could run out of space with it.
            let mut budget = CaptureBudget::for_checkout();
            let (mut all, mut for_storage) = (0_u64, 0_u64);
            for (from, _, label, disposition) in &captures {
                let bytes =
                    capture::measure_checkout_content(&capture_root, from, label, &mut budget)?;
                all = all.saturating_add(bytes);
                if *disposition == Disposition::Storage {
                    for_storage = for_storage.saturating_add(bytes);
                }
            }
            capture::require_free_space(&generation, all)?;
            // Where it is not only renamed from there.
            if !capture::on_one_filesystem(&generation, &storage) {
                capture::require_free_space(&storage, for_storage)?;
            }
            let mut budget = CaptureBudget::for_checkout();
            for (from, to, label, _) in &captures {
                capture::copy_checkout_content(&capture_root, from, to, label, &mut budget)?;
            }
            Ok(())
        })
        .await;
        if let Err(error) = staged {
            remove_tree_if_present(&generation_dir).await?;
            return Err(error);
        }
        write_plan(&generation_dir, &plan).await?;

        for (_, source, name, disposition) in &placed {
            let location = match disposition {
                Disposition::Generation => generation_dir.join("files").join(name),
                Disposition::Storage => binds.join(name),
            };
            for usage in &source.uses {
                Self::set_reference(&mut root, &usage.reference, &location);
            }
        }
        let content =
            yaml_serde::to_string(&root).map_err(|error| ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: format!("failed to render persistent relative bind mounts: {error}"),
            })?;
        Ok((content, warnings))
    }

    /// Finish or undo what an interrupted deployment left half done. Runs
    /// before anything else looks at the project's volumes.
    pub(super) async fn recover_volumes(
        &self,
        project_name: &str,
    ) -> Result<Vec<String>, ComposeError> {
        let volumes = self.volumes(project_name);
        let binds = self.binds_dir(project_name);
        if !binds.exists() {
            return Ok(Vec::new());
        }
        blocking(&binds, move || {
            let _lock = volumes.lock()?;
            volumes.recover()
        })
        .await
    }

    /// Refuse a deployment that would start without files the running stack
    /// keeps in an earlier checkout. Returns the places that have none so far.
    async fn checked_old_places(
        &self,
        project_name: &str,
        new: &[NewVolume<'_>],
        warnings: &mut Vec<String>,
    ) -> Result<Vec<OldPlace>, ComposeError> {
        let volumes = self.volumes(project_name);
        let (places, unused) = self.old_places(project_name, new, &volumes).await?;
        if !places.is_empty() {
            self.create_binds_dir(project_name).await?;
        }
        refuse_old_places(project_name, &places, &volumes, &StackState::Running)?;
        warnings.extend(unused);
        Ok(places)
    }

    /// The same for a stack without a checkout, which may replace one that had
    /// one.
    pub(super) async fn refuse_old_places_of_inline_stack(
        &self,
        request: &ComposeDeployRequest,
        compose_content: &str,
        generation: &str,
    ) -> Result<Vec<String>, ComposeError> {
        Self::validate_service_dir_name(generation)?;
        let mut warnings = self.recover_volumes(&request.project_name).await?;
        let root = Self::parse_model(compose_content)?;
        let sources: Vec<(String, String, String, Option<String>)> = service_volumes(&root)
            .into_iter()
            .filter(|volume| !Self::is_dangerous_host_path(&volume.source))
            .map(|volume| {
                let key = Self::lexically_normalize(&volume.source);
                (volume.source, key, volume.service, volume.target)
            })
            .collect();
        let names: Vec<String> = sources
            .iter()
            .map(|(_, key, _, _)| Self::stable_bind_name(key))
            .collect();
        let new: Vec<NewVolume<'_>> = sources
            .iter()
            .zip(&names)
            .map(|((written, key, service, target), storage)| NewVolume {
                written,
                key,
                services: target
                    .iter()
                    .map(|target| (service.as_str(), target.as_str()))
                    .collect(),
                storage,
            })
            .collect();
        let old_places = self
            .checked_old_places(&request.project_name, &new, &mut warnings)
            .await?;
        let generation_dir = self.file_generation_dir(&request.project_name, generation);
        remove_tree_if_present(&generation_dir).await?;
        if !old_places.is_empty() {
            self.create_private_generation_dir(&request.project_name, &generation_dir)
                .await?;
            let plan = SeedPlan {
                seeds: Vec::new(),
                old_places,
            };
            write_plan(&generation_dir, &plan).await?;
        }
        Ok(warnings)
    }

    /// Bring the stack's volumes up to date. Runs once the previous stack has
    /// stopped, so nothing is replaced under a container that is using it and a
    /// failed preparation changes nothing.
    pub(super) async fn apply_bind_seeds(
        &self,
        project_name: &str,
        generation: &str,
    ) -> Result<Vec<String>, ComposeError> {
        Self::validate_service_dir_name(generation)?;
        let generation_dir = self.file_generation_dir(project_name, generation);
        let Some(plan) = read_plan(&generation_dir).await? else {
            return Ok(Vec::new());
        };
        let marker = generation_dir.join(STARTED_MARKER);
        tokio::fs::write(&marker, b"")
            .await
            .map_err(|error| storage_error(&marker, error))?;
        let volumes = self.volumes(project_name);
        // Looked at when the stack was stopped. This only finds something when
        // it was not.
        refuse_old_places(
            project_name,
            &plan.old_places,
            &volumes,
            &StackState::StoppedToLookAgain,
        )?;
        let staged_root = generation_dir.join(SEEDS_DIR);
        if plan.seeds.is_empty() {
            remove_tree_if_present(&staged_root).await?;
            return Ok(Vec::new());
        }
        // Only once nothing of an earlier deployment is aside any more can what
        // is aside later be told to be this one's.
        let (warnings, changed) = blocking(&generation_dir, {
            let (volumes, seeds) = (volumes.clone(), plan.seeds.clone());
            move || {
                let _lock = volumes.lock()?;
                let warnings = volumes.recover()?;
                let mut changed = Vec::new();
                for seed in &seeds {
                    changed.push(ChangedVolume {
                        storage: seed.storage.clone(),
                        was_new: !volumes.exists(&seed.storage)?,
                    });
                }
                Ok((warnings, changed))
            }
        })
        .await?;
        self.record_volume_changes(project_name, generation, changed)
            .await?;
        let warnings = blocking(&generation_dir, {
            let staged_root = staged_root.clone();
            let uses = self.volume_uses(project_name);
            move || {
                let _lock = volumes.lock()?;
                let mut warnings = warnings;
                for seed in &plan.seeds {
                    let staged = seed.staged.then(|| staged_root.join(&seed.storage));
                    warnings.extend(volumes.apply(
                        &seed.storage,
                        &seed.written,
                        staged.as_deref(),
                        &|| uses.of(&seed.storage),
                    )?);
                }
                Ok(warnings)
            }
        })
        .await?;
        // Staged copies were only ever input to the step above.
        remove_tree_if_present(&staged_root).await?;
        Ok(warnings)
    }

    fn volume_uses(&self, project_name: &str) -> VolumeUses {
        VolumeUses {
            executor: self.clone(),
            project_name: project_name.to_string(),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// Why a volume cannot be replaced now, when it cannot: a container that is
    /// not stopped has it, or that cannot be told.
    async fn volume_in_use(&self, project_name: &str, storage: &str) -> Option<String> {
        let mounted = match self.paths_in_use().await {
            Ok(mounted) => mounted,
            // Then nothing runs either.
            Err(ComposeError::DockerUnavailable(_)) => return None,
            Err(error) => {
                return Some(format!(
                    "Temps cannot tell whether a container uses it ({error})"
                ))
            }
        };
        // However the daemon reports the directories above it.
        let volume = Path::new(project_name).join("binds").join(storage);
        let parts: Vec<_> = volume.components().collect();
        mounted
            .iter()
            .any(|path| {
                let path: Vec<_> = path.components().collect();
                path.windows(parts.len()).any(|window| window == parts)
            })
            .then(|| "a running container uses it".to_string())
    }

    /// Remember which volume each directory of the repository uses, so that it
    /// is found again however a later Compose file leads there.
    async fn remember_directories(
        &self,
        volumes: &Volumes,
        placed: &[(&str, &Source, String, Disposition)],
    ) -> Result<(), ComposeError> {
        let used: BTreeMap<String, String> = placed
            .iter()
            .filter(|(_, _, _, disposition)| *disposition == Disposition::Storage)
            .map(|(_, source, name, _)| (source.directory.clone(), name.clone()))
            .collect();
        if used.is_empty() {
            return Ok(());
        }
        let volumes = volumes.clone();
        let records = volumes.path("");
        blocking(&records, move || {
            let _lock = volumes.lock()?;
            let before = volumes.directories()?;
            let mut directories = before.clone();
            directories.extend(used);
            if directories == before {
                return Ok(());
            }
            volumes.write_directories(&directories)
        })
        .await
    }

    /// Show `warnings` in the deployment's log and the server's.
    pub(super) async fn report_bind_warnings(request: &ComposeDeployRequest, warnings: &[String]) {
        if warnings.is_empty() {
            return;
        }
        let redact_values = collect_redactable_values(request);
        let lines: Vec<String> = warnings
            .iter()
            .map(|warning| redact_compose_text(warning, &redact_values))
            .collect();
        for line in &lines {
            warn!(project = %request.project_name, "{line}");
        }
        if let Some(sink) = &request.output_sink {
            (sink.0)(lines.iter().map(|line| format!("WARN {line}")).collect()).await;
        }
    }

    /// Look once more for files in earlier checkouts: after building and
    /// pulling, and once the stack that could write there has stopped.
    pub(super) async fn recheck_old_places(
        &self,
        project_name: &str,
        generation: &str,
        stack: &StackState,
    ) -> Result<(), ComposeError> {
        let generation_dir = self.file_generation_dir(project_name, generation);
        let Some(plan) = read_plan(&generation_dir).await? else {
            return Ok(());
        };
        refuse_old_places(
            project_name,
            &plan.old_places,
            &self.volumes(project_name),
            stack,
        )
    }

    /// Take back what [`Self::apply_bind_seeds`] did, for a deployment that has
    /// started nothing. Needs none of that deployment's own files.
    pub(super) async fn undo_bind_seeds(
        &self,
        project_name: &str,
        changed: &[ChangedVolume],
    ) -> Result<(), NotUndone> {
        let volumes = self.volumes(project_name);
        let changed = changed.to_vec();
        let uses = self.volume_uses(project_name);
        let failed = blocking(&self.data_dir.clone(), move || {
            let _lock = volumes.lock()?;
            let mut failed: Option<NotUndone> = None;
            for volume in changed.iter().rev() {
                let in_use = || uses.of(&volume.storage);
                let Err(error) = volumes.undo(&volume.storage, volume.was_new, &in_use) else {
                    continue;
                };
                // Whatever else can be put back still is.
                let put_back = volumes.put_back_command(&volume.storage);
                let earlier = failed.take().and_then(|failed| failed.put_back);
                failed = Some(NotUndone {
                    error,
                    put_back: match (earlier, put_back) {
                        (Some(earlier), Some(next)) => Some(format!("{earlier} && {next}")),
                        (earlier, next) => earlier.or(next),
                    },
                });
            }
            Ok(failed)
        })
        .await?;
        failed.map_or(Ok(()), Err)
    }

    async fn create_private_generation_dir(
        &self,
        project_name: &str,
        generation_dir: &Path,
    ) -> Result<(), ComposeError> {
        tokio::fs::create_dir_all(generation_dir)
            .await
            .map_err(|error| storage_error(generation_dir, error))?;
        // `0700` on the root is what keeps other host users out, as for
        // materialized secrets: the copies keep the modes the repository gave
        // them, because any uid a container runs as may need to read them.
        Self::set_mode(&self.data_dir.join(COMPOSE_FILES_DIR), 0o700).await?;
        Self::set_mode(&self.compose_files_dir(project_name), 0o700).await
    }

    fn parse_model(compose_content: &str) -> Result<YamlValue, ComposeError> {
        let mut root: YamlValue = yaml_serde::from_str(compose_content).map_err(|error| {
            ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: error.to_string(),
            }
        })?;
        root.apply_merge()
            .map_err(|error| ComposeError::InvalidComposeYaml {
                compose_source: "compose file".to_string(),
                reason: format!("failed to expand YAML merge keys: {error}"),
            })?;
        Ok(root)
    }

    /// Every distinct checkout path a container of this model would mount,
    /// keyed by the normalized path its storage is named after.
    fn checkout_sources(
        &self,
        root: &YamlValue,
        canonical_root: &Path,
        compose_base: &Path,
    ) -> Result<BTreeMap<String, Source>, ComposeError> {
        let mut sources: BTreeMap<String, Source> = BTreeMap::new();
        let mut add = |written: &str, usage: SourceUse, field: &str| {
            let service = match &usage.reference {
                Reference::Volume { service, .. } => service.as_str(),
                Reference::File { name, .. } => name.as_str(),
                Reference::Device { volume } => volume.as_str(),
            };
            let Some(Located {
                key,
                directory,
                in_checkout,
            }) = self.locate_in_checkout(canonical_root, compose_base, written, service, field)?
            else {
                return Ok::<(), ComposeError>(());
            };
            // A config or secret always is the repository's file, also when a
            // service mounts the same path as a writable volume.
            let key = match &usage.reference {
                Reference::File { .. } => format!("{FILE_KEY_PREFIX}{key}"),
                Reference::Volume { .. } | Reference::Device { .. } => key,
            };
            sources
                .entry(key)
                .or_insert_with(|| Source {
                    written: written.to_string(),
                    uses: Vec::new(),
                    directory,
                    in_checkout,
                })
                .uses
                .push(usage);
            Ok(())
        };

        for volume in service_volumes(root) {
            let usage = SourceUse {
                reference: Reference::Volume {
                    service: volume.service,
                    index: volume.index,
                },
                target: volume.target,
                read_only: volume.read_only,
            };
            add(&volume.source, usage, "volumes")?;
        }
        for (section, field) in [("configs", "configs.file"), ("secrets", "secrets.file")] {
            let Some(definitions) = root.get(section).and_then(YamlValue::as_mapping) else {
                continue;
            };
            for (name, definition) in definitions {
                let (Some(name), Some(file)) = (
                    name.as_str(),
                    definition.get("file").and_then(YamlValue::as_str),
                ) else {
                    continue;
                };
                let usage = SourceUse {
                    reference: Reference::File {
                        section,
                        name: name.to_string(),
                    },
                    target: None,
                    read_only: true,
                };
                add(file, usage, field)?;
            }
        }
        if let Some(volumes) = root.get("volumes").and_then(YamlValue::as_mapping) {
            for (name, definition) in volumes {
                let Some(options) = definition.get("driver_opts") else {
                    continue;
                };
                let mount_options = options.get("o").and_then(YamlValue::as_str).unwrap_or("");
                let mount_options: Vec<&str> = mount_options.split(',').collect();
                let bind = options.get("type").and_then(YamlValue::as_str) == Some("none")
                    || mount_options.contains(&"bind");
                let (Some(name), Some(device), true) = (
                    name.as_str(),
                    options.get("device").and_then(YamlValue::as_str),
                    bind,
                ) else {
                    continue;
                };
                let usage = SourceUse {
                    reference: Reference::Device {
                        volume: name.to_string(),
                    },
                    target: None,
                    // A named volume keeps the device it was created with, so
                    // it can never follow a per-deployment copy.
                    read_only: false,
                };
                add(device, usage, "volumes.driver_opts.device")?;
            }
        }
        // A file reference that is not in the checkout is Compose's to report.
        sources.retain(|_, source| source.in_checkout.is_some() || !source.is_file_reference());
        Ok(sources)
    }

    /// Where `source` points in the checkout. `None` for a path outside it,
    /// which only an administrator can allow and which Temps leaves alone.
    fn locate_in_checkout(
        &self,
        canonical_root: &Path,
        compose_base: &Path,
        source: &str,
        service: &str,
        field: &str,
    ) -> Result<Option<Located>, ComposeError> {
        if source.starts_with('/') || source.starts_with('~') || source.is_empty() {
            return Ok(None);
        }
        let key = Self::lexically_normalize(source);
        let joined = Self::lexically_normalize(&compose_base.join(&key).to_string_lossy());
        // By name, so that it stays the same whether the checkout has it or not.
        let directory = match Path::new(&joined).strip_prefix(canonical_root) {
            Ok(path) => Self::lexically_normalize(&path.to_string_lossy()),
            Err(_) => key.clone(),
        };
        let located = |in_checkout| Located {
            key: key.clone(),
            directory: directory.clone(),
            in_checkout,
        };
        if Self::filesystem_check(field, source).is_none_or(|check| self.enforced(check)) {
            // Refuses symbolic links that leave the checkout, and `..`.
            let path = Self::validate_confined_bind_path(
                canonical_root,
                compose_base,
                source,
                service,
                field,
            )?;
            let in_checkout = path.symlink_metadata().is_ok().then_some(path);
            return Ok(Some(located(in_checkout)));
        }
        // The check is off for this project. A path that still resolves inside
        // the checkout would disappear with it; anything else is a host path
        // the administrator allowed.
        match std::fs::canonicalize(compose_base.join(&key)) {
            Ok(path) if path.starts_with(canonical_root) => Ok(Some(located(Some(path)))),
            Ok(_) => Ok(None),
            Err(_) => Ok(Path::new(&joined)
                .starts_with(canonical_root)
                .then(|| located(None))),
        }
    }

    /// Replace one reference in the model with an absolute host path.
    fn set_reference(root: &mut YamlValue, reference: &Reference, location: &Path) {
        let location = location.to_string_lossy().replace('$', "$$");
        match reference {
            Reference::Volume { service, index } => {
                if let Some(entry) = root
                    .get_mut("services")
                    .and_then(|services| services.get_mut(service.as_str()))
                    .and_then(|service| service.get_mut("volumes"))
                    .and_then(YamlValue::as_sequence_mut)
                    .and_then(|entries| entries.get_mut(*index))
                {
                    set_volume_source(entry, location);
                }
            }
            Reference::File { section, name } => {
                if let Some(definition) = root
                    .get_mut(section)
                    .and_then(|definitions| definitions.get_mut(name.as_str()))
                    .and_then(YamlValue::as_mapping_mut)
                {
                    insert(definition, "file", location);
                }
            }
            Reference::Device { volume } => {
                if let Some(options) = root
                    .get_mut("volumes")
                    .and_then(|volumes| volumes.get_mut(volume.as_str()))
                    .and_then(|definition| definition.get_mut("driver_opts"))
                    .and_then(YamlValue::as_mapping_mut)
                {
                    insert(options, "device", location);
                }
            }
        }
    }
}

/// Whether containers use volumes, for blocking work.
struct VolumeUses {
    executor: ComposeExecutor,
    project_name: String,
    runtime: tokio::runtime::Handle,
}

impl VolumeUses {
    fn of(&self, storage: &str) -> Option<String> {
        self.runtime
            .block_on(self.executor.volume_in_use(&self.project_name, storage))
    }
}

/// The storage of every source, by key: the one named after the path as it is
/// written, or, when that does not exist, the one its directory of the
/// repository has used before, unless another source has that.
fn storage_names<'a>(
    sources: &'a BTreeMap<String, Source>,
    volumes: &Volumes,
) -> Result<BTreeMap<&'a str, String>, ComposeError> {
    let directories = volumes.directories()?;
    let mut names: BTreeMap<&str, String> = sources
        .keys()
        .map(|key| (key.as_str(), ComposeExecutor::stable_bind_name(key)))
        .collect();
    for (key, source) in sources {
        let Some(used) = directories.get(&source.directory) else {
            continue;
        };
        if source.is_file_reference()
            || volumes.exists(&ComposeExecutor::stable_bind_name(key))?
            || !volumes.exists(used)?
            || names.values().any(|taken| taken == used)
        {
            continue;
        }
        names.insert(key.as_str(), used.clone());
    }
    Ok(names)
}

/// One entry of a service's `volumes` that names a path.
struct ServiceVolume {
    service: String,
    index: usize,
    source: String,
    target: Option<String>,
    read_only: bool,
}

/// Whether the source of a service volume is an image, not a path.
pub(super) fn is_image_mount(entry: &YamlValue) -> bool {
    entry.get("type").and_then(YamlValue::as_str) == Some("image")
}

fn service_volumes(root: &YamlValue) -> Vec<ServiceVolume> {
    let mut volumes = Vec::new();
    let Some(services) = root.get("services").and_then(YamlValue::as_mapping) else {
        return volumes;
    };
    for (service, definition) in services {
        let Some(entries) = definition.get("volumes").and_then(YamlValue::as_sequence) else {
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let Some(source) = ComposeExecutor::volume_source(entry) else {
                continue;
            };
            if is_image_mount(entry)
                || (ComposeExecutor::is_named_volume_ref(&source)
                    && !ComposeExecutor::is_explicit_bind_mount(entry))
            {
                continue;
            }
            let (target, read_only) = mount_options(entry);
            volumes.push(ServiceVolume {
                service: service.as_str().unwrap_or("<unknown>").to_string(),
                index,
                source,
                target,
                read_only,
            });
        }
    }
    volumes
}

fn insert(mapping: &mut Mapping, key: &str, value: String) {
    mapping.insert(YamlValue::String(key.to_string()), YamlValue::String(value));
}

/// Replace the host side of one service volume, keeping its target and options.
pub(super) fn set_volume_source(entry: &mut YamlValue, source: String) {
    if let Some(short) = entry.as_str() {
        let Some((_, rest)) = short.split_once(':') else {
            return;
        };
        *entry = YamlValue::String(format!("{source}:{rest}"));
    } else if let Some(mapping) = entry.as_mapping_mut() {
        insert(mapping, "source", source);
    }
}

/// The container path of a volume entry and whether it is mounted read-only.
fn mount_options(entry: &YamlValue) -> (Option<String>, bool) {
    if let Some(short) = entry.as_str() {
        let mut parts = short.splitn(3, ':');
        let _ = parts.next();
        let target = parts.next().map(normalize_target);
        let read_only = parts
            .next()
            .is_some_and(|options| options.split(',').any(|option| option == "ro"));
        return (target, read_only);
    }
    let target = entry
        .get("target")
        .and_then(YamlValue::as_str)
        .map(normalize_target);
    let read_only = entry.get("read_only").and_then(YamlValue::as_bool) == Some(true);
    (target, read_only)
}

fn normalize_target(target: &str) -> String {
    let trimmed = target.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Sources inside one another used to show the same files; each now has its
/// own storage. Say so when one of them is written to.
fn overlap_warnings(
    sources: &BTreeMap<String, Source>,
    placed: &[(&str, &Source, String, Disposition)],
) -> Vec<String> {
    let writable: Vec<&str> = placed
        .iter()
        .filter(|(_, _, _, disposition)| *disposition == Disposition::Storage)
        .map(|(_, source, _, _)| source.written.as_str())
        .collect();
    let mut warnings = Vec::new();
    for (outer_key, outer) in sources {
        for (inner_key, inner) in sources {
            let nested = inner_key != outer_key
                && !inner.is_file_reference()
                && !outer.is_file_reference()
                && (outer_key == "." || inner_key.starts_with(&format!("{outer_key}/")));
            if !nested {
                continue;
            }
            let below = if outer_key == "." {
                inner_key.as_str()
            } else {
                inner_key
                    .strip_prefix(outer_key.as_str())
                    .unwrap_or(inner_key)
                    .trim_start_matches('/')
            };
            // A service that mounts the inner source over its place in the
            // outer one never sees the outer copy of it.
            let overlaid = |usage: &SourceUse| {
                inner.uses.iter().any(|inner| {
                    matches!(
                        (&usage.reference, &inner.reference),
                        (
                            Reference::Volume { service: outer, .. },
                            Reference::Volume { service: inner, .. }
                        ) if outer == inner
                    ) && match (&usage.target, &inner.target) {
                        (Some(outer), Some(inner)) => {
                            *inner == format!("{}/{below}", outer.trim_end_matches('/'))
                        }
                        (_, _) => false,
                    }
                })
            };
            let visible = !outer.uses.iter().all(overlaid);
            let written = writable.contains(&outer.written.as_str())
                || writable.contains(&inner.written.as_str());
            if visible && written {
                warnings.push(format!(
                    "volumes '{}' and '{}' are stored separately: what a container writes to one \
                     is not visible through the other. Mount the same path in both services to \
                     share files",
                    outer.written, inner.written
                ));
            }
        }
    }
    warnings
}

async fn write_plan(generation_dir: &Path, plan: &SeedPlan) -> Result<(), ComposeError> {
    let path = generation_dir.join(SEED_PLAN);
    let encoded = serde_json::to_vec(plan).map_err(|error| storage_error(&path, error))?;
    tokio::fs::write(&path, encoded)
        .await
        .map_err(|error| storage_error(&path, error))
}

async fn read_plan(generation_dir: &Path) -> Result<Option<SeedPlan>, ComposeError> {
    let path = generation_dir.join(SEED_PLAN);
    match tokio::fs::read(&path).await {
        Ok(encoded) => serde_json::from_slice(&encoded)
            .map(Some)
            .map_err(|error| storage_error(&path, error)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(storage_error(&path, error)),
    }
}

async fn remove_tree_if_present(path: &Path) -> Result<(), ComposeError> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(storage_error(path, format!("failed to remove it: {error}"))),
    }
}

#[cfg(test)]
mod docker_tests;
#[cfg(test)]
mod tests;
