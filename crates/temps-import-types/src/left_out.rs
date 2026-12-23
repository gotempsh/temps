// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an import plan leaves out.
//!
//! Executing a plan creates one project with one application. The source
//! platform usually groups more than that: sibling apps, roles and workloads,
//! and the domains that route to them. This module is the one place that
//! reports those, so every importer says the same thing: the item by name,
//! that it is **not** imported, and how to move it.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use utoipa::ToSchema;

use crate::plan::{ImportPlan, ManualAction, ManualActionTiming, ServiceAction};

/// Why siblings are not created, in every importer's words.
pub const ONE_WORKLOAD_PER_IMPORT: &str =
    "An import creates one temps project with one application";

/// A workload next to the imported one on the source platform that executing
/// the plan does **not** create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NotImportedWorkload {
    /// Name on the source platform
    pub name: String,
    /// Workload ID to pick in a second import, when the source lists this
    /// workload on its own
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_id: Option<String>,
    /// Why it is not imported
    pub reason: String,
    /// What to do to move it
    pub how_to_move: String,
}

/// A domain found next to the imported workload that is **not** planned for
/// its project, because it serves a different workload or because what it
/// serves could not be determined. Also lists the paths of a planned domain
/// that another workload serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ExcludedDomain {
    /// Full domain name
    pub domain: String,
    /// The workload it routes to on the source platform, when known
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub belongs_to: Option<String>,
    /// Why it is not planned for this project
    pub reason: String,
    /// What to do about it, unless it simply moves with the workload it
    /// belongs to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub what_to_do: Option<String>,
}

impl ExcludedDomain {
    /// A domain that routes to another workload
    pub fn of_workload(domain: impl Into<String>, workload: impl Into<String>) -> Self {
        let workload = workload.into();
        Self {
            domain: domain.into(),
            reason: format!("It routes to '{workload}', which this import does not create"),
            belongs_to: Some(workload),
            what_to_do: None,
        }
    }

    /// A domain planned for this project that also routes to another workload
    /// under some of its paths. That part is what is left out.
    pub fn partly_of_workload(
        domain: impl Into<String>,
        workload: impl Into<String>,
        path: &str,
    ) -> Self {
        let workload = workload.into();
        Self {
            domain: domain.into(),
            reason: format!(
                "Its path '{path}' routes to '{workload}', which this import does not create. A temps domain routes the whole host, so once DNS points at temps that path reaches this project instead"
            ),
            what_to_do: Some(split_host_advice()),
            belongs_to: Some(workload),
        }
    }

    /// A domain planned for this project, one of whose paths routes somewhere
    /// that could not be determined
    pub fn partly_undetermined(domain: impl Into<String>, path: &str, why: &str) -> Self {
        Self {
            domain: domain.into(),
            belongs_to: None,
            reason: format!(
                "Where its path '{path}' routes could not be determined ({why}). A temps domain routes the whole host, so once DNS points at temps that path reaches this project"
            ),
            what_to_do: Some(format!(
                "Check what serves that path before moving DNS. If it is another application: {}",
                split_host_advice()
            )),
        }
    }

    /// A domain of which the imported workload serves only some paths, so it
    /// is not planned
    pub fn split_by_path(domain: impl Into<String>, own_paths: &[&str]) -> Self {
        Self {
            domain: domain.into(),
            belongs_to: None,
            reason: format!(
                "Only its path(s) {} route to this workload, and a temps domain routes the whole host",
                own_paths.join(", ")
            ),
            what_to_do: Some(split_host_advice()),
        }
    }

    /// A domain whose target could not be determined
    pub fn undetermined(domain: impl Into<String>, why: impl Into<String>) -> Self {
        Self {
            domain: domain.into(),
            belongs_to: None,
            reason: why.into(),
            what_to_do: Some(
                "It is NOT imported by this plan: add it to the project that serves it".to_string(),
            ),
        }
    }
}

/// How to keep every path of a host working when several workloads share it.
fn split_host_advice() -> String {
    "Keep the current path routing in front of both applications until you replace it, or give each application its own hostname".to_string()
}

/// One route the source platform has from a host (and path) to a workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainRoute {
    pub host: String,
    /// Path prefix, `/` when the route covers the whole host
    pub path: String,
    pub target: RouteTarget,
}

/// Where a [`DomainRoute`] goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    /// The workload being imported
    Picked,
    /// Another workload, by name
    Other(String),
    /// Could not be determined, with the reason
    Unknown(String),
}

impl DomainRoute {
    pub fn new(host: impl Into<String>, path: &str, target: RouteTarget) -> Self {
        Self {
            host: host.into(),
            path: if path.is_empty() {
                "/".to_string()
            } else {
                path.to_string()
            },
            target,
        }
    }

    /// Parse one URL or bare host (`https://app.example.com/api`,
    /// `app.example.com`) as the source platform writes it.
    pub fn parse(raw: &str, target: RouteTarget) -> Option<Self> {
        let without_scheme = raw
            .trim()
            .split_once("://")
            .map_or(raw.trim(), |(_, rest)| rest);
        // The authority ends at the first path, query or fragment delimiter,
        // and a query or fragment does not decide where a request goes.
        let without_query = without_scheme
            .split(['?', '#'])
            .next()
            .unwrap_or(without_scheme);
        let (authority, path) = without_query.split_once('/').unwrap_or((without_query, ""));
        // Only the host: never carry credentials a URL may embed.
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = match authority.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
            _ => authority,
        }
        .to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        Some(Self::new(
            host,
            &format!("/{}", path.trim_end_matches('/')),
            target,
        ))
    }

    pub fn is_root(&self) -> bool {
        self.path == "/"
    }
}

/// Decide which hosts may be planned as domains of the imported project.
///
/// A temps custom domain routes a whole host to one project, so a host is
/// planned only when the imported workload serves all of it, or serves its
/// root path (the parts other workloads serve are then reported). Anything
/// else would send traffic to the wrong application, so it is left out with
/// the reason. A host whose target cannot be determined is left out too.
pub fn split_domain_routes(routes: &[DomainRoute]) -> (Vec<String>, Vec<ExcludedDomain>) {
    let mut planned: Vec<String> = Vec::new();
    let mut excluded: Vec<ExcludedDomain> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    for host in routes.iter().map(|route| route.host.as_str()) {
        if !seen.insert(host) {
            continue;
        }
        let of_host: Vec<&DomainRoute> = routes.iter().filter(|r| r.host == host).collect();
        let (own, foreign): (Vec<&DomainRoute>, Vec<&DomainRoute>) = of_host
            .into_iter()
            .partition(|route| route.target == RouteTarget::Picked);

        if own.is_empty() {
            // Nothing here serves the imported workload. Name the workloads
            // that are known; only when none is, say why.
            let mut named: HashSet<&str> = HashSet::new();
            let mut why: Option<&str> = None;
            for route in &foreign {
                match &route.target {
                    RouteTarget::Other(workload) => {
                        if named.insert(workload) {
                            excluded.push(ExcludedDomain::of_workload(host, workload.as_str()));
                        }
                    }
                    RouteTarget::Unknown(reason) => why = why.or(Some(reason)),
                    RouteTarget::Picked => {}
                }
            }
            if named.is_empty() {
                if let Some(reason) = why {
                    excluded.push(ExcludedDomain::undetermined(host, reason));
                }
            }
            continue;
        }

        if !foreign.is_empty() && !own.iter().any(|route| route.is_root()) {
            let paths: Vec<&str> = own.iter().map(|route| route.path.as_str()).collect();
            excluded.push(ExcludedDomain::split_by_path(host, &paths));
            continue;
        }

        planned.push(host.to_string());
        for route in foreign {
            match &route.target {
                // The same host and path as the imported workload's own: they
                // serve it together, so nothing is cut off.
                RouteTarget::Other(_) if own.iter().any(|mine| mine.path == route.path) => {}
                RouteTarget::Other(workload) => excluded.push(ExcludedDomain::partly_of_workload(
                    host,
                    workload.as_str(),
                    &route.path,
                )),
                RouteTarget::Unknown(why) => {
                    excluded.push(ExcludedDomain::partly_undetermined(host, &route.path, why))
                }
                RouteTarget::Picked => {}
            }
        }
    }
    (planned, excluded)
}

/// A sibling workload as an importer found it, before it is reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiblingWorkload {
    /// Name on the source platform
    pub name: String,
    /// How it can be moved
    pub route: SiblingRoute,
}

/// How a sibling workload can be moved to temps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiblingRoute {
    /// The source lists it on its own: a second import can pick it
    ImportAgain { workload_id: String },
    /// The source does not list it on its own
    NotSelectable { why: String },
}

impl SiblingWorkload {
    pub fn import_again(name: impl Into<String>, workload_id: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            route: SiblingRoute::ImportAgain {
                workload_id: workload_id.into(),
            },
        }
    }

    pub fn not_selectable(name: impl Into<String>, why: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            route: SiblingRoute::NotSelectable { why: why.into() },
        }
    }
}

impl ImportPlan {
    /// Report sibling workloads as not imported: one [`NotImportedWorkload`]
    /// and one manual action each. Call it once the plan's services are known.
    pub fn leave_out_workloads(&mut self, siblings: impl IntoIterator<Item = SiblingWorkload>) {
        let creates_services = self
            .services
            .iter()
            .any(|service| service.action == ServiceAction::Create);
        for sibling in siblings {
            let SiblingWorkload { name, route } = sibling;
            let (workload_id, mut how_to_move) = match route {
                SiblingRoute::ImportAgain { workload_id } => {
                    let mut how = format!(
                        "Run the import again, pick '{name}' and give it its own project name."
                    );
                    if creates_services {
                        how.push_str(
                            " That import plans its own copy of the databases listed here: if both share one, point its variables at the service this import creates.",
                        );
                    }
                    (Some(workload_id), how)
                }
                SiblingRoute::NotSelectable { why } => (
                    None,
                    format!("{why}. Create a separate temps project for it."),
                ),
            };
            how_to_move.push_str(
                " If it is a process that does not answer HTTP (a worker, bot or scheduler), run it as a Docker Compose project.",
            );
            self.summary.manual_actions_required.push(ManualAction {
                timing: ManualActionTiming::AfterMigration,
                description: format!(
                    "Import sibling workload '{name}' as its own temps project: it is NOT imported by this plan"
                ),
                reason: ONE_WORKLOAD_PER_IMPORT.to_string(),
            });
            self.not_imported.push(NotImportedWorkload {
                name,
                workload_id,
                reason: ONE_WORKLOAD_PER_IMPORT.to_string(),
                how_to_move,
            });
        }
    }

    /// Report domains that are not planned for this project. One that belongs
    /// to another workload moves with it; any other gets a manual action,
    /// because nothing else will take care of it.
    pub fn leave_out_domains(&mut self, domains: impl IntoIterator<Item = ExcludedDomain>) {
        for domain in domains {
            if let Some(what_to_do) = &domain.what_to_do {
                self.summary.manual_actions_required.push(ManualAction {
                    timing: ManualActionTiming::AfterMigration,
                    description: format!("Domain '{}': {what_to_do}", domain.domain),
                    reason: domain.reason.clone(),
                });
            }
            self.excluded_domains.push(domain);
        }
    }

    /// Say plainly that executing the plan starts the application with the
    /// copied variables. `copies_secrets` is whether the importer brings over
    /// secret values ([`crate::WorkloadImporter::copies_secret_values`]).
    ///
    /// Set on [`ImportPlan::start_notice`] for the confirmation, and added to
    /// the critical warnings so clients that only show those still say it.
    pub fn announce_start(&mut self, copies_secrets: bool) {
        let total = self.deployment.env_vars.len();
        let secrets = self
            .deployment
            .env_vars
            .iter()
            .filter(|variable| variable.is_secret)
            .count();
        let app = &self.project.name;
        let source = &self.source;
        let notice = if copies_secrets || secrets == 0 {
            format!(
                "Executing this import starts '{app}' in temps with {total} variable(s) copied from {source}. A bot, queue consumer or scheduler inside it then runs in both places until you stop the old copy."
            )
        } else {
            format!(
                "Executing this import starts '{app}' in temps with {copied} variable(s) copied from {source}. {secrets} secret value(s) are NOT copied, so it starts without them and may fail until you set them. A bot, queue consumer or scheduler that works without those secrets then runs in both places until you stop the old copy.",
                copied = total - secrets,
            )
        };
        self.summary.critical_warnings.push(notice.clone());
        self.start_notice = Some(notice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::*;
    use std::collections::HashMap;

    fn variable(key: &str, is_secret: bool) -> EnvironmentVariable {
        EnvironmentVariable {
            key: key.to_string(),
            value: "value-of-it".to_string(),
            is_secret,
            source_description: None,
        }
    }

    fn plan(env_vars: Vec<EnvironmentVariable>) -> ImportPlan {
        let resources = ResourceLimits {
            cpu_limit: None,
            memory_limit: None,
            cpu_request: None,
            memory_request: None,
        };
        ImportPlan {
            version: "1.0".to_string(),
            source: "coolify".to_string(),
            source_id: "app-1".to_string(),
            project: ProjectConfiguration {
                name: "shop".to_string(),
                slug: "shop".to_string(),
                project_type: ProjectType::Docker,
                is_web_app: true,
            },
            environment: EnvironmentConfiguration {
                name: "production".to_string(),
                subdomain: "shop".to_string(),
                resources: resources.clone(),
            },
            deployment: DeploymentConfiguration {
                image: "nginx:1".to_string(),
                build: None,
                strategy: DeploymentStrategy::Replace,
                env_vars,
                ports: vec![],
                volumes: vec![],
                network: NetworkConfiguration {
                    mode: NetworkMode::Bridge,
                    hostname: None,
                    dns_servers: vec![],
                },
                resources,
                command: None,
                entrypoint: None,
                working_dir: None,
                health_check: None,
                git: None,
            },
            services: vec![],
            domains: vec![],
            additional_deployments: vec![],
            not_imported: vec![],
            excluded_domains: vec![],
            start_notice: None,
            steps: vec![],
            summary: MigrationSummary {
                headline: String::new(),
                overall_risk: RiskLevel::None,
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

    fn created_service() -> ServicePlan {
        ServicePlan {
            name: "db".to_string(),
            service_type: "postgres".to_string(),
            version: None,
            parameters: HashMap::new(),
            env_var_mappings: HashMap::new(),
            action: ServiceAction::Create,
            action_description: String::new(),
            data_implications: vec![],
        }
    }

    #[test]
    fn a_selectable_sibling_is_moved_by_importing_again() {
        let mut plan = plan(vec![]);
        plan.leave_out_workloads([SiblingWorkload::import_again("worker", "app-2")]);

        let sibling = &plan.not_imported[0];
        assert_eq!(sibling.workload_id.as_deref(), Some("app-2"));
        assert_eq!(sibling.reason, ONE_WORKLOAD_PER_IMPORT);
        assert!(sibling
            .how_to_move
            .starts_with("Run the import again, pick 'worker'"));
        assert!(sibling.how_to_move.contains("Docker Compose project"));
        // No databases in this plan, so nothing to say about a second copy.
        assert!(!sibling.how_to_move.contains("databases"));

        let action = &plan.summary.manual_actions_required[0];
        assert_eq!(
            action.description,
            "Import sibling workload 'worker' as its own temps project: it is NOT imported by this plan"
        );
    }

    #[test]
    fn importing_again_warns_about_a_second_copy_of_the_databases() {
        let mut plan = plan(vec![]);
        plan.services = vec![created_service()];
        plan.leave_out_workloads([SiblingWorkload::import_again("worker", "app-2")]);
        assert!(plan.not_imported[0]
            .how_to_move
            .contains("its own copy of the databases"));
    }

    #[test]
    fn a_sibling_that_cannot_be_picked_is_not_told_to_import_again() {
        let mut plan = plan(vec![]);
        plan.leave_out_workloads([SiblingWorkload::not_selectable(
            "job",
            "A Kamal role cannot be picked on its own",
        )]);
        let sibling = &plan.not_imported[0];
        assert_eq!(sibling.workload_id, None);
        assert!(!sibling.how_to_move.contains("import again"));
        assert!(sibling.how_to_move.contains("cannot be picked on its own"));
        assert!(sibling.how_to_move.contains("Docker Compose project"));
    }

    #[test]
    fn only_domains_nothing_else_brings_over_need_a_manual_action() {
        let mut plan = plan(vec![]);
        plan.leave_out_domains([
            ExcludedDomain::of_workload("worker.example.com", "worker"),
            ExcludedDomain::undetermined("mystery.example.com", "No idea"),
        ]);
        assert_eq!(plan.excluded_domains.len(), 2);
        let actions = &plan.summary.manual_actions_required;
        assert_eq!(actions.len(), 1);
        assert!(actions[0].description.contains("mystery.example.com"));
        assert_eq!(actions[0].reason, "No idea");
    }

    #[test]
    fn the_start_notice_says_the_app_runs_with_the_copied_variables() {
        let mut plan = plan(vec![variable("PLAN", false), variable("BOT_TOKEN", true)]);
        plan.announce_start(true);
        let notice = plan.start_notice.clone().unwrap();
        assert_eq!(
            notice,
            "Executing this import starts 'shop' in temps with 2 variable(s) copied from coolify. A bot, queue consumer or scheduler inside it then runs in both places until you stop the old copy."
        );
        // Clients that only show the warnings say it too.
        assert_eq!(plan.summary.critical_warnings, vec![notice.clone()]);
        assert!(!notice.contains("value-of-it"));
    }

    #[test]
    fn the_start_notice_does_not_count_secrets_that_are_not_copied() {
        let mut plan = plan(vec![variable("PLAN", false), variable("BOT_TOKEN", true)]);
        plan.announce_start(false);
        let notice = plan.start_notice.unwrap();
        assert!(notice.contains("with 1 variable(s) copied"));
        assert!(notice.contains("1 secret value(s) are NOT copied"));
        assert!(notice.contains("runs in both places"));
    }

    fn route(host: &str, path: &str, target: RouteTarget) -> DomainRoute {
        DomainRoute::new(host, path, target)
    }

    fn other(name: &str) -> RouteTarget {
        RouteTarget::Other(name.to_string())
    }

    #[test]
    fn parses_urls_and_bare_hosts() {
        let parse = |raw: &str| {
            DomainRoute::parse(raw, RouteTarget::Picked).map(|route| (route.host, route.path))
        };
        let expected = |host: &str, path: &str| Some((host.to_string(), path.to_string()));
        assert_eq!(
            parse("https://App.example.com"),
            expected("app.example.com", "/")
        );
        assert_eq!(
            parse(" http://app.example.com:8080/api/ "),
            expected("app.example.com", "/api")
        );
        assert_eq!(parse("app.example.com/"), expected("app.example.com", "/"));
        assert_eq!(
            parse("https://user:hunter2@app.example.com/x"),
            expected("app.example.com", "/x")
        );
        assert_eq!(
            parse("https://shop.example.com?preview=1"),
            expected("shop.example.com", "/")
        );
        assert_eq!(
            parse("https://shop.example.com:8443#top/x"),
            expected("shop.example.com", "/")
        );
        assert_eq!(
            parse("shop.example.com/api/?preview=a@b/c"),
            expected("shop.example.com", "/api")
        );
        assert_eq!(parse(""), None);
        assert_eq!(parse("https://"), None);
    }

    #[test]
    fn hosts_are_split_by_the_workload_they_route_to() {
        let (planned, excluded) = split_domain_routes(&[
            route("shop.example.com", "/", RouteTarget::Picked),
            route("admin.example.com", "/", other("admin")),
            route(
                "who.example.com",
                "/",
                RouteTarget::Unknown("No idea".to_string()),
            ),
        ]);
        assert_eq!(planned, vec!["shop.example.com"]);
        assert_eq!(
            excluded,
            vec![
                ExcludedDomain::of_workload("admin.example.com", "admin"),
                ExcludedDomain::undetermined("who.example.com", "No idea"),
            ]
        );
    }

    #[test]
    fn a_host_served_only_by_others_names_each_of_them_once() {
        let (planned, excluded) = split_domain_routes(&[
            route("example.com", "/", other("web")),
            route("example.com", "/static", other("web")),
            route("example.com", "/api", other("api")),
            route(
                "example.com",
                "/x",
                RouteTarget::Unknown("No idea".to_string()),
            ),
        ]);
        assert!(planned.is_empty());
        let owners: Vec<Option<&str>> = excluded.iter().map(|d| d.belongs_to.as_deref()).collect();
        assert_eq!(owners, vec![Some("web"), Some("api")]);
    }

    #[test]
    fn a_shared_host_is_planned_only_for_the_workload_serving_its_root() {
        let (planned, excluded) = split_domain_routes(&[
            route("example.com", "/", RouteTarget::Picked),
            route("example.com", "/api", other("api")),
        ]);
        assert_eq!(planned, vec!["example.com"]);
        assert_eq!(
            excluded,
            vec![ExcludedDomain::partly_of_workload(
                "example.com",
                "api",
                "/api"
            )]
        );

        let (planned, excluded) = split_domain_routes(&[
            route("example.com", "/api", RouteTarget::Picked),
            route("example.com", "/", other("web")),
        ]);
        assert!(planned.is_empty());
        assert_eq!(excluded.len(), 1);
        assert!(excluded[0].reason.contains("/api"));
        assert_eq!(excluded[0].belongs_to, None);

        // One project cannot serve both parts: adding the host to one of them
        // is not the way out.
        let mut plan = plan(vec![]);
        plan.leave_out_domains(excluded);
        let action = &plan.summary.manual_actions_required[0].description;
        assert!(action.contains("Keep the current path routing"), "{action}");
        assert!(!action.contains("add it to the project"), "{action}");
    }

    #[test]
    fn a_path_that_could_not_be_followed_keeps_its_reason_and_names_no_owner() {
        let unknown = || RouteTarget::Unknown("Services could not be listed".to_string());
        for path in ["/api", "/"] {
            let (planned, excluded) = split_domain_routes(&[
                route("example.com", "/", RouteTarget::Picked),
                route("example.com", path, unknown()),
            ]);
            assert_eq!(planned, vec!["example.com"], "{path}");
            assert_eq!(excluded.len(), 1, "{path}");
            assert_eq!(excluded[0].belongs_to, None);
            assert!(excluded[0].reason.contains(&format!("'{path}'")));
            assert!(excluded[0].reason.contains("Services could not be listed"));
            assert!(excluded[0].reason.contains("routes the whole host"));

            let mut plan = plan(vec![]);
            plan.leave_out_domains(excluded);
            let action = &plan.summary.manual_actions_required[0].description;
            assert!(action.contains("Check what serves that path"), "{action}");
            // The host itself is planned.
            assert!(!action.contains("NOT imported"), "{action}");
        }
    }

    #[test]
    fn the_same_route_served_by_two_workloads_is_not_reported_as_cut_off() {
        let (planned, excluded) = split_domain_routes(&[
            route("example.com", "/", RouteTarget::Picked),
            route("example.com", "/", other("web-2")),
        ]);
        assert_eq!(planned, vec!["example.com"]);
        assert!(excluded.is_empty());
    }

    #[test]
    fn a_plan_without_the_new_fields_still_deserializes() {
        let mut json = serde_json::to_value(plan(vec![])).unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("not_imported");
        object.remove("excluded_domains");
        object.remove("start_notice");
        let plan: ImportPlan = serde_json::from_value(json).unwrap();
        assert!(plan.not_imported.is_empty());
        assert!(plan.excluded_domains.is_empty());
        assert_eq!(plan.start_notice, None);
    }
}
