// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The executor is where a project's Compose exceptions meet this host's
//! policy file (ADR-133): the host's pins win, whoever supplied the project's
//! policy and in whatever order the two were set.

use std::collections::BTreeSet;
use std::sync::Arc;

use temps_entities::compose_security::{
    ComposeSecurityCheck as PolicyCheck, ComposeSecurityPolicy,
};
use temps_host_policy::{ComposePins, HostPolicy};

use super::test_support::disabled_executor;
use super::{ComposeError, ComposeExecutor};
use temps_presets::compose_check::ComposeCheckRequest;

const PRIVILEGED_STACK: &str = "services:\n  web:\n    image: nginx\n    privileged: true\n";

fn executor() -> ComposeExecutor {
    disabled_executor(std::env::temp_dir().join("temps-host-policy-unit"))
}

fn exceptions(checks: &[PolicyCheck]) -> ComposeSecurityPolicy {
    ComposeSecurityPolicy {
        disabled_checks: checks.iter().copied().collect(),
    }
}

fn pinning(checks: &[PolicyCheck]) -> Arc<HostPolicy> {
    Arc::new(HostPolicy::from_denials(
        [],
        ComposePins::Checks(checks.iter().copied().collect::<BTreeSet<_>>()),
    ))
}

#[test]
fn a_spec_that_disables_privileged_passes_on_a_host_with_no_policy_file() {
    executor()
        .with_security_policy(exceptions(&[PolicyCheck::Privileged]))
        .preflight_validate(PRIVILEGED_STACK, None)
        .expect("the project's exception applies when the host pins nothing");
}

#[test]
fn a_host_that_pins_privileged_refuses_the_same_spec_and_says_why() {
    let executor = executor()
        .with_host_policy(pinning(&[PolicyCheck::Privileged]), "worker-1")
        .with_security_policy(exceptions(&[PolicyCheck::Privileged]));

    let error = executor
        .preflight_validate(PRIVILEGED_STACK, None)
        .unwrap_err();
    let ComposeError::SecurityPolicyViolation { check, .. } = &error else {
        panic!("expected a policy violation, got {error:?}");
    };
    assert_eq!(*check, Some(PolicyCheck::Privileged));
    let message = error.to_string();
    assert!(message.contains("check=privileged"), "{message}");
    assert!(
        message.contains("the host policy on worker-1 pins that check"),
        "{message}"
    );
    assert!(message.contains("exception for `privileged`"), "{message}");
    assert!(message.contains("restart Temps"), "{message}");
    assert_eq!(executor.pinned_exceptions(), vec![PolicyCheck::Privileged]);
}

#[test]
fn the_pin_applies_whichever_of_the_two_policies_is_set_first() {
    let host_first = executor()
        .with_host_policy(pinning(&[PolicyCheck::Privileged]), "worker-1")
        .with_security_policy(exceptions(&[PolicyCheck::Privileged]));
    let project_first = executor()
        .with_security_policy(exceptions(&[PolicyCheck::Privileged]))
        .with_host_policy(pinning(&[PolicyCheck::Privileged]), "worker-1");
    for executor in [host_first, project_first] {
        assert!(executor.preflight_validate(PRIVILEGED_STACK, None).is_err());
    }
}

#[test]
fn an_exception_the_host_does_not_pin_still_applies() {
    // The host pins the Docker socket; the project's exception is for
    // privileged containers, which this host leaves to the project.
    executor()
        .with_host_policy(pinning(&[PolicyCheck::DockerSocket]), "worker-1")
        .with_security_policy(exceptions(&[PolicyCheck::Privileged]))
        .preflight_validate(PRIVILEGED_STACK, None)
        .expect("an unpinned exception is unaffected");
}

#[test]
fn pinning_all_refuses_every_exception() {
    let all = Arc::new(HostPolicy::from_denials([], ComposePins::All));
    let executor = executor()
        .with_host_policy(all, "control-plane")
        .with_security_policy(exceptions(&[PolicyCheck::Privileged, PolicyCheck::Extends]));
    assert!(executor.preflight_validate(PRIVILEGED_STACK, None).is_err());
    assert_eq!(executor.pinned_exceptions().len(), 2);
}

/// An inline override check rejects through `InvalidOverride`, not
/// `SecurityPolicyViolation`; a pinned one is explained all the same.
#[test]
fn a_pinned_inline_override_check_says_the_host_policy_refused_it() {
    let base = "services:\n  web:\n    image: nginx\n";
    let inline = "volumes:\n  data: {}\n";
    let allowed = executor()
        .with_security_policy(exceptions(&[PolicyCheck::InlineSections]))
        .preflight_validate(base, Some(inline));
    assert!(allowed.is_ok(), "{allowed:?}");

    let error = executor()
        .with_host_policy(pinning(&[PolicyCheck::InlineSections]), "worker-1")
        .with_security_policy(exceptions(&[PolicyCheck::InlineSections]))
        .preflight_validate(base, Some(inline))
        .unwrap_err();
    assert!(
        matches!(
            error,
            ComposeError::InvalidOverride {
                check: Some(PolicyCheck::InlineSections),
                ..
            }
        ),
        "{error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("the host policy on worker-1 pins that check"),
        "{message}"
    );
}

#[test]
fn a_rejection_the_host_policy_did_not_cause_is_left_as_it_was() {
    // No exception was asked for, so the ordinary message is the right one:
    // nothing about this rejection is the host policy's doing.
    let error = executor()
        .with_host_policy(pinning(&[PolicyCheck::Privileged]), "worker-1")
        .preflight_validate(PRIVILEGED_STACK, None)
        .unwrap_err();
    assert!(!error.to_string().contains("host policy"), "{error}");
}

#[tokio::test]
async fn a_check_report_applies_the_hosts_pins_to_the_policy_it_is_given() {
    let request = || ComposeCheckRequest {
        project_name: "temps-host-policy-check".to_string(),
        compose_file: "compose.yaml".to_string(),
        content: PRIVILEGED_STACK.to_string(),
        policy: exceptions(&[PolicyCheck::Privileged]),
        ..Default::default()
    };

    let unpinned = executor().check_report(request()).await;
    assert!(unpinned.passed, "{:?}", unpinned.error);

    let pinned = executor()
        .with_host_policy(pinning(&[PolicyCheck::Privileged]), "control-plane")
        .check_report(request())
        .await;
    assert!(!pinned.passed);
    let error = pinned.error.unwrap_or_default();
    assert!(
        error.contains("the host policy on control-plane pins that check"),
        "{error}"
    );
}
