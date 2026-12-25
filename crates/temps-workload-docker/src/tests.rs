// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/// Docker fills a label the request leaves out from the image, so every
/// label that says whose container this is must be in the request.
#[test]
fn the_request_always_says_whose_container_it_is() {
    use temps_workload::labels::{ENVIRONMENT, KIND, OWNER_ID};
    let labels = |spec: &InstanceSpec| {
        container_create_body(spec, &Attachments::default(), vec![])
            .labels
            .unwrap()
    };
    let mut service = spec();
    service.owner = temps_workload::WorkloadRef::new(temps_workload::WorkloadKind::Service, 4);
    service.labels.clear();
    let of_service = labels(&service);
    assert_eq!(of_service[KIND], "service");
    assert_eq!(of_service[OWNER_ID], "4");
    assert_eq!(of_service[ENVIRONMENT], "", "pinned to nothing");

    // The deployer does not know the deployment's id: the caller's
    // labels carry it, and without them nothing is claimed.
    let mut replica = spec();
    replica.owner = temps_workload::WorkloadRef::new(temps_workload::WorkloadKind::Deployment, 0);
    replica.labels = [
        (KIND.to_string(), "deployment".to_string()),
        (OWNER_ID.to_string(), "42".to_string()),
        (ENVIRONMENT.to_string(), "7".to_string()),
    ]
    .into();
    let of_replica = labels(&replica);
    assert_eq!(of_replica[OWNER_ID], "42");
    assert_eq!(of_replica[ENVIRONMENT], "7");
    replica.labels.clear();
    assert!(labels(&replica).values().all(String::is_empty));
}

#[test]
fn container_dns_search_is_internal_only() {
    let mut attach = Attachments::default();
    attach.network.dns = Some(vec!["10.0.0.1".into()]);
    let body = container_create_body(&spec(), &attach, vec![]);
    let host = body.host_config.unwrap();
    assert_eq!(host.dns_search, Some(vec!["temps.local".into()]));
}

#[tokio::test]
async fn entrypoint_override_inherits_image_command() {
    use serde_json::json;
    use temps_docker_capture::{FakeDocker, Method};

    for entrypoint in [vec![], vec!["/custom-entrypoint".into()]] {
        for command in [None, Some(vec!["explicit-command".into()])] {
            let fake = FakeDocker::start().await.unwrap();
            fake.allow_create("shop-production-31");
            fake.respond(
                Method::GET,
                "/images/",
                200,
                json!({"Config": {"Cmd": ["image-command", "argument with spaces"]}}),
            );
            let mut s = spec();
            s.entrypoint = Some(entrypoint.clone());
            s.command = command.clone();
            DockerDriver::new(fake.docker())
                .create(&s, &attach())
                .await
                .unwrap();
            let creates = fake.creates();
            assert_eq!(creates[0].body["Image"], s.image);
            assert_eq!(
                creates[0].body["Cmd"],
                command.map_or(
                    json!(["image-command", "argument with spaces"]),
                    |cmd| json!(cmd)
                )
            );
            assert_eq!(
                fake.calls()
                    .iter()
                    .filter(|c| c.path.starts_with("/images/"))
                    .count(),
                usize::from(s.command.is_none()),
                "only inspect when inheriting CMD with an entrypoint override"
            );
        }
    }
}

#[tokio::test]
async fn entrypoint_override_stops_before_create_if_image_inspection_fails() {
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    fake.allow_create("shop-production-31");
    let root = tempfile::tempdir().unwrap();
    let mut s = spec();
    s.entrypoint = Some(vec![]);
    s.secret_files.push(temps_workload::SecretFile {
        name: "API_TOKEN".into(),
        value: "seeded-token-value".into(),
    });
    let error = DockerDriver::new(fake.docker())
        .with_secrets_root(root.path())
        .create(&s, &attach())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("inspect"), "{error}");
    assert!(
        !root.path().join(&s.name).exists(),
        "failed inspection must clean up secrets"
    );
    assert!(
        fake.creates().is_empty(),
        "do not start with a silently missing command"
    );
}

#[test]
fn dockerfile_entrypoint_inheritance_override_and_reset() {
    for (entrypoint, expected) in [
        (None, None),
        (Some(vec![]), Some(vec![String::new()])),
        (
            Some(vec!["/bin/sh".into(), "-c".into()]),
            Some(vec!["/bin/sh".into(), "-c".into()]),
        ),
    ] {
        let mut spec = spec();
        spec.command = Some(vec!["printf '%s' 'argument with spaces'".into()]);
        spec.entrypoint = entrypoint;
        let body = container_create_body(&spec, &attach(), vec![]);
        assert_eq!(body.cmd, spec.command);
        assert_eq!(body.entrypoint, expected);
    }
}

use super::*;
use std::collections::BTreeMap;
use temps_workload::{
    InstanceLimits, NetworkAttachment, PortBinding, SecurityProfile, WorkloadKind, WorkloadRef,
};

fn spec() -> InstanceSpec {
    InstanceSpec {
        owner: WorkloadRef::new(WorkloadKind::Deployment, 31),
        name: "shop-production-31".into(),
        image: "registry.example.test/shop/web:4f2a9c1".into(),
        platform: None,
        env: vec![("PORT".into(), "3000".into())],
        secret_files: vec![],
        command: None,
        entrypoint: None,
        workdir: None,
        user: None,
        ports: vec![PortBinding {
            container_port: 3000,
            protocol: PortProtocol::Tcp,
            host_ip: "127.0.0.1".into(),
            host_port: None,
        }],
        restart: RestartPolicy::OnFailure,
        limits: InstanceLimits {
            nano_cpus: Some(500_000_000),
            memory_bytes: Some(512 * 1024 * 1024),
            memory_swap_bytes: Some(512 * 1024 * 1024),
            pids: None,
            disk_mb: None,
            ..InstanceLimits::default()
        },
        log_rotation: Some(LogRotation {
            max_size: "50m".into(),
            max_file: 3,
        }),
        labels: BTreeMap::from([("sh.temps.deploy_id".into(), "31".into())]),
        security: SecurityProfile::Trusted,
        capabilities: vec![],
        read_only_root: None,
    }
}

fn attach() -> Attachments {
    Attachments {
        network: NetworkAttachment {
            primary: Some("temps-app-network".into()),
            ..Default::default()
        },
        volumes: vec!["temps-vol-1:/data".into()],
    }
}

/// The legacy deployer and the workload plane both build their create
/// request here, so this is where "a credential delivered as a file is
/// not in the container's configuration" (ADR-137) is held: the request
/// carries the spec's variables and the bind, never a file's content.
#[test]
fn the_create_request_carries_the_variables_and_never_a_secret_files_value() {
    let mut spec = spec();
    spec.env = vec![
        ("PORT".into(), "3000".into()),
        (
            "DATABASE_URL_FILE".into(),
            "/run/secrets/DATABASE_URL".into(),
        ),
    ];
    spec.secret_files = vec![temps_workload::SecretFile {
        name: "DATABASE_URL".into(),
        value: "postgres://app:s3cr3t-pw-example@db.internal:5432/app".into(),
    }];
    let body = container_create_body(
        &spec,
        &attach(),
        vec!["/var/lib/temps/secrets/shop-production-31:/run/secrets:ro".into()],
    );

    assert_eq!(
        body.env,
        Some(vec![
            "PORT=3000".to_string(),
            "DATABASE_URL_FILE=/run/secrets/DATABASE_URL".to_string(),
        ])
    );
    let request = serde_json::to_string(&body).unwrap();
    assert!(!request.contains("s3cr3t-pw-example"), "{request}");
    assert!(request.contains(":/run/secrets:ro"), "{request}");
}

/// A deployment resolves the host by `host.docker.internal` on Linux
/// too, which is where its `TEMPS_API_URL` points without an external
/// URL; a sandbox does not get the entry.
#[test]
fn deployments_resolve_the_host_gateway_and_sandboxes_do_not() {
    let body = container_create_body(&spec(), &attach(), vec![]);
    let host_config = body.host_config.expect("host config");
    assert_eq!(
        host_config.extra_hosts,
        Some(vec!["host.docker.internal:host-gateway".to_string()])
    );

    let mut sandbox = spec();
    sandbox.security = SecurityProfile::Untrusted;
    let body = container_create_body(&sandbox, &attach(), vec![]);
    assert_eq!(body.host_config.expect("host config").extra_hosts, None);

    let mut shared = attach();
    shared.network.primary = Some("container:sidecar".into());
    let body = container_create_body(&spec(), &shared, vec![]);
    assert_eq!(body.host_config.expect("host config").extra_hosts, None);
}

/// The node's own entries (the PostgreSQL HA primary endpoint) reach a
/// deployment's `/etc/hosts` after the host gateway, and never a sandbox
/// or a container sharing another's namespace.
#[test]
fn a_deployment_gets_the_nodes_host_entries() {
    let mut with_endpoint = attach();
    with_endpoint.network.hosts = vec!["temps-node.internal:172.18.0.1".to_string()];
    let body = container_create_body(&spec(), &with_endpoint, vec![]);
    assert_eq!(
        body.host_config.expect("host config").extra_hosts,
        Some(vec![
            "host.docker.internal:host-gateway".to_string(),
            "temps-node.internal:172.18.0.1".to_string(),
        ])
    );

    let mut sandbox = spec();
    sandbox.security = SecurityProfile::Untrusted;
    let body = container_create_body(&sandbox, &with_endpoint, vec![]);
    assert_eq!(body.host_config.expect("host config").extra_hosts, None);
    let mut data = spec();
    data.security = SecurityProfile::Data;
    let body = container_create_body(&data, &with_endpoint, vec![]);
    assert_eq!(body.host_config.expect("host config").extra_hosts, None);
}

/// Creates `spec` against a daemon answering the default bridge network
/// inspect as given, and returns the request's `ExtraHosts` and how often
/// the network was inspected.
async fn extra_hosts_created(
    spec: &InstanceSpec,
    bridge: Option<(u16, serde_json::Value)>,
) -> (serde_json::Value, usize) {
    use temps_docker_capture::{FakeDocker, Method};

    let fake = FakeDocker::start().await.unwrap();
    fake.allow_create(&spec.name);
    if let Some((status, body)) = bridge {
        fake.respond(Method::GET, "/networks/bridge", status, body);
    }
    DockerDriver::new(fake.docker())
        .create(spec, &attach())
        .await
        .unwrap();
    let creates = fake.creates();
    assert_eq!(creates.len(), 1);
    let inspects = fake
        .calls()
        .iter()
        .filter(|call| call.path == "/networks/bridge")
        .count();
    (
        creates[0].body["HostConfig"]["ExtraHosts"].clone(),
        inspects,
    )
}

/// With `"bridge": "none"` Docker refuses to start a container carrying
/// the entry, so every deployment would fail.
#[tokio::test]
async fn the_host_gateway_is_left_out_when_the_default_bridge_is_disabled() {
    let absent = Some((
        404,
        serde_json::json!({ "message": "network bridge not found" }),
    ));
    for security in [SecurityProfile::Trusted, SecurityProfile::HostPrivileged] {
        let mut deployment = spec();
        deployment.security = security;
        let (hosts, inspects) = extra_hosts_created(&deployment, absent.clone()).await;
        assert_eq!(hosts, serde_json::Value::Null, "{security:?}");
        assert_eq!(inspects, 1, "{security:?}");
    }
}

/// Only a definite "no such network" drops the entry.
#[tokio::test]
async fn the_host_gateway_is_kept_when_the_default_bridge_is_there_or_unknown() {
    for bridge in [
        None,
        Some((500, serde_json::json!({ "message": "daemon is busy" }))),
        Some((403, serde_json::json!({ "message": "not allowed" }))),
        Some((200, serde_json::json!([]))),
    ] {
        let (hosts, _) = extra_hosts_created(&spec(), bridge.clone()).await;
        assert_eq!(
            hosts,
            serde_json::json!([DEPLOYMENT_HOST_GATEWAY]),
            "{bridge:?}"
        );
    }
}

/// Nothing to resolve means nothing to ask the daemon.
#[tokio::test]
async fn a_container_without_the_host_gateway_never_inspects_the_bridge() {
    for security in [SecurityProfile::Untrusted, SecurityProfile::Data] {
        let mut other = spec();
        other.security = security;
        let (hosts, inspects) = extra_hosts_created(&other, None).await;
        assert_eq!(hosts, serde_json::Value::Null, "{security:?}");
        assert_eq!(inspects, 0, "{security:?}");
    }
}

#[test]
fn the_body_is_hardened_and_carries_the_spec() {
    let body = container_create_body(
        &spec(),
        &attach(),
        vec!["/srv/secrets/x:/run/secrets:ro".into()],
    );
    let host = body.host_config.as_ref().unwrap();
    assert_eq!(host.cap_drop, Some(vec!["ALL".into()]));
    assert_eq!(
        host.security_opt,
        Some(vec!["no-new-privileges:true".into()])
    );
    assert_eq!(host.pids_limit, Some(DEFAULT_PIDS_LIMIT));
    assert_eq!(host.init, Some(true));
    assert_eq!(
        host.binds,
        Some(vec![
            "/srv/secrets/x:/run/secrets:ro".into(),
            "temps-vol-1:/data".into()
        ]),
        "caller binds first, volumes after; none dropped"
    );
    assert_eq!(host.network_mode.as_deref(), Some("temps-app-network"));
    assert_eq!(host.memory, host.memory_swap, "swap is disabled");
    assert_eq!(body.env, Some(vec!["PORT=3000".into()]));
    assert_eq!(body.exposed_ports, Some(vec!["3000/tcp".into()]));
    let binding = &host.port_bindings.as_ref().unwrap()["3000/tcp"]
        .as_ref()
        .unwrap()[0];
    assert_eq!(binding.host_ip.as_deref(), Some("127.0.0.1"));
    assert_eq!(binding.host_port, None, "Docker picks the port");
}

#[test]
fn the_default_body_adds_no_capability() {
    let body = container_create_body(&spec(), &attach(), vec![]);
    let host = body.host_config.unwrap();
    assert_eq!(host.cap_add, None);
    assert_eq!(host.privileged, None);
    assert_eq!(hardened_host_config(vec![]).cap_add, None);
}

#[test]
fn a_read_only_root_keeps_only_the_named_folders_writable() {
    let mut s = spec();
    let host = |s: &InstanceSpec, binds: Vec<String>| {
        container_create_body(s, &attach(), binds)
            .host_config
            .expect("a host config")
    };
    let before = host(&s, vec![]);
    assert_eq!((before.readonly_rootfs, before.tmpfs), (None, None));

    s.read_only_root = ReadOnlyRoot::parse(&["/var/cache/nginx", "/data"]).ok();
    let after = host(&s, vec!["uploads:/data/:rw".to_string()]);
    assert_eq!(after.readonly_rootfs, Some(true));
    let mut folders: Vec<String> = after.tmpfs.expect("folders").into_keys().collect();
    folders.sort();
    assert_eq!(folders, ["/tmp", "/var/cache/nginx"], "/data is a volume");
    assert_eq!(after.cap_drop, before.cap_drop);
    assert_eq!(after.security_opt, before.security_opt);
}

#[test]
fn an_allowed_capability_is_added_and_every_other_hardening_stays() {
    let mut s = spec();
    s.capabilities = vec![
        ContainerCapability::NetBindService,
        ContainerCapability::NetBindService,
    ];
    for security in [SecurityProfile::Trusted, SecurityProfile::HostPrivileged] {
        s.security = security;
        let host = container_create_body(&s, &attach(), vec![])
            .host_config
            .unwrap();
        assert_eq!(
            host.cap_add,
            Some(vec!["NET_BIND_SERVICE".into()]),
            "{security:?}"
        );
        assert_eq!(host.cap_drop, Some(vec!["ALL".into()]));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges:true".into()]),
            "no-new-privileges is kept"
        );
        assert_eq!(host.pids_limit, Some(DEFAULT_PIDS_LIMIT));
        assert_eq!(host.init, Some(true));
        assert_eq!(host.privileged, None);
    }
}

#[test]
fn capabilities_are_ignored_for_sandboxes_and_databases() {
    let mut s = spec();
    s.capabilities = vec![ContainerCapability::NetBindService];
    for security in [SecurityProfile::Untrusted, SecurityProfile::Data] {
        s.security = security;
        let host = container_create_body(&s, &attach(), vec![])
            .host_config
            .unwrap();
        assert_eq!(host.cap_add, None, "{security:?}");
    }
}

#[test]
fn a_spec_pids_cap_overrides_the_default_and_only_identity_labels_are_added() {
    let mut s = spec();
    s.limits.pids = Some(2048);
    s.labels.clear();
    let body = container_create_body(&s, &Attachments::default(), vec![]);
    assert_eq!(body.host_config.as_ref().unwrap().pids_limit, Some(2048));
    let labels = body.labels.as_ref().unwrap();
    assert_eq!(labels.len(), temps_workload::labels::IDENTITY.len());
    assert!(temps_workload::labels::IDENTITY
        .iter()
        .all(|key| labels.contains_key(*key)));
    assert_eq!(body.host_config.as_ref().unwrap().binds, None);
}

#[test]
fn secret_values_never_reach_the_request() {
    let mut s = spec();
    s.secret_files.push(temps_workload::SecretFile {
        name: "API_TOKEN".into(),
        value: "seeded-token-value".into(),
    });
    let body = container_create_body(&s, &attach(), vec![]);
    let json = serde_json::to_string(&body).unwrap();
    assert!(!json.contains("seeded-token-value"), "{json}");
}

#[test]
fn restart_policies_map_one_to_one() {
    assert_eq!(
        restart_policy_name(RestartPolicy::Never),
        RestartPolicyNameEnum::NO
    );
    assert_eq!(
        restart_policy_name(RestartPolicy::Always),
        RestartPolicyNameEnum::ALWAYS
    );
    assert_eq!(
        restart_policy_name(RestartPolicy::OnFailure),
        RestartPolicyNameEnum::ON_FAILURE
    );
    assert_eq!(
        restart_policy_name(RestartPolicy::UnlessStopped),
        RestartPolicyNameEnum::UNLESS_STOPPED
    );
}

/// Answer the inspect of every image with `Config.User` set to `user`:
/// the owner of a spec's secret files is decided from it.
fn image_runs_as(fake: &temps_docker_capture::FakeDocker, user: &str) {
    fake.respond(
        temps_docker_capture::Method::GET,
        "/images/",
        200,
        serde_json::json!({ "Id": "sha256:4f2a9c1", "Config": { "User": user } }),
    );
}

#[tokio::test]
async fn secret_files_are_written_privately_and_bound_read_only() {
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    fake.allow_create("shop-production-31");
    image_runs_as(&fake, "1000:1000");
    let root = tempfile::tempdir().unwrap();
    let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
    let mut s = spec();
    s.secret_files.push(temps_workload::SecretFile {
        name: "API_TOKEN".into(),
        value: "seeded-token-value".into(),
    });
    let handle = driver.create(&s, &attach()).await.expect("created");

    let dir = root.path().join("shop-production-31");
    assert_eq!(
        std::fs::read_to_string(dir.join("API_TOKEN")).unwrap(),
        "seeded-token-value"
    );
    let create = &fake.creates()[0];
    let body = serde_json::to_string(&create.body).unwrap();
    assert!(
        body.contains(&format!("{}:/run/secrets:ro", dir.display())),
        "{body}"
    );
    assert!(!body.contains("seeded-token-value"), "{body}");

    driver.remove(&handle, true).await.expect("removed");
    assert!(!dir.exists(), "removing the instance removes its secrets");
}

#[tokio::test]
async fn a_failed_create_leaves_no_secrets_behind() {
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    image_runs_as(&fake, "1000:1000");
    let root = tempfile::tempdir().unwrap();
    let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
    let mut s = spec();
    s.secret_files.push(temps_workload::SecretFile {
        name: "API_TOKEN".into(),
        value: "v".into(),
    });
    driver.create(&s, &attach()).await.unwrap_err();
    // The create itself was attempted (the owner was decided) and failed.
    assert_eq!(fake.creates().len(), 1);
    assert!(!root.path().join("shop-production-31").exists());
}

/// When the owner of a spec's secret files cannot be decided, the
/// instance is refused with the reason before anything is written or
/// created: never given root-owned files its user could not read.
#[tokio::test]
async fn an_instance_whose_secret_owner_cannot_be_decided_is_refused() {
    let secret = || temps_workload::SecretFile {
        name: "API_TOKEN".into(),
        value: "v".into(),
    };

    // The image cannot be inspected (the fake answers 404).
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    fake.allow_create("shop-production-31");
    let root = tempfile::tempdir().unwrap();
    let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
    let mut s = spec();
    s.secret_files.push(secret());
    let err = driver.create(&s, &attach()).await.unwrap_err();
    assert!(matches!(err, DriverError::Secrets { .. }), "{err}");
    assert!(err.to_string().contains("inspecting image"), "{err}");
    assert!(fake.creates().is_empty(), "nothing reached Docker");
    assert!(!root.path().join("shop-production-31").exists());

    // A named user whose account files cannot be read: the helper
    // container that would read them is refused by the fake.
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    fake.allow_create("shop-production-31");
    image_runs_as(&fake, "node");
    let root = tempfile::tempdir().unwrap();
    let driver = DockerDriver::new(fake.docker()).with_secrets_root(root.path());
    let err = driver.create(&s, &attach()).await.unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, DriverError::Secrets { .. }), "{text}");
    assert!(
        text.contains("runs as USER 'node'") && text.contains("numeric USER"),
        "{text}"
    );
    assert!(
        fake.creates()
            .iter()
            .all(|create| create.name.as_deref() != Some("shop-production-31")),
        "the instance itself was not created"
    );
    assert!(!root.path().join("shop-production-31").exists());
}

#[tokio::test]
async fn the_trait_create_refuses_secret_files_it_cannot_place() {
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    let driver = DockerDriver::new(fake.docker());
    let mut s = spec();
    s.secret_files.push(temps_workload::SecretFile {
        name: "API_TOKEN".into(),
        value: "v".into(),
    });
    let err = driver.create(&s, &attach()).await.unwrap_err();
    assert!(matches!(err, DriverError::Secrets { .. }), "{err}");
    assert!(fake.creates().is_empty(), "nothing reached Docker");
}

#[tokio::test]
async fn create_errors_name_the_instance_and_the_driver() {
    let fake = temps_docker_capture::FakeDocker::start().await.unwrap();
    let driver = DockerDriver::new(fake.docker());
    let err = driver.create(&spec(), &attach()).await.unwrap_err();
    let text = err.to_string();
    assert!(
        text.starts_with("driver 'docker' failed to create instance 'shop-production-31'"),
        "{text}"
    );
    assert_eq!(fake.creates().len(), 1);
    assert_eq!(
        fake.creates()[0].name.as_deref(),
        Some("shop-production-31")
    );
}
