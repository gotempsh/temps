// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The address each replica uses for a linked managed service.
//!
//! A service's runtime variables name it by its Docker container name, which
//! resolves only on the app network of the node it runs on. A replica on any
//! other node — a worker, or the control plane when the service runs on a
//! worker — reaches it by its internal `*.temps.local` name instead. This
//! module decides, without Docker, a cluster or a database, which host every
//! variable gets for each placement, and which services have no working
//! address at all.

use tracing::{debug, info, warn};

use super::workflow_planner::CrossNodeServiceBlocker;

/// Swap a linked service's Docker container name for the address a container
/// on another node must use, in place, wherever it is a host.
///
/// Only the host part changes: the port inside the connection string is the
/// container port, which is identical on every node, so services exposing
/// several ports (S3/RustFS) keep working without special-casing. Credentials,
/// database names, paths and longer hostnames that merely contain the
/// container name are left alone (see [`replace_service_host`]).
///
/// Returns the keys that changed, so callers can log *which* variables were
/// touched without ever logging a value (they contain credentials).
fn rewrite_service_host(
    env_vars: &mut std::collections::HashMap<String, String>,
    container_name: &str,
    replacement_host: &str,
) -> Vec<String> {
    let mut changed = Vec::new();
    for (key, value) in env_vars.iter_mut() {
        if let Some(rewritten) = replace_service_host(value, container_name, replacement_host) {
            *value = rewritten;
            changed.push(key.clone());
        }
    }
    changed.sort();
    changed
}

/// Whether `value` names `container_name` as a host.
fn names_service_host(value: &str, container_name: &str) -> bool {
    replace_service_host(value, container_name, container_name).is_some()
}

/// `value` with every host equal to `container_name` replaced by
/// `replacement_host`, or `None` when the container name is not a host in
/// it.
///
/// Two shapes carry a linked service's address:
/// - a URL (`scheme://[user[:password]@]host[:port][,host[:port]…][/path]`):
///   only the host list after the authority's last `@` is examined, so a
///   password, a database name or a query parameter that happens to equal
///   the container name is never touched;
/// - a key/value connection string, either `;`-separated
///   (`Host=<container>;Port=5432;Password=…`, as .NET, MySQL and SQL Server
///   drivers take it) or space-separated (`host=<container> port=5432`, as
///   libpq takes it): only the value of a host key ([`HOST_KEYS`]) is
///   examined;
/// - a bare host list (`host`, `host:port`, `host:port,host:port`).
///
/// A host matches only when it equals the container name exactly, so a
/// longer name such as `<container>.example.net` is left alone.
fn replace_service_host(
    value: &str,
    container_name: &str,
    replacement_host: &str,
) -> Option<String> {
    if container_name.is_empty() {
        return None;
    }
    // A URL starts with its scheme (`postgresql://`, `jdbc:postgresql://`);
    // a `://` later on, say inside a quoted password, does not make one.
    let url_scheme_end = value.find("://").filter(|&scheme_end| {
        let scheme = &value[..scheme_end];
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | ':'))
    });
    let (hosts_start, hosts_end) = match url_scheme_end {
        Some(scheme_end) => {
            let authority_start = scheme_end + 3;
            let authority_end = value[authority_start..]
                .find(['/', '?', '#'])
                .map_or(value.len(), |offset| authority_start + offset);
            let hosts_start = value[authority_start..authority_end]
                .rfind('@')
                .map_or(authority_start, |at| authority_start + at + 1);
            (hosts_start, authority_end)
        }
        None if value.contains('=') => {
            return replace_in_key_value_string(value, container_name, replacement_host);
        }
        None => (0, value.len()),
    };
    let hosts = replace_in_host_list(
        &value[hosts_start..hosts_end],
        container_name,
        replacement_host,
    )?;
    Some(format!(
        "{}{}{}",
        &value[..hosts_start],
        hosts,
        &value[hosts_end..]
    ))
}

/// Keys whose value is a host in a key/value connection string, compared
/// without regard to case.
const HOST_KEYS: &[&str] = &[
    "host",
    "hostname",
    "server",
    "data source",
    "address",
    "addr",
    "network address",
];

/// A key/value connection string with the container name replaced in the
/// value of every host key, or `None` when no host key names it. Other keys
/// (passwords, database names) and the separators are kept exactly, and a
/// separator inside a quoted value does not split it (see
/// [`split_outside_quotes`]).
fn replace_in_key_value_string(
    value: &str,
    container_name: &str,
    replacement_host: &str,
) -> Option<String> {
    let mut separator = ';';
    let mut fields = split_outside_quotes(value, separator);
    if fields.len() == 1 {
        separator = ' ';
        fields = split_outside_quotes(value, separator);
    }
    let mut replaced_any = false;
    let fields: Vec<String> = fields
        .into_iter()
        .map(|field| {
            let Some(equals) = field.find('=') else {
                return field.to_string();
            };
            let key = field[..equals].trim();
            if !HOST_KEYS
                .iter()
                .any(|host_key| key.eq_ignore_ascii_case(host_key))
            {
                return field.to_string();
            }
            let raw = &field[equals + 1..];
            let mut hosts_start = raw.len() - raw.trim_start().len();
            let mut hosts_end = hosts_start + raw.trim().len();
            // A quoted host keeps its quotes around the replacement.
            let trimmed = &raw[hosts_start..hosts_end];
            if trimmed.len() >= 2
                && (trimmed.starts_with('"') && trimmed.ends_with('"')
                    || trimmed.starts_with('\'') && trimmed.ends_with('\''))
            {
                hosts_start += 1;
                hosts_end -= 1;
            }
            match replace_in_host_list(
                &raw[hosts_start..hosts_end],
                container_name,
                replacement_host,
            ) {
                Some(hosts) => {
                    replaced_any = true;
                    format!(
                        "{}{}{}{}",
                        &field[..=equals],
                        &raw[..hosts_start],
                        hosts,
                        &raw[hosts_end..]
                    )
                }
                None => field.to_string(),
            }
        })
        .collect();
    replaced_any.then(|| fields.join(&separator.to_string()))
}

/// `value` split at every `separator` that is not inside a quoted value.
///
/// A value is quoted when it starts, right after its `=` and any spaces,
/// with `"` or `'`; it ends at the matching quote. Inside it a doubled quote
/// (`""`, as .NET drivers escape one) does not end it, nor, within single
/// quotes, a backslash escape (`\'`, as libpq takes it); within double
/// quotes a backslash is an ordinary character. A quote anywhere else, such as an apostrophe
/// inside an unquoted value, is an ordinary character. An unterminated quote
/// runs to the end of the string.
fn split_outside_quotes(value: &str, separator: char) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut field_start = 0;
    let mut quote: Option<char> = None;
    let mut at_value_start = false;
    let mut chars = value.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if let Some(open) = quote {
            if character == '\\' && open == '\'' {
                chars.next();
            } else if character == open {
                if chars.peek().is_some_and(|&(_, next)| next == open) {
                    chars.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }
        if at_value_start {
            if character == '"' || character == '\'' {
                quote = Some(character);
                at_value_start = false;
                continue;
            }
            if character != ' ' {
                at_value_start = false;
            }
        }
        if character == '=' {
            at_value_start = true;
        } else if character == separator {
            fields.push(&value[field_start..index]);
            field_start = index + character.len_utf8();
            at_value_start = false;
        }
    }
    fields.push(&value[field_start..]);
    fields
}

/// A comma-separated `host[:port]` list with every host equal to
/// `container_name` replaced, or `None` when none is.
fn replace_in_host_list(
    hosts: &str,
    container_name: &str,
    replacement_host: &str,
) -> Option<String> {
    let mut replaced_any = false;
    let entries: Vec<String> = hosts
        .split(',')
        .map(|entry| {
            let host_len = entry.find(':').unwrap_or(entry.len());
            if &entry[..host_len] == container_name {
                replaced_any = true;
                format!("{}{}", replacement_host, &entry[host_len..])
            } else {
                entry.to_string()
            }
        })
        .collect();
    replaced_any.then(|| entries.join(","))
}

/// Decide what a linked service's container name should be rewritten to for
/// a container on another node — or why nothing valid exists
/// ([`temps_providers::ServiceCrossNodeLink::rewrite_target`], which backups
/// use too).
fn cross_node_rewrite_target(
    link: &temps_providers::ServiceCrossNodeLink,
    cluster_dns_enabled: bool,
) -> Result<String, temps_providers::CrossNodeBlockReason> {
    link.rewrite_target(cluster_dns_enabled).map(str::to_string)
}

/// Connection strings for each place a replica can run, derived from the
/// local map (which names every linked service by its Docker container
/// name, with the service's in-container port).
#[derive(Debug, Default)]
pub(super) struct LinkedServiceAddressPlan {
    /// For a replica on a worker: every referenced service by its FQDN.
    pub(super) worker: std::collections::HashMap<String, String>,
    /// For a replica on the control plane: only services that run on a
    /// worker by their FQDN; services on the control plane keep the
    /// container name, which resolves on its app network.
    pub(super) control_plane: std::collections::HashMap<String, String>,
    pub(super) blockers: Vec<CrossNodeServiceBlocker>,
    /// The internal DNS names each map was rewritten to: a container
    /// started with that map can only resolve them through its node's
    /// cluster resolver.
    pub(super) cluster_dns_hosts: super::workflow_planner::ClusterDnsHosts,
}

/// Decide, for every linked service a variable references, the host each
/// replica must use. Pure: no Docker, cluster or database involved.
///
/// Only the host changes. The port in the local map is the service's
/// in-container port, which is the one its overlay address listens on; a
/// host-published port binds to loopback on the service's own node and is
/// never used.
pub(super) fn plan_linked_service_addresses(
    local_env_vars: &std::collections::HashMap<String, String>,
    links: &[temps_providers::ServiceCrossNodeLink],
    cluster_dns_enabled: bool,
) -> LinkedServiceAddressPlan {
    let mut plan = LinkedServiceAddressPlan {
        worker: local_env_vars.clone(),
        control_plane: local_env_vars.clone(),
        blockers: Vec::new(),
        cluster_dns_hosts: Default::default(),
    };

    for link in links {
        // Only services a variable names as a host matter. A linked-but-
        // unused service can't break anything, so it must not be able to
        // block a deployment either; nor can one whose container name only
        // appears inside a password or a longer hostname.
        let referenced = plan
            .worker
            .values()
            .any(|value| names_service_host(value, &link.container_name));
        if !referenced {
            debug!(
                service_id = link.service_id,
                container = %link.container_name,
                "Linked service is not referenced by any environment variable; \
                 nothing to rewrite"
            );
            continue;
        }

        match cross_node_rewrite_target(link, cluster_dns_enabled) {
            Ok(fqdn) => {
                let rewritten_keys =
                    rewrite_service_host(&mut plan.worker, &link.container_name, &fqdn);
                if !rewritten_keys.is_empty() {
                    plan.cluster_dns_hosts.add_worker(&fqdn);
                }
                // A service on a worker is also out of reach of the control
                // plane's app network by container name.
                let on_worker = link.node_id.is_some();
                if on_worker
                    && !rewrite_service_host(&mut plan.control_plane, &link.container_name, &fqdn)
                        .is_empty()
                {
                    plan.cluster_dns_hosts.add_control_plane(&fqdn);
                }
                // Connection strings carry credentials. Log the affected
                // keys only — never any value.
                info!(
                    service_id = link.service_id,
                    service_node_id = ?link.node_id,
                    fqdn = %fqdn,
                    keys = %rewritten_keys.join(", "),
                    control_plane_rewritten = on_worker,
                    "Rewrote environment variables to the service's internal DNS name"
                );
            }
            Err(reason) => {
                warn!(
                    service_id = link.service_id,
                    service_name = %link.service_name,
                    service_node_id = ?link.node_id,
                    "No cross-node address exists for linked service: {}",
                    reason.detail(&link.service_name)
                );
                plan.blockers
                    .push(CrossNodeServiceBlocker::new(link, reason));
            }
        }
    }

    plan
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // ── Cross-node linking of external services ────────────────────────
    //
    // Regression cover for: an app on node A linked to a database on node B
    // used to be handed `<node B private address>:<host port>`, which can
    // never connect because managed service ports bind to 127.0.0.1 on
    // their own host. These tests pin the three outcomes: same-node keeps
    // the container name, cross-node with DNS uses the FQDN, and cross-node
    // without DNS produces a typed blocker instead of a broken address.

    pub(crate) fn link(
        fqdn: Option<&str>,
        published: bool,
    ) -> temps_providers::ServiceCrossNodeLink {
        temps_providers::ServiceCrossNodeLink {
            service_id: 7,
            service_name: "orders-db".to_string(),
            container_name: "postgres-orders-db".to_string(),
            internal_port: "5432".to_string(),
            node_id: Some(3),
            fqdn: fqdn.map(str::to_string),
            dns_record_published: published,
        }
    }

    fn linked_env_vars() -> std::collections::HashMap<String, String> {
        std::collections::HashMap::from([
            (
                "POSTGRES_URL".to_string(),
                "postgresql://app:pw@postgres-orders-db:5432/orders".to_string(),
            ),
            (
                "POSTGRES_HOST".to_string(),
                "postgres-orders-db".to_string(),
            ),
            ("POSTGRES_PORT".to_string(), "5432".to_string()),
            ("LOG_LEVEL".to_string(), "debug".to_string()),
        ])
    }

    #[test]
    fn same_node_env_vars_keep_the_container_name() {
        // The local map is what a same-node container receives. Nothing in
        // the cross-node path may mutate it, so linking over the shared
        // bridge network keeps working exactly as before.
        let local = linked_env_vars();
        let mut remote = local.clone();

        rewrite_service_host(&mut remote, "postgres-orders-db", "orders-db.temps.local");

        assert_eq!(
            local["POSTGRES_URL"], "postgresql://app:pw@postgres-orders-db:5432/orders",
            "the same-node map must be untouched"
        );
        assert_ne!(local["POSTGRES_URL"], remote["POSTGRES_URL"]);
    }

    #[test]
    fn cross_node_with_dns_rewrites_host_to_fqdn_and_keeps_the_port() {
        let mut vars = linked_env_vars();

        let changed =
            rewrite_service_host(&mut vars, "postgres-orders-db", "orders-db.temps.local");

        assert_eq!(
            vars["POSTGRES_URL"],
            "postgresql://app:pw@orders-db.temps.local:5432/orders"
        );
        assert_eq!(vars["POSTGRES_HOST"], "orders-db.temps.local");
        // Port and unrelated variables are untouched.
        assert_eq!(vars["POSTGRES_PORT"], "5432");
        assert_eq!(vars["LOG_LEVEL"], "debug");
        assert_eq!(changed, vec!["POSTGRES_HOST", "POSTGRES_URL"]);
    }

    /// The container name is replaced only where it is a host: a password,
    /// a database name or a longer hostname that contains it is kept, so a
    /// rewrite can never break authentication or point a value elsewhere.
    #[test]
    fn only_a_host_equal_to_the_container_name_is_rewritten() {
        let cases = [
            // URL host, with credentials, port, path and query kept.
            (
                "postgresql://app:pw@postgres-orders-db:5432/orders?sslmode=disable",
                Some("postgresql://app:pw@orders-db.temps.local:5432/orders?sslmode=disable"),
            ),
            // URL without credentials or port.
            (
                "http://postgres-orders-db/health",
                Some("http://orders-db.temps.local/health"),
            ),
            // Bare host and host:port values.
            ("postgres-orders-db", Some("orders-db.temps.local")),
            (
                "postgres-orders-db:5432",
                Some("orders-db.temps.local:5432"),
            ),
            // Multi-host list: only the matching entry changes.
            (
                "postgresql://app:pw@other-db:5432,postgres-orders-db:5432/orders",
                Some("postgresql://app:pw@other-db:5432,orders-db.temps.local:5432/orders"),
            ),
            // The password equals the container name; the host does not.
            (
                "postgresql://app:postgres-orders-db@db.example.net:5432/orders",
                None,
            ),
            // The password equals the container name and so does the host:
            // only the host changes.
            (
                "postgresql://app:postgres-orders-db@postgres-orders-db:5432/orders",
                Some("postgresql://app:postgres-orders-db@orders-db.temps.local:5432/orders"),
            ),
            // The database name equals the container name.
            (
                "postgresql://app:pw@db.example.net:5432/postgres-orders-db",
                None,
            ),
            // A longer hostname that starts or ends with the container name.
            ("postgres-orders-db.example.net", None),
            (
                "postgresql://app:pw@postgres-orders-db.example.net:5432/orders",
                None,
            ),
            ("my-postgres-orders-db:5432", None),
            // Key/value connection strings, `;`-separated (.NET, MySQL, SQL
            // Server): only the host key's value changes.
            (
                "Host=postgres-orders-db;Port=5432;Database=orders;Username=app;Password=pw",
                Some(
                    "Host=orders-db.temps.local;Port=5432;Database=orders;Username=app;Password=pw",
                ),
            ),
            (
                "Server=postgres-orders-db,1433;Database=postgres-orders-db;Password=postgres-orders-db",
                Some(
                    "Server=orders-db.temps.local,1433;Database=postgres-orders-db;Password=postgres-orders-db",
                ),
            ),
            (
                "Data Source = postgres-orders-db ; User ID=app",
                Some("Data Source = orders-db.temps.local ; User ID=app"),
            ),
            // Space-separated, as libpq takes it.
            (
                "host=postgres-orders-db port=5432 dbname=orders password=postgres-orders-db",
                Some(
                    "host=orders-db.temps.local port=5432 dbname=orders password=postgres-orders-db",
                ),
            ),
            (
                "host=other-db,postgres-orders-db port=5432",
                Some("host=other-db,orders-db.temps.local port=5432"),
            ),
            // The container name only in a password, or in a longer host.
            ("Host=db.example.net;Password=postgres-orders-db", None),
            ("Host=postgres-orders-db.example.net;Port=5432", None),
            ("dbname=postgres-orders-db host=db.example.net", None),
            // A separator or a host key inside a quoted password does not
            // split it, so the password is never changed.
            (
                "Host=postgres-orders-db;Password=\"abc;Host=postgres-orders-db;def\"",
                Some("Host=orders-db.temps.local;Password=\"abc;Host=postgres-orders-db;def\""),
            ),
            (
                "Host=db.example.net;Password=\"a\"\";Host=postgres-orders-db\"",
                None,
            ),
            (
                "host=postgres-orders-db password='x host=postgres-orders-db; \\' y'",
                Some("host=orders-db.temps.local password='x host=postgres-orders-db; \\' y'"),
            ),
            // Within double quotes a backslash is literal, so the quote
            // after it still closes the password.
            (
                "Password=\"a\\\";Host=postgres-orders-db",
                Some("Password=\"a\\\";Host=orders-db.temps.local"),
            ),
            // A `://` inside a quoted password does not make a URL.
            (
                "Host=postgres-orders-db;Password=\"a://b@c\"",
                Some("Host=orders-db.temps.local;Password=\"a://b@c\""),
            ),
            // A quoted host keeps its quotes.
            (
                "Server=\"postgres-orders-db\";Port=3306",
                Some("Server=\"orders-db.temps.local\";Port=3306"),
            ),
            // An apostrophe inside an unquoted value is not a quote.
            (
                "Password=it's;Host=postgres-orders-db",
                Some("Password=it's;Host=orders-db.temps.local"),
            ),
            // A JDBC URL is a URL.
            (
                "jdbc:postgresql://postgres-orders-db:5432/orders",
                Some("jdbc:postgresql://orders-db.temps.local:5432/orders"),
            ),
            ("debug", None),
            ("", None),
        ];
        for (value, expected) in cases {
            assert_eq!(
                replace_service_host(value, "postgres-orders-db", "orders-db.temps.local")
                    .as_deref(),
                expected,
                "{value}"
            );
            assert_eq!(
                names_service_host(value, "postgres-orders-db"),
                expected.is_some(),
                "{value}"
            );
        }
        assert_eq!(replace_service_host("anything", "", "x"), None);
    }

    /// A service whose container name only appears inside a password is not
    /// referenced, so it neither rewrites nor blocks anything, even with
    /// cluster DNS disabled.
    #[test]
    fn a_container_name_inside_a_password_is_not_a_reference() {
        let local = std::collections::HashMap::from([(
            "DATABASE_URL".to_string(),
            "postgresql://app:postgres-orders-db@db.example.net:5432/orders".to_string(),
        )]);
        let plan = plan_linked_service_addresses(
            &local,
            &[link(Some("orders-db.temps.local"), true)],
            false,
        );

        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        assert_eq!(plan.control_plane, local);
        assert_eq!(plan.worker, local);
    }

    #[test]
    fn cross_node_never_emits_a_private_address_and_host_port() {
        let mut vars = linked_env_vars();
        rewrite_service_host(&mut vars, "postgres-orders-db", "orders-db.temps.local");

        // The old, permanently-broken form. Managed service ports bind to
        // loopback on their own host, so this must never be produced again.
        for value in vars.values() {
            assert!(
                !value.contains("10.100."),
                "cross-node values must not contain a node underlay address: {value}"
            );
        }
    }

    fn redis_link(node_id: Option<i32>) -> temps_providers::ServiceCrossNodeLink {
        temps_providers::ServiceCrossNodeLink {
            service_id: 8,
            service_name: "cache".to_string(),
            container_name: "redis-cache".to_string(),
            internal_port: "6379".to_string(),
            node_id,
            fqdn: Some("cache.temps.local".to_string()),
            dns_record_published: true,
        }
    }

    pub(crate) fn env_with_db_and_cache() -> std::collections::HashMap<String, String> {
        let mut vars = linked_env_vars();
        vars.insert(
            "REDIS_URL".to_string(),
            "redis://:pw@redis-cache:6379/1".to_string(),
        );
        vars
    }

    /// The reported outage: a replica on the control plane linked to a
    /// service on a worker was handed the service's container name, which
    /// only resolves on that worker. It must get the internal DNS name, with
    /// the service's in-container port.
    #[test]
    fn a_control_plane_replica_reaches_a_worker_service_by_its_fqdn() {
        let local = env_with_db_and_cache();
        let plan = plan_linked_service_addresses(
            &local,
            &[
                link(Some("orders-db.temps.local"), true),
                redis_link(Some(4)),
            ],
            true,
        );

        assert_eq!(
            plan.control_plane["POSTGRES_URL"],
            "postgresql://app:pw@orders-db.temps.local:5432/orders"
        );
        assert_eq!(plan.control_plane["POSTGRES_HOST"], "orders-db.temps.local");
        assert_eq!(plan.control_plane["POSTGRES_PORT"], "5432");
        assert_eq!(
            plan.control_plane["REDIS_URL"],
            "redis://:pw@cache.temps.local:6379/1"
        );
        assert_eq!(plan.control_plane["LOG_LEVEL"], "debug");
        assert!(plan.blockers.is_empty());
        // The input map is never mutated.
        assert_eq!(local, env_with_db_and_cache());
    }

    /// A service on the control plane shares its app network with a
    /// replica there: the container name keeps working and is kept, even
    /// when the other linked service is on a worker.
    #[test]
    fn a_control_plane_replica_keeps_the_container_name_of_a_control_plane_service() {
        let local = env_with_db_and_cache();
        let plan = plan_linked_service_addresses(
            &local,
            &[link(Some("orders-db.temps.local"), true), redis_link(None)],
            true,
        );

        assert_eq!(plan.control_plane["REDIS_URL"], local["REDIS_URL"]);
        assert_eq!(
            plan.control_plane["POSTGRES_URL"],
            "postgresql://app:pw@orders-db.temps.local:5432/orders"
        );

        let only_local = plan_linked_service_addresses(&local, &[redis_link(None)], true);
        assert_eq!(only_local.control_plane, local);
    }

    /// Worker replicas get every referenced service by its FQDN, wherever
    /// it runs, exactly as before this change.
    #[test]
    fn a_worker_replica_gets_every_service_by_its_fqdn_as_before() {
        let local = env_with_db_and_cache();
        let plan = plan_linked_service_addresses(
            &local,
            &[link(Some("orders-db.temps.local"), true), redis_link(None)],
            true,
        );

        assert_eq!(
            plan.worker["POSTGRES_URL"],
            "postgresql://app:pw@orders-db.temps.local:5432/orders"
        );
        assert_eq!(
            plan.worker["REDIS_URL"],
            "redis://:pw@cache.temps.local:6379/1"
        );
        assert_eq!(plan.worker["POSTGRES_PORT"], "5432");
    }

    /// With no working address for a worker service, the control-plane map
    /// keeps the container name and the blocker records the worker, so the
    /// deploy job fails a control-plane replica instead of booting it with
    /// a host that cannot resolve.
    #[test]
    fn a_blocked_worker_service_blocks_control_plane_replicas_and_is_not_rewritten() {
        let local = env_with_db_and_cache();
        let plan = plan_linked_service_addresses(
            &local,
            &[link(Some("orders-db.temps.local"), true), redis_link(None)],
            false,
        );

        assert_eq!(plan.control_plane, local);
        assert_eq!(plan.worker, local);
        assert_eq!(plan.blockers.len(), 2);
        let db = plan
            .blockers
            .iter()
            .find(|blocker| blocker.service_id == 7)
            .expect("the worker database is blocked");
        assert!(db.blocks_control_plane_replica());
        let cache = plan
            .blockers
            .iter()
            .find(|blocker| blocker.service_id == 8)
            .expect("the control-plane cache is blocked for workers");
        assert!(!cache.blocks_control_plane_replica());
    }

    /// Each placement records exactly the internal names its map was
    /// rewritten to, so the host creating a replica can refuse it while its
    /// cluster resolver is down: a worker replica names both services, a
    /// control-plane replica only the one on a worker, and a blocked or
    /// unreferenced service names nothing.
    #[test]
    fn each_placement_records_the_internal_names_it_was_rewritten_to() {
        let local = env_with_db_and_cache();
        let plan = plan_linked_service_addresses(
            &local,
            &[link(Some("orders-db.temps.local"), true), redis_link(None)],
            true,
        );
        assert_eq!(
            plan.cluster_dns_hosts.worker,
            vec!["orders-db.temps.local", "cache.temps.local"]
        );
        assert_eq!(
            plan.cluster_dns_hosts.control_plane,
            vec!["orders-db.temps.local"]
        );

        let only_local = plan_linked_service_addresses(&local, &[redis_link(None)], true);
        assert!(only_local.cluster_dns_hosts.control_plane.is_empty());

        let blocked = plan_linked_service_addresses(
            &local,
            &[link(Some("orders-db.temps.local"), true), redis_link(None)],
            false,
        );
        assert!(blocked.cluster_dns_hosts.is_empty());

        let unreferenced =
            plan_linked_service_addresses(&linked_env_vars(), &[redis_link(Some(4))], true);
        assert!(unreferenced.cluster_dns_hosts.is_empty());
    }

    /// A linked service no variable references can't break a replica, so it
    /// neither rewrites nor blocks anything.
    #[test]
    fn an_unreferenced_linked_service_changes_nothing() {
        let local = linked_env_vars();
        let plan = plan_linked_service_addresses(&local, &[redis_link(Some(4))], false);

        assert_eq!(plan.control_plane, local);
        assert_eq!(plan.worker, local);
        assert!(plan.blockers.is_empty());
    }

    #[test]
    fn rewrite_target_is_the_fqdn_when_dns_is_enabled_and_published() {
        assert_eq!(
            cross_node_rewrite_target(&link(Some("orders-db.temps.local"), true), true),
            Ok("orders-db.temps.local".to_string())
        );
    }

    #[test]
    fn rewrite_target_is_blocked_when_cluster_dns_is_disabled() {
        assert_eq!(
            cross_node_rewrite_target(&link(Some("orders-db.temps.local"), true), false),
            Err(temps_providers::CrossNodeBlockReason::ClusterDnsDisabled)
        );
    }

    #[test]
    fn rewrite_target_is_blocked_when_no_record_is_published() {
        assert_eq!(
            cross_node_rewrite_target(&link(Some("orders-db.temps.local"), false), true),
            Err(temps_providers::CrossNodeBlockReason::DnsRecordMissing)
        );
    }

    #[test]
    fn rewrite_target_is_blocked_when_the_service_has_no_dns_name() {
        assert_eq!(
            cross_node_rewrite_target(&link(None, true), true),
            Err(temps_providers::CrossNodeBlockReason::NoDnsName)
        );
    }
}
