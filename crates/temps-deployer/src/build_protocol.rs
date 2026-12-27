// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Versioned wire contract for building an image on an authenticated node.
//!
//! The request is `multipart/form-data`: a small JSON `spec` field followed by
//! a streamed `context` tar field. The response is newline-delimited JSON
//! [`BuildEvent`] values. This contract depends on neither replica placement
//! nor container execution, so a build-only agent can implement it unchanged.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path};

use crate::BuildResult;

mod pulled_images;
pub use pulled_images::{dockerfile_pulled_images, PulledImages, PulledImagesError};

// Internal opt-in for generated Dockerfiles whose app context was widened.
// Archive builders evaluate root exclusions independently of app-specific rules;
// ordinary custom Dockerfiles retain Docker's specific-file precedence.
pub const WORKSPACE_ROOT_IGNORE_MARKER: &str = "# temps: preserve-workspace-root-ignore";

/// The original protocol, which carries no build-argument values. A control
/// plane still sends it for a build without any, so a worker that has not
/// been upgraded keeps receiving those builds.
pub const BUILD_PROTOCOL_VERSION: u16 = 1;
/// Adds [`BuildSpec::build_args`]. Sent only when a build has values, so an
/// agent that predates it refuses the build (unknown version) instead of
/// silently building without them.
pub const BUILD_PROTOCOL_VERSION_BUILD_ARGS: u16 = 2;
/// Adds [`BuildSpec::pull_base_images`]. Sent only when that is set, so an
/// agent that predates it refuses the build instead of using the images it
/// has.
pub const BUILD_PROTOCOL_VERSION_PULL: u16 = 3;
pub const MAX_BUILD_SPEC_BYTES: usize = 256 * 1024;
/// The route a worker build is sent to, and what a sealed spec is bound to.
pub const BUILD_PATH: &str = "/agent/images/build";
/// The multipart field holding a spec encrypted to the node's key (see
/// [`temps_core::sealed_request`]). Used when the spec holds build-argument
/// values. An agent that predates it refuses the build, because it expects a
/// plain `spec` field first, so it can never build without them.
pub const SEALED_BUILD_SPEC_FIELD: &str = "sealed_spec";
/// Largest sealed spec a worker reads: a full spec after encryption and base64.
pub const MAX_SEALED_BUILD_SPEC_BYTES: usize = MAX_BUILD_SPEC_BYTES * 2;
pub const MAX_BUILD_CONTEXT_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_BUILD_CONTEXT_ENTRIES: usize = 100_000;
pub const MAX_BUILD_EVENT_BYTES: usize = 64 * 1024;
/// Most build arguments one worker build may receive.
pub const MAX_BUILD_ARGS: usize = 512;
/// Longest build-argument name a worker accepts.
pub const MAX_BUILD_ARG_NAME_LEN: usize = 256;
/// Largest single build-argument value a worker accepts.
pub const MAX_BUILD_ARG_VALUE_BYTES: usize = 32 * 1024;
/// Largest total of build-argument names and values in one spec. Leaves room
/// for the rest of the spec (and JSON escaping) under [`MAX_BUILD_SPEC_BYTES`].
pub const MAX_BUILD_ARGS_BYTES: usize = 128 * 1024;

/// Operator settings persisted on each node. These are control-plane operations,
/// independent of the proxy request path. Existing agents keep their fixed limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub struct BuildLimits {
    pub concurrency: u16,
    pub queue_wait_seconds: u32,
    pub build_timeout_seconds: u32,
}

impl Default for BuildLimits {
    fn default() -> Self {
        Self {
            concurrency: 1,
            queue_wait_seconds: 300,
            build_timeout_seconds: 1800,
        }
    }
}

impl BuildLimits {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=32).contains(&self.concurrency)
            || !(1..=1800).contains(&self.queue_wait_seconds)
            || !(1..=14400).contains(&self.build_timeout_seconds)
        {
            return Err("Builder limits require concurrency 1–32, queue wait 1–1800 seconds and build timeout 1–14400 seconds".into());
        }
        Ok(())
    }
}

/// Paths are relative to the root of the tar archive.
///
/// Deliberately not `Debug`: [`BuildSpec::build_args`] holds variable values,
/// and a stray `{:?}` must not be able to put them in a log.
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct BuildSpec {
    pub version: u16,
    pub image_name: String,
    pub dockerfile: String,
    pub platform: Option<String>,
    /// BuildKit's predefined `BUILDKIT_CACHE_MOUNT_NS`: the control plane's
    /// per-project/environment/ref namespace for `RUN --mount=type=cache`.
    /// Not a project variable and not a credential, so it is the one build
    /// argument a worker receives. Without it, every project built on the
    /// same worker shares writable cache mounts. Optional on the wire: an
    /// agent that predates it ignores the field and builds as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_namespace: Option<String>,
    /// Values for the Dockerfile's `ARG` instructions, applied exactly as
    /// `docker build --build-arg` would be (protocol v2). The control plane
    /// decides which values may leave it -- never one marked secret or a
    /// platform credential -- and sends only names the Dockerfile declares.
    /// A spec holding them is encrypted to the node's key
    /// ([`SEALED_BUILD_SPEC_FIELD`]). They are held in memory on both sides;
    /// neither side writes them to disk or to a log.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub build_args: BTreeMap<String, String>,
    /// Labels for the built image, `sh.temps.image.*` keys only: which install,
    /// project and deployment built it, so housekeeping can recognise the
    /// image once the database rows naming it are gone. Not values a build
    /// reads. Optional on the wire: an agent that predates it ignores the
    /// field and builds an unlabelled image, as before.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// [`crate::BuildRequest::pull_base_images`] (protocol v3).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pull_base_images: bool,
}

/// Prefix every image label a worker build accepts must start with. Its own
/// namespace, not `sh.temps.*` at large: containers inherit their image's
/// labels, and a container's `sh.temps.*` labels are Temps' container config
/// (`sh.temps.project_id`, `sh.temps.managed`), which an image must never set.
pub const IMAGE_LABEL_PREFIX: &str = "sh.temps.image.";

/// Most labels one worker build accepts.
pub const MAX_IMAGE_LABELS: usize = 16;

/// Longest label key or value a worker build accepts.
pub const MAX_IMAGE_LABEL_LEN: usize = 256;

/// BuildKit's predefined build argument that prefixes every cache mount ID.
pub const CACHE_MOUNT_NAMESPACE_ARG: &str = "BUILDKIT_CACHE_MOUNT_NS";

/// Longest cache namespace a worker accepts; the control plane sends 64 hex
/// characters.
pub const MAX_CACHE_NAMESPACE_LEN: usize = 128;

/// Whether `namespace` is safe to hand to BuildKit as a cache mount ID prefix.
pub fn is_valid_cache_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace.len() <= MAX_CACHE_NAMESPACE_LEN
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Build arguments Docker accepts without an `ARG` declaration.
const PREDEFINED_BUILD_ARGS: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "FTP_PROXY",
    "ftp_proxy",
    "NO_PROXY",
    "no_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// Whether `name` can be a Dockerfile `ARG` a worker build may receive: a
/// plain identifier, and not one of BuildKit's own `BUILDKIT_*` arguments,
/// which change how the worker builds (frontend image, cache export) rather
/// than what the Dockerfile reads. The cache namespace has its own field.
pub fn is_worker_build_arg_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let starts_well = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_');
    starts_well
        && name.len() <= MAX_BUILD_ARG_NAME_LEN
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !name.to_ascii_uppercase().starts_with("BUILDKIT_")
}

/// Whether a build argument named `name` is read by a Dockerfile that
/// declares `declared` -- through an `ARG`, or because Docker predefines it.
pub fn dockerfile_reads_build_arg(declared: &BTreeSet<String>, name: &str) -> bool {
    declared.contains(name) || PREDEFINED_BUILD_ARGS.contains(&name)
}

impl BuildSpec {
    /// The protocol version a spec with these values must declare.
    pub fn version_for(build_args: &BTreeMap<String, String>, pull_base_images: bool) -> u16 {
        if pull_base_images {
            BUILD_PROTOCOL_VERSION_PULL
        } else if build_args.is_empty() {
            BUILD_PROTOCOL_VERSION
        } else {
            BUILD_PROTOCOL_VERSION_BUILD_ARGS
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(BUILD_PROTOCOL_VERSION..=BUILD_PROTOCOL_VERSION_PULL).contains(&self.version) {
            return Err(format!(
                "Unsupported worker build protocol version {}; this worker supports \
                 {BUILD_PROTOCOL_VERSION} to {BUILD_PROTOCOL_VERSION_PULL}",
                self.version
            ));
        }
        if self.pull_base_images && self.version < BUILD_PROTOCOL_VERSION_PULL {
            return Err(format!(
                "Worker build protocol version {} cannot ask for fresh base images; version \
                 {BUILD_PROTOCOL_VERSION_PULL} is required",
                self.version
            ));
        }
        self.validate_build_args()?;
        if self.image_name.is_empty()
            || self.image_name.len() > 256
            || self.image_name.chars().any(char::is_whitespace)
        {
            return Err("Image name must be 1–256 characters without whitespace".to_string());
        }
        self.validate_labels()?;
        validate_archive_path(Path::new(&self.dockerfile))?;
        if self
            .platform
            .as_ref()
            .is_some_and(|platform| !crate::platform::is_buildable_platform(platform))
        {
            return Err("Worker build platform is not supported".to_string());
        }
        if self
            .cache_namespace
            .as_deref()
            .is_some_and(|namespace| !is_valid_cache_namespace(namespace))
        {
            return Err(format!(
                "Worker build cache namespace must be 1-{MAX_CACHE_NAMESPACE_LEN} ASCII letters, \
                 digits, '-', '_' or '.'"
            ));
        }
        Ok(())
    }

    fn validate_labels(&self) -> Result<(), String> {
        if self.labels.len() > MAX_IMAGE_LABELS {
            return Err(format!(
                "Worker builds accept at most {MAX_IMAGE_LABELS} image labels, got {}",
                self.labels.len()
            ));
        }
        for (key, value) in &self.labels {
            let key_ok = key.starts_with(IMAGE_LABEL_PREFIX)
                && key.len() <= MAX_IMAGE_LABEL_LEN
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
            if !key_ok {
                return Err(format!(
                    "Worker build image label '{}' must start with '{IMAGE_LABEL_PREFIX}' and use \
                     only ASCII letters, digits, '.', '_' or '-' (at most {MAX_IMAGE_LABEL_LEN} \
                     characters)",
                    key.escape_debug()
                ));
            }
            if value.len() > MAX_IMAGE_LABEL_LEN || value.chars().any(char::is_control) {
                return Err(format!(
                    "Worker build image label '{key}' has a value longer than \
                     {MAX_IMAGE_LABEL_LEN} bytes or containing control characters"
                ));
            }
        }
        Ok(())
    }

    /// Names and sizes only: no message may quote a value.
    fn validate_build_args(&self) -> Result<(), String> {
        if self.build_args.is_empty() {
            return Ok(());
        }
        if self.version < BUILD_PROTOCOL_VERSION_BUILD_ARGS {
            return Err(format!(
                "Worker build protocol version {} carries no build arguments; version {} is \
                 required to send them",
                self.version, BUILD_PROTOCOL_VERSION_BUILD_ARGS
            ));
        }
        if self.build_args.len() > MAX_BUILD_ARGS {
            return Err(format!(
                "Worker builds accept at most {MAX_BUILD_ARGS} build arguments, got {}",
                self.build_args.len()
            ));
        }
        let mut total = 0_usize;
        for (name, value) in &self.build_args {
            if !is_worker_build_arg_name(name) {
                return Err(format!(
                    "Worker build argument '{}' is not a valid ARG name (letters, digits and \
                     '_', not starting with a digit, at most {MAX_BUILD_ARG_NAME_LEN} \
                     characters, and not a BUILDKIT_* argument)",
                    name.escape_debug()
                ));
            }
            if value.len() > MAX_BUILD_ARG_VALUE_BYTES {
                return Err(format!(
                    "Worker build argument '{name}' exceeds {MAX_BUILD_ARG_VALUE_BYTES} bytes"
                ));
            }
            if value.contains('\0') {
                return Err(format!(
                    "Worker build argument '{name}' contains a NUL byte"
                ));
            }
            total = total.saturating_add(name.len() + value.len());
        }
        if total > MAX_BUILD_ARGS_BYTES {
            return Err(format!(
                "Worker build arguments total {total} bytes, more than the \
                 {MAX_BUILD_ARGS_BYTES}-byte limit"
            ));
        }
        Ok(())
    }
}

/// The names a Dockerfile declares with `ARG` (or `ONBUILD ARG`), or `None`
/// when a declaration names a variable reference and cannot be read.
///
/// Instructions continued with the escape character (`\`, or the one set by
/// a leading `# escape=` directive) are joined first, exactly as Docker joins
/// them: the lines are concatenated with nothing in between, and comment and
/// empty lines inside a continuation are skipped. So `ARG API_\` followed by
/// `URL` declares `API_URL`. Every other physical line is treated as a
/// possible instruction, so a heredoc line that happens to start with `ARG`
/// only adds a name: callers use the result to decide which values a build
/// reads, where an extra name is harmless and a missing one is not.
pub fn dockerfile_build_arg_names(contents: &str) -> Option<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let mut instructions = DockerfileInstructions::new(contents);
    while let Some(instruction) = instructions.next_instruction() {
        if let Some(declared) = declared_arg_names(&instruction) {
            names.extend(declared?);
        }
    }
    Some(names)
}

/// The names a Dockerfile really declares with `ARG` (or `ONBUILD ARG`), in
/// any stage or before the first `FROM`, or `None` when that cannot be read.
///
/// Unlike [`dockerfile_build_arg_names`], heredoc bodies are read as the data
/// they are: `ARG API_KEY` inside `COPY <<EOF` declares nothing. Use it when
/// a missing name is the safe side, such as deciding that a value need not be
/// passed at all (#2408). A declaration naming a variable reference, or a
/// heredoc that never ends, returns `None`.
pub fn dockerfile_declared_arg_names(contents: &str) -> Option<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let mut instructions = DockerfileInstructions::new(contents);
    while let Some(instruction) = instructions.next_instruction() {
        if let Some(declared) = declared_arg_names(&instruction) {
            names.extend(declared?);
        }
        if !instructions.skip_heredocs(&instruction) {
            return None;
        }
    }
    Some(names)
}

/// The `ARG` names whose values Docker keeps in the metadata of the image a
/// Dockerfile produces: those declared in its final stage and in the chain of
/// stages that stage is built `FROM`. `None` when that cannot be determined.
///
/// A build argument declared here is recorded in the image history, while one
/// declared only in a stage reached through `COPY --from` is not, so callers
/// use the result to decide which secret values must not be passed. That
/// makes a missing name a leak, so unlike [`dockerfile_build_arg_names`] this
/// reads heredoc bodies as the data they are (a `FROM` line inside
/// `RUN <<EOF` must not look like a new stage and hide a final-stage `ARG`),
/// and every doubt widens the result or returns `None`:
///
/// - `FROM $BASE` may name any earlier stage, as may a base name with quotes or
///   escapes in it (`FROM "build"`), which Docker removes first. All of them
///   count.
/// - `ARG $NAME` and an unterminated heredoc return `None`, as does a
///   Dockerfile with no `FROM`.
///
/// A global `ARG`, declared before the first `FROM`, is only visible to `FROM`
/// lines and does not reach the image unless a stage declares it again.
/// `ONBUILD ARG` counts for the stage it is written in, since building `FROM`
/// that stage runs it. An `ONBUILD ARG` inside an external base image cannot
/// be seen from here.
pub fn dockerfile_final_image_arg_names(contents: &str) -> Option<BTreeSet<String>> {
    struct Stage {
        name: Option<String>,
        base: String,
        args: BTreeSet<String>,
    }
    let mut stages: Vec<Stage> = Vec::new();
    let mut instructions = DockerfileInstructions::new(contents);
    while let Some(instruction) = instructions.next_instruction() {
        if !instructions.skip_heredocs(&instruction) {
            return None;
        }
        let mut words = instruction.split_whitespace();
        if words
            .next()
            .is_some_and(|keyword| keyword.eq_ignore_ascii_case("FROM"))
        {
            let mut operands = words.filter(|word| !word.starts_with("--"));
            let base = operands.next()?.to_ascii_lowercase();
            let name = match (operands.next(), operands.next()) {
                (Some(keyword), Some(name)) if keyword.eq_ignore_ascii_case("AS") => {
                    Some(name.to_ascii_lowercase())
                }
                _ => None,
            };
            stages.push(Stage {
                name,
                base,
                args: BTreeSet::new(),
            });
        } else if let (Some(stage), Some(declared)) =
            (stages.last_mut(), declared_arg_names(&instruction))
        {
            stage.args.extend(declared?);
        }
    }

    let mut names = BTreeSet::new();
    let mut pending = vec![stages.len().checked_sub(1)?];
    let mut visited = BTreeSet::new();
    while let Some(index) = pending.pop() {
        if !visited.insert(index) {
            continue;
        }
        let stage = &stages[index];
        names.extend(stage.args.iter().cloned());
        if stage.base.contains(['$', '"', '\'', instructions.escape]) {
            pending.extend(0..index);
        } else if let Some(parent) = stages[..index]
            .iter()
            .rposition(|earlier| earlier.name.as_deref() == Some(stage.base.as_str()))
        {
            pending.push(parent);
        }
    }
    Some(names)
}

/// The secret ids a Dockerfile's `RUN --mount=type=secret` instructions ask
/// for, in any stage: a secret mount never reaches the image, wherever it is.
///
/// BuildKit names the secret after `source` (or `src`), then `id`, then the
/// basename of the target path. A name holding a variable reference cannot be
/// read and is left out, as is anything after an unterminated heredoc.
pub fn dockerfile_secret_mount_ids(contents: &str) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let mut instructions = DockerfileInstructions::new(contents);
    while let Some(instruction) = instructions.next_instruction() {
        let terminated = instructions.skip_heredocs(&instruction);
        let (mut keyword, mut rest) = split_first_word(&instruction);
        if keyword.eq_ignore_ascii_case("ONBUILD") {
            (keyword, rest) = split_first_word(rest);
        }
        if keyword.eq_ignore_ascii_case("RUN") {
            let flags = instruction_flags(rest, instructions.escape);
            ids.extend(flags.iter().filter_map(|flag| secret_mount_id(flag)));
        }
        if !terminated {
            break;
        }
    }
    ids
}

fn split_first_word(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    line.split_at(line.find(char::is_whitespace).unwrap_or(line.len()))
}

/// The leading `--flags` of an instruction's arguments, as BuildKit's
/// `extractBuilderFlags` reads them: quotes and escapes are removed and a quoted
/// space does not end a flag. They stop at the first word that is not a flag,
/// or at a bare `--`.
fn instruction_flags(arguments: &str, escape: char) -> Vec<String> {
    split_instruction_flags(arguments, escape).0
}

/// [`instruction_flags`], and the arguments after them.
fn split_instruction_flags(mut arguments: &str, escape: char) -> (Vec<String>, &str) {
    let mut flags = Vec::new();
    loop {
        arguments = arguments.trim_start();
        if !arguments.starts_with("--") {
            return (flags, arguments);
        }
        let mut flag = String::new();
        let mut quote = None;
        let mut chars = arguments.chars();
        while let Some(ch) = chars.next() {
            match quote {
                None if ch.is_whitespace() => break,
                None if ch == '"' || ch == '\'' => quote = Some(ch),
                Some(open) if ch == open => quote = None,
                _ if ch == escape => flag.extend(chars.next()),
                _ => flag.push(ch),
            }
        }
        if flag == "--" {
            return (flags, chars.as_str());
        }
        flags.push(flag);
        arguments = chars.as_str();
    }
}

/// The fields of a `--mount` value, which BuildKit reads as a CSV record once
/// the flag itself has been unquoted.
fn mount_fields(mount: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = mount.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            '"' if quoted => quoted = false,
            '"' if field.is_empty() => quoted = true,
            ',' if !quoted => fields.push(std::mem::take(&mut field)),
            _ => field.push(ch),
        }
    }
    fields.push(field);
    fields
}

/// The secret id of one unquoted `RUN` flag, when it is a
/// `--mount=type=secret` flag.
fn secret_mount_id(flag: &str) -> Option<String> {
    let fields = mount_fields(flag.strip_prefix("--mount=")?);
    let mut is_secret = false;
    let mut source = None;
    let mut id = None;
    let mut target = None;
    for field in &fields {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "type" => is_secret = value.eq_ignore_ascii_case("secret"),
            "source" | "src" => source = Some(value),
            "id" => id = Some(value),
            "target" | "dst" | "destination" => target = Some(value),
            _ => {}
        }
    }
    let named = [source, id]
        .into_iter()
        .flatten()
        .find(|name| !name.is_empty());
    let id = named.or_else(|| target?.rsplit('/').next())?;
    (is_secret && !id.is_empty() && !id.contains('$')).then(|| id.to_string())
}

/// The names one instruction declares with `ARG` or `ONBUILD ARG`: `None` when
/// it is another instruction, `Some(None)` when a declaration cannot be read
/// because it is empty or names a variable reference.
fn declared_arg_names(instruction: &str) -> Option<Option<Vec<String>>> {
    let mut words = instruction.split_whitespace();
    let keyword = words.next()?;
    let declares = keyword.eq_ignore_ascii_case("ARG")
        || (keyword.eq_ignore_ascii_case("ONBUILD")
            && words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("ARG")));
    if !declares {
        return None;
    }
    let mut names = Vec::new();
    for word in words {
        // `NAME=default`; a quoted default containing spaces only adds
        // spurious names, never hides one.
        let name = word.split('=').next().unwrap_or_default();
        if name.is_empty() || name.contains('$') {
            return Some(None);
        }
        names.push(name.to_string());
    }
    Some((!names.is_empty()).then_some(names))
}

/// A Dockerfile's instructions, with continued lines joined the way Docker
/// joins them: the lines are concatenated with nothing in between, and comment
/// and empty lines inside a continuation are skipped.
struct DockerfileInstructions<'a> {
    lines: std::str::Lines<'a>,
    escape: char,
}

impl<'a> DockerfileInstructions<'a> {
    fn new(contents: &'a str) -> Self {
        let contents = contents.trim_start_matches('\u{feff}');
        Self {
            lines: contents.lines(),
            escape: dockerfile_escape_character(contents),
        }
    }

    fn next_instruction(&mut self) -> Option<String> {
        let line = self
            .lines
            .by_ref()
            .find(|line| !line.trim_start().starts_with('#'))?;
        let mut instruction = String::new();
        let mut current = line;
        while let Some(continued) = strip_line_continuation(current, self.escape) {
            instruction.push_str(continued);
            // Docker drops comment and empty lines inside a continuation.
            let next = self
                .lines
                .by_ref()
                .find(|next| !next.trim().is_empty() && !next.trim_start().starts_with('#'));
            current = next.unwrap_or_default();
        }
        instruction.push_str(current);
        Some(instruction)
    }

    /// Consume the heredoc bodies `instruction` opens, as Docker does for
    /// `RUN`, `COPY` and `ADD`. `false` when one never ends, which means the
    /// rest of the file was consumed: either the Dockerfile is broken, or this
    /// was not a heredoc and later instructions were lost, so nothing derived
    /// from it can be trusted.
    fn skip_heredocs(&mut self, instruction: &str) -> bool {
        let mut words = instruction.split_whitespace().peekable();
        if words
            .peek()
            .is_some_and(|word| word.eq_ignore_ascii_case("ONBUILD"))
        {
            words.next();
        }
        let opens_heredocs = words.next().is_some_and(|keyword| {
            ["RUN", "COPY", "ADD"]
                .iter()
                .any(|name| keyword.eq_ignore_ascii_case(name))
        });
        if !opens_heredocs {
            return true;
        }
        for word in words {
            let Some((terminator, strip_tabs)) = heredoc_terminator(word) else {
                continue;
            };
            let found = self.lines.by_ref().any(|line| {
                let line = line.trim_end_matches('\r');
                let line = if strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                line == terminator
            });
            if !found {
                return false;
            }
        }
        true
    }
}

/// The terminator of a word that opens a heredoc (`<<EOF`, `<<-EOF`,
/// `3<<"EOF"`), and whether its body's leading tabs are stripped.
fn heredoc_terminator(word: &str) -> Option<(&str, bool)> {
    let rest = word
        .trim_start_matches(|character: char| character.is_ascii_digit())
        .strip_prefix("<<")?;
    let (rest, strip_tabs) = match rest.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let terminator = rest.trim_matches(['"', '\'']);
    (!terminator.is_empty() && !terminator.contains('<')).then_some((terminator, strip_tabs))
}

/// `line` without its line continuation, or `None` when it does not end with
/// one. Docker's rule: the escape character with only blanks after it, either
/// alone on the line or preceded by any character other than the escape
/// character. An escaped escape (`\\`) at the end of a line therefore does not
/// continue it.
fn strip_line_continuation(line: &str, escape: char) -> Option<&str> {
    let body = line
        .trim_end_matches('\r')
        .trim_end_matches([' ', '\t'])
        .strip_suffix(escape)?;
    (!body.ends_with(escape)).then_some(body)
}

/// The escape character set by a `# escape=` parser directive. Docker reads
/// directives only from the top of the file, and stops at the first line that
/// is not a well-formed directive it knows, even if that line is a comment:
/// an `escape` after it is an ordinary comment.
fn dockerfile_escape_character(contents: &str) -> char {
    for line in contents.lines() {
        let Some((key, value)) = parser_directive(line) else {
            break;
        };
        if key.eq_ignore_ascii_case("escape") {
            if let Some(character @ ('\\' | '`')) = value.chars().next() {
                return character;
            }
        } else if !["syntax", "check"]
            .iter()
            .any(|known| key.eq_ignore_ascii_case(known))
        {
            break;
        }
    }
    '\\'
}

/// The key and value of a line shaped like a parser directive:
/// `# key = value`, where the key is a letter followed by letters and digits
/// and the value is not empty.
fn parser_directive(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.trim().strip_prefix('#')?.split_once('=')?;
    let (key, value) = (key.trim(), value.trim());
    let well_formed = key.starts_with(|character: char| character.is_ascii_alphabetic())
        && key
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
        && !value.is_empty();
    well_formed.then_some((key, value))
}

/// Reject paths that could escape the extracted context on any supported OS.
pub fn validate_archive_path(path: &Path) -> Result<(), String> {
    let value = path.to_string_lossy();
    if value.is_empty()
        || value.contains('\\')
        || value.contains(':')
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!(
            "Build context path '{value}' is not a safe relative path"
        ));
    }
    Ok(())
}

/// `.dockerignore` rules, evaluated the way the Docker CLI does before it
/// uploads a build context: patterns are relative to the context root, `*`
/// and `?` never cross a `/`, `**` spans directories, a pattern that matches
/// a directory excludes everything below it, `!` re-includes, and the last
/// matching rule wins.
///
/// Applied by the control plane before a source tree leaves it, so files the
/// project already keeps out of its image never cross to the build node.
pub struct DockerIgnore {
    rules: Vec<(globset::GlobMatcher, bool)>,
    has_exceptions: bool,
}

impl DockerIgnore {
    /// Parse `.dockerignore` contents. `source` names the file in errors.
    pub fn parse(contents: &str, source: &str) -> Result<Self, String> {
        let mut rules = Vec::new();
        let mut has_exceptions = false;
        for (index, raw) in contents.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (exclude, pattern) = match line.strip_prefix('!') {
                Some(rest) => (false, rest.trim()),
                None => (true, line),
            };
            let pattern = pattern.trim_start_matches('/');
            let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
            let pattern = pattern.trim_end_matches('/');
            if pattern.is_empty() || pattern == "." {
                continue;
            }
            let glob = globset::GlobBuilder::new(pattern)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
                .map_err(|error| {
                    format!(
                        "{source} line {}: invalid pattern '{pattern}': {error}",
                        index + 1
                    )
                })?;
            has_exceptions |= !exclude;
            rules.push((glob.compile_matcher(), exclude));
        }
        Ok(Self {
            rules,
            has_exceptions,
        })
    }

    /// An empty rule set: nothing is excluded.
    pub fn empty() -> Self {
        Self {
            rules: Vec::new(),
            has_exceptions: false,
        }
    }

    /// Whether `path` (relative to the context root) is excluded.
    pub fn is_excluded(&self, path: &Path) -> bool {
        let mut excluded = false;
        for (matcher, exclude) in &self.rules {
            let matches = path
                .ancestors()
                .filter(|candidate| !candidate.as_os_str().is_empty())
                .any(|candidate| matcher.is_match(candidate));
            if matches {
                excluded = *exclude;
            }
        }
        excluded
    }

    /// Whether any `!` rule exists. An excluded directory must then still be
    /// walked, because a later rule may re-include something inside it.
    pub fn has_exceptions(&self) -> bool {
        self.has_exceptions
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum BuildEvent {
    Log(String),
    Result(BuildResult),
    Failure(BuildFailure),
}

#[derive(Serialize, Deserialize)]
pub struct BuildFailure {
    pub kind: BuildFailureKind,
    pub message: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildFailureKind {
    Build,
    Timeout,
    Worker,
}

pub fn safe_extract_context(
    archive: &std::path::Path,
    destination: &std::path::Path,
) -> Result<(), String> {
    let file = std::fs::File::open(archive)
        .map_err(|error| format!("Cannot open uploaded build context: {error}"))?;
    let mut archive = tar::Archive::new(file);
    let entries = archive
        .entries()
        .map_err(|error| format!("Cannot read build context archive: {error}"))?;
    let mut total_size = 0_u64;
    let mut count = 0_usize;
    for entry in entries {
        count += 1;
        if count > MAX_BUILD_CONTEXT_ENTRIES {
            return Err(format!(
                "Build context exceeds the {MAX_BUILD_CONTEXT_ENTRIES}-entry limit"
            ));
        }
        let mut entry = entry.map_err(|error| format!("Invalid build context entry: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("Invalid build context path: {error}"))?
            .into_owned();
        validate_archive_path(&path)?;
        if path.components().any(|part| part.as_os_str() == ".git") {
            return Err("Build context must not contain a .git directory".to_string());
        }
        let output = destination.join(&path);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&output).map_err(|error| {
                format!(
                    "Cannot create build context directory '{}': {error}",
                    path.display()
                )
            })?;
        } else if kind.is_file() {
            let size = entry
                .header()
                .size()
                .map_err(|error| format!("Invalid build context entry size: {error}"))?;
            total_size = total_size
                .checked_add(size)
                .ok_or_else(|| "Build context size overflowed".to_string())?;
            if total_size > MAX_BUILD_CONTEXT_BYTES {
                return Err(format!(
                    "Extracted build context exceeds the {MAX_BUILD_CONTEXT_BYTES}-byte limit"
                ));
            }
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    format!(
                        "Cannot create build context parent '{}': {error}",
                        path.display()
                    )
                })?;
            }
            let mut target = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)
                .map_err(|error| {
                    format!(
                        "Cannot create build context file '{}': {error}",
                        path.display()
                    )
                })?;
            std::io::copy(&mut entry, &mut target).map_err(|error| {
                format!(
                    "Cannot extract build context file '{}': {error}",
                    path.display()
                )
            })?;
            target.flush().map_err(|error| {
                format!(
                    "Cannot flush build context file '{}': {error}",
                    path.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = entry
                    .header()
                    .mode()
                    .map_err(|error| format!("Invalid mode for '{}': {error}", path.display()))?;
                // Preserve executable source scripts, but never setuid/setgid.
                target
                    .set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
                    .map_err(|error| {
                        format!(
                            "Cannot set source permissions for '{}': {error}",
                            path.display()
                        )
                    })?;
            }
        } else {
            return Err(format!(
                "Build context entry '{}' is not a regular file or directory",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_spec_rejects_unsafe_paths_and_unknown_version() {
        let mut spec = BuildSpec {
            pull_base_images: false,
            version: BUILD_PROTOCOL_VERSION,
            image_name: "app:latest".to_string(),
            dockerfile: "src/Dockerfile".to_string(),
            platform: Some("linux/amd64".to_string()),
            cache_namespace: None,
            build_args: BTreeMap::new(),
            labels: BTreeMap::new(),
        };
        assert!(spec.validate().is_ok());
        for path in ["../Dockerfile", "/etc/passwd", "a\\..\\b", "C:foo"] {
            spec.dockerfile = path.to_string();
            assert!(spec.validate().is_err(), "accepted {path}");
        }
        spec.dockerfile = "Dockerfile".to_string();
        spec.version = BUILD_PROTOCOL_VERSION_BUILD_ARGS;
        assert!(spec.validate().is_ok());
        spec.pull_base_images = true;
        assert!(spec.validate().is_err(), "only version 3 carries the wish");
        spec.version = BuildSpec::version_for(&spec.build_args, true);
        assert!(spec.validate().is_ok());
        spec.version += 1;
        assert!(spec.validate().is_err());
        spec.version = 0;
        assert!(spec.validate().is_err());
    }

    #[test]
    fn build_spec_labels_are_temps_scoped_and_bounded() {
        let mut spec = BuildSpec {
            pull_base_images: false,
            version: BUILD_PROTOCOL_VERSION,
            image_name: "app:latest".to_string(),
            dockerfile: "Dockerfile".to_string(),
            platform: None,
            cache_namespace: None,
            build_args: BTreeMap::new(),
            labels: BTreeMap::from([("sh.temps.image.project_id".to_string(), "7".to_string())]),
        };
        // Labels need no newer protocol: an older agent just ignores them.
        assert!(spec.validate().is_ok());
        let json = serde_json::to_value(&spec).expect("serialize");
        assert_eq!(json["labels"]["sh.temps.image.project_id"], "7");

        spec.labels = BTreeMap::from([("maintainer".to_string(), "x".to_string())]);
        assert!(spec.validate().is_err(), "a non-Temps label key is refused");
        spec.labels = BTreeMap::from([("sh.temps.managed".to_string(), "true".to_string())]);
        assert!(
            spec.validate().is_err(),
            "a container-config label is refused on an image"
        );
        spec.labels = BTreeMap::from([("sh.temps.image.x".to_string(), "a\nb".to_string())]);
        assert!(spec.validate().is_err(), "a control character is refused");
        spec.labels = (0..=MAX_IMAGE_LABELS)
            .map(|index| (format!("sh.temps.image.l{index}"), "v".to_string()))
            .collect();
        assert!(spec.validate().is_err(), "too many labels are refused");

        // A spec from an older control plane carries no labels at all.
        let legacy: BuildSpec = serde_json::from_value(serde_json::json!({
            "version": BUILD_PROTOCOL_VERSION,
            "image_name": "app:latest",
            "dockerfile": "Dockerfile",
            "platform": null,
        }))
        .expect("deserialize a spec without labels");
        assert!(legacy.labels.is_empty());
    }

    #[test]
    fn build_spec_build_args_need_v2_and_are_bounded() {
        let mut spec = BuildSpec {
            pull_base_images: false,
            version: BUILD_PROTOCOL_VERSION,
            image_name: "app:latest".to_string(),
            dockerfile: "Dockerfile".to_string(),
            platform: None,
            cache_namespace: None,
            build_args: BTreeMap::from([(
                "VITE_API_URL".to_string(),
                "https://api.example.test".to_string(),
            )]),
            labels: BTreeMap::new(),
        };
        // v1 has no field for values: a v1 spec carrying them is malformed.
        assert!(spec.validate().is_err());
        spec.version = BuildSpec::version_for(&spec.build_args, false);
        assert_eq!(spec.version, BUILD_PROTOCOL_VERSION_BUILD_ARGS);
        assert!(spec.validate().is_ok());
        assert_eq!(
            BuildSpec::version_for(&BTreeMap::new(), false),
            BUILD_PROTOCOL_VERSION
        );

        let secret = "synthetic-value-never-quoted";
        for name in [
            "",
            "1LEADING_DIGIT",
            "has-dash",
            "has space",
            "BUILDKIT_SYNTAX",
            "buildkit_inline_cache",
        ] {
            let mut bad = spec.clone();
            bad.build_args = BTreeMap::from([(name.to_string(), secret.to_string())]);
            let error = bad.validate().expect_err(name);
            assert!(!error.contains(secret), "{error}");
        }
        let mut long_name = spec.clone();
        long_name.build_args =
            BTreeMap::from([("A".repeat(MAX_BUILD_ARG_NAME_LEN + 1), "x".to_string())]);
        assert!(long_name.validate().is_err());
        let mut large = spec.clone();
        large.build_args =
            BTreeMap::from([("BIG".to_string(), "x".repeat(MAX_BUILD_ARG_VALUE_BYTES + 1))]);
        let error = large.validate().expect_err("oversized value");
        assert!(error.contains("BIG"), "{error}");
        let mut nul = spec.clone();
        nul.build_args = BTreeMap::from([("NUL".to_string(), "a\0b".to_string())]);
        assert!(nul.validate().is_err());
        let mut many = spec.clone();
        many.build_args = (0..=MAX_BUILD_ARGS)
            .map(|index| (format!("A{index}"), String::new()))
            .collect();
        assert!(many.validate().is_err());
        let mut total = spec.clone();
        total.build_args = (0..8)
            .map(|index| (format!("V{index}"), "x".repeat(MAX_BUILD_ARG_VALUE_BYTES)))
            .collect();
        assert!(total.validate().is_err());

        // An agent that predates v2 sees no build arguments at all in a v1
        // spec, and a v2 spec round-trips its values.
        let wire = serde_json::to_string(&spec).expect("serialize");
        let parsed: BuildSpec = serde_json::from_str(&wire).expect("deserialize");
        assert_eq!(parsed.build_args, spec.build_args);
        let legacy: BuildSpec = serde_json::from_str(
            r#"{"version":1,"image_name":"app:latest","dockerfile":"Dockerfile","platform":null}"#,
        )
        .expect("v1 spec");
        assert!(legacy.build_args.is_empty());
    }

    #[test]
    fn worker_build_arg_names_exclude_buildkit_arguments() {
        for name in ["VITE_API_URL", "_x", "NEXT_PUBLIC_A1", "lower"] {
            assert!(is_worker_build_arg_name(name), "{name}");
        }
        for name in [
            "",
            "9A",
            "A-B",
            "A B",
            "BUILDKIT_CACHE_MOUNT_NS",
            "BuildKit_X",
        ] {
            assert!(!is_worker_build_arg_name(name), "{name}");
        }
        let declared = BTreeSet::from(["API_URL".to_string()]);
        assert!(dockerfile_reads_build_arg(&declared, "API_URL"));
        assert!(dockerfile_reads_build_arg(&declared, "HTTPS_PROXY"));
        assert!(!dockerfile_reads_build_arg(&declared, "api_url"));
    }

    #[test]
    fn dockerfile_build_arg_names_follows_docker_line_continuations() {
        let names = |contents: &str| {
            dockerfile_build_arg_names(contents).map(|names| names.into_iter().collect::<Vec<_>>())
        };
        assert_eq!(names("FROM scratch\n"), Some(vec![]));
        assert_eq!(
            names("\u{feff}ARG A=1 B\n  arg\tC=\"x y\"\n# ARG COMMENTED\nRUN echo ARG\n"),
            Some(vec!["A".into(), "B".into(), "C".into(), "y\"".into()])
        );
        assert_eq!(
            names("FROM base\nONBUILD ARG TOKEN\n"),
            Some(vec!["TOKEN".into()])
        );
        // A continued declaration names every line it spans, skipping the
        // comment and empty lines Docker drops inside a continuation.
        assert_eq!(
            names("ARG A \\\n# note\n\n  B=2 \\\n  C\nRUN true\n"),
            Some(vec!["A".into(), "B".into(), "C".into()])
        );
        // The escape directive changes the continuation character.
        assert_eq!(
            names("# escape=`\nARG A `\n  B\nRUN dir c:\\\n"),
            Some(vec!["A".into(), "B".into()])
        );
        // A continued RUN line that happens to start with ARG is not one.
        assert_eq!(names("RUN echo \\\n  ARG HIDDEN\n"), Some(vec![]));
        // Docker joins continued lines with nothing in between, so a name
        // split across lines is one name, and blanks after the escape
        // character are ignored.
        assert_eq!(
            names("ARG API_\\\nURL=1 \\  \nBUILD_\\\n# note\nLABEL\nRUN true\n"),
            Some(vec!["API_URL".into(), "BUILD_LABEL".into()])
        );
        // An escaped escape at the end of a line does not continue it, so
        // the next line is still its own instruction.
        assert_eq!(
            names("RUN echo a\\\\\nARG NEXT\n"),
            Some(vec!["NEXT".into()])
        );
        // A continuation that runs into the end of the file.
        assert_eq!(names("ARG LAST \\\n"), Some(vec!["LAST".into()]));
        // A referenced name cannot be resolved here.
        assert_eq!(names("ARG ${NAME}\n"), None);
        assert_eq!(names("ARG\n"), None);
    }

    fn final_image_args(contents: &str) -> Option<Vec<String>> {
        dockerfile_final_image_arg_names(contents).map(|names| names.into_iter().collect())
    }

    #[test]
    fn final_image_args_cover_a_single_stage() {
        assert_eq!(
            final_image_args("FROM alpine\nARG TOKEN\nRUN echo hi\n"),
            Some(vec!["TOKEN".to_string()])
        );
    }

    #[test]
    fn final_image_args_exclude_stages_only_copied_from() {
        // The documented safe pattern: the value is used in an earlier stage
        // and only the result is copied.
        assert_eq!(
            final_image_args(
                "FROM node AS build\nARG TOKEN\nRUN build\nFROM nginx\nCOPY --from=build /a /b\n"
            ),
            Some(vec![])
        );
    }

    #[test]
    fn final_image_args_follow_the_chain_of_from_stages() {
        assert_eq!(
            final_image_args(
                "FROM alpine AS Base\nARG ROOT\nFROM base AS middle\nARG MIDDLE\n\
                 FROM alpine AS other\nARG UNRELATED\nFROM --platform=linux/amd64 MIDDLE\nARG LAST\n"
            ),
            Some(vec![
                "LAST".to_string(),
                "MIDDLE".to_string(),
                "ROOT".to_string()
            ])
        );
    }

    #[test]
    fn final_image_args_use_the_nearest_stage_of_a_repeated_name() {
        assert_eq!(
            final_image_args("FROM a AS x\nARG FIRST\nFROM b AS x\nARG SECOND\nFROM x\n"),
            Some(vec!["SECOND".to_string()])
        );
    }

    #[test]
    fn final_image_args_treat_a_variable_base_as_any_earlier_stage() {
        assert_eq!(
            final_image_args(
                "ARG BASE=one\nFROM a AS one\nARG FIRST\nFROM b AS two\nARG SECOND\nFROM $BASE\n"
            ),
            Some(vec!["FIRST".to_string(), "SECOND".to_string()])
        );
    }

    #[test]
    fn final_image_args_ignore_global_args_until_a_stage_declares_them() {
        assert_eq!(
            final_image_args("ARG VERSION\nFROM alpine:$VERSION\n"),
            Some(vec![])
        );
        assert_eq!(
            final_image_args("ARG VERSION\nFROM alpine:$VERSION\nARG VERSION\n"),
            Some(vec!["VERSION".to_string()])
        );
    }

    #[test]
    fn declared_arg_names_ignore_heredoc_bodies() {
        let names = |contents: &str| {
            dockerfile_declared_arg_names(contents)
                .map(|names| names.into_iter().collect::<Vec<_>>())
        };
        // #2408: copied text is not a declaration.
        assert_eq!(
            names("# syntax=docker/dockerfile:1\nFROM scratch\nCOPY <<EOF /example.txt\nARG API_KEY\nEOF\n"),
            Some(vec![])
        );
        // Real declarations around a heredoc still count, global ones included.
        assert_eq!(
            names("ARG BASE\nFROM alpine AS build\nRUN <<-EOF\n\tARG INSIDE\n\tEOF\nARG TOKEN\nFROM build\n"),
            Some(vec!["BASE".to_string(), "TOKEN".to_string()])
        );
        assert_eq!(names("FROM alpine\nRUN <<EOF\nnever ends\n"), None);
        assert_eq!(names("FROM alpine\nARG $NAME\n"), None);
        // The over-approximating reader still counts the heredoc line.
        assert_eq!(
            dockerfile_build_arg_names("FROM scratch\nCOPY <<EOF /f\nARG API_KEY\nEOF\n")
                .map(|names| names.into_iter().collect::<Vec<_>>()),
            Some(vec!["API_KEY".to_string()])
        );
    }

    #[test]
    fn final_image_args_are_not_hidden_by_a_heredoc_that_looks_like_a_stage() {
        // Without heredoc handling the `from` line reads as a new final stage,
        // and the real final-stage ARG would be passed.
        let contents = "FROM alpine\nARG TOKEN\nRUN <<EOF\nfrom somewhere\nEOF\n";
        assert_eq!(final_image_args(contents), Some(vec!["TOKEN".to_string()]));
        let contents = "FROM alpine\nARG TOKEN\nCOPY <<-\"END\" /f\n\tFROM other\n\tEND\n";
        assert_eq!(final_image_args(contents), Some(vec!["TOKEN".to_string()]));
    }

    #[test]
    fn final_image_args_read_continued_lines() {
        assert_eq!(
            final_image_args("FROM a AS build\nARG EARLY\nFROM \\\n  a\nARG TO\\\nKEN\n"),
            Some(vec!["TOKEN".to_string()])
        );
    }

    #[test]
    fn final_image_args_fail_closed_when_unreadable() {
        for contents in [
            "FROM alpine\nARG $NAME\n",
            "FROM alpine\nARG\n",
            "FROM alpine\nRUN <<EOF\nnever ends\n",
            "RUN nothing\n",
            "",
        ] {
            assert_eq!(final_image_args(contents), None, "{contents:?}");
        }
    }

    #[test]
    fn secret_mount_ids_are_read_from_every_stage() {
        let contents = "FROM a AS build\n\
            RUN --mount=type=secret,id=API_KEY,env=API_KEY --network=none make\n\
            FROM b\n\
            RUN --mount=type=secret,target=/run/keys/SIGNING_KEY sign\n\
            ONBUILD RUN --mount=type=secret,id=LATER x\n";
        assert_eq!(
            dockerfile_secret_mount_ids(contents)
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["API_KEY", "LATER", "SIGNING_KEY"]
        );
    }

    /// Lines read differently from how they look. A name missed here is a secret
    /// left in the image, so these match what BuildKit does with each one.
    #[test]
    fn final_image_args_are_read_line_by_line_as_docker_reads_them() {
        for dockerfile in [
            "FROM a\nARG \\\n\\\nTOKEN\n",
            "FROM a\nARG \\\n\\  \t\nTOKEN\n",
            "FROM a\nARG \\\n\\\n\\\nTOKEN\n",
            "FROM a\nARG \\\n   \\\nTOKEN\n",
            "FROM a\r\nARG \\\r\n\\\r\nTOKEN\r\n",
            "FROM a\nARG \\\r\r\nTOKEN\n",
            "\\\nFROM a\nARG TOKEN\n",
            "# escape=`\nFROM a\nARG `\n`\nTOKEN\n",
            "# syntax=x\n# check=skip=all\n# escape=`\nFROM a\nARG `\nTOKEN\n",
            // Each of these ends the directives, so the escape stays a backslash.
            "# foo=bar\n# escape=`\nFROM a\nARG \\\nTOKEN\n",
            "# a b=c\n# escape=`\nFROM a\nARG \\\nTOKEN\n",
            "# 1a=c\n# escape=`\nFROM a\nARG \\\nTOKEN\n",
            "# foo=\n# escape=`\nFROM a\nARG \\\nTOKEN\n",
            "# escape=\n# escape=`\nFROM a\nARG \\\nTOKEN\n",
            "# note\n# escape=`\nFROM a\nARG \\\nTOKEN\n",
            "\n# escape=`\nFROM a\nARG \\\nTOKEN\n",
        ] {
            let names = dockerfile_final_image_arg_names(dockerfile);
            assert_eq!(
                names.as_ref().map(|names| names.contains("TOKEN")),
                Some(true),
                "{dockerfile:?} gave {names:?}"
            );
        }
        // An escaped escape does not continue the line, alone or after text.
        for dockerfile in [
            "FROM a\nARG A=b\\\\\nENV TOKEN=c\n",
            "FROM a\nARG A\n\\\\\n",
        ] {
            let names = dockerfile_final_image_arg_names(dockerfile);
            assert_eq!(
                names.as_ref().map(|names| names.contains("TOKEN")),
                Some(false),
                "{dockerfile:?} gave {names:?}"
            );
        }
    }

    /// Docker unquotes a base name before looking for a stage called that, and
    /// which stage it means is not worth working out when a miss leaks a secret.
    #[test]
    fn a_base_name_with_quotes_or_escapes_may_be_any_earlier_stage() {
        for base in ["\"build\"", "'build'", "bu\\ild"] {
            let dockerfile = format!("FROM a AS build\nARG TOKEN\nFROM {base}\nARG OTHER\n");
            let names = dockerfile_final_image_arg_names(&dockerfile);
            assert_eq!(
                names.map(|names| names.into_iter().collect::<Vec<_>>()),
                Some(vec!["OTHER".to_string(), "TOKEN".to_string()]),
                "{base}"
            );
        }
        let backtick = "# escape=`\nFROM a AS build\nARG TOKEN\nFROM bu`ild\n";
        assert!(
            dockerfile_final_image_arg_names(backtick).is_some_and(|names| names.contains("TOKEN"))
        );
    }

    /// The order BuildKit's `dispatchSecret` uses, since a mount read differently
    /// here is a required secret that never gets served.
    #[test]
    fn secret_mount_id_follows_buildkit_precedence() {
        let id_of = |mount: &str| {
            let contents = format!("FROM a\nRUN --mount={mount} make\n");
            dockerfile_secret_mount_ids(&contents)
                .into_iter()
                .collect::<Vec<_>>()
        };
        for (mount, expected) in [
            ("type=secret,source=API_KEY,required=true", "API_KEY"),
            ("type=secret,src=API_KEY", "API_KEY"),
            (
                "type=secret,source=API_KEY,target=/run/secrets/key",
                "API_KEY",
            ),
            ("type=secret,id=API_KEY,target=/run/secrets/key", "API_KEY"),
            ("type=secret,source=,id=API_KEY", "API_KEY"),
            ("type=secret,id=,target=/run/secrets/API_KEY", "API_KEY"),
            ("TYPE=secret,SOURCE=API_KEY", "API_KEY"),
        ] {
            assert_eq!(id_of(mount), vec![expected], "{mount}");
        }
        // Quoted the ways BuildKit accepts, which it removes before reading the
        // fields, first from the flag and then as CSV.
        for mount in [
            r#"type=secret,id="API_KEY",required=true"#,
            r#""type=secret,id=API_KEY,required=true""#,
            r#"'type=secret,id=API_KEY'"#,
            r#"type=secret,source='API_KEY'"#,
            r#"type=secret,id=API_"KEY""#,
            r#"type=secret,id=API\_KEY"#,
            r#"'type=secret,"id=API_KEY",required=true'"#,
        ] {
            assert_eq!(id_of(mount), vec!["API_KEY"], "{mount}");
        }
        assert_eq!(
            id_of(r#""type=secret,target=/run/my dir/API_KEY""#),
            vec!["API_KEY"]
        );
        assert!(id_of("type=secret,source=$DYNAMIC,id=API_KEY").is_empty());
        assert!(id_of("type=bind,source=API_KEY,target=/key").is_empty());
    }

    /// `RUN` flags end at the first word that is not one, or at a bare `--`, and
    /// a quoted space does not end a word.
    #[test]
    fn secret_mount_ids_stop_where_the_flags_stop() {
        let ids = |line: &str| {
            dockerfile_secret_mount_ids(&format!("FROM a\n{line}\n"))
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(r#"RUN --network="none" --mount=type=secret,id=A make"#),
            vec!["A"]
        );
        assert_eq!(
            ids(r#"RUN --mount="type=secret,target=/a b/B" --mount=type=secret,id=C make"#),
            vec!["B", "C"]
        );
        assert!(ids("RUN -- --mount=type=secret,id=AFTER_END make").is_empty());
        assert!(ids("RUN make --mount=type=secret,id=AN_ARGUMENT").is_empty());
    }

    #[test]
    fn secret_mount_ids_ignore_everything_else() {
        let contents = "FROM a\n\
            RUN --mount=type=cache,id=cache,target=/c make\n\
            RUN --mount=type=secret,id=$DYNAMIC make\n\
            RUN echo --mount=type=secret,id=NOT_A_FLAG\n\
            COPY --mount=type=secret,id=NOT_RUN a b\n\
            RUN <<EOF\nRUN --mount=type=secret,id=IN_HEREDOC x\nEOF\n";
        assert!(dockerfile_secret_mount_ids(contents).is_empty());
    }

    #[test]
    fn build_spec_cache_namespace_is_optional_and_constrained() {
        // An older control plane sends no namespace; an older agent ignores it.
        let legacy: BuildSpec = serde_json::from_str(
            r#"{"version":1,"image_name":"app:latest","dockerfile":"Dockerfile","platform":null}"#,
        )
        .expect("spec without a cache namespace");
        assert!(legacy.cache_namespace.is_none());
        assert!(legacy.validate().is_ok());
        assert!(!serde_json::to_string(&legacy)
            .expect("serialize")
            .contains("cache_namespace"));

        let mut spec = legacy;
        spec.cache_namespace = Some("a".repeat(64));
        assert!(spec.validate().is_ok());
        for bad in [
            String::new(),
            "a".repeat(MAX_CACHE_NAMESPACE_LEN + 1),
            "ns with space".to_string(),
            "ns/../x".to_string(),
            "ns,other=1".to_string(),
        ] {
            spec.cache_namespace = Some(bad.clone());
            assert!(spec.validate().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn dockerignore_follows_docker_cli_semantics() {
        let rules = DockerIgnore::parse(
            "# comment\n\n.env\nnode_modules\n/secrets/\n*.log\n**/*.pem\n!keep.log\n./dist\n",
            ".dockerignore",
        )
        .expect("valid rules");

        for excluded in [
            ".env",
            "node_modules/react/index.js",
            "secrets/api.key",
            "debug.log",
            "deep/nested/cert.pem",
            "cert.pem",
            "dist/app.js",
        ] {
            assert!(rules.is_excluded(Path::new(excluded)), "{excluded} kept");
        }
        for kept in [
            "src/.env",
            "packages/app/node_modules/x.js",
            "logs/debug.log",
            "keep.log",
            "Dockerfile",
            "src/main.rs",
        ] {
            assert!(!rules.is_excluded(Path::new(kept)), "{kept} excluded");
        }
        assert!(rules.has_exceptions());
    }

    #[test]
    fn dockerignore_last_matching_rule_wins() {
        let rules = DockerIgnore::parse("docs\n!docs/README.md\ndocs/README.md\n", ".dockerignore")
            .expect("valid rules");
        assert!(rules.is_excluded(Path::new("docs/README.md")));

        let rules = DockerIgnore::parse("*\n!src\n", ".dockerignore").expect("valid rules");
        assert!(rules.is_excluded(Path::new("package.json")));
        assert!(!rules.is_excluded(Path::new("src/main.ts")));
    }

    #[test]
    fn dockerignore_reports_the_offending_line() {
        let error = DockerIgnore::parse("ok\n[unclosed\n", "app/.dockerignore")
            .err()
            .expect("invalid glob");
        assert!(error.contains("app/.dockerignore line 2"), "{error}");
    }

    #[test]
    fn build_event_round_trips() {
        let event = BuildEvent::Failure(BuildFailure {
            kind: BuildFailureKind::Build,
            message: "Dockerfile failed".to_string(),
        });
        let encoded = serde_json::to_vec(&event).expect("serialize event");
        assert!(matches!(
            serde_json::from_slice::<BuildEvent>(&encoded).expect("deserialize event"),
            BuildEvent::Failure(_)
        ));
    }
}

#[cfg(test)]
mod build_limit_tests {
    use super::BuildLimits;
    #[test]
    fn builder_limits_reject_zero_and_values_beyond_resource_bounds() {
        assert!(BuildLimits::default().validate().is_ok());
        for concurrency in [0, 33, u16::MAX] {
            assert!(BuildLimits {
                concurrency,
                ..Default::default()
            }
            .validate()
            .is_err());
        }
        for queue_wait_seconds in [0, 1801, u32::MAX] {
            assert!(BuildLimits {
                queue_wait_seconds,
                ..Default::default()
            }
            .validate()
            .is_err());
        }
        for build_timeout_seconds in [0, 14401, u32::MAX] {
            assert!(BuildLimits {
                build_timeout_seconds,
                ..Default::default()
            }
            .validate()
            .is_err());
        }
        assert!(BuildLimits {
            concurrency: 32,
            queue_wait_seconds: 1800,
            build_timeout_seconds: 14400
        }
        .validate()
        .is_ok());
    }
}
