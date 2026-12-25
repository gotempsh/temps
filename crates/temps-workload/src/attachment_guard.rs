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
//!
//! A control plane names the app network as it calls its own, and a worker
//! may call its own differently: a Compose install and a standalone worker
//! do. A request for the app network, under any name Temps ships for it
//! ([`APP_NETWORK_NAMES`]), is therefore joined to this machine's own app
//! network, never to a network of the requested name. Any other name is not
//! a request for the app network and is refused.

use crate::{Attachments, SecurityProfile};

/// Every name Temps ships for the app network: the binary's default, the
/// Compose files' and the one `temps start` gives a local server
/// (`TEMPS_NETWORK_NAME`). A worker reads any of them as "the
/// app network" and joins its own, whatever that one is called here.
pub const APP_NETWORK_NAMES: [&str; 3] =
    ["temps-app-network", "temps-docker-workloads", "temps-local"];

/// The Docker networks Temps manages on one machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedNetworks {
    /// The app network, under the name this machine gives it.
    pub app: Option<String>,
    /// The others: the overlay.
    pub others: Vec<String>,
}

impl ManagedNetworks {
    /// A machine whose app network is `app`, with `others` beside it.
    pub fn new(app: impl Into<String>, others: impl IntoIterator<Item = String>) -> Self {
        Self {
            app: Some(app.into()),
            others: others.into_iter().collect(),
        }
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        self.app
            .as_deref()
            .into_iter()
            .chain(self.others.iter().map(String::as_str))
    }
}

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
    networks: &'a ManagedNetworks,
}

impl<'a> AttachmentGuard<'a> {
    pub fn new(container: &'a str, networks: &'a ManagedNetworks) -> Self {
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

    /// The network to join for `network`. `None` is Docker's default bridge,
    /// which shares nothing with the host.
    ///
    /// A network this machine manages is joined under its own name. The app
    /// network under another of the names Temps ships for it is this
    /// machine's own app network: the name the control plane used is never
    /// what is joined.
    pub fn network(&self, network: Option<&str>) -> Result<Option<String>, AttachmentRefused> {
        let Some(network) = network else {
            return Ok(None);
        };
        // `host`, `container:<id>` and `ns:<path>` are refused whatever the
        // machine calls its own networks.
        if !is_namespace_mode(network) {
            if self.networks.names().any(|name| name == network) {
                return Ok(Some(network.to_string()));
            }
            if let Some(app) = self
                .networks
                .app
                .as_deref()
                .filter(|app| !is_namespace_mode(app) && APP_NETWORK_NAMES.contains(&network))
            {
                return Ok(Some(app.to_string()));
            }
        }
        let managed = self.networks.names().collect::<Vec<_>>();
        Err(AttachmentRefused::UnmanagedNetwork {
            container: self.container.to_string(),
            network: network.to_string(),
            managed: if managed.is_empty() {
                "none".to_string()
            } else {
                managed.join(", ")
            },
        })
    }

    /// Everything an instance of the state stream attaches to, with each
    /// network as this machine joins it (see [`Self::network`]).
    pub fn attachments(
        &self,
        security: SecurityProfile,
        attach: &Attachments,
    ) -> Result<Attachments, AttachmentRefused> {
        if security == SecurityProfile::HostPrivileged {
            return Err(AttachmentRefused::DockerSocket {
                container: self.container.to_string(),
            });
        }
        for bind in &attach.volumes {
            self.bind(bind)?;
        }
        let mut resolved = attach.clone();
        resolved.network.primary = self.network(attach.network.primary.as_deref())?;
        for network in resolved
            .network
            .required
            .iter_mut()
            .chain(resolved.network.optional.iter_mut())
        {
            if let Some(joined) = self.network(Some(network))? {
                *network = joined;
            }
        }
        Ok(resolved)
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

    fn managed() -> ManagedNetworks {
        ManagedNetworks::new("temps-app-network", ["temps0".to_string()])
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
        assert_eq!(guard.network(None), Ok(None));
        assert_eq!(
            guard.network(Some("temps-app-network")),
            Ok(Some("temps-app-network".to_string()))
        );
        assert_eq!(
            guard.network(Some("temps0")),
            Ok(Some("temps0".to_string()))
        );

        // A machine told to call its own network `host` still never shares it.
        let host = ManagedNetworks::new("host", []);
        let guard = AttachmentGuard::new("db", &host);
        assert!(guard.network(Some("host")).is_err());
        assert!(guard.network(Some("temps-app-network")).is_err());
        // Nothing configured: nothing named is joined.
        let none = ManagedNetworks::default();
        assert!(AttachmentGuard::new("db", &none)
            .network(Some("temps-app-network"))
            .is_err());
    }

    /// A control plane names the app network as it calls its own. A machine
    /// that calls its own differently joins its own, under every name Temps
    /// ships for the app network, and never a network of the requested name.
    #[test]
    fn the_app_network_under_another_shipped_name_is_this_machines_own() {
        for (own, asked) in [
            ("temps-app-network", "temps-docker-workloads"),
            ("temps-docker-workloads", "temps-app-network"),
            ("custom-app", "temps-app-network"),
            ("custom-app", "temps-docker-workloads"),
        ] {
            let networks = ManagedNetworks::new(own, ["temps0".to_string()]);
            let guard = AttachmentGuard::new("db", &networks);
            assert_eq!(
                guard.network(Some(asked)),
                Ok(Some(own.to_string())),
                "{asked} on a machine whose app network is {own}"
            );
        }

        // A name Temps does not ship is not a request for the app network,
        // on any machine: not another machine's custom name, and not the
        // overlay under another name.
        let networks = ManagedNetworks::new("temps-app-network", ["temps0".to_string()]);
        let guard = AttachmentGuard::new("db", &networks);
        for arbitrary in ["custom-app", "temps-overlay", "bridge", "shop_default"] {
            assert!(guard.network(Some(arbitrary)).is_err(), "{arbitrary}");
        }
        // A machine with only an overlay has no app network to stand in.
        let overlay_only = ManagedNetworks {
            app: None,
            others: vec!["temps0".to_string()],
        };
        assert!(AttachmentGuard::new("db", &overlay_only)
            .network(Some("temps-docker-workloads"))
            .is_err());
    }

    /// A Compose install's control plane sends the name its Compose file
    /// gives the app network. A default added there has to be read as the
    /// app network by every worker.
    #[test]
    fn every_app_network_name_a_compose_file_ships_is_known() {
        let files = [
            include_str!("../../../docker-compose.yml"),
            include_str!("../../../docker-compose.release.yml"),
        ];
        let mut shipped = 0;
        for file in files {
            for (_, rest) in file
                .match_indices("${TEMPS_NETWORK_NAME:-")
                .map(|(at, marker)| (at, &file[at + marker.len()..]))
            {
                let name = rest.split('}').next().unwrap_or_default();
                assert!(APP_NETWORK_NAMES.contains(&name), "{name}");
                shipped += 1;
            }
        }
        assert!(shipped >= 2, "the Compose files no longer name the network");
    }

    /// So does the server `temps start` sets up, and one configured from the
    /// example environment file.
    #[test]
    fn the_app_network_name_the_local_installer_ships_is_known() {
        for (file, before, after) in [
            (
                include_str!("../../../apps/temps-cli/src/commands/start/runtime.ts"),
                "export const DOCKER_NETWORK = '",
                '\'',
            ),
            (
                include_str!("../../../.env.example"),
                "\nTEMPS_NETWORK_NAME=",
                '\n',
            ),
        ] {
            let name = file
                .split_once(before)
                .and_then(|(_, rest)| rest.split(after).next())
                .unwrap_or_else(|| panic!("no app network name after {before:?}"));
            assert!(APP_NETWORK_NAMES.contains(&name), "{name}");
        }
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
        assert_eq!(guard.attachments(trusted, &fine), Ok(fine.clone()));

        // The control plane's name for the app network becomes this
        // machine's, wherever the instance names it.
        let mut named_elsewhere = fine.clone();
        named_elsewhere.network.primary = Some("temps-docker-workloads".into());
        named_elsewhere
            .network
            .optional
            .push("temps-docker-workloads".into());
        let mut joined = fine.clone();
        joined.network.optional.push("temps-app-network".into());
        assert_eq!(guard.attachments(trusted, &named_elsewhere), Ok(joined));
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
