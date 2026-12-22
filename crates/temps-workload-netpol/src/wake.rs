// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Waking the enforcer when a container starts, stops or changes networks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bollard::models::{EventMessage, EventMessageTypeEnum};
use bollard::Docker;
use futures::StreamExt;
use tracing::debug;

use crate::executor::HELPER_LABEL;

/// Longest wait before listening again after the event stream ended.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

const WAKE_TYPES: [&str; 2] = ["container", "network"];
/// `create` is for networks: a new one has a subnet to hold. Docker reports a
/// container joining or leaving a network as an event of the network.
const WAKE_EVENTS: [&str; 5] = ["start", "die", "connect", "disconnect", "create"];

/// Whether an event changes what a node enforces.
fn wakes(event: &EventMessage) -> bool {
    let attribute = |key: &str| {
        event
            .actor
            .as_ref()
            .and_then(|actor| actor.attributes.as_ref())
            .and_then(|attributes| attributes.get(key))
            .map(String::as_str)
    };
    match (event.typ, event.action.as_deref()) {
        // Each pass may start helper containers (Docker in a VM); waking for
        // them would make every pass cause the next.
        (Some(EventMessageTypeEnum::CONTAINER), Some("start" | "die")) => {
            attribute(HELPER_LABEL).is_none()
        }
        // On the `host` and `none` networks a container has no address.
        (Some(EventMessageTypeEnum::NETWORK), Some("connect" | "disconnect" | "create")) => {
            !matches!(attribute("type"), Some("host" | "null"))
        }
        _ => false,
    }
}

/// Notifies the returned handle whenever a container starts, stops or
/// changes networks on the local daemon, so the enforcer identifies a new
/// container within a pass instead of an interval. The watch reconnects
/// with a growing delay when the stream ends.
pub fn spawn_container_wake(node: String, docker: Docker) -> Arc<tokio::sync::Notify> {
    let wake = Arc::new(tokio::sync::Notify::new());
    let notify = wake.clone();
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(1);
        loop {
            let strings = |values: &[&str]| values.iter().map(|v| v.to_string()).collect();
            let filters: HashMap<String, Vec<String>> = HashMap::from([
                ("type".to_string(), strings(&WAKE_TYPES)),
                ("event".to_string(), strings(&WAKE_EVENTS)),
            ]);
            let mut stream = docker.events(Some(bollard::query_parameters::EventsOptions {
                filters: Some(filters),
                ..Default::default()
            }));
            while let Some(event) = stream.next().await {
                match event {
                    Ok(event) => {
                        delay = Duration::from_secs(1);
                        if wakes(&event) {
                            notify.notify_one();
                        }
                    }
                    Err(e) => {
                        debug!(node = %node, error = %e, "container event stream failed; reconnecting");
                        break;
                    }
                }
            }
            tokio::time::sleep(delay).await;
            // Whatever started while nobody listened.
            notify.notify_one();
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    });
    wake
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::EventActor;

    fn event(typ: EventMessageTypeEnum, action: &str, attributes: &[(&str, &str)]) -> EventMessage {
        EventMessage {
            typ: Some(typ),
            action: Some(action.to_string()),
            actor: Some(EventActor {
                id: Some("id".into()),
                attributes: Some(
                    attributes
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn containers_and_the_networks_they_join_wake_the_enforcer() {
        use EventMessageTypeEnum::{CONTAINER, NETWORK};
        assert!(wakes(&event(CONTAINER, "start", &[("name", "app-1")])));
        assert!(wakes(&event(CONTAINER, "die", &[])));
        assert!(
            wakes(&event(
                NETWORK,
                "connect",
                &[("type", "bridge"), ("container", "c1")]
            )),
            "a running container that joins a network has a new address"
        );
        assert!(wakes(&event(NETWORK, "disconnect", &[("type", "bridge")])));
        assert!(wakes(&event(NETWORK, "create", &[("type", "bridge")])));
    }

    #[test]
    fn a_pass_never_wakes_the_next_one() {
        use EventMessageTypeEnum::{CONTAINER, NETWORK};
        for action in ["start", "die"] {
            assert!(!wakes(&event(CONTAINER, action, &[(HELPER_LABEL, "1")])));
        }
        assert!(!wakes(&event(NETWORK, "connect", &[("type", "host")])));
        assert!(!wakes(&event(NETWORK, "connect", &[("type", "null")])));
        assert!(
            !wakes(&event(CONTAINER, "create", &[])),
            "a created container has no address yet"
        );
    }

    #[test]
    fn docker_is_asked_for_every_event_that_wakes() {
        for (kind, action) in [
            ("container", "start"),
            ("container", "die"),
            ("network", "connect"),
            ("network", "disconnect"),
            ("network", "create"),
        ] {
            assert!(WAKE_TYPES.contains(&kind) && WAKE_EVENTS.contains(&action));
        }
    }
}
