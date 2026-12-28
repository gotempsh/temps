// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a new container of a PostgreSQL service would see the data the
//! current one holds, and what to tell the operator when it would not.
//!
//! A worker's PostgreSQL containers used to mount the service's volume
//! without setting `PGDATA`, so images whose own default is elsewhere kept
//! the database in the container's filesystem or on an anonymous volume.
//! Such a container must not be removed or recreated. This is decided from
//! the container's data directory and mounts, never from its image's name,
//! and anything that could not be read is reported as not checked.
//!
//! The texts name no value read from the container (its data directory, a
//! volume, a host path): they are stored with failed backups and logged.

use temps_service_protocol::{ContainerMount, ContainerStorage};

use crate::externalsvc::recreate_guard::{is_anonymous_volume_name, path_within};

/// A built-in image to name as an example: Temps puts the data directory of
/// those on the service's volume, on a worker too.
const BUILT_IN_IMAGE: &str = "gotempsh/postgres-walg:18-bookworm";

/// Where a container's data is, seen from the volume a new container mounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DataLocation {
    /// On no mount: in the container's own filesystem.
    ContainerLayer,
    /// On a volume Docker made for this container only.
    AnonymousVolume,
    /// On a volume or host directory a new container does not mount.
    OtherStorage,
    /// The data directory is on the right volume, but something else is
    /// mounted inside it.
    PartlyElsewhere,
    /// Temps' own check refused the replacement for another reason: the new
    /// container would look for the data in another place.
    OtherPlace,
}

/// Whether the data survives replacing the container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CarryOver {
    Kept,
    NotKept(DataLocation),
    /// It could not be checked; why. Treated as not kept.
    Unchecked(String),
}

/// The mounts a new container is expected to have.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ExpectedStorage<'a> {
    /// The volume Temps creates for the service, by name.
    ServiceVolume(&'a str),
    /// An imported container's own: a named volume or a host directory the
    /// operator mounts again.
    OperatorMounts,
}

impl ExpectedStorage<'_> {
    fn is_met_by(&self, mount: &ContainerMount) -> bool {
        match self {
            Self::ServiceVolume(expected) => {
                mount.kind == "volume" && mount.volume.as_deref() == Some(*expected)
            }
            Self::OperatorMounts => match mount.kind.as_str() {
                "volume" => mount
                    .volume
                    .as_deref()
                    .is_some_and(|name| !is_anonymous_volume_name(name)),
                "bind" => true,
                _ => false,
            },
        }
    }
}

/// Decide from a container's data directory and mounts. `storage` is `None`
/// when they were not reported; `unreported` says why. Pure.
pub(crate) fn carry_over(
    storage: Option<&ContainerStorage>,
    expected: ExpectedStorage<'_>,
    unreported: impl FnOnce() -> String,
) -> CarryOver {
    let Some(storage) = storage else {
        return CarryOver::Unchecked(unreported());
    };
    let Some(data_dir) = storage.data_dir.as_deref() else {
        return CarryOver::Unchecked(
            "the container sets no PGDATA, so its settings do not say where its data is"
                .to_string(),
        );
    };
    // The longest mount holding the data directory is the one it is on.
    let Some(holding) = storage
        .mounts
        .iter()
        .filter(|mount| path_within(data_dir, &mount.destination).is_some())
        .max_by_key(|mount| mount.destination.trim_end_matches('/').len())
    else {
        return CarryOver::NotKept(DataLocation::ContainerLayer);
    };
    if !expected.is_met_by(holding) {
        return match (holding.kind.as_str(), holding.volume.as_deref()) {
            ("volume", Some(name)) if is_anonymous_volume_name(name) => {
                CarryOver::NotKept(DataLocation::AnonymousVolume)
            }
            ("volume" | "bind", _) => CarryOver::NotKept(DataLocation::OtherStorage),
            _ => CarryOver::Unchecked(
                "its data directory is on a kind of mount Temps does not know".to_string(),
            ),
        };
    }
    let split = storage.mounts.iter().any(|mount| {
        path_within(&mount.destination, data_dir).is_some_and(|inside| !inside.is_empty())
            && !(matches!(expected, ExpectedStorage::OperatorMounts) && expected.is_met_by(mount))
    });
    if split {
        CarryOver::NotKept(DataLocation::PartlyElsewhere)
    } else {
        CarryOver::Kept
    }
}

impl DataLocation {
    /// Why removing or recreating the container loses the data, as a clause.
    fn loss(self) -> &'static str {
        match self {
            Self::ContainerLayer => {
                "its data is not on the service's volume but in the container's own filesystem, \
                 so removing or recreating the container loses the data"
            }
            Self::AnonymousVolume => {
                "its data is not on the service's volume but on an anonymous volume that Docker \
                 made for this container only and a new container does not use, so removing or \
                 recreating the container loses the data"
            }
            Self::OtherStorage => {
                "its data is not on the service's volume but on other storage, which a new \
                 container does not mount, so removing or recreating the container loses the data"
            }
            Self::PartlyElsewhere => {
                "part of its data is not on the service's volume, so removing or recreating the \
                 container loses the data"
            }
            Self::OtherPlace => {
                "a new container would not find its data where this one keeps it, so removing or \
                 recreating the container by hand loses the data"
            }
        }
    }
}

/// The container the advice is about, and where its commands run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdvisedContainer<'a> {
    pub name: &'a str,
    /// "node worker-2" or "the control plane".
    pub host: &'a str,
    pub on_worker: bool,
}

impl AdvisedContainer<'_> {
    /// The advice for a container whose data a new one would not see: leave
    /// it, and move the data to a new service.
    pub(crate) fn leave_and_move(&self, location: DataLocation) -> String {
        format!(
            "Do not remove or recreate this container: {}. A restart does not lose the data, but \
             does not add the resolver either. {}",
            location.loss(),
            self.move_to_new_service()
        )
    }

    /// The advice when it could not be checked where the data is (`why`):
    /// treat it as not kept, and how to check. `volume` describes what the
    /// data must be on.
    pub(crate) fn check_first(&self, why: &str, volume: &str) -> String {
        format!(
            "Do not remove or recreate this container yet: it could not be checked whether its \
             data is on {volume} ({why}), and if it is not, removing or recreating the container \
             loses the data. {}",
            self.how_to_check(volume)
        )
    }

    fn how_to_check(&self, volume: &str) -> String {
        let Self { name, host, .. } = self;
        format!(
            "To check, run on {host}: `docker exec {name} printenv PGDATA` and `docker inspect \
             --format '{{{{range .Mounts}}}}{{{{.Type}}}} {{{{.Name}}}} \
             {{{{.Destination}}}}{{{{println}}}}{{{{end}}}}' {name}`. Of the mounts whose path \
             contains that directory, the one with the longest path must be {volume}. Only then \
             may you recreate the container, with that mount at the same path and the same \
             PGDATA. If it is not, or you are not sure, leave the container as it is. {}",
            self.move_to_new_service()
        )
    }

    /// How to move the data, with PostgreSQL's own tools. On a worker,
    /// Temps' backups cannot do it: none can be restored into a new service
    /// there, and the containers this is about cannot be backed up either
    /// (a WAL-G backup first recreates the container to turn archiving on,
    /// which the recreate guard refuses; a dump needs an image with WAL-G).
    fn move_to_new_service(&self) -> String {
        let Self {
            name,
            host,
            on_worker,
        } = self;
        let instead_of_backups = if *on_worker {
            " (Temps cannot restore the backup of a service on a worker node into a new service)"
        } else {
            ""
        };
        format!(
            "Move the data to a new service with PostgreSQL's own tools{instead_of_backups}. 1) \
             Dump it now, on {host}: `docker exec {name} sh -c 'pg_dumpall --no-role-passwords \
             -U \"${{POSTGRES_USER:-postgres}}\"' > dump.sql`. 2) Create a new PostgreSQL service \
             on {host}, with one of Temps' built-in images that has the extensions you use (such \
             as {BUILT_IN_IMAGE}): another image can keep its data outside the volume again. Load \
             the dump into its container: `docker exec -i postgres-NEW_NAME sh -c 'psql -U \
             \"${{POSTGRES_USER:-postgres}}\" -d postgres' < dump.sql`. 3) Check the data in the \
             new service. 4) Move the apps to it. What they write after the dump is not in it: \
             stop them first, and dump again into an empty new service if they wrote since. If a \
             deployment says that the database already exists under a different owner, turn off \
             PostgreSQL login in the settings of the project and of its environment, and deploy \
             again. \
             5) Only then remove the old service"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::externalsvc::postgres::ALLOWED_POSTGRES_DOCKER_IMAGES;

    /// Only a built-in image gets its data directory on the volume, so the
    /// advice must not lead to a service with the same problem.
    #[test]
    fn the_image_the_advice_names_is_a_built_in_one() {
        assert!(ALLOWED_POSTGRES_DOCKER_IMAGES.contains(&BUILT_IN_IMAGE));
        let advice = AdvisedContainer {
            name: "postgres-orders-db",
            host: "node worker-b",
            on_worker: true,
        }
        .leave_and_move(DataLocation::ContainerLayer);
        assert!(advice.contains(BUILT_IN_IMAGE), "{advice}");
        assert!(
            advice.contains("another image can keep its data outside the volume again"),
            "{advice}"
        );
        // A project or environment with its own login does not take over a
        // loaded database.
        assert!(
            advice.contains(
                "turn off PostgreSQL login in the settings of the project and of its environment"
            ),
            "{advice}"
        );
    }

    const VOLUME: &str = "postgres-orders-db_data";
    const ANONYMOUS: &str = "b6ce574e279c9e98f9caa8c2579e8137d1e89071426e4a900cf26b360a641b2c";

    fn mount(kind: &str, volume: Option<&str>, destination: &str) -> ContainerMount {
        ContainerMount {
            kind: kind.to_string(),
            volume: volume.map(str::to_string),
            destination: destination.to_string(),
        }
    }

    fn storage(data_dir: &str, mounts: Vec<ContainerMount>) -> ContainerStorage {
        ContainerStorage {
            data_dir: Some(data_dir.to_string()),
            mounts,
        }
    }

    fn service_volume() -> ContainerMount {
        mount("volume", Some(VOLUME), "/var/lib/postgresql")
    }

    fn on_a_worker(storage: &ContainerStorage) -> CarryOver {
        carry_over(
            Some(storage),
            ExpectedStorage::ServiceVolume(VOLUME),
            || unreachable!("the storage was reported"),
        )
    }

    /// `timescale/timescaledb-ha` and `gotempsh/timescaledb-walg`.
    #[test]
    fn data_in_the_containers_own_layer_is_not_kept() {
        let timescale = storage("/home/postgres/pgdata/data", vec![service_volume()]);
        assert_eq!(
            on_a_worker(&timescale),
            CarryOver::NotKept(DataLocation::ContainerLayer)
        );
    }

    /// PostgreSQL and pgvector 15 to 17, and `postgres:17-alpine`, which is
    /// not on the built-in list: the image's name never decides.
    #[test]
    fn data_on_an_anonymous_volume_below_the_service_volume_is_not_kept() {
        let mut mounts = vec![
            service_volume(),
            mount("volume", Some(ANONYMOUS), "/var/lib/postgresql/data"),
        ];
        for _ in 0..2 {
            assert_eq!(
                on_a_worker(&storage("/var/lib/postgresql/data", mounts.clone())),
                CarryOver::NotKept(DataLocation::AnonymousVolume)
            );
            // Docker lists mounts in no particular order.
            mounts.reverse();
        }
    }

    /// PostgreSQL and pgvector 18, and every worker container created with
    /// PGDATA set on the volume.
    #[test]
    fn data_on_the_services_own_volume_is_kept() {
        for data_dir in [
            "/var/lib/postgresql/18/docker",
            "/var/lib/postgresql/17/docker/",
            "/var/lib/postgresql",
        ] {
            assert_eq!(
                on_a_worker(&storage(data_dir, vec![service_volume()])),
                CarryOver::Kept,
                "{data_dir}"
            );
        }
        // PostgreSQL 17 with PGDATA set still has its image's anonymous
        // volume, which holds nothing.
        assert_eq!(
            on_a_worker(&storage(
                "/var/lib/postgresql/17/docker",
                vec![
                    service_volume(),
                    mount("volume", Some(ANONYMOUS), "/var/lib/postgresql/data"),
                ]
            )),
            CarryOver::Kept
        );
    }

    #[test]
    fn data_on_another_volume_or_a_host_directory_is_not_kept() {
        for other in [
            mount("volume", Some("shared"), "/var/lib/postgresql/data"),
            mount("bind", None, "/var/lib/postgresql/data"),
        ] {
            assert_eq!(
                on_a_worker(&storage(
                    "/var/lib/postgresql/data",
                    vec![service_volume(), other]
                )),
                CarryOver::NotKept(DataLocation::OtherStorage)
            );
        }
        // The service's own volume, mounted where the data is not.
        assert_eq!(
            on_a_worker(&storage(
                "/var/lib/postgresql/data",
                vec![mount("volume", Some(VOLUME), "/backup")]
            )),
            CarryOver::NotKept(DataLocation::ContainerLayer)
        );
        // A path that only starts with the same letters.
        assert_eq!(
            on_a_worker(&storage("/var/lib/postgresql-data", vec![service_volume()])),
            CarryOver::NotKept(DataLocation::ContainerLayer)
        );
    }

    #[test]
    fn a_container_without_mounts_is_not_kept() {
        assert_eq!(
            on_a_worker(&storage("/var/lib/postgresql/data", Vec::new())),
            CarryOver::NotKept(DataLocation::ContainerLayer)
        );
    }

    #[test]
    fn storage_mounted_inside_the_data_directory_is_not_kept() {
        assert_eq!(
            on_a_worker(&storage(
                "/var/lib/postgresql/18/docker",
                vec![
                    service_volume(),
                    mount(
                        "volume",
                        Some("wal"),
                        "/var/lib/postgresql/18/docker/pg_wal"
                    ),
                ]
            )),
            CarryOver::NotKept(DataLocation::PartlyElsewhere)
        );
    }

    #[test]
    fn what_was_not_reported_is_unchecked() {
        let unreported = carry_over(None, ExpectedStorage::ServiceVolume(VOLUME), || {
            "the agent is too old".to_string()
        });
        assert_eq!(
            unreported,
            CarryOver::Unchecked("the agent is too old".to_string())
        );
        let no_pgdata = ContainerStorage {
            data_dir: None,
            mounts: vec![service_volume()],
        };
        assert!(matches!(on_a_worker(&no_pgdata), CarryOver::Unchecked(_)));
        let memory = storage("/data", vec![mount("tmpfs", None, "/data")]);
        assert!(matches!(on_a_worker(&memory), CarryOver::Unchecked(_)));
    }

    #[test]
    fn an_imported_container_keeps_its_operators_volume_or_directory() {
        let imported = |storage: &ContainerStorage| {
            carry_over(Some(storage), ExpectedStorage::OperatorMounts, String::new)
        };
        for kept in [
            mount("volume", Some("my-data"), "/var/lib/postgresql/data"),
            mount("bind", None, "/var/lib/postgresql/data"),
        ] {
            let storage = storage("/var/lib/postgresql/data", vec![kept]);
            assert_eq!(imported(&storage), CarryOver::Kept, "{storage:?}");
        }
        assert_eq!(
            imported(&storage(
                "/var/lib/postgresql/data",
                vec![mount("volume", Some(ANONYMOUS), "/var/lib/postgresql/data")]
            )),
            CarryOver::NotKept(DataLocation::AnonymousVolume)
        );
        assert_eq!(
            imported(&storage("/var/lib/postgresql/data", Vec::new())),
            CarryOver::NotKept(DataLocation::ContainerLayer)
        );
    }
}
