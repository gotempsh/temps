// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::*;

const LOGIN_ID: &str = "7f1f8a3e-3f0c-4f43-9d0b-0a5a3c5f2b11";
const OTHER_LOGIN_ID: &str = "2c9e4b70-51d8-4a6e-8b1f-6d3e0f7a9c42";

/// What each parameter may do with text a hostile control plane puts in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handling {
    /// Not a string on the wire: any text is refused as malformed.
    Typed,
    /// Only values of one strict shape pass, and none of the payloads has it.
    Refused,
    /// Any text but a NUL is passed on whole: as one argument or as one
    /// environment value, never as part of either.
    Whole,
    /// [`Handling::Whole`], but a psql connection string is refused.
    DatabaseName,
    /// [`Handling::Whole`], and also written into a fixed SQL statement as
    /// one string literal.
    Literal,
    /// Quoted in the settings file a shell sources; see
    /// `walg_settings_survive_the_shell_that_reads_them`.
    Quoted,
    /// Read by nothing.
    Unused,
}

/// Every operation with working parameters, and how each parameter is
/// handled. `every_parameter_is_covered` fails when one is missing.
fn operations() -> Vec<(Value, BTreeMap<&'static str, Handling>)> {
    use Handling::*;
    let token = json!({"process": 171, "issued": 4});
    let token_fields = [("token.process", Typed), ("token.issued", Typed)];
    let table = |entries: &[(&'static str, Handling)]| entries.iter().copied().collect();
    vec![
        (
            json!({"name": "check_backup_tools", "tools": "wal_g"}),
            table(&[("tools", Typed)]),
        ),
        (
            json!({"name": "check_s3_reach", "host": "s3.example.com", "port": 443}),
            table(&[("host", Refused), ("port", Typed)]),
        ),
        (
            json!({
                "name": "list_postgres_databases", "username": "benign-user",
                "password": "benign-password", "database": "benign-database", "over_tcp": true
            }),
            table(&[
                ("username", Whole),
                ("password", Whole),
                ("database", DatabaseName),
                ("over_tcp", Typed),
            ]),
        ),
        (
            json!({"name": "drop_cluster_node", "node_name": "postgres-orders-2", "force": true}),
            table(&[("node_name", Refused), ("force", Typed)]),
        ),
        (
            json!({
                "name": "upgrade_cluster_auth", "step": "node_enforce",
                "autoctl_node_password": "benignA1", "replication_password": "benignB2"
            }),
            table(&[
                ("step", Typed),
                ("autoctl_node_password", Refused),
                ("replication_password", Refused),
            ]),
        ),
        (
            json!({
                "name": "repair_cluster_superuser", "username": "benign-user",
                "password": "benign-password", "database": "benign-database"
            }),
            table(&[
                ("username", Whole),
                ("password", Whole),
                // A psql variable here, never `-d`.
                ("database", Whole),
            ]),
        ),
        (
            json!({
                "name": "write_walg_settings",
                "destination": {
                    "bucket": "backups", "region": "eu-west-1",
                    "endpoint": "https://s3.example.com", "force_path_style": true,
                    "access_key_id": "benign-key", "secret_access_key": "benign-secret",
                    "session_token": "benign-session"
                },
                "walg_prefix": "s3://backups/orders"
            }),
            table(&[
                ("destination.bucket", Unused),
                ("destination.region", Quoted),
                ("destination.endpoint", Quoted),
                ("destination.force_path_style", Typed),
                ("destination.access_key_id", Quoted),
                ("destination.secret_access_key", Quoted),
                ("destination.session_token", Quoted),
                // Quoted too, once it starts like an S3 location.
                ("walg_prefix", Refused),
            ]),
        ),
        (json!({"name": "push_cluster_base_backup"}), table(&[])),
        (
            json!({
                "name": "enable_cluster_wal_archiving", "username": "benign-user",
                "password": "benign-password", "database": "benign-database"
            }),
            table(&[
                ("username", Whole),
                ("password", Whole),
                ("database", DatabaseName),
            ]),
        ),
        (json!({"name": "read_served_certificate"}), table(&[])),
        (
            json!({
                "name": "use_managed_certificate",
                "certificate_pem": "-----BEGIN CERTIFICATE-----\nMA==\n-----END CERTIFICATE-----\n",
                "private_key_pem": "-----BEGIN PRIVATE KEY-----\nMA==\n-----END PRIVATE KEY-----\n"
            }),
            table(&[("certificate_pem", Refused), ("private_key_pem", Refused)]),
        ),
        (json!({"name": "use_self_signed_certificate"}), table(&[])),
        (
            json!({
                "name": "read_postgres_identity", "admin_user": "benign-user",
                "admin_password": "benign-password", "port": 5432
            }),
            table(&[
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
            ]),
        ),
        (json!({"name": "install_project_login_guard"}), table(&[])),
        (
            json!({
                "name": "install_project_login_access", "login_id": LOGIN_ID,
                "databases": ["shop"], "admin_user": "benign-user",
                "admin_password": "benign-password", "port": 5432,
                "server_identity": "7300000000000000001:1750000000000000"
            }),
            table(&[
                ("login_id", Refused),
                ("databases.0", Refused),
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
                ("server_identity", Refused),
            ]),
        ),
        (
            json!({
                "name": "preview_project_login_server", "databases": ["benign-database"],
                "admin_user": "benign-user", "admin_password": "benign-password", "port": 5432
            }),
            table(&[
                ("databases.0", Literal),
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
            ]),
        ),
        (
            json!({
                "name": "preview_project_login_database", "database": "benign-database",
                "owner": "benign-owner",
                "admin_user": "benign-user", "admin_password": "benign-password", "port": 5432
            }),
            table(&[
                ("database", DatabaseName),
                ("owner", Literal),
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
            ]),
        ),
        (
            json!({
                "name": "hand_over_login_database", "database": "shop",
                "previous_login": LOGIN_ID, "next_login": OTHER_LOGIN_ID,
                "admin_user": "benign-user", "admin_password": "benign-password", "port": 5432
            }),
            table(&[
                ("database", Refused),
                ("previous_login", Refused),
                ("next_login", Refused),
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
            ]),
        ),
        (
            json!({
                "name": "settle_login_handover", "database": "shop",
                "previous_login": LOGIN_ID, "next_login": OTHER_LOGIN_ID,
                "admin_user": "benign-user", "admin_password": "benign-password", "port": 5432
            }),
            table(&[
                ("database", Refused),
                ("previous_login", Refused),
                ("next_login", Refused),
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
            ]),
        ),
        (
            json!({
                "name": "release_login_database", "database": "shop",
                "previous_login": LOGIN_ID, "still_members": [OTHER_LOGIN_ID],
                "admin_user": "benign-user", "admin_password": "benign-password", "port": 5432
            }),
            table(&[
                ("database", Refused),
                ("previous_login", Refused),
                ("still_members.0", Refused),
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
            ]),
        ),
        (
            json!({
                "name": "end_login_membership", "previous_login": LOGIN_ID,
                "next_login": OTHER_LOGIN_ID,
                "admin_user": "benign-user", "admin_password": "benign-password", "port": 5432
            }),
            table(&[
                ("previous_login", Refused),
                ("next_login", Refused),
                ("admin_user", Whole),
                ("admin_password", Whole),
                ("port", Typed),
            ]),
        ),
        (
            json!({"name": "fence_primary", "token": token}),
            table(&token_fields),
        ),
        (
            json!({"name": "lift_primary_fence", "token": token}),
            table(&token_fields),
        ),
        (
            json!({"name": "restore_fenced_primary", "token": token}),
            table(&token_fields),
        ),
        (
            json!({"name": "lift_standby_fence", "token": token}),
            table(&token_fields),
        ),
        (
            json!({"name": "check_standby_catch_up", "standby_node_id": 2, "fence_lsn": 9}),
            table(&[("standby_node_id", Typed), ("fence_lsn", Typed)]),
        ),
        (json!({"name": "repair_data_ownership"}), table(&[])),
    ]
}

/// Text that would do something if a shell, psql, libpq or `docker exec`
/// interpreted any of it.
const PAYLOADS: [&str; 15] = [
    "$(touch pwned)",
    "`touch pwned`",
    "x'; touch pwned; '",
    "x\"; touch pwned; \"",
    "x' || pg_read_file('/etc/passwd') || '",
    "\\! touch pwned",
    // Ends an `E''` literal that escapes only one of the two.
    "x\\'; SELECT 1 --",
    // A statement's own placeholders.
    "$1 $2; SELECT 1 --",
    "-c",
    "--command=SELECT 1",
    "x\ntouch pwned",
    "../../etc/passwd",
    "host=attacker.example sslmode=disable",
    "postgresql://attacker.example/postgres",
    "postgres://attacker.example/postgres",
];

/// The paths of every parameter in `value`, `a.b` for a nested one.
fn parameters(value: &Value, at: &str, found: &mut Vec<String>) {
    let join = |key: &str| {
        if at.is_empty() {
            key.to_string()
        } else {
            format!("{at}.{key}")
        }
    };
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if !(at.is_empty() && key == "name") {
                    parameters(value, &join(key), found);
                }
            }
        }
        Value::Array(items) => {
            for (index, value) in items.iter().enumerate() {
                parameters(value, &join(&index.to_string()), found);
            }
        }
        _ => found.push(at.to_string()),
    }
}

fn at<'a>(wire: &'a mut Value, path: &str) -> &'a mut Value {
    wire.pointer_mut(&format!("/{}", path.replace('.', "/")))
        .expect("the parameter exists")
}

/// What the agent does with a request's `operation`.
fn build(wire: Value) -> Result<ServiceOperationCommand, ServiceOperationRefusal> {
    service_operation_command(&ServiceOperation::from_wire(wire)?)
}

/// `command` with every argument and environment value that is exactly
/// `from` replaced by `to`, and how many there were.
fn with_value(
    command: &ServiceOperationCommand,
    from: &str,
    to: &str,
) -> (ServiceOperationCommand, usize) {
    let mut replaced = command.clone();
    let mut count = 0;
    for value in replaced
        .command
        .iter_mut()
        .chain(replaced.environment.iter_mut().map(|(_, value)| value))
    {
        if value == from {
            *value = to.to_string();
            count += 1;
        }
    }
    (replaced, count)
}

/// [`with_value`], and the same for `from` as an SQL string literal, which
/// must hold `to` escaped.
fn with_literal(
    command: &ServiceOperationCommand,
    from: &str,
    to: &str,
) -> (ServiceOperationCommand, usize) {
    let (mut replaced, whole) = with_value(command, from, to);
    let from = format!("E'{from}'");
    let to = format!("E'{}'", to.replace('\\', "\\\\").replace('\'', "\\'"));
    let mut count = 0;
    for argument in &mut replaced.command {
        count += argument.matches(&from).count();
        *argument = argument.replace(&from, &to);
    }
    // Zero unless it is a literal somewhere: that is what the row claims.
    (replaced, if count > 0 { whole + count } else { 0 })
}

#[test]
fn every_parameter_is_covered() {
    let operations = operations();
    let names: Vec<&str> = operations
        .iter()
        .map(|(wire, _)| wire["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ServiceOperation::NAMES);
    for (wire, handling) in operations {
        let mut found = Vec::new();
        parameters(&wire, "", &mut found);
        found.sort();
        let covered: Vec<&str> = handling.into_keys().collect();
        assert_eq!(found, covered, "{}", wire["name"]);
        // Nothing optional was left out of the fixture.
        let operation = ServiceOperation::from_wire(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&operation).unwrap(), wire);
        build(wire).expect("the fixture's own parameters are accepted");
    }
}

/// The control plane is the attacker here: whatever text it puts in any
/// parameter of any operation either stops the operation or reaches the
/// program as one whole value.
#[test]
fn no_parameter_can_change_the_command_it_is_part_of() {
    for (wire, handling) in operations() {
        let benign = build(wire.clone()).unwrap();
        for (path, handling) in handling {
            for payload in PAYLOADS.into_iter().chain(["x\0y"]) {
                let context = format!("{} {path} {payload:?}", wire["name"]);
                let mut hostile = wire.clone();
                let original = std::mem::replace(at(&mut hostile, path), json!(payload));
                let built = build(hostile);
                if let Err(refusal) = &built {
                    assert!(
                        !refusal.to_string().contains(payload),
                        "a refusal quotes the value: {context}"
                    );
                }
                let connection_string = payload.contains('=') || payload.starts_with("postgres");
                let whole = match handling {
                    Handling::Typed => {
                        assert!(
                            matches!(built, Err(ServiceOperationRefusal::Malformed { .. })),
                            "{context}: {built:?}"
                        );
                        continue;
                    }
                    Handling::Unused => {
                        assert_eq!(built.as_ref(), Ok(&benign), "{context}");
                        continue;
                    }
                    Handling::Quoted if !payload.contains(['\n', '\0']) => {
                        assert!(built.is_ok(), "{context}: {built:?}");
                        continue;
                    }
                    Handling::Refused | Handling::Quoted => false,
                    Handling::Whole | Handling::Literal => !payload.contains('\0'),
                    Handling::DatabaseName => !payload.contains('\0') && !connection_string,
                };
                if whole {
                    let replace = if handling == Handling::Literal {
                        with_literal
                    } else {
                        with_value
                    };
                    let (expected, places) = replace(&benign, original.as_str().unwrap(), payload);
                    assert!(places > 0, "{context}: not passed on whole");
                    assert_eq!(built.as_ref(), Ok(&expected), "{context}");
                } else {
                    assert!(
                        matches!(built, Err(ServiceOperationRefusal::InvalidParameter { .. })),
                        "{context}: {built:?}"
                    );
                }
            }
        }
    }
}

/// The script that writes the settings file, without the container's path, which
/// this host does not have.
#[cfg(unix)]
fn on_this_host(script: &str) -> String {
    script.replace("/var/lib/postgresql/", "./")
}

/// A step that fails while the settings are written fails the operation, so
/// no backup is pushed, and leaves the settings that were there: a full disk
/// must not end in half a file that reads as written.
#[cfg(unix)]
#[test]
fn walg_settings_that_were_not_written_whole_change_nothing() {
    let (wire, _) = operations()
        .into_iter()
        .find(|(wire, _)| wire["name"] == "write_walg_settings")
        .unwrap();
    let built = build(wire).unwrap();
    assert_eq!(
        built.user,
        Some("postgres"),
        "root's lock file shuts it out"
    );
    let script = on_this_host(&built.command[2]);
    assert!(
        !script.contains("AWS_"),
        "no credential on the command line"
    );
    let run = |broken: Option<&str>| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("walg.env"), "the older settings").unwrap();
        // Writes part of its output, then fails.
        let shadow = broken.map_or_else(String::new, |step| {
            format!("{step}() {{ command printf half; return 1; }}\n")
        });
        let output = std::process::Command::new("sh")
            .current_dir(dir.path())
            .args(["-c", &format!("{shadow}{script}")])
            .envs(built.environment.clone())
            .output()
            .unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            // Everything that replaces the file locks this one.
            .filter(|name| name != "walg.env.lock")
            .collect();
        assert_eq!(left, ["walg.env"], "no partial file stays behind");
        (
            output.status.success(),
            std::fs::read_to_string(dir.path().join("walg.env")).unwrap(),
        )
    };
    for step in ["printf", "chmod", "mv"] {
        assert_eq!(
            run(Some(step)),
            (false, "the older settings".to_string()),
            "{step}"
        );
    }
    let (written, settings) = run(None);
    assert!(written && settings.contains("WALG_S3_PREFIX"), "{settings}");
}

/// Runs the script that writes the settings file, and the shell that sources
/// it, with every payload in every value.
#[cfg(unix)]
#[test]
fn walg_settings_survive_the_shell_that_reads_them() {
    let (wire, _) = operations()
        .into_iter()
        .find(|(wire, _)| wire["name"] == "write_walg_settings")
        .unwrap();
    let variables = [
        ("destination.region", "AWS_REGION", ""),
        ("destination.endpoint", "AWS_ENDPOINT", ""),
        ("destination.access_key_id", "AWS_ACCESS_KEY_ID", ""),
        ("destination.secret_access_key", "AWS_SECRET_ACCESS_KEY", ""),
        ("destination.session_token", "AWS_SESSION_TOKEN", ""),
        ("walg_prefix", "WALG_S3_PREFIX", "s3://"),
    ];
    for payload in PAYLOADS {
        for (path, variable, before) in variables {
            let value = format!("{before}{payload}");
            let mut hostile = wire.clone();
            *at(&mut hostile, path) = json!(value);
            let built = build(hostile);
            if payload.contains('\n') {
                assert!(
                    matches!(built, Err(ServiceOperationRefusal::InvalidParameter { .. })),
                    "{path} {payload:?}: {built:?}"
                );
                continue;
            }
            let built = built.unwrap();
            assert_eq!(built.command[..2], ["sh", "-c"]);
            let dir = tempfile::tempdir().unwrap();
            let script = on_this_host(&built.command[2]);
            let output = std::process::Command::new("sh")
                .current_dir(dir.path())
                .args([
                    "-c",
                    &format!("({script})\n. ./walg.env\nprintf %s \"${variable}\""),
                ])
                .envs(built.environment.clone())
                .output()
                .unwrap();
            assert!(output.status.success(), "{path} {payload:?}: {output:?}");
            assert_eq!(String::from_utf8(output.stdout).unwrap(), value, "{path}");
            assert!(!dir.path().join("pwned").exists(), "{path} {payload:?}");
        }
    }
}

/// Values that fit a parameter's type but not its rule.
#[test]
fn values_outside_a_parameters_rule_are_refused_by_name() {
    let base = |name: &str| {
        operations()
            .into_iter()
            .map(|(wire, _)| wire)
            .find(|wire| wire["name"] == name)
            .unwrap()
    };
    let too_long = "x".repeat(MAX_TEXT_BYTES + 1);
    for (operation, parameter, value) in [
        ("check_s3_reach", "host", json!("")),
        ("check_s3_reach", "host", json!("-e")),
        // `/dev/tcp/<host>/<port>` must stay a connection.
        ("check_s3_reach", "host", json!("../../etc")),
        ("check_s3_reach", "host", json!("s3.example.com 1;id")),
        ("check_s3_reach", "port", json!(0)),
        ("drop_cluster_node", "node_name", json!("")),
        ("drop_cluster_node", "node_name", json!("--force")),
        (
            "upgrade_cluster_auth",
            "autoctl_node_password",
            json!("a:b"),
        ),
        ("upgrade_cluster_auth", "replication_password", json!("")),
        ("list_postgres_databases", "username", json!(too_long)),
        ("list_postgres_databases", "database", json!("dbname=x")),
        (
            "use_managed_certificate",
            "certificate_pem",
            // The other half of the pair.
            json!("-----BEGIN PRIVATE KEY-----\nMA==\n-----END PRIVATE KEY-----\n"),
        ),
        ("read_postgres_identity", "port", json!(0)),
        ("install_project_login_access", "port", json!(0)),
        ("preview_project_login_server", "port", json!(0)),
        // Each name fits; the statement holding them all would not fit one
        // argument, even when the names themselves are short.
        (
            "preview_project_login_server",
            "databases",
            json!(vec!["a"; 10_000]),
        ),
        (
            "preview_project_login_server",
            "databases",
            json!(vec!["'".repeat(MAX_TEXT_BYTES); 2]),
        ),
        ("preview_project_login_database", "port", json!(0)),
        ("hand_over_login_database", "port", json!(0)),
        ("settle_login_handover", "port", json!(0)),
        ("release_login_database", "port", json!(0)),
        ("end_login_membership", "port", json!(0)),
        ("hand_over_login_database", "database", json!("Shop")),
        ("settle_login_handover", "database", json!("")),
        (
            "release_login_database",
            "still_members",
            json!(vec![OTHER_LOGIN_ID; MAX_STATEMENT_BYTES / 48]),
        ),
        (
            "preview_project_login_database",
            "database",
            json!("dbname=x"),
        ),
        (
            "install_project_login_access",
            "databases",
            json!(["shop all all trust"]),
        ),
        (
            "install_project_login_access",
            "server_identity",
            json!("1:2:3"),
        ),
        (
            "write_walg_settings",
            "walg_prefix",
            json!("file:///var/lib"),
        ),
    ] {
        let mut wire = base(operation);
        wire[parameter] = value.clone();
        match build(wire) {
            Err(ServiceOperationRefusal::InvalidParameter {
                operation: refused,
                parameter: named,
                ..
            }) => assert_eq!((refused, named), (operation, parameter)),
            other => panic!("{operation} {parameter} {value}: {other:?}"),
        }
    }
}

/// A release that would revoke a membership another database still needs must
/// not be the way around a limit: only the argument's own length is one.
#[test]
fn a_release_keeps_as_many_members_as_one_argument_holds() {
    let mut wire = operations()
        .into_iter()
        .map(|(wire, _)| wire)
        .find(|wire| wire["name"] == "release_login_database")
        .unwrap();
    wire["still_members"] = json!(vec![OTHER_LOGIN_ID; 2_000]);
    let built = build(wire).expect("fits one argument");
    let statement = built.command.last().unwrap();
    assert!(statement.len() <= MAX_STATEMENT_BYTES);
    let role = format!("temps_project_{}", OTHER_LOGIN_ID.replace('-', ""));
    assert_eq!(statement.matches(&role).count(), 2_000);
}

/// The commands services depend on, spelled out: an edit that changes one,
/// or the user it runs as, shows here.
#[test]
fn operations_build_the_commands_services_depend_on() {
    let built = |operation: ServiceOperation| service_operation_command(&operation).unwrap();
    let plain = |words: &[&str], user: Option<&'static str>| ServiceOperationCommand {
        command: words.iter().map(|word| word.to_string()).collect(),
        environment: Vec::new(),
        user,
    };
    assert_eq!(
        built(ServiceOperation::CheckBackupTools {
            tools: BackupTools::WalG
        }),
        plain(&["which", "wal-g"], None)
    );
    assert_eq!(
        built(ServiceOperation::PushClusterBaseBackup {}),
        plain(
            &[
                "sh",
                "-c",
                ". /var/lib/postgresql/walg.env && wal-g backup-push /var/lib/postgresql/pgdata"
            ],
            Some("postgres")
        )
    );
    assert_eq!(
        built(ServiceOperation::DropClusterNode {
            node_name: "postgres-orders-2".into(),
            force: false
        }),
        ServiceOperationCommand {
            command: drop_node_command("postgres-orders-2", MonitorDrop::Graceful),
            environment: Vec::new(),
            user: Some("postgres"),
        }
    );
    let archiving = built(ServiceOperation::EnableClusterWalArchiving {
        username: "app".into(),
        password: "p".into(),
        database: "shop".into(),
    });
    assert_eq!(archiving.command[..5], ["psql", "-U", "app", "-d", "shop"]);
    assert_eq!(archiving.environment_lines(), ["PGPASSWORD=p"]);
    assert_eq!(archiving.user, Some("postgres"));

    // An empty password is a server that trusts its socket: PGPASSWORD stays
    // unset instead of being offered empty.
    let inventory = built(ServiceOperation::ListPostgresDatabases {
        username: "app".into(),
        password: String::new(),
        database: "template1".into(),
        over_tcp: false,
    });
    assert_eq!(inventory.environment, []);

    // Root is only for what needs it.
    assert_eq!(
        built(ServiceOperation::RepairDataOwnership {}).user,
        Some("root")
    );
    assert_eq!(
        built(ServiceOperation::InstallProjectLoginGuard {}).user,
        Some("0")
    );
    let token = SwitchoverToken {
        process: 0xab,
        issued: 4,
    };
    for (operation, script) in [
        (
            ServiceOperation::FencePrimary { token },
            fence_script(token.into()),
        ),
        (
            ServiceOperation::LiftPrimaryFence { token },
            unfence_script(token.into()),
        ),
        (
            ServiceOperation::RestoreFencedPrimary { token },
            restore_if_fenced_script(token.into()),
        ),
        (
            ServiceOperation::LiftStandbyFence { token },
            lift_standby_fence_script(token.into()),
        ),
    ] {
        assert_eq!(
            built(operation),
            plain(&["sh", "-c", &script], Some("postgres"))
        );
    }
}

/// The previews only read: PostgreSQL itself refuses a write in them.
#[test]
fn login_previews_run_read_only() {
    for name in [
        "preview_project_login_server",
        "preview_project_login_database",
    ] {
        let (wire, _) = operations()
            .into_iter()
            .find(|(wire, _)| wire["name"] == name)
            .unwrap();
        let built = build(wire).unwrap();
        assert_eq!(built.user, Some("postgres"));
        let options = built
            .environment
            .iter()
            .find(|(key, _)| key == "PGOPTIONS")
            .expect("PGOPTIONS");
        assert!(options.1.contains("default_transaction_read_only=on"));
    }
}

/// What moves a database between two logins names their roles, runs in that
/// database as one statement list, and is not held to reading.
#[test]
fn login_handovers_name_only_the_roles_of_their_logins() {
    let role = |id: &str| ProjectLoginAccess::role_name(uuid::Uuid::parse_str(id).unwrap());
    for (name, database) in [
        ("hand_over_login_database", "shop"),
        ("settle_login_handover", "shop"),
        ("release_login_database", "shop"),
        ("end_login_membership", "postgres"),
    ] {
        let (wire, _) = operations()
            .into_iter()
            .find(|(wire, _)| wire["name"] == name)
            .unwrap();
        let built = build(wire).unwrap();
        assert_eq!(built.user, Some("postgres"));
        assert!(
            !built
                .environment
                .iter()
                .any(|(_, value)| value.contains("read_only")),
            "{name}"
        );
        let after = |flag: &str| {
            let at = built.command.iter().position(|arg| arg == flag).unwrap();
            built.command[at + 1].as_str()
        };
        assert_eq!(after("-d"), database, "{name}");
        let statements = after("-c");
        assert!(statements.contains(&role(LOGIN_ID)), "{name}");
        assert!(statements.contains(&role(OTHER_LOGIN_ID)), "{name}");
    }
}

/// A check a signal ended says nothing about the image, so it is not "the
/// tools are missing", which would mean a lesser backup.
#[test]
fn a_tool_check_that_was_killed_is_not_a_missing_tool() {
    assert_eq!(tools_installed(0), Some(true));
    for missing in [1, 2, 126, 127] {
        assert_eq!(tools_installed(missing), Some(false), "{missing}");
    }
    for killed in [-1, 128, 137, 143, 255] {
        assert_eq!(tools_installed(killed), None, "{killed}");
    }
}

/// The sender names a login and its databases; the role and the access rules
/// are this node's.
#[test]
fn project_login_rules_are_derived_from_the_login() {
    let built = service_operation_command(&ServiceOperation::InstallProjectLoginAccess {
        login_id: LOGIN_ID.into(),
        databases: vec!["shop".into()],
        admin_user: "postgres".into(),
        admin_password: "p".into(),
        port: 5432,
        server_identity: "73".into(),
    })
    .unwrap();
    let login_id = uuid::Uuid::parse_str(LOGIN_ID).unwrap();
    let value = |key: &str| {
        built
            .environment
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(
        value("TEMPS_PROJECT_ROLE"),
        Some(ProjectLoginAccess::role_name(login_id).as_str())
    );
    assert_eq!(value("TEMPS_KEEP_PROJECT_HBA"), Some("1"));
    assert_eq!(value("TEMPS_PROJECT_POSTGRES_IDENTITY"), Some("73"));
    assert_eq!(value("TEMPS_RESET_PROJECT_HBA"), None);
}

/// An operation for the container that has a name now goes to it by its ID, once
/// that is confirmed. Without an answer that names one, or without the
/// confirmation, nothing is run. An agent that rejects the look-up would reject
/// the operation too, which is not asked for then.
#[tokio::test]
async fn an_operation_goes_to_the_container_that_was_found() {
    use crate::services::test_support::mock_service_manager_with_db;
    use crate::services::test_worker::{TestWorker, DONE, HANGS_UP, OPERATION};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;

    const LOOK_UP: &str = "/agent/services/postgres-orders-0/status";
    let drop_node = ServiceOperation::DropClusterNode {
        node_name: "postgres-orders-2".into(),
        force: false,
    };
    let run = |found: (&'static str, &'static str), confirmed: bool| {
        let drop_node = &drop_node;
        async move {
            let worker =
                TestWorker::answering(move |path| if path == LOOK_UP { found } else { DONE }).await;
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![worker.node.clone()]])
                .append_query_results([vec![worker.settings.clone()]])
                .into_connection();
            let confirm = async {
                confirmed
                    .then_some(())
                    .ok_or_else(|| ExternalServiceError::InternalError {
                        reason: "the name was taken".into(),
                    })
            };
            let ran = mock_service_manager_with_db(Arc::new(db))
                .run_operation_in_the_container_found(
                    Some(3),
                    "postgres-orders-0",
                    drop_node,
                    confirm,
                )
                .await;
            (ran, worker.asked(), worker.operations())
        }
    };
    const FOUND: (&str, &str) = (
        "200 OK",
        r#"{"success":true,"data":{"container_name":"postgres-orders-0","container_id":"01d0","running":true,"health":null},"error":null}"#,
    );

    let (ran, asked, operations) = run(FOUND, true).await;
    ran.expect("ran");
    assert_eq!(asked, [LOOK_UP, OPERATION]);
    assert_eq!(
        operations,
        [("drop_cluster_node".to_string(), "01d0".to_string())]
    );

    let (ran, asked, _) = run(FOUND, false).await;
    assert!(ran.unwrap_err().to_string().contains("the name was taken"));
    assert_eq!(asked, [LOOK_UP]);

    for (answer, rejected) in [
        (
            (
                "200 OK",
                r#"{"success":true,"data":{"container_name":"postgres-orders-0","container_id":null,"running":false,"health":null},"error":null}"#,
            ),
            Some(404),
        ),
        (
            (
                "401 Unauthorized",
                r#"{"success":false,"data":null,"error":"invalid token"}"#,
            ),
            Some(401),
        ),
        // As the agent's token check answers: no envelope.
        (("401 Unauthorized", "Invalid token"), Some(401)),
        (
            (
                "500 Internal Server Error",
                r#"{"success":false,"data":null,"error":"the daemon is restarting"}"#,
            ),
            None,
        ),
        (HANGS_UP, None),
    ] {
        let (ran, asked, _) = run(answer, true).await;
        let error = ran.unwrap_err();
        assert_eq!(asked, [LOOK_UP], "{answer:?}");
        assert_eq!(error.answered_without_running(), rejected.is_some());
        if let Some(expected) = rejected {
            assert!(
                matches!(&error, ExternalServiceError::ServiceOperationRejected { status, .. }
                    if *status == expected),
                "{error:?}"
            );
        }
    }
}

/// Parameters the worker would refuse are not sent: this manager has no
/// database to find the node in, and is not asked for one.
#[tokio::test]
async fn an_invalid_operation_is_refused_before_the_worker_is_contacted() {
    let manager = crate::services::test_support::control_plane_manager();
    let error = manager
        .run_service_operation(
            Some(7),
            "postgres-orders-1",
            &ServiceOperation::CheckS3Reach {
                host: "x;id".into(),
                port: 443,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ExternalServiceError::InvalidServiceOperation { container, .. }
                if container == "postgres-orders-1"
        ),
        "{error}"
    );
}
