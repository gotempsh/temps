// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::stored_preset::StoredPresetConfigExt;
use super::{
    DockerfileWithArgs, PackageManager, Preset, PresetResolutionError, ProjectType, StoredPreset,
};
use async_trait::async_trait;
use std::fmt;
use std::path::Path;
use temps_entities::preset::{
    DockerfileConfig as StoredDockerfileConfig, DockerfileVariant, Preset as StoredPresetType,
    PresetConfig as StoredPresetConfig,
};

pub struct DockerfilePreset;

#[async_trait]
impl Preset for DockerfilePreset {
    fn slug(&self) -> String {
        "dockerfile".to_string()
    }

    fn stored_preset(&self) -> Option<StoredPresetType> {
        Some(StoredPresetType::Dockerfile)
    }

    fn resolve_storage(
        &self,
        config: Option<StoredPresetConfig>,
    ) -> Result<StoredPreset, PresetResolutionError> {
        let mut config = match config {
            Some(StoredPresetConfig::Dockerfile(config)) => config,
            Some(other) => {
                return Err(PresetResolutionError::ConfigMismatch {
                    config_preset: other.preset_type(),
                    slug: self.slug(),
                });
            }
            None => StoredDockerfileConfig::default(),
        };
        config.variant = DockerfileVariant::File;

        Ok(StoredPreset {
            preset: StoredPresetType::Dockerfile,
            config: Some(StoredPresetConfig::Dockerfile(config)),
        })
    }

    fn project_type(&self) -> ProjectType {
        ProjectType::Server
    }

    fn label(&self) -> String {
        "Dockerfile".to_string()
    }

    fn icon_url(&self) -> String {
        "/presets/docker.svg".to_string()
    }

    async fn dockerfile(&self, config: super::DockerfileConfig<'_>) -> DockerfileWithArgs {
        // Read the existing Dockerfile content
        let dockerfile_path = config.local_path.join("Dockerfile");
        let mut dockerfile = std::fs::read_to_string(&dockerfile_path)
            .unwrap_or_else(|_| "# No Dockerfile found".to_string());

        // Add build variables if present
        if config.build_vars.is_some() || config.build_secrets.is_some() {
            let build_vars_section = config
                .arg_names()
                .map(|var| format!("ARG {}", var))
                .collect::<Vec<_>>()
                .join("\n");

            // Insert ARG statements after the first FROM
            if let Some(from_pos) = dockerfile.find("FROM") {
                if let Some(newline_pos) = dockerfile[from_pos..].find('\n') {
                    let insert_pos = from_pos + newline_pos + 1;
                    dockerfile.insert_str(insert_pos, &format!("\n{}\n", build_vars_section));
                }
            }
        }

        DockerfileWithArgs::new(dockerfile)
    }

    async fn dockerfile_with_build_dir(&self, local_path: &Path) -> DockerfileWithArgs {
        // For projects with their own Dockerfile, we'll use it directly
        let dockerfile_path = local_path.join("Dockerfile");
        let content = std::fs::read_to_string(&dockerfile_path)
            .unwrap_or_else(|_| "# No Dockerfile found".to_string());
        DockerfileWithArgs::new(content)
    }

    fn install_command(&self, local_path: &Path) -> String {
        // Try to detect the package manager and return appropriate command
        PackageManager::detect(local_path)
            .install_command()
            .to_string()
    }

    fn build_command(&self, local_path: &Path) -> String {
        // Try to detect the package manager and return appropriate command
        PackageManager::detect(local_path)
            .build_command()
            .to_string()
    }

    fn dirs_to_upload(&self) -> Vec<String> {
        // Upload everything since we don't know the specific structure
        vec![".".to_string()]
    }
}

impl fmt::Display for DockerfilePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label())
    }
}
