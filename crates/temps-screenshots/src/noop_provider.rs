// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! No-op Screenshot Provider
//!
//! A provider that does nothing - useful for environments where screenshots
//! are not needed (e.g., VPS without Chrome, CI/CD environments, etc.)

use async_trait::async_trait;
use tracing::debug;

use crate::error::{ScreenshotError, ScreenshotResult};
use crate::provider::ScreenshotProvider;

/// No-op screenshot provider that always succeeds but returns empty data
///
/// Use this provider when screenshot functionality is not needed or when
/// running in environments without Chrome/browser support.
///
/// Selected by the `screenshots.provider = "noop"` setting.
pub struct NoopScreenshotProvider;

impl NoopScreenshotProvider {
    /// Create a new no-op screenshot provider
    pub fn new() -> Self {
        Self
    }
}

impl Default for NoopScreenshotProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ScreenshotProvider for NoopScreenshotProvider {
    async fn capture_screenshot(&self, url: &str) -> ScreenshotResult<Vec<u8>> {
        debug!(
            "NoopScreenshotProvider: Skipping screenshot capture for {} (noop mode)",
            url
        );
        // Return an error indicating screenshots are disabled
        // This is more honest than returning empty data
        Err(ScreenshotError::CaptureFailed(
            "Screenshot provider is disabled (noop mode). Select the 'local' or 'remote' provider in Settings > Screenshots to enable it.".to_string()
        ))
    }

    fn provider_name(&self) -> &'static str {
        "noop"
    }

    async fn check_availability(&self) -> ScreenshotResult<()> {
        // Always available since it doesn't do anything
        debug!("NoopScreenshotProvider: check_availability() returning Ok (noop mode)");
        Ok(())
    }
}

/// Stands in for the local provider where this process runs no workloads
/// (`--profile control-plane`, ADR-134): a screenshot runs the application's
/// page, scripts included, in a browser beside the installation key. It never
/// downloads or launches Chromium, and every capture says what to select.
pub(crate) struct RefusedLocalScreenshotProvider;

#[async_trait]
impl ScreenshotProvider for RefusedLocalScreenshotProvider {
    async fn capture_screenshot(&self, url: &str) -> ScreenshotResult<Vec<u8>> {
        Err(ScreenshotError::LocalBrowserRefused {
            url: url.to_string(),
        })
    }

    fn provider_name(&self) -> &'static str {
        "local (refused under --profile control-plane)"
    }

    async fn check_availability(&self) -> ScreenshotResult<()> {
        Err(ScreenshotError::LocalBrowserRefused {
            url: "any page".to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_noop_provider_creation() {
        let provider = NoopScreenshotProvider::new();
        assert_eq!(provider.provider_name(), "noop");
    }

    #[tokio::test]
    async fn test_noop_provider_is_always_available() {
        let provider = NoopScreenshotProvider::new();
        assert!(provider.is_available().await);
    }

    #[tokio::test]
    async fn test_noop_provider_capture_returns_error() {
        let provider = NoopScreenshotProvider::new();
        let result = provider.capture_screenshot("https://example.com").await;
        assert!(result.is_err());
        match result {
            Err(ScreenshotError::CaptureFailed(msg)) => {
                assert!(msg.contains("noop mode"));
            }
            _ => panic!("Expected CaptureFailed error"),
        }
    }
}
