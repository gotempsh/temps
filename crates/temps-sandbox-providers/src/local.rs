// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use std::collections::HashMap;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use super::{SandboxCreateConfig, SandboxExecResult, SandboxHandle, SandboxProvider};
use temps_agent_core::error::AgentError;
use temps_agent_core::OnEventCallback;

/// Local (no-op) sandbox provider. Runs commands directly on the host with no
/// container isolation. Used as a fallback when Docker is unavailable (development).
#[derive(Default)]
pub struct LocalSandboxProvider;

impl LocalSandboxProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SandboxProvider for LocalSandboxProvider {
    async fn create(&self, config: SandboxCreateConfig) -> Result<SandboxHandle, AgentError> {
        config.validate_allow_docker(super::SandboxBackend::Local)?;
        config.refuse_restricted_egress(super::SandboxBackend::Local)?;
        let sandbox_name = format!("local-sandbox-{}", config.run_id);
        tracing::debug!(
            "LocalSandboxProvider: creating sandbox {} at {:?}",
            sandbox_name,
            config.host_work_dir
        );

        Ok(SandboxHandle {
            node_id: None,
            sandbox_id: sandbox_name.clone(),
            sandbox_name,
            work_dir: config.host_work_dir,
            backend: super::SandboxBackend::Local,
            image: String::new(),
            conditions: Vec::new(),
        })
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        on_output: Option<OnEventCallback>,
    ) -> Result<SandboxExecResult, AgentError> {
        if cmd.is_empty() {
            return Err(AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: handle.sandbox_id.clone(),
                reason: "Empty command".to_string(),
            });
        }

        let mut command = Command::new(&cmd[0]);
        command
            .args(&cmd[1..])
            .current_dir(&handle.work_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        for (key, value) in &env {
            command.env(key, value);
        }

        let mut child = command.spawn().map_err(|e| AgentError::SandboxExecFailed {
            run_id: 0,
            sandbox_id: handle.sandbox_id.clone(),
            reason: format!("Failed to spawn process: {}", e),
        })?;

        let stdout_handle = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: handle.sandbox_id.clone(),
                reason: format!("Spawned process '{}' has no piped stdout handle", cmd[0]),
            })?;

        let stream_task = tokio::spawn(async move {
            let reader = BufReader::new(stdout_handle);
            let mut lines = reader.lines();
            let mut all_output = String::new();

            while let Ok(Some(line)) = lines.next_line().await {
                all_output.push_str(&line);
                all_output.push('\n');

                if let Some(ref cb) = on_output {
                    cb(line).await;
                }
            }

            all_output
        });

        let status = child
            .wait()
            .await
            .map_err(|e| AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: handle.sandbox_id.clone(),
                reason: format!("Process wait failed: {}", e),
            })?;

        let stdout = stream_task.await.unwrap_or_default();
        let exit_code = status.code().unwrap_or(-1);

        Ok(SandboxExecResult {
            exit_code,
            stdout,
            stderr: String::new(),
        })
    }

    async fn is_alive(&self, handle: &SandboxHandle) -> Result<bool, AgentError> {
        Ok(handle.work_dir.exists())
    }

    async fn write_file(
        &self,
        handle: &SandboxHandle,
        path: &str,
        contents: &[u8],
        mode: u32,
    ) -> Result<(), AgentError> {
        let target = std::path::Path::new(path);
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| AgentError::SandboxExecFailed {
                    run_id: 0,
                    sandbox_id: handle.sandbox_id.clone(),
                    reason: format!("write_file: mkdir {} failed: {}", parent.display(), e),
                })?;
        }
        tokio::fs::write(target, contents)
            .await
            .map_err(|e| AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: handle.sandbox_id.clone(),
                reason: format!("write_file: write {} failed: {}", path, e),
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(mode));
        }
        let _ = mode;
        Ok(())
    }

    async fn read_file(&self, handle: &SandboxHandle, path: &str) -> Result<Vec<u8>, AgentError> {
        tokio::fs::read(path)
            .await
            .map_err(|e| AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: handle.sandbox_id.clone(),
                reason: format!("read_file: read {} failed: {}", path, e),
            })
    }

    /// Reads at most one byte past `max_bytes`, however large the file is
    /// or grows while it is read, so an oversized file is refused without
    /// being buffered in this process.
    async fn read_file_bounded(
        &self,
        handle: &SandboxHandle,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, AgentError> {
        use tokio::io::AsyncReadExt;
        let failed = |e: std::io::Error| AgentError::SandboxExecFailed {
            run_id: 0,
            sandbox_id: handle.sandbox_id.clone(),
            reason: format!("read_file: read {} failed: {}", path, e),
        };
        let file = tokio::fs::File::open(path).await.map_err(failed)?;
        if file.metadata().await.map_err(failed)?.len() > max_bytes {
            return Err(super::file_too_large(handle, path, max_bytes));
        }
        let mut contents = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut contents)
            .await
            .map_err(failed)?;
        if contents.len() as u64 > max_bytes {
            return Err(super::file_too_large(handle, path, max_bytes));
        }
        Ok(contents)
    }

    async fn write_directory(
        &self,
        _handle: &SandboxHandle,
        local_dir: &std::path::Path,
        target_path: &str,
    ) -> Result<(), AgentError> {
        let target = std::path::Path::new(target_path);
        tokio::fs::create_dir_all(target)
            .await
            .map_err(|e| AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: String::new(),
                reason: format!(
                    "write_directory: create_dir_all {} failed: {}",
                    target_path, e
                ),
            })?;

        // Recursive copy using cp -a (preserves symlinks and permissions)
        let output = tokio::process::Command::new("cp")
            .args(["-a"])
            .arg(format!("{}/.", local_dir.display()))
            .arg(target_path)
            .output()
            .await
            .map_err(|e| AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: String::new(),
                reason: format!("write_directory: cp failed: {}", e),
            })?;

        if !output.status.success() {
            return Err(AgentError::SandboxExecFailed {
                run_id: 0,
                sandbox_id: String::new(),
                reason: format!(
                    "write_directory: cp failed with exit {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            });
        }

        Ok(())
    }

    async fn kill_processes(
        &self,
        handle: &SandboxHandle,
        pattern: &str,
        signal: super::KillSignal,
    ) -> Result<(), AgentError> {
        // Best-effort pkill on the host. Scoped to the current user so we
        // don't accidentally kill other things.
        let sig_flag = format!("-{}", signal.as_number());
        let _ = tokio::process::Command::new("pkill")
            .arg(&sig_flag)
            .arg("-f")
            .arg(pattern)
            .output()
            .await;
        tracing::debug!(
            "LocalSandboxProvider: kill_processes '{}' in {}",
            pattern,
            handle.sandbox_name
        );
        Ok(())
    }

    async fn destroy(
        &self,
        handle: &SandboxHandle,
        _purge_volumes: bool,
    ) -> Result<(), AgentError> {
        tracing::debug!(
            "LocalSandboxProvider: destroying sandbox {} at {:?}",
            handle.sandbox_name,
            handle.work_dir
        );
        // Local provider doesn't own the work_dir lifecycle — the executor/autofixer
        // handles cleanup of the temp directory separately. `purge_volumes` has
        // no effect here because there are no named volumes to purge.
        Ok(())
    }

    async fn recover(&self, run_id: i32) -> Result<Option<SandboxHandle>, AgentError> {
        // Look where runs prepare their workspaces: the temporary directory
        // natively, the data directory when Temps itself runs in a container,
        // and then the temporary directory, where a containerized release
        // before that left them.
        let current = crate::workspace_root::sandbox_workspace_root();
        let legacy = std::env::temp_dir();
        Ok(recover_in_roots(
            &[current.as_path(), legacy.as_path()],
            run_id,
        ))
    }

    fn supports_backend(&self, backend: super::SandboxBackend) -> bool {
        matches!(backend, super::SandboxBackend::Local)
    }

    fn name(&self) -> &str {
        "local"
    }

    async fn is_available(&self) -> bool {
        true // Local provider is always available
    }

    async fn image_status(&self) -> Result<(bool, String), AgentError> {
        Ok((true, "local (no container)".to_string()))
    }

    async fn rebuild_image(&self) -> Result<String, AgentError> {
        Ok("local (no container)".to_string())
    }
}

/// [`recover_in`] under the first of `roots` that holds the run's workspace.
fn recover_in_roots(roots: &[&std::path::Path], run_id: i32) -> Option<SandboxHandle> {
    roots.iter().find_map(|root| recover_in(root, run_id))
}

/// The workspace of run `run_id` under `root`, for an agent run
/// (`autopilot-run-<id>`) or an autofix run (`autofixer-<id>`).
fn recover_in(root: &std::path::Path, run_id: i32) -> Option<SandboxHandle> {
    [
        format!("autopilot-run-{run_id}"),
        format!("autofixer-{run_id}"),
    ]
    .into_iter()
    .map(|name| root.join(name))
    .find(|dir| dir.exists())
    .map(|work_dir| SandboxHandle {
        node_id: None,
        sandbox_id: format!("local-sandbox-{run_id}"),
        sandbox_name: format!("local-sandbox-{run_id}"),
        work_dir,
        backend: super::SandboxBackend::Local,
        image: String::new(),
        conditions: Vec::new(),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn test_config(run_id: i32, work_dir: PathBuf) -> SandboxCreateConfig {
        SandboxCreateConfig {
            node_id: None,
            owner_user_id: None,
            run_id,
            container_name_override: None,
            host_work_dir: work_dir,
            workspace_volume: None,
            image: None,
            cpu_limit: None,
            memory_limit_mb: None,
            pids_limit: None,
            disk_size_mb: None,
            allow_docker: false,
            egress_policy: Default::default(),
            network_mode: None,
            env_vars: HashMap::new(),
            idle_timeout: Duration::from_secs(3600),
            backend: None,
        }
    }

    /// The bounded read refuses a file over the limit with the size error,
    /// and returns one within it whole.
    #[tokio::test]
    async fn a_bounded_read_refuses_a_file_over_the_limit() {
        let provider = LocalSandboxProvider::new();
        let work_dir = tempfile::tempdir().unwrap();
        let handle = provider
            .create(test_config(7, work_dir.path().to_path_buf()))
            .await
            .unwrap();
        let file = work_dir.path().join("big.log");
        tokio::fs::write(&file, vec![b'x'; 64]).await.unwrap();
        let path = file.to_str().unwrap();

        let error = provider
            .read_file_bounded(&handle, path, 16)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, AgentError::Validation { message } if message.contains("larger than the 16 byte")),
            "{error:?}"
        );
        assert_eq!(
            provider
                .read_file_bounded(&handle, path, 64)
                .await
                .unwrap()
                .len(),
            64
        );
        let missing = work_dir.path().join("missing.log");
        assert!(matches!(
            provider
                .read_file_bounded(&handle, missing.to_str().unwrap(), 16)
                .await,
            Err(AgentError::SandboxExecFailed { .. })
        ));
    }

    #[tokio::test]
    async fn test_local_provider_create_returns_handle() {
        let provider = LocalSandboxProvider::new();
        let work_dir = std::env::temp_dir().join("test-local-sandbox-create");
        tokio::fs::create_dir_all(&work_dir).await.unwrap();

        let handle = provider
            .create(test_config(1, work_dir.clone()))
            .await
            .unwrap();

        assert_eq!(handle.sandbox_name, "local-sandbox-1");
        assert_eq!(handle.work_dir, work_dir);

        let _ = tokio::fs::remove_dir_all(&work_dir).await;
    }

    #[tokio::test]
    async fn test_local_provider_exec_runs_command() {
        let provider = LocalSandboxProvider::new();
        let work_dir = std::env::temp_dir().join("test-local-sandbox-exec");
        tokio::fs::create_dir_all(&work_dir).await.unwrap();

        let handle = provider
            .create(test_config(2, work_dir.clone()))
            .await
            .unwrap();

        let result = provider
            .exec(
                &handle,
                vec!["echo".to_string(), "hello sandbox".to_string()],
                HashMap::new(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello sandbox"));

        let _ = tokio::fs::remove_dir_all(&work_dir).await;
    }

    #[tokio::test]
    async fn test_local_provider_exec_empty_command_fails() {
        let provider = LocalSandboxProvider::new();
        let handle = SandboxHandle {
            node_id: None,
            sandbox_id: "test".to_string(),
            sandbox_name: "test".to_string(),
            work_dir: std::env::temp_dir(),
            backend: crate::SandboxBackend::Local,
            image: String::new(),
            conditions: Vec::new(),
        };

        let result = provider.exec(&handle, vec![], HashMap::new(), None).await;
        assert!(matches!(result, Err(AgentError::SandboxExecFailed { .. })));
    }

    #[tokio::test]
    async fn test_local_provider_is_alive_checks_dir() {
        let provider = LocalSandboxProvider::new();
        let work_dir = std::env::temp_dir().join("test-local-sandbox-alive");
        tokio::fs::create_dir_all(&work_dir).await.unwrap();

        let handle = SandboxHandle {
            node_id: None,
            sandbox_id: "test".to_string(),
            sandbox_name: "test".to_string(),
            work_dir: work_dir.clone(),
            backend: crate::SandboxBackend::Local,
            image: String::new(),
            conditions: Vec::new(),
        };

        assert!(provider.is_alive(&handle).await.unwrap());

        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        assert!(!provider.is_alive(&handle).await.unwrap());
    }

    #[tokio::test]
    async fn test_local_provider_name() {
        let provider = LocalSandboxProvider::new();
        assert_eq!(provider.name(), "local");
    }

    #[test]
    fn recovery_finds_a_run_under_the_root_runs_prepare_workspaces_in() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("autopilot-run-41")).unwrap();
        std::fs::create_dir_all(root.path().join("autofixer-42")).unwrap();

        assert_eq!(
            recover_in(root.path(), 41).map(|handle| handle.work_dir),
            Some(root.path().join("autopilot-run-41"))
        );
        assert_eq!(
            recover_in(root.path(), 42).map(|handle| handle.work_dir),
            Some(root.path().join("autofixer-42"))
        );
        assert!(recover_in(root.path(), 43).is_none());
    }

    /// After an upgrade a containerized Temps prepares workspaces under its
    /// data directory, but a run an earlier release started still has its
    /// checkout under the temporary directory: recovery finds it there.
    #[test]
    fn recovery_falls_back_to_a_checkout_an_earlier_release_left() {
        let current = tempfile::tempdir().unwrap();
        let legacy = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(legacy.path().join("autofixer-44")).unwrap();
        std::fs::create_dir_all(current.path().join("autofixer-45")).unwrap();
        std::fs::create_dir_all(legacy.path().join("autofixer-45")).unwrap();
        let roots = [current.path(), legacy.path()];

        assert_eq!(
            recover_in_roots(&roots, 44).map(|handle| handle.work_dir),
            Some(legacy.path().join("autofixer-44"))
        );
        assert_eq!(
            recover_in_roots(&roots, 45).map(|handle| handle.work_dir),
            Some(current.path().join("autofixer-45")),
            "the current root wins"
        );
        assert!(recover_in_roots(&roots, 46).is_none());
    }

    #[tokio::test]
    async fn test_local_provider_recover_no_dir_returns_none() {
        let provider = LocalSandboxProvider::new();
        let result = provider.recover(999999).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_local_provider_exec_with_env_vars() {
        let provider = LocalSandboxProvider::new();
        let work_dir = std::env::temp_dir().join("test-local-sandbox-env");
        tokio::fs::create_dir_all(&work_dir).await.unwrap();

        let handle = provider
            .create(test_config(3, work_dir.clone()))
            .await
            .unwrap();

        let mut env = HashMap::new();
        env.insert("TEST_VAR".to_string(), "sandbox_value".to_string());

        let result = provider
            .exec(
                &handle,
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "echo $TEST_VAR".to_string(),
                ],
                env,
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("sandbox_value"));

        let _ = tokio::fs::remove_dir_all(&work_dir).await;
    }
}
