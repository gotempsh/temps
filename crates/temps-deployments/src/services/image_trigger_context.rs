// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a deployment created from a queued job records about why it exists.

use super::deployment_sources::CONTINUES_DEPLOYMENT_KEY;
use super::job_processor::MANUAL_TRIGGER_CONTEXT_KEY;

/// `trigger` of a deployment that an image-source scan asked for.
pub(super) const IMAGE_SCAN_TRIGGER: &str = "image_automation";

/// Why a queued image deployment exists, as stored in the deployment's
/// `context_vars`. A failover names the deployment it recovers, an
/// image-source scan (ADR-140) names the source and what it resolved, and
/// anything else is the template one-click flow.
pub(super) fn image_deployment_trigger_context(
    job: &temps_core::DeployImageRequestedJob,
    durable_job_id: Option<uuid::Uuid>,
) -> serde_json::Value {
    if let Some(source_deployment_id) = job.recovery_of_deployment_id {
        return serde_json::json!({
            "trigger": "failover_recovery",
            "source": "docker_image",
            "recovery_of_deployment_id": source_deployment_id,
            "durable_job_id": durable_job_id,
        });
    }
    match &job.image_automation {
        Some(automation) => serde_json::json!({
            "trigger": IMAGE_SCAN_TRIGGER,
            "source": "docker_image",
            "image_source_id": automation.source_id,
            "image_tag": automation.tag,
            "image_digest": automation.digest,
            // Which attempt of the source: one deployment is created per
            // attempt, however often its request is delivered.
            "image_attempt": automation.attempt,
            "durable_job_id": durable_job_id,
        }),
        None => serde_json::json!({
            "trigger": "template_image",
            "source": "docker_image",
            "durable_job_id": durable_job_id,
            // The deployment whose workload this one moves to another node.
            CONTINUES_DEPLOYMENT_KEY: job.continues_deployment_id,
        }),
    }
}

/// [`image_deployment_trigger_context`] for a queued git deployment.
pub(super) fn git_deployment_trigger_context(
    job: &temps_core::GitPushEventJob,
    durable_job_id: Option<uuid::Uuid>,
) -> serde_json::Value {
    let mut context = if let Some(source_deployment_id) = job.recovery_of_deployment_id {
        serde_json::json!({
            "trigger": "failover_recovery",
            "source": "git",
            "recovery_of_deployment_id": source_deployment_id,
        })
    } else if let Some(source_deployment_id) = job.rollback_from_deployment_id {
        serde_json::json!({
            "trigger": "rollback",
            "source": "rebuild_from_source",
            "source_deployment_id": source_deployment_id,
        })
    } else {
        serde_json::json!({
            "trigger": "git_push",
            "source": "webhook",
        })
    };
    context["durable_job_id"] = serde_json::json!(durable_job_id);
    if job.manual_trigger {
        context[MANUAL_TRIGGER_CONTEXT_KEY] = true.into();
    }
    if let Some(moved) = job.continues_deployment_id {
        context[CONTINUES_DEPLOYMENT_KEY] = moved.into();
    }
    context
}

/// [`image_deployment_trigger_context`] for an uploaded source that is
/// deployed again: Temps only does that to move what already runs.
pub(super) fn source_bundle_trigger_context(
    job: &temps_core::RedeploySourceBundleRequestedJob,
    bundle_id: Option<i32>,
    durable_job_id: Option<uuid::Uuid>,
) -> serde_json::Value {
    let trigger = if job.recovery_of_deployment_id.is_some() {
        "failover_recovery"
    } else {
        "node_drain"
    };
    serde_json::json!({
        "trigger": trigger,
        "source": "uploaded_source",
        "redeploy_of_deployment_id": job.source_deployment_id,
        "recovery_of_deployment_id": job.recovery_of_deployment_id,
        CONTINUES_DEPLOYMENT_KEY: job.source_deployment_id,
        "bundle_id": bundle_id,
        "durable_job_id": durable_job_id,
    })
}

#[cfg(test)]
mod tests {
    use temps_core::{DeployImageRequestedJob, ImageAutomationTrigger};

    use super::*;

    fn image_job() -> DeployImageRequestedJob {
        DeployImageRequestedJob {
            project_id: 1,
            target_environment_id: Some(2),
            image_ref: "ghcr.io/org/app@sha256:abc".to_string(),
            health_check_path: None,
            command: None,
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            yields_to_newer: false,
            docker_socket_authorized: false,
            image_automation: None,
        }
    }

    #[test]
    fn an_image_deployment_records_why_it_exists() {
        let durable = uuid::Uuid::nil();

        let template = image_deployment_trigger_context(&image_job(), Some(durable));
        assert_eq!(template["trigger"], "template_image");
        assert_eq!(template["source"], "docker_image");
        assert_eq!(template["durable_job_id"], durable.to_string());
        assert!(template.get("image_source_id").is_none());

        let mut scanned = image_job();
        scanned.image_automation = Some(ImageAutomationTrigger {
            source_id: 9,
            tag: "v1.4.0".to_string(),
            digest: "sha256:abc".to_string(),
            attempt: 4,
        });
        let automation = image_deployment_trigger_context(&scanned, None);
        assert_eq!(automation["trigger"], "image_automation");
        assert_eq!(automation["source"], "docker_image");
        assert_eq!(automation["image_source_id"], 9);
        assert_eq!(automation["image_tag"], "v1.4.0");
        assert_eq!(automation["image_digest"], "sha256:abc");
        assert_eq!(automation["image_attempt"], 4);
        assert!(automation["durable_job_id"].is_null());

        // A failover recovery of a deployment that an image source created is
        // still a recovery: it names the deployment it replaces.
        scanned.recovery_of_deployment_id = Some(55);
        let recovery = image_deployment_trigger_context(&scanned, None);
        assert_eq!(recovery["trigger"], "failover_recovery");
        assert_eq!(recovery["recovery_of_deployment_id"], 55);
    }

    fn moves(context: serde_json::Value) -> bool {
        let deployment: temps_entities::deployments::Model =
            serde_json::from_value(serde_json::json!({
                "id": 7, "project_id": 1, "environment_id": 2, "slug": "app-7",
                "state": "pending", "context_vars": context,
                "docker_socket_mounted": false,
                "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
            }))
            .expect("a deployment");
        crate::services::deployment_sources::moves_running_workload(&deployment)
    }

    /// Taking a node out of service moves what runs on it, whatever it was
    /// deployed from. Each kind of move has to say so on the new deployment.
    #[test]
    fn every_way_to_move_a_workload_says_that_it_is_a_move() {
        let push = |continues: Option<i32>| temps_core::GitPushEventJob {
            owner: "example-owner".to_string(),
            repo: "example-repo".to_string(),
            branch: Some("main".to_string()),
            tag: None,
            commit: "0123456789abcdef".to_string(),
            project_id: 1,
            manual_trigger: true,
            deploy_caller: temps_core::docker_socket_grant::DeployCaller::Platform,
            rollback_from_deployment_id: None,
            target_environment_id: Some(2),
            recovery_of_deployment_id: None,
            continues_deployment_id: continues,
            yields_to_newer: false,
            commits: Vec::new(),
            clearance: temps_core::QueuedClearance::Settled,
        };
        let asked_for = git_deployment_trigger_context(&push(None), None);
        assert_eq!(asked_for["trigger"], "git_push");
        assert_eq!(asked_for[MANUAL_TRIGGER_CONTEXT_KEY], true);
        assert!(!moves(asked_for));
        let mut webhook = push(None);
        webhook.manual_trigger = false;
        let pushed = git_deployment_trigger_context(&webhook, None);
        assert!(pushed.get(MANUAL_TRIGGER_CONTEXT_KEY).is_none());
        assert!(moves(git_deployment_trigger_context(&push(Some(6)), None)));

        assert!(moves(source_bundle_trigger_context(
            &temps_core::RedeploySourceBundleRequestedJob {
                project_id: 1,
                environment_id: 2,
                source_deployment_id: 6,
                recovery_of_deployment_id: None,
                yields_to_newer: false,
            },
            Some(41),
            None,
        )));

        assert!(!moves(image_deployment_trigger_context(&image_job(), None)));
        let mut image = image_job();
        image.continues_deployment_id = Some(6);
        assert!(moves(image_deployment_trigger_context(&image, None)));
    }
}
