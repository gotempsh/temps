// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps Presets - Stateless project detection and Dockerfile generation
//!
//! This crate provides utilities for:
//! - Detecting project types from file patterns
//! - Generating appropriate Dockerfiles for different frameworks
//! - Managing build system configurations

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests read fixture configuration (database/service URLs) from the environment"
    )
)]
pub use mod_rs::*;

pub mod templates;

mod mod_rs {
    include!("mod.rs");
}

// Re-export main types for easy access
pub use mod_rs::build_secrets::{
    generate_dockerfile, mount_build_secrets, mounted_secret_ids, SECRET_MOUNT_SYNTAX,
};
pub use mod_rs::cache_mounts::namespace_cache_mounts;
pub use mod_rs::docker_compose::{
    list_compose_services, list_compose_services_with_override, render_effective_compose_preview,
    render_effective_compose_preview_with_policy, ComposeParseError, ComposeServicePreview,
    EffectiveComposePreview,
};
pub use mod_rs::dockerfile_expose::detect_primary_exposed_port;
pub use mod_rs::env_example::{
    detect_env_example_files, detect_env_example_files_in_directory, parse_env_example,
    EnvExampleVariable, ENV_EXAMPLE_FILE_NAMES,
};
pub use mod_rs::registry_prefix::apply_registry_prefix;
pub use mod_rs::service_needs::{
    can_generate, env_aliases, kind_from_image, looks_secret, provided_by, suggest_services,
    DatabaseKind, RepoFile, SuggestedService, MANIFEST_FILES,
};
pub use {
    all_presets, detect_all_presets_from_files, detect_node_framework,
    detect_node_framework_from_package_json, detect_preset_from_files, get_preset_by_slug,
    get_preset_for_storage, resolve_preset_slug, runtime_slug, validate_preset_config,
    DockerfileWithArgs, JavaPreset, NixpacksPreset, NixpacksProvider, NodeFramework,
    PackageManager, Preset, PresetConfig, PresetResolutionError, ProjectType, StoredPreset,
};

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use tempfile::TempDir;

    /// Helper function to create a temporary directory with test files
    fn create_test_dir_with_files(files: &[&str]) -> TempDir {
        let temp_dir = TempDir::new().unwrap();

        for file_path in files {
            let full_path = temp_dir.path().join(file_path);

            // Create parent directories if needed
            if let Some(parent) = full_path.parent() {
                fs::create_dir_all(parent).unwrap();
            }

            // Create the file with some content
            fs::write(&full_path, "test content").unwrap();
        }

        temp_dir
    }

    #[test]
    fn test_detect_nextjs_preset() {
        let files = vec!["next.config.js".to_string(), "package.json".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "nextjs");
    }

    #[test]
    fn test_detect_vite_preset() {
        let files = vec!["vite.config.js".to_string(), "package.json".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "vite");
    }

    #[test]
    fn test_detect_docker_preset() {
        let files = vec!["Dockerfile".to_string(), "package.json".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "dockerfile");
    }

    #[test]
    fn test_detect_docusaurus_preset() {
        let files = vec![
            "docusaurus.config.js".to_string(),
            "package.json".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "docusaurus");
    }

    #[test]
    fn test_detect_react_app_preset() {
        let files = vec!["package.json".to_string(), "src/react-scripts".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "react-app");
    }

    #[test]
    fn test_detect_rsbuild_preset() {
        let files = vec!["rsbuild.config.ts".to_string(), "package.json".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "rsbuild");
    }

    #[test]
    fn test_detect_static_site_preset() {
        // A plain HTML/CSS/JS repo with no build system should fall back to
        // the static-file preset instead of failing to auto-detect.
        let files = vec![
            "index.html".to_string(),
            "README.md".to_string(),
            ".gitignore".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "nixpacks-static");
    }

    #[test]
    fn test_static_site_is_not_detected_when_a_framework_matches() {
        // index.html alone must never outrank a real framework/build-system
        // match — it is the last-resort fallback, not an additional option.
        let files = vec![
            "vite.config.ts".to_string(),
            "package.json".to_string(),
            "index.html".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "vite");
    }

    #[test]
    fn test_no_preset_for_random_files() {
        // Random files should NOT auto-detect any preset
        let files = vec![
            "some-random-file.txt".to_string(),
            "src/main.rs".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(
            preset.is_none(),
            "Random files should not auto-detect a preset"
        );
    }

    #[test]
    fn test_detect_nixpacks_with_config() {
        // Nixpacks should only be detected if nixpacks.toml is present
        let files = vec!["nixpacks.toml".to_string(), "main.py".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "nixpacks");
    }

    #[test]
    fn test_detect_java_maven_preset() {
        let files = vec!["pom.xml".to_string(), "src/main/java/Main.java".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "java");
    }

    #[test]
    fn test_detect_java_gradle_preset() {
        let files = vec![
            "build.gradle".to_string(),
            "src/main/java/Main.java".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "java");
    }

    #[test]
    fn test_detect_java_gradle_kts_preset() {
        let files = vec![
            "build.gradle.kts".to_string(),
            "src/main/kotlin/Main.kt".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "java");
    }

    #[test]
    fn test_detect_presets_from_file_tree_empty() {
        let files: Vec<String> = vec![];
        let presets = detect_presets_from_file_tree(&files);
        assert!(presets.is_empty());
    }

    #[test]
    fn test_detect_presets_from_file_tree_root_only() {
        let files = vec![
            "package.json".to_string(),
            "next.config.js".to_string(),
            "src/app/page.tsx".to_string(),
        ];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].path, "./");
        assert_eq!(presets[0].slug, "nextjs");
        assert_eq!(presets[0].label, "Next.js");
    }

    #[test]
    fn test_detect_presets_from_file_tree_monorepo() {
        let files = vec![
            "package.json".to_string(),
            "apps/web/next.config.js".to_string(),
            "apps/web/package.json".to_string(),
            "apps/api/Dockerfile".to_string(),
            "apps/api/go.mod".to_string(),
            "packages/ui/vite.config.ts".to_string(),
            "packages/ui/package.json".to_string(),
        ];
        let presets = detect_presets_from_file_tree(&files);

        // apps/api has both Dockerfile and Go, apps/web has Next.js, packages/ui has Vite
        assert_eq!(presets.len(), 4);

        // Sorted by path then slug
        assert_eq!(presets[0].path, "apps/api");
        assert_eq!(presets[0].slug, "dockerfile");

        assert_eq!(presets[1].path, "apps/api");
        assert_eq!(presets[1].slug, "go");

        assert_eq!(presets[2].path, "apps/web");
        assert_eq!(presets[2].slug, "nextjs");

        assert_eq!(presets[3].path, "packages/ui");
        assert_eq!(presets[3].slug, "vite");
    }

    #[test]
    fn test_detect_presets_from_file_tree_bare_dockerfile_in_docker_dir_roots_at_repo_root() {
        // Mirrors a real repository (JupyterLab) that ships a
        // `docker/Dockerfile` whose COPY instructions reach back to files at
        // the repository root. Unlike `apps/api/Dockerfile` above (which has
        // its own go.mod and stays its own root), `docker/` has no manifest
        // of its own, so it must be surfaced as a root-level build option
        // rather than becoming its own project root/build context.
        let files = vec![
            "pyproject.toml".to_string(),
            "docker/Dockerfile".to_string(),
        ];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 2);
        assert!(presets.iter().all(|p| p.path == "./"), "{presets:?}");

        let dockerfile = presets
            .iter()
            .find(|p| p.slug == "dockerfile")
            .expect("dockerfile preset should still be detected");
        assert_eq!(
            dockerfile.dockerfile_path.as_deref(),
            Some("docker/Dockerfile")
        );

        let python = presets
            .iter()
            .find(|p| p.slug == "python")
            .expect("root pyproject.toml should still be detected");
        assert_eq!(python.dockerfile_path, None);
    }

    #[test]
    fn test_detect_presets_from_file_tree_skips_node_modules() {
        let files = vec![
            "next.config.js".to_string(),
            "node_modules/some-package/vite.config.js".to_string(), // Should be ignored
            "src/index.ts".to_string(),
        ];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].slug, "nextjs"); // Only Next.js detected, not Vite
    }

    #[test]
    fn test_detect_presets_from_file_tree_skips_build_dirs() {
        let files = vec![
            "vite.config.ts".to_string(),
            "dist/next.config.js".to_string(), // Should be ignored
            "build/rsbuild.config.ts".to_string(), // Should be ignored
        ];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].slug, "vite");
    }

    #[test]
    fn test_detect_presets_from_file_tree_depth_limit() {
        let files = vec![
            "next.config.js".to_string(),
            "a/b/c/d/e/vite.config.ts".to_string(), // Too deep (5 levels), should be ignored
        ];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].slug, "nextjs");
    }

    #[test]
    fn test_detect_presets_from_file_tree_multiple_presets_same_path() {
        let files = vec!["Dockerfile".to_string(), "next.config.js".to_string()];
        let presets = detect_presets_from_file_tree(&files);

        // Both presets should be detected for the same path
        assert_eq!(presets.len(), 2);
        let slugs: Vec<&str> = presets.iter().map(|p| p.slug.as_str()).collect();
        assert!(slugs.contains(&"dockerfile"));
        assert!(slugs.contains(&"nextjs"));
        // Both should have the root path
        assert!(presets.iter().all(|p| p.path == "./"));
    }

    #[test]
    fn test_detect_presets_from_file_tree_three_presets_same_path() {
        let files = vec![
            "Dockerfile".to_string(),
            "docker-compose.yml".to_string(),
            "next.config.ts".to_string(),
        ];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 3);
        let slugs: Vec<&str> = presets.iter().map(|p| p.slug.as_str()).collect();
        assert!(slugs.contains(&"docker-compose"));
        assert!(slugs.contains(&"dockerfile"));
        assert!(slugs.contains(&"nextjs"));
    }

    #[test]
    fn test_detect_preset_from_files_returns_highest_priority() {
        // detect_preset_from_files still returns only the highest-priority match
        let files = vec!["Dockerfile".to_string(), "next.config.js".to_string()];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "dockerfile");
    }

    #[test]
    fn test_detect_presets_from_file_tree_nixpacks_with_config() {
        let files = vec!["nixpacks.toml".to_string(), "main.py".to_string()];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].slug, "nixpacks");
    }

    #[test]
    fn test_detect_presets_from_file_tree_static_site() {
        // Same shape as a plain HTML/CSS/JS repo connected via a git URL:
        // no framework manifest, just files to serve. The repository-connect
        // UI (`calculate_repository_preset_live`) calls this function, so an
        // empty result here is what previously made static repos look
        // unsupported when connecting via git.
        let files = vec![
            "index.html".to_string(),
            "README.md".to_string(),
            ".gitignore".to_string(),
        ];
        let presets = detect_presets_from_file_tree(&files);

        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].path, "./");
        assert_eq!(presets[0].slug, "nixpacks-static");
    }

    #[test]
    fn test_detect_presets_from_file_tree_no_preset_for_random_files() {
        let files = vec![
            "README.md".to_string(),
            "src/utils.js".to_string(), // Generic JS file (no framework config)
            "data.json".to_string(),    // Random JSON file
        ];
        let presets = detect_presets_from_file_tree(&files);

        // No framework-specific config files, so no presets should be detected
        assert!(presets.is_empty());
    }

    #[test]
    fn test_package_manager_detection() {
        // Test pnpm detection
        let temp_dir = create_test_dir_with_files(&["pnpm-lock.yaml"]);
        let package_manager = PackageManager::detect(temp_dir.path());
        assert!(matches!(package_manager, PackageManager::Pnpm));

        // Test npm detection
        let temp_dir = create_test_dir_with_files(&["package-lock.json"]);
        let package_manager = PackageManager::detect(temp_dir.path());
        assert!(matches!(package_manager, PackageManager::Npm));

        // Test yarn detection
        let temp_dir = create_test_dir_with_files(&["yarn.lock"]);
        let package_manager = PackageManager::detect(temp_dir.path());
        assert!(matches!(package_manager, PackageManager::Yarn));

        // Test bun detection
        let temp_dir = create_test_dir_with_files(&["bun.lockb"]);
        let package_manager = PackageManager::detect(temp_dir.path());
        assert!(matches!(package_manager, PackageManager::Bun));

        // Test default (npm) when no lock files
        let temp_dir = create_test_dir_with_files(&["package.json"]);
        let package_manager = PackageManager::detect(temp_dir.path());
        assert!(matches!(package_manager, PackageManager::Npm));
    }

    #[test]
    fn test_package_manager_commands() {
        assert_eq!(PackageManager::Npm.install_command(), "npm install");
        assert_eq!(
            PackageManager::Yarn.install_command(),
            "yarn install --frozen-lockfile"
        );
        assert_eq!(
            PackageManager::Pnpm.install_command(),
            "pnpm install --frozen-lockfile"
        );
        assert_eq!(PackageManager::Bun.install_command(), "bun install");

        assert_eq!(PackageManager::Npm.build_command(), "npm run build");
        assert_eq!(PackageManager::Yarn.build_command(), "yarn build");
        assert_eq!(PackageManager::Pnpm.build_command(), "pnpm run build");
        assert_eq!(PackageManager::Bun.build_command(), "bun run build");
    }

    #[test]
    fn test_package_manager_base_images() {
        assert_eq!(PackageManager::Npm.base_image(), "node:22-alpine");
        assert_eq!(PackageManager::Yarn.base_image(), "node:22-alpine");
        assert_eq!(PackageManager::Pnpm.base_image(), "node:22-alpine");
        assert_eq!(PackageManager::Bun.base_image(), "oven/bun:1.2");
    }

    /// Templates are validated in temps-core, which cannot depend on this
    /// crate, against its own copy of the preset slugs. A template using a
    /// slug project creation rejects would install nothing, and one using a
    /// slug missing there would be refused for no reason, so both lists must
    /// be the same.
    #[test]
    fn template_validation_accepts_exactly_the_catalog_presets() {
        let mut catalog: Vec<String> = all_presets().iter().map(|p| p.slug()).collect();
        catalog.sort();
        let mut templates: Vec<String> = crate::templates::VALID_PRESETS
            .iter()
            .map(|slug| slug.to_string())
            .collect();
        templates.sort();
        assert_eq!(
            templates, catalog,
            "temps_presets::templates::VALID_PRESETS must list the slugs of temps_presets::all_presets()"
        );
    }

    #[test]
    fn test_get_preset_by_slug() {
        assert!(get_preset_by_slug("nextjs").is_some());
        assert!(get_preset_by_slug("vite").is_some());
        assert!(get_preset_by_slug("dockerfile").is_some());
        assert!(get_preset_by_slug("nixpacks").is_some());
        assert!(get_preset_by_slug("nixpacks-node").is_some());
        assert!(get_preset_by_slug("nixpacks-python").is_some());
        assert!(get_preset_by_slug("nixpacks-static").is_some());
        assert!(get_preset_by_slug("nonexistent").is_none());
        assert!(get_preset_by_slug("nixpacks-not-a-real-provider").is_none());
    }

    #[test]
    fn test_every_public_catalog_preset_roundtrips_through_storage() {
        for catalog_preset in all_presets() {
            let slug = catalog_preset.slug();
            let stored = catalog_preset
                .resolve_storage(None)
                .unwrap_or_else(|error| panic!("{slug} is not persistable: {error}"));
            assert!(
                get_preset_for_storage(stored.preset, stored.config.as_ref())
                    .unwrap_or_else(|error| panic!("{slug} cannot be restored: {error}"))
                    .is_some(),
                "{slug} cannot be restored for deployment"
            );
            assert_eq!(
                runtime_slug(stored.preset, stored.config.as_ref()),
                slug,
                "catalog/storage round-trip for {slug}"
            );
        }
    }

    #[test]
    fn test_custom_catalog_variant_roundtrips_through_dockerfile_storage() {
        use temps_entities::preset::{
            DockerfileVariant, Preset as EntityPreset, PresetConfig as EntityPresetConfig,
        };

        let stored = resolve_preset_slug("custom", None).unwrap();
        assert_eq!(stored.preset, EntityPreset::Dockerfile);
        assert!(matches!(
            stored.config.as_ref(),
            Some(EntityPresetConfig::Dockerfile(config))
                if config.variant == DockerfileVariant::Custom
        ));

        let restored = get_preset_for_storage(stored.preset, stored.config.as_ref())
            .unwrap()
            .expect("custom preset should restore");
        assert_eq!(restored.slug(), "custom");

        let switched = resolve_preset_slug("dockerfile", stored.config).unwrap();
        assert!(matches!(
            switched.config.as_ref(),
            Some(EntityPresetConfig::Dockerfile(config))
                if config.variant == DockerfileVariant::File
        ));
        let restored = get_preset_for_storage(switched.preset, switched.config.as_ref())
            .unwrap()
            .expect("standard Dockerfile preset should restore after switching from custom");
        assert_eq!(restored.slug(), "dockerfile");

        let legacy_dockerfile = get_preset_for_storage(EntityPreset::Dockerfile, None)
            .unwrap()
            .expect("legacy Dockerfile preset should restore");
        assert_eq!(legacy_dockerfile.slug(), "dockerfile");
    }

    #[test]
    fn test_nixpacks_multi_provider_config_uses_canonical_runtime_slug() {
        use temps_entities::preset::{
            NixpacksConfig, NixpacksProvider, Preset as EntityPreset,
            PresetConfig as EntityPresetConfig,
        };

        let config = EntityPresetConfig::Nixpacks(NixpacksConfig {
            nixpacks_config: None,
            providers: vec![NixpacksProvider::Auto, NixpacksProvider::Python],
        });
        let stored = resolve_preset_slug("nixpacks", Some(config)).unwrap();

        assert_eq!(stored.preset, EntityPreset::Nixpacks);
        assert_eq!(
            runtime_slug(stored.preset, stored.config.as_ref()),
            "nixpacks"
        );
    }

    #[test]
    fn test_nixpacks_provider_without_catalog_variant_uses_canonical_runtime_slug() {
        use temps_entities::preset::{
            NixpacksConfig, NixpacksProvider, Preset as EntityPreset,
            PresetConfig as EntityPresetConfig,
        };

        let config = EntityPresetConfig::Nixpacks(NixpacksConfig {
            nixpacks_config: None,
            providers: vec![NixpacksProvider::FSharp],
        });

        assert_eq!(
            runtime_slug(EntityPreset::Nixpacks, Some(&config)),
            "nixpacks"
        );
    }

    #[test]
    fn test_nixpacks_variant_overrides_existing_provider_and_preserves_config() {
        use temps_entities::preset::{
            NixpacksConfig, NixpacksProvider, PresetConfig as EntityPresetConfig,
        };

        let existing = EntityPresetConfig::Nixpacks(NixpacksConfig {
            nixpacks_config: Some("[start]\ncmd = \"python main.py\"".to_string()),
            providers: vec![NixpacksProvider::Node],
        });
        let stored = resolve_preset_slug("nixpacks-python", Some(existing)).unwrap();

        match stored.config {
            Some(EntityPresetConfig::Nixpacks(config)) => {
                assert_eq!(config.providers, vec![NixpacksProvider::Python]);
                assert_eq!(
                    config.nixpacks_config.as_deref(),
                    Some("[start]\ncmd = \"python main.py\"")
                );
            }
            other => panic!("expected Nixpacks config, got {other:?}"),
        }
    }

    #[test]
    fn test_nixpacks_invalid_inline_toml_is_rejected_before_storage() {
        use temps_entities::preset::{NixpacksConfig, PresetConfig as EntityPresetConfig};

        let config = EntityPresetConfig::Nixpacks(NixpacksConfig {
            nixpacks_config: Some("invalid = [".to_string()),
            providers: Vec::new(),
        });
        let error = resolve_preset_slug("nixpacks", Some(config)).unwrap_err();

        assert!(matches!(error, PresetResolutionError::InvalidConfig { .. }));
        assert!(error.to_string().contains("failed to parse Nixpacks TOML"));
    }

    #[test]
    fn test_all_presets_returns_presets() {
        let presets = all_presets();
        assert!(!presets.is_empty());

        // Check that all expected presets are present
        let slugs: Vec<String> = presets.iter().map(|p| p.slug()).collect();
        assert!(slugs.contains(&"nextjs".to_string()));
        assert!(slugs.contains(&"vite".to_string()));
        assert!(slugs.contains(&"dockerfile".to_string()));
        assert!(slugs.contains(&"docusaurus".to_string()));
        assert!(slugs.contains(&"java".to_string()));
        assert!(slugs.contains(&"go".to_string()));
        assert!(slugs.contains(&"python".to_string()));
        assert!(slugs.contains(&"rust".to_string()));
        assert!(slugs.contains(&"nixpacks".to_string()));
        assert!(slugs.contains(&"nixpacks-node".to_string()));
        assert!(slugs.contains(&"nixpacks-python".to_string()));
    }

    #[test]
    fn test_project_types() {
        assert_eq!(ProjectType::Server.to_string(), "server");
        assert_eq!(ProjectType::Static.to_string(), "static");
    }

    #[tokio::test]
    async fn test_dockerfile_generation() {
        let temp_dir = create_test_dir_with_files(&["package.json"]);
        let path = temp_dir.path();

        if let Some(preset) = get_preset_by_slug("nextjs") {
            let result = preset
                .dockerfile(DockerfileConfig {
                    use_buildkit: true,
                    root_local_path: path,
                    local_path: path,
                    install_command: Some("npm install"),
                    build_command: Some("npm run build"),
                    output_dir: Some("dist"),
                    build_vars: None,
                    build_secrets: None,
                    project_slug: "test-project",
                })
                .await;

            // Basic checks that dockerfile contains expected content
            assert!(result.content.contains("FROM"));
            assert!(result.content.contains("npm install"));
            assert!(result.content.contains("npm run build"));
        } else {
            panic!("NextJS preset should be available");
        }
    }

    #[test]
    fn test_detect_all_presets_from_files_multiple() {
        // All matching presets should be returned, ordered by priority
        let files = vec![
            "Dockerfile".to_string(),
            "next.config.js".to_string(),
            "vite.config.js".to_string(),
        ];
        let presets = detect_all_presets_from_files(&files);

        assert_eq!(presets.len(), 3);
        assert_eq!(presets[0].slug(), "dockerfile");
        assert_eq!(presets[1].slug(), "nextjs");
        assert_eq!(presets[2].slug(), "vite");
    }

    #[test]
    fn test_preset_priority_docker_first() {
        // detect_preset_from_files returns highest-priority (first) match
        let files = vec![
            "Dockerfile".to_string(),
            "next.config.js".to_string(),
            "vite.config.js".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "dockerfile");
    }

    #[test]
    fn test_preset_priority_docusaurus_before_nextjs() {
        // Docusaurus should be detected before Next.js if both configs exist
        let files = vec![
            "docusaurus.config.js".to_string(),
            "next.config.js".to_string(),
        ];
        let preset = detect_preset_from_files(&files);

        assert!(preset.is_some());
        assert_eq!(preset.unwrap().slug(), "docusaurus");
    }

    #[test]
    fn test_preset_default_ports() {
        // Test that presets return expected default ports
        assert_eq!(get_preset_by_slug("java").unwrap().default_port(), 8080);
        assert_eq!(get_preset_by_slug("go").unwrap().default_port(), 8080);
        assert_eq!(get_preset_by_slug("rust").unwrap().default_port(), 8080);
        assert_eq!(get_preset_by_slug("python").unwrap().default_port(), 8000);
        assert_eq!(get_preset_by_slug("vite").unwrap().default_port(), 5173);
        assert_eq!(get_preset_by_slug("nextjs").unwrap().default_port(), 3000); // Default
        assert_eq!(
            get_preset_by_slug("docusaurus").unwrap().default_port(),
            3000
        ); // Default
        assert_eq!(get_preset_by_slug("rsbuild").unwrap().default_port(), 3000);
        // Default
    }

    #[tokio::test]
    async fn test_pnpm_generated_dependency_layer_installs_with_optional_workspace_config() {
        use std::process::Command;

        if !Command::new("docker")
            .arg("info")
            .output()
            .is_ok_and(|output| output.status.success())
            || !Command::new("pnpm")
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        {
            eprintln!(
                "Docker or pnpm unavailable, skipping pnpm dependency-layer integration test"
            );
            return;
        }

        // Only remove this test's uniquely named image, including on assertion failures.
        struct TestImage(String);
        impl Drop for TestImage {
            fn drop(&mut self) {
                let _ = Command::new("docker").args(["rmi", &self.0]).output();
            }
        }

        for (slug, has_workspace) in [
            ("nextjs", true),
            ("nextjs", false),
            ("react-app", true),
            ("react-app", false),
        ] {
            let dir = TempDir::new().unwrap();
            let dependencies = if has_workspace {
                r#"{"sharp":"0.33.5","@parcel/watcher":"2.5.1"}"#
            } else {
                r#"{"is-number":"7.0.0"}"#
            };
            fs::write(
                dir.path().join("package.json"),
                format!(
                    r#"{{"name":"test-app","version":"1.0.0","packageManager":"pnpm@11.9.0","dependencies":{dependencies}}}"#
                ),
            )
            .unwrap();
            if has_workspace {
                fs::write(
                    dir.path().join("pnpm-workspace.yaml"),
                    "allowBuilds:\n  sharp: true\n  '@parcel/watcher': true\n",
                )
                .unwrap();
            }

            // Generate a real lockfile without installing dependencies on the host.
            let lockfile = Command::new("pnpm")
                .args(["install", "--lockfile-only"])
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(
                lockfile.status.success(),
                "Lockfile generation failed: {}{}",
                String::from_utf8_lossy(&lockfile.stdout),
                String::from_utf8_lossy(&lockfile.stderr)
            );

            let generated = get_preset_by_slug(slug)
                .unwrap()
                .dockerfile(DockerfileConfig::new(dir.path(), dir.path(), "test-app"))
                .await
                .content;
            // Exercise the generated dependency stage, excluding application build and runtime
            // stages. No additional context files are copied into this stage.
            let source_copy = if slug == "nextjs" {
                "# Copy project files"
            } else {
                "# Copy the rest of the application code"
            };
            let (dependency_layer, _) = generated.split_once(source_copy).unwrap();
            let verify = if has_workspace {
                "RUN node -e \"require('sharp'); require('@parcel/watcher')\"\n"
            } else {
                "RUN node -e \"if (!require('is-number')(42)) process.exit(1)\"\n"
            };
            let dockerfile = format!("{dependency_layer}\n{verify}");
            let image = TestImage(format!(
                "temps-pnpm-config:{}-{}",
                std::process::id(),
                dir.path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_lowercase()
            ));
            let build = || {
                Command::new("docker")
                    .args(["build", "-t", &image.0, "."])
                    .current_dir(dir.path())
                    .output()
                    .unwrap()
            };
            if has_workspace && slug == "nextjs" {
                // Removing only the configuration COPY reproduces the original failure.
                fs::write(
                    dir.path().join("Dockerfile"),
                    dockerfile.replace("COPY pnpm-workspace.yaml ./\n", ""),
                )
                .unwrap();
                let broken = build();
                assert!(!broken.status.success());
                // BuildKit reports RUN output on stderr, the legacy builder on stdout.
                let output = format!(
                    "{}{}",
                    String::from_utf8_lossy(&broken.stdout),
                    String::from_utf8_lossy(&broken.stderr)
                );
                assert!(
                    output.contains("ERR_PNPM_IGNORED_BUILDS"),
                    "Expected ignored-builds failure: {output}"
                );
            }
            fs::write(dir.path().join("Dockerfile"), dockerfile).unwrap();
            let result = build();
            assert!(
                result.status.success(),
                "Generated dependency layer failed, preset={slug}, workspace={has_workspace}: {}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    #[tokio::test]
    async fn test_pnpm_workspace_config_is_copied_before_install() {
        for slug in ["nextjs", "vite", "rsbuild", "docusaurus", "react-app"] {
            for has_workspace in [true, false] {
                for use_buildkit in [true, false] {
                    let dir = TempDir::new().unwrap();
                    fs::write(
                        dir.path().join("package.json"),
                        r#"{"name":"test-app","packageManager":"pnpm@11.9.0","scripts":{"build":"echo build"}}"#,
                    )
                    .unwrap();
                    fs::write(
                        dir.path().join("pnpm-lock.yaml"),
                        "lockfileVersion: '9.0'\n",
                    )
                    .unwrap();
                    if has_workspace {
                        // Single-package projects also use this file for install configuration.
                        fs::write(
                            dir.path().join("pnpm-workspace.yaml"),
                            "allowBuilds:\n  sharp: true\n",
                        )
                        .unwrap();
                    }
                    let config = DockerfileConfig::new(dir.path(), dir.path(), "test-app")
                        .with_buildkit(use_buildkit);
                    let dockerfile = get_preset_by_slug(slug)
                        .unwrap()
                        .dockerfile(config)
                        .await
                        .content;
                    let install = dockerfile.find("pnpm install").unwrap();
                    let source_copy = dockerfile.find("COPY . .").unwrap();
                    assert!(dockerfile[install..].starts_with("pnpm install --frozen-lockfile"));
                    if slug == "react-app" {
                        let setup = dockerfile.find("RUN corepack enable").unwrap();
                        assert!(
                            setup < install,
                            "{slug}: provision pnpm before installation"
                        );
                    }
                    assert!(
                        install < source_copy,
                        "{slug}: keep source out of dependency layer"
                    );
                    if has_workspace {
                        let workspace_copy = dockerfile
                            .find(if slug == "nextjs" {
                                "\"pnpm-workspace.yaml*\""
                            } else {
                                "COPY pnpm-workspace.yaml ./"
                            })
                            .unwrap_or_else(|| panic!("{slug}: missing pnpm configuration copy"));
                        assert!(
                            workspace_copy < install,
                            "{slug}: copy configuration before install"
                        );
                    } else {
                        assert!(
                            !dockerfile.contains("pnpm-workspace.yaml"),
                            "{slug}: do not COPY a missing optional file"
                        );
                    }
                }
            }
        }
    }
}
