// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which app containers this install created, and for which deployment.
//!
//! A replica's container carries the deployment, environment and project ids
//! as labels. They are local to one database, and several Temps installs can
//! share a Docker host, so they prove nothing on their own: another install's
//! deployment 42 looks the same. The instance label is what makes them
//! meaningful. It holds this install's owner ID, the one its images carry
//! ([`temps_docker_housekeeping::services::image_ownership`]).
//!
//! The name label guards against a copy: a container an operator runs from a
//! `docker commit` of a replica inherits every label, but has another name.

use std::collections::HashMap;
use std::path::Path;

use temps_deployer::ContainerInfo;
use tracing::warn;

/// The install that created the container (its owner ID).
pub const CONTAINER_INSTANCE_LABEL: &str = "sh.temps.container.instance";
/// The name the container was created with.
pub const CONTAINER_NAME_LABEL: &str = "sh.temps.container.name";

const MANAGED_LABEL: &str = "sh.temps.managed";
const PROJECT_LABEL: &str = "sh.temps.project_id";
const ENVIRONMENT_LABEL: &str = "sh.temps.environment";
const DEPLOYMENT_LABEL: &str = "sh.temps.deploy_id";

/// The labels that prove this install created the container `container_name`,
/// or none when its owner ID cannot be read or created: the replica then
/// starts as before, and the cleanup of abandoned containers leaves it alone.
pub(crate) async fn ownership_labels<C: sea_orm::ConnectionTrait>(
    db: &C,
    data_dir: &Path,
    container_name: &str,
) -> HashMap<String, String> {
    match temps_docker_housekeeping::services::image_ownership::ensure_image_owner_id(db, data_dir)
        .await
    {
        Ok(owner) => HashMap::from([
            (CONTAINER_INSTANCE_LABEL.to_string(), owner),
            (CONTAINER_NAME_LABEL.to_string(), container_name.to_string()),
        ]),
        Err(error) => {
            warn!(
                container_name,
                %error,
                "Could not read this install's ownership ID; starting the container without \
                 ownership labels, so it is not cleaned up if this deployment is interrupted"
            );
            HashMap::new()
        }
    }
}

/// The deployment a container's labels name, in the database of the install
/// that created it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LabelledDeployment {
    pub project_id: i32,
    pub environment_id: i32,
    pub deployment_id: i32,
}

/// What a container's labels say about who created it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerOwnership {
    /// This install created it, for this deployment.
    Ours(LabelledDeployment),
    /// A Temps replica without an instance label: started before the label
    /// existed, by this install or any other. Never removed.
    Unproven(LabelledDeployment),
    /// Not a replica of this install.
    NotOurs,
}

/// Who created `container`, for the install whose owner ID is `owner`.
pub(crate) fn container_ownership(container: &ContainerInfo, owner: &str) -> ContainerOwnership {
    let label = |key: &str| container.labels.get(key).map(String::as_str);
    let id = |key: &str| {
        label(key)
            .and_then(|value| value.parse::<i32>().ok())
            .filter(|id| *id > 0)
    };
    if label(MANAGED_LABEL) != Some("true") {
        return ContainerOwnership::NotOurs;
    }
    let (Some(project_id), Some(environment_id), Some(deployment_id)) = (
        id(PROJECT_LABEL),
        id(ENVIRONMENT_LABEL),
        id(DEPLOYMENT_LABEL),
    ) else {
        return ContainerOwnership::NotOurs;
    };
    let deployment = LabelledDeployment {
        project_id,
        environment_id,
        deployment_id,
    };
    match label(CONTAINER_INSTANCE_LABEL) {
        None => ContainerOwnership::Unproven(deployment),
        Some(instance)
            if !owner.is_empty()
                && instance == owner
                && label(CONTAINER_NAME_LABEL) == Some(container.container_name.as_str()) =>
        {
            ContainerOwnership::Ours(deployment)
        }
        Some(_) => ContainerOwnership::NotOurs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "database-a.directory-a";

    fn container(name: &str, labels: &[(&str, &str)]) -> ContainerInfo {
        ContainerInfo {
            container_id: "id".to_string(),
            container_name: name.to_string(),
            labels: labels
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    const REPLICA: [(&str, &str); 4] = [
        (MANAGED_LABEL, "true"),
        (PROJECT_LABEL, "1"),
        (ENVIRONMENT_LABEL, "2"),
        (DEPLOYMENT_LABEL, "3"),
    ];
    const DEPLOYMENT: LabelledDeployment = LabelledDeployment {
        project_id: 1,
        environment_id: 2,
        deployment_id: 3,
    };

    fn replica(name: &str, extra: &[(&str, &str)]) -> ContainerInfo {
        container(name, &[&REPLICA[..], extra].concat())
    }

    #[test]
    fn only_this_installs_label_with_the_original_name_is_ours() {
        let ours = [
            (CONTAINER_INSTANCE_LABEL, OWNER),
            (CONTAINER_NAME_LABEL, "shop-1"),
        ];
        assert_eq!(
            container_ownership(&replica("shop-1", &ours), OWNER),
            ContainerOwnership::Ours(DEPLOYMENT)
        );
        // A copy run from a `docker commit` of it, or a renamed one.
        assert_eq!(
            container_ownership(&replica("shop-1-debug", &ours), OWNER),
            ContainerOwnership::NotOurs
        );
    }

    #[test]
    fn another_installs_container_with_the_same_ids_and_name_is_not_ours() {
        for instance in ["database-b.directory-b", "database-a.directory-b", ""] {
            let theirs = [
                (CONTAINER_INSTANCE_LABEL, instance),
                (CONTAINER_NAME_LABEL, "shop-1"),
            ];
            assert_eq!(
                container_ownership(&replica("shop-1", &theirs), OWNER),
                ContainerOwnership::NotOurs,
                "{instance}"
            );
            // Nor does an empty owner ID match an empty label.
            assert_eq!(
                container_ownership(&replica("shop-1", &theirs), ""),
                ContainerOwnership::NotOurs
            );
        }
    }

    #[test]
    fn a_container_without_proof_is_never_ours() {
        assert_eq!(
            container_ownership(&replica("shop-1", &[]), OWNER),
            ContainerOwnership::Unproven(DEPLOYMENT)
        );
        // Started by hand with a similar name.
        assert_eq!(
            container_ownership(&container("shop-1", &[]), OWNER),
            ContainerOwnership::NotOurs
        );
        // The instance label alone names no deployment.
        assert_eq!(
            container_ownership(
                &container(
                    "shop-1",
                    &[
                        (MANAGED_LABEL, "true"),
                        (CONTAINER_INSTANCE_LABEL, OWNER),
                        (CONTAINER_NAME_LABEL, "shop-1"),
                    ]
                ),
                OWNER
            ),
            ContainerOwnership::NotOurs
        );
    }
}
