// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Secret build variables reach a generated Dockerfile as BuildKit secret
//! mounts, never as build arguments (#2408).
//!
//! A value passed with `--build-arg` is recorded in BuildKit's build history
//! on the host, and Docker keeps one declared in the final image's stage in
//! that image's metadata. So a variable that is not public is served instead
//! as `RUN --mount=type=secret,id=NAME,env=NAME`: the step sees it as an
//! environment variable for that `RUN` only, and nothing of it is written to
//! a layer, the image metadata or the build history.
//!
//! Autopack, which generates the Dockerfile of the `autopack` preset and of
//! every preset delegating to it (the `nixpacks*` slugs, Go, Rust, Python,
//! Java), declares secrets natively. The hand-written templates (Next.js,
//! Vite, Create React App, Rsbuild, Docusaurus and the Dockerfile presets)
//! declare an `ARG` for every build variable; [`mount_build_secrets`] turns
//! the `ARG` of each secret into a mount on every `RUN` of the stage that
//! declared it, from that point on, which is exactly where the value was
//! visible before.

use std::collections::BTreeSet;

use super::registry_prefix::parser_directive;
use super::{DockerfileConfig, DockerfileWithArgs, Preset};

/// The Dockerfile frontend a secret mount with `env=` needs (1.10 or later),
/// pinned like autopack's so a build that worked yesterday still works.
pub const SECRET_MOUNT_SYNTAX: &str = "docker/dockerfile:1.14";

/// The mount flags that serve `name` to a `RUN` step as an environment
/// variable. A value that is not set leaves the variable unset rather than
/// failing the step, as an `ARG` without a value did.
fn mount_flag(name: &str) -> String {
    format!(" --mount=type=secret,id={name},env={name},required=false")
}

/// Generate the Dockerfile `preset` builds with, serving every name in
/// `config.build_secrets` through secret mounts instead of build arguments.
///
/// The result lists in `served_secrets` the secrets its `RUN` steps mount: a
/// secret not listed is read by no step of this Dockerfile and need not be
/// served at all.
pub async fn generate_dockerfile(
    preset: &dyn Preset,
    config: DockerfileConfig<'_>,
) -> DockerfileWithArgs {
    let secrets: Vec<String> = config.build_secrets.cloned().unwrap_or_default();
    let mut rendered = preset.dockerfile(config).await;
    if secrets.is_empty() || rendered.plan_failure.is_some() {
        return rendered;
    }
    rendered.content = mount_build_secrets(&rendered.content, &secrets);
    let wanted: BTreeSet<&str> = secrets.iter().map(String::as_str).collect();
    rendered.served_secrets = mounted_secret_ids(&rendered.content)
        .into_iter()
        .filter(|id| wanted.contains(id.as_str()))
        .collect();
    rendered
}

/// Rewrite `content` so each name in `secrets` it declares with `ARG` is read
/// through a secret mount instead:
///
/// - the name is removed from its `ARG` line (the line goes when nothing is
///   left on it), so the value can no longer be passed as a build argument;
/// - every later `RUN` of the same stage mounts it as an environment
///   variable, the scope an `ARG` has;
/// - when a mount was added, the `# syntax=` directive is set to a frontend
///   that supports it, or added.
///
/// A declaration before the first `FROM` is only visible to `FROM` lines, so
/// it is removed without a mount. Heredoc bodies and continued lines are
/// copied as they are. Without a secret declared, `content` is returned
/// unchanged.
pub fn mount_build_secrets(content: &str, secrets: &[String]) -> String {
    let secrets: BTreeSet<&str> = secrets.iter().map(String::as_str).collect();
    if secrets.is_empty() {
        return content.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut active: Vec<String> = Vec::new();
    let mut seen_from = false;
    let mut continuing = false;
    let mut heredoc: Option<(String, bool)> = None;
    let mut mounted = false;

    for line in content.lines() {
        if let Some((terminator, strip_tabs)) = &heredoc {
            let body = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if body.trim_end_matches('\r') == terminator {
                heredoc = None;
            }
            lines.push(line.to_string());
            continue;
        }
        // Comment and empty lines are not instructions and never continue
        // one, even inside a continued instruction.
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            lines.push(line.to_string());
            continue;
        }
        if continuing {
            continuing = line.ends_with('\\');
            lines.push(line.to_string());
            continue;
        }
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        let keyword = trimmed
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        let mut output = line.to_string();
        match keyword.as_str() {
            "FROM" => {
                seen_from = true;
                active.clear();
            }
            "ARG" if !line.ends_with('\\') && !line.contains(['"', '\'']) => {
                let mut kept = Vec::new();
                for word in trimmed.split_whitespace().skip(1) {
                    let name = word.split('=').next().unwrap_or(word);
                    if secrets.contains(name) {
                        if seen_from && !active.iter().any(|known| known == name) {
                            active.push(name.to_string());
                        }
                    } else {
                        kept.push(word);
                    }
                }
                if kept.is_empty() {
                    continue;
                }
                output = format!("{indent}ARG {}", kept.join(" "));
            }
            "RUN" if !active.is_empty() => {
                let rest = &trimmed["RUN".len()..];
                let flags: String = active.iter().map(|name| mount_flag(name)).collect();
                output = format!("{indent}{}{flags}{rest}", &trimmed[.."RUN".len()]);
                mounted = true;
            }
            _ => {}
        }
        if matches!(keyword.as_str(), "RUN" | "COPY" | "ADD") {
            heredoc = shell_words(trimmed)
                .into_iter()
                .find_map(heredoc_terminator);
        }
        continuing = line.ends_with('\\');
        lines.push(output);
    }

    let mut rendered = lines.join("\n");
    if content.ends_with('\n') {
        rendered.push('\n');
    }
    if mounted {
        rendered = with_secret_mount_syntax(&rendered);
    }
    rendered
}

/// The ids of the secrets `content`'s `RUN` steps mount, sorted.
pub fn mounted_secret_ids(content: &str) -> Vec<String> {
    let mut ids = BTreeSet::new();
    for (index, _) in content.match_indices("--mount=") {
        let flag = content[index + "--mount=".len()..]
            .split_whitespace()
            .next()
            .unwrap_or_default();
        let options: Vec<&str> = flag.split(',').collect();
        if !options.contains(&"type=secret") {
            continue;
        }
        if let Some(id) = options.iter().find_map(|option| option.strip_prefix("id=")) {
            ids.insert(id.to_string());
        }
    }
    ids.into_iter().collect()
}

/// `line` split into shell words the way BuildKit splits it before it looks
/// for heredocs: on unquoted whitespace, with quotes and escapes kept in the
/// word. So `node -e 'a <<b'` has the word `'a <<b'`, which opens nothing.
pub(super) fn shell_words(line: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('"'), '\\') | (None, '\\') => escaped = true,
            (Some(_), _) => {}
            (None, '\'' | '"') => {
                quote = Some(character);
                start.get_or_insert(index);
            }
            (None, character) if character.is_whitespace() => {
                if let Some(begin) = start.take() {
                    words.push(&line[begin..index]);
                }
            }
            (None, _) => {
                start.get_or_insert(index);
            }
        }
        if escaped {
            start.get_or_insert(index);
        }
    }
    if let Some(begin) = start {
        words.push(&line[begin..]);
    }
    words
}

/// The terminator of a word that opens a heredoc (`<<EOF`, `<<-"EOF"`), and
/// whether its body's leading tabs are stripped.
pub(super) fn heredoc_terminator(word: &str) -> Option<(String, bool)> {
    let rest = word
        .trim_start_matches(|character: char| character.is_ascii_digit())
        .strip_prefix("<<")?;
    let (rest, strip_tabs) = match rest.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let terminator = rest.trim_matches(|character| character == '"' || character == '\'');
    (!terminator.is_empty()
        && terminator
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_'))
    .then(|| (terminator.to_string(), strip_tabs))
}

/// `content` with a `# syntax=` directive for a frontend that supports
/// secret mounts with `env=`: an older pinned one (`docker/dockerfile:1.4`)
/// is raised, a floating `docker/dockerfile:1` or a newer pin is kept, and
/// one is added at the top when there is none. Only the parser directives at
/// the top of the file are read (`# escape=` and `# check=` may come before
/// `# syntax=`); a `# syntax=` comment further down is not a directive.
fn with_secret_mount_syntax(content: &str) -> String {
    let directive = format!("# syntax={SECRET_MOUNT_SYNTAX}");
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let Some((key, value_start)) = parser_directive(line) else {
            break;
        };
        if key.eq_ignore_ascii_case("syntax") {
            if supports_env_mounts(line[value_start..].trim()) {
                return content.to_string();
            }
            let body = line.trim_end_matches(['\n', '\r']);
            let ending = &line[body.len()..];
            return format!(
                "{}{directive}{ending}{}",
                &content[..offset],
                &content[offset + line.len()..]
            );
        }
        offset += line.len();
    }
    format!("{directive}\n{content}")
}

/// Whether the `# syntax=` frontend `image` supports `--mount=type=secret`
/// with `env=` (`docker/dockerfile:1`, or a `1.x` pin from 1.10 on).
fn supports_env_mounts(image: &str) -> bool {
    image
        .strip_prefix("docker/dockerfile:1")
        .is_some_and(|version| {
            let minor = version.strip_prefix('.').map(|rest| {
                rest.split(|character: char| !character.is_ascii_digit())
                    .next()
                    .unwrap_or_default()
            });
            match minor {
                None => version.is_empty(),
                Some(minor) => minor.parse::<u32>().is_ok_and(|minor| minor >= 10),
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_secret_arg_becomes_a_mount_on_the_later_runs_of_its_stage() {
        let dockerfile = "FROM node:22 AS builder\nRUN npm ci\nARG VITE_URL\nARG DATABASE_URL\n\
                          COPY . .\nRUN npm run build \\\n    && echo done\n\
                          FROM nginx:alpine\nRUN echo runtime\n";
        let rendered = mount_build_secrets(dockerfile, &secrets(&["DATABASE_URL"]));
        assert_eq!(
            rendered,
            "# syntax=docker/dockerfile:1.14\nFROM node:22 AS builder\nRUN npm ci\nARG VITE_URL\n\
             COPY . .\nRUN --mount=type=secret,id=DATABASE_URL,env=DATABASE_URL,required=false \
             npm run build \\\n    && echo done\nFROM nginx:alpine\nRUN echo runtime\n"
        );
        assert_eq!(mounted_secret_ids(&rendered), vec!["DATABASE_URL"]);
    }

    #[test]
    fn several_secrets_on_one_arg_line_keep_the_public_names() {
        let rendered = mount_build_secrets(
            "FROM alpine\nARG PUBLIC_A TOKEN PUBLIC_B=x KEY=default\nRUN build\n",
            &secrets(&["TOKEN", "KEY"]),
        );
        assert!(
            rendered.contains("\nARG PUBLIC_A PUBLIC_B=x\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "RUN --mount=type=secret,id=TOKEN,env=TOKEN,required=false \
                 --mount=type=secret,id=KEY,env=KEY,required=false build"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn nothing_changes_without_a_declared_secret() {
        let dockerfile = "FROM alpine\nARG PUBLIC\nRUN build\n";
        assert_eq!(mount_build_secrets(dockerfile, &[]), dockerfile);
        assert_eq!(
            mount_build_secrets(dockerfile, &secrets(&["UNDECLARED"])),
            dockerfile
        );
    }

    #[test]
    fn a_global_secret_arg_is_dropped_without_a_mount() {
        let rendered =
            mount_build_secrets("ARG TOKEN\nFROM alpine\nRUN build\n", &secrets(&["TOKEN"]));
        assert_eq!(rendered, "FROM alpine\nRUN build\n");
    }

    #[test]
    fn heredoc_bodies_are_left_alone() {
        let dockerfile = "FROM alpine\nARG TOKEN\nCOPY <<EOF /notes.txt\nRUN not an instruction\nARG TOKEN\nEOF\nRUN build\n";
        let rendered = mount_build_secrets(dockerfile, &secrets(&["TOKEN"]));
        assert!(
            rendered.contains("\nRUN not an instruction\nARG TOKEN\nEOF\n"),
            "{rendered}"
        );
        assert!(rendered.contains("required=false build\n"), "{rendered}");
    }

    /// `<<` inside a quoted argument opens no heredoc, so the rest of the
    /// file is still read: the later `ARG` becomes a mount.
    #[test]
    fn a_quoted_shift_is_not_a_heredoc() {
        for run in [
            "RUN npm ci && node -e 'console.log( 1<<2 )'",
            "RUN node -e \"console.log(1<<2)\"",
            "RUN echo \\<<EOF",
        ] {
            let rendered = mount_build_secrets(
                &format!("FROM node:22\n{run}\nARG TOKEN\nRUN build\n"),
                &secrets(&["TOKEN"]),
            );
            assert!(
                rendered
                    .contains("RUN --mount=type=secret,id=TOKEN,env=TOKEN,required=false build"),
                "{run}: {rendered}"
            );
            assert!(!rendered.contains("ARG TOKEN"), "{run}: {rendered}");
        }
        assert_eq!(
            shell_words("RUN a 'b c' \"d e\" f\\ g <<EOF"),
            vec!["RUN", "a", "'b c'", "\"d e\"", "f\\ g", "<<EOF"]
        );
    }

    #[test]
    fn the_syntax_directive_is_raised_only_when_too_old() {
        let mount = |first: &str| {
            mount_build_secrets(
                &format!("{first}\nFROM alpine\nARG TOKEN\nRUN build\n"),
                &secrets(&["TOKEN"]),
            )
        };
        assert!(mount("# syntax=docker/dockerfile:1.4")
            .starts_with("# syntax=docker/dockerfile:1.14\nFROM alpine\n"));
        assert!(mount("# syntax=docker/dockerfile:1").starts_with("# syntax=docker/dockerfile:1\n"));
        assert!(mount("# syntax=docker/dockerfile:1.16")
            .starts_with("# syntax=docker/dockerfile:1.16\n"));
        assert!(mount("# escape=\\").starts_with("# syntax=docker/dockerfile:1.14\n# escape=\\\n"));
        // A pin after another directive is the one raised, not duplicated.
        let raised = mount("# check=skip=all\n# syntax=docker/dockerfile:1.4");
        assert!(
            raised.starts_with("# check=skip=all\n# syntax=docker/dockerfile:1.14\nFROM alpine\n"),
            "{raised}"
        );
        assert_eq!(raised.matches("# syntax=").count(), 1, "{raised}");
        // A `# syntax=` comment after the directives is not one.
        let late = mount("# a comment\n# syntax=docker/dockerfile:1.4");
        assert!(
            late.starts_with(
                "# syntax=docker/dockerfile:1.14\n# a comment\n# syntax=docker/dockerfile:1.4\n"
            ),
            "{late}"
        );
    }

    /// A comment ending in a backslash does not continue onto the next line.
    #[test]
    fn a_comment_does_not_continue_an_instruction() {
        let rendered = mount_build_secrets(
            "FROM alpine\nARG TOKEN\n# see C:\\\nRUN build\n",
            &secrets(&["TOKEN"]),
        );
        assert!(
            rendered.contains("RUN --mount=type=secret,id=TOKEN,env=TOKEN,required=false build"),
            "{rendered}"
        );
    }

    fn node_app() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        for (path, contents) in [
            (
                "package.json",
                r#"{"scripts":{"build":"node build.js","start":"node server.js"},"dependencies":{"next":"15.0.0","vite":"6.0.0"}}"#,
            ),
            ("package-lock.json", "{}"),
            ("build.js", ""),
            ("server.js", ""),
        ] {
            std::fs::write(dir.path().join(path), contents).expect("fixture file");
        }
        dir
    }

    /// The lines of each stage, split at `FROM`.
    fn stages(dockerfile: &str) -> Vec<Vec<&str>> {
        let mut stages: Vec<Vec<&str>> = Vec::new();
        for line in dockerfile.lines() {
            if line.trim_start().to_ascii_uppercase().starts_with("FROM ") {
                stages.push(Vec::new());
            }
            if let Some(stage) = stages.last_mut() {
                stage.push(line);
            }
        }
        stages
    }

    /// #2408: for the default preset, the presets delegating to autopack, and
    /// every hand-written template, a secret is never declared as an `ARG`
    /// (so it cannot be passed as a build argument), the build steps mount
    /// it, the final image's stage does not, and public variables stay
    /// `ARG`s.
    #[tokio::test]
    async fn every_generated_dockerfile_mounts_secrets_instead_of_declaring_them() {
        let public = vec!["VITE_API_URL".to_string()];
        let secret = vec!["DATABASE_URL".to_string()];
        let mount = "--mount=type=secret,id=DATABASE_URL,env=DATABASE_URL";
        for slug in [
            "autopack",
            "nixpacks",
            "nextjs",
            "vite",
            "react-app",
            "rsbuild",
            "docusaurus",
            "custom",
        ] {
            let dir = node_app();
            let preset = crate::get_preset_by_slug(slug).expect("a catalog preset");
            let mut config = DockerfileConfig::new(dir.path(), dir.path(), "app")
                .with_buildkit(true)
                .with_build_vars(&public)
                .with_build_secrets(&secret);
            if slug == "custom" {
                config = config
                    .with_install_command("npm ci")
                    .with_build_command("npm run build");
            }
            let rendered = generate_dockerfile(preset.as_ref(), config).await;
            let content = &rendered.content;
            assert!(rendered.plan_failure.is_none(), "{slug}: {content}");
            assert_eq!(rendered.served_secrets, secret, "{slug}: {content}");
            assert!(
                !content.lines().any(|line| {
                    let line = line.trim_start();
                    line.starts_with("ARG ") && line.contains("DATABASE_URL")
                }),
                "{slug} declares the secret: {content}"
            );
            assert!(
                !content.contains("$DATABASE_URL") && !content.contains("${DATABASE_URL}"),
                "{slug} copies the secret: {content}"
            );
            assert!(content.contains("ARG VITE_API_URL"), "{slug}: {content}");
            // The step that runs the build command mounts the secret.
            let build_step = content
                .lines()
                .find(|line| line.trim_start().starts_with("RUN ") && line.contains(mount))
                .unwrap_or_else(|| panic!("{slug}: no build step mounts the secret: {content}"));
            assert!(build_step.contains("required=false"), "{slug}");
            // In a multi-stage build the final image's stage never sees it.
            // A single-stage build mounts it on its build steps, which keep
            // nothing of it in a layer.
            let mut stages = stages(content);
            let last = stages.pop().expect("a stage");
            assert!(
                stages.is_empty() || !last.iter().any(|line| line.contains(mount)),
                "{slug}: the final stage mounts the secret: {content}"
            );
            assert!(
                !content
                    .lines()
                    .any(|line| line.trim_start().starts_with("ENV ")
                        && line.contains("DATABASE_URL")),
                "{slug} stores the secret in the image: {content}"
            );
            assert!(
                mounted_secret_ids(content).contains(&"DATABASE_URL".to_string()),
                "{slug}"
            );
        }
    }

    /// A Vite install command with a quoted `<<` still has every secret
    /// mounted on its build steps (#2408 review).
    #[tokio::test]
    async fn a_quoted_shift_in_an_install_command_keeps_the_mounts() {
        let dir = node_app();
        let preset = crate::get_preset_by_slug("vite").expect("a catalog preset");
        let secret = vec!["DATABASE_URL".to_string()];
        let rendered = generate_dockerfile(
            preset.as_ref(),
            DockerfileConfig::new(dir.path(), dir.path(), "app")
                .with_buildkit(true)
                .with_install_command("npm ci && node -e 'console.log( 1<<2 )'")
                .with_build_secrets(&secret),
        )
        .await;
        assert_eq!(rendered.served_secrets, secret, "{}", rendered.content);
        assert!(
            rendered.content.lines().any(|line| line.starts_with("RUN ")
                && line.contains("--mount=type=secret,id=DATABASE_URL")
                && line.contains("build")),
            "{}",
            rendered.content
        );
    }

    /// Without secrets, generation is exactly what the preset renders.
    #[tokio::test]
    async fn without_secrets_the_dockerfile_is_unchanged() {
        let public = vec!["VITE_API_URL".to_string()];
        for slug in ["autopack", "nextjs", "vite"] {
            let dir = node_app();
            let preset = crate::get_preset_by_slug(slug).expect("a catalog preset");
            let config = || {
                DockerfileConfig::new(dir.path(), dir.path(), "app")
                    .with_buildkit(true)
                    .with_build_vars(&public)
            };
            let plain = preset.dockerfile(config()).await;
            let generated = generate_dockerfile(preset.as_ref(), config()).await;
            assert_eq!(generated.content, plain.content, "{slug}");
            assert!(generated.served_secrets.is_empty(), "{slug}");
        }
    }

    #[test]
    fn mounted_secret_ids_ignore_cache_mounts() {
        let dockerfile = "RUN --mount=type=cache,id=npm,target=/root/.npm \
                          --mount=type=secret,id=NPM_TOKEN,env=NPM_TOKEN npm ci\n";
        assert_eq!(mounted_secret_ids(dockerfile), vec!["NPM_TOKEN"]);
        assert!(mounted_secret_ids("RUN build\n").is_empty());
    }
}
