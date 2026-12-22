// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The rules that apply to one environment, once the server's and its own are
//! put together.

use std::fmt;

use async_trait::async_trait;
use serde::Serialize;
use temps_entities::image_policies;

use crate::error::ImagePolicyError;

/// Whose policy a rule comes from: it tells the person who is refused where
/// the rule can be changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleOrigin {
    Server,
    Environment { environment_id: i32 },
}

impl fmt::Display for RuleOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Server => write!(f, "this server"),
            Self::Environment { environment_id } => write!(f, "environment {environment_id}"),
        }
    }
}

/// What applies to images in one environment. The default is no rule at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageRules {
    /// Set when an image must be pinned by digest, by whoever asks for it.
    /// The server's rule is named first: an environment cannot lift it.
    pub require_digest: Option<RuleOrigin>,
}

impl ImageRules {
    /// The server's policy with the environment's added to it.
    pub(crate) fn combine(
        server: Option<&image_policies::Model>,
        environment: Option<&image_policies::Model>,
    ) -> Self {
        let requires = |policy: Option<&image_policies::Model>| {
            policy.is_some_and(|policy| policy.require_digest)
        };
        let require_digest = if requires(server) {
            Some(RuleOrigin::Server)
        } else if requires(environment) {
            environment
                .and_then(|policy| policy.environment_id)
                .map(|environment_id| RuleOrigin::Environment { environment_id })
        } else {
            None
        };
        Self { require_digest }
    }
}

/// Where the admission check reads the rules.
#[async_trait]
pub trait ImageRulesSource: Send + Sync {
    /// `None` asks for the server's rules alone, before an environment is
    /// chosen.
    async fn rules(&self, environment_id: Option<i32>) -> Result<ImageRules, ImagePolicyError>;
}

/// The same rules everywhere.
#[async_trait]
impl ImageRulesSource for ImageRules {
    async fn rules(&self, _environment_id: Option<i32>) -> Result<ImageRules, ImagePolicyError> {
        Ok(*self)
    }
}
