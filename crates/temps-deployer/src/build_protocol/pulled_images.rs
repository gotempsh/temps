// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The images a Dockerfile makes the builder pull, so a build is handed
//! registry credentials only for the registries it really pulls from.
//!
//! A build pulls an image for each `FROM` that does not name an earlier
//! stage, each `COPY --from=<image>`, each `RUN --mount=...,from=<image>`, and
//! the Dockerfile frontend named by `# syntax=` (or the `BUILDKIT_SYNTAX`
//! build argument). An `ONBUILD` instruction runs in the stages that start from
//! the one it is written in, and is read there. Those a base image brings along
//! are in that image and not in the Dockerfile, so they are not seen here.
//!
//! Variable references are expanded the way BuildKit expands them: a `FROM`
//! line sees the global `ARG`s (declared before the first `FROM`) with the
//! build's arguments overriding their defaults, and an undeclared name is
//! empty. A `--from` value inside a stage also sees that stage's `ARG`s, but
//! an `ENV` can change it too, so a name the stage did not declare with `ARG`
//! is unknown there. The automatic platform arguments (`TARGETARCH`, ...) are
//! unknown until the build runs. A reference whose registry depends on an
//! unknown value is counted in [`PulledImages::unresolved`] instead of being
//! guessed at: a caller handing out credentials sends none for it.
//!
//! The Dockerfile comes from a repository and is read inside the control
//! plane, where a few `ARG A=$A$A` lines would otherwise double a value into
//! gigabytes. What expansion produces and stores is therefore bounded (see
//! [`Expander`]), and a Dockerfile that goes over reports no images at all
//! ([`PulledImages::over_limit`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use super::{
    heredoc_terminator, instruction_flags, mount_fields, parser_directive, split_first_word,
    split_instruction_flags, DockerfileInstructions,
};

/// The build argument that overrides a Dockerfile's `# syntax=` frontend.
const SYNTAX_BUILD_ARG: &str = "BUILDKIT_SYNTAX";

/// Arguments BuildKit defines for every build, from the platforms it builds on
/// and for and the stage it builds: in the global scope without a declaration,
/// and in a stage once it declares them. Their values are not known before the
/// build runs.
const PLATFORM_ARGS: &[&str] = &[
    "TARGETPLATFORM",
    "TARGETOS",
    "TARGETOSVERSION",
    "TARGETARCH",
    "TARGETVARIANT",
    "TARGETSTAGE",
    "BUILDPLATFORM",
    "BUILDOS",
    "BUILDOSVERSION",
    "BUILDARCH",
    "BUILDVARIANT",
];

/// BuildKit replaces what this global `ARG` holds: `context` and a stage's
/// name become a time.
const EPOCH_ARG: &str = "SOURCE_DATE_EPOCH";

/// Every instruction there is. A file with any other does not build.
const INSTRUCTIONS: &[&str] = &[
    "ADD",
    "ARG",
    "CMD",
    "COPY",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "FROM",
    "HEALTHCHECK",
    "LABEL",
    "MAINTAINER",
    "ONBUILD",
    "RUN",
    "SHELL",
    "STOPSIGNAL",
    "USER",
    "VOLUME",
    "WORKDIR",
];

/// Stands in for a value that is not known before the build. A NUL byte can
/// appear in neither a Dockerfile nor an image reference.
const UNKNOWN: char = '\0';

/// Longest value one word may expand to, and longest word that is expanded.
const MAX_EXPANDED_VALUE_BYTES: usize = 64 * 1024;

/// Most bytes all of a Dockerfile's expansions and declarations may add up
/// to. Never refunded when a value is replaced or its stage ends, so it
/// bounds the copying as well as the memory.
const MAX_EXPANDED_TOTAL_BYTES: usize = 1024 * 1024;

/// Deepest `${A:-${B:-...}}` nesting that is followed. Each level recurses.
const MAX_REFERENCE_DEPTH: usize = 16;

/// Counted for each declaration besides its name: what its map entry costs.
const DECLARATION_OVERHEAD_BYTES: usize = 64;

/// What [`dockerfile_pulled_images`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PulledImages {
    /// Every image reference the build pulls whose registry is known, with
    /// variables expanded and quotes removed.
    pub images: BTreeSet<String>,
    /// How many references name a registry that depends on a value not known
    /// before the build (`FROM ${TARGETARCH}-registry.example.com/app`, an
    /// `ENV` in a `--from`), or could not be read at all.
    pub unresolved: usize,
    /// The Dockerfile's variables expand to more than is followed, so reading
    /// it stopped. `images` is empty then, even if some were found before: a
    /// caller handing out credentials sends none.
    pub over_limit: bool,
    /// Docker may read the file differently than this does, and so pull an
    /// image that is not listed. Only a caller that has to know every image
    /// ([`Self::all`]) cares: the ones listed are pulled all the same.
    uncertain: bool,
}

/// Why a word has no expanded value.
#[derive(Debug, PartialEq, Eq)]
enum ExpandError {
    /// It cannot be read: an unterminated quote or `${`, or a form this does
    /// not model. Only this word is affected.
    Unreadable,
    /// A limit was reached. The whole Dockerfile is given up on.
    OverLimit,
}

/// The images building `contents` with `build_args` pulls. See the module
/// documentation for what counts and how variables are expanded.
pub fn dockerfile_pulled_images(
    contents: &str,
    build_args: &HashMap<String, String>,
) -> PulledImages {
    scan(contents, build_args).unwrap_or_else(|_| PulledImages {
        over_limit: true,
        ..Default::default()
    })
}

/// [`dockerfile_pulled_images`], failing only with [`ExpandError::OverLimit`].
fn scan(contents: &str, build_args: &HashMap<String, String>) -> Result<PulledImages, ExpandError> {
    let mut pulled = PulledImages::default();
    let contents = contents.trim_start_matches('\u{feff}');

    // BuildKit also finds a frontend after a `#!` line, in a `//syntax=` line
    // and in a JSON file. None of these starts an ordinary Dockerfile.
    pulled.uncertain = contents.contains(UNKNOWN)
        || ["#!", "//", "{"]
            .iter()
            .any(|start| contents.trim_start().starts_with(start));

    // The frontend image. The build argument replaces the directive. What
    // follows a space is for the frontend.
    let syntax = build_args.get(SYNTAX_BUILD_ARG).cloned().or_else(|| {
        contents
            .lines()
            .map_while(parser_directive)
            .find(|(key, _)| key.eq_ignore_ascii_case("syntax"))
            .map(|(_, value)| value.to_string())
    });
    let syntax = syntax
        .as_deref()
        .and_then(|syntax| syntax.trim().split(' ').next())
        .filter(|syntax| !syntax.is_empty());
    if let Some(syntax) = syntax {
        pulled.add(syntax.to_string());
    }
    let old_frontend = syntax.is_some_and(|syntax| !reads_heredocs(syntax));

    let mut instructions = DockerfileInstructions::new(contents);
    let escape = instructions.escape;
    let mut expander = Expander::new(escape);
    // Shared, not copied, by every `ARG` that declares one: these values were
    // supplied by the caller, not grown by the Dockerfile.
    let build_args: HashMap<&str, Rc<str>> = build_args
        .iter()
        .map(|(name, value)| (name.as_str(), Rc::from(value.as_str())))
        .collect();
    let mut global = Scope::global();
    let mut stage: Option<Stage> = None;
    let mut earlier = EarlierStages::new();
    let mut opens_heredocs = false;
    while let Some(instruction) = instructions.next_instruction() {
        // Docker looks for heredocs with a backslash whatever the file's
        // escape character is.
        pulled.uncertain |=
            !heredocs_are_plain(&instruction, escape) || !heredocs_are_plain(&instruction, '\\');
        opens_heredocs |= instruction
            .split_whitespace()
            .any(|word| heredoc_terminator(word).is_some());
        if !instructions.skip_heredocs(&instruction) {
            // The rest of the file was swallowed by a heredoc that never
            // ends: whatever it pulls cannot be seen.
            pulled.unresolved += 1;
            break;
        }
        let (keyword, rest) = split_first_word(&instruction);
        if keyword.eq_ignore_ascii_case("FROM") {
            // A stage's name is not known inside it, only after it.
            if let Some(done) = stage.take() {
                earlier.extend(done.name.map(|name| (name, done.triggers.into())));
            }
            // Docker takes some bytes of a longer character for a space.
            pulled.uncertain |= !rest.is_ascii();
            let (_, operands) = split_instruction_flags(rest, escape);
            let operands: Vec<&str> = operands.split_whitespace().take(3).collect();
            let name = match operands.get(1..3) {
                Some([keyword, name]) if keyword.eq_ignore_ascii_case("AS") => {
                    Some(name.to_ascii_lowercase())
                }
                _ => None,
            };
            let base = operands.first().copied().unwrap_or_default();
            let base = match expander.expand(base, &|name| global.lookup_global(name)) {
                // Docker refuses an empty name, so it reads another one here.
                Ok(base) if base.is_empty() => Err(ExpandError::Unreadable),
                base => base,
            };
            let triggers = base
                .as_ref()
                .ok()
                .and_then(|base| earlier.get(&base.to_ascii_lowercase()))
                .cloned();
            pulled.add_expanded(base, &earlier, false)?;
            let started = stage.insert(Stage {
                name,
                scope: Scope::default(),
                triggers: Vec::new(),
            });
            for trigger in triggers.iter().flat_map(|triggers| triggers.iter()) {
                expander.charge(trigger.len())?;
                let (keyword, rest) = split_first_word(trigger);
                // Docker reads it again as a file of its own, without this
                // one's `# escape=`.
                pulled.add_sources(keyword, rest, '\\', &started.scope, &earlier, &mut expander)?;
            }
        } else if keyword.eq_ignore_ascii_case("ARG") {
            match stage.as_mut() {
                Some(stage) => {
                    stage
                        .scope
                        .declare(rest, &mut expander, &build_args, Some(&global))?;
                }
                None => {
                    pulled.uncertain |= !declares_plain_names(rest, escape);
                    global.declare(rest, &mut expander, &build_args, None)?;
                }
            }
        } else if let Some(stage) = stage.as_mut() {
            if keyword.eq_ignore_ascii_case("ENV") {
                stage.scope.shadow(rest, &mut expander)?;
            } else if keyword.eq_ignore_ascii_case("ONBUILD") {
                stage.triggers.push(rest.to_string());
            } else {
                pulled.add_sources(keyword, rest, escape, &stage.scope, &earlier, &mut expander)?;
            }
        }
    }
    // Without a `FROM`, Docker reads something else than was read here.
    pulled.uncertain |= stage.is_none();
    pulled.uncertain |= old_frontend && opens_heredocs && builds_without_heredocs(contents);
    Ok(pulled)
}

/// A stage while its instructions are read.
struct Stage {
    name: Option<String>,
    scope: Scope,
    /// Its `ONBUILD` instructions, without the keyword.
    triggers: Vec<String>,
}

/// The triggers of each stage that is complete, by its name in lower case.
type EarlierStages = HashMap<String, Rc<[String]>>;

/// Whether the frontend `syntax` surely skips heredoc bodies, as the one built
/// into Docker does. Those before 1.4 read them as instructions. A digest says
/// nothing about the version, whatever tag is beside it.
fn reads_heredocs(syntax: &str) -> bool {
    let name = syntax.strip_prefix("docker.io/").unwrap_or(syntax);
    match name.strip_prefix("docker/dockerfile") {
        Some("" | ":latest" | ":labs" | ":1" | ":1-labs") => true,
        Some(tag) if !tag.contains('@') => tag
            .strip_prefix(":1.")
            .and_then(|rest| rest.split(['.', '-']).next()?.parse::<u32>().ok())
            .is_some_and(|minor| minor >= 4),
        _ => false,
    }
}

/// Whether a frontend that takes heredoc bodies for instructions could build
/// `contents`. A script in one nearly always has a line that is none.
fn builds_without_heredocs(contents: &str) -> bool {
    let mut instructions = DockerfileInstructions::new(contents);
    std::iter::from_fn(|| instructions.next_instruction()).all(|instruction| {
        let (keyword, _) = split_first_word(&instruction);
        keyword.is_empty()
            || INSTRUCTIONS
                .iter()
                .any(|known| keyword.eq_ignore_ascii_case(known))
    })
}

/// Whether every name an `ARG` declares is written as one, with no quote,
/// escape or flag that Docker might treat in another way.
fn declares_plain_names(mut arguments: &str, escape: char) -> bool {
    std::iter::from_fn(|| next_word(&mut arguments, escape)).all(|word| {
        let name = word.split('=').next().unwrap_or_default();
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Why [`PulledImages::all`] cannot name every image of a Dockerfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PulledImagesError {
    #[error("the Dockerfile's ARG values expand to more than is followed")]
    OverLimit,
    #[error(
        "an image name in the Dockerfile depends on a value that is known only while it is \
         built, or cannot be read"
    )]
    NotKnownBeforeBuild,
}

impl PulledImages {
    /// Every image the build pulls, for a caller that has to know all of them
    /// exactly.
    pub fn all(self) -> Result<BTreeSet<String>, PulledImagesError> {
        if self.over_limit {
            return Err(PulledImagesError::OverLimit);
        }
        if self.uncertain
            || self.unresolved > 0
            || !self.images.iter().all(|image| can_be_an_image(image))
        {
            return Err(PulledImagesError::NotKnownBeforeBuild);
        }
        Ok(self.images)
    }

    /// Record the images an instruction of a stage copies from or mounts.
    fn add_sources(
        &mut self,
        keyword: &str,
        rest: &str,
        escape: char,
        scope: &Scope,
        earlier: &EarlierStages,
        expander: &mut Expander,
    ) -> Result<(), ExpandError> {
        // `ADD` takes no `--from` today. One that did would pull as `COPY` does.
        let is_copy = ["COPY", "ADD"]
            .iter()
            .any(|name| keyword.eq_ignore_ascii_case(name));
        if !is_copy && !keyword.eq_ignore_ascii_case("RUN") {
            return Ok(());
        }
        for flag in instruction_flags(rest, escape) {
            // Docker splits flags byte by byte, and takes some bytes of a
            // longer character for a space.
            self.uncertain |= !flag.is_ascii();
            let Some(source) = pulled_source(&flag, is_copy) else {
                continue;
            };
            // The base image can set a variable of the same name.
            self.uncertain |= source.contains('$');
            let source = expander.expand(&source, &|name| scope.lookup_stage(name));
            self.add_expanded(source, earlier, is_copy)?;
        }
        Ok(())
    }

    /// Record what a reference expanded to, unless it names an earlier stage.
    /// An unreadable one is counted; one over a limit is passed on.
    fn add_expanded(
        &mut self,
        reference: Result<String, ExpandError>,
        earlier: &EarlierStages,
        by_index: bool,
    ) -> Result<(), ExpandError> {
        match reference {
            Ok(image) if !is_stage(&image, earlier, by_index) => self.add(image),
            Ok(_) => {}
            Err(ExpandError::Unreadable) => self.unresolved += 1,
            Err(ExpandError::OverLimit) => return Err(ExpandError::OverLimit),
        }
        Ok(())
    }

    /// Record an expanded reference, or count it as unresolved when an
    /// unknown value decides its registry: anywhere before its first `/`, or
    /// anywhere at all when it has none (the value may hold a `/`).
    fn add(&mut self, image: String) {
        let registry_part = image.split('/').next().unwrap_or_default();
        if registry_part.contains(UNKNOWN) || !image.contains('/') && image.contains(UNKNOWN) {
            self.unresolved += 1;
        } else if !image.is_empty() && !image.eq_ignore_ascii_case("scratch") {
            self.images.insert(image);
        }
    }
}

/// Whether every heredoc `instruction` may open is one that Docker and
/// [`DockerfileInstructions::skip_heredocs`] agree on. A body one of them
/// skips and the other reads could hide an instruction. They agree on a word
/// of its own, outside quotes and `${...}`, with a plain terminator.
fn heredocs_are_plain(instruction: &str, escape: char) -> bool {
    if !instruction.contains("<<") {
        return true;
    }
    let mut quote = None;
    let mut braces = 0usize;
    let mut word_start = true;
    let mut chars = instruction.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let starts_word = std::mem::replace(&mut word_start, ch.is_whitespace());
        if starts_word && !ch.is_whitespace() {
            let word = instruction[at..].split_whitespace().next().unwrap_or("");
            let (before, after) = word.split_once("<<").unwrap_or((word, "<"));
            let opens = !after.contains('<');
            let number = before.chars().all(|c| c.is_ascii_digit());
            // `$A<<EOT` opens one if `$A` is empty.
            let variable = before.starts_with('$') && !before.starts_with("$(");
            if opens
                && (variable
                    || number && (quote.is_some() || braces > 0 || !plain_terminator(after)))
            {
                return false;
            }
        }
        match quote {
            Some('\'') if ch != '\'' => {}
            // Docker stays in the same word, `skip_heredocs` starts another.
            _ if ch == escape => {
                let next_word = chars.next().and_then(|(at, next)| {
                    next.is_whitespace()
                        .then(|| instruction[at..].split_whitespace().next())?
                });
                if next_word.is_some_and(|word| heredoc_terminator(word).is_some()) {
                    return false;
                }
            }
            Some(open) if ch == open => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '$' && chars.peek().is_some_and(|(_, next)| *next == '{') => braces += 1,
            None if ch == '}' => braces = braces.saturating_sub(1),
            None => {}
        }
    }
    // Docker drops the words of an instruction it cannot split.
    quote.is_none() && braces == 0
}

/// `EOT`, `-EOT`, `"EOT"` or `'EOT'`.
fn plain_terminator(text: &str) -> bool {
    let text = text.strip_prefix('-').unwrap_or(text);
    let bare = ['"', '\'']
        .iter()
        .find_map(|quote| text.strip_prefix(*quote)?.strip_suffix(*quote))
        .unwrap_or(text);
    !bare.is_empty()
        && bare
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// The image (or stage) a `COPY` or `RUN` flag reads from: `--from=` on
/// `COPY`, a mount's `from=` field on `RUN`, of which BuildKit keeps the last.
fn pulled_source(flag: &str, is_copy: bool) -> Option<String> {
    if is_copy {
        return flag.strip_prefix("--from=").map(str::to_string);
    }
    mount_fields(flag.strip_prefix("--mount=")?)
        .into_iter()
        .filter_map(|field| {
            let (key, value) = field.split_once('=')?;
            key.eq_ignore_ascii_case("from").then(|| value.to_string())
        })
        .next_back()
}

/// Whether `reference` names an earlier stage: by name, or, where BuildKit
/// takes one (`COPY --from`), by index. `FROM 5` is the image `5`, and so is
/// a number too large for an index.
fn is_stage(reference: &str, earlier: &EarlierStages, by_index: bool) -> bool {
    by_index && reference.parse::<i64>().is_ok()
        || earlier.contains_key(&reference.to_ascii_lowercase())
}

/// Whether `image` is made of characters an image reference can have. Docker
/// pulls nothing else, so a name with others was read differently here.
fn can_be_an_image(image: &str) -> bool {
    image
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-/:@[]".contains(c))
}

/// What a variable reference finds.
#[derive(Clone)]
enum Lookup {
    /// Set, possibly to the empty string. Parts not known before the build
    /// stand as [`UNKNOWN`] (`registry.example.com/app:${TARGETARCH}`), so a
    /// reference built from it keeps its known registry; the value always
    /// has at least one known character, so it is known to be non-empty.
    /// Shared, so looking a value up does not copy it.
    Set(Rc<str>),
    /// Declared without a value, or not declared where that means unset.
    Unset,
    /// Not known before the build.
    Unknown,
}

/// Declared `ARG`s and what they hold.
#[derive(Default)]
struct Scope(BTreeMap<String, Lookup>);

impl Scope {
    fn global() -> Self {
        Self(
            PLATFORM_ARGS
                .iter()
                .map(|name| (name.to_string(), Lookup::Unknown))
                .collect(),
        )
    }

    /// In a `FROM`: a global `ARG`; a name it does not declare is unset.
    fn lookup_global(&self, name: &str) -> Lookup {
        self.0.get(name).cloned().unwrap_or(Lookup::Unset)
    }

    /// In a stage: one of its `ARG`s with a value. Anything else may come
    /// from an `ENV`, in the Dockerfile or in the base image, so it is
    /// unknown.
    fn lookup_stage(&self, name: &str) -> Lookup {
        match self.0.get(name) {
            Some(Lookup::Set(value)) => Lookup::Set(Rc::clone(value)),
            Some(Lookup::Unset | Lookup::Unknown) | None => Lookup::Unknown,
        }
    }

    fn lookup(&self, name: &str, in_stage: bool) -> Lookup {
        if in_stage {
            self.lookup_stage(name)
        } else {
            self.lookup_global(name)
        }
    }

    /// Record an `ARG` instruction's declarations: a build argument wins,
    /// then the default, then (in a stage) the global value it redeclares. A
    /// declaration with none of these keeps the value the name already has.
    fn declare(
        &mut self,
        arguments: &str,
        expander: &mut Expander,
        build_args: &HashMap<&str, Rc<str>>,
        global: Option<&Scope>,
    ) -> Result<(), ExpandError> {
        let mut rest = arguments;
        while let Some(word) = next_word(&mut rest, expander.escape) {
            let (name, default) = match word.split_once('=') {
                Some((name, default)) => (name, Some(default)),
                None => (word, None),
            };
            if name.is_empty() {
                continue;
            }
            expander.charge_declaration(name)?;
            let value = if let Some(value) = build_args.get(name) {
                Lookup::Set(Rc::clone(value))
            } else if let Some(default) = default {
                let lookup = |reference: &str| self.lookup(reference, global.is_some());
                // An unknown part stays in the value, as it does inline in a
                // `FROM`: only where it lands decides whether the registry
                // is known. A value with nothing known in it may be empty.
                match expander.expand(default, &lookup) {
                    Ok(value) if value.is_empty() || value.chars().any(|c| c != UNKNOWN) => {
                        Lookup::Set(value.into())
                    }
                    Ok(_) | Err(ExpandError::Unreadable) => Lookup::Unknown,
                    Err(ExpandError::OverLimit) => return Err(ExpandError::OverLimit),
                }
            } else {
                // A global declared without a value has none to pass on.
                let inherited = global
                    .and_then(|global| global.0.get(name))
                    .filter(|value| !matches!(value, Lookup::Unset));
                inherited
                    .or_else(|| self.0.get(name))
                    .cloned()
                    .unwrap_or(Lookup::Unset)
            };
            let value = match name {
                EPOCH_ARG if global.is_none() => Lookup::Unknown,
                _ => value,
            };
            self.0.insert(name.to_string(), value);
        }
        Ok(())
    }

    /// An `ENV` in a stage replaces the `ARG` of the same name, with a
    /// value this does not follow.
    fn shadow(&mut self, arguments: &str, expander: &mut Expander) -> Result<(), ExpandError> {
        for word in arguments.split_whitespace() {
            let name = word.split('=').next().unwrap_or_default();
            if !name.is_empty() {
                expander.charge_declaration(name)?;
                self.0.insert(name.to_string(), Lookup::Unknown);
            }
        }
        Ok(())
    }
}

/// Take the next word off `rest`, split where BuildKit splits an `ARG`'s
/// declarations: a space inside quotes or after the escape character does not
/// end a word. Quotes and escapes stay in it, for [`Expander::expand`] to apply.
fn next_word<'a>(rest: &mut &'a str, escape: char) -> Option<&'a str> {
    let text = rest.trim_start();
    let mut end = text.len();
    let mut quote = None;
    let mut chars = text.char_indices();
    while let Some((at, ch)) = chars.next() {
        match quote {
            None if ch.is_whitespace() => {
                end = at;
                break;
            }
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            Some(open) if ch == open => quote = None,
            // Nothing is escaped inside single quotes.
            Some('\'') => {}
            _ if ch == escape => {
                chars.next();
            }
            _ => {}
        }
    }
    let (word, after) = text.split_at(end);
    *rest = after;
    (!word.is_empty()).then_some(word)
}

/// Expands words within the limits above. A limit is checked before the bytes
/// that would cross it are copied, so no value ever grows past one.
struct Expander {
    escape: char,
    /// What is left of [`MAX_EXPANDED_TOTAL_BYTES`].
    remaining: usize,
}

impl Expander {
    fn new(escape: char) -> Self {
        Self {
            escape,
            remaining: MAX_EXPANDED_TOTAL_BYTES,
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ExpandError> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(ExpandError::OverLimit)?;
        Ok(())
    }

    fn charge_declaration(&mut self, name: &str) -> Result<(), ExpandError> {
        self.charge(name.len().saturating_add(DECLARATION_OVERHEAD_BYTES))
    }

    fn push_str(&mut self, out: &mut String, text: &str) -> Result<(), ExpandError> {
        if text.len() > MAX_EXPANDED_VALUE_BYTES.saturating_sub(out.len()) {
            return Err(ExpandError::OverLimit);
        }
        self.charge(text.len())?;
        out.push_str(text);
        Ok(())
    }

    fn push(&mut self, out: &mut String, ch: char) -> Result<(), ExpandError> {
        self.push_str(out, ch.encode_utf8(&mut [0; 4]))
    }

    fn push_value(&mut self, out: &mut String, value: Lookup) -> Result<(), ExpandError> {
        match value {
            Lookup::Set(value) => self.push_str(out, &value),
            Lookup::Unset => Ok(()),
            Lookup::Unknown => self.push(out, UNKNOWN),
        }
    }

    /// `word` with quotes removed, escapes applied and variable references
    /// expanded through `lookup`, an unknown value standing as [`UNKNOWN`].
    fn expand(
        &mut self,
        word: &str,
        lookup: &dyn Fn(&str) -> Lookup,
    ) -> Result<String, ExpandError> {
        self.expand_nested(word, 0, lookup)
    }

    /// [`Self::expand`] for a word inside `depth` enclosing `${...}`.
    fn expand_nested(
        &mut self,
        word: &str,
        depth: usize,
        lookup: &dyn Fn(&str) -> Lookup,
    ) -> Result<String, ExpandError> {
        if depth > MAX_REFERENCE_DEPTH || word.len() > MAX_EXPANDED_VALUE_BYTES {
            return Err(ExpandError::OverLimit);
        }
        let mut out = String::new();
        let mut chars = word.chars().peekable();
        let mut quote: Option<char> = None;
        while let Some(ch) = chars.next() {
            match (quote, ch) {
                (Some('\''), '\'') | (Some('"'), '"') => quote = None,
                (Some('\''), _) => self.push(&mut out, ch)?,
                (None, '\'' | '"') => quote = Some(ch),
                (_, _) if ch == self.escape => {
                    let escaped = chars.next().ok_or(ExpandError::Unreadable)?;
                    self.push(&mut out, escaped)?;
                }
                (_, '$') => self.expand_reference(&mut out, &mut chars, depth, lookup)?,
                _ => self.push(&mut out, ch)?,
            }
        }
        match quote {
            None => Ok(out),
            Some(_) => Err(ExpandError::Unreadable),
        }
    }

    /// Append the value of the reference after a `$`: `$NAME`, `${NAME}`,
    /// `${NAME:-word}`, `${NAME-word}`, `${NAME:+word}` or `${NAME+word}`.
    /// What Docker reads after any other `$` (`$1`, `$?`, `$é`) is not modelled.
    fn expand_reference(
        &mut self,
        out: &mut String,
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        depth: usize,
        lookup: &dyn Fn(&str) -> Lookup,
    ) -> Result<(), ExpandError> {
        let is_name = |ch: &char| ch.is_ascii_alphanumeric() || *ch == '_';
        let braced = chars.next_if_eq(&'{').is_some();
        let mut name = String::new();
        while let Some(ch) = chars.next_if(is_name) {
            name.push(ch);
        }
        if name.is_empty()
            || name.starts_with(|ch: char| ch.is_ascii_digit())
            || chars.peek().is_some_and(|ch| !ch.is_ascii())
        {
            return Err(ExpandError::Unreadable);
        }
        if !braced {
            return self.push_value(out, lookup(&name));
        }
        let colon = chars.next_if_eq(&':').is_some();
        let operator = match chars.next().ok_or(ExpandError::Unreadable)? {
            '}' if !colon => return self.push_value(out, lookup(&name)),
            operator @ ('-' | '+') => operator,
            _ => return Err(ExpandError::Unreadable),
        };
        // The word runs to the matching `}`; nested references are expanded.
        // It is part of an expanded word, so it is no longer than one.
        let mut word = String::new();
        let mut braces = 0_usize;
        loop {
            let ch = chars.next().ok_or(ExpandError::Unreadable)?;
            if ch == self.escape {
                word.push(ch);
                word.push(chars.next().ok_or(ExpandError::Unreadable)?);
                continue;
            }
            match ch {
                '{' if word.ends_with('$') => braces += 1,
                // Docker ends the word at the first `}` even so.
                '{' => return Err(ExpandError::Unreadable),
                '}' if braces == 0 => break,
                '}' => braces -= 1,
                _ => {}
            }
            word.push(ch);
        }
        // Expanded even when it is not used, as BuildKit does, so it counts
        // towards the limits either way.
        let word = self.expand_nested(&word, depth + 1, lookup)?;
        // `:-`/`:+` treat an empty value like an unset one; `-`/`+` do not.
        let value = match lookup(&name) {
            Lookup::Unknown => return self.push(out, UNKNOWN),
            Lookup::Set(value) if !(colon && value.is_empty()) => Some(value),
            Lookup::Set(_) | Lookup::Unset => None,
        };
        match (value, operator) {
            (Some(value), '-') => self.push_str(out, &value),
            (None, '-') | (Some(_), _) => self.push_str(out, &word),
            (None, _) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
