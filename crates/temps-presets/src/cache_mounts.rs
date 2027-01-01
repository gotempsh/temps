// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cache mounts of a builder that has no cache namespaces.
//!
//! BuildKit prefixes the ID of every `RUN --mount=type=cache` with the build
//! argument `BUILDKIT_CACHE_MOUNT_NS`. Buildah, which builds for Podman, does
//! not know that argument, so there the prefix is written into the Dockerfile.

use super::build_secrets::{heredoc_terminator, shell_words};
use std::collections::VecDeque;

/// Prefix the ID of every cache mount in `content` with `namespace`.
///
/// Only the flags of a `RUN` instruction are changed, also when they continue
/// on the next lines; the command and heredoc bodies are copied as they are.
/// The ID is added last, where it wins over one that a variable expands to.
/// A mount without an ID is known by its target, and keeps being so.
pub fn namespace_cache_mounts(content: &str, namespace: &str) -> String {
    let mut ids = Vec::new();
    let mut heredocs: VecDeque<(String, bool)> = VecDeque::new();
    let mut instruction = Instruction::default();
    let mut next = 0;

    for line in content.split_inclusive('\n') {
        let start = next;
        next += line.len();
        let text = line.trim_end_matches(['\n', '\r']);
        if let Some((terminator, strip_tabs)) = heredocs.front() {
            let body = if *strip_tabs {
                text.trim_start_matches('\t')
            } else {
                text
            };
            if body == terminator {
                heredocs.pop_front();
            }
            continue;
        }
        // Neither ends an instruction that continues around it.
        if text.trim().is_empty() || text.trim_start().starts_with('#') {
            continue;
        }
        let continued = text.trim_end_matches([' ', '\t']).strip_suffix('\\');
        instruction.push(continued.unwrap_or(text), start);
        if continued.is_none() {
            let complete = std::mem::take(&mut instruction);
            ids.extend(complete.cache_ids(namespace));
            heredocs = complete.heredocs();
        }
    }
    ids.extend(instruction.cache_ids(namespace));

    let mut rendered = String::with_capacity(content.len());
    let mut copied = 0;
    for (position, id) in ids {
        rendered.push_str(&content[copied..position]);
        rendered.push_str(&id);
        copied = position;
    }
    rendered.push_str(&content[copied..]);
    rendered
}

/// An instruction with its continued lines joined, as the builder reads it.
#[derive(Default)]
struct Instruction {
    text: String,
    /// Where each line starts in `text`, and in the Dockerfile.
    lines: Vec<(usize, usize)>,
}

impl Instruction {
    fn push(&mut self, line: &str, start: usize) {
        self.lines.push((self.text.len(), start));
        self.text.push_str(line);
    }

    /// What to add to the Dockerfile, and where, to give each cache mount of
    /// a `RUN` its ID in `namespace`.
    fn cache_ids(&self, namespace: &str) -> Vec<(usize, String)> {
        let mut words = shell_words(&self.text).into_iter();
        if !words
            .next()
            .is_some_and(|keyword| keyword.eq_ignore_ascii_case("RUN"))
        {
            return Vec::new();
        }
        words
            .take_while(|word| word.starts_with("--") && *word != "--")
            .filter_map(|flag| {
                let id = cache_mount_id(flag)?;
                // `flag` is a slice of `text`.
                let end = flag.as_ptr() as usize - self.text.as_ptr() as usize + flag.len();
                let (line, start) = self.lines.iter().rev().find(|(line, _)| *line < end)?;
                Some((start + end - line, format!(",id={namespace}-{id}")))
            })
            .collect()
    }

    /// The heredocs whose bodies follow the instruction, in their order.
    fn heredocs(&self) -> VecDeque<(String, bool)> {
        let words = shell_words(&self.text);
        let takes_heredocs = words.first().is_some_and(|keyword| {
            ["RUN", "COPY", "ADD"]
                .iter()
                .any(|instruction| keyword.eq_ignore_ascii_case(instruction))
        });
        if !takes_heredocs {
            return VecDeque::new();
        }
        words.into_iter().filter_map(heredoc_terminator).collect()
    }
}

/// What tells the cache of a `--mount=type=cache` flag from others: its ID,
/// or its target without one. `None` for any other flag.
fn cache_mount_id(flag: &str) -> Option<String> {
    let options = mount_options(flag.strip_prefix("--mount=")?);
    let value = |names: &[&str]| {
        options
            .iter()
            .rfind(|(name, value)| {
                names.contains(&unquoted(name).trim()) && !unquoted(value).is_empty()
            })
            .map(|(_, value)| value)
    };
    (unquoted(value(&["type"])?).trim() == "cache")
        .then(|| value(&["id"]).or_else(|| value(&["target", "dst", "destination"])))
        .flatten()
        .cloned()
}

/// The names and values of a mount's options as they are written. Quotes can
/// be around the whole mount, an option or a value, so what is inside them
/// gets its own: every name and value can be copied elsewhere.
fn mount_options(mount: &str) -> Vec<(String, String)> {
    let mut options = Vec::new();
    let mut name = None;
    let mut part = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for character in mount.chars() {
        if !escaped && (character == ',' || (character == '=' && name.is_none())) {
            part.extend(quote);
            let complete = std::mem::replace(&mut part, quote.into_iter().collect());
            if character == '=' {
                name = Some(complete);
            } else if let Some(name) = name.take() {
                options.push((name, complete));
            }
            continue;
        }
        part.push(character);
        if escaped {
            escaped = false;
        } else if character == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(character) {
            quote = None;
        } else if quote.is_none() && matches!(character, '"' | '\'') {
            quote = Some(character);
        }
    }
    options.extend(name.map(|name| (name, part)));
    options
}

fn unquoted(text: &str) -> String {
    text.replace(['"', '\''], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn namespaced(content: &str) -> String {
        namespace_cache_mounts(content, "ns")
    }

    #[test]
    fn every_cache_mount_gets_the_namespace() {
        for (before, after) in [
            (
                "RUN --mount=type=cache,id=npm,target=/c npm ci\n",
                "RUN --mount=type=cache,id=npm,target=/c,id=ns-npm npm ci\n",
            ),
            // Without an ID the target is what tells the cache from others.
            (
                "run --mount=target=/root/.npm,type=cache npm ci",
                "run --mount=target=/root/.npm,type=cache,id=ns-/root/.npm npm ci",
            ),
            (
                "RUN --mount=\"type=cache,dst=/c\" --network=none --mount=type=cache,id=$ID,target=/d x\n",
                "RUN --mount=\"type=cache,dst=/c\",id=ns-\"/c\" --network=none --mount=type=cache,id=$ID,target=/d,id=ns-$ID x\n",
            ),
            (
                "RUN --mount=type=secret,id=A,env=A \\\r\n  # why\r\n\r\n  --mount=type=cache,target=/c\\\r\n  make\r\n",
                "RUN --mount=type=secret,id=A,env=A \\\r\n  # why\r\n\r\n  --mount=type=cache,target=/c,id=ns-/c\\\r\n  make\r\n",
            ),
            // A flag that goes on at the start of the next line.
            (
                "RUN --mount=type=cache,\\\ntarget=/c x\n",
                "RUN --mount=type=cache,\\\ntarget=/c,id=ns-/c x\n",
            ),
        ] {
            assert_eq!(namespaced(before), after);
        }
    }

    /// An unbalanced quote would fail a build that works elsewhere.
    #[test]
    fn a_quoted_value_keeps_its_quotes_balanced() {
        for (mount, id) in [
            (r#"type=cache,target="/c""#, r#""/c""#),
            (r#"type=cache,target=/c,id="npm""#, r#""npm""#),
            (r#"type=cache,id='my cache',target=/c"#, "'my cache'"),
            (r#""id=npm,type=cache",target=/c"#, r#""npm""#),
            (r#"type=cache,"id=a b",target=/c"#, r#""a b""#),
            (r#"type=cache,id=a"$B",target=/c"#, r#"a"$B""#),
            // An empty ID is none.
            (r#"type=cache,id="",target=/c,readonly"#, "/c"),
        ] {
            assert_eq!(
                namespaced(&format!("RUN --mount={mount} x\n")),
                format!("RUN --mount={mount},id=ns-{id} x\n")
            );
        }
    }

    #[test]
    fn everything_else_is_copied_as_it_is() {
        for content in [
            "",
            "FROM node\nRUN --mount=type=secret,id=A,env=A npm ci\n",
            "RUN --mount=type=bind,target=/c true\nCOPY --from=a /cache /cache\n",
            // The command, on the same line and on the next one.
            "RUN echo --mount=type=cache,target=/c\n",
            "RUN echo \\\n  --mount=type=cache,target=/c\n",
            "COPY <<EOF /build.sh\nRUN --mount=type=cache,target=/c x\nEOF\n",
            "# RUN --mount=type=cache,target=/c x\n",
            // Opened on a continued line, and the second of two.
            "COPY \\\n  <<EOF /a\nRUN --mount=type=cache,target=/c x\nEOF\n",
            "COPY <<A <<-B /t/\nA file\nA\nRUN --mount=type=cache,target=/c x\n\tB\n",
        ] {
            assert_eq!(namespaced(content), content);
        }
    }

    #[test]
    fn a_heredoc_command_keeps_its_body_and_namespaces_its_flags() {
        assert_eq!(
            namespaced("RUN --mount=type=cache,target=/c <<EOF\nRUN --mount=type=cache,target=/c\nEOF\nRUN --mount=type=cache,target=/d x\n"),
            "RUN --mount=type=cache,target=/c,id=ns-/c <<EOF\nRUN --mount=type=cache,target=/c\nEOF\nRUN --mount=type=cache,target=/d,id=ns-/d x\n"
        );
    }
}
