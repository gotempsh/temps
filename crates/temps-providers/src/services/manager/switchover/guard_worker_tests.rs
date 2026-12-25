// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The write guard's calls on a member that runs on a worker, from the node's
//! database row to the requests the worker's agent receives over mTLS.

use super::*;
use crate::externalsvc::postgres_role_reconciler::MemberFence;
use crate::externalsvc::postgres_switchover::command::OperationRefusal;
use crate::services::test_support::{
    mock_service_manager_with_db, nodes_test_model, service_member_model,
};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use std::sync::{Arc, Mutex};
use temps_core::node_pki::{generate_cluster_ca, generate_node_keypair_csr, sign_node_csr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OPERATION: &str = "/agent/services/operation";
const EXEC: &str = "/agent/services/exec";
/// An agent that has no operation route.
const NO_ROUTE: (&str, &str) = ("405 Method Not Allowed", "");

/// The path of the one HTTP/1 request on `stream`, read to its end.
async fn read_request(stream: &mut (impl AsyncReadExt + Unpin)) -> String {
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
            return head.split(' ').nth(1).unwrap().to_string();
        }
    }
}

/// `call` on a manager whose cluster 7 has one member, on a worker that
/// answers a typed operation with `operation_answer` (a status line and a
/// body) and runs what its free-form exec route is sent. Returns the paths
/// the worker was asked for as well.
async fn on_worker<T>(
    operation_answer: (&'static str, &'static str),
    call: impl AsyncFnOnce(&ExternalServiceManager, &MonitorNode) -> T,
) -> (T, Vec<String>) {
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
    let worker = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut stream = acceptor.accept(stream).await.unwrap();
            let path = read_request(&mut stream).await;
            let (status, body) = if path == EXEC {
                (
                    "200 OK",
                    r#"{"success":true,"data":{"exit_code":0,"stdout":"temps-fence:2:0/3000060","stderr":""},"error":null}"#,
                )
            } else {
                operation_answer
            };
            paths.lock().unwrap().push(path);
            let answer = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        }
    });

    let encryption =
        temps_core::EncryptionService::new_from_password("service-parameter-reveal-test");
    let mut settings = temps_config::AppSettings::default();
    settings.multi_node.cluster_ca_cert_pem = Some(ca.cert_pem);
    settings.multi_node.cluster_ca_key_encrypted =
        Some(encryption.encrypt_string(&ca.key_pem).unwrap());
    let settings = temps_entities::settings::Model {
        id: 1,
        data: settings.to_json(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let mut worker_row = nodes_test_model(3);
    worker_row.address = format!("https://{address}");
    worker_row.token_encrypted = Some(encryption.encrypt_string("node-token").unwrap());
    worker_row.edge_public_key = Some(
        temps_core::worker_ingress::generate_ingress_key()
            .unwrap()
            .1,
    );
    let mut member = service_member_model(1, 1, "primary");
    member.node_id = Some(3);
    let node = MonitorNode {
        nodename: member.container_name.clone(),
        reported_state: "primary".to_string(),
        goal_state: "demote_timeout".to_string(),
        ..Default::default()
    };
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![member]])
            .append_query_results([vec![worker_row]])
            .append_query_results([vec![settings]])
            .into_connection(),
    ));
    let result = call(&manager, &node).await;
    worker.abort();
    let asked = asked.lock().unwrap().clone();
    (result, asked)
}

/// A worker that is not updated yet still has its demoted primary fenced.
#[tokio::test]
async fn a_worker_without_operations_is_fenced_through_its_exec_route() {
    let (fenced, asked) = on_worker(NO_ROUTE, async |m, node| m.fence(7, node).await).await;
    assert!(
        matches!(
            fenced,
            Ok(FenceReport::Fenced {
                sessions_ended: 2,
                ..
            })
        ),
        "{fenced:?}"
    );
    assert_eq!(asked, [OPERATION, EXEC]);
}

#[tokio::test]
async fn a_worker_that_denies_the_fence_is_sent_nothing_else() {
    let denied = (
        "403 Forbidden",
        r#"{"success":false,"data":null,"error":"refused","host_policy_denied":{"capability":"container_exec","node":"worker-3"}}"#,
    );
    let (refused, asked) = on_worker(denied, async |m, node| m.fence(7, node).await).await;
    assert!(
        matches!(
            &refused,
            Err(MemberScriptError::Command {
                source: CommandError::TurnedDown {
                    refusal: OperationRefusal::HostPolicy(_),
                    ..
                },
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(asked, [OPERATION]);
}

/// The guard's third call neither fences nor lifts a fence, so a worker
/// without the operation is reported as one to update.
#[tokio::test]
async fn an_ownership_repair_never_becomes_a_command() {
    let (refused, asked) =
        on_worker(NO_ROUTE, async |m, node| m.repair_rejoin(7, node).await).await;
    assert!(
        matches!(
            &refused,
            Err(MemberScriptError::Command {
                source: CommandError::TurnedDown {
                    refusal: OperationRefusal::AgentOutdated { .. },
                    ..
                },
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(asked, [OPERATION]);
}
