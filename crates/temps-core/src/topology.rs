// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the control-plane process knows about where it runs (ADR-134).
//!
//! The topology status the console and CLI show is assembled from the node
//! list, the serve profile ([`crate::LocalWorkloadPolicy`]) and the facts
//! here, which only the serve bootstrap can state: whether this process also
//! holds the public listeners, where it read the installation key from, and
//! what kind of address it reaches its database at.
//!
//! Nothing here is a secret. [`KeyMaterialSource`] names *where* the key was
//! read, never its value or a path, and [`DatabaseAddress`] is a class of
//! address, never the connection URL.

use std::net::IpAddr;

/// Where the control plane read the installation key from at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMaterialSource {
    /// A file in the data directory, generated on first start.
    DataDirectory,
    /// A file named by the process environment (a mounted secret).
    InjectedFile,
    /// The value itself, in the process environment.
    Environment,
}

/// The kind of address the control plane reaches its database at.
///
/// A class rather than a verdict: a loopback or socket address is certainly
/// this machine, while any other address may be another machine or a
/// container on this one, which this process cannot tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseAddress {
    /// A loopback address, `localhost`, or a Unix socket.
    Local,
    /// Any other host name or address.
    Other,
}

impl DatabaseAddress {
    /// Classify the host of a PostgreSQL connection URL. `None` when the URL
    /// cannot be parsed, so the caller reports "unknown" instead of guessing.
    ///
    /// A URL with no host (`postgres:///temps`), or whose `host` parameter is
    /// a socket directory (`?host=/var/run/postgresql`), connects over a Unix
    /// socket and is local.
    pub fn from_database_url(database_url: &str) -> Option<Self> {
        let url = url::Url::parse(database_url).ok()?;
        if !matches!(url.scheme(), "postgres" | "postgresql") {
            return None;
        }
        // libpq gives the `host` parameter precedence over the authority.
        let host_parameter = url
            .query_pairs()
            .find(|(name, _)| name == "host")
            .map(|(_, value)| value.into_owned());
        let host = match host_parameter.as_deref() {
            Some(host) if !host.is_empty() => host.to_string(),
            _ => url.host_str().unwrap_or_default().to_string(),
        };
        Some(Self::from_host(&host))
    }

    fn from_host(host: &str) -> Self {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() || host.starts_with('/') || host.eq_ignore_ascii_case("localhost") {
            return Self::Local;
        }
        match host.parse::<IpAddr>() {
            Ok(address) if address.is_loopback() => Self::Local,
            _ => Self::Other,
        }
    }
}

/// Facts about the control-plane process, registered once by the serve
/// bootstrap for the topology status.
///
/// Each optional field is `None` when the bootstrap could not establish it;
/// the status then says so rather than assuming the common case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlPlaneProcess {
    /// Whether this process also holds the public listeners (`--role=all`).
    /// `false` means a separate `temps proxy` serves them (`--role=console`).
    pub serves_public_traffic: bool,
    /// Where the installation key was read from.
    pub key_material: Option<KeyMaterialSource>,
    /// The kind of address the database is reached at.
    pub database: Option<DatabaseAddress>,
    /// This machine's host name, to tell whether a separate proxy process
    /// runs on it.
    pub hostname: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_and_socket_databases_are_local() {
        for url in [
            "postgres://temps:secret@localhost:5432/temps",
            "postgres://temps:secret@LOCALHOST/temps",
            "postgres://temps:secret@127.0.0.1:5432/temps",
            "postgresql://temps:secret@127.8.9.10/temps",
            "postgres://temps:secret@[::1]:5432/temps",
            "postgres:///temps",
            "postgres:///temps?host=/var/run/postgresql",
            "postgres://temps:secret@db.internal.example/temps?host=/var/run/postgresql",
        ] {
            assert_eq!(
                DatabaseAddress::from_database_url(url),
                Some(DatabaseAddress::Local),
                "{url}"
            );
        }
    }

    #[test]
    fn any_other_host_is_not_claimed_to_be_this_machine() {
        for url in [
            "postgres://temps:secret@db.internal.example:5432/temps",
            "postgres://temps:secret@10.0.0.5/temps",
            "postgres://temps:secret@[2001:db8::5]:5432/temps",
            // A container name resolves on this machine or another one.
            "postgres://temps:secret@postgres:5432/temps",
            "postgres://temps:secret@localhost/temps?host=db.internal.example",
        ] {
            assert_eq!(
                DatabaseAddress::from_database_url(url),
                Some(DatabaseAddress::Other),
                "{url}"
            );
        }
    }

    #[test]
    fn an_unreadable_url_is_unknown_rather_than_guessed() {
        assert_eq!(DatabaseAddress::from_database_url("not a url"), None);
        assert_eq!(
            DatabaseAddress::from_database_url("mysql://root@localhost/temps"),
            None
        );
        assert_eq!(DatabaseAddress::from_database_url(""), None);
    }
}
