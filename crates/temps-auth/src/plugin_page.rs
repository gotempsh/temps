// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The credential a plugin's page uses in place of the session cookie.
//!
//! A plugin's page is code its author wrote. The console shows it in a frame
//! that has an origin of its own, so its scripts cannot touch the console or
//! send a request that carries the session cookie: whatever a plugin was or
//! was not allowed, its page cannot act as the person who opened it anywhere
//! but in the plugin itself.
//!
//! A page without the cookie still has to load its assets and call its own
//! routes as that person. The console therefore opens it below a ticket:
//!
//! ```text
//! /api/x/{plugin}/~{ticket}/ui/
//! ```
//!
//! Every relative address in the page stays below the ticket, so the page
//! needs no code for it. The ticket is sealed with the key that seals the
//! session cookie and names the plugin, the session and an expiry. It
//! authenticates a request only on a path below that plugin, only while the
//! session it names is still valid, and it is not the session token: a page
//! cannot turn it into the cookie.

use chrono::{DateTime, Utc};
use temps_core::CookieCrypto;

/// How long a ticket is accepted. The console issues a fresh one each time
/// a plugin's page is opened.
const TICKET_LIFETIME_HOURS: i64 = 12;

const TICKET_VERSION: &str = "page1";

/// Marks a request the middleware authenticated with a ticket alone, and
/// names the plugin the ticket is for. The plugin proxy answers such a
/// request across origins; nothing else may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPageTicket {
    pub plugin: String,
}

/// Why a ticket could not be issued.
#[derive(Debug, thiserror::Error)]
pub enum PluginPageError {
    #[error("The ticket for the page of plugin '{plugin}' could not be sealed: {reason}")]
    Seal { plugin: String, reason: String },
}

/// The address the console frames the page of `plugin` at, for the session
/// `session_id`.
pub fn page_path(
    crypto: &CookieCrypto,
    plugin: &str,
    session_id: i32,
    now: DateTime<Utc>,
) -> Result<String, PluginPageError> {
    let expires = (now + chrono::Duration::hours(TICKET_LIFETIME_HOURS)).timestamp();
    let ticket = crypto
        .encrypt(&format!("{TICKET_VERSION}:{plugin}:{session_id}:{expires}"))
        .map_err(|error| PluginPageError::Seal {
            plugin: plugin.to_string(),
            reason: error.to_string(),
        })?;
    Ok(format!("/api/x/{plugin}/~{ticket}/ui/"))
}

/// The plugin and the ticket a request path is below, when it is below one:
/// `/x/{plugin}/~{ticket}` and then nothing or a `/`, with or without the
/// `/api` prefix.
///
/// A path with a dot-segment or a backslash names no ticket. The plugin
/// proxy resolves those itself, and a credential must never be honoured for
/// a path that some later parser could read as another one.
pub fn ticket_in_path(path: &str) -> Option<(&str, &str)> {
    let lowered = path.to_ascii_lowercase();
    if path.contains('\\')
        || lowered.contains("%5c")
        || lowered.contains("%2e")
        || path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
    {
        return None;
    }
    let rest = path.strip_prefix("/api").unwrap_or(path);
    let mut segments = rest.strip_prefix("/x/")?.splitn(3, '/');
    let plugin = segments.next().filter(|plugin| !plugin.is_empty())?;
    // `/x/plugins/...` is the management API, never a plugin's own routes.
    if plugin == "plugins" {
        return None;
    }
    let ticket = segments.next()?.strip_prefix('~')?;
    (!ticket.is_empty()).then_some((plugin, ticket))
}

/// What a plugin is asked for by a request that came below a ticket: the
/// path as the plugin's own router sees it (`/~{ticket}/ui/`), without the
/// ticket segment. `None` when the path is not below a ticket.
///
/// The plugin proxy takes the segment out whoever the caller is, before it
/// decides or logs anything, so a ticket reaches neither the plugin nor a
/// log line. A first segment that starts with `~` is therefore not a route
/// a plugin can serve.
pub fn path_below_ticket(plugin_path: &str) -> Option<&str> {
    let after = plugin_path.strip_prefix("/~")?;
    Some(match after.find('/') {
        Some(slash) => &after[slash..],
        None => "/",
    })
}

/// The session a ticket presented for `plugin` names, when the ticket was
/// sealed by this instance for that plugin and has not expired.
pub(crate) fn session_of_ticket(
    crypto: &CookieCrypto,
    plugin: &str,
    ticket: &str,
    now: DateTime<Utc>,
) -> Option<i32> {
    let opened = crypto.decrypt(ticket).ok()?;
    let mut fields = opened.split(':');
    if fields.next()? != TICKET_VERSION || fields.next()? != plugin {
        return None;
    }
    let session_id = fields.next()?.parse::<i32>().ok()?;
    let expires = fields.next()?.parse::<i64>().ok()?;
    (fields.next().is_none() && now.timestamp() < expires).then_some(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crypto() -> CookieCrypto {
        CookieCrypto::from_bytes(&[7u8; 32])
    }

    fn ticket_of(path: &str) -> (&str, &str) {
        ticket_in_path(path).expect("the page path is below a ticket")
    }

    #[test]
    fn a_page_path_is_below_a_ticket_for_that_plugin_and_session() {
        let crypto = crypto();
        let now = Utc::now();
        let path = page_path(&crypto, "reports", 41, now).expect("a page path");
        assert!(path.starts_with("/api/x/reports/~"), "{path}");
        assert!(path.ends_with("/ui/"), "{path}");
        // The ticket is one path segment, and is not written to a log.
        let (plugin, ticket) = ticket_of(&path);
        assert_eq!(plugin, "reports");
        assert!(!ticket.contains('/'), "{ticket}");
        assert_eq!(
            temps_core::plugin_page::path_for_log(&path),
            "/api/x/reports/~ticket/ui/"
        );

        assert_eq!(session_of_ticket(&crypto, "reports", ticket, now), Some(41));
    }

    #[test]
    fn a_ticket_is_refused_for_another_plugin_after_it_expires_or_from_another_instance() {
        let crypto = crypto();
        let now = Utc::now();
        let path = page_path(&crypto, "reports", 41, now).expect("a page path");
        let (_, ticket) = ticket_of(&path);

        assert_eq!(session_of_ticket(&crypto, "audit", ticket, now), None);
        let later =
            now + chrono::Duration::hours(TICKET_LIFETIME_HOURS) + chrono::Duration::seconds(1);
        assert_eq!(session_of_ticket(&crypto, "reports", ticket, later), None);
        let other = CookieCrypto::from_bytes(&[9u8; 32]);
        assert_eq!(session_of_ticket(&other, "reports", ticket, now), None);
        assert_eq!(
            session_of_ticket(&crypto, "reports", "not-a-ticket", now),
            None
        );
        // The session cookie's own value is not a ticket.
        let cookie = crypto.encrypt("a-session-token").expect("sealed");
        assert_eq!(session_of_ticket(&crypto, "reports", &cookie, now), None);
    }

    #[test]
    fn only_a_path_below_a_plugin_names_a_ticket() {
        for (path, expected) in [
            ("/api/x/reports/~abc/ui/", Some(("reports", "abc"))),
            ("/x/reports/~abc", Some(("reports", "abc"))),
            ("/x/reports/~abc/api/items", Some(("reports", "abc"))),
            // Not below a plugin, or no ticket there.
            ("/api/x/reports/ui/~abc", None),
            ("/api/x/reports/ui/", None),
            ("/api/x/reports/~", None),
            ("/api/projects/x/reports/~abc", None),
            ("/api/x//~abc", None),
            // The management API is not a plugin.
            ("/api/x/plugins/~abc/grants", None),
            // A path another parser could read differently names no ticket.
            ("/api/x/reports/~abc/../../projects", None),
            ("/api/x/reports/~abc/%2e%2e/projects", None),
            ("/api/x/reports/~abc/..%5cprojects", None),
            ("/api/x/reports/~abc\\ui", None),
        ] {
            assert_eq!(ticket_in_path(path), expected, "{path}");
        }
    }

    #[test]
    fn the_ticket_segment_is_taken_out_of_what_the_plugin_is_asked_for() {
        for (path, expected) in [
            ("/~abc/ui/assets/app.js", Some("/ui/assets/app.js")),
            ("/~abc/", Some("/")),
            ("/~abc", Some("/")),
            ("/~abc/ui/?tab=1", Some("/ui/?tab=1")),
            ("/ui/", None),
            ("/ui/~abc", None),
            ("/", None),
        ] {
            assert_eq!(path_below_ticket(path), expected, "{path}");
        }
    }
}
