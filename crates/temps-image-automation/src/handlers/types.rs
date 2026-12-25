// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response types for image sources.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_core::{AuditLogger, ProjectAccessChecker};
use temps_entities::environment_image_sources as sources;
use utoipa::{IntoParams, ToSchema};

use crate::policy::PolicyKind;
use crate::services::{
    config_version, ImageSourceConfig, ImageSourceService, ImageSourceStatus, SourceDeployment,
    SourceHistory,
};

pub struct ImageAutomationAppState {
    pub source_service: Arc<ImageSourceService>,
    pub audit_service: Arc<dyn AuditLogger>,
    /// Team-based project access checker (registered by a plugin; `None`
    /// otherwise, where the guard is a no-op).
    pub project_access_checker: Option<Arc<dyn ProjectAccessChecker>>,
}

/// What an environment should follow.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PutImageSourceRequest {
    /// Repository to follow, without a tag or digest.
    #[schema(example = "ghcr.io/org/app")]
    pub image: String,
    pub policy: PolicyKind,
    /// The tag to follow. Required for policy `tag`, refused otherwise.
    #[schema(example = "latest")]
    pub tag: Option<String>,
    /// Version requirement. Required for policy `semver`, refused otherwise.
    #[schema(example = ">=1.0.0, <2.0.0")]
    pub semver_range: Option<String>,
    /// Regular expression a whole tag must match (policies `semver`,
    /// `alphabetical` and `numerical`). Its first capture group, if any, is
    /// the text that is compared.
    #[schema(example = "main-[0-9a-f]+-(\\d+)")]
    pub tag_pattern: Option<String>,
    /// Seconds between scans, 60 to 86400. Defaults to 300.
    #[schema(example = 300)]
    pub interval_seconds: Option<i32>,
    /// Keep the configuration but stop scanning. When left out, a source
    /// stays paused or running as it is and a new one starts running, so
    /// editing a source that was paused after a rollback does not resume it.
    pub paused: Option<bool>,
    /// The `version` of the source this change was made from, or `none`
    /// when the environment followed nothing. When sent, the change is saved
    /// only if that is still so, and refused with `409` if somebody created,
    /// changed, replaced or removed the source meanwhile. Leave it out to
    /// replace whatever is there.
    #[schema(example = "12.4")]
    pub version: Option<String>,
}

impl From<PutImageSourceRequest> for ImageSourceConfig {
    fn from(request: PutImageSourceRequest) -> Self {
        Self {
            image: request.image,
            policy: request.policy,
            tag: request.tag,
            semver_range: request.semver_range,
            tag_pattern: request.tag_pattern,
            interval_seconds: request.interval_seconds,
            paused: request.paused,
        }
    }
}

/// Which image source a removal is for.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeleteImageSourceQuery {
    /// The `version` the source had when it was read. The source is removed
    /// only if it is still that one.
    #[param(example = "12.4")]
    pub version: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SyncImageSourceRequest {
    /// The `version` the source had when it was read. The scan is asked for
    /// only if the source is still that one, so an image somebody else
    /// pointed the environment at meanwhile is not deployed on the strength
    /// of what was shown before.
    #[schema(example = "12.4")]
    pub version: String,
    /// Also forget the digest that was last attempted, so the scan deploys
    /// what the registry serves even if it was deployed before. Use after a
    /// failed deployment, or to return to the registry's image after a
    /// rollback. Nothing is deployed when the environment already runs
    /// exactly that image and no other deployment is on its way there.
    #[serde(default)]
    pub redeploy: bool,
}

/// A deployment an image source asked for.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImageSourceDeploymentResponse {
    pub deployment_id: i32,
    /// The deployment's state now (`pending`, `running`, `completed`,
    /// `failed`, ...).
    pub state: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl From<SourceDeployment> for ImageSourceDeploymentResponse {
    fn from(deployment: SourceDeployment) -> Self {
        Self {
            deployment_id: deployment.deployment_id,
            state: deployment.state,
            tag: deployment.tag,
            digest: deployment.digest,
        }
    }
}

/// An environment's image source and the state of its last scan.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImageSourceResponse {
    pub id: i32,
    /// Names this configuration of this source. It changes whenever the
    /// configuration is saved, and a source removed and created again never
    /// has an earlier one. Send it back with a change, a removal or a scan
    /// request so that it applies to what was read. Opaque: compare it, do
    /// not parse it.
    #[schema(example = "12.4")]
    pub version: String,
    pub project_id: i32,
    pub environment_id: i32,
    /// `registry_host/repository`.
    #[schema(example = "ghcr.io/org/app")]
    pub image: String,
    pub registry_host: String,
    pub repository: String,
    pub policy: PolicyKind,
    pub tag: Option<String>,
    pub semver_range: Option<String>,
    pub tag_pattern: Option<String>,
    pub interval_seconds: i32,
    pub paused: bool,
    /// `rollback` when Temps paused the source because its protected or
    /// production environment was rolled back. Absent when a person paused
    /// it, and while it is not paused.
    pub pause_reason: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub next_scan_at: DateTime<Utc>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_scan_at: Option<DateTime<Utc>>,
    /// `ok`, `no_match` (the registry was read and no tag qualifies), `held`
    /// (there is an image to deploy and it waits) or `failed`. Absent before
    /// the first scan.
    pub last_scan_status: Option<String>,
    /// Why the last scan failed, or what the image waits for.
    pub last_scan_error: Option<String>,
    pub consecutive_failures: i32,
    /// The tag the policy selected in the last successful scan.
    pub last_seen_tag: Option<String>,
    pub last_seen_digest: Option<String>,
    /// The tag and digest a deployment was last queued for. A scan deploys
    /// only when the registry resolves to a different digest.
    pub last_attempted_tag: Option<String>,
    pub last_attempted_digest: Option<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_attempted_at: Option<DateTime<Utc>>,
    /// The newest deployment this source asked for. It can be of an earlier
    /// image than `last_attempted_digest` while that one is still queued.
    pub last_deployment: Option<ImageSourceDeploymentResponse>,
    /// The newest deployment of this source that went live.
    pub last_deployed: Option<ImageSourceDeploymentResponse>,
    /// The newest deployment of this source that failed.
    pub last_failed: Option<ImageSourceDeploymentResponse>,
    /// The user who last changed the configuration.
    pub configured_by: Option<i32>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: DateTime<Utc>,
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: DateTime<Utc>,
}

impl ImageSourceResponse {
    pub fn new(source: sources::Model, history: SourceHistory) -> Self {
        Self {
            id: source.id,
            version: config_version(&source),
            project_id: source.project_id,
            environment_id: source.environment_id,
            image: format!("{}/{}", source.registry_host, source.repository),
            registry_host: source.registry_host,
            repository: source.repository,
            // The column has a CHECK constraint over exactly these names, so
            // the fallback is unreachable for a row this version wrote.
            policy: PolicyKind::from_stored(&source.policy).unwrap_or(PolicyKind::Tag),
            tag: source.tag,
            semver_range: source.semver_range,
            tag_pattern: source.tag_pattern,
            interval_seconds: source.interval_seconds,
            paused: source.paused,
            pause_reason: source.pause_reason.filter(|_| source.paused),
            next_scan_at: source.next_scan_at,
            last_scan_at: source.last_scan_at,
            last_scan_status: source.last_scan_status,
            last_scan_error: source.last_scan_error,
            consecutive_failures: source.consecutive_failures,
            last_seen_tag: source.last_seen_tag,
            last_seen_digest: source.last_seen_digest,
            last_attempted_tag: source.last_attempted_tag,
            last_attempted_digest: source.last_attempted_digest,
            last_attempted_at: source.last_attempted_at,
            last_deployment: history.last_deployment.map(Into::into),
            last_deployed: history.last_deployed.map(Into::into),
            last_failed: history.last_failed.map(Into::into),
            configured_by: source.configured_by,
            created_at: source.created_at,
            updated_at: source.updated_at,
        }
    }
}

/// Whether the environment follows an image, and the source if it does.
/// Always `200`: "not configured" is a state the console onboards from, not
/// an error.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImageSourceStatusResponse {
    pub configured: bool,
    /// Whether a source can be saved for this environment.
    pub available: bool,
    /// Why not, when `available` is false: the project does not deploy
    /// images, runs elsewhere, or holds host Docker access, or this is a
    /// preview environment.
    pub unavailable_reason: Option<String>,
    pub source: Option<ImageSourceResponse>,
}

impl From<ImageSourceStatus> for ImageSourceStatusResponse {
    fn from(status: ImageSourceStatus) -> Self {
        Self {
            configured: status.source.is_some(),
            available: status.unavailable_reason.is_none(),
            unavailable_reason: status.unavailable_reason,
            source: status
                .source
                .map(|source| ImageSourceResponse::new(source, status.history)),
        }
    }
}
