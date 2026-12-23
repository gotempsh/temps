// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Labels every instance carries (ADR-052 §5, ADR-055 §3), next to the
//! existing `sh.temps.*` labels. Logs, metrics, the metadata-egress rules
//! and the reconciler find containers by these.

use std::collections::{BTreeMap, HashMap};

use crate::{WorkloadKind, WorkloadRef};

/// `deployment | sandbox | service | function | job`.
pub const KIND: &str = "sh.temps.kind";
/// The `workloads.id` of the plane's object.
pub const WORKLOAD_ID: &str = "sh.temps.workload_id";
/// The workload revision the instance runs.
pub const REVISION: &str = "sh.temps.revision";
/// The id of the product object that owns the workload.
pub const OWNER_ID: &str = "sh.temps.owner_id";

/// The environment an instance belongs to: a deployment replica, a Compose
/// service, a scheduled run. Network policy subjects `deployment/N` name
/// environment N, not deployment N.
pub const ENVIRONMENT: &str = "sh.temps.environment";

/// The labels network policy reads a container's identity from.
///
/// Docker copies an image's labels to its containers unless the create
/// request sets the same key, so a container Temps creates without one of
/// these is identified by whatever its image says. [`pin_identity`] sets
/// the ones a creation path has no value for.
pub const IDENTITY: [&str; 3] = [KIND, OWNER_ID, ENVIRONMENT];

/// Sets every [`IDENTITY`] label missing from `labels` to the empty string,
/// which names nothing. Call it on the labels of every container Temps
/// creates from an image someone else chose.
pub fn pin_identity(labels: &mut HashMap<String, String>) {
    for key in IDENTITY {
        labels.entry(key.to_string()).or_default();
    }
}

/// `labels` with [`pin_identity`] applied, for a create request built in
/// place.
pub fn pinned(mut labels: HashMap<String, String>) -> HashMap<String, String> {
    pin_identity(&mut labels);
    labels
}

/// Labels only Temps sets: the `sh.temps.` namespace, without the
/// `sh.temps.image.` one an image build may carry.
pub fn is_reserved(key: &str) -> bool {
    key.starts_with("sh.temps.") && !key.starts_with("sh.temps.image.")
}

/// The workload network policy names an instance by: the environment in its
/// [`ENVIRONMENT`] label when it has one, whatever kind of workload runs it
/// (a replica, a scheduled run), else its owner. A sandbox is always its
/// owner. `None` for a replica without the label, which policy cannot name.
pub fn policy_subject(
    owner: WorkloadRef,
    labels: &BTreeMap<String, String>,
) -> Option<WorkloadRef> {
    if owner.kind == WorkloadKind::Sandbox {
        return Some(owner);
    }
    let environment = labels
        .get(ENVIRONMENT)
        .and_then(|id| id.parse::<i64>().ok())
        .map(|id| WorkloadRef::new(WorkloadKind::Deployment, id));
    match owner.kind {
        WorkloadKind::Deployment => environment,
        _ => environment.or(Some(owner)),
    }
}

/// The systemd slice the instances of `subject` run under, so their cgroup
/// names exactly one workload: `temps-sandbox-7.slice`, nested by systemd
/// as `temps.slice/temps-sandbox.slice/temps-sandbox-7.slice`.
pub fn workload_slice(subject: WorkloadRef) -> String {
    format!("temps-{}-{}.slice", subject.kind.as_str(), subject.id)
}

/// The plane's labels for one instance.
pub fn instance_labels(
    owner: WorkloadRef,
    workload_id: i64,
    revision: i64,
) -> BTreeMap<String, String> {
    BTreeMap::from([
        (KIND.to_string(), owner.kind.as_str().to_string()),
        (OWNER_ID.to_string(), owner.id.to_string()),
        (WORKLOAD_ID.to_string(), workload_id.to_string()),
        (REVISION.to_string(), revision.to_string()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replica_is_named_by_its_environment() {
        let replica = WorkloadRef::new(WorkloadKind::Deployment, 40);
        let labels = BTreeMap::from([(ENVIRONMENT.to_string(), "7".to_string())]);
        assert_eq!(
            policy_subject(replica, &labels),
            Some(WorkloadRef::new(WorkloadKind::Deployment, 7))
        );
        assert_eq!(policy_subject(replica, &BTreeMap::new()), None);
        let service = WorkloadRef::new(WorkloadKind::Service, 3);
        assert_eq!(policy_subject(service, &BTreeMap::new()), Some(service));
        let run = WorkloadRef::new(WorkloadKind::Job, 9);
        assert_eq!(
            policy_subject(run, &labels),
            Some(WorkloadRef::new(WorkloadKind::Deployment, 7)),
            "a scheduled run follows its environment's policy"
        );
        assert_eq!(policy_subject(run, &BTreeMap::new()), Some(run));
        assert_eq!(
            workload_slice(WorkloadRef::new(WorkloadKind::Sandbox, 7)),
            "temps-sandbox-7.slice"
        );
    }

    #[test]
    fn pinning_fills_only_what_is_missing() {
        let mut labels = HashMap::from([(KIND.to_string(), "service".to_string())]);
        pin_identity(&mut labels);
        assert_eq!(labels[KIND], "service");
        assert_eq!(labels[OWNER_ID], "");
        assert_eq!(labels[ENVIRONMENT], "");
        assert_eq!(labels.len(), IDENTITY.len());
    }

    #[test]
    fn only_the_image_namespace_is_open_to_images() {
        for key in IDENTITY {
            assert!(is_reserved(key), "{key}");
        }
        assert!(is_reserved("sh.temps.project_id"));
        assert!(!is_reserved("sh.temps.image.project_id"));
        assert!(!is_reserved("traefik.enable"));
    }

    #[test]
    fn instance_labels_name_kind_owner_workload_and_revision() {
        let labels = instance_labels(WorkloadRef::new(WorkloadKind::Job, 7), 31, 2);
        assert_eq!(labels[KIND], "job");
        assert_eq!(labels[OWNER_ID], "7");
        assert_eq!(labels[WORKLOAD_ID], "31");
        assert_eq!(labels[REVISION], "2");
    }
}
