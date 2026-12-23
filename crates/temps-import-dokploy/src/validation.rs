// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pre-flight validation rules for Dokploy imports

use temps_import_types::{
    DataImplicationSeverity, ImportPlan, ImportValidationRule, ValidationLevel, ValidationResult,
    WorkloadSnapshot,
};

#[cfg(test)]
pub(crate) mod fixtures {
    use std::collections::HashMap;
    use temps_import_types::plan::{
        DeploymentConfiguration, DeploymentStrategy, DomainAction, DomainPlan,
        EnvironmentConfiguration, NetworkConfiguration, NetworkMode, PlanComplexity, PlanMetadata,
        ProjectConfiguration, ProjectType, ResourceCounts, ResourceLimits, RiskLevel,
        ServiceAction, ServicePlan,
    };
    use temps_import_types::{
        ImportPlan, MigrationSummary, NetworkInfo, ResourceInfo, WorkloadId, WorkloadSnapshot,
        WorkloadStatus, WorkloadType,
    };

    /// `git_source`: `Some("custom_url")` sets `custom_git_url`; `Some("github")`
    /// (or gitlab/bitbucket/gitea) sets `source_type` to that provider name.
    pub fn snapshot(image: Option<&str>, git_source: Option<&str>) -> WorkloadSnapshot {
        let source_metadata = match git_source {
            Some("custom_url") => {
                serde_json::json!({ "custom_git_url": "https://example.com/owner/repo.git" })
            }
            Some(provider) => serde_json::json!({ "source_type": provider }),
            None => serde_json::json!({}),
        };
        WorkloadSnapshot {
            id: WorkloadId::new("shop"),
            name: Some("shop".to_string()),
            workload_type: WorkloadType::Container,
            status: WorkloadStatus::Running,
            image: image.map(|i| i.to_string()),
            command: None,
            entrypoint: None,
            working_dir: None,
            env: HashMap::new(),
            ports: HashMap::new(),
            volumes: vec![],
            network: NetworkInfo {
                mode: NetworkMode::Bridge,
                networks: vec![],
                hostname: None,
                domain_name: None,
            },
            resources: ResourceInfo::default(),
            labels: HashMap::new(),
            health_check: None,
            restart_policy: None,
            created_at: chrono::Utc::now(),
            source_metadata,
        }
    }

    /// A minimal, otherwise-empty plan with the given services/domains —
    /// everything else is a dummy value the validation rules under test
    /// don't read.
    pub fn plan_with(services: Vec<ServicePlan>, domains: Vec<DomainPlan>) -> ImportPlan {
        ImportPlan {
            version: "1".to_string(),
            source: "dokploy".to_string(),
            source_id: "shop".to_string(),
            project: ProjectConfiguration {
                name: "shop".to_string(),
                slug: "shop".to_string(),
                project_type: ProjectType::Git,
                is_web_app: true,
            },
            environment: EnvironmentConfiguration {
                name: "production".to_string(),
                subdomain: "shop".to_string(),
                resources: ResourceLimits {
                    cpu_limit: None,
                    memory_limit: None,
                    cpu_request: None,
                    memory_request: None,
                },
            },
            deployment: DeploymentConfiguration {
                image: "nginx:latest".to_string(),
                build: None,
                strategy: DeploymentStrategy::Replace,
                env_vars: vec![],
                ports: vec![],
                volumes: vec![],
                network: NetworkConfiguration {
                    mode: NetworkMode::Bridge,
                    hostname: None,
                    dns_servers: vec![],
                },
                resources: ResourceLimits {
                    cpu_limit: None,
                    memory_limit: None,
                    cpu_request: None,
                    memory_request: None,
                },
                command: None,
                entrypoint: None,
                working_dir: None,
                health_check: None,
                git: None,
            },
            services,
            domains,
            additional_deployments: vec![],
            not_imported: vec![],
            excluded_domains: vec![],
            start_notice: None,
            steps: vec![],
            summary: MigrationSummary {
                headline: "test".to_string(),
                overall_risk: RiskLevel::Low,
                resource_counts: ResourceCounts::default(),
                critical_warnings: vec![],
                manual_actions_required: vec![],
                unsupported_features: vec![],
            },
            metadata: PlanMetadata {
                generated_at: chrono::Utc::now(),
                generator_version: "test".to_string(),
                complexity: PlanComplexity::Low,
                warnings: vec![],
            },
            cost_analysis: None,
        }
    }

    pub fn service(name: &str, unreachable: bool) -> ServicePlan {
        ServicePlan {
            name: name.to_string(),
            service_type: "postgres".to_string(),
            version: None,
            parameters: HashMap::new(),
            env_var_mappings: HashMap::new(),
            action: ServiceAction::Create,
            action_description: String::new(),
            data_implications: if unreachable {
                vec![temps_import_types::DataImplication {
                    severity: temps_import_types::DataImplicationSeverity::DataNotMigrated,
                    message: "not reachable".to_string(),
                    recommended_action: None,
                }]
            } else {
                vec![]
            },
        }
    }

    pub fn domain(name: &str, action: DomainAction) -> DomainPlan {
        DomainPlan {
            domain: name.to_string(),
            environment: "production".to_string(),
            redirect_to: None,
            status_code: None,
            action,
            action_description: String::new(),
            replacement: None,
        }
    }
}

pub struct DokployValidationRules;

impl DokployValidationRules {
    pub fn all_rules() -> Vec<Box<dyn ImportValidationRule>> {
        vec![
            Box::new(SourcePresentRule),
            Box::new(DatabaseReachabilityRule),
            Box::new(GeneratedDomainRule),
        ]
    }
}

/// The workload must have either a registry image or a git source.
struct SourcePresentRule;

impl ImportValidationRule for SourcePresentRule {
    fn rule_id(&self) -> &str {
        "dokploy-source-present"
    }
    fn rule_name(&self) -> &str {
        "Deployable source present"
    }
    fn level(&self) -> ValidationLevel {
        ValidationLevel::Critical
    }
    fn validate(&self, snapshot: &WorkloadSnapshot, _plan: &ImportPlan) -> ValidationResult {
        let has_image = snapshot.image.as_deref().is_some_and(|i| !i.is_empty());
        let has_git = snapshot
            .source_metadata
            .get("custom_git_url")
            .and_then(|v| v.as_str())
            .is_some_and(|r| !r.is_empty())
            || snapshot
                .source_metadata
                .get("source_type")
                .and_then(|v| v.as_str())
                .is_some_and(|s| matches!(s, "github" | "gitlab" | "bitbucket" | "gitea"));
        let passed = has_image || has_git;
        ValidationResult {
            rule_id: self.rule_id().to_string(),
            rule_name: self.rule_name().to_string(),
            level: self.level(),
            passed,
            message: if has_image {
                format!(
                    "Application deploys image '{}'",
                    snapshot.image.as_deref().unwrap_or_default()
                )
            } else if has_git {
                "Application builds from a git repository".to_string()
            } else {
                format!(
                    "Application '{}' has neither a container image nor a git source — nothing to deploy",
                    snapshot.id
                )
            },
            remediation: (!passed)
                .then(|| "Check the application's source configuration in Dokploy".to_string()),
            affected_resources: vec![snapshot.id.to_string()],
        }
    }
}

/// Databases without an external port can't have their data copied from
/// outside the Dokploy server.
struct DatabaseReachabilityRule;

impl ImportValidationRule for DatabaseReachabilityRule {
    fn rule_id(&self) -> &str {
        "dokploy-database-reachability"
    }
    fn rule_name(&self) -> &str {
        "Database data reachability"
    }
    fn level(&self) -> ValidationLevel {
        ValidationLevel::Warning
    }
    fn validate(&self, _snapshot: &WorkloadSnapshot, plan: &ImportPlan) -> ValidationResult {
        let unreachable: Vec<&str> = plan
            .services
            .iter()
            .filter(|s| {
                s.data_implications
                    .iter()
                    .any(|i| i.severity == DataImplicationSeverity::DataNotMigrated)
            })
            .map(|s| s.name.as_str())
            .collect();
        let passed = unreachable.is_empty();
        ValidationResult {
            rule_id: self.rule_id().to_string(),
            rule_name: self.rule_name().to_string(),
            level: self.level(),
            passed,
            message: if passed {
                "All databases are reachable for dump/restore (or there are none)".to_string()
            } else {
                format!(
                    "{} database(s) have no external port: {} — their data needs a manual dump on the Dokploy server",
                    unreachable.len(),
                    unreachable.join(", ")
                )
            },
            remediation: (!passed).then(|| {
                "Set an external port on these databases in Dokploy before migrating, or plan a docker-exec dump on the source server".to_string()
            }),
            affected_resources: unreachable.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// Generated wildcard-DNS domains are skipped — surface it for transparency.
struct GeneratedDomainRule;

impl ImportValidationRule for GeneratedDomainRule {
    fn rule_id(&self) -> &str {
        "dokploy-generated-domains"
    }
    fn rule_name(&self) -> &str {
        "Generated domains"
    }
    fn level(&self) -> ValidationLevel {
        ValidationLevel::Info
    }
    fn validate(&self, _snapshot: &WorkloadSnapshot, plan: &ImportPlan) -> ValidationResult {
        let skipped: Vec<&str> = plan
            .domains
            .iter()
            .filter(|d| d.action == temps_import_types::DomainAction::Skip)
            .map(|d| d.domain.as_str())
            .collect();
        ValidationResult {
            rule_id: self.rule_id().to_string(),
            rule_name: self.rule_name().to_string(),
            level: self.level(),
            passed: true,
            message: if skipped.is_empty() {
                "No generated domains to skip".to_string()
            } else {
                format!(
                    "{} generated domain(s) will be skipped (temps assigns its own): {}",
                    skipped.len(),
                    skipped.join(", ")
                )
            },
            remediation: None,
            affected_resources: skipped.iter().map(|s| s.to_string()).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use temps_import_types::plan::DomainAction;

    #[test]
    fn source_present_rule_passes_for_an_image() {
        let result = SourcePresentRule.validate(
            &snapshot(Some("nginx:latest"), None),
            &plan_with(vec![], vec![]),
        );
        assert!(result.passed);
    }

    #[test]
    fn source_present_rule_passes_for_a_custom_git_url() {
        let result = SourcePresentRule.validate(
            &snapshot(None, Some("custom_url")),
            &plan_with(vec![], vec![]),
        );
        assert!(result.passed);
    }

    #[test]
    fn source_present_rule_passes_for_each_known_git_provider_source_type() {
        for provider in ["github", "gitlab", "bitbucket", "gitea"] {
            let result = SourcePresentRule
                .validate(&snapshot(None, Some(provider)), &plan_with(vec![], vec![]));
            assert!(
                result.passed,
                "{provider} should be recognized as a git source"
            );
        }
    }

    #[test]
    fn source_present_rule_fails_for_an_unknown_source_type() {
        // Only the 4 known provider names count as a git source — anything
        // else (e.g. "docker", the compose source type) must not pass.
        let result =
            SourcePresentRule.validate(&snapshot(None, Some("docker")), &plan_with(vec![], vec![]));
        assert!(!result.passed);
    }

    #[test]
    fn source_present_rule_fails_with_neither_image_nor_git_source() {
        let result = SourcePresentRule.validate(&snapshot(None, None), &plan_with(vec![], vec![]));
        assert!(!result.passed);
        assert!(result.remediation.is_some());
    }

    #[test]
    fn database_reachability_rule_passes_when_all_services_reachable() {
        let plan = plan_with(vec![service("db", false)], vec![]);
        let result = DatabaseReachabilityRule.validate(&snapshot(None, None), &plan);
        assert!(result.passed);
    }

    #[test]
    fn database_reachability_rule_fails_and_names_unreachable_services() {
        let plan = plan_with(vec![service("db", true), service("cache", false)], vec![]);
        let result = DatabaseReachabilityRule.validate(&snapshot(None, None), &plan);
        assert!(!result.passed);
        assert!(result.message.contains("db"));
        assert!(!result.message.contains("cache"));
        assert_eq!(result.affected_resources, vec!["db".to_string()]);
    }

    #[test]
    fn generated_domain_rule_is_informational_and_lists_skipped_domains() {
        let plan = plan_with(
            vec![],
            vec![
                domain("app.example.com", DomainAction::Import),
                domain("app.traefik.me", DomainAction::Skip),
            ],
        );
        let result = GeneratedDomainRule.validate(&snapshot(None, None), &plan);
        assert!(result.passed);
        assert!(result.message.contains("app.traefik.me"));
        assert!(!result.message.contains("app.example.com"));
    }
}
