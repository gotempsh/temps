// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The executor is where a project's Compose exceptions meet this host's
//! policy file (ADR-135): the host's pins win, whoever supplied the project's
//! policy and in whatever order the two were set.

use std::collections::BTreeSet;
use std::sync::Arc;

use temps_entities::compose_security::{
    ComposeSecurityCheck as PolicyCheck, ComposeSecurityPolicy,
};
use temps_host_policy::{ComposePins, HostPolicy};

use super::test_support::disabled_executor;
use super::{ComposeCheckInput, ComposeError, ComposeExecutor};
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

/// The example of ADR-135 §3, exactly as printed there.
fn documented_policy() -> Arc<HostPolicy> {
    let adr = include_str!("../../../../docs/adr/135-host-policy-file.md");
    let format = &adr[adr.find("### 3. Format").expect("ADR-135 has §3")..];
    let start = format.find("```toml\n").expect("§3 has a TOML example") + "```toml\n".len();
    let example = &format[start..start + format[start..].find("```").expect("closed")];
    Arc::new(
        HostPolicy::parse(std::path::Path::new("host-policy.toml"), example)
            .expect("the documented example loads"),
    )
}

/// Every exception the catalog has: the most an administrator can ask for.
fn every_exception() -> ComposeSecurityPolicy {
    use temps_presets::compose_security::ComposeSecurityCheckExt;
    exceptions(
        &PolicyCheck::catalog()
            .iter()
            .map(|definition| definition.id)
            .collect::<Vec<_>>(),
    )
}

/// Ways to reach the machine that the example's names do not spell out. Each
/// passes for a project with every exception, and none on a machine with the
/// documented file.
#[test]
fn the_documented_example_closes_every_other_way_to_write_what_it_pins() {
    let volume = |options: &str| {
        format!(
            "services:\n  web:\n    image: nginx\n    volumes: ['data:/data']\n\
             volumes:\n  data:\n    driver_opts: {options}\n"
        )
    };
    let service = |line: &str| format!("services:\n  web:\n    image: nginx\n    {line}\n");
    let stacks = [
        ("a bind", volume("{type: none, device: /etc, o: bind}")),
        ("type none alone", volume("{type: none, device: /etc}")),
        ("a disk", volume("{type: ext4, device: /dev/sda1}")),
        ("rbind", volume("{type: '', device: /etc, o: 'rbind,ro'}")),
        (
            "a bind called nfs",
            volume("{type: nfs, device: /etc, o: bind}"),
        ),
        (
            "an overlay of the root",
            volume("{type: overlay, device: overlay, o: 'lowerdir=/'}"),
        ),
        (
            "a privileged start hook",
            service("post_start: [{command: ['true'], privileged: true}]"),
        ),
        (
            "a privileged stop hook",
            service("pre_stop: [{command: ['true'], privileged: true}]"),
        ),
        (
            "a config that is a host file",
            format!(
                "{}configs:\n  shadow:\n    file: /etc/shadow\n",
                service("configs: [shadow]")
            ),
        ),
        (
            "the network called host",
            format!(
                "{}networks:\n  shared:\n    external: true\n    name: host\n",
                service("networks: [shared]")
            ),
        ),
        (
            "another container's namespace",
            service("pid: 'container:other'"),
        ),
        (
            "device rules",
            service("device_cgroup_rules: ['a *:* rwm']"),
        ),
        ("a provider", service("provider: {type: sh}")),
        (
            "a privileged build",
            service("build: {context: ., privileged: true}"),
        ),
    ];
    for (what, stack) in stacks {
        executor()
            .with_security_policy(every_exception())
            .preflight_validate(&stack, None)
            .unwrap_or_else(|error| panic!("{what} passes without the file: {error}"));

        let error = executor()
            .with_host_policy(documented_policy(), "worker-1")
            .with_security_policy(every_exception())
            .preflight_validate(&stack, None)
            .expect_err(what);
        assert!(
            error.to_string().contains("the host policy on worker-1"),
            "{what}: {error}"
        );
    }
}

/// A pin on one field refuses the object that field names, also when another
/// field names it.
#[test]
fn a_network_or_volume_of_another_project_is_refused_however_it_is_named() {
    let service = |line: &str| format!("services:\n  web:\n    image: nginx\n    {line}\n");
    let network = service("network_mode: other_default");
    let volumes = service("volumes_from: ['container:other-db']");
    for (pinned, stack) in [
        (PolicyCheck::ExternalNetworks, &network),
        (PolicyCheck::NetworkNames, &network),
        (PolicyCheck::ExternalVolumes, &volumes),
        (PolicyCheck::VolumeNames, &volumes),
    ] {
        let allowed = executor().with_security_policy(every_exception());
        allowed
            .preflight_validate(stack, None)
            .unwrap_or_else(|error| panic!("{pinned:?} passes without a pin: {error}"));
        let error = executor()
            .with_host_policy(pinning(&[pinned]), "worker-1")
            .with_security_policy(every_exception())
            .preflight_validate(stack, None)
            .expect_err("the pin holds the other field");
        assert!(
            error.to_string().contains("the host policy on worker-1"),
            "{pinned:?}: {error}"
        );
    }
}

/// The checks added for a pin leave a project alone where nothing is pinned
/// and leave ordinary stacks alone where something is.
#[test]
fn the_documented_example_leaves_an_ordinary_stack_alone() {
    let stack = "services:\n  web:\n    image: nginx\n    volumes: ['data:/data']\n    \
                 networks: [shared]\n    post_start: [{command: ['true'], privileged: false}]\n\
                 volumes:\n  data: {}\nnetworks:\n  shared:\n    external: true\n    \
                 name: databases\n";
    executor()
        .with_host_policy(documented_policy(), "worker-1")
        .with_security_policy(every_exception())
        .preflight_validate(stack, None)
        .expect("nothing here reaches the machine");
}

/// `rbind` is a bind on any machine: an exception for other volume options
/// does not cover it.
#[test]
fn rbind_needs_the_exception_for_host_paths() {
    let stack = "services:\n  web:\n    image: nginx\n    volumes: ['data:/data']\n\
                 volumes:\n  data:\n    driver_opts: {type: '', device: /etc, o: 'ro, rbind'}\n";
    for allowed in [
        PolicyCheck::VolumeOptions,
        PolicyCheck::VolumeNetworkFilesystems,
    ] {
        let error = executor()
            .with_security_policy(exceptions(&[allowed]))
            .preflight_validate(stack, None)
            .unwrap_err();
        assert!(
            matches!(
                error,
                ComposeError::SecurityPolicyViolation {
                    check: Some(PolicyCheck::VolumeHostPaths),
                    ..
                }
            ),
            "{error}"
        );
    }
    executor()
        .with_security_policy(exceptions(&[PolicyCheck::VolumeHostPaths]))
        .preflight_validate(stack, None)
        .expect("the exception for host paths covers it");
}

/// Compose bind-mounts a config's file, so a config can be the socket. An
/// exception for config paths is not one for the Docker socket.
#[test]
fn a_config_or_secret_cannot_be_the_docker_socket() {
    let dir = tempfile::tempdir().unwrap();
    for (section, check) in [
        ("configs", PolicyCheck::ConfigPaths),
        ("secrets", PolicyCheck::SecretPaths),
    ] {
        let stack = format!(
            "services:\n  web:\n    image: nginx\n    {section}: [api]\n{section}:\n  api:\n    \
             file: /var/run/docker.sock\n"
        );
        let validate = |allowed: &[PolicyCheck]| {
            executor()
                .with_security_policy(exceptions(allowed))
                .preflight_validate_filesystem(dir.path(), "compose.yaml", &stack, None)
        };
        let error = validate(&[check]).unwrap_err();
        assert!(
            matches!(
                error,
                ComposeError::SecurityPolicyViolation {
                    check: Some(PolicyCheck::DockerSocket),
                    ..
                }
            ),
            "{error}"
        );
        validate(&[check, PolicyCheck::DockerSocket]).expect("both exceptions were given");
    }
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

/// Check `content` as a control plane with no Docker does before it hands the
/// stack to a worker, and return the exceptions it keeps back.
async fn withheld_by(
    control_plane: &ComposeExecutor,
    content: &str,
    override_content: Option<&str>,
) -> Vec<PolicyCheck> {
    let checked = control_plane
        .check_configuration(&ComposeCheckInput {
            project_name: "temps-1-2",
            project_dir: None,
            compose_file: "compose.yaml",
            content,
            override_content,
            excluded_services: &[],
            environment: &std::collections::HashMap::new(),
            repository_env: None,
            filesystem_checks: false,
            allow_cli: false,
            defer_unknown_required: false,
        })
        .await
        .expect("nothing in the main file is refused");
    control_plane.exceptions_to_withhold(&checked.resolution)
}

/// A control plane without Docker cannot read what `include` brings in, and
/// the worker that merges it may pin nothing itself. The worker is sent a list
/// of checks, which cannot say "no privileged hooks", so the exceptions that
/// could carry one are not in it.
#[tokio::test]
async fn a_worker_refuses_what_the_control_plane_pins_in_files_only_the_worker_merged() {
    use PolicyCheck as Check;
    const INCLUDES: &str =
        "include:\n  - other.yaml\nservices:\n  web:\n    image: example/web:1\n";
    let hook = "services:\n  web:\n    image: example/web:1\n    post_start:\n      - command: [id]\n        privileged: true\n";
    let host_network = "services:\n  web:\n    image: example/web:1\n    networks: [edge]\nnetworks:\n  edge:\n    name: host\n    external: true\n";

    for (pin, granted, merged) in [
        (Check::Privileged, vec![Check::LifecycleHooks], hook),
        (
            Check::HostNetwork,
            vec![Check::ExternalNetworks, Check::NetworkNames],
            host_network,
        ),
    ] {
        let project = exceptions(&[granted.clone(), vec![Check::Include]].concat());
        let control_plane = executor()
            .with_host_policy(pinning(&[pin]), "control-plane")
            .with_security_policy(project.clone());

        let withheld = withheld_by(&control_plane, INCLUDES, None).await;
        assert_eq!(withheld.len(), granted.len(), "{withheld:?}");

        // A worker with no policy file, sent the project's list as it was: the
        // pinned value gets through. Sent the shorter list, it is refused.
        let worker = |policy| executor().with_security_policy(policy);
        worker(project.clone())
            .preflight_validate(merged, None)
            .expect("the worker cannot know about the control plane's pin");
        let mut sent = project;
        sent.disabled_checks
            .retain(|check| !withheld.contains(check));
        let error = worker(sent).preflight_validate(merged, None).unwrap_err();
        assert!(
            matches!(
                &error,
                ComposeError::SecurityPolicyViolation { check: Some(check), .. }
                    if granted.contains(check)
            ),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_stack_the_control_plane_read_in_full_keeps_every_exception() {
    let control_plane = executor()
        .with_host_policy(pinning(&[PolicyCheck::Privileged]), "control-plane")
        .with_security_policy(exceptions(&[PolicyCheck::LifecycleHooks]));
    let single_file =
        "services:\n  web:\n    image: example/web:1\n    post_start:\n      - command: [id]\n";
    let environment = "services:\n  web:\n    environment:\n      MODE: production\n";
    for override_content in [None, Some(environment)] {
        // An override is read here too, each document on its own.
        let withheld = withheld_by(&control_plane, single_file, override_content).await;
        assert!(withheld.is_empty(), "{withheld:?}");
    }
}

/// The check a person runs before deploying says what the deployment would do,
/// whether or not the Compose CLI could merge the files for the check itself.
#[tokio::test]
async fn a_check_report_names_the_exceptions_a_worker_would_not_be_sent() {
    let report = |content: &'static str| async move {
        executor()
            .with_host_policy(pinning(&[PolicyCheck::Privileged]), "control-plane")
            .check_report(ComposeCheckRequest {
                project_name: "temps-host-policy-check".to_string(),
                compose_file: "compose.yaml".to_string(),
                content: content.to_string(),
                policy: exceptions(&[PolicyCheck::Extends, PolicyCheck::LifecycleHooks]),
                ..Default::default()
            })
            .await
    };
    let names_it = |notes: &[String]| notes.iter().any(|note| note.contains("`lifecycle_hooks`"));

    let extends = report(
        "services:\n  base:\n    image: example/web:1\n  web:\n    extends:\n      service: base\n",
    )
    .await;
    assert!(extends.passed, "{:?}", extends.error);
    assert!(names_it(&extends.notes), "{:?}", extends.notes);

    let plain = report("services:\n  web:\n    image: example/web:1\n").await;
    assert!(plain.passed, "{:?}", plain.error);
    assert!(!names_it(&plain.notes), "{:?}", plain.notes);
}
