// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pointing the control-plane addresses a deployment received at the
//! control plane's private address, for a replica that runs on a worker.

/// Host names that reach the control plane only from its own machine: on a
/// worker they name the worker itself. `host.docker.internal` is what a
/// deployment on the control plane uses when no external URL is reachable.
const CONTROL_PLANE_LOCAL_HOSTS: [&str; 3] = ["host.docker.internal", "localhost", "127.0.0.1"];

/// `value` with its URL host replaced by `private_address` when that host is
/// exactly one of [`CONTROL_PLANE_LOCAL_HOSTS`]; `None` otherwise. Only the
/// host changes: scheme, user info (a DSN's key), port, path and query are
/// kept as written, so `localhost.example.com` or a path that mentions
/// `localhost` is never touched.
pub(super) fn with_private_host(value: &str, private_address: &str) -> Option<String> {
    let authority_start = value.find("://")? + 3;
    let authority_len = value[authority_start..]
        .find(['/', '?', '#'])
        .unwrap_or(value.len() - authority_start);
    let authority = &value[authority_start..authority_start + authority_len];
    let host_start = authority_start + authority.rfind('@').map_or(0, |at| at + 1);
    let host_and_port = &value[host_start..authority_start + authority_len];
    let host_len = host_and_port.find(':').unwrap_or(host_and_port.len());
    let host = &host_and_port[..host_len];
    if !CONTROL_PLANE_LOCAL_HOSTS
        .iter()
        .any(|local| host.eq_ignore_ascii_case(local))
    {
        return None;
    }
    Some(format!(
        "{}{}{}",
        &value[..host_start],
        authority_host(private_address),
        &value[host_start + host_len..]
    ))
}

/// `address` as the host part of a URL authority: an IPv6 literal goes in
/// brackets (`fd00::2` becomes `[fd00::2]`), anything else as it is.
fn authority_host(address: &str) -> std::borrow::Cow<'_, str> {
    match address.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(v6)) => std::borrow::Cow::Owned(format!("[{v6}]")),
        _ => std::borrow::Cow::Borrowed(address),
    }
}

/// Point the control-plane addresses a deployment received at
/// `private_address` for a replica running on a worker node.
///
/// `TEMPS_API_URL`, the OTLP endpoint and the server-side
/// `SENTRY_DSN` are each rewritten when their host is a local-only name for
/// the control plane (a loopback address, or the container-host name chosen
/// when no reachable external URL exists). Reachable public URLs, including
/// ones whose name merely contains a local name, are left as they are.
pub(super) fn rewrite_control_plane_addresses_for_worker(
    variables: &mut std::collections::HashMap<String, String>,
    private_address: &str,
) {
    for key in ["TEMPS_API_URL", "OTEL_EXPORTER_OTLP_ENDPOINT", "SENTRY_DSN"] {
        if let Some(rewritten) = variables
            .get(key)
            .and_then(|value| with_private_host(value, private_address))
        {
            variables.insert(key.to_string(), rewritten);
        }
    }
}
