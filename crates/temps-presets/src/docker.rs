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

/// A user Dockerfile whose image only carries a static site.
///
/// Selected when the stored Dockerfile config sets `static_output_dir`. It
/// builds exactly like [`DockerfilePreset`], but reports a static project and
/// hands the planner the directory to extract, so the deployment serves files
/// from disk instead of running the image.
pub struct DockerfileStaticPreset {
    output_dir: String,
}

impl DockerfileStaticPreset {
    pub fn new(output_dir: impl Into<String>) -> Self {
        Self {
            output_dir: output_dir.into(),
        }
    }
}

#[async_trait]
impl Preset for DockerfileStaticPreset {
    fn slug(&self) -> String {
        DockerfilePreset.slug()
    }

    fn stored_preset(&self) -> Option<StoredPresetType> {
        DockerfilePreset.stored_preset()
    }

    fn resolve_storage(
        &self,
        config: Option<StoredPresetConfig>,
    ) -> Result<StoredPreset, PresetResolutionError> {
        DockerfilePreset.resolve_storage(config)
    }

    fn project_type(&self) -> ProjectType {
        ProjectType::Static
    }

    fn label(&self) -> String {
        DockerfilePreset.label()
    }

    fn icon_url(&self) -> String {
        DockerfilePreset.icon_url()
    }

    async fn dockerfile(&self, config: super::DockerfileConfig<'_>) -> DockerfileWithArgs {
        DockerfilePreset.dockerfile(config).await
    }

    async fn dockerfile_with_build_dir(&self, local_path: &Path) -> DockerfileWithArgs {
        DockerfilePreset.dockerfile_with_build_dir(local_path).await
    }

    fn install_command(&self, local_path: &Path) -> String {
        DockerfilePreset.install_command(local_path)
    }

    fn build_command(&self, local_path: &Path) -> String {
        DockerfilePreset.build_command(local_path)
    }

    fn dirs_to_upload(&self) -> Vec<String> {
        DockerfilePreset.dirs_to_upload()
    }

    fn static_output_dir(&self) -> Option<String> {
        Some(self.output_dir.clone())
    }
}

impl fmt::Display for DockerfileStaticPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label())
    }
}

#[cfg(test)]
mod tests {
    use crate::{get_preset_for_storage, validate_preset_config, PresetResolutionError};
    use temps_entities::preset::{
        DockerfileConfig, DockerfileVariant, ImageRuntimeConfig, Preset as StoredPresetType,
        PresetConfig,
    };

    fn dockerfile(config: DockerfileConfig) -> PresetConfig {
        PresetConfig::Dockerfile(config)
    }

    fn with_output_dir(dir: &str) -> DockerfileConfig {
        DockerfileConfig {
            static_output_dir: Some(dir.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn a_static_output_dir_makes_the_dockerfile_preset_static() {
        let config = dockerfile(with_output_dir("/site"));
        let preset = get_preset_for_storage(StoredPresetType::Dockerfile, Some(&config))
            .unwrap()
            .unwrap();

        assert_eq!(preset.project_type(), crate::ProjectType::Static);
        assert_eq!(preset.static_output_dir().as_deref(), Some("/site"));
        // Same catalog identity, so the stored preset and UI label are unchanged.
        assert_eq!(preset.slug(), "dockerfile");
        assert_eq!(preset.stored_preset(), Some(StoredPresetType::Dockerfile));
    }

    #[test]
    fn without_a_static_output_dir_the_dockerfile_preset_runs_a_container() {
        let config = dockerfile(DockerfileConfig::default());
        let preset = get_preset_for_storage(StoredPresetType::Dockerfile, Some(&config))
            .unwrap()
            .unwrap();

        assert_eq!(preset.project_type(), crate::ProjectType::Server);
        assert_eq!(preset.static_output_dir(), None);
    }

    #[test]
    fn resolving_storage_keeps_the_static_output_dir() {
        let preset = get_preset_for_storage(
            StoredPresetType::Dockerfile,
            Some(&dockerfile(with_output_dir("/site"))),
        )
        .unwrap()
        .unwrap();
        let stored = preset
            .resolve_storage(Some(dockerfile(with_output_dir("/srv/www"))))
            .unwrap();

        match stored.config {
            Some(PresetConfig::Dockerfile(config)) => {
                assert_eq!(config.static_output_dir.as_deref(), Some("/srv/www"));
            }
            other => panic!("expected a Dockerfile config, got {other:?}"),
        }
    }

    #[test]
    fn nested_absolute_output_dirs_are_accepted() {
        for dir in ["/site", "/srv/www/public", "/app/out/"] {
            validate_preset_config(
                StoredPresetType::Dockerfile,
                &dockerfile(with_output_dir(dir)),
            )
            .unwrap_or_else(|error| panic!("{dir} should be accepted: {error}"));
        }
    }

    #[test]
    fn unsafe_output_dirs_are_rejected_with_the_path_in_the_message() {
        for (dir, expected) in [
            ("site", "must be an absolute path"),
            ("./out", "must be an absolute path"),
            ("/", "not the image root"),
            ("/./", "not the image root"),
            ("/app/../etc", "cannot contain '..'"),
        ] {
            let error = validate_preset_config(
                StoredPresetType::Dockerfile,
                &dockerfile(with_output_dir(dir)),
            )
            .expect_err(dir);
            let message = error.to_string();
            assert!(matches!(error, PresetResolutionError::InvalidConfig { .. }));
            assert!(message.contains(expected), "{dir}: {message}");
            assert!(message.contains(dir), "{dir}: {message}");
        }
    }

    #[test]
    fn control_characters_backslashes_and_oversized_output_dirs_are_rejected() {
        let oversized = format!("/{}", "a".repeat(1_024));
        for dir in ["/site\n", "/si\0te", "\\site", oversized.as_str()] {
            let error = validate_preset_config(
                StoredPresetType::Dockerfile,
                &dockerfile(with_output_dir(dir)),
            )
            .expect_err("must be rejected");
            assert!(
                error.to_string().contains("at most 1024 bytes"),
                "{error}"
            );
        }
    }

    #[test]
    fn output_dir_is_refused_for_catalog_variants_and_prebuilt_images() {
        for variant in [DockerfileVariant::Custom, DockerfileVariant::WorkflowWorker] {
            let config = DockerfileConfig {
                variant,
                ..with_output_dir("/site")
            };
            let error = validate_preset_config(StoredPresetType::Dockerfile, &dockerfile(config))
                .expect_err("catalog variants build no image of the user's own");
            assert!(error.to_string().contains("own Dockerfile"), "{error}");
        }

        let config = DockerfileConfig {
            image_runtime: Some(ImageRuntimeConfig {
                image_ref: "registry.example/app:1".into(),
                command: None,
                health_check_path: None,
            }),
            ..with_output_dir("/site")
        };
        let error = validate_preset_config(StoredPresetType::Dockerfile, &dockerfile(config))
            .expect_err("a prebuilt image is never built");
        assert!(error.to_string().contains("prebuilt image"), "{error}");
    }

    #[test]
    fn the_setting_round_trips_as_camel_case_and_is_omitted_when_unset() {
        let json = serde_json::to_value(with_output_dir("/site")).unwrap();
        assert_eq!(json["staticOutputDir"], "/site");

        let json = serde_json::to_value(DockerfileConfig::default()).unwrap();
        assert!(json.get("staticOutputDir").is_none(), "{json}");

        let parsed: DockerfileConfig =
            serde_json::from_value(serde_json::json!({ "dockerfilePath": "Dockerfile" }))
                .unwrap();
        assert_eq!(parsed.static_output_dir, None);
    }
}
