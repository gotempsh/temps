// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Publishing the public ports an environment claimed (ADR-143).
//!
//! The `published_ports` check stays as it is: a Compose file, the
//! repository's or the one typed into the override, still cannot open a port
//! on a public address. What was claimed is added here, in an override of its
//! own that is written after every check has passed, so the only public
//! bindings are the ones Temps handed out.
//!
//! The containers that hold them carry how long they get to stop in a label,
//! because whoever stops the stack later (the next deployment, a teardown)
//! has no request to read it from.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use bollard::models::ContainerSummary;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{ComposeDeployRequest, ComposeError, ComposeExecutor};
use temps_core::public_ports::STOP_TIMEOUT_WITH_PORT_SECONDS;

/// Seconds a container gets between SIGTERM and SIGKILL.
const STOP_TIMEOUT_LABEL: &str = "sh.temps.stop_timeout";

/// How long a container without that label gets to stop.
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest a label may ask for: what the environment's setting allows.
const MAX_STOP_TIMEOUT: Duration = Duration::from_secs(3600);

/// The public ports one deployment of a stack publishes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedPorts {
    pub ports: Vec<ClaimedPort>,
    /// The stop timeout set for the environment or its project. Without one a
    /// service keeps the `stop_grace_period` of its Compose file, and without
    /// that it gets [`STOP_TIMEOUT_WITH_PORT_SECONDS`].
    #[serde(default)]
    pub stop_timeout_seconds: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedPort {
    /// The Compose service that listens.
    pub service: String,
    /// `tcp` or `udp`.
    pub protocol: String,
    pub container_port: u16,
    pub public_port: u16,
    /// The address of the server it is published on.
    pub address: Ipv4Addr,
}

impl ClaimedPorts {
    /// Whether `service` publishing `container_port` (`7777/udp`) on exactly
    /// that address and port is what was claimed. The author may publish the
    /// same number on loopback, which is another binding.
    pub(super) fn allows(
        &self,
        service: &str,
        container_port: &str,
        host_ip: Option<&str>,
        host_port: Option<&str>,
    ) -> bool {
        self.ports.iter().any(|port| {
            port.service == service
                && format!("{}/{}", port.container_port, port.protocol) == container_port
                && host_port == Some(port.public_port.to_string().as_str())
                && host_ip == Some(port.address.to_string().as_str())
        })
    }

    /// The Compose override that publishes them, for the services of
    /// `model`, which is the stack as Compose resolved it. Empty without
    /// any. An error is something only the user can change, and is found
    /// while the running stack is still up.
    pub(super) fn compose_override(
        &self,
        project: &str,
        model: &Value,
    ) -> Result<String, ComposeError> {
        if self.ports.is_empty() {
            return Ok(String::new());
        }
        let refused = |reason: String| ComposeError::PublicPorts {
            project: project.to_string(),
            reason,
        };
        let empty = Map::new();
        let services = model
            .get("services")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut overrides: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        for port in &self.ports {
            let what = format!("{} port {}", port.protocol.to_uppercase(), port.public_port);
            let service = services.get(&port.service).ok_or_else(|| {
                let names: Vec<&str> = services.keys().map(String::as_str).collect();
                refused(format!(
                    "public {what} is for service '{}', which this stack does not run (it runs: \
                     {}). Remove the port and add it again for the service that listens on it",
                    port.service,
                    names.join(", ")
                ))
            })?;
            if let Some(mode) = service.get("network_mode").and_then(Value::as_str) {
                if mode != "bridge" {
                    return Err(refused(format!(
                        "public {what} cannot be published for service '{}', because its \
                         `network_mode: {mode}` gives it no ports of its own. Remove \
                         `network_mode`, or add the port for the service whose network it uses",
                        port.service
                    )));
                }
            }
            for (name, other) in services {
                if published(other).any(|binding| binding.clashes_with(port)) {
                    return Err(refused(format!(
                        "service '{name}' publishes {what} in the Compose file, and Temps \
                         publishes it as a public port. Remove it from `ports:` in the file"
                    )));
                }
            }
            overrides.entry(&port.service).or_default().push(json!({
                "target": port.container_port,
                "published": port.public_port.to_string(),
                "host_ip": port.address.to_string(),
                "protocol": port.protocol,
                "mode": "host",
            }));
        }
        let services: Map<String, Value> = overrides
            .into_iter()
            .map(|(name, ports)| {
                let timeout = self.stop_timeout(services.get(name)).as_secs();
                (
                    name.to_string(),
                    json!({
                        "ports": ports,
                        "stop_grace_period": format!("{timeout}s"),
                        "labels": { STOP_TIMEOUT_LABEL: timeout.to_string() },
                    }),
                )
            })
            .collect();
        // JSON is YAML.
        Ok(json!({ "services": services }).to_string())
    }

    fn stop_timeout(&self, service: Option<&Value>) -> Duration {
        self.stop_timeout_seconds
            .map(|seconds| Duration::from_secs(u64::from(seconds)))
            .or_else(|| {
                service?
                    .get("stop_grace_period")
                    .and_then(Value::as_str)
                    .and_then(parse_duration)
            })
            .unwrap_or(Duration::from_secs(
                STOP_TIMEOUT_WITH_PORT_SECONDS.unsigned_abs().into(),
            ))
            .min(MAX_STOP_TIMEOUT)
    }
}

impl ComposeDeployRequest {
    /// The services something outside the stack is sent to, by the proxy or
    /// by a claimed port, so each of them has to keep running.
    pub(super) fn long_running_services(&self) -> Vec<String> {
        let mut services = self.routed_services.clone();
        for port in &self.public_ports.ports {
            if !services.contains(&port.service) {
                services.push(port.service.clone());
            }
        }
        services
    }
}

/// One entry of a service's `ports:` in the resolved model.
struct Published {
    host_ip: Option<IpAddr>,
    port: u16,
    protocol: String,
}

impl Published {
    fn clashes_with(&self, claimed: &ClaimedPort) -> bool {
        let everywhere = |ip: IpAddr| ip.is_unspecified();
        self.port == claimed.public_port
            && self.protocol.eq_ignore_ascii_case(&claimed.protocol)
            && self.host_ip.is_none_or(|ip| {
                everywhere(ip)
                    || claimed.address.is_unspecified()
                    || ip == IpAddr::V4(claimed.address)
            })
    }
}

fn published(service: &Value) -> impl Iterator<Item = Published> + '_ {
    service
        .get("ports")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let port = match entry.get("published")? {
                Value::String(port) => port.parse().ok()?,
                port => u16::try_from(port.as_u64()?).ok()?,
            };
            Some(Published {
                host_ip: entry
                    .get("host_ip")
                    .and_then(Value::as_str)
                    .and_then(|ip| ip.parse().ok()),
                port,
                protocol: entry
                    .get("protocol")
                    .and_then(Value::as_str)
                    .unwrap_or("tcp")
                    .to_string(),
            })
        })
}

/// A Compose duration in whole seconds, such as `1m30s`. Shorter units are
/// dropped.
fn parse_duration(text: &str) -> Option<Duration> {
    let mut seconds = 0u64;
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (number, tail) = rest.split_at(digits);
        let unit_end = tail
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(unit_end);
        let number: u64 = number.split('.').next()?.parse().ok()?;
        let scale = match unit {
            "h" => 3600,
            "m" => 60,
            "s" => 1,
            "ms" | "us" | "µs" | "ns" => 0,
            _ => return None,
        };
        seconds = seconds.checked_add(number.checked_mul(scale)?)?;
        rest = tail;
    }
    Some(Duration::from_secs(seconds))
}

/// How long the container with `labels` gets to stop: never less than any
/// other, so a label cannot cut a database short.
pub(super) fn stop_timeout_of(labels: Option<&HashMap<String, String>>) -> Duration {
    labels
        .and_then(|labels| labels.get(STOP_TIMEOUT_LABEL))
        .and_then(|seconds| seconds.parse().ok())
        .map_or(STOP_TIMEOUT, Duration::from_secs)
        .clamp(STOP_TIMEOUT, MAX_STOP_TIMEOUT)
}

/// One timeout for the whole stack, for the commands that take only one.
pub(super) fn longest_stop_timeout(containers: &[ContainerSummary]) -> Duration {
    containers
        .iter()
        .map(|container| stop_timeout_of(container.labels.as_ref()))
        .max()
        .unwrap_or(STOP_TIMEOUT)
}

impl ComposeExecutor {
    /// Publish claimed ports as `host` says instead of as this process read
    /// at startup.
    pub fn with_public_ports(mut self, host: temps_core::public_ports::PublicPortsHost) -> Self {
        self.public_ports = host;
        self
    }

    /// The last word on a claimed port is this machine's, whatever the
    /// control plane asked.
    pub(super) fn ensure_public_ports_allowed(
        &self,
        project: &str,
        claimed: &ClaimedPorts,
    ) -> Result<(), ComposeError> {
        if claimed.ports.is_empty() {
            return Ok(());
        }
        self.public_ports
            .allow_publishing()
            .map_err(|refused| ComposeError::PublicPorts {
                project: project.to_string(),
                reason: refused.to_string(),
            })
    }

    /// How long the running stack's containers need to stop.
    pub(super) async fn stack_stop_timeout(&self, project_name: &str) -> Duration {
        match self.project_containers(project_name).await {
            Ok(containers) => longest_stop_timeout(&containers),
            Err(error) => {
                tracing::warn!(
                    project = %project_name,
                    %error,
                    "Could not read how long a Compose stack needs to stop; using the default"
                );
                STOP_TIMEOUT
            }
        }
    }
}

#[cfg(test)]
mod docker_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::compose::test_support::{deploy_request, disabled_executor};
    use temps_core::public_ports::PublicPortsHost;

    fn claimed(
        service: &str,
        protocol: &str,
        container_port: u16,
        public_port: u16,
    ) -> ClaimedPort {
        ClaimedPort {
            service: service.to_string(),
            protocol: protocol.to_string(),
            container_port,
            public_port,
            address: Ipv4Addr::new(203, 0, 113, 7),
        }
    }

    fn game() -> ClaimedPorts {
        ClaimedPorts {
            ports: vec![
                claimed("game", "udp", 7777, 7600),
                claimed("game", "tcp", 27015, 7601),
            ],
            stop_timeout_seconds: None,
        }
    }

    fn service(model: Value) -> Value {
        json!({ "services": { "game": model, "db": {} } })
    }

    fn written(ports: &ClaimedPorts, model: &Value) -> Value {
        serde_json::from_str(&ports.compose_override("temps-1-2", model).unwrap()).unwrap()
    }

    #[test]
    fn only_the_service_that_listens_gets_the_port_and_time_to_save() {
        let content = written(&game(), &service(json!({})));
        assert_eq!(content["services"].as_object().unwrap().len(), 1);
        let game = &content["services"]["game"];
        assert_eq!(
            game["ports"][0],
            json!({
                "target": 7777,
                "published": "7600",
                "host_ip": "203.0.113.7",
                "protocol": "udp",
                "mode": "host",
            })
        );
        assert_eq!(game["ports"][1]["protocol"], "tcp");
        assert_eq!(game["stop_grace_period"], "60s");
        assert_eq!(game["labels"][STOP_TIMEOUT_LABEL], "60");
    }

    #[test]
    fn a_stack_without_claims_gets_no_override() {
        let none = ClaimedPorts::default();
        assert_eq!(none.compose_override("p", &json!({})).unwrap(), "");
    }

    #[test]
    fn the_configured_stop_timeout_wins_over_the_file_and_the_file_over_the_default() {
        let model = service(json!({ "stop_grace_period": "1m30s" }));
        let of = |ports: &ClaimedPorts| {
            written(ports, &model)["services"]["game"]["stop_grace_period"].clone()
        };
        assert_eq!(of(&game()), "90s");
        let configured = ClaimedPorts {
            stop_timeout_seconds: Some(120),
            ..game()
        };
        assert_eq!(of(&configured), "120s");
    }

    #[test]
    fn a_port_nothing_can_listen_on_is_refused_before_anything_stops() {
        let refusal = |model: Value| {
            game()
                .compose_override("temps-1-2", &model)
                .unwrap_err()
                .to_string()
        };
        let missing = refusal(json!({ "services": { "web": {} } }));
        assert!(
            missing.contains("'game'") && missing.contains("web"),
            "{missing}"
        );
        let host = refusal(service(json!({ "network_mode": "service:vpn" })));
        assert!(host.contains("network_mode"), "{host}");
        let twice = refusal(service(json!({
            "ports": [{ "target": 7777, "published": "7600", "protocol": "udp" }]
        })));
        assert!(twice.contains("Remove it from `ports:`"), "{twice}");
    }

    #[test]
    fn the_same_number_on_loopback_or_the_other_protocol_is_no_clash() {
        let model = service(json!({ "ports": [
            { "target": 1, "published": "7600", "protocol": "tcp", "host_ip": "127.0.0.1" },
            { "target": 2, "published": "7600", "protocol": "udp", "host_ip": "127.0.0.1" },
            { "target": 3, "published": "7601", "protocol": "udp" },
        ]}));
        game().compose_override("p", &model).unwrap();
    }

    #[test]
    fn a_claim_is_one_service_on_one_address() {
        let allows = |service, port, ip| game().allows(service, port, Some(ip), Some("7601"));
        assert!(allows("game", "27015/tcp", "203.0.113.7"));
        for (service, port, ip) in [
            ("db", "27015/tcp", "203.0.113.7"),
            ("game", "27015/udp", "203.0.113.7"),
            ("game", "27016/tcp", "203.0.113.7"),
            ("game", "27015/tcp", "127.0.0.1"),
            ("game", "27015/tcp", ""),
        ] {
            assert!(!allows(service, port, ip), "{service} {port} {ip}");
        }
    }

    /// One that exits has nobody left to answer on its port, also with
    /// status 0, so it is no one-shot task, and it comes back after a crash.
    #[test]
    fn a_service_with_a_public_port_has_to_keep_running() {
        let mut request = deploy_request(
            "services:\n  game:\n    image: game\n  migrate:\n    image: game\n",
            "docker-compose.yml",
        );
        let game_runs = |request: &ComposeDeployRequest| {
            let expected = ComposeExecutor::deployment_expectations(request);
            assert!(expected.why_long_running("migrate").is_none());
            (
                expected.why_long_running("game").is_some(),
                expected.restart.applied.contains("game"),
            )
        };
        assert_eq!(game_runs(&request), (false, false));
        request.public_ports = game();
        assert_eq!(game_runs(&request), (true, true));
    }

    #[test]
    fn a_label_never_shortens_a_stop_and_cannot_stall_one() {
        let of = |value: &str| {
            let labels = HashMap::from([(STOP_TIMEOUT_LABEL.to_string(), value.to_string())]);
            stop_timeout_of(Some(&labels)).as_secs()
        };
        assert_eq!(stop_timeout_of(None), STOP_TIMEOUT);
        assert_eq!(of("60"), 60);
        assert_eq!(of("5"), 30);
        assert_eq!(of("99999"), 3600);
        assert_eq!(of("soon"), 30);
    }

    #[test]
    fn durations_as_compose_writes_them() {
        let seconds = |text: &str| parse_duration(text).map(|duration| duration.as_secs());
        assert_eq!(seconds("1m30s"), Some(90));
        assert_eq!(seconds("2h"), Some(7200));
        assert_eq!(seconds("10.5s"), Some(10));
        assert_eq!(seconds("500ms"), Some(0));
        assert_eq!(seconds(""), None);
        assert_eq!(seconds("30"), None);
        assert_eq!(seconds("3 days"), None);
    }

    #[test]
    fn a_machine_that_publishes_nothing_refuses_whatever_it_is_asked() {
        let request = deploy_request("services: {}", "docker-compose.yml");
        let off = disabled_executor(PathBuf::from("/tmp/temps-public-ports"))
            .with_public_ports(PublicPortsHost::default());
        off.ensure_public_ports_allowed(&request.project_name, &request.public_ports)
            .unwrap();
        let error = off
            .ensure_public_ports_allowed("temps-1-2", &game())
            .unwrap_err()
            .to_string();
        assert!(error.contains("TEMPS_PUBLIC_PORTS_ENABLED"), "{error}");
        disabled_executor(PathBuf::from("/tmp/temps-public-ports"))
            .with_public_ports(PublicPortsHost {
                enabled: true,
                ..PublicPortsHost::default()
            })
            .ensure_public_ports_allowed("temps-1-2", &game())
            .unwrap();
    }
}
