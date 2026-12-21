// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether recreating the container of an engine the recreate guard does
//! not cover keeps its data.
//!
//! An edit that recreates a service's container (a new image or host port
//! for an engine without an upgrade) stops and removes the container, then
//! creates one on the volume the engine derives from the service's name.
//! The recreate guard checks first that the current container keeps its
//! data there, but only for the engines it knows. Garage's container was
//! replaced without that check: data on a bind mount, another volume or the
//! container's own layer was left behind or lost (#2555 review). An engine
//! outside the guard states its storage
//! ([`ExternalService::unguarded_storage`]), and the current container must
//! keep its data on exactly those volumes, at those paths, before anything
//! is saved or stopped.

use crate::externalsvc::recreate_guard::{
    ContainerSnapshot, ObservedMount, ReplacementStorage, StorageKind,
};
use crate::externalsvc::ExternalService;
use crate::services::*;
use temps_entities::external_services;

impl ExternalServiceManager {
    /// Refuse to recreate `instance`'s container for `operation` unless it
    /// keeps its data on the volume its replacement mounts, at the same
    /// path. Read-only; a no-op when there is no container yet.
    pub(super) async fn ensure_unguarded_recreate_keeps_data(
        &self,
        service: &external_services::Model,
        instance: &dyn ExternalService,
        storage: &ReplacementStorage,
        operation: &str,
    ) -> Result<(), ExternalServiceError> {
        let docker = self.require_docker()?;
        let container = instance.get_docker_container_name();
        let info = match docker
            .inspect_container(
                &container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
        {
            Ok(info) => info,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(()),
            Err(error) => {
                return Err(ExternalServiceError::DockerError {
                    id: service.id,
                    reason: format!(
                        "inspecting container '{container}' of service '{}' before {operation} \
                         failed, so it is not known to keep its data; nothing was changed: \
                         {error}",
                        service.name
                    ),
                })
            }
        };
        let snapshot = ContainerSnapshot::from_inspect(&container, &info);
        match storage_left_behind(&snapshot.mounts, storage) {
            None => Ok(()),
            Some(reason) => Err(ExternalServiceError::DataSafetyRefusal {
                service_id: service.id,
                name: service.name.clone(),
                reason: format!(
                    "{operation} replaces container '{container}', and {reason}; nothing was \
                     changed"
                ),
            }),
        }
    }
}

/// Why a container mounting `mounts` would leave data behind when
/// replaced by one with `storage`, or `None` when it keeps it all: its data
/// directory is on the planned volume, mounted at the planned path, with
/// nothing else mounted beneath it.
fn storage_left_behind(mounts: &[ObservedMount], storage: &ReplacementStorage) -> Option<String> {
    let data_dir = trimmed(&storage.data_dir);
    let covering = mounts
        .iter()
        .filter(|mount| within(data_dir, trimmed(&mount.destination)))
        .max_by_key(|mount| mount.destination.len());
    let Some(covering) = covering else {
        return Some(format!(
            "its data directory '{data_dir}' is on no mount: the data is in the container \
             itself and would be removed with it"
        ));
    };
    let carried = storage.mounts.iter().any(|planned| {
        covering.kind == StorageKind::NamedVolume
            && covering.source == planned.volume
            && trimmed(&covering.destination) == trimmed(&planned.target)
    });
    if !carried {
        let planned = storage
            .mounts
            .iter()
            .map(|planned| format!("volume '{}' at '{}'", planned.volume, planned.target))
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!(
            "its data directory '{data_dir}' is on {} mounted at '{}', while the replacement \
             would mount {planned}",
            describe(covering),
            covering.destination
        ));
    }
    if let Some(beneath) = mounts.iter().find(|mount| {
        let destination = trimmed(&mount.destination);
        destination != data_dir && within(destination, data_dir)
    }) {
        return Some(format!(
            "'{}' inside its data directory is on {}, which the replacement would not mount",
            beneath.destination,
            describe(beneath)
        ));
    }
    None
}

fn describe(mount: &ObservedMount) -> String {
    match &mount.kind {
        StorageKind::NamedVolume => format!("volume '{}'", mount.source),
        StorageKind::AnonymousVolume => format!(
            "anonymous volume '{}', which only this container uses",
            mount.source
        ),
        StorageKind::Bind => format!("host directory '{}'", mount.source),
        StorageKind::Tmpfs => "a tmpfs mount, held in memory".to_string(),
        StorageKind::Other(kind) => format!("a '{kind}' mount '{}'", mount.source),
    }
}

fn trimmed(path: &str) -> &str {
    match path.trim_end_matches('/') {
        "" => "/",
        path => path,
    }
}

/// Whether `path` is `ancestor` or inside it.
fn within(path: &str, ancestor: &str) -> bool {
    path == ancestor
        || ancestor == "/"
        || path
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::recreate_guard::PlannedMount;
    use crate::services::test_support::encrypted_service_model;
    use std::sync::Arc;

    fn garage() -> ReplacementStorage {
        ReplacementStorage {
            data_dir: "/var/lib/garage".to_string(),
            mounts: vec![PlannedMount {
                volume: "garage_media_data".to_string(),
                target: "/var/lib/garage".to_string(),
            }],
        }
    }

    fn mount(kind: StorageKind, source: &str, destination: &str) -> ObservedMount {
        ObservedMount {
            kind,
            source: source.to_string(),
            destination: destination.to_string(),
        }
    }

    #[test]
    fn only_the_planned_volume_at_the_planned_path_keeps_the_data() {
        let planned = mount(
            StorageKind::NamedVolume,
            "garage_media_data",
            "/var/lib/garage",
        );
        assert_eq!(
            storage_left_behind(std::slice::from_ref(&planned), &garage()),
            None
        );

        for (mounts, expected) in [
            (vec![], "is on no mount"),
            (
                vec![mount(StorageKind::Bind, "/srv/garage", "/var/lib/garage")],
                "host directory '/srv/garage'",
            ),
            (
                vec![mount(
                    StorageKind::NamedVolume,
                    "other_data",
                    "/var/lib/garage",
                )],
                "volume 'other_data'",
            ),
            (
                vec![mount(
                    StorageKind::NamedVolume,
                    "garage_media_data",
                    "/var/lib",
                )],
                "mounted at '/var/lib'",
            ),
            (
                vec![
                    planned.clone(),
                    mount(StorageKind::Bind, "/srv/blocks", "/var/lib/garage/data"),
                ],
                "'/var/lib/garage/data' inside its data directory",
            ),
        ] {
            let reason = storage_left_behind(&mounts, &garage())
                .unwrap_or_else(|| panic!("{mounts:?} keeps nothing behind"));
            assert!(reason.contains(expected), "{reason}");
        }
    }

    /// Review of #2555: a Garage image edit stopped and removed its
    /// container and created one on the derived volume, wherever its data
    /// was. A container whose data is on a host directory is refused before
    /// anything is changed; one on the derived volume goes on, and one that
    /// does not exist yet has nothing to keep.
    #[tokio::test]
    async fn a_garage_container_keeping_its_data_elsewhere_is_never_replaced() {
        let fake = temps_docker_capture::FakeDocker::start()
            .await
            .expect("start the fake Docker API");
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password("x")),
            Arc::new(fake.docker()),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        );
        let mut service = encrypted_service_model(7, serde_json::json!({ "backend": "garage" }));
        service.name = "media".to_string();
        service.service_type = "s3".to_string();
        let instance = crate::externalsvc::GarageService::new(
            "media".to_string(),
            Arc::new(fake.docker()),
            Arc::new(temps_core::EncryptionService::new_from_password("x")),
            crate::externalsvc::ServiceType::S3,
        );
        let container = instance.get_docker_container_name();
        let storage = instance
            .unguarded_storage(&crate::externalsvc::ServiceConfig {
                name: "media".to_string(),
                service_type: crate::externalsvc::ServiceType::S3,
                version: None,
                parameters: serde_json::json!({}),
            })
            .expect("Garage states its storage");

        // Nothing to keep before the container exists.
        manager
            .ensure_unguarded_recreate_keeps_data(
                &service,
                &instance,
                &storage,
                "changing its image",
            )
            .await
            .expect("no container yet");

        let respond = |kind: &str, source: &str| {
            fake.respond(
                temps_docker_capture::Method::GET,
                &format!("/containers/{container}/json"),
                200,
                serde_json::json!({
                    "Id": "garage-id",
                    "Name": format!("/{container}"),
                    "Config": { "Env": [], "Cmd": [] },
                    "State": { "Running": true },
                    "Mounts": [{
                        "Type": kind,
                        "Name": if kind == "volume" { source } else { "" },
                        "Source": source,
                        "Destination": "/var/lib/garage",
                    }],
                }),
            );
        };
        respond("bind", "/srv/garage");
        let error = manager
            .ensure_unguarded_recreate_keeps_data(
                &service,
                &instance,
                &storage,
                "changing its image",
            )
            .await
            .expect_err("data on a host directory would be left behind");
        assert!(
            matches!(
                error,
                ExternalServiceError::DataSafetyRefusal { service_id: 7, .. }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("/srv/garage"), "{error}");

        respond("volume", "garage_media_data");
        manager
            .ensure_unguarded_recreate_keeps_data(
                &service,
                &instance,
                &storage,
                "changing its image",
            )
            .await
            .expect("its data is on the volume its replacement mounts");
        assert!(
            fake.calls()
                .iter()
                .all(|call| call.to_string().starts_with("GET ")),
            "read-only: {:?}",
            fake.calls()
        );
    }
}
