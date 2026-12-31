// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use async_trait::async_trait;
use tracing::warn;

use crate::services::{RegistryCredentials, RegistryLoginService};

/// What a deployment asks for before it pulls an image.
#[async_trait]
pub trait RegistryCredentialSource: Send + Sync {
    /// The login for the registry `image` names, if this project has one.
    async fn credentials(&self, project_id: i32, image: &str) -> Option<RegistryCredentials>;

    /// Every login this project's builds may pull base images with, one per
    /// registry.
    async fn credentials_for_builds(&self, project_id: i32) -> Vec<RegistryCredentials>;
}

#[async_trait]
impl RegistryCredentialSource for RegistryLoginService {
    async fn credentials(&self, project_id: i32, image: &str) -> Option<RegistryCredentials> {
        self.credentials_or_none(project_id, image).await
    }

    async fn credentials_for_builds(&self, project_id: i32) -> Vec<RegistryCredentials> {
        self.credentials_for_project(project_id)
            .await
            .unwrap_or_else(|error| {
                warn!(
                    project_id,
                    "Building without registry logins, because they could not be read: {error}"
                );
                Vec::new()
            })
    }
}

/// An installation without a single login.
pub struct NoRegistryLogins;

impl NoRegistryLogins {
    pub fn source() -> Arc<dyn RegistryCredentialSource> {
        Arc::new(Self)
    }
}

#[async_trait]
impl RegistryCredentialSource for NoRegistryLogins {
    async fn credentials(&self, _project_id: i32, _image: &str) -> Option<RegistryCredentials> {
        None
    }

    async fn credentials_for_builds(&self, _project_id: i32) -> Vec<RegistryCredentials> {
        Vec::new()
    }
}
