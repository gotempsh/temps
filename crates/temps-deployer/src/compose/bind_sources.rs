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
//!   outlives every deployment. Repository content is put into it under one
//!   rule (see [`storage`]): a file is written when it is absent, or replaced
//!   while it is still byte for byte what Temps last wrote there. Anything the
//!   application created, changed or deleted stays as the application left it,
//!   and nothing is ever deleted.
//!
//! Each distinct source gets its own directory, exactly like sources missing
//! from the repository always have. One source inside another is therefore not
//! shared through the outer one, and that is deliberate: a container that can
//! write to the parent of another service's mount source could replace it with
//! a symbolic link, which Docker follows on the host.

mod capture;
mod generations;
mod nofollow;
mod previous;
mod storage;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;
use yaml_serde::{Mapping, Value as YamlValue};

use self::capture::CaptureBudget;
use self::previous::{PreviousMount, PreviousSource};
use super::diagnostics::{collect_redactable_values, redact_compose_text};
use super::{ComposeDeployRequest, ComposeError, ComposeExecutor};

/// Where the per-deployment copies of read-only content live.
pub(super) const COMPOSE_FILES_DIR: &str = "compose-files";

/// Written into a generation once its stack starts.
const STARTED_MARKER: &str = "started";
/// Keys of `configs` and `secrets` files. No path starts like this.
const FILE_KEY_PREFIX: &str = "\0file:";
const SEED_PLAN: &str = "seeds.json";

/// How the content of one relative source reaches containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    /// A copy that belongs to this deployment.
    Generation,
    /// Persistent storage that repository content is put into.
    Seeded,
    /// Persistent storage that repository content is not put into.
    Persistent,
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
    /// Its canonical path in the checkout, when the checkout has it.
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

/// One writable source whose repository content is applied when the stack
/// starts, after the previous stack has stopped writing to it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Seed {
    /// As written in the Compose file, for messages.
    written: String,
    /// Name under the project's `binds` directory, and of the staged copy.
    storage: String,
    /// Whether every service of this deployment mounts it read-only.
    read_only: bool,
    /// What the running stack mounts instead, when this storage is new.
    previous: Option<PreviousSource>,
}

impl Seed {
    /// Whether the whole checkout is mounted.
    fn is_root(&self) -> bool {
        self.storage == ComposeExecutor::stable_bind_name(".")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SeedPlan {
    seeds: Vec<Seed>,
}

fn storage_error(path: &Path, reason: impl std::fmt::Display) -> ComposeError {
    ComposeError::FileWriteFailed {
        path: path.display().to_string(),
        reason: reason.to_string(),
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

    /// Records of what Temps wrote into each bind directory, kept next to
    /// `binds` so no container can see or change them.
    fn bind_records_dir(&self, project_name: &str) -> PathBuf {
        self.project_dir(project_name).join("bind-records")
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
        if sources.is_empty() {
            return Ok((compose_content.to_string(), Vec::new()));
        }
        let binds = self.binds_dir(&request.project_name);
        let records = self.bind_records_dir(&request.project_name);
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

        let mut warnings = Vec::new();
        let mut placed: Vec<(&Source, String, Disposition)> = Vec::new();
        for (key, source) in &sources {
            let name = Self::stable_bind_name(key);
            let disposition = {
                let (binds, records, name) = (binds.clone(), records.clone(), name.clone());
                let read_only = source.read_only();
                let in_checkout = source.in_checkout.is_some();
                let only_files = source.is_file_reference();
                let label = source.describe();
                let (disposition, warning) = blocking(&binds.clone(), move || {
                    storage::disposition(
                        &binds,
                        &records,
                        &name,
                        in_checkout,
                        read_only,
                        only_files,
                        &label,
                    )
                })
                .await?;
                warnings.extend(warning);
                disposition
            };
            placed.push((source, name, disposition));
        }
        warnings.extend(overlap_warnings(&sources, &placed));

        for (source, name, _) in &placed {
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

        // What the running stack mounts at the same places, for stacks started
        // by a version that mounted the checkout itself.
        let previous = self.previous_checkout_mounts(&request.project_name).await?;
        let mut plan = SeedPlan::default();
        let mut captures: Vec<(PathBuf, PathBuf, String)> = Vec::new();
        for ((key, source), (_, name, disposition)) in sources.iter().zip(placed.iter_mut()) {
            let services: Vec<(&str, &str)> = source
                .uses
                .iter()
                .filter_map(|usage| match &usage.reference {
                    Reference::Volume { service, .. } => {
                        Some((service.as_str(), usage.target.as_deref()?))
                    }
                    Reference::File { .. } | Reference::Device { .. } => None,
                })
                .collect();
            let mounts: Vec<&PreviousMount> = previous
                .iter()
                .filter(|mount| mount.is_volume(key, &services))
                .collect();
            // Left by an attempt that stopped the containers but did not finish
            // copying their files.
            let pending = if storage::is_unused(&binds, name)? {
                storage::read_pending(&records, name)?.filter(PreviousSource::is_on_disk)
            } else {
                None
            };
            if *disposition == Disposition::Generation
                && !source.is_file_reference()
                && (pending.is_some()
                    || mounts
                        .iter()
                        .any(|mount| mount.is_writable() && mount.still_on_disk().is_some()))
            {
                // Mounted read-only from now on, but the running stack can
                // still write to it, until it is stopped, or its data still
                // has to be copied.
                *disposition = Disposition::Seeded;
            }
            match (*disposition, &source.in_checkout) {
                (Disposition::Generation, Some(in_checkout)) => {
                    captures.push((
                        in_checkout.clone(),
                        generation_dir.join("files").join(&*name),
                        source.describe(),
                    ));
                    warnings.extend(mounts.iter().filter_map(|mount| mount.lost_warning()));
                    continue;
                }
                (Disposition::Seeded, Some(in_checkout)) => captures.push((
                    in_checkout.clone(),
                    generation_dir.join("seeds").join(&*name),
                    source.describe(),
                )),
                (Disposition::Generation | Disposition::Seeded, None)
                | (Disposition::Persistent, _) => {}
            }
            let adopted = if storage::is_unused(&binds, name)? {
                warnings.extend(mounts.iter().filter_map(|mount| mount.lost_warning()));
                match mounts.iter().find_map(|mount| mount.still_on_disk()) {
                    Some(previous) => Some(previous.clone()),
                    None => pending,
                }
            } else {
                storage::clear_pending(&records, name)?;
                None
            };
            // Without repository content there is nothing to put into it, but
            // how it is mounted from now on is recorded all the same.
            if *disposition == Disposition::Seeded
                || adopted.is_some()
                || storage::has_record(&records, name)?
            {
                plan.seeds.push(Seed {
                    written: source.written.clone(),
                    storage: name.clone(),
                    read_only: source.read_only(),
                    previous: adopted,
                });
            }
        }

        self.create_private_generation_dir(&request.project_name, &generation_dir)
            .await?;
        let seeds = plan.seeds.clone();
        let space_for = binds.clone();
        let capture_root = canonical_root.clone();
        let staged = blocking(&generation_dir, move || {
            // Everything is measured before anything is copied, while the
            // previous stack still runs and could run out of space with it.
            let mut budget = CaptureBudget::for_checkout();
            let mut needed: u64 = 0;
            for (from, to, label) in &captures {
                let bytes =
                    capture::measure_checkout_content(&capture_root, from, label, &mut budget)?;
                // Staged content is copied once more, into its storage.
                let copies = if to.components().any(|part| part.as_os_str() == "seeds") {
                    2
                } else {
                    1
                };
                needed = needed.saturating_add(bytes.saturating_mul(copies));
            }
            let adopted =
                measure_previous(&space_for, &seeds, &mut CaptureBudget::for_previous_stack())?;
            capture::require_free_space(&space_for, needed.saturating_add(adopted))?;
            let mut budget = CaptureBudget::for_checkout();
            for (from, to, label) in &captures {
                capture::copy_checkout_content(&capture_root, from, to, label, &mut budget)?;
            }
            Ok(adopted)
        })
        .await;
        let adopted_bytes = match staged {
            Ok(bytes) => bytes,
            Err(error) => {
                remove_tree_if_present(&generation_dir).await?;
                return Err(error);
            }
        };
        for seed in &plan.seeds {
            if let Some(previous) = &seed.previous {
                storage::write_pending(&records, &seed.storage, previous)?;
                warnings.push(format!(
                    "volume '{}' of the running stack is stored in the checkout of an earlier \
                     deployment ({}). Its files ({} MiB for all such volumes) are copied to {} \
                     before the new stack starts, and the original is left in place",
                    seed.written,
                    previous.path.display(),
                    adopted_bytes.div_ceil(1024 * 1024),
                    binds.join(&seed.storage).display(),
                ));
            }
        }
        let plan_path = generation_dir.join(SEED_PLAN);
        let encoded =
            serde_json::to_vec(&plan).map_err(|error| storage_error(&plan_path, error))?;
        tokio::fs::write(&plan_path, encoded)
            .await
            .map_err(|error| storage_error(&plan_path, error))?;

        for (source, name, disposition) in &placed {
            let location = match disposition {
                Disposition::Generation => generation_dir.join("files").join(name),
                Disposition::Seeded => binds.join(name),
                Disposition::Persistent => {
                    let location = binds.join(name);
                    let seeded = plan.seeds.iter().any(|seed| seed.storage == *name);
                    if !seeded && !location.exists() {
                        std::fs::create_dir_all(&location).map_err(|error| {
                            storage_error(
                                &location,
                                format!(
                                    "failed to create persistent directory for relative bind \
                                     '{}': {error}",
                                    source.written
                                ),
                            )
                        })?;
                    }
                    location
                }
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

    /// Put repository content into the stack's writable volumes. Runs once the
    /// previous stack has stopped, so nothing is replaced under a container
    /// that is using it and a failed preparation changes nothing.
    pub(super) async fn apply_bind_seeds(
        &self,
        project_name: &str,
        generation: &str,
    ) -> Result<Vec<String>, ComposeError> {
        Self::validate_service_dir_name(generation)?;
        let generation_dir = self.file_generation_dir(project_name, generation);
        let Some(plan) = read_plan(&generation_dir).await? else {
            // The stack mounts nothing from its checkout, or has none: one
            // written in Temps may mount the same storage, and write to it.
            let records = self.bind_records_dir(project_name);
            blocking(&generation_dir, move || storage::assume_writable(&records)).await?;
            return Ok(Vec::new());
        };
        let marker = generation_dir.join(STARTED_MARKER);
        tokio::fs::write(&marker, b"")
            .await
            .map_err(|error| storage_error(&marker, error))?;
        let binds = self.binds_dir(project_name);
        let records = self.bind_records_dir(project_name);
        let staged_root = generation_dir.join("seeds");
        let warnings = blocking(&generation_dir, {
            let staged_root = staged_root.clone();
            move || {
                if plan.seeds.is_empty() {
                    return Ok(Vec::new());
                }
                let _lock = storage::lock(&records)?;
                // The previous stack has stopped, so this is what it left.
                let mut budget = CaptureBudget::for_previous_copy();
                let needed = measure_seeds(&binds, &staged_root, &plan.seeds, &mut budget)?;
                capture::require_free_space(&binds, needed)?;
                let mut budget = CaptureBudget::for_previous_copy();
                let mut warnings = Vec::new();
                for seed in &plan.seeds {
                    warnings.extend(storage::apply_seed(
                        &binds,
                        &records,
                        &staged_root,
                        seed,
                        &mut budget,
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

    /// Measure once more what the running stack left in an earlier checkout,
    /// after building and pulling and right before it is stopped: it kept
    /// writing in the meantime.
    pub(super) async fn recheck_bind_seeds(
        &self,
        project_name: &str,
        generation: &str,
    ) -> Result<(), ComposeError> {
        let generation_dir = self.file_generation_dir(project_name, generation);
        let Some(plan) = read_plan(&generation_dir).await? else {
            return Ok(());
        };
        let binds = self.binds_dir(project_name);
        let staged_root = generation_dir.join("seeds");
        blocking(&generation_dir, move || {
            let mut budget = CaptureBudget::for_previous_stack();
            let needed = measure_seeds(&binds, &staged_root, &plan.seeds, &mut budget)?;
            capture::require_free_space(&binds, needed)
        })
        .await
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
            let Some((key, in_checkout)) =
                self.locate_in_checkout(canonical_root, compose_base, written, service, field)?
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
                    in_checkout,
                })
                .uses
                .push(usage);
            Ok(())
        };

        if let Some(services) = root.get("services").and_then(YamlValue::as_mapping) {
            for (service_name, definition) in services {
                let service_name = service_name.as_str().unwrap_or("<unknown>");
                let Some(entries) = definition.get("volumes").and_then(YamlValue::as_sequence)
                else {
                    continue;
                };
                for (index, entry) in entries.iter().enumerate() {
                    let Some(source) = Self::volume_source(entry) else {
                        continue;
                    };
                    if Self::is_named_volume_ref(&source) && !Self::is_explicit_bind_mount(entry) {
                        continue;
                    }
                    let (target, read_only) = mount_options(entry);
                    let usage = SourceUse {
                        reference: Reference::Volume {
                            service: service_name.to_string(),
                            index,
                        },
                        target,
                        read_only,
                    };
                    add(&source, usage, "volumes")?;
                }
            }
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

    /// Where `source` points in the checkout: its storage key and, when it
    /// exists, its canonical path. `None` for a path outside the checkout,
    /// which only an administrator can allow and which Temps leaves alone.
    fn locate_in_checkout(
        &self,
        canonical_root: &Path,
        compose_base: &Path,
        source: &str,
        service: &str,
        field: &str,
    ) -> Result<Option<(String, Option<PathBuf>)>, ComposeError> {
        if source.starts_with('/') || source.starts_with('~') || source.is_empty() {
            return Ok(None);
        }
        let key = Self::lexically_normalize(source);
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
            return Ok(Some((key, in_checkout)));
        }
        // The check is off for this project. A path that still resolves inside
        // the checkout would disappear with it; anything else is a host path
        // the administrator allowed.
        match std::fs::canonicalize(compose_base.join(&key)) {
            Ok(path) if path.starts_with(canonical_root) => Ok(Some((key, Some(path)))),
            Ok(_) => Ok(None),
            Err(_) => {
                let joined = compose_base.join(&key);
                let lexical = Self::lexically_normalize(&joined.to_string_lossy());
                Ok(Path::new(&lexical)
                    .starts_with(canonical_root)
                    .then_some((key, None)))
            }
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
    placed: &[(&Source, String, Disposition)],
) -> Vec<String> {
    let writable: Vec<&str> = placed
        .iter()
        .filter(|(_, _, disposition)| *disposition != Disposition::Generation)
        .map(|(source, _, _)| source.written.as_str())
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

/// Bytes to copy from where the previous stack kept its volumes, refusing what
/// cannot be copied. Storage that has something in it takes nothing.
fn measure_previous(
    binds: &Path,
    seeds: &[Seed],
    budget: &mut CaptureBudget,
) -> Result<u64, ComposeError> {
    for seed in seeds {
        if let Some(previous) = &seed.previous {
            if storage::is_unused(binds, &seed.storage)? {
                previous.check_readable(
                    &seed.written,
                    &binds.join(&seed.storage),
                    seed.is_root(),
                    budget,
                )?;
            }
        }
    }
    Ok(budget.bytes())
}

/// Bytes applying the seeds may still write: the previous stack's files and the
/// staged repository content.
fn measure_seeds(
    binds: &Path,
    staged_root: &Path,
    seeds: &[Seed],
    budget: &mut CaptureBudget,
) -> Result<u64, ComposeError> {
    let previous = measure_previous(binds, seeds, budget)?;
    let staged = measure_staged(staged_root, seeds, &mut CaptureBudget::for_checkout())?;
    Ok(previous.saturating_add(staged))
}

/// Each source on its own: the directory they are staged in is no content.
fn measure_staged(
    staged_root: &Path,
    seeds: &[Seed],
    budget: &mut CaptureBudget,
) -> Result<u64, ComposeError> {
    for seed in seeds {
        let source = staged_root.join(&seed.storage);
        match std::fs::symlink_metadata(&source) {
            Ok(_) => {
                capture::measure_checkout_content(staged_root, &source, &seed.written, budget)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage_error(&source, error)),
        }
    }
    Ok(budget.bytes())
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
