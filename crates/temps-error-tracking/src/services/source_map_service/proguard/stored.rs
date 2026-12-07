// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The mappings a project has stored: listed for the console and deleted
//! one at a time. Listing never reads the mapping text.

use sea_orm::{ConnectionTrait, DbBackend, DbErr, Statement};

use super::super::SourceMapService;

/// Why stored mappings could not be listed or deleted.
#[derive(Debug, thiserror::Error)]
pub enum ProguardMappingError {
    #[error("ProGuard mapping {mapping_id} of project {project_id} not found")]
    NotFound { project_id: i32, mapping_id: i64 },
    #[error("database error {operation} ProGuard mappings of project {project_id}: {source}")]
    Database {
        project_id: i32,
        operation: &'static str,
        #[source]
        source: DbErr,
    },
}

/// A stored mapping, without its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMapping {
    pub id: i64,
    pub uuid: uuid::Uuid,
    /// The file name the uploader sent; may be empty.
    pub name: String,
    pub size_bytes: i64,
    /// SHA-1 of the uploaded file.
    pub checksum: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A page of a project's mappings, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMappingPage {
    pub mappings: Vec<StoredMapping>,
    pub page: u64,
    pub page_size: u64,
    pub total: u64,
}

fn stored(row: &sea_orm::QueryResult) -> Result<StoredMapping, DbErr> {
    Ok(StoredMapping {
        id: row.try_get("", "id")?,
        uuid: row.try_get("", "uuid")?,
        name: row.try_get("", "name")?,
        size_bytes: row.try_get("", "size_bytes")?,
        checksum: row.try_get("", "checksum")?,
        created_at: row.try_get("", "created_at")?,
    })
}

impl SourceMapService {
    /// The project's mappings, newest first: one page, `page` from 1 and
    /// `page_size` clamped to 1..=100; with `uuid`, only that mapping.
    pub async fn list_proguard_mappings(
        &self,
        project_id: i32,
        uuid: Option<uuid::Uuid>,
        page: u64,
        page_size: u64,
    ) -> Result<StoredMappingPage, ProguardMappingError> {
        let page = page.max(1);
        let page_size = page_size.clamp(1, 100);
        let database = |source| ProguardMappingError::Database {
            project_id,
            operation: "listing",
            source,
        };
        let total: i64 = self
            .db
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT COUNT(*) AS total FROM proguard_mappings \
                 WHERE project_id = $1 AND ($2::uuid IS NULL OR uuid = $2)",
                [project_id.into(), uuid.into()],
            ))
            .await
            .map_err(database)?
            .map(|row| row.try_get("", "total"))
            .transpose()
            .map_err(database)?
            .unwrap_or(0);
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT id, uuid, name, size_bytes, checksum, created_at FROM proguard_mappings \
                 WHERE project_id = $1 AND ($2::uuid IS NULL OR uuid = $2) \
                 ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4",
                [
                    project_id.into(),
                    uuid.into(),
                    (page_size as i64).into(),
                    ((page - 1).saturating_mul(page_size) as i64).into(),
                ],
            ))
            .await
            .map_err(database)?;
        Ok(StoredMappingPage {
            mappings: rows
                .iter()
                .map(stored)
                .collect::<Result<_, _>>()
                .map_err(database)?,
            page,
            page_size,
            total: total.max(0) as u64,
        })
    }

    /// Delete one of the project's mappings and drop it from the cache, so
    /// the next crash of that build is marked as missing its mapping again.
    /// Returns what was deleted.
    pub async fn delete_proguard_mapping(
        &self,
        project_id: i32,
        mapping_id: i64,
    ) -> Result<StoredMapping, ProguardMappingError> {
        let database = |source| ProguardMappingError::Database {
            project_id,
            operation: "deleting",
            source,
        };
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "DELETE FROM proguard_mappings WHERE id = $1 AND project_id = $2 \
                 RETURNING id, uuid, name, size_bytes, checksum, created_at",
                [mapping_id.into(), project_id.into()],
            ))
            .await
            .map_err(database)?
            .ok_or(ProguardMappingError::NotFound {
                project_id,
                mapping_id,
            })?;
        let deleted = stored(&row).map_err(database)?;
        self.proguard
            .mappings
            .invalidate(&(project_id, deleted.uuid))
            .await;
        tracing::info!(
            project_id,
            mapping_id,
            uuid = %deleted.uuid,
            "Deleted a ProGuard mapping"
        );
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::super::mapping::tests::MAPPING;
    use super::*;
    use std::sync::Arc;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    #[tokio::test]
    async fn mappings_are_listed_newest_first_filtered_by_uuid_and_deleted_once() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping ProGuard mapping list test: {error}");
                return;
            }
            Err(error) => panic!("ProGuard mapping list test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let project = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let other = crate::services::group_workflow::tests::create_project(db.as_ref()).await;
        let maps = Arc::new(SourceMapService::new(db.clone()));
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        for (uuid, name) in [(first, "app-1.txt"), (second, "app-2.txt")] {
            maps.store_proguard_mapping(project, Some(uuid), name, MAPPING.as_bytes().to_vec())
                .await
                .expect("stored")
                .expect("a mapping");
        }
        maps.store_proguard_mapping(other, Some(first), "other.txt", MAPPING.as_bytes().to_vec())
            .await
            .expect("stored")
            .expect("a mapping");

        let page = maps
            .list_proguard_mappings(project, None, 1, 20)
            .await
            .expect("list");
        assert_eq!(page.total, 2, "only the project's own");
        let uuids: Vec<_> = page.mappings.iter().map(|m| m.uuid).collect();
        assert_eq!(uuids, [second, first], "newest first");
        assert_eq!(page.mappings[0].name, "app-2.txt");
        assert_eq!(page.mappings[0].size_bytes, MAPPING.len() as i64);
        assert_eq!(page.mappings[0].checksum.len(), 40);

        let one = maps
            .list_proguard_mappings(project, Some(first), 1, 20)
            .await
            .expect("by uuid");
        assert_eq!((one.total, one.mappings[0].uuid), (1, first));
        let capped = maps
            .list_proguard_mappings(project, None, 0, 1000)
            .await
            .expect("capped");
        assert_eq!((capped.page, capped.page_size), (1, 100));

        assert!(
            maps.proguard_mapping(project, first).await.is_some(),
            "loaded before the delete"
        );
        let deleted = maps
            .delete_proguard_mapping(project, one.mappings[0].id)
            .await
            .expect("deleted");
        assert_eq!(deleted.uuid, first);
        assert!(
            maps.proguard_mapping(project, first).await.is_none(),
            "a deleted mapping no longer deobfuscates"
        );
        let missing = maps
            .delete_proguard_mapping(project, one.mappings[0].id)
            .await
            .expect_err("already gone");
        assert!(
            matches!(
                missing,
                ProguardMappingError::NotFound { project_id, mapping_id }
                    if project_id == project && mapping_id == one.mappings[0].id
            ),
            "{missing:?}"
        );
        assert!(missing
            .to_string()
            .contains(&one.mappings[0].id.to_string()));
        let others = maps
            .list_proguard_mappings(other, None, 1, 20)
            .await
            .expect("other project");
        let cross = maps
            .delete_proguard_mapping(project, others.mappings[0].id)
            .await
            .expect_err("another project's mapping");
        assert!(matches!(cross, ProguardMappingError::NotFound { .. }));
    }
}
