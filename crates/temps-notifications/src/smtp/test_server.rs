// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A local SMTP server that goes silent where a test tells it to.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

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
    /// Accept everything once STARTTLS has encrypted the connection, with a
    /// self-signed certificate, and no message before that.
    StartTls,
    /// Accept everything over TLS from the first byte (SMTPS).
    ImplicitTls,
}

pub(crate) struct SmtpStub {
    pub port: u16,
    /// The recipient of every message taken in full, answered or not.
    received: Arc<Mutex<Vec<String>>>,
    connections: Arc<Mutex<usize>>,
    /// How often a client said QUIT.
    goodbyes: Arc<AtomicUsize>,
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
            goodbyes: Arc::default(),
            closed: Arc::new(Semaphore::new(0)),
        };
        let behaviours = behaviours.to_vec();
        let (received, connections, goodbyes, closed) = (
            stub.received.clone(),
            stub.connections.clone(),
            stub.goodbyes.clone(),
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
                let (received, goodbyes, closed) =
                    (received.clone(), goodbyes.clone(), closed.clone());
                tokio::spawn(async move {
                    serve(Box::new(stream), behaviour, &received, &goodbyes).await;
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

    pub fn goodbyes(&self) -> usize {
        self.goodbyes.load(Ordering::SeqCst)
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

fn self_signed() -> TlsAcceptor {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der());
    let config =
        rustls::ServerConfig::builder_with_provider(temps_core::tls_provider::crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key.unwrap())
            .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

async fn serve(
    stream: Box<dyn Stream>,
    behaviour: Behaviour,
    received: &Mutex<Vec<String>>,
    goodbyes: &AtomicUsize,
) {
    let mut stream = BufReader::new(stream);
    let mut encrypted = false;
    if behaviour == Behaviour::ImplicitTls {
        let Ok(tls) = self_signed().accept(stream.into_inner()).await else {
            return;
        };
        stream = BufReader::new(Box::new(tls));
        encrypted = true;
    }
    if behaviour != Behaviour::Silent && stream.write_all(b"220 stub ESMTP\r\n").await.is_err() {
        return;
    }
    let mut recipient = String::new();
    let mut in_message = false;
    let mut silent = behaviour == Behaviour::Silent;
    while !silent {
        let mut line = String::new();
        if matches!(stream.read_line(&mut line).await, Ok(0) | Err(_)) {
            return;
        }
        let line = line.trim_end();
        if line == "QUIT" && !in_message {
            goodbyes.fetch_add(1, Ordering::SeqCst);
        }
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
                    let _ = stream.write_all(b"250 queued\r\n").await;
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
            if behaviour == Behaviour::StartTls {
                let _ = stream.write_all(b"220 go ahead\r\n").await;
                let Ok(tls) = self_signed().accept(stream.into_inner()).await else {
                    return;
                };
                stream = BufReader::new(Box::new(tls));
                encrypted = true;
                continue;
            }
            silent = behaviour == Behaviour::StallInTls;
            "220 go ahead\r\n"
        } else if behaviour == Behaviour::StartTls && !encrypted {
            "530 encrypt the connection first\r\n"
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
            let _ = stream.write_all(b"221 bye\r\n").await;
            return;
        } else {
            "250 ok\r\n"
        };
        if stream.write_all(reply.as_bytes()).await.is_err() || stream.flush().await.is_err() {
            return;
        }
    }
    let mut ignored = Vec::new();
    let _ = stream.read_to_end(&mut ignored).await;
}
