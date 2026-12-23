// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The address of a plugin's page, as far as every crate that sees request
//! paths needs to know it.
//!
//! The console frames a plugin's page at `/api/x/{plugin}/~{ticket}/...`,
//! and the ticket is a credential: it stands in for the session that opened
//! the page, below that plugin. Whatever writes a request path to a log or
//! stores it must leave the ticket out.

use std::borrow::Cow;

/// What a log line shows in place of a ticket.
const TICKET_IN_LOG: &str = "~ticket";

/// A request path as it may be written to a log or stored: the same path,
/// with the ticket of a plugin's page replaced.
///
/// The segment right after `/x/{plugin}/` is replaced when it starts with
/// `~`, with or without the `/api` prefix, and whether or not it is a valid
/// ticket: a log line is not where that is decided. A path without one is
/// returned as it came, without copying it.
pub fn path_for_log(path: &str) -> Cow<'_, str> {
    let rest = path.strip_prefix("/api").unwrap_or(path);
    let Some(below) = rest.strip_prefix("/x/") else {
        return Cow::Borrowed(path);
    };
    let Some((plugin, after)) = below.split_once('/') else {
        return Cow::Borrowed(path);
    };
    if !after.starts_with('~') {
        return Cow::Borrowed(path);
    }
    let tail = after.find('/').map_or("", |slash| &after[slash..]);
    let prefix = &path[..path.len() - below.len()];
    Cow::Owned(format!("{prefix}{plugin}/{TICKET_IN_LOG}{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_never_reaches_a_log_line() {
        for (path, logged) in [
            ("/api/x/reports/~SECRET/ui/", "/api/x/reports/~ticket/ui/"),
            (
                "/x/reports/~SECRET/api/items",
                "/x/reports/~ticket/api/items",
            ),
            ("/api/x/reports/~SECRET", "/api/x/reports/~ticket"),
            // Not a valid ticket path, and still not written out.
            (
                "/api/x/reports/~SECRET/../../projects",
                "/api/x/reports/~ticket/../../projects",
            ),
            ("/api/x/plugins/~SECRET/ui/", "/api/x/plugins/~ticket/ui/"),
        ] {
            let shown = path_for_log(path);
            assert_eq!(shown, logged, "{path}");
            assert!(!shown.contains("SECRET"), "{path}");
        }
    }

    #[test]
    fn any_other_path_is_logged_as_it_came_without_a_copy() {
        for path in [
            "/",
            "/api/projects",
            "/api/x/reports/ui/",
            "/api/x/reports",
            "/api/x/reports/ui/~not-a-ticket",
            "/api/projects/x/reports/~abc",
            "/assets/x/~abc.js",
        ] {
            assert!(
                matches!(path_for_log(path), Cow::Borrowed(same) if same == path),
                "{path}"
            );
        }
    }
}
