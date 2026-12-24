// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Screenshot Error Types

use thiserror::Error;

pub type ScreenshotResult<T> = Result<T, ScreenshotError>;

#[derive(Error, Debug)]
pub enum ScreenshotError {
    #[error("Screenshot capture failed: {0}")]
    CaptureFailed(String),

    #[error("Invalid URL: {0}")]
    InvalidUrl(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Screenshot of {url} is not a usable image: {reason}")]
    InvalidImage { url: String, reason: String },

    #[error("Failed to store screenshot '{path}' in durable storage: {reason}")]
    Storage { path: String, reason: String },

    #[error("HTTP request failed: {0}")]
    HttpRequest(String),

    #[error("Chrome browser error: {0}")]
    ChromeError(String),

    #[error("Failed to install Chromium {revision} at {path}: {reason}")]
    ChromeInstall {
        revision: String,
        path: String,
        reason: String,
    },

    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[error(
        "Screenshot of {url} was not taken: this control plane runs with --profile control-plane, \
         and the local provider would run the page in a browser on this machine. Select \
         \"External screenshot API\" and set its URL in Settings > Screenshots."
    )]
    LocalBrowserRefused { url: String },

    #[error("Screenshot provider not configured")]
    ProviderNotConfigured,

    #[error("Provider error: {0}")]
    ProviderError(String),
}
