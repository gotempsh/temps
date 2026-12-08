// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A real Docker daemon whose API fails where a test says, for what happens
//! when a sequence of real operations breaks off in the middle.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};

/// What the error of a failing request says.
pub const INJECTED_MESSAGE: &str = "temps-docker-capture: injected failure";

struct Rule {
    /// How the path of the request ends, such as `/stop`.
    path_suffix: &'static str,
    /// How many such requests still succeed.
    succeed_first: usize,
}

/// Forwards to the local daemon until it is dropped.
pub struct FaultyDocker {
    addr: std::net::SocketAddr,
    rules: Arc<Mutex<Vec<Rule>>>,
    server: tokio::task::JoinHandle<()>,
}

impl FaultyDocker {
    /// `None` when there is no daemon at a local socket.
    pub async fn start() -> Option<Self> {
        let socket = local_socket()?;
        UnixStream::connect(&socket).await.ok()?;
        let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().ok()?;
        let rules = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn({
            let rules = rules.clone();
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    let (rules, socket) = (rules.clone(), socket.clone());
                    tokio::spawn(async move {
                        let _ = forward(client, &rules, &socket).await;
                    });
                }
            }
        });
        Some(Self {
            addr,
            rules,
            server,
        })
    }

    pub fn docker(&self) -> bollard::Docker {
        match bollard::Docker::connect_with_http(
            &format!("http://{}", self.addr),
            120,
            bollard::API_DEFAULT_VERSION,
        ) {
            Ok(docker) => docker,
            Err(error) => panic!("bollard rejected the address {}: {error}", self.addr),
        }
    }

    /// Fail requests whose path ends with `path_suffix`, after the first
    /// `succeed_first` of them.
    pub fn fail(&self, path_suffix: &'static str, succeed_first: usize) {
        lock(&self.rules).push(Rule {
            path_suffix,
            succeed_first,
        });
    }

    /// Nothing fails any more.
    pub fn heal(&self) {
        lock(&self.rules).clear();
    }
}

impl Drop for FaultyDocker {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test support: the daemon is found as every Docker client finds it"
)]
fn local_socket() -> Option<PathBuf> {
    match std::env::var("DOCKER_HOST") {
        Ok(host) => host.strip_prefix("unix://").map(PathBuf::from),
        Err(_) => Some(PathBuf::from("/var/run/docker.sock")),
    }
}

fn lock(rules: &Mutex<Vec<Rule>>) -> std::sync::MutexGuard<'_, Vec<Rule>> {
    rules
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn fails(rules: &Mutex<Vec<Rule>>, path: &str) -> bool {
    let mut rules = lock(rules);
    let Some(rule) = rules
        .iter_mut()
        .find(|rule| path.ends_with(rule.path_suffix))
    else {
        return false;
    };
    let fails = rule.succeed_first == 0;
    rule.succeed_first = rule.succeed_first.saturating_sub(1);
    fails
}

/// One request per connection, so that each one is seen.
async fn forward(
    mut client: TcpStream,
    rules: &Mutex<Vec<Rule>>,
    socket: &std::path::Path,
) -> std::io::Result<()> {
    let mut request = Vec::new();
    let head = loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        if client.read_buf(&mut request).await? == 0 {
            return Ok(());
        }
    };
    let line_end = request
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(head);
    let line = String::from_utf8_lossy(&request[..line_end]).into_owned();
    let target = line.split(' ').nth(1).unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default();
    if fails(rules, path) {
        let body = format!("{{\"message\":\"{INJECTED_MESSAGE}\"}}");
        let response = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        client.write_all(response.as_bytes()).await?;
        return client.shutdown().await;
    }
    let mut daemon = UnixStream::connect(socket).await?;
    daemon.write_all(&request[..line_end]).await?;
    daemon.write_all(b"\r\nConnection: close").await?;
    daemon.write_all(&request[line_end..]).await?;
    tokio::io::copy_bidirectional(&mut client, &mut daemon).await?;
    Ok(())
}
