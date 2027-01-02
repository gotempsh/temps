// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Step 1: check what the plugins need before any of them is constructed.

use super::*;
use crate::commands::serve::startup_failure::error_chain_text;

/// Validate the console's hard dependencies before the plugin manager exists:
/// the Docker daemon (fatal only in the `full` profile) and a writable logs
/// directory. Missing GeoLite2 databases start downloading here, without being
/// waited for. Returns the Docker handle every
/// plugin resolves and whether a daemon actually answered.
pub(super) async fn validate_deps(
    profile: crate::commands::serve::ServeProfile,
    config: &ServerConfig,
    db: &Arc<DbConnection>,
    encryption_service: &Arc<EncryptionService>,
) -> anyhow::Result<(Arc<temps_core::DockerHandle>, bool)> {
    // PRE-VALIDATE all plugin dependencies BEFORE initializing plugin manager
    // This ensures clear error messages if any critical resources are missing
    debug!("Pre-validating plugin dependencies...");

    // 1. Validate Docker connectivity.
    //
    // In the `full` profile this is fatal and unchanged: that profile's entire
    // job is running containers here, so a missing daemon is a
    // misconfiguration the operator must see immediately.
    //
    // In `control-plane` the daemon is genuinely optional — the process runs
    // no workloads — so an unreachable one is reported at info level and
    // startup continues with no handle registered. Reachability is probed with
    // a real `ping`, not just client construction: a bollard client is a lazy
    // descriptor that "connects" successfully to a socket that does not exist,
    // and reporting `docker: true` on that basis would be a lie.
    debug!("Checking Docker daemon connectivity...");
    let (docker_handle, docker_available) = if profile.local_workloads_enabled() {
        // `full`: a daemon is this profile's entire job, so a missing one is a
        // misconfiguration the operator must see immediately. Probe it for
        // real rather than trusting client construction — a bollard client is
        // a lazy descriptor that "connects" successfully to a socket path
        // that does not exist, so construction alone proves nothing and
        // reporting `docker: true` on that basis would be a lie the console
        // shows to the operator.
        let client = bollard::Docker::connect_with_defaults()
            .map_err(|e| docker_unavailable_error(&error_chain_text(&e)))?;

        match tokio::time::timeout(DOCKER_PROBE_TIMEOUT, client.ping()).await {
            Ok(Ok(_)) => debug!("✓ Docker daemon is accessible"),
            // The whole chain: bollard's own message hides whether the socket
            // was missing or refused this user (`Permission denied`).
            Ok(Err(e)) => return Err(docker_unavailable_error(&error_chain_text(&e))),
            Err(_) => {
                return Err(docker_unavailable_error(&format!(
                    "the daemon did not answer a ping within {}s",
                    DOCKER_PROBE_TIMEOUT.as_secs()
                )))
            }
        }

        (temps_core::DockerHandle::available(Arc::new(client)), true)
    } else {
        // `control-plane`: no client is constructed at all. Not "constructed
        // and unused" — constructed. This profile is designed to run in a
        // container with no Docker socket and no DOCKER_HOST, where
        // `connect_with_defaults()` itself fails, and where any probe would
        // only produce a guaranteed error line on every boot. Every
        // daemon-dependent path resolves this handle and fails with a typed
        // `DockerUnavailable` naming the remedy.
        info!(
            profile = profile.as_str(),
            "Local workloads are disabled: no Docker client is constructed and no daemon is \
             contacted. Applications run on worker nodes joined with `temps join`; see \
             GET /api/platform/features"
        );
        (
            temps_core::DockerHandle::disabled(
                profile.as_str(),
                temps_core::CONTROL_PLANE_DOCKER_REASON,
            ),
            false,
        )
    };
    let docker_handle = Arc::new(docker_handle);

    // 2. Download the GeoLite2 databases that are missing, in the background
    debug!("Checking GeoLite2 databases...");
    // The license key is an admin setting on the `settings` row, not an env
    // var, so a startup download uses whatever the admin configured through
    // the UI -- the same value the scheduled refresh job reads each tick.
    // The settings cache has not loaded yet, so publish the private server
    // setting first: the download asks for it.
    temps_config::private_server::publish_stored(db).await?;
    let maxmind_license_key = configured_maxmind_license_key(db, encryption_service).await;
    download_missing_geolite2_databases(&config.data_dir, maxmind_license_key);

    // 3. Validate logs directory is writable
    debug!("Checking logs directory...");
    let logs_dir = config.data_dir.join("logs");
    if let Err(e) = std::fs::create_dir_all(&logs_dir) {
        return Err(anyhow::Error::new(
            crate::commands::serve::startup_failure::ConsoleStartupError::LogsDirectory {
                path: logs_dir.clone(),
                data_dir: config.data_dir.clone(),
                reason: e.to_string(),
            },
        ));
    }
    debug!("✓ Logs directory is accessible");

    debug!("✓ All plugin dependencies validated successfully");

    Ok((docker_handle, docker_available))
}

/// How long the `control-plane` profile waits for a Docker ping before
/// deciding the daemon is unavailable. Short on purpose: this runs on the
/// startup path, and "no daemon" is an expected, supported answer here.
const DOCKER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The operator-facing error for "this profile needs Docker and it isn't
/// there". Shared by both failure points so the remediation steps can't drift
/// apart; names the endpoint that was tried and where it came from.
fn docker_unavailable_error(reason: &str) -> anyhow::Error {
    anyhow::Error::new(
        crate::commands::serve::startup_failure::ConsoleStartupError::DockerUnavailable {
            endpoint: crate::docker_context::docker_endpoint().describe(),
            reason: reason.to_string(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::serve::startup_failure::ConsoleStartupError;
    use crate::commands::serve::ServeProfile;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn config(data_dir: &std::path::Path) -> ServerConfig {
        let mut config = ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            "postgres://localhost:5432/test".to_string(),
            None,
            Some("127.0.0.1:3001".to_string()),
        )
        .expect("server config builds");
        config.data_dir = data_dir.to_path_buf();
        config
    }

    /// A database with no settings row, so no MaxMind license key is set.
    fn db_without_settings() -> Arc<DbConnection> {
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<temps_entities::settings::Model>::new()])
                .into_connection(),
        )
    }

    fn encryption_service() -> Arc<EncryptionService> {
        Arc::new(
            EncryptionService::new("0123456789abcdef0123456789abcdef")
                .expect("a 32-byte key builds an encryption service"),
        )
    }

    /// A data directory that already holds both GeoLite2 databases, so the
    /// check never reaches the network.
    fn data_dir_with_geo_databases() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp data dir");
        std::fs::write(dir.path().join("GeoLite2-City.mmdb"), b"").expect("city db");
        std::fs::write(dir.path().join(temps_geo::ASN_DB_FILENAME), b"").expect("asn db");
        dir
    }

    #[tokio::test]
    async fn control_plane_never_contacts_docker_and_creates_the_logs_directory() {
        let dir = data_dir_with_geo_databases();
        let (docker_handle, docker_available) = validate_deps(
            ServeProfile::ControlPlane,
            &config(dir.path()),
            &db_without_settings(),
            &encryption_service(),
        )
        .await
        .expect("control-plane validation needs no Docker daemon");

        assert!(!docker_available);
        assert!(docker_handle.cloned().is_none(), "no client is constructed");
        assert!(dir.path().join("logs").is_dir());
    }

    /// Set only in the process
    /// [`a_hanging_geo_download_does_not_hold_up_the_console`] starts, because
    /// where downloads go is a process-wide proxy setting.
    const CHILD_HANGING_DOWNLOAD: &str = "TEMPS_TEST_HANGING_GEO_DOWNLOAD";

    #[allow(
        clippy::disallowed_methods,
        reason = "test: says whether this is the process the test below started"
    )]
    #[tokio::test]
    async fn hanging_geo_download_process() {
        if std::env::var_os(CHILD_HANGING_DOWNLOAD).is_none() {
            return;
        }
        // Accepts the connection and never answers.
        let hanging = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local listener");
        let address = hanging.local_addr().expect("its address");
        std::env::set_var("HTTPS_PROXY", format!("http://{address}"));
        let dir = tempfile::tempdir().expect("temp data dir");

        let started = std::time::Instant::now();
        validate_deps(
            ServeProfile::ControlPlane,
            &config(dir.path()),
            &db_without_settings(),
            &encryption_service(),
        )
        .await
        .expect("missing geo databases do not fail startup");
        let took = started.elapsed();

        // The download did start, and is still hanging.
        let _connection =
            tokio::time::timeout(std::time::Duration::from_secs(20), hanging.accept())
                .await
                .expect("the missing database is downloaded")
                .expect("accept the download");
        assert!(!dir.path().join(temps_geo::CITY_DB_FILENAME).exists());
        println!("validated_ms={}", took.as_millis());
        assert!(
            took < std::time::Duration::from_secs(15),
            "startup waited {took:?} for a download"
        );
    }

    #[test]
    fn a_hanging_geo_download_does_not_hold_up_the_console() {
        // The crate directory holds the bundled databases, and the working
        // directory is the first place they are looked for.
        let empty = tempfile::tempdir().expect("empty working directory");
        let output = std::process::Command::new(std::env::current_exe().expect("this binary"))
            .current_dir(empty.path())
            .args([
                "--exact",
                "commands::serve::console::startup::validate::tests::hanging_geo_download_process",
                "--nocapture",
            ])
            .env(CHILD_HANGING_DOWNLOAD, "1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .output()
            .expect("start the child process");
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && printed.contains("validated_ms="),
            "{printed}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn an_unwritable_logs_directory_names_the_path() {
        let dir = data_dir_with_geo_databases();
        // A file where the directory should be makes `create_dir_all` fail.
        std::fs::write(dir.path().join("logs"), b"").expect("blocking file");

        let error = validate_deps(
            ServeProfile::ControlPlane,
            &config(dir.path()),
            &db_without_settings(),
            &encryption_service(),
        )
        .await
        .expect_err("the logs directory cannot be created");

        match error.downcast_ref::<ConsoleStartupError>() {
            Some(ConsoleStartupError::LogsDirectory { path, data_dir, .. }) => {
                assert_eq!(path, &dir.path().join("logs"));
                assert_eq!(data_dir, dir.path());
            }
            other => panic!("expected LogsDirectory, got {other:?}"),
        }
    }

    #[test]
    fn docker_unavailable_error_carries_the_reason() {
        let error = docker_unavailable_error("the daemon did not answer a ping within 5s");
        match error.downcast_ref::<ConsoleStartupError>() {
            Some(ConsoleStartupError::DockerUnavailable { endpoint, reason }) => {
                assert!(!endpoint.is_empty(), "the endpoint tried is named");
                assert_eq!(reason, "the daemon did not answer a ping within 5s");
            }
            other => panic!("expected DockerUnavailable, got {other:?}"),
        }
    }
}
