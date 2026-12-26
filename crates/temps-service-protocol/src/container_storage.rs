// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Where a service container keeps PostgreSQL's data, as facts read from
//! `docker inspect`: the effective data directory and the mounts. Whether a
//! new container would see that data follows from these two, never from the
//! image's name.

use bollard::models::ContainerInspectResponse;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The parts of `docker inspect` that say where a container's data is.
///
/// One environment variable, `PGDATA`, and the mounts. The rest of the
/// environment holds the service's credentials and never leaves the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ContainerStorage {
    /// PostgreSQL's data directory: `PGDATA` (Docker merges the image's own
    /// into the container's environment), or the directory the server's
    /// command line names instead. Absent when the container sets no
    /// `PGDATA`: where its data is cannot be told then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
    #[serde(default)]
    pub mounts: Vec<ContainerMount>,
}

/// One mount of a container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ContainerMount {
    /// Docker's mount type: "volume", "bind", "tmpfs" and so on.
    pub kind: String,
    /// The volume's name; absent for a mount that is not a volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Where it is mounted in the container.
    pub destination: String,
}

impl ContainerStorage {
    pub fn from_inspect(info: &ContainerInspectResponse) -> Self {
        let config = info.config.as_ref();
        let env = config.and_then(|config| config.env.as_deref());
        let cmd = config.and_then(|config| config.cmd.as_deref());
        // The command line counts only for a container that sets PGDATA, so
        // no other engine's arguments are ever read as a directory.
        let data_dir = pgdata(env.unwrap_or_default())
            .map(|pgdata| postgres_command_data_dir(cmd.unwrap_or_default()).unwrap_or(pgdata));
        let mounts = info
            .mounts
            .iter()
            .flatten()
            .filter_map(|mount| {
                Some(ContainerMount {
                    kind: mount.typ.clone().unwrap_or_default(),
                    volume: mount.name.clone().filter(|name| !name.is_empty()),
                    destination: mount.destination.clone()?,
                })
            })
            .collect();
        Self { data_dir, mounts }
    }
}

/// `PGDATA` in a container's environment, when it is an absolute path.
fn pgdata(env: &[String]) -> Option<String> {
    env.iter()
        .rev()
        .find_map(|entry| entry.strip_prefix("PGDATA="))
        .filter(|path| path.starts_with('/'))
        .map(str::to_string)
}

/// A data directory given on a PostgreSQL command line, which outranks
/// `PGDATA`: `-D dir`, `-Ddir`, `--pgdata=dir`, `-c data_directory=dir`.
pub fn postgres_command_data_dir(cmd: &[String]) -> Option<String> {
    let mut found = None;
    let mut iter = cmd.iter().peekable();
    while let Some(arg) = iter.next() {
        let value = if arg == "-D" || arg == "--pgdata" {
            iter.next().cloned()
        } else if let Some(v) = arg.strip_prefix("--pgdata=") {
            Some(v.to_string())
        } else if let Some(v) = arg.strip_prefix("-D").filter(|v| !v.is_empty()) {
            Some(v.to_string())
        } else if arg == "-c" {
            iter.peek()
                .and_then(|next| next.strip_prefix("data_directory="))
                .map(|v| v.trim_matches(['\'', '"']).to_string())
        } else {
            arg.strip_prefix("--data_directory=")
                .or_else(|| arg.strip_prefix("--data-directory="))
                .map(|v| v.to_string())
        };
        if let Some(v) = value.filter(|v| v.starts_with('/')) {
            // The last occurrence wins, as it does for PostgreSQL.
            found = Some(v);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceContainerRuntime;

    fn inspect(env: &[&str], cmd: &[&str], mounts: serde_json::Value) -> ContainerInspectResponse {
        serde_json::from_value(serde_json::json!({
            "Config": {"Env": env, "Cmd": cmd},
            "Mounts": mounts,
        }))
        .expect("an inspect response")
    }

    #[test]
    fn the_data_directory_and_the_mounts_are_reported() {
        let storage = ContainerStorage::from_inspect(&inspect(
            &["PGDATA=/var/lib/postgresql/data"],
            &["postgres", "-c", "max_connections=100"],
            serde_json::json!([
                {"Type": "volume", "Name": "postgres-orders-db_data", "Destination": "/var/lib/postgresql"},
                {"Type": "bind", "Source": "/srv/private/init", "Destination": "/init"},
            ]),
        ));
        assert_eq!(
            storage,
            ContainerStorage {
                data_dir: Some("/var/lib/postgresql/data".to_string()),
                mounts: vec![
                    ContainerMount {
                        kind: "volume".to_string(),
                        volume: Some("postgres-orders-db_data".to_string()),
                        destination: "/var/lib/postgresql".to_string(),
                    },
                    ContainerMount {
                        kind: "bind".to_string(),
                        volume: None,
                        destination: "/init".to_string(),
                    },
                ],
            }
        );
    }

    #[test]
    fn a_directory_on_the_command_line_outranks_pgdata() {
        let storage = ContainerStorage::from_inspect(&inspect(
            &["PGDATA=/var/lib/postgresql/18/docker"],
            &["postgres", "-D", "/elsewhere"],
            serde_json::json!([]),
        ));
        assert_eq!(storage.data_dir.as_deref(), Some("/elsewhere"));
    }

    /// No other engine's arguments or variables are read as a directory.
    #[test]
    fn a_container_without_pgdata_reports_no_data_directory() {
        for env in [
            &["REDIS_PASSWORD=x"][..],
            &["PGDATA="],
            &["PGDATA=relative"],
        ] {
            let storage = ContainerStorage::from_inspect(&inspect(
                env,
                &["server", "-D/looks-like-a-path"],
                serde_json::json!([]),
            ));
            assert_eq!(storage.data_dir, None, "{env:?}");
        }
    }

    /// What a worker sends about a container holds its data directory and
    /// its mounts, and nothing else of its environment, command or host.
    #[test]
    fn nothing_else_of_the_environment_leaves_the_node() {
        let runtime = ServiceContainerRuntime::from_inspect(&inspect(
            &[
                "POSTGRES_PASSWORD=hunter2",
                "PGPASSWORD=hunter3",
                "PGDATA_OLD=/hunter4",
                "PGDATA=/var/lib/postgresql/18/docker",
                "AWS_SECRET_ACCESS_KEY=hunter5",
            ],
            &["postgres", "-c", "primary_conninfo=password=hunter6"],
            serde_json::json!([
                {"Type": "bind", "Source": "/srv/hunter7", "Destination": "/init"},
            ]),
        ));
        let wire = serde_json::to_string(&runtime).expect("serialize");
        assert!(wire.contains("/var/lib/postgresql/18/docker"), "{wire}");
        for text in [wire, format!("{runtime:?}")] {
            assert!(!text.contains("hunter"), "{text}");
        }
    }

    /// An agent from before this field sends none, which is not the same as
    /// a container without mounts; and a control plane from before it reads
    /// what a new agent sends.
    #[test]
    fn the_storage_is_optional_in_both_directions() {
        let old: ServiceContainerRuntime =
            serde_json::from_str(r#"{"found":true,"dns":{"servers":[],"search":[]}}"#)
                .expect("an older agent's runtime parses");
        assert_eq!(old.storage, None);
        let wire = serde_json::to_value(&old).expect("serialize");
        assert!(wire.get("storage").is_none(), "{wire}");

        #[derive(serde::Deserialize)]
        struct OlderControlPlane {
            found: bool,
        }
        let new = ServiceContainerRuntime::from_inspect(&inspect(
            &["PGDATA=/data"],
            &[],
            serde_json::json!([]),
        ));
        assert!(new.storage.is_some());
        let wire = serde_json::to_string(&new).expect("serialize");
        let read: OlderControlPlane = serde_json::from_str(&wire).expect("still parses");
        assert!(read.found);
    }
}
