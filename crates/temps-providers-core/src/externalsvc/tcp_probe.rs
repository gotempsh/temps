// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a container can open a TCP connection to an endpoint, asked from
//! inside that container.
//!
//! An S3 client that runs in a database container (WAL-G, mariabackup, ...)
//! reaches its target from the container's network, not the host's. A host
//! that reaches an object store can still have containers that cannot: the
//! WireGuard mesh lockdown drops a container's new connection to another
//! node's mesh address. So a reachability check means something only when it
//! runs where the client runs.
//!
//! The probe opens one connection with bash's `/dev/tcp`, or `nc -z` when the
//! image has no bash, under `timeout`. The host and port reach the shell as
//! environment variables, never spliced into the script.

use temps_core::s3_endpoint::S3Endpoint;

/// How long the probe waits for a connection. A target that does not accept
/// a TCP connection in this time will not take a backup either.
pub const CONNECT_PROBE_TIMEOUT_SECS: u64 = 10;

/// Variable the probe reads the host from.
pub const PROBE_HOST_VAR: &str = "TEMPS_PROBE_HOST";
/// Variable the probe reads the port from.
pub const PROBE_PORT_VAR: &str = "TEMPS_PROBE_PORT";

/// Exit status of the probe when the image has neither bash nor nc.
pub const PROBE_UNAVAILABLE_EXIT: i64 = 127;
/// Exit status `timeout` reports when the connection did not complete.
pub const PROBE_TIMED_OUT_EXIT: i64 = 124;

/// The host and port a client connects to for `endpoint` (a stored S3
/// endpoint, with or without a scheme), or `None` when it cannot be parsed.
pub fn endpoint_host_port(endpoint: &str) -> Option<(String, u16)> {
    let parsed = S3Endpoint::parse(endpoint, None).ok()?;
    Some((parsed.host().to_string(), parsed.effective_port()))
}

/// The probe's environment for `host` and `port`, as `KEY=VALUE` lines.
pub fn probe_env(host: &str, port: u16) -> Vec<String> {
    vec![
        format!("{PROBE_HOST_VAR}={host}"),
        format!("{PROBE_PORT_VAR}={port}"),
    ]
}

/// Shell that tries one connection to `$TEMPS_PROBE_HOST:$TEMPS_PROBE_PORT`
/// and leaves its exit status in `$reach`: 0 connected,
/// [`PROBE_TIMED_OUT_EXIT`] no answer in time, [`PROBE_UNAVAILABLE_EXIT`]
/// nothing to probe with, anything else refused or not resolved (its error
/// is printed).
///
/// An `nc` built without `-z` (some BusyBox builds) answers with its usage
/// and a non-zero status; that is nothing to probe with, not a refusal.
pub fn connect_probe_fragment(timeout_secs: u64) -> String {
    format!(
        "if command -v bash >/dev/null 2>&1; then \
           timeout {timeout_secs} bash -c 'exec 3<>\"/dev/tcp/${PROBE_HOST_VAR}/${PROBE_PORT_VAR}\"' 2>&1; reach=$?; \
         elif command -v nc >/dev/null 2>&1; then \
           probe_out=$(timeout {timeout_secs} nc -z -w {timeout_secs} \"${PROBE_HOST_VAR}\" \"${PROBE_PORT_VAR}\" 2>&1); reach=$?; \
           if [ \"$reach\" -ne 0 ]; then case \"$probe_out\" in \
             *'invalid option'*|*'unrecognized option'*|*'illegal option'*|*'Usage:'*|*'usage:'*) reach={PROBE_UNAVAILABLE_EXIT};; \
           esac; fi; \
           if [ -n \"$probe_out\" ]; then printf '%s\\n' \"$probe_out\"; fi; \
         else reach={PROBE_UNAVAILABLE_EXIT}; fi;"
    )
}

/// A whole script running only the probe: exits with `$reach`.
pub fn connect_probe_script(timeout_secs: u64) -> String {
    format!("{} exit $reach", connect_probe_fragment(timeout_secs))
}

/// What one probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectProbe {
    Connected,
    /// No connection within the timeout: filtered, dropped or not listening
    /// behind a firewall that drops.
    TimedOut {
        timeout_secs: u64,
    },
    /// Refused, or the name did not resolve; `detail` is the shell's error.
    Failed {
        detail: String,
    },
    /// The image has neither bash nor nc, so nothing was checked.
    Unavailable,
}

impl ConnectProbe {
    /// Read the probe's exit status and output.
    pub fn from_exit(exit_code: i64, output: &str, timeout_secs: u64) -> Self {
        match exit_code {
            0 => Self::Connected,
            PROBE_TIMED_OUT_EXIT => Self::TimedOut { timeout_secs },
            PROBE_UNAVAILABLE_EXIT => Self::Unavailable,
            code => {
                let detail = output
                    .lines()
                    .map(str::trim)
                    .rfind(|line| !line.is_empty())
                    .unwrap_or("")
                    .to_string();
                Self::Failed {
                    detail: if detail.is_empty() {
                        format!("exit status {code}")
                    } else {
                        detail
                    },
                }
            }
        }
    }

    /// Whether the target is known not to accept a connection.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Self::TimedOut { .. } | Self::Failed { .. })
    }

    /// One sentence about what was found for `host:port`.
    pub fn describe(&self, host: &str, port: u16) -> String {
        let target = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        match self {
            Self::Connected => format!("a TCP connection to {target} opened"),
            Self::TimedOut { timeout_secs } => format!(
                "no TCP connection to {target} within {timeout_secs} seconds (dropped by a \
                 firewall, or nothing listening)"
            ),
            Self::Failed { detail } => {
                format!("could not open a TCP connection to {target}: {detail}")
            }
            Self::Unavailable => format!(
                "the connection to {target} was not checked: the container has neither bash nor nc"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_port_come_from_the_stored_endpoint() {
        assert_eq!(
            endpoint_host_port("http://storage.temps.local:9000"),
            Some(("storage.temps.local".to_string(), 9000))
        );
        assert_eq!(
            endpoint_host_port("https://s3.example.com"),
            Some(("s3.example.com".to_string(), 443))
        );
        assert_eq!(
            endpoint_host_port("10.0.0.5:9000"),
            Some(("10.0.0.5".to_string(), 9000))
        );
        assert_eq!(
            endpoint_host_port("http://[fd00::5]:9000"),
            Some(("fd00::5".to_string(), 9000))
        );
        assert_eq!(endpoint_host_port(""), None);
    }

    #[test]
    fn the_target_reaches_the_shell_as_variables_only() {
        let script = connect_probe_script(CONNECT_PROBE_TIMEOUT_SECS);
        assert!(script.contains("$TEMPS_PROBE_HOST"), "{script}");
        assert!(script.contains("timeout 10 bash"), "{script}");
        assert!(script.ends_with("exit $reach"), "{script}");
        assert_eq!(
            probe_env("storage.temps.local", 9000),
            vec![
                "TEMPS_PROBE_HOST=storage.temps.local".to_string(),
                "TEMPS_PROBE_PORT=9000".to_string()
            ]
        );
    }

    #[test]
    fn exit_statuses_read_as_what_the_probe_found() {
        assert_eq!(ConnectProbe::from_exit(0, "", 10), ConnectProbe::Connected);
        assert_eq!(
            ConnectProbe::from_exit(124, "", 10),
            ConnectProbe::TimedOut { timeout_secs: 10 }
        );
        assert_eq!(
            ConnectProbe::from_exit(127, "", 10),
            ConnectProbe::Unavailable
        );
        let refused = ConnectProbe::from_exit(
            1,
            "bash: connect: Connection refused\nbash: line 1: /dev/tcp/h/1: Connection refused\n",
            10,
        );
        assert_eq!(
            refused,
            ConnectProbe::Failed {
                detail: "bash: line 1: /dev/tcp/h/1: Connection refused".to_string()
            }
        );
        assert!(refused.is_unreachable());
        assert!(!ConnectProbe::Unavailable.is_unreachable());
        assert_eq!(
            ConnectProbe::from_exit(2, "  \n", 10),
            ConnectProbe::Failed {
                detail: "exit status 2".to_string()
            }
        );
    }

    #[test]
    fn descriptions_name_the_target() {
        assert_eq!(
            ConnectProbe::TimedOut { timeout_secs: 10 }.describe("10.0.0.5", 9000),
            "no TCP connection to 10.0.0.5:9000 within 10 seconds (dropped by a firewall, or \
             nothing listening)"
        );
        assert!(ConnectProbe::Connected
            .describe("fd00::5", 9000)
            .contains("[fd00::5]:9000"));
    }

    /// Run the probe script in `sh` against `127.0.0.1:port`, with `path`
    /// as `PATH` when given. `None` when this host cannot run it.
    fn run_probe(port: u16, path: Option<&std::path::Path>) -> Option<ConnectProbe> {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(connect_probe_script(2))
            .env(PROBE_HOST_VAR, "127.0.0.1")
            .env(PROBE_PORT_VAR, port.to_string());
        if let Some(path) = path {
            command.env("PATH", path);
        }
        let output = command.output().ok()?;
        let code = i64::from(output.status.code().unwrap_or(-1));
        let text = String::from_utf8_lossy(&output.stdout).to_string()
            + &String::from_utf8_lossy(&output.stderr);
        Some(ConnectProbe::from_exit(code, &text, 2))
    }

    /// A port something listens on is reported as connected, so the probe
    /// cannot fail every backup by mistake.
    #[test]
    fn an_open_port_is_reported_as_connected() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let Some(probe) = run_probe(port, None) else {
            eprintln!("skipping: no /bin/sh on this host");
            return;
        };
        if probe == ConnectProbe::Unavailable {
            eprintln!("skipping: no timeout, bash or nc on this host");
            return;
        }
        assert_eq!(probe, ConnectProbe::Connected);
        drop(listener);
    }

    /// An `nc` without `-z` prints its usage and fails: the image has nothing
    /// to probe with, which must not read as the target refusing.
    #[test]
    fn an_nc_without_z_is_nothing_to_probe_with() {
        let dir = std::env::temp_dir().join(format!(
            "temps-probe-nc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let script = |name: &str, body: &str| {
            use std::os::unix::fs::PermissionsExt;
            let file = dir.join(name);
            std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).expect("write");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        };
        // No bash on this PATH, a `timeout` that just runs its command, and a
        // BusyBox-like `nc` that rejects `-z`.
        script("timeout", "shift; exec \"$@\"");
        script(
            "nc",
            "echo \"nc: invalid option -- 'z'\" >&2; echo 'Usage: nc [OPTIONS] HOST PORT' >&2; exit 1",
        );
        let probe = run_probe(1, Some(&dir));
        std::fs::remove_dir_all(&dir).ok();
        let Some(probe) = probe else {
            eprintln!("skipping: no /bin/sh on this host");
            return;
        };
        assert_eq!(probe, ConnectProbe::Unavailable);
    }

    /// The probe runs for real in a shell when one is available here: an
    /// unused local port is refused, never reported as connected.
    #[test]
    fn a_closed_port_is_not_reported_as_connected() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let Ok(output) = std::process::Command::new("sh")
            .arg("-c")
            .arg(connect_probe_script(2))
            .env(PROBE_HOST_VAR, "127.0.0.1")
            .env(PROBE_PORT_VAR, port.to_string())
            .output()
        else {
            eprintln!("skipping: no sh on this host");
            return;
        };
        let code = i64::from(output.status.code().unwrap_or(-1));
        let text = String::from_utf8_lossy(&output.stdout).to_string()
            + &String::from_utf8_lossy(&output.stderr);
        let probe = ConnectProbe::from_exit(code, &text, 2);
        assert_ne!(probe, ConnectProbe::Connected, "{text}");
    }
}
