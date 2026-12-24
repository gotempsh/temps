// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::collections::HashSet;

#[test]
fn the_compiled_in_list_parses_and_every_entry_says_what_an_operator_needs() {
    let destinations = declared();
    assert!(!destinations.is_empty(), "addresses.json did not parse");
    let mut ids = HashSet::new();
    for destination in destinations {
        let id = destination.id.as_str();
        assert!(ids.insert(id), "{id} is declared twice");
        assert!(!destination.hosts.is_empty(), "{id} names no host");
        assert!(!destination.ports.is_empty(), "{id} names no port");
        for text in [
            &destination.title,
            &destination.purpose,
            &destination.when,
            &destination.stopped_by,
        ] {
            assert!(!text.trim().is_empty(), "{id} has an empty description");
        }
        for host in &destination.hosts {
            assert!(
                !host.contains('/') && !host.contains(':') && *host == host.to_lowercase(),
                "{id}: '{host}' is not a bare host a firewall accepts"
            );
        }
    }
}

#[test]
fn every_call_the_setting_stops_is_declared_as_such_and_nothing_else_is() {
    let stopped: HashSet<&str> = declared()
        .iter()
        .filter(|destination| destination.stopped_by_private_server)
        .map(|destination| destination.id.as_str())
        .collect();
    let calls: HashSet<&str> = OutboundCall::ALL.iter().map(|call| call.as_str()).collect();
    assert_eq!(stopped, calls);
    assert_eq!(
        calls.len(),
        OutboundCall::ALL.len(),
        "two calls share a name"
    );
}

#[test]
fn nothing_temps_does_on_its_own_survives_the_setting() {
    for destination in declared() {
        if destination.trigger == OutboundTrigger::Automatic {
            assert!(
                destination.stopped_by_private_server,
                "{} is automatic but the private server setting does not stop it",
                destination.id
            );
        }
    }
}

/// An environment that follows an image has its registry read on an
/// interval. An operator set that up, as they did the image itself, so it is
/// listed with the other registry calls and ends with the image source, not
/// with the private server setting: an installation with no route to the
/// internet follows images in a registry of its own.
#[test]
fn reading_the_registry_of_a_followed_image_is_listed_and_ends_with_its_source() {
    let images = declared()
        .iter()
        .find(|destination| destination.id == "container_images")
        .expect("container_images is declared");
    assert_eq!(images.trigger, OutboundTrigger::Configured);
    assert!(!images.stopped_by_private_server);
    assert!(
        images.purpose.contains("image an environment follows"),
        "{}",
        images.purpose
    );
    assert!(
        images.when.contains("image an environment follows"),
        "{}",
        images.when
    );
    assert!(
        images.stopped_by.contains("image source"),
        "{}",
        images.stopped_by
    );
}

#[test]
fn a_call_has_the_same_name_in_the_api_and_the_list() {
    for call in OutboundCall::ALL {
        assert_eq!(
            serde_json::to_value(call).unwrap(),
            serde_json::Value::String(call.as_str().to_string())
        );
    }
}

#[test]
fn a_blocked_call_names_the_call_and_the_setting() {
    let message = OutboundBlocked {
        call: OutboundCall::UpdateCheck,
    }
    .to_string();
    assert!(message.contains("update_check"), "{message}");
    assert!(message.contains("Outgoing connections"), "{message}");
}

/// The one test that touches the process-wide switch: others in this binary
/// would race it.
#[test]
fn the_setting_stops_every_call_and_lets_them_through_again() {
    set_private_server(true);
    let while_private: Vec<_> = OutboundCall::ALL.iter().map(|call| permit(*call)).collect();
    set_private_server(false);
    let afterwards: Vec<_> = OutboundCall::ALL.iter().map(|call| permit(*call)).collect();

    for (call, result) in OutboundCall::ALL.iter().zip(while_private) {
        assert_eq!(result, Err(OutboundBlocked { call: *call }));
    }
    assert!(afterwards.iter().all(Result::is_ok));
}
