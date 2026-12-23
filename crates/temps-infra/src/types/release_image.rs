// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::Serialize;
use utoipa::ToSchema;

/// What Temps runs an image for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseImageUse {
    /// A managed service: a database, a cache or an object store.
    Service,
    /// A short-lived container for one task, such as a backup or a scan.
    Helper,
    /// A connector to an ingress provider.
    Connector,
    /// Sandboxes and their previews.
    Sandbox,
}

/// One image this release downloads on its own account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReleaseImage {
    /// The full reference, ending in the digest Temps runs.
    #[schema(
        example = "ghcr.io/gotempsh/redis-walg:8-trixie@sha256:a0064fc3182a86180937778e99bf5ba4c26b8e4afd03d3f0fd12ffc0318e63cf"
    )]
    pub reference: String,
    /// The digest of the multi-architecture index.
    #[schema(example = "sha256:a0064fc3182a86180937778e99bf5ba4c26b8e4afd03d3f0fd12ffc0318e63cf")]
    pub digest: String,
    pub used_as: ReleaseImageUse,
    /// What Temps runs it for.
    #[schema(example = "Redis 8 with WAL-G, the default for new Redis services")]
    pub purpose: String,
}

/// The images pinned by the release this server runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReleaseImageList {
    /// The release tag, as `GET /platform/version` reports it.
    #[schema(example = "v0.1.0-beta.68")]
    pub version: String,
    pub images: Vec<ReleaseImage>,
}
