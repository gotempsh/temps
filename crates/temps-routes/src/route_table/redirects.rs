// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Redirects of project custom domains: where a target leads, and the loops
//! they can form.
//!
//! The API refuses a redirect that leads back to its own domain, but rows
//! saved before that check covered wildcards, or saved without a status code
//! (inactive until such a redirect started answering 301), can still form a
//! loop: `*.alpha.example.com` → `bridge.example.net` →
//! `shop.alpha.example.com` sends every visitor round in circles. When the
//! route table loads, the redirect of each domain on such a loop is dropped
//! with a warning, and the domain serves its environment, as it did while
//! the redirect was inactive.
//!
//! Runs once per reload over the routes that redirect, at most
//! [`MAX_HOPS`] lookups each; requests never pay for it.

use std::collections::HashMap;

use tracing::warn;

use super::RouteInfo;

/// An absolute redirect target as a browser reads it: `url` decodes and
/// lower-cases the host (`https://%77WW.example.com` is `www.example.com`) and
/// drops the scheme's own port. `None` for a target on any other port, which
/// is another address even on the same host, and for one that is no URL.
pub(super) fn redirect_target(target: &str) -> Option<url::Url> {
    url::Url::parse(target)
        .ok()
        .filter(|url| url.port().is_none())
}

/// The host a redirect target leads to, read like [`redirect_target`].
fn redirect_target_host(target: &str) -> Option<String> {
    let url = redirect_target(target)?;
    Some(url.host_str()?.trim_end_matches('.').to_ascii_lowercase())
}

pub(super) fn same_host(name: &str, host: &str) -> bool {
    name.trim_end_matches('.').eq_ignore_ascii_case(host)
}

/// Longest chain followed from one redirect. The API refuses chains longer
/// than 10, so a stored chain this long without a loop back is no loop of
/// this route's.
const MAX_HOPS: usize = 16;

/// Drop the redirect of every route in `routes` whose redirects lead back to
/// it. `served_elsewhere` names the hosts another kind of route answers, where
/// a chain ends: a loop is only cut when it is certain.
pub(super) fn drop_redirect_loops(
    routes: &mut HashMap<String, RouteInfo>,
    served_elsewhere: impl Fn(&str) -> bool,
) {
    let looping: Vec<String> = routes
        .iter()
        .filter(|(_, route)| route.redirect_to.is_some())
        .filter(|(key, _)| comes_back(routes, key, &served_elsewhere))
        .map(|(key, _)| key.clone())
        .collect();
    for key in looping {
        if let Some(route) = routes.get_mut(&key) {
            warn!(
                domain = %key,
                redirect_to = route.redirect_to.as_deref().unwrap_or_default(),
                "Ignoring the redirect of custom domain '{key}': its redirects lead back to it; change one of them to end the loop"
            );
            route.redirect_to = None;
        }
    }
}

/// Whether following the redirect of the route stored under `key`, the way
/// requests follow it, comes back to that route.
fn comes_back(
    routes: &HashMap<String, RouteInfo>,
    key: &str,
    served_elsewhere: &impl Fn(&str) -> bool,
) -> bool {
    let Some(mut host) = routes
        .get(key)
        .and_then(|route| route.redirect_to.as_deref())
        .and_then(redirect_target_host)
    else {
        return false;
    };
    for _ in 0..MAX_HOPS {
        if served_elsewhere(&host) {
            return false;
        }
        let Some((found, route)) = route_for(routes, &host) else {
            return false;
        };
        let Some((target, _)) = route.redirect_for(&host) else {
            return false;
        };
        if found == key {
            return true;
        }
        let Some(next) = redirect_target_host(target) else {
            return false;
        };
        host = next;
    }
    false
}

/// The route a request for `host` takes and the key it is stored under: its
/// own, else the wildcard one label up (`*.example.com` covers
/// `api.example.com`, not `a.api.example.com`).
fn route_for<'a>(
    routes: &'a HashMap<String, RouteInfo>,
    host: &str,
) -> Option<(&'a str, &'a RouteInfo)> {
    if let Some((key, route)) = routes.get_key_value(host) {
        return Some((key.as_str(), route));
    }
    let (_, parent) = host.split_once('.')?;
    if parent.is_empty() {
        return None;
    }
    routes
        .get_key_value(format!("*.{parent}").as_str())
        .map(|(key, route)| (key.as_str(), route))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    use super::drop_redirect_loops;
    use crate::route_table::{BackendEntry, BackendType, RouteInfo};

    fn route(redirect_to: Option<&str>) -> RouteInfo {
        RouteInfo {
            backend: BackendType::Upstream {
                backends: vec![BackendEntry {
                    compose_service: None,
                    direct: None,
                    pinned: None,
                    address: "127.0.0.1:3000".to_string(),
                    container_id: None,
                    container_name: None,
                    node_id: None,
                    state: Default::default(),
                    tier: 0,
                    capacity: None,
                    check_health: false,
                }],
                round_robin_counter: Arc::new(AtomicUsize::new(0)),
            },
            redirect_to: redirect_to.map(str::to_string),
            status_code: None,
            project: None,
            environment: None,
            deployment: None,
            cert_eligible: false,
        }
    }

    fn table(rows: &[(&str, Option<&str>)]) -> HashMap<String, RouteInfo> {
        rows.iter()
            .map(|(host, target)| (host.to_string(), route(*target)))
            .collect()
    }

    fn redirects(routes: &HashMap<String, RouteInfo>) -> Vec<(String, String)> {
        let mut left: Vec<_> = routes
            .iter()
            .filter_map(|(host, route)| Some((host.clone(), route.redirect_to.clone()?)))
            .collect();
        left.sort();
        left
    }

    #[test]
    fn a_loop_through_a_wildcard_is_dropped() {
        let mut routes = table(&[
            ("*.alpha.example.com", Some("https://bridge.example.net")),
            (
                "bridge.example.net",
                Some("https://shop.alpha.example.com/"),
            ),
            ("old.example.org", Some("https://new.example.org")),
        ]);
        drop_redirect_loops(&mut routes, |_| false);
        assert_eq!(
            redirects(&routes),
            vec![(
                "old.example.org".to_string(),
                "https://new.example.org".to_string()
            )]
        );
    }

    #[test]
    fn loops_between_names_are_dropped_and_chains_into_them_kept() {
        let mut routes = table(&[
            ("a.example.com", Some("https://B.example.com")),
            ("b.example.com", Some("https://c.example.com")),
            ("c.example.com", Some("https://%61.example.com/path")),
            ("entry.example.com", Some("https://a.example.com")),
        ]);
        drop_redirect_loops(&mut routes, |_| false);
        assert_eq!(
            redirects(&routes),
            vec![(
                "entry.example.com".to_string(),
                "https://a.example.com".to_string()
            )]
        );
    }

    #[test]
    fn chains_that_end_are_kept() {
        let rows = [
            // Its target is under it, and is served rather than redirected.
            ("*.example.com", Some("https://www.example.com")),
            ("old.example.net", Some("https://new.example.net")),
            ("new.example.net", None),
            // Another port is another address.
            ("a.example.org", Some("https://b.example.org:8443")),
            ("b.example.org", Some("https://a.example.org")),
            // A wildcard covers one label only: `x.y.example.io` is no
            // name of `*.example.io`.
            ("*.example.io", Some("https://a.example.io")),
            ("a.example.io", Some("https://x.y.example.io")),
        ];
        let mut routes = table(&rows);
        let before = redirects(&routes);
        drop_redirect_loops(&mut routes, |_| false);
        assert_eq!(redirects(&routes), before);
    }

    #[test]
    fn a_host_another_route_serves_ends_the_chain() {
        let mut routes = table(&[
            ("a.example.com", Some("https://b.example.com")),
            ("b.example.com", Some("https://a.example.com")),
        ]);
        let before = redirects(&routes);
        drop_redirect_loops(&mut routes, |host| host == "b.example.com");
        assert_eq!(redirects(&routes), before);
    }
}
