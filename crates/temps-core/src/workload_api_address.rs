// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The address a deployed container is given to call Temps, and whether it
//! can work at all.
//!
//! Every deployment receives `TEMPS_API_URL`: the instance's external URL
//! with `/api`. Its telemetry (`OTEL_EXPORTER_OTLP_ENDPOINT`) and its error
//! reports go to the same address unless a public ingress URL is set, which
//! they use instead (`ConfigService::workload_reporting_base_url`). An external URL that was never set, or is a name
//! for "this machine", would point every container back at itself, so the
//! configuration service hands containers the internal URL instead
//! (`ConfigService::workload_api_base_url`) and classifies that.
//!
//! This module answers the part that needs no network: is the address one a
//! container could ever reach. Whether the path is open right now is probed
//! from inside a container's network by the monitor that uses it.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The console page the instance's external URL is set on.
pub const WORKLOAD_API_ADDRESS_SETUP_PATH: &str = "/settings";

/// Why the address cannot work from inside a container, whatever the network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadApiAddressProblem {
    /// No external URL is set, so containers are given the local default.
    NotConfigured,
    /// The external URL names the machine it is opened on (`localhost`,
    /// `127.0.0.1`, a name under `localho.st`): inside a container that is
    /// the container.
    PointsAtItself,
    /// The external URL is not an `http` or `https` URL with a host.
    Invalid,
}

/// Where a container is told to call Temps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadApiAddress {
    /// The value of `TEMPS_API_URL`, with any user name, password, query
    /// string and fragment in it left out: this is shown to everyone who can
    /// read deployments, and written to deploy logs and alarms.
    pub api_url: String,
    /// Host and port a container connects to; `None` when the URL is invalid.
    pub endpoint: Option<(String, u16)>,
    pub problem: Option<WorkloadApiAddressProblem>,
}

impl WorkloadApiAddress {
    /// From the instance's base URL (the external URL, or the default when
    /// none is set) and whether an operator set it.
    pub fn from_base_url(base_url: &str, configured: bool) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let api_url = format!("{}/api", without_secrets(base));
        let endpoint = url::Url::parse(base).ok().and_then(|url| {
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            let host = url.host_str()?.trim_matches(['[', ']']).to_string();
            let port = url.port_or_known_default()?;
            Some((host, port))
        });
        let problem = match &endpoint {
            None => Some(WorkloadApiAddressProblem::Invalid),
            Some(_) if !configured => Some(WorkloadApiAddressProblem::NotConfigured),
            Some((host, _)) if names_this_machine(host) => {
                Some(WorkloadApiAddressProblem::PointsAtItself)
            }
            Some(_) => None,
        };
        Self {
            api_url,
            endpoint,
            problem,
        }
    }

    /// One sentence saying why containers cannot use the address, for a
    /// deploy log, an alert and the console. `None` when nothing is wrong
    /// with the address itself.
    pub fn problem_reason(&self) -> Option<String> {
        let api_url = &self.api_url;
        match self.problem.as_ref()? {
            WorkloadApiAddressProblem::NotConfigured => Some(format!(
                "No external URL is set for this Temps instance, so containers are given \
                 TEMPS_API_URL={api_url}, which points at the container itself. Calls to the \
                 Temps API, telemetry and error reports from deployed apps go nowhere."
            )),
            WorkloadApiAddressProblem::PointsAtItself => Some(format!(
                "Containers are given TEMPS_API_URL={api_url}. Inside a container that name is \
                 the container itself, not this Temps instance, so calls to the Temps API, \
                 telemetry and error reports from deployed apps go nowhere."
            )),
            WorkloadApiAddressProblem::Invalid => Some(format!(
                "Containers are given TEMPS_API_URL={api_url}, which is not an http or https \
                 address with a host name."
            )),
        }
    }

    /// What to do about [`Self::problem_reason`].
    pub fn problem_fix(&self) -> Option<&'static str> {
        self.problem.as_ref().map(|_| {
            "Set the external URL under Settings to an address containers can reach (this \
             machine's domain or LAN address, not localhost), then redeploy the apps that \
             need it."
        })
    }

    /// The block a deploy log ends with when the address cannot work: what
    /// is wrong, then what to do. Empty when nothing is wrong with it.
    pub fn deploy_log_lines(&self) -> Vec<String> {
        match (self.problem_reason(), self.problem_fix()) {
            (Some(reason), Some(fix)) => vec![
                "This app cannot reach Temps from inside its container:".to_string(),
                format!("    • {reason}"),
                format!("    • {fix}"),
            ],
            _ => Vec::new(),
        }
    }
}

/// `base` as it may be shown: without a user name and password, and
/// without a query string or fragment, which can carry a token as well.
///
/// Whether a URL carries them is decided by the parser that also finds the
/// host a container connects to, so the two never disagree (extra slashes
/// after the scheme, for one, do not hide them). A value that parser cannot
/// read keeps only what comes before its first `?` or `#` and after the
/// last `@` in that.
fn without_secrets(base: &str) -> String {
    match url::Url::parse(base) {
        Ok(url) if url.has_host() => {
            let plain = url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none();
            if plain {
                return base.to_string();
            }
            let mut shown = url;
            shown.set_query(None);
            shown.set_fragment(None);
            if shown.set_username("").is_ok() && shown.set_password(None).is_ok() {
                return shown.as_str().trim_end_matches('/').to_string();
            }
            after_last_at(before_query(base))
        }
        _ => after_last_at(before_query(base)),
    }
}

fn before_query(text: &str) -> &str {
    text.split(['?', '#']).next().unwrap_or(text)
}

fn after_last_at(text: &str) -> String {
    text.rsplit_once('@')
        .map_or(text, |(_, rest)| rest)
        .to_string()
}

/// Whether `host` only ever means the machine a request starts on:
/// `localhost`, a `localho.st` name, a loopback address, or a wildcard DNS name
/// written for one (`127-0-0-1.sslip.io`). No public certificate authority
/// issues a certificate for such a name, so it is only ever served over plain
/// HTTP unless an operator installed one by hand.
///
/// `host` is a bare hostname or IP address, without a port; an IPv6 address
/// may keep its brackets. Allocates only for `sslip.io`/`nip.io` names, so the
/// proxy can ask it per request.
pub fn names_this_machine(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return ip.is_loopback() || ip.is_unspecified();
    }
    if ["localhost", "localho.st"]
        .iter()
        .any(|base| is_name_or_subdomain_of(host, base))
    {
        return true;
    }
    if !ends_with_ignore_case(host, ".sslip.io") && !ends_with_ignore_case(host, ".nip.io") {
        return false;
    }
    let host = host.to_ascii_lowercase();
    // sslip.io also answers with an IPv6 address written in the name
    // (`2001-db8--1`). A name that carries one besides a loopback IPv4 is
    // answered by the provider's precedence, possibly with a public address,
    // so it is not this machine.
    if writes_an_ipv6_address(&host) {
        return false;
    }
    let written = addresses_in_name(&host);
    !written.is_empty()
        && written
            .iter()
            .all(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// Whether `host` is `base` or a name under it, ignoring ASCII case.
fn is_name_or_subdomain_of(host: &str, base: &str) -> bool {
    host.eq_ignore_ascii_case(base)
        || (host.len() > base.len()
            && ends_with_ignore_case(host, base)
            && host.as_bytes()[host.len() - base.len() - 1] == b'.')
}

fn ends_with_ignore_case(host: &str, suffix: &str) -> bool {
    host.len() >= suffix.len()
        && host
            .get(host.len() - suffix.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

/// Whether a wildcard DNS name writes an IPv6 address in one of its labels,
/// with dashes for colons (`2001-db8--1.sslip.io`, `app-2001-db8--1.sslip.io`).
fn writes_an_ipv6_address(host: &str) -> bool {
    host.split('.').any(|label| {
        // The address may follow a prefix: try the label from each dash on.
        std::iter::once(label)
            .chain(
                label
                    .match_indices('-')
                    .filter_map(|(at, _)| label.get(at + 1..)),
            )
            .any(|candidate| {
                candidate.contains('-')
                    && candidate
                        .replace('-', ":")
                        .parse::<std::net::Ipv6Addr>()
                        .is_ok()
            })
    })
}

/// The IPv4 addresses written in a wildcard DNS name, which answers with
/// one of them: `127-0-0-1.sslip.io`, `app-127-0-0-1.sslip.io` and
/// `app.127.0.0.1.nip.io` all resolve to `127.0.0.1`. A local install is set
/// up with such a name. A name with several different addresses in it is
/// answered by the provider's own precedence, so the caller only trusts a
/// name whose addresses agree and leaves the rest to the live check.
fn addresses_in_name(host: &str) -> Vec<std::net::Ipv4Addr> {
    let Some(name) = [".sslip.io", ".nip.io"]
        .iter()
        .find_map(|suffix| host.strip_suffix(suffix))
    else {
        return Vec::new();
    };
    let labels: Vec<&str> = name.split(['.', '-']).collect();
    let separators: Vec<char> = name.chars().filter(|c| matches!(c, '.' | '-')).collect();
    // Four numbers in a row joined by the same separator, dots or dashes.
    labels
        .windows(4)
        .enumerate()
        .filter(|(start, _)| {
            separators
                .get(*start..start + 3)
                .is_some_and(|joins| joins.iter().all(|join| *join == joins[0]))
        })
        .filter_map(|(_, numbers)| numbers.join(".").parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(base_url: &str, configured: bool) -> Option<WorkloadApiAddressProblem> {
        WorkloadApiAddress::from_base_url(base_url, configured).problem
    }

    #[test]
    fn local_names_are_recognised_whatever_their_case_and_trailing_dot() {
        for host in [
            "localhost",
            "LOCALHOST",
            "localho.st",
            "localho.st.",
            "api-production.localho.st",
            "App.LocalHo.St",
            "127.0.0.1",
            "[::1]",
            "::1",
            "0.0.0.0",
            "app-127-0-0-1.sslip.io",
            "APP.127.0.0.1.NIP.IO",
        ] {
            assert!(names_this_machine(host), "{host} names this machine");
        }
        for host in [
            "notlocalho.st",
            "localho.st.example.com",
            "temps.example.com",
            "192.168.1.20",
            "app-10-0-0-1.sslip.io",
            // A loopback IPv4 next to a public IPv6: the provider may answer
            // with either.
            "app-127-0-0-1.2001-db8--8888.sslip.io",
            "127-0-0-1.app-2001-db8--1.sslip.io",
            "sslip.io",
            "",
        ] {
            assert!(
                !names_this_machine(host),
                "{host} is reachable from elsewhere"
            );
        }
    }

    #[test]
    fn an_address_other_machines_can_use_has_no_problem() {
        let address = WorkloadApiAddress::from_base_url("https://temps.example.com/", true);
        assert_eq!(address.api_url, "https://temps.example.com/api");
        assert_eq!(
            address.endpoint,
            Some(("temps.example.com".to_string(), 443))
        );
        assert_eq!(address.problem, None);
        assert_eq!(address.problem_reason(), None);
        assert_eq!(address.problem_fix(), None);

        let lan = WorkloadApiAddress::from_base_url("http://192.168.1.20:8080", true);
        assert_eq!(lan.endpoint, Some(("192.168.1.20".to_string(), 8080)));
        assert_eq!(lan.problem, None);
    }

    #[test]
    fn a_user_name_and_password_in_the_url_are_never_shown() {
        for (base, api_url) in [
            (
                "https://admin:s3cret@temps.example.com",
                "https://temps.example.com/api",
            ),
            (
                "http://admin:s3cret@localhost:8080/",
                "http://localhost:8080/api",
            ),
            (
                "https://token@temps.example.com",
                "https://temps.example.com/api",
            ),
            ("admin:s3cret@temps.example.com", "temps.example.com/api"),
            // Extra slashes after the scheme still name a user to the parser.
            (
                "https:////admin:s3cret@temps.example.com",
                "https://temps.example.com/api",
            ),
            (
                "https://admin:p@s3cret@temps.example.com",
                "https://temps.example.com/api",
            ),
            (
                "//admin:s3cret@temps.example.com/base",
                "temps.example.com/base/api",
            ),
            // A query string or a fragment can carry a token too.
            (
                "https://temps.example.com/?token=s3cret",
                "https://temps.example.com/api",
            ),
            (
                "https://temps.example.com/base?token=s3cret#s3cret",
                "https://temps.example.com/base/api",
            ),
            (
                "https://admin:s3cret@temps.example.com#s3cret",
                "https://temps.example.com/api",
            ),
            (
                "admin:s3cret@temps.example.com?token=s3cret@x",
                "temps.example.com/api",
            ),
            // An `@` later in the URL is not a credential.
            (
                "https://temps.example.com/base@path",
                "https://temps.example.com/base@path/api",
            ),
        ] {
            let address = WorkloadApiAddress::from_base_url(base, true);
            assert_eq!(address.api_url, api_url, "{base}");
            for text in address
                .deploy_log_lines()
                .into_iter()
                .chain(address.problem_reason())
            {
                assert!(!text.contains("s3cret"), "{text}");
            }
        }
        // The host is still the one a container connects to.
        let address =
            WorkloadApiAddress::from_base_url("https://admin:s3cret@temps.example.com", true);
        assert_eq!(
            address.endpoint,
            Some(("temps.example.com".to_string(), 443))
        );
        assert_eq!(address.problem, None);
    }

    #[test]
    fn an_unset_external_url_is_reported_as_not_configured() {
        let address = WorkloadApiAddress::from_base_url("http://localho.st", false);
        assert_eq!(
            address.problem,
            Some(WorkloadApiAddressProblem::NotConfigured)
        );
        let reason = address.problem_reason().expect("reason");
        assert!(reason.contains("No external URL is set"), "{reason}");
        assert!(
            reason.contains("TEMPS_API_URL=http://localho.st/api"),
            "{reason}"
        );
        assert!(address.problem_fix().is_some());
    }

    #[test]
    fn names_for_this_machine_point_a_container_at_itself() {
        for base in [
            "http://localhost:8080",
            "http://LOCALHOST",
            "http://127.0.0.1:3000",
            "http://127.9.9.9",
            "http://[::1]:8080",
            "http://0.0.0.0:8080",
            "https://console.localho.st",
            "http://app.localhost",
            // The name a local install is set up with resolves to loopback.
            "http://127-0-0-1.sslip.io",
            "http://app.127-0-0-1.sslip.io:8080",
            "http://app-127-0-0-1.sslip.io",
            "http://app-127-0-0-1-web.nip.io",
            "http://127.0.0.1.nip.io",
            "http://0-0-0-0.sslip.io",
        ] {
            assert_eq!(
                problem(base, true),
                Some(WorkloadApiAddressProblem::PointsAtItself),
                "{base}"
            );
        }
        // Names that only contain the words are other machines.
        for base in [
            "https://localhost.example.com",
            "https://notlocalho.st",
            "http://10.0.0.5",
            "http://203-0-113-42.sslip.io",
            "http://app.192.168.1.20.nip.io",
            "http://console.sslip.io",
            // Two different addresses in one name: the provider picks one by
            // its own precedence, so the live check decides.
            "http://192-168-1-20.127-0-0-1.sslip.io",
            // Numbers joined by mixed separators are not an address.
            "http://127.0-0.1.sslip.io",
        ] {
            assert_eq!(problem(base, true), None, "{base}");
        }
    }

    #[test]
    fn the_deploy_log_says_what_is_wrong_and_what_to_do_only_when_something_is() {
        let fine = WorkloadApiAddress::from_base_url("https://temps.example.com", true);
        assert!(fine.deploy_log_lines().is_empty());

        let lines =
            WorkloadApiAddress::from_base_url("http://localhost:8080", true).deploy_log_lines();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(
            lines[0],
            "This app cannot reach Temps from inside its container:"
        );
        assert!(
            lines[1].contains("TEMPS_API_URL=http://localhost:8080/api"),
            "{lines:?}"
        );
        assert!(
            lines[2].contains("Set the external URL under Settings"),
            "{lines:?}"
        );
    }

    #[test]
    fn a_value_that_is_not_a_web_address_is_invalid() {
        for base in [
            "",
            "temps.example.com",
            "ftp://temps.example.com",
            "http://",
        ] {
            let address = WorkloadApiAddress::from_base_url(base, true);
            assert_eq!(
                address.problem,
                Some(WorkloadApiAddressProblem::Invalid),
                "{base}"
            );
            assert_eq!(address.endpoint, None, "{base}");
        }
    }
}
