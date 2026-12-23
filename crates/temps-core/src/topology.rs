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
/// A class of address, never a statement of where PostgreSQL runs: a loopback
/// address or socket can be a forward to another machine, and any other
/// address can be another machine or a container on this one. This process
/// cannot tell those apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseAddress {
    /// A loopback address, `localhost`, or a Unix socket.
    Local,
    /// Any other host name or address.
    Other,
}

impl DatabaseAddress {
    /// Classify the address a PostgreSQL connection URL connects to. `None`
    /// when the URL cannot be parsed, so the caller reports "unknown"
    /// instead of guessing.
    ///
    /// The address is chosen the way the server's driver (SQLx) chooses it:
    /// the URL's host, then every `host` or `hostaddr` query parameter in
    /// the order written, the last one winning. A socket directory, as the
    /// URL's host (percent-encoded, `postgres://temps@%2Fvar%2Frun%2Fpostgresql/temps`)
    /// or a `host` parameter starting with `/`, wins over any host name and
    /// is local, as is an empty host (`postgres:///temps`). A comma-separated
    /// host list is read as one name, as the driver reads it.
    pub fn from_database_url(database_url: &str) -> Option<Self> {
        let url = url::Url::parse(database_url).ok()?;
        if !matches!(url.scheme(), "postgres" | "postgresql") {
            return None;
        }
        let url_host = url.host_str().unwrap_or_default();
        // A socket directory in the authority is percent-encoded, so it
        // starts with an encoded `/`.
        let mut socket = url_host
            .get(..3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("%2F"));
        let mut host = if socket {
            String::new()
        } else {
            url_host.to_string()
        };
        for (key, value) in url.query_pairs() {
            match &*key {
                "host" if value.starts_with('/') => socket = true,
                "host" | "hostaddr" => host = value.into_owned(),
                _ => {}
            }
        }
        if socket {
            return Some(Self::Local);
        }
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
            // The socket directory percent-encoded in the authority, as SQLx
            // writes it.
            "postgres://temps@%2Fvar%2Frun%2Fpostgresql/temps",
            // The escape is read in either case.
            "postgres://temps@%2fvar%2frun%2fpostgresql/temps",
            // The last `host` or `hostaddr` is the one the driver connects to.
            "postgres://temps:secret@db.internal.example/temps?hostaddr=127.0.0.1",
            "postgres://temps:secret@10.0.0.5/temps?host=10.0.0.5&hostaddr=127.0.0.1",
            "postgres://temps:secret@10.0.0.5/temps?hostaddr=10.0.0.5&host=localhost",
            // A socket directory wins over any host given after it.
            "postgres://temps@%2Fvar%2Frun%2Fpostgresql/temps?hostaddr=10.0.0.5",
            "postgres://temps:secret@10.0.0.5/temps?host=/var/run/postgresql&host=10.0.0.6",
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
            // The last `host` or `hostaddr` is the one the driver connects to.
            "postgres://temps:secret@localhost/temps?hostaddr=10.0.0.5",
            "postgres://temps:secret@10.0.0.5/temps?hostaddr=127.0.0.1&host=10.0.0.5",
            "postgres://temps:secret@localhost/temps?host=localhost&hostaddr=10.0.0.5",
            // The driver does not split a host list; it names no local host.
            "postgres://temps:secret@localhost/temps?host=localhost,127.0.0.1",
            // An encoded character other than `/` does not start a socket
            // directory, and neither does a host shorter than an escape.
            "postgres://temps:secret@%64b.internal.example/temps",
            "postgres://temps:secret@db/temps",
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
