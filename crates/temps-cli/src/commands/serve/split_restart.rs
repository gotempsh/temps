// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the console says about restarting itself in the split topology
//! (ADR-017), before the operator clicks: whether requests wait for the new
//! version or fail meanwhile, and how to make them wait.

/// Where the units that keep the console's ports open are documented.
pub(super) const SOCKET_ACTIVATION_DOCS_URL: &str =
    "https://temps.sh/docs/upgrade#keep-the-console-ports-open";

/// The update caveat of a `--role=console` process whose console listens on
/// `addresses`.
pub(super) fn caveat(addresses: &[&str]) -> String {
    caveat_for(
        addresses,
        &crate::inherited_sockets::not_inherited(addresses),
    )
}

/// `closing` are those of the console's `addresses` that close while it
/// restarts.
fn caveat_for(addresses: &[&str], closing: &[&str]) -> String {
    let requests = if closing.is_empty() {
        "The service manager holds its listening sockets, so requests that arrive while it \
         restarts wait and are answered by the new version."
            .to_string()
    } else {
        let (are, there) = match closing {
            [address] => (format!("{address} is"), "it"),
            addresses => (format!("{} are", addresses.join(", ")), "them"),
        };
        let fail = if closing.len() < addresses.len() {
            format!(
                "requests to {there} fail for a few seconds. Requests to its other addresses wait \
                 and are answered by the new version. To make all of them wait"
            )
        } else {
            "requests to the console and its API, analytics and error ingest, webhooks and status \
             pages fail for a few seconds. To make them wait for the new version instead"
                .to_string()
        };
        format!(
            "{are} closed while it restarts, so {fail}, let systemd hold the listening sockets: \
             {SOCKET_ACTIVATION_DOCS_URL}"
        )
    };
    format!(
        "This process runs the console only (ADR-017 split topology). {requests} The separate \
         `temps proxy` service keeps serving traffic on the binary it started with — restart it \
         too once the console is back to finish the upgrade."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: [&str; 2] = ["127.0.0.1:8081", "127.0.0.1:8082"];

    #[test]
    fn inherited_sockets_promise_that_requests_wait() {
        let caveat = caveat_for(&BOTH, &[]);
        assert!(caveat.contains("wait and are answered"), "{caveat}");
        assert!(!caveat.contains("fail"), "{caveat}");
        assert!(!caveat.contains("https://"), "nothing to set up: {caveat}");
        assert!(caveat.contains("temps proxy"), "{caveat}");
    }

    #[test]
    fn a_listener_that_closes_is_named_with_the_setup_that_keeps_it_open() {
        let caveat = caveat_for(&BOTH, &BOTH);
        assert!(
            caveat.contains("127.0.0.1:8081, 127.0.0.1:8082 are closed"),
            "{caveat}"
        );
        assert!(caveat.contains("fail for a few seconds"), "{caveat}");
        assert!(caveat.contains(SOCKET_ACTIVATION_DOCS_URL), "{caveat}");
        assert!(caveat.contains("temps proxy"), "{caveat}");
        assert!(caveat.contains("webhooks"), "{caveat}");
    }

    #[test]
    fn a_listener_that_stays_open_is_not_said_to_fail() {
        let caveat = caveat_for(&BOTH, &["127.0.0.1:8082"]);
        assert!(
            caveat.contains(
                "127.0.0.1:8082 is closed while it restarts, so requests to it fail for a few \
                 seconds. Requests to its other addresses wait"
            ),
            "{caveat}"
        );
        // What the closed address serves is not known here.
        assert!(!caveat.contains("webhooks"), "{caveat}");
        assert!(caveat.contains(SOCKET_ACTIVATION_DOCS_URL), "{caveat}");
    }

    /// The link is only useful while the page has that section.
    #[test]
    fn the_linked_documentation_section_exists() {
        let page = include_str!("../../../../../docs/upgrade/page.mdx");
        let (_, anchor) = SOCKET_ACTIVATION_DOCS_URL
            .split_once('#')
            .expect("a link to a section");
        let id = format!("id: '{anchor}'");
        let heading = page
            .lines()
            .any(|line| line.starts_with('#') && line.contains(&id));
        assert!(heading, "docs/upgrade/page.mdx lost the linked section");
    }
}
