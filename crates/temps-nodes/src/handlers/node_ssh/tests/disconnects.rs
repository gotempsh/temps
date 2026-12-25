// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Adding a server over SSH creates a pairing first. A console that
//! disconnects right after does not leave that pairing on its own: the
//! enrollment is still created and recorded.

use super::*;

/// Pairings that say when one was started and return it only once released.
#[derive(Default)]
struct GatedPairings {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl SshEnrollmentPairings for GatedPairings {
    async fn mesh_port(&self) -> Result<u16, Problem> {
        Ok(51820)
    }
    async fn start(
        &self,
        _context: AuditContext,
        _node_endpoint: SocketAddr,
        _name: Option<&str>,
    ) -> Result<StartedPairing, Problem> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(StartedPairing {
            id: 3,
            name: "worker-a".into(),
            code: Zeroizing::new("tpair1.test".into()),
        })
    }
    async fn reserved_networks(&self) -> Result<Vec<ReservedNetwork>, Problem> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn an_enrollment_is_recorded_after_the_console_disconnects() {
    let db = Arc::new(
        empty_db()
            .append_query_results([vec![count_row("running", 1)]])
            .append_exec_results([exec(1), exec(0)])
            .append_query_results([vec![count_row("running", 1)]])
            .append_query_results([vec![sample_model(7)]])
            .into_connection(),
    );
    let audits = Arc::new(Audits::default());
    let pairings = Arc::new(GatedPairings::default());
    let app = configure_ssh_routes().with_state(NodeSshState {
        enrollments: NodeSshEnrollmentService::new(
            db.clone(),
            Arc::new(temps_config::EnrollmentTokenService::new(db)),
            audits.clone(),
            temps_host_policy::LocalHostPolicy::unrestricted(),
        ),
        pairings: pairings.clone(),
        audit_service: audits.clone(),
        sensitive_action_authorizer: Arc::new(Authorizer(SensitiveActionDecision::Allow)),
    });
    let mut request = post_json("/nodes/ssh/enrollments", enrollment_body("198.51.100.7"));
    request.extensions_mut().insert(admin());
    request.extensions_mut().insert(metadata());

    let mut response = Box::pin(app.oneshot(request));
    tokio::select! {
        response = &mut response => panic!("answered before its pairing: {response:?}"),
        _ = pairings.started.notified() => {}
    }
    drop(response);
    pairings.release.notify_one();

    let recorded = async {
        loop {
            if audits
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|(operation, ..)| operation == "NODE_SSH_ENROLLMENT_STARTED")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), recorded)
        .await
        .expect("the enrollment is recorded although the console left");
}
