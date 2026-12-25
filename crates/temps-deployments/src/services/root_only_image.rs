// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "The image has to start as root": many official images (nginx, Redis,
//! PostgreSQL, Apache) start as root, hand their files to another user and
//! switch to it. Project containers run without Linux capabilities, so the
//! kernel refuses with "Operation not permitted" and the container exits.
//! To someone deploying their first image that looks like a broken app.
//!
//! The deploy job recognises it in the container's output
//! ([`needs_root_to_start`]) and says so with a Temps-written annotation
//! right after the fixed failure prefix ([`annotate`]). The classifier reads
//! only that annotation ([`is_annotated`]), never the container output, as
//! with [`super::entrypoint_capability`].

use super::entrypoint_capability::FAILURE_PREFIXES;

const MARKER: &str = "[image_needs_root]";

/// The refusal is what ended the container, so it is among its last words.
const LAST_LINES: usize = 10;

/// What a program that hands over to another user was refused. All of them
/// need a capability only root with the default set has.
const REFUSED: [&str; 8] = [
    "chown",
    "chmod",
    "setuid",
    "setgid",
    "setresuid",
    "setresgid",
    "setgroups",
    "failed switching to",
];

/// The deployment log line that explains the failure.
pub const LOG_LINE: &str = "The image starts as root to change file ownership or switch user, \
     which project containers may not do. Use a variant that runs without root (for example \
     nginxinc/nginx-unprivileged instead of nginx), or set the ownership and a USER in the image.";

/// Whether the container stopped because it was refused changing file
/// ownership or switching user.
pub fn needs_root_to_start(logs: &str) -> bool {
    logs.lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(LAST_LINES)
        .map(str::to_ascii_lowercase)
        .any(|line| {
            line.contains("operation not permitted")
                && REFUSED.iter().any(|refused| line.contains(refused))
        })
}

/// Put the annotation right after the fixed failure prefix, ahead of any text
/// Docker or the image supplied. Any other message is returned unchanged.
pub fn annotate(message: String) -> String {
    match FAILURE_PREFIXES
        .iter()
        .find(|prefix| message.starts_with(*prefix))
    {
        Some(prefix) => format!("{prefix} {MARKER}{}", &message[prefix.len()..]),
        None => message,
    }
}

/// Whether a lower-cased failure body (what the classifier holds) carries the
/// annotation directly after a known prefix.
pub fn is_annotated(lower_body: &str) -> bool {
    FAILURE_PREFIXES.iter().any(|prefix| {
        lower_body
            .strip_prefix(prefix.to_lowercase().as_str())
            .and_then(|rest| rest.strip_prefix(' '))
            .is_some_and(|rest| rest.starts_with(MARKER))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refusal_is_recognised_in_what_common_images_print() {
        for logs in [
            "Configuration complete; ready for start up\nnginx: [emerg] chown(\"/var/cache/nginx/client_temp\", 101) failed (1: Operation not permitted)\n",
            "setpriv: setresuid failed: Operation not permitted",
            "su-exec: setgroups: Operation not permitted",
            "chmod: /run/postgresql: Operation not permitted\nerror: failed switching to 'postgres': operation not permitted\n\n",
            "[unixd:alert] (1)Operation not permitted: AH02156: setgid: unable to set group id to Group 82\n[core:notice] Command line: 'httpd -D FOREGROUND'",
        ] {
            assert!(needs_root_to_start(logs), "{logs}");
        }
    }

    #[test]
    fn other_failures_are_not_taken_for_it() {
        for logs in [
            "",
            "Error: Cannot find module '/app/server.js'",
            // Refused for another reason.
            "open /data/db: permission denied",
            "sh: /app/server: Operation not permitted",
            // Mentioned, not refused.
            "chown: done",
        ] {
            assert!(!needs_root_to_start(logs), "{logs}");
        }
        // It went on for long after the refusal: something else ended it.
        let later = format!(
            "chown: /data: Operation not permitted\n{}",
            "listening\n".repeat(LAST_LINES)
        );
        assert!(!needs_root_to_start(&later));
    }

    #[test]
    fn the_annotation_follows_a_known_prefix_only() {
        let message = annotate("Container exited during startup (exit code 1) after 2s".into());
        assert_eq!(
            message,
            "Container exited during startup [image_needs_root] (exit code 1) after 2s"
        );
        assert!(is_annotated(&message.to_lowercase()));
        assert_eq!(annotate("Image pull failed".into()), "Image pull failed");
        // The image printing the marker into Docker's error text.
        assert!(!is_annotated(
            "container exited during startup (exit code 1: [image_needs_root]) after 2s"
        ));
    }
}
