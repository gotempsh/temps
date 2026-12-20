// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The source networks an API key may be used from (ADR-137). The rule is
//! written once in `temps_core::source_networks`, shared with every other
//! path that verifies a key (telemetry ingest).

pub use temps_core::source_networks::{
    normalize_allowed_cidrs, source_allowed, AllowedCidrsError, MAX_ALLOWED_CIDRS,
};
