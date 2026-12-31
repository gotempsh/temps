// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod handler;
mod types;

pub use handler::{configure_routes, ImageAutomationApiDoc};
pub use types::{
    ImageAutomationAppState, ImageSourceResponse, ImageSourceStatusResponse, PutImageSourceRequest,
    SyncImageSourceRequest,
};
