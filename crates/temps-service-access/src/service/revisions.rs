// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reads of the consolidated access model (ADR-131): service and bundle
//! revisions, consumers, and vault membership as rows. A recorded revision
//! never changes, so what a session or grant approved is read from it rather
//! than from the copies older rows carry.
use super::*;
use sea_orm::{DatabaseBackend, FromQueryResult, Statement};
use std::collections::{BTreeSet, HashMap};
use temps_entities::{access_bundle_revisions as bundle_revisions, access_consumers as consumers};

/// One bundle revision: what a session from it approves.
pub(crate) struct BundleRevision {
    pub row: bundle_revisions::Model,
    pub services: BTreeSet<String>,
}

#[derive(FromQueryResult)]
struct RevisionPolicy {
    service_id: String,
    revision: i32,
    policy: serde_json::Value,
}

#[derive(FromQueryResult)]
struct RevisionName {
    bundle_id: String,
    revision: i32,
    name: String,
}

impl ServiceAccessService {
    /// The consumer row of a sandbox. Every sandbox has one, created with it.
    pub(crate) async fn sandbox_consumer<C: ConnectionTrait>(
        db: &C,
        sandbox_id: i32,
        project_id: impl Into<Option<i32>>,
    ) -> Result<String, AccessError> {
        let project_id = project_id.into();
        consumers::Entity::find()
            .filter(consumers::Column::SandboxId.eq(sandbox_id))
            .one(db)
            .await
            .map_err(|e| AccessError::database("read sandbox access consumer", project_id, e))?
            .map(|row| row.id)
            .ok_or(AccessError::ConsumerMissing { sandbox_id })
    }

    /// `known` when the caller already read it, otherwise the sandbox's row.
    pub(crate) async fn known_consumer<C: ConnectionTrait>(
        db: &C,
        known: Option<String>,
        sandbox_id: i32,
        project_id: Option<i32>,
    ) -> Result<String, AccessError> {
        match known {
            Some(consumer) => Ok(consumer),
            None => Self::sandbox_consumer(db, sandbox_id, project_id).await,
        }
    }

    /// The name, lifetime and services a bundle had at one version.
    pub(crate) async fn bundle_revision<C: ConnectionTrait>(
        db: &C,
        bundle_id: &str,
        revision: i32,
        project_id: Option<i32>,
    ) -> Result<BundleRevision, AccessError> {
        let row = bundle_revisions::Entity::find_by_id((bundle_id.to_owned(), revision))
            .one(db)
            .await
            .map_err(|e| AccessError::database("read bundle revision", project_id, e))?
            .ok_or_else(|| AccessError::RevisionMissing {
                kind: "bundle",
                id: bundle_id.into(),
                revision,
            })?;
        let services = temps_entities::access_bundle_revision_services::Entity::find()
            .filter(temps_entities::access_bundle_revision_services::Column::BundleId.eq(bundle_id))
            .filter(temps_entities::access_bundle_revision_services::Column::Revision.eq(revision))
            .all(db)
            .await
            .map_err(|e| AccessError::database("read bundle revision services", project_id, e))?
            .into_iter()
            .map(|row| row.service_id)
            .collect();
        Ok(BundleRevision { row, services })
    }

    /// The policy each grant enforces, from the service revision it
    /// references. One query for any number of grants.
    pub(crate) async fn grant_policies<C: ConnectionTrait>(
        db: &C,
        grants: &[&grants::Model],
        project_id: impl Into<Option<i32>>,
    ) -> Result<HashMap<(String, i32), serde_json::Value>, AccessError> {
        let project_id = project_id.into();
        if grants.is_empty() {
            return Ok(HashMap::new());
        }
        let (ids, revisions): (Vec<String>, Vec<i32>) = grants
            .iter()
            .map(|g| (g.service_id.clone(), g.service_version))
            .unzip();
        let policies = RevisionPolicy::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT r.service_id, r.revision, r.policy FROM access_service_revisions r \
             JOIN unnest($1::text[], $2::int[]) AS wanted(service_id, revision) \
               ON wanted.service_id = r.service_id AND wanted.revision = r.revision",
            [ids.into(), revisions.into()],
        ))
        .all(db)
        .await
        .map_err(|e| AccessError::database("read grant service revisions", project_id, e))?
        .into_iter()
        .map(|row| ((row.service_id, row.revision), row.policy))
        .collect::<HashMap<_, _>>();
        if let Some(missing) = grants
            .iter()
            .find(|g| !policies.contains_key(&(g.service_id.clone(), g.service_version)))
        {
            return Err(AccessError::RevisionMissing {
                kind: "service",
                id: missing.service_id.clone(),
                revision: missing.service_version,
            });
        }
        Ok(policies)
    }

    /// The name each session's bundle had at the approved version. One query
    /// for a page of sessions; a missing revision keeps the session's copy.
    pub(crate) async fn approved_bundle_names<C: ConnectionTrait>(
        db: &C,
        sessions: &[temps_entities::access_sessions::Model],
        project_id: Option<i32>,
    ) -> Result<HashMap<(String, i32), String>, AccessError> {
        if sessions.is_empty() {
            return Ok(HashMap::new());
        }
        let (ids, revisions): (Vec<String>, Vec<i32>) = sessions
            .iter()
            .map(|s| (s.bundle_id.clone(), s.bundle_version))
            .unzip();
        Ok(
            RevisionName::find_by_statement(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT DISTINCT r.bundle_id, r.revision, r.name FROM access_bundle_revisions r \
             JOIN unnest($1::text[], $2::int[]) AS wanted(bundle_id, revision) \
               ON wanted.bundle_id = r.bundle_id AND wanted.revision = r.revision",
                [ids.into(), revisions.into()],
            ))
            .all(db)
            .await
            .map_err(|e| AccessError::database("read approved bundle revisions", project_id, e))?
            .into_iter()
            .map(|row| ((row.bundle_id, row.revision), row.name))
            .collect(),
        )
    }
}
