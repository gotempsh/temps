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

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{
    instruction_flags, mount_fields, parser_directive, split_first_word, DockerfileInstructions,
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
}

/// The images building `contents` with `build_args` pulls. See the module
/// documentation for what counts and how variables are expanded.
pub fn dockerfile_pulled_images(
    contents: &str,
    build_args: &HashMap<String, String>,
) -> PulledImages {
    let mut pulled = PulledImages::default();
    let contents = contents.trim_start_matches('\u{feff}');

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
    let mut global = Scope::global();
    let mut stage: Option<Scope> = None;
    let mut stage_names: Vec<Option<String>> = Vec::new();
    while let Some(instruction) = instructions.next_instruction() {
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
            match expand(base, escape, &|name| global.lookup_global(name)) {
                Some(base) if !is_stage(&base, &stage_names) => pulled.add(base),
                Some(_) => {}
                None => pulled.unresolved += 1,
            }
            stage_names.push(name);
            stage = Some(Scope::default());
        } else if keyword.eq_ignore_ascii_case("ARG") {
            match stage.as_mut() {
                Some(stage) => stage.declare(rest, escape, build_args, Some(&global)),
                None => global.declare(rest, escape, build_args, None),
            }
        } else if keyword.eq_ignore_ascii_case("ENV") {
            if let Some(stage) = stage.as_mut() {
                stage.shadow(rest);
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
                match expand(&source, escape, &|name| scope.lookup_stage(name)) {
                    Some(source) if !is_stage(&source, &stage_names) => pulled.add(source),
                    Some(_) => {}
                    None => pulled.unresolved += 1,
                }
            }
        }
    }
    pulled
}

impl PulledImages {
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

/// The image (or stage) a `COPY` or `RUN` flag reads from: `--from=` on
/// `COPY`, a mount's `from=` field on `RUN`.
fn pulled_source(flag: &str, is_copy: bool) -> Option<String> {
    if is_copy {
        return flag.strip_prefix("--from=").map(str::to_string);
    }
    mount_fields(flag.strip_prefix("--mount=")?)
        .into_iter()
        .find_map(|field| {
            let (key, value) = field.split_once('=')?;
            key.eq_ignore_ascii_case("from").then(|| value.to_string())
        })
}

/// Whether `reference` names an earlier stage, by name or by index.
fn is_stage(reference: &str, stage_names: &[Option<String>]) -> bool {
    if !reference.is_empty() && reference.bytes().all(|byte| byte.is_ascii_digit()) {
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
    Set(String),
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
            Some(Lookup::Set(value)) => Lookup::Set(value.clone()),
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
    /// then the default, then (in a stage) the global value it redeclares.
    fn declare(
        &mut self,
        arguments: &str,
        escape: char,
        build_args: &HashMap<String, String>,
        global: Option<&Scope>,
    ) {
        for word in arguments.split_whitespace() {
            let (name, default) = match word.split_once('=') {
                Some((name, default)) => (name, Some(default)),
                None => (word, None),
            };
            if name.is_empty() {
                continue;
            }
            let value = if let Some(value) = build_args.get(name) {
                Lookup::Set(value.clone())
            } else if let Some(default) = default {
                let lookup = |reference: &str| self.lookup(reference, global.is_some());
                // An unknown part stays in the value, as it does inline in a
                // `FROM`: only where it lands decides whether the registry
                // is known. A value with nothing known in it may be empty.
                match expand(default, escape, &lookup) {
                    Some(value) if value.is_empty() || value.chars().any(|c| c != UNKNOWN) => {
                        Lookup::Set(value)
                    }
                    _ => Lookup::Unknown,
                }
            } else if let Some(inherited) = global.and_then(|global| global.0.get(name)) {
                inherited.clone()
            } else if PLATFORM_ARGS.contains(&name) {
                Lookup::Unknown
            } else {
                Lookup::Unset
            };
            self.0.insert(name.to_string(), value);
        }
    }

    /// An `ENV` in a stage replaces the `ARG` of the same name, with a
    /// value this does not follow.
    fn shadow(&mut self, arguments: &str) {
        for word in arguments.split_whitespace() {
            let name = word.split('=').next().unwrap_or_default();
            if !name.is_empty() {
                self.0.insert(name.to_string(), Lookup::Unknown);
            }
        }
    }
}

/// `word` with quotes removed, escapes applied and variable references
/// expanded through `lookup`, an unknown value standing as [`UNKNOWN`].
/// `None` when the word cannot be read: an unterminated quote or `${`, or a
/// form this does not model.
fn expand(word: &str, escape: char, lookup: &dyn Fn(&str) -> Lookup) -> Option<String> {
    let mut out = String::new();
    let mut chars = word.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => out.push(ch),
            (None, '\'' | '"') => quote = Some(ch),
            (_, _) if ch == escape => out.push(chars.next()?),
            (_, '$') => out.push_str(&expand_reference(&mut chars, escape, lookup)?),
            _ => out.push(ch),
        }
    }
    quote.is_none().then_some(out)
}

/// The value of the reference after a `$`: `$NAME`, `${NAME}`,
/// `${NAME:-word}`, `${NAME-word}`, `${NAME:+word}` or `${NAME+word}`. A
/// lone `$` stays as it is.
fn expand_reference(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    escape: char,
    lookup: &dyn Fn(&str) -> Lookup,
) -> Option<String> {
    let is_name = |ch: &char| ch.is_ascii_alphanumeric() || *ch == '_';
    if chars.next_if_eq(&'{').is_none() {
        let mut name = String::new();
        while let Some(ch) = chars.next_if(is_name) {
            name.push(ch);
        }
        if name.is_empty() {
            return Some("$".to_string());
        }
        return Some(value_of(lookup(&name)));
    }
    let mut name = String::new();
    while let Some(ch) = chars.next_if(is_name) {
        name.push(ch);
    }
    if name.is_empty() {
        return None;
    }
    let colon = chars.next_if_eq(&':').is_some();
    let operator = match chars.next()? {
        '}' if !colon => return Some(value_of(lookup(&name))),
        operator @ ('-' | '+') => operator,
        _ => return None,
    };
    // The word runs to the matching `}`; nested references are expanded.
    let mut word = String::new();
    let mut depth = 0_usize;
    loop {
        let ch = chars.next()?;
        if ch == escape {
            word.push(ch);
            word.push(chars.next()?);
            continue;
        }
        match ch {
            '{' => depth += 1,
            '}' if depth == 0 => break,
            '}' => depth -= 1,
            _ => {}
        }
        word.push(ch);
    }
    let word = expand(&word, escape, lookup)?;
    // `:-`/`:+` treat an empty value like an unset one; `-`/`+` do not.
    let value = match lookup(&name) {
        Lookup::Unknown => return Some(UNKNOWN.to_string()),
        Lookup::Set(value) if !(colon && value.is_empty()) => Some(value),
        Lookup::Set(_) | Lookup::Unset => None,
    };
    Some(match (value, operator) {
        (Some(value), '-') => value,
        (None, '-') => word,
        (Some(_), _) => word,
        (None, _) => String::new(),
    })
}

fn value_of(lookup: Lookup) -> String {
    match lookup {
        Lookup::Set(value) => value,
        Lookup::Unset => String::new(),
        Lookup::Unknown => UNKNOWN.to_string(),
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
