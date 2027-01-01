// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cache mounts of a builder that has no cache namespaces.
//!
//! BuildKit prefixes the ID of every `RUN --mount=type=cache` with the build
//! argument `BUILDKIT_CACHE_MOUNT_NS`. Buildah, which builds for Podman, does
//! not know that argument, so there the prefix is written into the Dockerfile.

use super::build_secrets::{heredoc_terminator, shell_words};

/// Prefix the ID of every cache mount in `content` with `namespace`.
///
/// Only the flags of a `RUN` instruction are changed, also when they continue
/// on the next lines; the command and heredoc bodies are copied as they are.
/// The ID is added last, where it wins over one that a variable expands to.
/// A mount without an ID is known by its target, and keeps being so.
pub fn namespace_cache_mounts(content: &str, namespace: &str) -> String {
    let mut rendered = String::with_capacity(content.len());
    let mut heredoc: Option<(String, bool)> = None;
    // Inside an instruction that continues on the next line.
    let mut continuing = false;
    // Inside the flags of a `RUN`, which its command ends.
    let mut in_flags = false;

    for line in content.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        if let Some((terminator, strip_tabs)) = &heredoc {
            let body = if *strip_tabs {
                text.trim_start_matches('\t')
            } else {
                text
            };
            if body == terminator {
                heredoc = None;
            }
            rendered.push_str(line);
            continue;
        }
        // Neither ends an instruction that continues around it.
        if text.trim().is_empty() || text.trim_start().starts_with('#') {
            rendered.push_str(line);
            continue;
        }

        let mut words = shell_words(text).into_iter();
        if !continuing {
            let keyword = words.next().unwrap_or_default();
            in_flags = keyword.eq_ignore_ascii_case("RUN");
            if ["RUN", "COPY", "ADD"]
                .iter()
                .any(|instruction| keyword.eq_ignore_ascii_case(instruction))
            {
                heredoc = shell_words(text).into_iter().find_map(heredoc_terminator);
            }
        }
        let mut copied = 0;
        while in_flags {
            let Some(word) = words.next().filter(|word| *word != "\\") else {
                break;
            };
            // A flag and the line's continuation can touch.
            let flag = word.strip_suffix('\\').unwrap_or(word);
            in_flags = flag.starts_with("--");
            if let Some(id) = cache_mount_id(flag) {
                // `word` is a slice of `text`, which starts where `line` does.
                let start = word.as_ptr() as usize - line.as_ptr() as usize;
                let quoted = flag.ends_with(['"', '\'']);
                let end = start + flag.len() - usize::from(quoted);
                rendered.push_str(&line[copied..end]);
                rendered.push_str(&format!(",id={namespace}-{id}"));
                copied = end;
            }
        }
        rendered.push_str(&line[copied..]);
        continuing = text.trim_end().ends_with('\\');
    }
    rendered
}

/// What tells the cache of a `--mount=type=cache` flag from others: its ID,
/// or its target without one. `None` for any other flag.
fn cache_mount_id(flag: &str) -> Option<&str> {
    let options = flag
        .strip_prefix("--mount=")?
        .trim_matches(|character| character == '"' || character == '\'');
    let value = |names: &[&str]| {
        options
            .split(',')
            .filter_map(|option| option.split_once('='))
            .filter(|(name, _)| names.contains(&name.trim()))
            .map(|(_, value)| value.trim())
            .next_back()
    };
    (value(&["type"])? == "cache")
        .then(|| value(&["id"]).or_else(|| value(&["target", "dst", "destination"])))
        .flatten()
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
                "RUN --mount=\"type=cache,dst=/c,id=ns-/c\" --network=none --mount=type=cache,id=$ID,target=/d,id=ns-$ID x\n",
            ),
            (
                "RUN --mount=type=secret,id=A,env=A \\\r\n  # why\r\n\r\n  --mount=type=cache,target=/c\\\r\n  make\r\n",
                "RUN --mount=type=secret,id=A,env=A \\\r\n  # why\r\n\r\n  --mount=type=cache,target=/c,id=ns-/c\\\r\n  make\r\n",
            ),
        ] {
            assert_eq!(namespaced(before), after);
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
