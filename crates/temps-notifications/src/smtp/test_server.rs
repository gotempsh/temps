// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A local plaintext SMTP server that goes silent where a test tells it to.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// What one connection does. A silent connection stays open and is read until
/// the client closes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Behaviour {
    /// Accept everything.
    Answer,
    /// Accept the TCP connection and never say a word.
    Silent,
    /// Go silent when a command starts with this.
    StallOn(&'static str),
    /// Agree to STARTTLS, then never answer the TLS handshake.
    StallInTls,
    /// Take the whole message and never say whether it was accepted.
    StallAfterMessage,
    /// Accept one message, then close the connection.
    CloseAfterMessage,
}

pub(crate) struct SmtpStub {
    pub port: u16,
    /// The recipient of every message taken in full, answered or not.
    received: Arc<Mutex<Vec<String>>>,
    connections: Arc<Mutex<usize>>,
    /// One permit for every connection the client closed.
    closed: Arc<Semaphore>,
}

impl SmtpStub {
    /// Connections behave as listed, in the order they arrive. The last entry
    /// repeats.
    pub async fn start(behaviours: &[Behaviour]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stub = Self {
            port: listener.local_addr().unwrap().port(),
            received: Arc::default(),
            connections: Arc::default(),
            closed: Arc::new(Semaphore::new(0)),
        };
        let behaviours = behaviours.to_vec();
        let (received, connections, closed) = (
            stub.received.clone(),
            stub.connections.clone(),
            stub.closed.clone(),
        );
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let index = {
                    let mut connections = connections.lock().unwrap();
                    *connections += 1;
                    *connections - 1
                };
                let behaviour = behaviours[index.min(behaviours.len() - 1)];
                let (received, closed) = (received.clone(), closed.clone());
                tokio::spawn(async move {
                    serve(stream, behaviour, &received).await;
                    closed.add_permits(1);
                });
            }
        });
        stub
    }

    pub fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }

    pub fn connections(&self) -> usize {
        *self.connections.lock().unwrap()
    }

    /// Wait until the client has closed `count` connections.
    pub async fn wait_for_closed(&self, count: u32) {
        tokio::time::timeout(Duration::from_secs(10), self.closed.acquire_many(count))
            .await
            .expect("the client must close its connections")
            .unwrap()
            .forget();
    }
}

async fn serve(stream: TcpStream, behaviour: Behaviour, received: &Mutex<Vec<String>>) {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    if behaviour != Behaviour::Silent && write.write_all(b"220 stub ESMTP\r\n").await.is_err() {
        return;
    }
    let mut recipient = String::new();
    let mut in_message = false;
    let mut silent = behaviour == Behaviour::Silent;
    while !silent {
        let mut line = String::new();
        if matches!(read.read_line(&mut line).await, Ok(0) | Err(_)) {
            return;
        }
        let line = line.trim_end();
        let reply = if in_message {
            if line != "." {
                continue;
            }
            in_message = false;
            received.lock().unwrap().push(recipient.clone());
            match behaviour {
                Behaviour::StallAfterMessage => {
                    silent = true;
                    continue;
                }
                Behaviour::CloseAfterMessage => {
                    let _ = write.write_all(b"250 queued\r\n").await;
                    return;
                }
                _ => "250 queued\r\n",
            }
        } else if matches!(behaviour, Behaviour::StallOn(command) if line.starts_with(command)) {
            silent = true;
            continue;
        } else if line.starts_with("EHLO") {
            "250-stub\r\n250-STARTTLS\r\n250 AUTH PLAIN\r\n"
        } else if line == "STARTTLS" {
            silent = behaviour == Behaviour::StallInTls;
            "220 go ahead\r\n"
        } else if line.starts_with("AUTH") {
            "235 welcome\r\n"
        } else if line.starts_with("RCPT TO:<reject") {
            "550 no such user\r\n"
        } else if let Some(address) = line.strip_prefix("RCPT TO:") {
            recipient = address.trim_matches(['<', '>']).to_string();
            "250 ok\r\n"
        } else if line == "DATA" {
            in_message = true;
            "354 go ahead\r\n"
        } else if line == "QUIT" {
            let _ = write.write_all(b"221 bye\r\n").await;
            return;
        } else {
            "250 ok\r\n"
        };
        if write.write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
    let mut ignored = Vec::new();
    let _ = read.read_to_end(&mut ignored).await;
}
