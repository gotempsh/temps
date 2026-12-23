// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which workload each Ingress host routes to.
//!
//! Ingresses are namespace-wide, so a host is only a domain of the imported
//! workload when its backend Service selects that workload's pods. Anything
//! that cannot be followed to a workload is reported as such, never assumed.

use std::collections::{BTreeSet, HashMap};
use temps_import_types::{DomainRoute, RouteTarget};

use crate::model::{Ingress, IngressBackend, IngressSpec, Service};

/// Annotation that named the class before `spec.ingressClassName` existed.
const LEGACY_CLASS_ANNOTATION: &str = "kubernetes.io/ingress.class";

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
    let mut routes: Vec<ClassRoute> = Vec::new();
    // What an Ingress's default backend would serve of each host.
    let mut fallbacks: Vec<ClassRoute> = Vec::new();
    for ingress in ingresses {
        let Some(spec) = &ingress.spec else { continue };
        let class = class_name(ingress, spec);
        for rule in &spec.rules {
            let Some(host) = rule.host.as_deref().filter(|host| !host.is_empty()) else {
                continue;
            };
            let paths = rule
                .http
                .as_ref()
                .map(|http| http.paths.as_slice())
                .unwrap_or_default();
            for path in paths {
                routes.push(ClassRoute {
                    class,
                    route: DomainRoute::new(
                        host,
                        &route_path(path.path.as_deref(), path.path_type.as_deref()),
                        backend_target(Some(&path.backend), services, workloads),
                    ),
                });
            }
            // The default backend gets whatever no path matches; without paths
            // that is everything.
            if paths.is_empty() || spec.default_backend.is_some() {
                fallbacks.push(ClassRoute {
                    class,
                    route: DomainRoute::new(
                        host,
                        "/",
                        backend_target(spec.default_backend.as_ref(), services, workloads),
                    ),
                });
            }
        }
    }
    // A rule for `/` leaves nothing of its host to the fallback of any Ingress
    // the same controller serves.
    fallbacks.retain(|fallback| {
        !routes.iter().any(|root| {
            root.class == fallback.class
                && root.route.host == fallback.route.host
                && root.route.is_root()
        })
    });
    routes.extend(fallbacks);
    without_ambiguous_classes(routes)
}

/// A route and the class of the Ingress it comes from.
struct ClassRoute<'a> {
    class: Option<&'a str>,
    route: DomainRoute,
}

fn class_name<'a>(ingress: &'a Ingress, spec: &'a IngressSpec) -> Option<&'a str> {
    spec.ingress_class_name.as_deref().or_else(|| {
        ingress
            .metadata
            .annotations
            .get(LEGACY_CLASS_ANNOTATION)
            .map(String::as_str)
    })
}

/// Classes can be different controllers, each with its own address, so their
/// routes for one host are not one routing table: which of them the host's
/// public DNS reaches is not known here. A host that they route differently
/// becomes a single undetermined route; one whose routes are the same in every
/// class keeps them.
fn without_ambiguous_classes(routes: Vec<ClassRoute<'_>>) -> Vec<DomainRoute> {
    let mut by_host: HashMap<&str, Vec<&ClassRoute>> = HashMap::new();
    for route in &routes {
        by_host.entry(&route.route.host).or_default().push(route);
    }
    let mut ambiguous: HashMap<String, String> = HashMap::new();
    for (host, of_host) in by_host {
        let classes: BTreeSet<Option<&str>> = of_host.iter().map(|other| other.class).collect();
        let agree = of_host.iter().all(|expected| {
            classes.iter().all(|class| {
                of_host
                    .iter()
                    .any(|other| other.class == *class && other.route == expected.route)
            })
        });
        let picked = of_host
            .iter()
            .filter(|other| other.route.target == RouteTarget::Picked)
            .count();
        if !agree && picked > 0 && picked < of_host.len() {
            let names: BTreeSet<&str> = classes
                .into_iter()
                .map(|class| class.unwrap_or("the default class"))
                .collect();
            ambiguous.insert(
                host.to_string(),
                format!(
                    "Ingresses of several classes ({}) route it, and not all to this workload, so which one serves its traffic could not be determined",
                    names.into_iter().collect::<Vec<_>>().join(", ")
                ),
            );
        }
    }
    let mut resolved: Vec<DomainRoute> = Vec::new();
    for ClassRoute { route, .. } in routes {
        match ambiguous.get(&route.host) {
            // Classes that agree name each route once per class.
            None if resolved.contains(&route) => {}
            None => resolved.push(route),
            Some(_) if resolved.iter().any(|seen| seen.host == route.host) => {}
            Some(why) => resolved.push(DomainRoute::new(
                route.host,
                "/",
                RouteTarget::Unknown(why.clone()),
            )),
        }
    }
    resolved
}

/// The path prefix of a rule, `/` when it covers the whole host. The wildcard
/// spellings mean that only where the controller interprets the path; a
/// `Prefix` path is literal.
fn route_path(path: Option<&str>, path_type: Option<&str>) -> String {
    let path = path.unwrap_or("/");
    if path_type == Some("Exact") {
        return format!("{path} (exact)");
    }
    match path {
        "" | "/" => "/".to_string(),
        literal if path_type == Some("Prefix") => literal.to_string(),
        "/*" | "/.*" | "/(.*)" | "/?(.*)" | "/()(.*)" => "/".to_string(),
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
        let others: Vec<&str> = selected
            .iter()
            .filter(|workload| !workload.picked)
            .map(|workload| workload.name.as_str())
            .collect();
        if others.is_empty() {
            return RouteTarget::Picked;
        }
        return RouteTarget::Unknown(format!(
            "It routes to Service '{service_name}', which also selects {}, so they share its traffic",
            others.join(", ")
        ));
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
    fn a_wildcard_covers_the_host_only_where_the_controller_interprets_it() {
        let wildcard = |path_type: &str| {
            split(
                ingress(&[
                    ("example.com", "/.*", path_type, "shop-svc"),
                    ("example.com", "/", "Prefix", "admin-svc"),
                ]),
                Some(&services()),
            )
        };
        let (planned, excluded) = wildcard("Prefix");
        assert!(planned.is_empty());
        assert!(excluded[0].reason.contains("/.*"));

        let (planned, _) = wildcard("ImplementationSpecific");
        assert_eq!(planned, vec!["example.com"]);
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
    fn a_service_that_also_selects_a_sibling_does_not_decide_the_host() {
        let shared = vec![service("any-svc", serde_json::json!({ "tier": "any" }))];
        let (planned, excluded) = split(
            ingress(&[("shop.example.com", "/", "Prefix", "any-svc")]),
            Some(&shared),
        );
        assert!(planned.is_empty());
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].belongs_to, None);
        assert!(excluded[0].reason.contains("also selects admin"));
    }

    /// An Ingress for `host` with one path to `shop-svc` and a default backend.
    fn with_default_backend(host: &str, path: &str, default_backend: &str) -> Ingress {
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": "main" },
            "spec": {
                "defaultBackend": { "service": { "name": default_backend, "port": { "number": 80 } } },
                "rules": [{ "host": host, "http": { "paths": [{
                    "path": path,
                    "pathType": "Prefix",
                    "backend": { "service": { "name": "shop-svc", "port": { "number": 80 } } }
                }] } }]
            }
        }))
        .unwrap()
    }

    #[test]
    fn a_default_backend_owns_what_no_path_matches() {
        let (planned, excluded) = split(
            with_default_backend("example.com", "/api", "admin-svc"),
            Some(&services()),
        );
        assert!(planned.is_empty());
        assert!(excluded[0].reason.contains("/api"));

        let (planned, excluded) = split(
            with_default_backend("example.com", "/api", "shop-svc"),
            Some(&services()),
        );
        assert_eq!(planned, vec!["example.com"]);
        assert!(excluded.is_empty());
    }

    #[test]
    fn a_default_backend_gets_nothing_of_a_host_with_a_root_rule() {
        let (planned, excluded) = split(
            with_default_backend("example.com", "/", "admin-svc"),
            Some(&services()),
        );
        assert_eq!(planned, vec!["example.com"]);
        assert!(excluded.is_empty());

        // Also when the root rule is in another Ingress.
        let ingresses = [
            with_default_backend("example.com", "/api", "shop-svc"),
            ingress(&[("example.com", "/", "Prefix", "admin-svc")]),
        ];
        let routes = ingress_routes(&ingresses, Some(&services()), &workloads());
        assert!(split_domain_routes(&routes).0.is_empty());
    }

    /// Split the routes of several Ingresses.
    fn split_all(ingresses: &[Ingress]) -> (Vec<String>, Vec<temps_import_types::ExcludedDomain>) {
        split_domain_routes(&ingress_routes(ingresses, Some(&services()), &workloads()))
    }

    fn of_class(mut ingress: Ingress, class: &str) -> Ingress {
        if let Some(spec) = ingress.spec.as_mut() {
            spec.ingress_class_name = Some(class.to_string());
        }
        ingress
    }

    fn of_legacy_class(mut ingress: Ingress, class: &str) -> Ingress {
        ingress
            .metadata
            .annotations
            .insert(LEGACY_CLASS_ANNOTATION.to_string(), class.to_string());
        ingress
    }

    #[test]
    fn the_class_is_read_from_the_spec() {
        let ingress: Ingress = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "main" },
            "spec": { "ingressClassName": "public", "rules": [] }
        }))
        .unwrap();
        let spec = ingress.spec.as_ref().unwrap();
        assert_eq!(class_name(&ingress, spec), Some("public"));
    }

    #[test]
    fn a_host_that_classes_route_differently_is_not_planned() {
        let shop = || ingress(&[("example.com", "/", "Prefix", "shop-svc")]);
        let admin = || ingress(&[("example.com", "/", "Prefix", "admin-svc")]);
        for (ingresses, named) in [
            (
                [of_class(shop(), "internal"), of_class(admin(), "public")],
                "(internal, public)",
            ),
            (
                [
                    of_legacy_class(shop(), "internal"),
                    of_class(admin(), "public"),
                ],
                "(internal, public)",
            ),
            (
                [shop(), of_class(admin(), "public")],
                "(public, the default class)",
            ),
        ] {
            let (planned, excluded) = split_all(&ingresses);
            assert!(planned.is_empty(), "{named}");
            assert_eq!(excluded.len(), 1, "{named}");
            assert_eq!(excluded[0].belongs_to, None);
            assert!(excluded[0].reason.contains(named), "{}", excluded[0].reason);
        }
    }

    #[test]
    fn several_classes_are_no_problem_when_they_agree() {
        let shop = || ingress(&[("example.com", "/", "Prefix", "shop-svc")]);
        let (planned, excluded) =
            split_all(&[of_class(shop(), "internal"), of_class(shop(), "public")]);
        assert_eq!(planned, vec!["example.com"]);
        assert!(excluded.is_empty());

        // Only other workloads: each is still named.
        let admin = || ingress(&[("example.com", "/", "Prefix", "admin-svc")]);
        let (planned, excluded) =
            split_all(&[of_class(admin(), "internal"), of_class(admin(), "public")]);
        assert!(planned.is_empty());
        assert_eq!(excluded[0].belongs_to.as_deref(), Some("admin"));

        // One class spelled in both ways is one class.
        let (planned, excluded) = split_all(&[
            of_class(shop(), "public"),
            of_legacy_class(
                ingress(&[("example.com", "/admin", "Prefix", "admin-svc")]),
                "public",
            ),
        ]);
        assert_eq!(planned, vec!["example.com"]);
        assert_eq!(excluded[0].belongs_to.as_deref(), Some("admin"));
    }

    #[test]
    fn classes_with_the_same_routes_keep_them() {
        let both = || {
            ingress(&[
                ("example.com", "/", "Prefix", "shop-svc"),
                ("example.com", "/admin", "Prefix", "admin-svc"),
            ])
        };
        for ingresses in [
            vec![of_class(both(), "internal"), of_class(both(), "public")],
            vec![both(), of_class(both(), "public")],
        ] {
            let (planned, excluded) = split_all(&ingresses);
            assert_eq!(planned, vec!["example.com"]);
            assert_eq!(excluded.len(), 1, "{excluded:?}");
            assert_eq!(excluded[0].belongs_to.as_deref(), Some("admin"));
        }

        // The same owners on other paths are not the same routes.
        let swapped = ingress(&[
            ("example.com", "/", "Prefix", "admin-svc"),
            ("example.com", "/admin", "Prefix", "shop-svc"),
        ]);
        let (planned, excluded) =
            split_all(&[of_class(both(), "internal"), of_class(swapped, "public")]);
        assert!(planned.is_empty());
        assert_eq!(excluded.len(), 1, "{excluded:?}");
        assert!(excluded[0].reason.contains("(internal, public)"));
    }

    #[test]
    fn a_root_rule_of_another_class_does_not_cover_a_default_backend() {
        let root = ingress(&[("example.com", "/", "Prefix", "shop-svc")]);
        let fallback = with_default_backend("example.com", "/api", "admin-svc");
        let (planned, excluded) =
            split_all(&[of_class(root, "internal"), of_class(fallback, "public")]);
        assert!(planned.is_empty());
        assert!(excluded[0].reason.contains("(internal, public)"));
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
