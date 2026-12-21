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
    /// Whether the foundation copy (ADR-131 phase 1) is complete, cached once
    /// it is ([`crate::foundation_copy`]). Until then a missing consumer,
    /// revision or membership row means "not copied yet".
    pub(crate) async fn foundation_copied<C: ConnectionTrait>(
        &self,
        db: &C,
        project_id: Option<i32>,
    ) -> Result<bool, AccessError> {
        self.foundation_copy.complete(db).await.map_err(|e| {
            AccessError::database("read access data model copy progress", project_id, e)
        })
    }

    /// The consumer row of a sandbox. Every sandbox has one, created with it
    /// or, for one from before the upgrade, by the foundation copy.
    pub(crate) async fn sandbox_consumer<C: ConnectionTrait>(
        &self,
        db: &C,
        sandbox_id: i32,
        project_id: impl Into<Option<i32>>,
    ) -> Result<String, AccessError> {
        let project_id = project_id.into();
        // Read before the row: a copy that completes after it would make a
        // row this lookup missed look absent for good.
        let copied = self.foundation_copied(db, project_id).await?;
        let row = consumers::Entity::find()
            .filter(consumers::Column::SandboxId.eq(sandbox_id))
            .one(db)
            .await
            .map_err(|e| AccessError::database("read sandbox access consumer", project_id, e))?;
        if let Some(row) = row {
            return Ok(row.id);
        }
        // Until the copy reaches the sandbox, its ID is the one the copy will
        // write; nothing enforces the reference before the copy completes.
        if !copied {
            return Ok(format!("consumer_sandbox_{sandbox_id}"));
        }
        Err(AccessError::ConsumerMissing { sandbox_id })
    }

    /// `known` when the caller already read it, otherwise the sandbox's row.
    pub(crate) async fn known_consumer<C: ConnectionTrait>(
        &self,
        db: &C,
        known: Option<String>,
        sandbox_id: i32,
        project_id: Option<i32>,
    ) -> Result<String, AccessError> {
        match known {
            Some(consumer) => Ok(consumer),
            None => self.sandbox_consumer(db, sandbox_id, project_id).await,
        }
    }

    /// The name, lifetime and services a bundle had at one version.
    pub(crate) async fn bundle_revision<C: ConnectionTrait>(
        &self,
        db: &C,
        bundle_id: &str,
        revision: i32,
        project_id: Option<i32>,
    ) -> Result<BundleRevision, AccessError> {
        // Read before the revision, as in `sandbox_consumer`.
        let copied = self.foundation_copied(db, project_id).await?;
        let recorded = bundle_revisions::Entity::find_by_id((bundle_id.to_owned(), revision))
            .one(db)
            .await
            .map_err(|e| AccessError::database("read bundle revision", project_id, e))?;
        let Some(row) = recorded else {
            return self
                .uncopied_bundle_revision(db, bundle_id, revision, project_id, copied)
                .await;
        };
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

    /// A bundle revision the foundation copy has not reached yet: the live
    /// bundle, when it is still at that version (what the copy records as
    /// its current revision). Any other missing revision is an error.
    async fn uncopied_bundle_revision<C: ConnectionTrait>(
        &self,
        db: &C,
        bundle_id: &str,
        revision: i32,
        project_id: Option<i32>,
        copied: bool,
    ) -> Result<BundleRevision, AccessError> {
        let missing = || AccessError::RevisionMissing {
            kind: "bundle",
            id: bundle_id.into(),
            revision,
        };
        if copied {
            return Err(missing());
        }
        let bundle = temps_entities::access_bundles::Entity::find_by_id(bundle_id.to_owned())
            .one(db)
            .await
            .map_err(|e| AccessError::database("read bundle for its revision", project_id, e))?
            .filter(|bundle| bundle.version == revision)
            .ok_or_else(missing)?;
        Ok(BundleRevision {
            services: bundle.service_ids.iter().cloned().collect(),
            row: bundle_revisions::Model {
                bundle_id: bundle.id,
                revision,
                vault_id: bundle.vault_id,
                name: bundle.name,
                ttl_seconds: Some(bundle.ttl_seconds),
                recovered: false,
                services_known: true,
                recorded_at: bundle.updated_at,
            },
        })
    }

    /// The policy each grant enforces, by grant ID, from the service
    /// revision it references. One query for any number of grants. Until the
    /// foundation copy is complete, a grant whose revision is not copied yet
    /// enforces the live service's policy when the service is still at its
    /// version (what the copy records), and otherwise its own policy snapshot
    /// (what the copy rebuilds an older revision from); one such grant never
    /// fails the others. Once the copy is complete, a missing revision is a
    /// broken invariant and an error.
    pub(crate) async fn grant_policies<C: ConnectionTrait>(
        &self,
        db: &C,
        grants: &[&grants::Model],
        project_id: impl Into<Option<i32>>,
    ) -> Result<HashMap<String, serde_json::Value>, AccessError> {
        let project_id = project_id.into();
        if grants.is_empty() {
            return Ok(HashMap::new());
        }
        // Read before the revisions, as in `sandbox_consumer`.
        let copied = self.foundation_copied(db, project_id).await?;
        let (ids, revisions): (Vec<String>, Vec<i32>) = grants
            .iter()
            .map(|g| (g.service_id.clone(), g.service_version))
            .unzip();
        let recorded = RevisionPolicy::find_by_statement(Statement::from_sql_and_values(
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
        let uncopied: Vec<&&grants::Model> = grants
            .iter()
            .filter(|g| !recorded.contains_key(&(g.service_id.clone(), g.service_version)))
            .collect();
        let mut live = HashMap::new();
        if let Some(missing) = uncopied.first() {
            if copied {
                return Err(AccessError::RevisionMissing {
                    kind: "service",
                    id: missing.service_id.clone(),
                    revision: missing.service_version,
                });
            }
            live = services::Entity::find()
                .filter(
                    services::Column::Id.is_in(
                        uncopied
                            .iter()
                            .map(|g| g.service_id.clone())
                            .collect::<Vec<_>>(),
                    ),
                )
                .all(db)
                .await
                .map_err(|e| {
                    AccessError::database("read services for their revisions", project_id, e)
                })?
                .into_iter()
                .map(|service| ((service.id, service.version), service.policy))
                .collect();
        }
        Ok(grants
            .iter()
            .map(|g| {
                let key = (g.service_id.clone(), g.service_version);
                let policy = recorded
                    .get(&key)
                    .or_else(|| live.get(&key))
                    .cloned()
                    .unwrap_or_else(|| g.policy_snapshot.clone());
                (g.id.clone(), policy)
            })
            .collect())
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

#[cfg(test)]
mod tests {
    use super::*;
    use temps_migrations::MigratorTrait;

    /// Written before the access data model upgrade: a sandbox, a service at
    /// version 2 and a bundle at version 1.
    const PRE_UPGRADE: &str = r#"
INSERT INTO users(id,name,email) VALUES(9961,'Fixture','access-revisions-fixture@example.com');
INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
 VALUES(9961,'Fixture','repo','owner','/','main','nodejs','access-revisions-fixture',now(),now());
INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend)
 VALUES(9961,'sbx_revisions','One',9961,9961,'running','docker');
INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled,version)
 VALUES('svc_revisions',9961,'Revisions','{"v":2}',600,true,2);
INSERT INTO access_vaults(id,name,service_ids) VALUES('vault_revisions','Revisions',ARRAY['svc_revisions']);
INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds,version)
 VALUES('bundle_revisions','vault_revisions','Revisions',ARRAY['svc_revisions'],600,1);
"#;

    fn grant(version: i32) -> grants::Model {
        grants::Model {
            id: format!("grant_revisions_{version}"),
            project_id: Some(9961),
            service_id: "svc_revisions".into(),
            sandbox_id: Some(9961),
            service_version: version,
            policy_snapshot: serde_json::json!({ "v": version }),
            created_by: None,
            version: 1,
            created_at: Utc::now(),
            expires_at: Utc::now(),
            revoked_at: None,
            assignment_id: None,
            access_consumer_id: None,
        }
    }

    /// The copy's progress is read before the rows it qualifies. Read after,
    /// a copy completing between the two would turn a row the lookup missed
    /// only because it was not copied yet into a broken invariant.
    #[tokio::test]
    async fn the_copy_progress_is_read_before_the_rows_it_qualifies() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use std::collections::BTreeMap;
        let complete = || {
            vec![BTreeMap::from([(
                "pending".to_string(),
                sea_orm::Value::from(false),
            )])]
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([complete()])
                .append_query_results([Vec::<consumers::Model>::new()])
                .into_connection(),
        );
        let service = ServiceAccessService::new(
            db.clone(),
            crate::service::tests::encryption(),
            Arc::new(crate::broker::UnavailableTokenlessBroker),
        );
        assert!(matches!(
            service.sandbox_consumer(db.as_ref(), 9961, 9961).await,
            Err(AccessError::ConsumerMissing { sandbox_id: 9961 })
        ));
        // The cache now answers without a query; the order is fixed by the
        // first, uncached read.
        drop(service);
        let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
        let progress = log
            .find("access_foundation_backfill")
            .expect("progress read");
        let row = log.find("access_consumers").expect("consumer read");
        assert!(progress < row, "{log}");

        for lookup in ["bundle", "grants"] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([complete()])
                    .append_query_results([Vec::<bundle_revisions::Model>::new()])
                    .into_connection(),
            );
            let service = ServiceAccessService::new(
                db.clone(),
                crate::service::tests::encryption(),
                Arc::new(crate::broker::UnavailableTokenlessBroker),
            );
            let outcome = if lookup == "bundle" {
                service
                    .bundle_revision(db.as_ref(), "bundle_revisions", 1, Some(9961))
                    .await
                    .map(|_| ())
            } else {
                let grant = grant(2);
                service
                    .grant_policies(db.as_ref(), &[&grant], 9961)
                    .await
                    .map(|_| ())
            };
            assert!(
                matches!(outcome, Err(AccessError::RevisionMissing { .. })),
                "{lookup}: {outcome:?}"
            );
            drop(service);
            let log = format!("{:?}", Arc::try_unwrap(db).unwrap().into_transaction_log());
            let progress = log
                .find("access_foundation_backfill")
                .expect("progress read");
            let row = log.find("revisions").expect("revision read");
            assert!(progress < row, "{lookup}: {log}");
        }
    }

    /// Until the foundation copy reaches a record from before the upgrade,
    /// the readers use the consumer ID the copy will write, the live service
    /// or bundle at its current version, and an older grant's own snapshot,
    /// so a page mixing copied and uncopied grants reads; once the copy is
    /// complete a missing row is an error again.
    #[tokio::test]
    async fn reads_before_the_foundation_copy_use_the_legacy_rows() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access reads before the copy: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db_arc = test.connection_arc();
        // Back to before the foundation and phase 2 migrations, the newest two.
        temps_migrations::Migrator::down(db_arc.as_ref(), Some(2))
            .await
            .unwrap();
        db_arc.execute_unprepared(PRE_UPGRADE).await.unwrap();
        temps_migrations::Migrator::up(db_arc.as_ref(), None)
            .await
            .unwrap();
        // A service created after the upgrade has its revision recorded.
        db_arc
            .execute_unprepared(
                r#"INSERT INTO access_services(id,project_id,name,policy,max_ttl_seconds,enabled,version)
                   VALUES('svc_recorded',9961,'Recorded','{"recorded":1}',600,true,1)"#,
            )
            .await
            .unwrap();
        let service = ServiceAccessService::new(
            db_arc.clone(),
            super::super::tests::encryption(),
            Arc::new(crate::broker::UnavailableTokenlessBroker),
        );
        let db = db_arc.as_ref();
        assert!(!service.foundation_copied(db, None).await.unwrap());

        assert_eq!(
            service.sandbox_consumer(db, 9961, None).await.unwrap(),
            "consumer_sandbox_9961"
        );
        let revision = service
            .bundle_revision(db, "bundle_revisions", 1, None)
            .await
            .unwrap();
        assert_eq!(
            (revision.row.name.as_str(), revision.row.ttl_seconds),
            ("Revisions", Some(600))
        );
        assert_eq!(
            revision.services,
            BTreeSet::from(["svc_revisions".to_string()])
        );
        assert!(matches!(
            service
                .bundle_revision(db, "bundle_revisions", 3, None)
                .await,
            Err(AccessError::RevisionMissing { revision: 3, .. })
        ));

        // One page: a grant whose revision is recorded, one at the uncopied
        // service's current version, and one at an older version.
        let mut recorded = grant(1);
        recorded.id = "grant_recorded".into();
        recorded.service_id = "svc_recorded".into();
        let current = grant(2);
        let older = grant(1);
        let policies = service
            .grant_policies(db, &[&recorded, &current, &older], None)
            .await
            .unwrap();
        assert_eq!(
            policies["grant_recorded"],
            serde_json::json!({ "recorded": 1 })
        );
        assert_eq!(policies["grant_revisions_2"], serde_json::json!({ "v": 2 }));
        assert_eq!(policies["grant_revisions_1"], serde_json::json!({ "v": 1 }));

        // Once the copy is complete the rows are read, and a missing one is
        // a broken invariant again.
        assert!(
            temps_migrations::backfill_access_foundation(db)
                .await
                .unwrap()
                .complete
        );
        assert!(service.foundation_copied(db, None).await.unwrap());
        assert_eq!(
            service.sandbox_consumer(db, 9961, None).await.unwrap(),
            "consumer_sandbox_9961"
        );
        assert!(service
            .bundle_revision(db, "bundle_revisions", 1, None)
            .await
            .is_ok());
        assert!(matches!(
            service.sandbox_consumer(db, 9962, None).await,
            Err(AccessError::ConsumerMissing { sandbox_id: 9962 })
        ));
        let unrecorded = grant(7);
        assert!(matches!(
            service
                .grant_policies(db, &[&current, &unrecorded], None)
                .await,
            Err(AccessError::RevisionMissing { revision: 7, .. })
        ));
        test.cleanup().await;
    }
}
