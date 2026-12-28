// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The optional check on a replica's image, before its container exists.

use super::*;
use temps_deployer::image_admission::{
    AdmissionSubject, ImageAdmissionDecision, ImageAdmissionRequest,
};

/// Answers every question the same way and keeps what it was asked.
struct ScriptedAdmission {
    answer: Result<ImageAdmissionDecision, &'static str>,
    takes: std::time::Duration,
    asked: Mutex<Vec<ImageAdmissionRequest>>,
}

impl ScriptedAdmission {
    fn answering(answer: Result<ImageAdmissionDecision, &'static str>) -> Arc<Self> {
        Self::answering_after(std::time::Duration::ZERO, answer)
    }

    fn answering_after(
        takes: std::time::Duration,
        answer: Result<ImageAdmissionDecision, &'static str>,
    ) -> Arc<Self> {
        Arc::new(Self {
            answer,
            takes,
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl ImageAdmission for ScriptedAdmission {
    async fn admit(
        &self,
        request: &ImageAdmissionRequest,
    ) -> Result<ImageAdmissionDecision, Box<dyn std::error::Error + Send + Sync>> {
        self.asked.lock().unwrap().push(request.clone());
        tokio::time::sleep(self.takes).await;
        self.answer.clone().map_err(Into::into)
    }
}

fn checked_job(
    admission: &Arc<ScriptedAdmission>,
    deployer: &Arc<ScriptedDeployer>,
) -> DeployImageJob {
    builder()
        .image_builder(Arc::new(ImageWithEnv(Some(Vec::new()))))
        .image_admission(Some(admission.clone()))
        .build(deployer.clone())
        .expect("deploy job builds")
}

#[tokio::test]
async fn an_admitted_replica_runs_the_image_that_was_checked_not_its_tag() {
    let admission = ScriptedAdmission::answering(Ok(ImageAdmissionDecision::Admit));
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = checked_job(&admission, &deployer);
    let context = context_writing_to(&Arc::default());

    let _ = deploy(&job, &context, &deployer, &NodeAssignment::Local, false).await;

    let created = deployer.requests.lock().unwrap();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].image_name, "sha256:app:1");
    let asked = admission.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        (
            asked[0].deployment_id,
            asked[0].project_id,
            asked[0].environment_id,
            asked[0].node_id
        ),
        (
            context.deployment_id,
            context.project_id,
            context.environment_id,
            None
        )
    );
    match &asked[0].subject {
        AdmissionSubject::Image {
            reference,
            identity,
            ..
        } => {
            assert_eq!(reference, "app:1");
            assert_eq!(identity.id, "sha256:app:1");
            assert_eq!(
                identity.repo_digests,
                ["registry.example.test/app@sha256:abc"]
            );
        }
        _ => panic!("asked about something other than the image"),
    }
}

#[tokio::test]
async fn a_refused_or_failed_check_creates_nothing() {
    for (answer, reason, refused) in [
        (
            Ok(ImageAdmissionDecision::Refuse {
                reason: "not signed".to_string(),
            }),
            "not signed",
            true,
        ),
        (Err("the check broke"), "the check broke", false),
    ] {
        let admission = ScriptedAdmission::answering(answer);
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = checked_job(&admission, &deployer);
        let context = context_writing_to(&Arc::default());

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect_err("the replica must be refused");

        // Only a refusal is an answer about the image.
        assert_eq!(
            matches!(error, WorkflowError::ImageRefused { .. }),
            refused,
            "{error:?}"
        );
        assert!(error.detail().contains(reason));
        assert_nothing_created(&job, &deployer);
    }
}

/// The deployment holds its environment's lock while it waits.
#[tokio::test(start_paused = true)]
async fn a_check_that_never_answers_ends_the_deployment_and_creates_nothing() {
    let admission = ScriptedAdmission::answering_after(
        DEPLOYMENT_CHECK_TIMEOUT * 1_000,
        Ok(ImageAdmissionDecision::Admit),
    );
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = checked_job(&admission, &deployer);
    let context = context_writing_to(&Arc::default());

    let error = tokio::time::timeout(
        DEPLOYMENT_CHECK_TIMEOUT + std::time::Duration::from_secs(60),
        deploy(&job, &context, &deployer, &NodeAssignment::Local, false),
    )
    .await
    .expect("the deployment ends")
    .expect_err("the replica must be refused");

    assert!(execution_message(error)
        .contains("The check on image 'app:1' did not finish within 45 minutes"));
    assert_nothing_created(&job, &deployer);
}

#[tokio::test(start_paused = true)]
async fn a_slow_check_says_what_the_deployment_is_waiting_for() {
    for (seconds, said) in [(1, false), (60, true)] {
        let admission = ScriptedAdmission::answering_after(
            std::time::Duration::from_secs(seconds),
            Err("refused in the end"),
        );
        let deployer = Arc::new(ScriptedDeployer::default());
        let job = checked_job(&admission, &deployer);
        let writer: Arc<RecordingLogWriter> = Arc::default();
        let context = context_writing_to(&writer);

        let error = deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect_err("the replica must be refused");

        assert!(execution_message(error).contains("refused in the end"));
        let lines = writer.lines.lock().unwrap();
        assert_eq!(
            lines.iter().any(|l| l.contains("is being checked before")),
            said
        );
    }
}

#[tokio::test]
async fn an_image_that_cannot_be_read_is_refused() {
    let admission = ScriptedAdmission::answering(Ok(ImageAdmissionDecision::Admit));
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = builder()
        .image_admission(Some(admission.clone()))
        .build(deployer.clone())
        .expect("deploy job builds");
    let context = context_writing_to(&Arc::default());

    // This process has no image store, and the worker cannot be reached.
    for assignment in [NodeAssignment::Local, remote_on("10.0.0.9")] {
        let error = deploy(&job, &context, &deployer, &assignment, false)
            .await
            .expect_err("the replica must be refused");
        assert!(execution_message(error).contains("could not be read"));
    }

    assert_nothing_created(&job, &deployer);
}

#[tokio::test]
async fn without_a_rule_the_replica_is_created_from_its_tag() {
    let admission = ScriptedAdmission::answering(Ok(ImageAdmissionDecision::NotApplicable));
    let deployer = Arc::new(ScriptedDeployer::default());
    let job = checked_job(&admission, &deployer);
    let context = context_writing_to(&Arc::default());

    let _ = deploy(&job, &context, &deployer, &NodeAssignment::Local, false).await;

    assert_eq!(deployer.requests.lock().unwrap()[0].image_name, "app:1");
}
