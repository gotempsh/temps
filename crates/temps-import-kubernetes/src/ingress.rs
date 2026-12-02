// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which workload each Ingress host routes to.
//!
//! Ingresses are namespace-wide, so a host is only a domain of the imported
//! workload when its backend Service selects that workload's pods. Anything
//! that cannot be followed to a workload is reported as such, never assumed.

use std::collections::HashMap;
use temps_import_types::{DomainRoute, RouteTarget};

use crate::model::{Ingress, IngressBackend, Service};

/// A workload of the namespace, as a Service selector sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectableWorkload {
    pub name: String,
    /// Labels of its pod template (a Service selects pods, not Deployments)
    pub pod_labels: HashMap<String, String>,
    /// Whether this is the workload being imported
    pub picked: bool,
}

/// Follow every Ingress host to the workload it routes to. `services` is
/// `None` when the namespace's Services could not be listed.
pub(crate) fn ingress_routes(
    ingresses: &[Ingress],
    services: Option<&[Service]>,
    workloads: &[SelectableWorkload],
) -> Vec<DomainRoute> {
    let mut routes = Vec::new();
    for ingress in ingresses {
        let Some(spec) = &ingress.spec else { continue };
        for rule in &spec.rules {
            let Some(host) = rule.host.as_deref().filter(|host| !host.is_empty()) else {
                continue;
            };
            let paths = rule.http.as_ref().map(|http| http.paths.as_slice());
            match paths {
                Some(paths) if !paths.is_empty() => {
                    for path in paths {
                        routes.push(DomainRoute::new(
                            host,
                            &route_path(path.path.as_deref(), path.path_type.as_deref()),
                            backend_target(Some(&path.backend), services, workloads),
                        ));
                    }
                }
                // Without paths the rule sends everything to the default backend.
                _ => routes.push(DomainRoute::new(
                    host,
                    "/",
                    backend_target(spec.default_backend.as_ref(), services, workloads),
                )),
            }
        }
    }
    routes
}

/// The path prefix of a rule, `/` for the spellings controllers use for "all".
fn route_path(path: Option<&str>, path_type: Option<&str>) -> String {
    let path = path.unwrap_or("/");
    if path_type == Some("Exact") {
        return format!("{path} (exact)");
    }
    match path {
        "" | "/" | "/*" | "/.*" | "/(.*)" | "/?(.*)" | "/()(.*)" => "/".to_string(),
        other => other.to_string(),
    }
}

fn backend_target(
    backend: Option<&IngressBackend>,
    services: Option<&[Service]>,
    workloads: &[SelectableWorkload],
) -> RouteTarget {
    let Some(service_name) = backend
        .and_then(|backend| backend.service.as_ref())
        .map(|service| service.name.as_str())
    else {
        return RouteTarget::Unknown(
            "Its Ingress backend is not a Service, so the workload it routes to could not be determined"
                .to_string(),
        );
    };
    let Some(services) = services else {
        return RouteTarget::Unknown(format!(
            "It routes to Service '{service_name}', and the namespace's Services could not be listed to see which workload that is"
        ));
    };
    let Some(service) = services
        .iter()
        .find(|service| service.metadata.name == service_name)
    else {
        return RouteTarget::Unknown(format!(
            "It routes to Service '{service_name}', which does not exist in the namespace"
        ));
    };
    let selector = service
        .spec
        .as_ref()
        .map(|spec| &spec.selector)
        .filter(|selector| !selector.is_empty());
    let Some(selector) = selector else {
        return RouteTarget::Unknown(format!(
            "It routes to Service '{service_name}', which has no selector, so the workload behind it could not be determined"
        ));
    };
    let selected: Vec<&SelectableWorkload> = workloads
        .iter()
        .filter(|workload| {
            selector
                .iter()
                .all(|(key, value)| workload.pod_labels.get(key) == Some(value))
        })
        .collect();
    if selected.iter().any(|workload| workload.picked) {
        return RouteTarget::Picked;
    }
    if selected.is_empty() {
        return RouteTarget::Unknown(format!(
            "It routes to Service '{service_name}', which selects none of the namespace's Deployments, StatefulSets or CronJobs"
        ));
    }
    RouteTarget::Other(
        selected
            .iter()
            .map(|workload| workload.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_import_types::split_domain_routes;

    fn workload(name: &str, picked: bool) -> SelectableWorkload {
        SelectableWorkload {
            name: name.to_string(),
            pod_labels: HashMap::from([
                ("app".to_string(), name.to_string()),
                ("tier".to_string(), "any".to_string()),
            ]),
            picked,
        }
    }

    fn workloads() -> Vec<SelectableWorkload> {
        vec![workload("shop", true), workload("admin", false)]
    }

    fn service(name: &str, selector: serde_json::Value) -> Service {
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": name },
            "spec": { "selector": selector, "ports": [] }
        }))
        .unwrap()
    }

    fn services() -> Vec<Service> {
        vec![
            service("shop-svc", serde_json::json!({ "app": "shop" })),
            service("admin-svc", serde_json::json!({ "app": "admin" })),
            service("no-selector", serde_json::json!({})),
            service("orphan", serde_json::json!({ "app": "gone" })),
        ]
    }

    /// `(host, path, pathType, service)`; an empty service is a resource backend.
    fn ingress(rules: &[(&str, &str, &str, &str)]) -> Ingress {
        let rules: Vec<serde_json::Value> = rules
            .iter()
            .map(|(host, path, path_type, service)| {
                let backend = if service.is_empty() {
                    serde_json::json!({ "resource": { "kind": "StorageBucket", "name": "static" } })
                } else {
                    serde_json::json!({ "service": { "name": service, "port": { "number": 80 } } })
                };
                serde_json::json!({
                    "host": host,
                    "http": { "paths": [{ "path": path, "pathType": path_type, "backend": backend }] }
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": "main" },
            "spec": { "rules": rules }
        }))
        .unwrap()
    }

    fn split(
        ingress: Ingress,
        services: Option<&[Service]>,
    ) -> (Vec<String>, Vec<temps_import_types::ExcludedDomain>) {
        split_domain_routes(&ingress_routes(&[ingress], services, &workloads()))
    }

    #[test]
    fn plans_only_hosts_whose_service_selects_the_picked_workload() {
        let (planned, excluded) = split(
            ingress(&[
                ("shop.example.com", "/", "Prefix", "shop-svc"),
                ("admin.example.com", "/", "Prefix", "admin-svc"),
            ]),
            Some(&services()),
        );
        assert_eq!(planned, vec!["shop.example.com"]);
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].domain, "admin.example.com");
        assert_eq!(excluded[0].belongs_to.as_deref(), Some("admin"));
    }

    #[test]
    fn a_selector_must_match_every_pod_label() {
        let strict = vec![service(
            "shop-svc",
            serde_json::json!({ "app": "shop", "tier": "canary" }),
        )];
        let (planned, excluded) = split(
            ingress(&[("shop.example.com", "/", "Prefix", "shop-svc")]),
            Some(&strict),
        );
        assert!(planned.is_empty());
        assert!(excluded[0].reason.contains("selects none"));
    }

    #[test]
    fn hosts_that_cannot_be_attributed_are_left_out_with_the_reason() {
        for (service_name, expected) in [
            ("missing-svc", "does not exist in the namespace"),
            ("no-selector", "has no selector"),
            ("orphan", "selects none of the namespace's"),
            ("", "is not a Service"),
        ] {
            let (planned, excluded) = split(
                ingress(&[("shop.example.com", "/", "Prefix", service_name)]),
                Some(&services()),
            );
            assert!(planned.is_empty(), "{service_name}");
            assert_eq!(excluded.len(), 1, "{service_name}");
            assert_eq!(excluded[0].belongs_to, None);
            assert!(
                excluded[0].reason.contains(expected),
                "{service_name}: {}",
                excluded[0].reason
            );
        }
    }

    #[test]
    fn unlistable_services_leave_every_host_out_rather_than_guessing() {
        let (planned, excluded) = split(
            ingress(&[("shop.example.com", "/", "Prefix", "shop-svc")]),
            None,
        );
        assert!(planned.is_empty());
        assert!(excluded[0].reason.contains("could not be listed"));
        assert!(excluded[0].reason.contains("shop-svc"));
    }

    #[test]
    fn a_host_split_by_path_is_planned_only_when_the_root_is_the_picked_workloads() {
        let (planned, excluded) = split(
            ingress(&[
                ("example.com", "/", "Prefix", "shop-svc"),
                ("example.com", "/admin", "Prefix", "admin-svc"),
            ]),
            Some(&services()),
        );
        assert_eq!(planned, vec!["example.com"]);
        assert_eq!(excluded.len(), 1);
        assert!(excluded[0].reason.contains("'/admin'"));
        assert_eq!(excluded[0].belongs_to.as_deref(), Some("admin"));

        let (planned, excluded) = split(
            ingress(&[
                ("example.com", "/shop", "Prefix", "shop-svc"),
                ("example.com", "/", "Prefix", "admin-svc"),
            ]),
            Some(&services()),
        );
        assert!(planned.is_empty());
        assert!(excluded[0].reason.contains("/shop"));
    }

    #[test]
    fn an_exact_root_path_does_not_cover_the_host() {
        let (planned, _) = split(
            ingress(&[
                ("example.com", "/", "Exact", "shop-svc"),
                ("example.com", "/", "Prefix", "admin-svc"),
            ]),
            Some(&services()),
        );
        assert!(planned.is_empty());
    }

    #[test]
    fn a_rule_without_paths_follows_the_default_backend() {
        let ingress: Ingress = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "main" },
            "spec": {
                "defaultBackend": { "service": { "name": "shop-svc", "port": { "number": 80 } } },
                "rules": [{ "host": "shop.example.com" }]
            }
        }))
        .unwrap();
        let (planned, excluded) = split(ingress, Some(&services()));
        assert_eq!(planned, vec!["shop.example.com"]);
        assert!(excluded.is_empty());
    }
}
