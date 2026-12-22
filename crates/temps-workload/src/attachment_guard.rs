// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a worker lets the control plane attach a container to.
//!
//! A worker creates containers the control plane describes, and part of the
//! description is raw Docker input: a volume source and a network mode.
//! Every caller asks for named volumes and the Temps networks, so the worker
//! accepts those and refuses the rest, a path of the machine or a shared
//! namespace, whether or not it has a host policy file (ADR-135 §5).
//!
//! The two host paths a worker does bind, a container's secret files and
//! the socket of an ADR-045 project, are added by the worker itself and
//! never pass through here.

use crate::{Attachments, SecurityProfile};

/// The longest volume name accepted. Docker keeps a volume in a directory
/// of that name, which the filesystem limits to 255 bytes.
const MAX_VOLUME_NAME: usize = 255;

/// Why a worker did not attach a container the way it was asked to.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttachmentRefused {
    #[error(
        "container '{container}' asks to mount '{source_name}', which is not the name of a Docker \
         volume; this machine mounts named volumes only, never a path of the host"
    )]
    NotANamedVolume {
        container: String,
        source_name: String,
    },
    #[error(
        "container '{container}' asks to mount volume '{volume}' at '{target}', which is not an \
         absolute path inside the container"
    )]
    InvalidTarget {
        container: String,
        volume: String,
        target: String,
    },
    #[error(
        "container '{container}' asks to mount volume '{volume}' with the options '{options}'; \
         only 'ro' and 'rw' are accepted"
    )]
    InvalidOptions {
        container: String,
        volume: String,
        options: String,
    },
    #[error(
        "container '{container}' asks to join '{network}', which is not a network Temps manages \
         on this machine (it manages {managed}); the host's network and another container's are \
         never shared"
    )]
    UnmanagedNetwork {
        container: String,
        network: String,
        managed: String,
    },
    #[error(
        "container '{container}' asks for the Docker socket, which this machine grants only \
         through its own configuration"
    )]
    DockerSocket { container: String },
}

/// The rules for one container, on a machine where Temps manages `networks`.
#[derive(Debug, Clone, Copy)]
pub struct AttachmentGuard<'a> {
    container: &'a str,
    networks: &'a [String],
}

impl<'a> AttachmentGuard<'a> {
    pub fn new(container: &'a str, networks: &'a [String]) -> Self {
        Self {
            container,
            networks,
        }
    }

    /// `source` must be a volume name Docker cannot read as a path.
    pub fn volume(&self, source: &str) -> Result<(), AttachmentRefused> {
        if is_volume_name(source) {
            return Ok(());
        }
        Err(AttachmentRefused::NotANamedVolume {
            container: self.container.to_string(),
            source_name: source.to_string(),
        })
    }

    /// `source` mounted at `target`, both as they go into a Docker bind.
    pub fn mount(&self, source: &str, target: &str) -> Result<(), AttachmentRefused> {
        self.volume(source)?;
        // A ':' would let the target smuggle in mount options.
        if !target.starts_with('/') || target.contains([':', '\0']) {
            return Err(AttachmentRefused::InvalidTarget {
                container: self.container.to_string(),
                volume: source.to_string(),
                target: target.to_string(),
            });
        }
        Ok(())
    }

    /// A whole Docker bind, `<volume>:<target>[:ro|:rw]`.
    pub fn bind(&self, bind: &str) -> Result<(), AttachmentRefused> {
        let mut parts = bind.splitn(3, ':');
        let source = parts.next().unwrap_or_default();
        self.mount(source, parts.next().unwrap_or_default())?;
        match parts.next() {
            None | Some("ro") | Some("rw") => Ok(()),
            Some(options) => Err(AttachmentRefused::InvalidOptions {
                container: self.container.to_string(),
                volume: source.to_string(),
                options: options.to_string(),
            }),
        }
    }

    /// `None` is Docker's default bridge, which shares nothing with the host.
    pub fn network(&self, network: Option<&str>) -> Result<(), AttachmentRefused> {
        let Some(network) = network else {
            return Ok(());
        };
        // `host`, `container:<id>` and `ns:<path>` are refused whatever the
        // machine calls its own networks.
        if !is_namespace_mode(network) && self.networks.iter().any(|name| name == network) {
            return Ok(());
        }
        Err(AttachmentRefused::UnmanagedNetwork {
            container: self.container.to_string(),
            network: network.to_string(),
            managed: if self.networks.is_empty() {
                "none".to_string()
            } else {
                self.networks.join(", ")
            },
        })
    }

    /// Everything an instance of the state stream attaches to.
    pub fn attachments(
        &self,
        security: SecurityProfile,
        attach: &Attachments,
    ) -> Result<(), AttachmentRefused> {
        if security == SecurityProfile::HostPrivileged {
            return Err(AttachmentRefused::DockerSocket {
                container: self.container.to_string(),
            });
        }
        for bind in &attach.volumes {
            self.bind(bind)?;
        }
        self.network(attach.network.primary.as_deref())?;
        for network in attach
            .network
            .required
            .iter()
            .chain(attach.network.optional.iter())
        {
            self.network(Some(network))?;
        }
        Ok(())
    }
}

fn is_namespace_mode(network: &str) -> bool {
    network.eq_ignore_ascii_case("host") || network.contains(':')
}

/// Docker's own rule for a volume name: `[a-zA-Z0-9][a-zA-Z0-9_.-]*`.
/// Anything else in a bind's source is a path.
fn is_volume_name(name: &str) -> bool {
    name.len() <= MAX_VOLUME_NAME
        && name
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetworkAttachment;

    fn managed() -> Vec<String> {
        vec!["temps-app-network".to_string(), "temps0".to_string()]
    }

    #[test]
    fn a_host_path_is_never_a_volume() {
        let networks = managed();
        let guard = AttachmentGuard::new("db", &networks);
        for source in [
            "/",
            "/etc",
            "/var/run/docker.sock",
            "//",
            ".",
            "..",
            "./data",
            "../data",
            "~",
            "~/data",
            "data/../../etc",
            "C:\\",
            "",
            " /",
            "data\0",
            "a:b",
        ] {
            assert!(guard.volume(source).is_err(), "{source:?}");
            assert!(guard.mount(source, "/data").is_err(), "{source:?}");
            assert!(
                guard.bind(&format!("{source}:/data")).is_err(),
                "{source:?}"
            );
        }
        assert!(guard.volume(&"a".repeat(256)).is_err());
        for name in [
            "postgres-orders_data",
            "temps-vol-environment-3-uploads",
            "a",
            "0.1",
        ] {
            assert_eq!(guard.volume(name), Ok(()), "{name}");
        }
    }

    #[test]
    fn a_target_cannot_carry_options_and_a_bind_takes_only_read_modes() {
        let networks = managed();
        let guard = AttachmentGuard::new("db", &networks);
        assert!(guard.mount("data", "/data:rshared").is_err());
        assert!(guard.mount("data", "data").is_err());
        assert!(guard.mount("data", "").is_err());
        for bind in [
            "data",
            "data:",
            "data:/data:rshared",
            "data:/data:ro:z",
            ":/data",
        ] {
            assert!(guard.bind(bind).is_err(), "{bind}");
        }
        for bind in ["data:/data", "data:/data:ro", "data:/data:rw"] {
            assert_eq!(guard.bind(bind), Ok(()), "{bind}");
        }
    }

    #[test]
    fn only_the_machines_own_temps_networks_are_joined() {
        let networks = managed();
        let guard = AttachmentGuard::new("db", &networks);
        for network in [
            "host",
            "HOST",
            "container:abc",
            "container:temps-proxy",
            "ns:/proc/1/ns/net",
            "bridge",
            "none",
            "someone-elses",
            "",
        ] {
            let error = guard.network(Some(network)).expect_err(network);
            assert!(error.to_string().contains("temps-app-network"), "{error}");
        }
        assert_eq!(guard.network(None), Ok(()));
        assert_eq!(guard.network(Some("temps-app-network")), Ok(()));
        assert_eq!(guard.network(Some("temps0")), Ok(()));

        // A machine told to call its own network `host` still never shares it.
        let host = ["host".to_string()];
        assert!(AttachmentGuard::new("db", &host)
            .network(Some("host"))
            .is_err());
        // Nothing configured: nothing named is joined.
        assert!(AttachmentGuard::new("db", &[])
            .network(Some("temps-app-network"))
            .is_err());
    }

    #[test]
    fn every_part_of_an_instances_attachments_is_checked() {
        let networks = managed();
        let guard = AttachmentGuard::new("web", &networks);
        let fine = Attachments {
            network: NetworkAttachment {
                primary: Some("temps-app-network".into()),
                required: vec!["temps0".into()],
                ..Default::default()
            },
            volumes: vec!["uploads:/srv/uploads".into(), "cache:/cache:ro".into()],
        };
        let trusted = SecurityProfile::Trusted;
        assert_eq!(guard.attachments(trusted, &fine), Ok(()));
        assert!(guard
            .attachments(SecurityProfile::HostPrivileged, &fine)
            .is_err());

        let broken: [fn(&mut Attachments); 4] = [
            |a| a.volumes.push("/:/host".into()),
            |a| a.network.primary = Some("host".into()),
            |a| a.network.required.push("host".into()),
            |a| a.network.optional.push("container:x".into()),
        ];
        for breaks in broken {
            let mut attach = fine.clone();
            breaks(&mut attach);
            assert!(guard.attachments(trusted, &attach).is_err(), "{attach:?}");
        }
    }
}
