// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Connection URLs and variables handed to apps linked to a PostgreSQL HA
//! cluster.
//!
//! An app reaches a pg_auto_failover cluster through a multi-host URL
//! (`postgresql://u:p@host1:port1,host2:port2/db?target_session_attrs=read-write`):
//! libpq-family drivers try each host and keep the one that accepts writes,
//! so a failover needs no redeploy. Two things made that fail in practice:
//!
//! - **Hangs on a lost node.** Without a bound, a connection whose peer
//!   vanished waits for the kernel to give up retransmitting (about 15
//!   minutes on Linux), and a reconnect waits on the dead first host's SYN
//!   for about 2 minutes before trying the next one. Writes stopped for far
//!   longer than the failover took.
//! - **Drivers that cannot parse a multi-host URL.** node-postgres parses
//!   with WHATWG `new URL()`, which rejects `host1:port1,host2:port2` with
//!   `TypeError: Invalid URL`, so a Node app linked to a cluster could not
//!   connect at all. (Go's `lib/pq` cannot parse it either in its released
//!   versions; `pgx`, which it points users to, can.)
//!
//! Why the bounds are what they are, checked against the drivers apps use:
//!
//! - `tcp_user_timeout` goes in the URL. libpq applies it to the socket, so
//!   unacknowledged data fails after [`TCP_USER_TIMEOUT_MS`] instead of the
//!   kernel's ~15 minutes. Drivers that forward unknown query parameters to
//!   the server as settings (asyncpg, pgx, postgres.js) still connect,
//!   because the server has a `tcp_user_timeout` setting of the same name.
//! - libpq's `keepalives*` parameters do **not** go in the URL: asyncpg,
//!   pgx and postgres.js send them to the server, which refuses the
//!   connection with `unrecognized configuration parameter "keepalives"`,
//!   and tokio-postgres rejects `keepalives_count` as an unknown option.
//! - `connect_timeout` does not go in the URL either: asyncpg sends it to
//!   the server and fails the same way. It is injected as
//!   [`CONNECT_TIMEOUT_ENV`] instead, which libpq and pgx read and every
//!   other driver ignores.
//!
//! Drivers that cannot parse a multi-host URL get [`PRIMARY_URL_ENV`]: a
//! plain single-host URL any WHATWG parser accepts. It is best effort: it
//! names the member the monitor reported as the writable primary when a
//! deployment's variables were built, or the first member (which can be a
//! read-only standby) when the monitor could not tell, and it does not
//! follow a later failover.

use crate::postgres_cluster::uri_host;

/// Variable carrying a single-host URL for drivers that cannot parse a
/// multi-host one (node-postgres and anything else on WHATWG `new URL()`).
pub const PRIMARY_URL_ENV: &str = "POSTGRES_PRIMARY_URL";

/// libpq's connect-timeout variable, read by libpq-based drivers (psycopg,
/// Ruby `pg`, PHP) and by pgx when the URL sets no `connect_timeout`.
pub const CONNECT_TIMEOUT_ENV: &str = "PGCONNECT_TIMEOUT";

/// Seconds libpq waits for one host before moving to the next. libpq applies
/// it per host, so a dead first host costs this long instead of the kernel's
/// ~2-minute SYN timeout, and connecting to the surviving member still has
/// room for TLS and SCRAM over a mesh link.
pub const CONNECT_TIMEOUT_SECS: u32 = 3;

/// Milliseconds sent data may stay unacknowledged before libpq drops the
/// connection (`TCP_USER_TIMEOUT`). Bounds the hang on a node that vanished
/// mid-query to about 30 s. The kernel's own limit is ~15 minutes.
pub const TCP_USER_TIMEOUT_MS: u32 = 30_000;

/// Query string of every multi-host URL handed to an app.
fn ha_query() -> String {
    format!("target_session_attrs=read-write&tcp_user_timeout={TCP_USER_TIMEOUT_MS}")
}

/// `user:password@` with both parts percent-encoded, so a password holding
/// `@`, `:`, `/`, `?`, `#` or `%` cannot end the userinfo early.
fn userinfo(user: &str, password: &str) -> String {
    format!(
        "{}:{}@",
        urlencoding::encode(user),
        urlencoding::encode(password)
    )
}

/// The multi-host URL libpq-family drivers fail over with:
/// `postgresql://u:p@h1:p1,h2:p2/db?target_session_attrs=read-write&tcp_user_timeout=…`.
///
/// `hosts` are `(host, port)` pairs as stored on the members, in the order
/// drivers try them; a single DNS name that
/// resolves to every member (the cluster VIP) is one host.
pub fn ha_app_url(user: &str, password: &str, hosts: &[(&str, i32)], database: &str) -> String {
    let hosts = hosts
        .iter()
        .map(|(host, port)| format!("{}:{port}", uri_host(host)))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "postgresql://{}{hosts}/{}?{}",
        userinfo(user, password),
        urlencoding::encode(database),
        ha_query()
    )
}

/// A single-host URL every WHATWG URL parser accepts:
/// `postgresql://u:p@host:port/db`, with no query parameters, since
/// drivers on that parser have no use for libpq's and some forward unknown
/// ones to the server.
pub fn single_host_app_url(
    user: &str,
    password: &str,
    host: &str,
    port: i32,
    database: &str,
) -> String {
    format!(
        "postgresql://{}{}:{port}/{}",
        userinfo(user, password),
        uri_host(host),
        urlencoding::encode(database)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A password with every character that can break a URI's userinfo.
    const HOSTILE_PASSWORD: &str = "p@ss:w/rd?#%&= +";

    fn query_pairs(url: &url::Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    #[test]
    fn ha_url_lists_every_host_in_order_with_failover_and_dead_peer_bounds() {
        let url = ha_app_url("app", "secret", &[("pg-1", 6041), ("pg-2", 6042)], "orders");
        assert_eq!(
            url,
            "postgresql://app:secret@pg-1:6041,pg-2:6042/orders\
             ?target_session_attrs=read-write&tcp_user_timeout=30000"
        );
    }

    /// The keepalive and connect-timeout parameters make asyncpg, pgx and
    /// postgres.js fail the connection (the server rejects them as unknown
    /// settings), so they must never reach the shared URL.
    #[test]
    fn ha_url_carries_no_parameter_a_driver_forwards_to_the_server_as_unknown() {
        let url = ha_app_url("app", "secret", &[("pg-1", 6041)], "orders");
        for forbidden in ["keepalives", "connect_timeout"] {
            assert!(!url.contains(forbidden), "{forbidden} in {url}");
        }
    }

    /// tokio-postgres refuses a URL with any option it does not know, so
    /// every parameter here must be one it parses, and the URL must keep
    /// every host. It rejects libpq's `keepalives_count`, one reason
    /// keepalives stay out of the URL.
    #[test]
    fn tokio_postgres_reads_every_host_of_the_ha_url() {
        use std::str::FromStr;

        let url = ha_app_url(
            "app",
            HOSTILE_PASSWORD,
            &[("pg-1", 6041), ("pg-2", 6042)],
            "orders",
        );
        let config = tokio_postgres::Config::from_str(&url).expect("HA URL parses");
        assert_eq!(
            config.get_hosts(),
            &[
                tokio_postgres::config::Host::Tcp("pg-1".to_string()),
                tokio_postgres::config::Host::Tcp("pg-2".to_string()),
            ]
        );
        assert_eq!(config.get_ports(), &[6041, 6042]);
        assert_eq!(config.get_password(), Some(HOSTILE_PASSWORD.as_bytes()));
        assert_eq!(config.get_dbname(), Some("orders"));
        assert_eq!(
            config.get_target_session_attrs(),
            tokio_postgres::config::TargetSessionAttrs::ReadWrite
        );

        assert!(
            tokio_postgres::Config::from_str(&format!("{url}&keepalives_count=3")).is_err(),
            "tokio-postgres started accepting keepalives_count; revisit the URL parameters"
        );
    }

    #[test]
    fn ha_url_escapes_the_password_and_user() {
        let url = ha_app_url(
            "app user",
            HOSTILE_PASSWORD,
            &[("pg-1", 6041), ("pg-2", 6042)],
            "orders",
        );
        assert_eq!(
            url,
            "postgresql://app%20user:p%40ss%3Aw%2Frd%3F%23%25%26%3D%20%2B@pg-1:6041,pg-2:6042/orders\
             ?target_session_attrs=read-write&tcp_user_timeout=30000"
        );
        // Exactly one `@`: the password's own cannot end the userinfo.
        assert_eq!(url.matches('@').count(), 1, "{url}");
    }

    #[test]
    fn ha_url_brackets_ipv6_members() {
        let url = ha_app_url(
            "app",
            "secret",
            &[("fd00::10", 6041), ("10.0.0.2", 6042)],
            "orders",
        );
        assert!(url.contains("@[fd00::10]:6041,10.0.0.2:6042/"), "{url}");
    }

    #[test]
    fn ha_url_for_a_dns_name_carries_the_same_parameters() {
        assert_eq!(
            ha_app_url("app", "secret", &[("pg.temps.local", 6041)], "orders"),
            "postgresql://app:secret@pg.temps.local:6041/orders\
             ?target_session_attrs=read-write&tcp_user_timeout=30000"
        );
    }

    /// The reason the single-host URL exists: the `url` crate implements
    /// the WHATWG URL Standard, the parser behind node-postgres's
    /// `new URL()`, and it refuses the multi-host form exactly as Node does
    /// (`TypeError: Invalid URL`).
    #[test]
    fn a_whatwg_parser_rejects_the_multi_host_url() {
        let url = ha_app_url("app", "secret", &[("pg-1", 6041), ("pg-2", 6042)], "orders");
        assert!(url::Url::parse(&url).is_err(), "{url}");
    }

    #[test]
    fn a_whatwg_parser_reads_the_single_host_url_back_exactly() {
        let raw = single_host_app_url("app", HOSTILE_PASSWORD, "pg-1", 6041, "orders");
        let url = url::Url::parse(&raw).expect("single-host URL parses as WHATWG");
        assert_eq!(url.scheme(), "postgresql");
        assert_eq!(url.host_str(), Some("pg-1"));
        assert_eq!(url.port(), Some(6041));
        assert_eq!(url.path(), "/orders");
        assert!(query_pairs(&url).is_empty(), "{raw}");
        // node-postgres decodes userinfo with decodeURIComponent.
        let password =
            urlencoding::decode(url.password().expect("password")).expect("percent-encoded UTF-8");
        assert_eq!(password, HOSTILE_PASSWORD);
        assert_eq!(url.username(), "app");
    }

    #[test]
    fn a_whatwg_parser_reads_an_ipv6_single_host_url() {
        let raw = single_host_app_url("app", "secret", "fd00::10", 6041, "orders");
        assert_eq!(raw, "postgresql://app:secret@[fd00::10]:6041/orders");
        let url = url::Url::parse(&raw).expect("IPv6 single-host URL parses as WHATWG");
        assert_eq!(url.host_str(), Some("[fd00::10]"));
        assert_eq!(url.port(), Some(6041));
    }

    #[test]
    fn database_names_are_escaped_in_both_forms() {
        assert!(single_host_app_url("u", "p", "h", 1, "a/b").ends_with("/a%2Fb"));
        assert!(ha_app_url("u", "p", &[("h", 1)], "a?b").contains("/a%3Fb?"));
    }
}
