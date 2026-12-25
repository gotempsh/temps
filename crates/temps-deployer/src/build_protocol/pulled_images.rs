// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The images a Dockerfile makes the builder pull, so a build is handed
//! registry credentials only for the registries it really pulls from.
//!
//! A build pulls an image for each `FROM` that does not name an earlier
//! stage, each `COPY --from=<image>`, each `RUN --mount=...,from=<image>`, and
//! the Dockerfile frontend named by `# syntax=` (or the `BUILDKIT_SYNTAX`
//! build argument). `ONBUILD` instructions run in a later build, not this
//! one, and are skipped.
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
    DockerfileInstructions,
};

/// The build argument that overrides a Dockerfile's `# syntax=` frontend.
const SYNTAX_BUILD_ARG: &str = "BUILDKIT_SYNTAX";

/// Arguments BuildKit defines for every build from the platform it builds on
/// and for: in the global scope without a declaration, and in a stage once
/// it declares them. Their values are not known before the build runs.
const PLATFORM_ARGS: &[&str] = &[
    "TARGETPLATFORM",
    "TARGETOS",
    "TARGETARCH",
    "TARGETVARIANT",
    "BUILDPLATFORM",
    "BUILDOS",
    "BUILDARCH",
    "BUILDVARIANT",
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
    pulled.uncertain = ["#!", "//", "{"]
        .iter()
        .any(|start| contents.trim_start().starts_with(start));

    // The frontend image. The build argument replaces the directive.
    let syntax = build_args.get(SYNTAX_BUILD_ARG).cloned().or_else(|| {
        contents
            .lines()
            .map_while(parser_directive)
            .find(|(key, _)| key.eq_ignore_ascii_case("syntax"))
            .map(|(_, value)| value.to_string())
    });
    if let Some(syntax) = syntax.filter(|syntax| !syntax.trim().is_empty()) {
        pulled.add(syntax.trim().to_string());
    }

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
    let mut stage: Option<Scope> = None;
    let mut stage_names: Vec<Option<String>> = Vec::new();
    while let Some(instruction) = instructions.next_instruction() {
        // Docker looks for heredocs with a backslash whatever the file's
        // escape character is.
        pulled.uncertain |=
            !heredocs_are_plain(&instruction, escape) || !heredocs_are_plain(&instruction, '\\');
        if !instructions.skip_heredocs(&instruction) {
            // The rest of the file was swallowed by a heredoc that never
            // ends: whatever it pulls cannot be seen.
            pulled.unresolved += 1;
            break;
        }
        let (keyword, rest) = split_first_word(&instruction);
        if keyword.eq_ignore_ascii_case("FROM") {
            let operands: Vec<&str> = rest
                .split_whitespace()
                .filter(|word| !word.starts_with("--"))
                .collect();
            let Some(base) = operands.first() else {
                continue;
            };
            let name = match operands.get(1..3) {
                Some([keyword, name]) if keyword.eq_ignore_ascii_case("AS") => {
                    Some(name.to_ascii_lowercase())
                }
                _ => None,
            };
            let base = expander.expand(base, &|name| global.lookup_global(name));
            pulled.add_expanded(base, &stage_names, false)?;
            stage_names.push(name);
            stage = Some(Scope::default());
        } else if keyword.eq_ignore_ascii_case("ARG") {
            match stage.as_mut() {
                Some(stage) => {
                    stage.declare(rest, &mut expander, &build_args, Some(&global))?;
                }
                None => global.declare(rest, &mut expander, &build_args, None)?,
            }
        } else if keyword.eq_ignore_ascii_case("ENV") {
            if let Some(stage) = stage.as_mut() {
                stage.shadow(rest, &mut expander)?;
            }
        } else if keyword.eq_ignore_ascii_case("COPY") || keyword.eq_ignore_ascii_case("RUN") {
            let Some(scope) = stage.as_ref() else {
                continue;
            };
            let is_copy = keyword.eq_ignore_ascii_case("COPY");
            for source in instruction_flags(rest, escape)
                .iter()
                .filter_map(|flag| pulled_source(flag, is_copy))
            {
                // The base image can set a variable of the same name.
                pulled.uncertain |= source.contains('$');
                let source = expander.expand(&source, &|name| scope.lookup_stage(name));
                pulled.add_expanded(source, &stage_names, is_copy)?;
            }
        }
    }
    Ok(pulled)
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
            || self.images.iter().any(|image| image.contains(UNKNOWN))
        {
            return Err(PulledImagesError::NotKnownBeforeBuild);
        }
        Ok(self.images)
    }

    /// Record what a reference expanded to, unless it names an earlier stage.
    /// An unreadable one is counted; one over a limit is passed on.
    fn add_expanded(
        &mut self,
        reference: Result<String, ExpandError>,
        stage_names: &[Option<String>],
        by_index: bool,
    ) -> Result<(), ExpandError> {
        match reference {
            Ok(image) if !is_stage(&image, stage_names, by_index) => self.add(image),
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
/// takes one (`COPY --from`), by index. `FROM 5` is the image `5`.
fn is_stage(reference: &str, stage_names: &[Option<String>], by_index: bool) -> bool {
    if by_index && !reference.is_empty() && reference.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let reference = reference.to_ascii_lowercase();
    stage_names.iter().flatten().any(|name| *name == reference)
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
    /// `${NAME:-word}`, `${NAME-word}`, `${NAME:+word}` or `${NAME+word}`. A
    /// lone `$` stays as it is.
    fn expand_reference(
        &mut self,
        out: &mut String,
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        depth: usize,
        lookup: &dyn Fn(&str) -> Lookup,
    ) -> Result<(), ExpandError> {
        let is_name = |ch: &char| ch.is_ascii_alphanumeric() || *ch == '_';
        if chars.next_if_eq(&'{').is_none() {
            let mut name = String::new();
            while let Some(ch) = chars.next_if(is_name) {
                name.push(ch);
            }
            if name.is_empty() {
                return self.push(out, '$');
            }
            return self.push_value(out, lookup(&name));
        }
        let mut name = String::new();
        while let Some(ch) = chars.next_if(is_name) {
            name.push(ch);
        }
        if name.is_empty() {
            return Err(ExpandError::Unreadable);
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
                '{' => braces += 1,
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
mod tests {
    use super::*;

    fn images(contents: &str, args: &[(&str, &str)]) -> PulledImages {
        let args = args
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        dockerfile_pulled_images(contents, &args)
    }

    /// A caller that must know every image is told when Docker might read the
    /// file another way. The credentials of what is listed are not affected.
    #[test]
    fn a_file_docker_may_read_differently_names_no_image_for_certain() {
        for hidden in [
            // Frontends BuildKit finds and `# syntax=` alone does not show.
            "//syntax=evil:1\nFROM good\n",
            "// syntax=evil:1\nanything\n",
            "{\"syntax\": \"evil:1\"}",
            "#!/usr/bin/env docker\n# syntax=evil:1\nFROM good\n",
            // No heredoc for Docker, so it reads the lines in between.
            "FROM good\nRUN echo \"a <<EOT b\"\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT\n",
            "FROM good\nRUN echo ${A:- <<EOT}\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT}\n",
            "FROM good\nRUN echo it's <<EOT\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT\n",
            "FROM good\nRUN true \\ <<EOT\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT\n",
            "# escape=`\nFROM good\nRUN true \\ <<EOT\nCOPY --from=evil:1 /x /x\nRUN true `\nEOT\n",
            "# escape=`\nFROM good\nRUN echo `\" <<EOT \"\nCOPY --from=evil:1 /x /x\nRUN true `\nEOT\n",
            // Another terminator than the one read here.
            "FROM good\nRUN <<E\"O\"T\nEOT\nCOPY --from=evil:1 /x /x\nRUN true \\\nE\"O\"T\n",
            // A heredoc for Docker once the variable is empty.
            "FROM good\nRUN $A<<EOT\nFROM good AS evil\nEOT\nCOPY --from=evil /x /x\n",
            // The base image may set A.
            "FROM good\nARG A=good\nCOPY --from=$A /x /x\n",
        ] {
            assert!(images(hidden, &[]).all().is_err(), "{hidden}");
        }
        for plain in [
            "FROM good\nRUN <<EOT\nFROM nothing\nEOT\n",
            "FROM good\nRUN bash -c \"it's\" <<-'E_1'\nFROM nothing\n\tE_1\n",
            "FROM good\nCOPY <<\"EOT\" /etc/x\nFROM nothing\nEOT\n",
            "FROM good\nRUN echo $((1<<3)) && cat <<<\"${A:-x}\"\n",
            "FROM good\nRUN echo a\\ b \\\"c && cat <<<EOT\n",
            "# a note\nFROM \\\n  # another\n\n  good\n",
        ] {
            assert_eq!(images(plain, &[]).all(), Ok(set(&["good"])), "{plain}");
        }
    }

    fn set(images: &[&str]) -> BTreeSet<String> {
        images.iter().map(|image| image.to_string()).collect()
    }

    #[test]
    fn lists_every_external_base_but_not_earlier_stages() {
        let pulled = images(
            "FROM --platform=$BUILDPLATFORM registry.example.com/team/builder:1 AS Build\n\
             RUN make\n\
             FROM build AS test\n\
             from node:22-slim\n\
             COPY --from=build /out /app\n\
             FROM scratch\n",
            &[],
        );
        assert_eq!(
            pulled.images,
            set(&["registry.example.com/team/builder:1", "node:22-slim"])
        );
        assert_eq!(pulled.unresolved, 0);
    }

    #[test]
    fn copy_from_and_mount_from_images_are_pulled_but_stage_references_are_not() {
        let pulled = images(
            "FROM node:22 AS deps\n\
             FROM node:22\n\
             COPY --from=registry.example.com/tools/cli:2 /cli /usr/bin/cli\n\
             COPY --from=0 /a /b\n\
             COPY --from=deps /c /d\n\
             RUN --mount=type=bind,from=other.example.com:5000/data,target=/data \\\n\
                 --mount=type=cache,target=/cache cp /data/x /x\n\
             RUN --mount=type=bind,from=deps,target=/deps ls\n\
             ONBUILD COPY --from=later.example.com/img /x /y\n",
            &[],
        );
        assert_eq!(
            pulled.images,
            set(&[
                "node:22",
                "registry.example.com/tools/cli:2",
                "other.example.com:5000/data",
            ])
        );
        assert_eq!(pulled.unresolved, 0);
    }

    #[test]
    fn the_syntax_frontend_is_pulled_and_the_build_argument_replaces_it() {
        let dockerfile = "# syntax=registry.example.com/frontend:1\nFROM node:22\n";
        assert_eq!(
            images(dockerfile, &[]).images,
            set(&["registry.example.com/frontend:1", "node:22"])
        );
        assert_eq!(
            images(dockerfile, &[(SYNTAX_BUILD_ARG, "docker/dockerfile:1")]).images,
            set(&["docker/dockerfile:1", "node:22"])
        );
        // Only at the top: a later `# syntax=` is a comment.
        assert_eq!(
            images("FROM node:22\n# syntax=registry.example.com/x\n", &[]).images,
            set(&["node:22"])
        );
    }

    #[test]
    fn from_expands_global_args_with_build_arguments_overriding_defaults() {
        let dockerfile = "ARG REGISTRY=registry.example.com\n\
                          ARG BASE=${REGISTRY}/base\n\
                          ARG TAG\n\
                          FROM ${BASE}:${TAG:-latest}\n\
                          FROM \"$REGISTRY\"/quoted\n";
        assert_eq!(
            images(dockerfile, &[]).images,
            set(&[
                "registry.example.com/base:latest",
                "registry.example.com/quoted"
            ])
        );
        assert_eq!(
            images(
                dockerfile,
                &[("REGISTRY", "other.example.com"), ("TAG", "2")]
            )
            .images,
            set(&["other.example.com/base:2", "other.example.com/quoted"])
        );
        // A build argument the Dockerfile does not declare before `FROM` is
        // not visible there, and an undeclared name is empty.
        let pulled = images(
            "FROM ${HOST:-node}:22\nARG HOST\n",
            &[("HOST", "registry.example.com/x")],
        );
        assert_eq!(pulled.images, set(&["node:22"]));
    }

    /// Declaring a name again without a default does not clear it. In a stage
    /// the global value comes first, then the one the stage already has.
    #[test]
    fn an_arg_repeated_without_a_default_keeps_its_value() {
        for (dockerfile, expected) in [
            (
                "ARG BASE=registry.example.com/base:1\nARG BASE\nFROM $BASE\n",
                "registry.example.com/base:1",
            ),
            (
                "FROM scratch\nARG IMG=registry.example.com/x\nARG IMG\nCOPY --from=$IMG /a /b\n",
                "registry.example.com/x",
            ),
            // The global has no value to replace the stage's with.
            (
                "ARG IMG\nFROM scratch\nARG IMG=registry.example.com/x\nARG IMG\n\
                 COPY --from=$IMG /a /b\n",
                "registry.example.com/x",
            ),
            (
                "ARG IMG=global.example.com/x\nFROM scratch\nARG IMG=registry.example.com/x\n\
                 ARG IMG\nCOPY --from=$IMG /a /b\n",
                "global.example.com/x",
            ),
            // A platform argument given a value keeps it too.
            (
                "ARG TARGETARCH=registry.example.com\nARG TARGETARCH\nFROM $TARGETARCH/x\n",
                "registry.example.com/x",
            ),
        ] {
            let pulled = images(dockerfile, &[]);
            assert_eq!(pulled.images, set(&[expected]), "{dockerfile}");
            assert_eq!(pulled.unresolved, 0, "{dockerfile}");
        }

        // A build argument still wins over the value kept.
        let pulled = images(
            "ARG BASE=registry.example.com/base:1\nARG BASE\nFROM $BASE\n",
            &[("BASE", "other.example.com/base:2")],
        );
        assert_eq!(pulled.images, set(&["other.example.com/base:2"]));

        // An `ENV` in between leaves the value unknown, not the earlier one.
        let pulled = images(
            "FROM scratch\nARG IMG=registry.example.com/x\nENV IMG=other.example.com/x\n\
             ARG IMG\nCOPY --from=$IMG /a /b\n",
            &[],
        );
        assert!(pulled.images.is_empty(), "{:?}", pulled.images);
        assert_eq!(pulled.unresolved, 1);
    }

    #[test]
    fn a_registry_that_depends_on_an_unknown_value_is_unresolved() {
        for dockerfile in [
            "FROM ${TARGETARCH}.registry.example.com/app\n",
            "FROM $TARGETPLATFORM\n",
            "FROM node:${TARGETARCH}\n",
            "FROM node\nENV IMG=registry.example.com/x\nCOPY --from=$IMG /a /b\n",
            "FROM ${BROKEN\n",
            "FROM node\nRUN <<EOF\nnever ends\n",
        ] {
            let pulled = images(dockerfile, &[]);
            assert_eq!(pulled.unresolved, 1, "{dockerfile}");
            assert!(
                pulled
                    .images
                    .iter()
                    .all(|image| !image.contains("registry.example.com")),
                "{dockerfile}: {:?}",
                pulled.images
            );
        }
        // An unknown value after the registry does not hide it.
        let pulled = images(
            "FROM registry.example.com/app:${TARGETARCH}\n\
             FROM node\nARG IMG=registry.example.com/y\nCOPY --from=$IMG /a /b\n",
            &[],
        );
        assert_eq!(pulled.unresolved, 0);
        assert_eq!(
            pulled
                .images
                .iter()
                .map(|image| image.split('/').next().unwrap_or_default().to_string())
                .collect::<BTreeSet<_>>(),
            set(&["registry.example.com", "node"])
        );
    }

    /// An `ARG` default with an unknown part keeps its known registry, as
    /// the same reference written inline in the `FROM` does; only an unknown
    /// host leaves it unresolved.
    #[test]
    fn an_arg_with_an_unknown_tag_keeps_its_registry() {
        let hosts = |pulled: &PulledImages| {
            pulled
                .images
                .iter()
                .map(|image| image.split('/').next().unwrap_or_default().to_string())
                .collect::<BTreeSet<_>>()
        };
        for dockerfile in [
            "ARG BASE=registry.example.com/team/base:${TARGETARCH}\nFROM ${BASE}\n",
            "ARG HOST=registry.example.com\nARG BASE=${HOST}/team/base:${TARGETARCH}\nFROM $BASE\n",
            "FROM node\nARG IMG=registry.example.com/tools:${TARGETARCH}\nCOPY --from=$IMG /a /b\n",
        ] {
            let pulled = images(dockerfile, &[]);
            assert_eq!(pulled.unresolved, 0, "{dockerfile}");
            assert!(
                hosts(&pulled).contains("registry.example.com"),
                "{dockerfile}: {:?}",
                pulled.images
            );
        }
        for dockerfile in [
            "ARG BASE=${TARGETARCH}.registry.example.com/team/base\nFROM ${BASE}\n",
            "ARG BASE=${TARGETARCH}\nFROM ${BASE}/team/base\n",
            // All unknown, so maybe empty: the fallback may or may not apply.
            "ARG BASE=${TARGETARCH}\nFROM ${BASE:-registry.example.com/team/base}\n",
        ] {
            let pulled = images(dockerfile, &[]);
            assert_eq!(pulled.unresolved, 1, "{dockerfile}");
            assert!(
                !hosts(&pulled).contains("registry.example.com"),
                "{dockerfile}: {:?}",
                pulled.images
            );
        }
    }

    /// Values that double line by line, whatever form the reference takes,
    /// stop the scan before they are built, and nothing found so far is
    /// reported either: the build gets no credentials.
    #[test]
    fn args_that_grow_past_the_limits_stop_the_scan_and_report_no_image() {
        let from = "FROM registry.example.com/base\n";
        let doubling = |first: &str, line: &str| format!("{first}{}", line.repeat(40));
        for (case, dockerfile) in [
            (
                "a plain reference",
                doubling("ARG A=x\n", "ARG A=$A$A\n") + from,
            ),
            (
                "distinct names",
                (1..40).fold("ARG A0=x\n".to_string(), |file, i| {
                    format!("{file}ARG A{i}=$A{0}$A{0}\n", i - 1)
                }) + from,
            ),
            (
                "an alternative value",
                doubling("ARG A=x\n", "ARG A=${A:+$A$A}\n") + from,
            ),
            (
                "a default value",
                doubling("ARG A=x\n", "ARG A=${NONE:-$A$A}\n") + from,
            ),
            (
                "an alternative that is dropped",
                "ARG A=x\n".to_string()
                    + &"ARG A=$A$A\n".repeat(16)
                    + "ARG B=${NONE:+$A$A}\n"
                    + from,
            ),
            (
                "an unknown value",
                doubling("ARG A=x$TARGETARCH\n", "ARG A=$A$A\n") + from,
            ),
            (
                "a stage, after an image was found",
                from.to_string() + &doubling("ARG A=x\n", "ARG A=$A$A\n"),
            ),
            (
                "the reference itself",
                "ARG A=x\n".to_string() + &"ARG A=$A$A\n".repeat(16) + "FROM $A$A\n" + from,
            ),
        ] {
            assert_eq!(
                images(&dockerfile, &[]),
                PulledImages {
                    over_limit: true,
                    ..Default::default()
                },
                "{case}"
            );
        }
    }

    /// Values that each stay within the limit still add up, also when one
    /// replaces another, and so do names without a value.
    #[test]
    fn many_args_within_the_value_limit_reach_the_total_limit() {
        let value = "x".repeat(MAX_EXPANDED_VALUE_BYTES);
        let copies = MAX_EXPANDED_TOTAL_BYTES / MAX_EXPANDED_VALUE_BYTES;
        let names = MAX_EXPANDED_TOTAL_BYTES / DECLARATION_OVERHEAD_BYTES;
        for dockerfile in [
            format!("ARG A={value}\n{}", "ARG B=$A\n".repeat(copies)),
            format!("ARG{}\n", " N".repeat(names)),
            format!("FROM node\nENV{}\n", " N=1".repeat(names)),
        ] {
            let pulled = images(&(dockerfile + "FROM registry.example.com/base\n"), &[]);
            assert!(pulled.over_limit);
            assert!(pulled.images.is_empty());
        }
    }

    /// A quoted or escaped space belongs to the default: the words after it
    /// are not declarations of their own, and those after the quote are.
    #[test]
    fn a_quoted_default_with_spaces_is_one_declaration() {
        for declaration in [
            "ARG CHOICE=\"use private\"",
            "ARG CHOICE='use private'",
            "ARG CHOICE=use\\ private",
            "ARG CHOICE=\"use \\\" private\"",
            "# escape=`\nARG CHOICE=use` private",
            "ARG CHOICE='ends with \\' OTHER=x",
            "ARG FIRST=\"a b\"  CHOICE=$FIRST",
        ] {
            let pulled = images(
                &format!("{declaration}\nFROM ${{CHOICE:+registry.example.com/base:1}}\n"),
                &[],
            );
            assert_eq!(
                pulled.images,
                set(&["registry.example.com/base:1"]),
                "{declaration}"
            );
            assert_eq!(pulled.unresolved, 0, "{declaration}");
        }

        // Text inside the quotes declares nothing, so it cannot name the
        // registry the build is thought to pull from.
        let pulled = images(
            "ARG HOST=other.example.com NOTE=\"was HOST=registry.example.com before\"\n\
             FROM ${HOST}/base\n",
            &[],
        );
        assert_eq!(pulled.images, set(&["other.example.com/base"]));

        // A quote that never ends leaves the value unknown.
        let pulled = images(
            "ARG CHOICE=\"use private\nFROM ${CHOICE:+registry.example.com/base}\n",
            &[],
        );
        assert!(pulled.images.is_empty(), "{:?}", pulled.images);
        assert_eq!(pulled.unresolved, 1);
    }

    /// A quoted value with spaces counts towards the limits like any other.
    #[test]
    fn quoted_args_with_spaces_are_bounded_too() {
        let dockerfile = format!(
            "ARG A=\"x y\"\n{}FROM registry.example.com/base\n",
            "ARG A=\"$A ${A:+$A}\"\n".repeat(40)
        );
        let pulled = images(&dockerfile, &[]);
        assert!(pulled.over_limit);
        assert!(pulled.images.is_empty());
    }

    /// Nesting is followed to a fixed depth, so it cannot exhaust the stack.
    #[test]
    fn references_nested_past_the_limit_stop_the_scan() {
        let nested = |depth: usize| {
            format!(
                "ARG A=x\nFROM {}registry.example.com/base{}\n",
                "${A:+".repeat(depth),
                "}".repeat(depth)
            )
        };
        let followed = images(&nested(MAX_REFERENCE_DEPTH), &[]);
        assert_eq!(followed.images, set(&["registry.example.com/base"]));
        assert!(!followed.over_limit);
        assert!(images(&nested(MAX_REFERENCE_DEPTH + 1), &[]).over_limit);
    }

    /// The limits are about what the Dockerfile grows: a value of exactly the
    /// limit is kept, and a large build argument it only declares is not
    /// counted, in however many stages.
    #[test]
    fn values_within_the_limits_do_not_stop_the_scan() {
        let value = "x".repeat(MAX_EXPANDED_VALUE_BYTES);
        let pulled = images(
            &format!("ARG A={value}\nFROM registry.example.com/base\n"),
            &[],
        );
        assert_eq!(pulled.images, set(&["registry.example.com/base"]));

        let large = "x".repeat(MAX_EXPANDED_TOTAL_BYTES);
        let dockerfile = format!(
            "ARG BUNDLE\n{}",
            "FROM registry.example.com/base\nARG BUNDLE\n".repeat(10)
        );
        let pulled = images(&dockerfile, &[("BUNDLE", large.as_str())]);
        assert_eq!(pulled.images, set(&["registry.example.com/base"]));
        assert!(!pulled.over_limit);
    }

    /// A `FROM` inside a heredoc body is data, not a stage.
    #[test]
    fn heredoc_bodies_are_not_read_as_instructions() {
        let pulled = images(
            "FROM node:22\nCOPY <<EOF /notes\nFROM registry.example.com/not-pulled\nEOF\n",
            &[],
        );
        assert_eq!(pulled.images, set(&["node:22"]));
    }

    #[test]
    fn continuations_and_the_escape_directive_are_followed() {
        let pulled = images(
            "# escape=`\nFROM registry.example.com/`\nbase:1\nCOPY `\n  --from=other.example.com/x /a /b\n",
            &[],
        );
        assert_eq!(
            pulled.images,
            set(&["registry.example.com/base:1", "other.example.com/x"])
        );
    }
}
