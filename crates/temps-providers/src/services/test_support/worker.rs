// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A worker node for the manager's tests: its database row and an agent that
//! answers over mTLS and records what it was asked for.

use super::nodes_test_model;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use std::sync::{Arc, Mutex};
use temps_core::node_pki::{generate_cluster_ca, generate_node_keypair_csr, sign_node_csr};
use temps_entities::{nodes, settings};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) const OPERATION: &str = "/agent/services/operation";
pub(crate) const EXEC: &str = "/agent/services/exec";
/// The look-up of a cluster monitor's container, before a drop goes to it by the
/// ID in the answer. Answered, and left out of what the worker was asked, unless
/// a test looks up containers itself.
pub(crate) const MONITOR_LOOK_UP: &str = "/agent/services/cluster-member-0/status";
pub(crate) const MONITOR_ID: &str = "m0n1t0r";
/// An agent that has no operation route.
pub(crate) const NO_ROUTE: (&str, &str) = ("405 Method Not Allowed", "");
/// An agent whose host policy denies the operation.
pub(crate) const DENIED: (&str, &str) = (
    "403 Forbidden",
    r#"{"success":false,"data":null,"error":"refused","host_policy_denied":{"capability":"container_exec","node":"worker-3"}}"#,
);

/// An agent whose command ran and exited 0.
pub(crate) const DONE: (&str, &str) = (
    "200 OK",
    r#"{"success":true,"data":{"exit_code":0,"stdout":"","stderr":""},"error":null}"#,
);
/// An agent that hangs up without answering what it was asked.
pub(crate) const HANGS_UP: (&str, &str) = ("", "");

/// The path and body of the one HTTP/1 request on `stream`, read to its end.
async fn read_request(stream: &mut (impl AsyncReadExt + Unpin)) -> (String, Vec<u8>) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "the request ended early");
        request.extend_from_slice(&chunk[..read]);
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map(|value| value.trim().parse().unwrap())
            .unwrap_or_default();
        if request.len() >= end + 4 + length {
            let path = head.split(' ').nth(1).unwrap().to_string();
            return (path, request.split_off(end + 4));
        }
    }
}

/// Worker node 3, its agent running until this is dropped.
pub(crate) struct TestWorker {
    pub node: nodes::Model,
    /// The settings row holding the CA the worker's certificate is from.
    pub settings: settings::Model,
    asked: Arc<Mutex<Vec<String>>>,
    operations: Arc<Mutex<Vec<(String, String)>>>,
    agent: tokio::task::JoinHandle<()>,
}

impl TestWorker {
    /// An agent that answers a typed operation with `operation_answer` (a
    /// status line and a body), and runs what its free-form exec route is
    /// sent.
    pub async fn start(operation_answer: (&'static str, &'static str)) -> Self {
        Self::answering(move |_| operation_answer).await
    }

    /// An agent that answers a request for a path with `answer` of it, and
    /// runs what its free-form exec route is sent.
    pub async fn answering(
        answer: impl Fn(&str) -> (&'static str, &'static str) + Send + 'static,
    ) -> Self {
        let encryption =
            temps_core::EncryptionService::new_from_password("service-parameter-reveal-test");
        Self::known_to(&encryption, answer).await
    }

    /// [`Self::answering`], its secrets stored encrypted with `encryption`.
    pub async fn known_to(
        encryption: &temps_core::EncryptionService,
        answer: impl Fn(&str) -> (&'static str, &'static str) + Send + 'static,
    ) -> Self {
        temps_core::tls_provider::install_default();
        let ca = generate_cluster_ca().unwrap();
        let sans = ["127.0.0.1".to_string()];
        let csr = generate_node_keypair_csr("worker-3", &sans).unwrap();
        let signed = sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans).unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(signed.cert_pem.as_bytes()).unwrap()],
                PrivateKeyDer::from_pem_slice(csr.key_pem.as_bytes()).unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let paths = asked.clone();
        let operations = Arc::new(Mutex::new(Vec::new()));
        let named = operations.clone();
        let (private_key, public_key) = temps_core::worker_ingress::generate_ingress_key().unwrap();
        let agent = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = acceptor.accept(stream).await.unwrap();
                let (path, body) = read_request(&mut stream).await;
                if path == OPERATION {
                    let request =
                        temps_core::sealed_request::open_request(&private_key, &path, &body)
                            .expect("an operation is sealed for this worker");
                    let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
                    let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
                    named.lock().unwrap().push((
                        text(&request["operation"]["name"]),
                        text(&request["container_name"]),
                    ));
                }
                let (status, body) = if path == EXEC {
                    (
                        "200 OK",
                        r#"{"success":true,"data":{"exit_code":0,"stdout":"temps-fence:2:0/3000060","stderr":""},"error":null}"#,
                    )
                } else if path == MONITOR_LOOK_UP {
                    (
                        "200 OK",
                        r#"{"success":true,"data":{"container_name":"cluster-member-0","container_id":"m0n1t0r","running":true,"health":null},"error":null}"#,
                    )
                } else {
                    answer(&path)
                };
                if path != MONITOR_LOOK_UP {
                    paths.lock().unwrap().push(path);
                }
                if (status, body) == HANGS_UP {
                    continue;
                }
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            }
        });

        let mut settings = temps_config::AppSettings::default();
        settings.multi_node.cluster_ca_cert_pem = Some(ca.cert_pem);
        settings.multi_node.cluster_ca_key_encrypted =
            Some(encryption.encrypt_string(&ca.key_pem).unwrap());
        let settings = settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let mut node = nodes_test_model(3);
        node.address = format!("https://{address}");
        node.token_encrypted = Some(encryption.encrypt_string("node-token").unwrap());
        node.edge_public_key = Some(public_key);
        Self {
            node,
            settings,
            asked,
            operations,
            agent,
        }
    }

    /// The paths the agent was asked for, in order.
    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    /// The operations it was asked to run, each with its container, in order.
    pub fn operations(&self) -> Vec<(String, String)> {
        self.operations.lock().unwrap().clone()
    }
}

impl Drop for TestWorker {
    fn drop(&mut self) {
        self.agent.abort();
    }
}
