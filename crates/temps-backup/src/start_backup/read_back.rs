// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reads a finished dump with `pg_restore`, the tool somebody would restore it
//! with, and nothing of it is stored anywhere.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use bollard::container::LogOutput;
use bollard::query_parameters as options;
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::contents::{Contents, Reader};
use super::politely;
use crate::pre_migration::{
    backup_dir_identity, tail, CONTAINER_DIR_LABEL, CONTAINER_KIND, CONTAINER_KIND_LABEL,
};

const TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PIECE: usize = 64 * 1024;
/// Only the rows: a function of the schema could hold a line that looks like one.
const ARGS: [&str; 2] = ["--data-only", "--file=-"];

pub(super) async fn on_host(pg_restore: &Path, dump: &Path) -> Result<Contents, String> {
    let mut args: Vec<String> = ARGS.map(String::from).to_vec();
    args.push(dump.display().to_string());
    let (program, args) = politely(pg_restore, args);
    let read = async {
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| error.to_string())?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err("pg_restore has no output".to_string());
        };
        let said = tokio::spawn(async move {
            let mut said = Vec::new();
            // What it says matters only when it fails.
            let _ = stderr.read_to_end(&mut said).await;
            said
        });
        let mut reader = Reader::default();
        let mut piece = vec![0; PIECE];
        loop {
            match stdout.read(&mut piece).await {
                Ok(0) => break,
                Ok(read) => reader.feed(&piece[..read]),
                Err(error) => return Err(error.to_string()),
            }
        }
        let status = child.wait().await.map_err(|error| error.to_string())?;
        if !status.success() {
            return Err(tail(&said.await.unwrap_or_default()));
        }
        reader.finish()
    };
    in_time(read).await
}

/// In a container that has no network and gets the dump on its standard input.
pub(super) async fn in_container(image: &str, dump: &Path) -> Result<Contents, String> {
    // It is there from the dump, perhaps under another name.
    let image = crate::engines::image_pull::ensure_image_pulled_v2(image, "data keys")
        .await
        .map_err(|error| error.to_string())?
        .into_reference();
    let docker =
        bollard::Docker::connect_with_local_defaults().map_err(|error| error.to_string())?;
    let name = format!("temps-before-data-keys-check-{}", uuid::Uuid::new_v4());
    let mut labels =
        HashMap::from([(CONTAINER_KIND_LABEL.to_string(), CONTAINER_KIND.to_string())]);
    if let Some(directory) = dump.parent() {
        // So that one left behind is found and removed before the next backup.
        labels.insert(
            CONTAINER_DIR_LABEL.to_string(),
            backup_dir_identity(directory),
        );
    }
    let body = bollard::models::ContainerCreateBody {
        image: Some(image),
        entrypoint: Some(vec!["pg_restore".to_string()]),
        cmd: Some(ARGS.map(String::from).to_vec()),
        labels: Some(temps_workload::labels::pinned(labels)),
        open_stdin: Some(true),
        stdin_once: Some(true),
        host_config: Some(bollard::models::HostConfig {
            network_mode: Some("none".to_string()),
            // The output is the database: Docker must not keep it as a log.
            log_config: Some(bollard::models::HostConfigLogConfig {
                typ: Some("none".to_string()),
                config: None,
            }),
            // Little of a processor that others need.
            cpu_shares: Some(64),
            ..Default::default()
        }),
        ..Default::default()
    };
    docker
        .create_container(
            Some(
                options::CreateContainerOptionsBuilder::new()
                    .name(&name)
                    .build(),
            ),
            body,
        )
        .await
        .map_err(|error| error.to_string())?;
    let contents = in_time(stream_through(&docker, &name, dump)).await;
    let removed = docker
        .remove_container(
            &name,
            Some(
                options::RemoveContainerOptionsBuilder::new()
                    .force(true)
                    .build(),
            ),
        )
        .await;
    if let Err(error) = removed {
        tracing::warn!(container = name, %error, "Could not remove a container");
    }
    contents
}

async fn stream_through(
    docker: &bollard::Docker,
    name: &str,
    dump: &Path,
) -> Result<Contents, String> {
    let text = |error: bollard::errors::Error| error.to_string();
    let attached = docker
        .attach_container(
            name,
            Some(
                options::AttachContainerOptionsBuilder::new()
                    .stream(true)
                    .stdin(true)
                    .stdout(true)
                    .stderr(true)
                    .build(),
            ),
        )
        .await
        .map_err(text)?;
    docker
        .start_container(name, None::<options::StartContainerOptions>)
        .await
        .map_err(text)?;
    let mut output = attached.output;
    let mut input = attached.input;
    let send = async {
        let mut file = tokio::fs::File::open(dump).await?;
        // It closes its input when it has what it needs, or when it fails, which
        // its exit code then says.
        if tokio::io::copy(&mut file, &mut input).await.is_ok() {
            let _ = input.shutdown().await;
        }
        Ok::<_, std::io::Error>(())
    };
    let receive = async {
        let mut reader = Reader::default();
        let mut said = Vec::new();
        while let Some(piece) = output.next().await {
            match piece.map_err(text)? {
                LogOutput::StdOut { message } | LogOutput::Console { message } => {
                    reader.feed(&message)
                }
                LogOutput::StdErr { message } => said.extend_from_slice(&message),
                LogOutput::StdIn { .. } => {}
            }
        }
        Ok::<_, String>((reader, said))
    };
    let (sent, received) = tokio::join!(send, receive);
    sent.map_err(|error| error.to_string())?;
    let (reader, said) = received?;
    let mut wait = docker.wait_container(
        name,
        Some(options::WaitContainerOptionsBuilder::new().build()),
    );
    let code = match wait.next().await {
        Some(Ok(ended)) => ended.status_code,
        Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. })) => code,
        Some(Err(error)) => return Err(text(error)),
        None => return Err("the container did not say how it ended".to_string()),
    };
    if code != 0 {
        return Err(tail(&said));
    }
    reader.finish()
}

async fn in_time(
    read: impl std::future::Future<Output = Result<Contents, String>>,
) -> Result<Contents, String> {
    match tokio::time::timeout(TIMEOUT, read).await {
        Ok(contents) => contents,
        Err(_) => Err(format!(
            "it was not read within {} minutes",
            TIMEOUT.as_secs() / 60
        )),
    }
}
