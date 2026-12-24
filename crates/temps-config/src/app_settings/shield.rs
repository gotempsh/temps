// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What Shield shares between environments, for the whole platform.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Platform-wide Shield settings (ADR 066, I10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ShieldSettings {
    /// Whether what one environment's visitors did counts for every
    /// environment (D9): addresses and fingerprints learned from events are
    /// proposed, and an approved proposal applies fleet-wide. Nothing
    /// applies without an approval. Off, nothing is proposed or applied.
    pub share_observations: bool,
}

impl Default for ShieldSettings {
    fn default() -> Self {
        Self {
            share_observations: true,
        }
    }
}
