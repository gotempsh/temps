// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! CI runners use the same BuildSpec and ImageInfo as enrolled builder agents.
use crate::{
    build_protocol::{BuildSpec, BUILD_PROTOCOL_VERSION_BUILD_ARGS},
    ImageInfo,
};
use serde::{Deserialize, Serialize};

/// The runner cuts a piece of build output to this many characters, so a piece
/// this long may end in the middle of a word.
pub const MAX_RUNNER_LOG_LINE_CHARS: usize = 2048;
/// The runner cuts its failure message to this many characters.
pub const MAX_RUNNER_FAILURE_CHARS: usize = 1024;

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
pub struct RunnerClaim {
    // Published as a credential, but a `String` here: the runner serializes
    // this struct to send it, and `SecretString` serializes as a mask.
    #[schema(value_type = temps_core::secret_string::SecretString)]
    pub identity_token: String,
    /// The newest version of [`BuildSpec`] the runner can build. One that
    /// leaves it out predates it and builds up to version 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_build_version: Option<u16>,
}

impl RunnerClaim {
    /// Whether this runner can build `spec`. One that cannot would stop before
    /// it could say so.
    pub fn can_build(&self, spec: &BuildSpec) -> bool {
        spec.version
            <= self
                .newest_build_version
                .unwrap_or(BUILD_PROTOCOL_VERSION_BUILD_ARGS)
    }
}

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
pub struct RunnerWork {
    pub token: String,
    pub spec: BuildSpec,
    pub registry_tag: String,
    pub run_id: String,
    pub timeout_seconds: u32,
    pub registry_credentials: Option<crate::remote::RemotePullCredentials>,
}
#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RunnerResult {
    pub build_id: String,
    pub run_id: String,
    pub digest: String,
    pub platforms: Vec<String>,
    pub image: ImageInfo,
    pub duration_ms: u64,
}
#[derive(Serialize, Deserialize, utoipa::ToSchema)]
pub struct RunnerFailure {
    pub message: String,
}

#[derive(Serialize, Deserialize, utoipa::ToSchema)]
pub struct RunnerLogs {
    pub lines: Vec<String>,
}
