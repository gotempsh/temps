// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Swap the S3 key inside a container's `walg.env`, and nothing else.
//!
//! PostgreSQL archives its WAL all day with the copy of the key a base backup
//! left in `walg.env`. When the key of the S3 source is a temporary one that
//! Temps renews, that copy has to follow it, or archiving fails once the old
//! key expires and PostgreSQL keeps all WAL until the disk is full.
//!
//! The file itself says where it archives, so a `walg.env` for another store
//! or bucket is left alone, and one that does not exist is never created: a refresh
//! never turns archiving on or moves it.

use std::time::Duration;

use bollard::Docker;

use super::exec_util::run_exec_as;
use super::naming::shell_escape;
use super::{EngineError, S3Credentials};

/// The variable that carries the new key to the script, which keeps it off
/// the command line any process in the container can read.
const KEY_LINES_VAR: &str = "TEMPS_WALG_KEY";

/// What [`replace_walg_env_key`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalgEnvKey {
    Replaced,
    /// There is no `walg.env`: archiving is not set up here.
    NotArchiving,
    /// `walg.env` archives somewhere else, with another key.
    OtherDestination,
    /// Somebody else, normally a base backup, was writing it at the same time.
    /// What they wrote has a current key too.
    ChangedMeanwhile,
}

/// Put the key of `s3` in the `walg.env` at `path` in `container`, if that file
/// archives to the endpoint and bucket of `s3`. The prefix, endpoint and every other line
/// stay as they are. No restart or reload is needed: `archive_command` reads
/// the file for every segment.
pub async fn replace_walg_env_key(
    docker: &Docker,
    container: &str,
    path: &str,
    s3: &S3Credentials,
) -> Result<WalgEnvKey, EngineError> {
    let failed = |reason: String| {
        EngineError::container_exec(
            container,
            format!("could not renew the S3 key in {path} of container '{container}': {reason}"),
        )
    };
    let lines = key_lines(s3).map_err(failed)?;
    // As a backup writes it, which for a store on this host is not as stored.
    let endpoint = s3.resolve_endpoint_for_container(docker, container).await;
    let result = run_exec_as(
        docker,
        container,
        vec![
            "sh".to_string(),
            "-c".to_string(),
            replace_key_script(path, s3, endpoint.as_deref()),
        ],
        Some(vec![format!("{KEY_LINES_VAR}={lines}")]),
        Duration::from_secs(60),
        // The owner of the file, never root: see `run_exec_as`.
        Some("postgres"),
    )
    .await
    .map_err(|error| failed(error.to_string()))?;
    match result.output.trim().lines().next_back().unwrap_or_default() {
        "replaced" => Ok(WalgEnvKey::Replaced),
        "absent" => Ok(WalgEnvKey::NotArchiving),
        "elsewhere" => Ok(WalgEnvKey::OtherDestination),
        "changed" => Ok(WalgEnvKey::ChangedMeanwhile),
        other => Err(failed(format!("unexpected answer {other:?}"))),
    }
}

/// The `export` lines of the key. A long-lived key has no session token line.
fn key_lines(s3: &S3Credentials) -> Result<String, String> {
    let session_token = s3.session_token.as_deref().filter(|t| !t.is_empty());
    [
        ("AWS_ACCESS_KEY_ID", Some(s3.access_key_id.as_str())),
        ("AWS_SECRET_ACCESS_KEY", Some(s3.secret_key.as_str())),
        ("AWS_SESSION_TOKEN", session_token),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|value| (name, value)))
    .map(|(name, value)| {
        if value.contains(['\r', '\n']) {
            return Err(format!("{name} must not contain CR or LF characters"));
        }
        Ok(format!("export {name}={}", shell_escape(value)))
    })
    .collect::<Result<Vec<_>, _>>()
    .map(|lines| lines.join("\n"))
}

/// Shell that holds the lock on the `walg.env` at `path` until it exits, or
/// exits after 30 seconds without it. Whoever replaces the file as `postgres`
/// takes it, so that none works from what another is replacing. It waits in a
/// loop because BusyBox has no `flock -w`. Never run it as root: `postgres`
/// could not open the lock file that creates.
pub fn lock_walg_env_script(path: &str) -> String {
    let lock = shell_escape(&format!("{path}.lock"));
    format!(
        "exec 9>>{lock} || exit 1; \
         if command -v flock >/dev/null 2>&1; then n=0; until flock -n 9; do \
         n=$((n+1)); [ $n -lt 30 ] || exit 4; sleep 1; done; fi; "
    )
}

/// Shell that swaps the key lines and prints which [`WalgEnvKey`] it was. It
/// holds the lock of [`lock_walg_env_script`], reads where the file
/// archives to without running it, and renames a complete new file over the old
/// one, or leaves it as it was. The scheme of the endpoint is not compared: files
/// from before endpoints were normalized have none.
fn replace_key_script(path: &str, s3: &S3Credentials, endpoint: Option<&str>) -> String {
    let env = shell_escape(path);
    let lock = lock_walg_env_script(path);
    // Not the path of the source too: not every backup puts it in the prefix.
    let base = shell_escape(&format!("s3://{}/", s3.bucket_name));
    let endpoint = endpoint.unwrap_or_default();
    let store = shell_escape(
        endpoint
            .split_once("://")
            .map_or(endpoint, |(_, store)| store)
            .trim_end_matches('/'),
    );
    format!(
        "umask 077; env={env}; [ -f \"$env\" ] || {{ echo absent; exit 0; }}; \
         {lock}\
         before=$(cksum < \"$env\") || exit 1; \
         value() {{ sed -n \"s/^export $1=//p\" \"$env\" | tr -d \"'\"; }}; \
         case \"$(value WALG_S3_PREFIX)\" in {base}*) ;; *) echo elsewhere; exit 0;; esac; \
         store=$(value AWS_ENDPOINT | sed 's|^[a-z]*://||; s|/*$||'); \
         [ \"$store\" = {store} ] || {{ echo elsewhere; exit 0; }}; \
         tmp=\"$env.key.$$\"; \
         if grep -vE '^export AWS_(ACCESS_KEY_ID|SECRET_ACCESS_KEY|SESSION_TOKEN)=' \"$env\" > \"$tmp\" \
         && printf '%s\\n' \"${KEY_LINES_VAR}\" >> \"$tmp\" && chmod 600 \"$tmp\"; then \
         if [ \"$(cksum < \"$env\")\" != \"$before\" ]; then rm -f \"$tmp\"; echo changed; exit 0; fi; \
         mv -f \"$tmp\" \"$env\" && echo replaced && exit 0; fi; \
         rm -f \"$tmp\"; exit 1"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s3(session_token: Option<&str>) -> S3Credentials {
        S3Credentials {
            access_key_id: "new-id".to_string(),
            secret_key: "new'secret".to_string(),
            session_token: session_token.map(str::to_string),
            region: "auto".to_string(),
            endpoint: Some("https://s3.example.test".to_string()),
            bucket_name: "backups".to_string(),
            bucket_path: "base".to_string(),
            force_path_style: true,
        }
    }

    /// Run the script against a file on this machine, as the container would.
    fn run(before: Option<&str>, s3: &S3Credentials) -> (String, Option<String>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walg.env");
        if let Some(before) = before {
            std::fs::write(&path, before).unwrap();
        }
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(replace_key_script(
                path.to_str().unwrap(),
                s3,
                s3.endpoint.as_deref(),
            ))
            .env(KEY_LINES_VAR, key_lines(s3).unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "walg.env.lock")
            .collect();
        left.sort();
        (
            String::from_utf8(output.stdout).unwrap().trim().to_string(),
            std::fs::read_to_string(&path).ok(),
            left,
        )
    }

    const OLD: &str = "# temps-walg-attempt 1\n\
        export WALG_S3_PREFIX='s3://backups/base/walg'\n\
        export AWS_ACCESS_KEY_ID='old-id'\n\
        export AWS_SECRET_ACCESS_KEY='old-secret'\n\
        export AWS_REGION='auto'\n\
        export AWS_SESSION_TOKEN='old-token'\n\
        export AWS_ENDPOINT='https://s3.example.test'\n\
        export AWS_S3_FORCE_PATH_STYLE='true'\n";

    #[test]
    fn only_the_key_changes() {
        let (answer, after, left) = run(Some(OLD), &s3(Some("new-token")));
        assert_eq!(answer, "replaced");
        assert_eq!(
            after.unwrap(),
            "# temps-walg-attempt 1\n\
             export WALG_S3_PREFIX='s3://backups/base/walg'\n\
             export AWS_REGION='auto'\n\
             export AWS_ENDPOINT='https://s3.example.test'\n\
             export AWS_S3_FORCE_PATH_STYLE='true'\n\
             export AWS_ACCESS_KEY_ID='new-id'\n\
             export AWS_SECRET_ACCESS_KEY='new'\\''secret'\n\
             export AWS_SESSION_TOKEN='new-token'\n"
        );
        assert_eq!(left, ["walg.env"], "nothing with a key is left behind");
    }

    #[test]
    fn a_long_lived_key_leaves_no_old_session_token() {
        for none in [None, Some("")] {
            let (answer, after, _) = run(Some(OLD), &s3(none));
            assert_eq!(answer, "replaced");
            assert!(!after.unwrap().contains("AWS_SESSION_TOKEN"));
        }
    }

    #[test]
    fn a_file_for_another_destination_or_none_at_all_is_left_alone() {
        for other in [
            // The same bucket name on another store.
            OLD.replace("https://s3.example.test", "http://minio:9000"),
            OLD.replace("export AWS_ENDPOINT='https://s3.example.test'\n", ""),
            OLD.replace("s3://backups/", "s3://backups-old/"),
            OLD.replace("s3://backups/", "s3://elsewhere/"),
            "export AWS_ACCESS_KEY_ID='old-id'\n".to_string(),
        ] {
            let (answer, after, left) = run(Some(&other), &s3(None));
            assert_eq!(answer, "elsewhere", "{other}");
            assert_eq!(after.as_deref(), Some(other.as_str()));
            assert_eq!(left, ["walg.env"]);
        }
        let (answer, after, left) = run(None, &s3(None));
        assert_eq!(answer, "absent");
        assert_eq!(after, None);
        assert!(left.is_empty());
    }

    #[test]
    fn the_destination_is_recognised_however_a_backup_wrote_it() {
        for same in [
            OLD.replace("https://s3.example.test", "s3.example.test/"),
            // Without the path of the source.
            OLD.replace("/base/walg", "/external_services/postgres/db/walg"),
        ] {
            assert_eq!(run(Some(&same), &s3(None)).0, "replaced", "{same}");
        }
    }

    #[test]
    fn what_was_written_can_be_read_by_archive_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walg.env");
        let (_, after, _) = run(Some(OLD), &s3(Some("t")));
        std::fs::write(&path, after.unwrap()).unwrap();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                ". {} && printf '%s|%s|%s' \"$WALG_S3_PREFIX\" \"$AWS_SECRET_ACCESS_KEY\" \
                 \"$AWS_SESSION_TOKEN\"",
                path.display()
            ))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "s3://backups/base/walg|new'secret|t"
        );
    }

    #[test]
    fn a_line_break_in_the_key_is_refused() {
        assert!(key_lines(&s3(Some("a\nexport PATH=/evil"))).is_err());
    }

    /// In a real container, as the user the database runs as.
    #[tokio::test]
    async fn it_works_in_a_container_as_postgres() {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            eprintln!("skipping: Docker is not available");
            return;
        };
        if docker.ping().await.is_err() {
            eprintln!("skipping: Docker is not available");
            return;
        }
        temps_docker_util::pull_image(&docker, temps_docker_util::PullSpec::new("busybox:1.36"))
            .await
            .unwrap();
        let name = format!("temps-walg-env-key-test-{}", uuid::Uuid::new_v4().simple());
        docker
            .create_container(
                Some(
                    bollard::query_parameters::CreateContainerOptionsBuilder::new()
                        .name(&name)
                        .build(),
                ),
                bollard::models::ContainerCreateBody {
                    image: Some("busybox:1.36".to_string()),
                    cmd: Some(vec![
                        "sh".to_string(),
                        "-c".to_string(),
                        "mkdir -p /var/lib && adduser -D -h /var/lib/postgresql postgres && touch /ready; sleep 300"
                            .to_string(),
                    ]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let outcome = in_container(&docker, &name).await;
        let _ = docker
            .remove_container(
                &name,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await;
        let (absent, replaced, listing) = outcome.unwrap();
        assert_eq!(absent, WalgEnvKey::NotArchiving);
        assert_eq!(replaced, WalgEnvKey::Replaced);
        assert_eq!(listing.trim(), "-rw------- postgres\nnew-token");
    }

    async fn in_container(
        docker: &Docker,
        name: &str,
    ) -> Result<(WalgEnvKey, WalgEnvKey, String), Box<dyn std::error::Error>> {
        let path = "/var/lib/postgresql/walg.env";
        let sh = |script: String| {
            run_exec_as(
                docker,
                name,
                vec!["sh".to_string(), "-c".to_string(), script],
                None,
                Duration::from_secs(30),
                Some("postgres"),
            )
        };
        docker
            .start_container(
                name,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await?;
        // The user exists a moment after the container starts.
        for _ in 0..50 {
            if sh("[ -e /ready ]".to_string()).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let s3 = s3(Some("new-token"));
        let absent = replace_walg_env_key(docker, name, path, &s3).await?;
        sh(format!("printf %s {} > {path}", shell_escape(OLD))).await?;
        // It waits for another writer, also where `flock` is BusyBox's.
        let other_writer = sh(format!(
            "exec 9>>{path}.lock; flock 9; touch /tmp/locked; sleep 3"
        ));
        let renewal = async {
            for _ in 0..100 {
                if sh("[ -e /tmp/locked ]".to_string()).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let started = std::time::Instant::now();
            let outcome = replace_walg_env_key(docker, name, path, &s3).await;
            (outcome, started.elapsed())
        };
        let (other_writer, (replaced, waited)) = tokio::join!(other_writer, renewal);
        other_writer?;
        let replaced = replaced?;
        assert!(waited > Duration::from_secs(1), "{waited:?}");
        let listing = sh(format!(
            "ls -l {path} | awk '{{print $1, $3}}'; . {path}; echo \"$AWS_SESSION_TOKEN\""
        ))
        .await?;
        Ok((absent, replaced, listing.output))
    }
}
