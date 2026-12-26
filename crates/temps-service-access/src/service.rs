// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

pub(crate) mod assignments;
mod audit_scope;
use audit_scope::capture_service_audit_scope;
pub(crate) use audit_scope::service_audit_scope_key;
mod catalog;
mod credential_links;
pub use catalog::{ServiceCatalog, ServiceCatalogEntry, ServiceCatalogQuery};
mod consent;
mod links;
mod revisions;
pub(crate) mod sessions;
mod status;
mod vaults;
pub use consent::{AuthorizedGrant, FreshConsent, HostObservation};

use crate::{
    broker::{AccessCapability, ServiceAccessBroker},
    error::AccessError,
    types::*,
};
use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
    TransactionTrait,
};
use std::sync::Arc;
use temps_core::EncryptionService;
use temps_entities::{access_grants as grants, access_services as services, projects, sandboxes};

pub struct ServiceAccessService {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    broker: Arc<dyn ServiceAccessBroker>,
    foundation_copy: crate::foundation_copy::FoundationCopy,
}
impl ServiceAccessService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        broker: Arc<dyn ServiceAccessBroker>,
    ) -> Self {
        Self {
            db,
            encryption,
            broker,
            foundation_copy: Default::default(),
        }
    }
    /// For tests on a mock database: the foundation copy is complete, so no
    /// query reads its progress.
    #[cfg(test)]
    pub(crate) fn assume_foundation_copied(self) -> Self {
        Self {
            foundation_copy: crate::foundation_copy::FoundationCopy::completed(),
            ..self
        }
    }
    pub fn capability(&self) -> AccessCapability {
        self.broker.capability()
    }

    async fn project<C: ConnectionTrait>(
        &self,
        db: &C,
        project_id: impl Into<Option<i32>>,
    ) -> Result<(), AccessError> {
        let project_id = project_id.into();
        let Some(project_id) = project_id else {
            return Ok(());
        };
        if projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .select_only()
            .column(projects::Column::Id)
            .into_tuple::<i32>()
            .one(db)
            .await
            .map_err(|e| AccessError::database("find project", project_id, e))?
            .is_none()
        {
            return Err(not_found("project", project_id.to_string(), project_id));
        }
        Ok(())
    }

    pub async fn get_service(
        &self,
        project_id: impl Into<Option<i32>>,
        service_id: &str,
    ) -> Result<AccessServiceResponse, AccessError> {
        let project_id = project_id.into();
        self.project(self.db.as_ref(), project_id).await?;
        let visible =
            project_visible_service(self.foundation_copied(self.db.as_ref(), project_id).await?);
        let model = services::Entity::find_by_id(service_id)
            .filter(services::Column::RetiredAt.is_null())
            .apply_if(project_id, |q, id| {
                q.filter(services::Column::ProjectId.eq(id)).filter(
                    sea_orm::sea_query::Expr::cust_with_values(visible.clone(), [id]),
                )
            })
            .one(self.db.as_ref())
            .await
            .map_err(|e| AccessError::database("read service", project_id, e))?
            .ok_or_else(|| not_found("service", service_id.into(), project_id))?;
        service_response(model)
    }

    pub async fn list_services(
        &self,
        project_id: impl Into<Option<i32>>,
        query: AccessPageQuery,
    ) -> Result<AccessServiceList, AccessError> {
        let project_id = project_id.into();
        self.project(self.db.as_ref(), project_id).await?;
        let visible =
            project_visible_service(self.foundation_copied(self.db.as_ref(), project_id).await?);
        let (page, page_size) = query.normalized();
        let pages = services::Entity::find()
            .filter(services::Column::RetiredAt.is_null())
            .apply_if(project_id, |q, id| {
                q.filter(services::Column::ProjectId.eq(id)).filter(
                    sea_orm::sea_query::Expr::cust_with_values(visible.clone(), [id]),
                )
            })
            .order_by_desc(services::Column::CreatedAt)
            .order_by_desc(services::Column::Id)
            .paginate(self.db.as_ref(), page_size);
        let total = pages
            .num_items()
            .await
            .map_err(|e| AccessError::database("count services", project_id, e))?;
        let items = pages
            .fetch_page(page - 1)
            .await
            .map_err(|e| AccessError::database("list services", project_id, e))?
            .into_iter()
            .map(service_response)
            .collect::<Result<_, _>>()?;
        Ok(AccessServiceList {
            items,
            total,
            page,
            page_size,
        })
    }

    pub async fn save_service(
        &self,
        project_id: impl Into<Option<i32>>,
        id: Option<String>,
        mut request: SaveAccessService,
    ) -> Result<AccessServiceResponse, AccessError> {
        let project_id = project_id.into();
        validate_service(&mut request)?;
        if id.is_some() && request.vault_id.is_some() {
            return Err(invalid("vault_id", "only accepted when creating a service"));
        }
        if id.is_some() != request.expected_version.is_some() {
            return Err(invalid(
                "expected_version",
                "required for updates and forbidden for creation",
            ));
        }
        // Never log the request or the encryption error's source.
        let encrypted = request
            .credential
            .as_ref()
            .map(|value| {
                self.encryption
                    .encrypt_string_in("access_services.credential_encrypted", value.expose())
                    .map_err(|source| AccessError::Encryption { project_id, source })
            })
            .transpose()?;
        let tx = self
            .db
            .begin()
            .await
            .map_err(|e| AccessError::database("begin service save", project_id, e))?;
        let validate_links = request.policy.github_repository.is_some();
        // Serialize membership changes through the same lock so the audit scope
        // describes this write even if another manager moves the service.
        self.lock_vault_management(&tx).await?;
        self.project(&tx, project_id).await?;
        if let Some(source) = &request.policy.github_repository {
            let source_project = project_id.ok_or_else(|| {
                invalid(
                    "github_repository",
                    "a GitHub credential source project is required",
                )
            })?;
            crate::github::validate_binding(&tx, source_project, source).await?;
        }
        let vault = if let Some(vault_id) = &request.vault_id {
            let vault = self.vault(&tx, None, vault_id, true).await?;
            if vault.service_ids.len() >= 100 || vault.version == i32::MAX {
                return Err(invalid(
                    "vault_id",
                    "this vault cannot accept another service",
                ));
            }
            Some(vault)
        } else {
            None
        };
        let now = Utc::now();
        let updating = id.is_some();
        let mut model = if let Some(id) = id {
            let current = services::Entity::find_by_id(&id)
                .filter(services::Column::RetiredAt.is_null())
                .apply_if(project_id, |q, id| {
                    q.filter(services::Column::ProjectId.eq(id))
                })
                .lock_exclusive()
                .one(&tx)
                .await
                .map_err(|e| AccessError::database("lock service", project_id, e))?
                .ok_or_else(|| not_found("service", id.clone(), project_id))?;
            let version = request.expected_version.unwrap_or_default();
            if current.version != version || current.version == i32::MAX {
                return Err(AccessError::Conflict { id, version });
            }
            if current.credential_encrypted.is_some()
                && encrypted.is_none()
                && !request.clear_credential
                && request.policy.github_repository.is_none()
            {
                let previous: SandboxAccessPolicy = serde_json::from_value(current.policy.clone())
                    .map_err(|source| AccessError::StoredPolicy {
                        id: current.id.clone(),
                        project_id,
                        source,
                    })?;
                let (previous, _) = crate::tokenless::compile_policy(&previous)?;
                if previous.origin != request.policy.origin {
                    return Err(invalid("credential", "changing the HTTPS origin requires a replacement credential or explicit credential clearing"));
                }
                // The stored secret was entered for one format (a token, or a
                // username:password pair); a different format needs a new one.
                let format = |policy: &SandboxAccessPolicy| {
                    policy
                        .delivery
                        .as_ref()
                        .map(|delivery| delivery.format.clone())
                        .unwrap_or_default()
                };
                if format(&previous) != format(&request.policy) {
                    return Err(invalid("credential", "changing the credential format requires a replacement credential or explicit credential clearing"));
                }
            }
            let mut model = current.into_active_model();
            model.version = Set(version + 1);
            model
        } else {
            services::ActiveModel {
                id: Set(format!("svc_{}", uuid::Uuid::new_v4().simple())),
                project_id: Set(project_id),
                created_at: Set(now),
                version: Set(1),
                credential_encrypted: Set(None),
                ..Default::default()
            }
        };
        if request.policy.github_repository.is_some() {
            model.credential_encrypted = Set(None);
        }
        model.name = Set(request.name);
        model.policy = Set(serde_json::to_value(&request.policy).map_err(|source| {
            AccessError::StoredPolicy {
                id: "new policy".into(),
                project_id,
                source,
            }
        })?);
        model.max_ttl_seconds = Set(request.max_ttl_seconds);
        model.enabled = Set(request.enabled);
        model.updated_at = Set(now);
        if let Some(encrypted) = encrypted {
            model.credential_encrypted = Set(Some(encrypted));
        } else if request.clear_credential {
            model.credential_encrypted = Set(None);
        }
        let saved = if updating {
            model.update(&tx).await
        } else {
            model.insert(&tx).await
        }
        .map_err(|e| AccessError::database("save service", project_id, e))?;
        let result = service_response(saved)?;
        if let Some(vault) = vault {
            let version = vault.version;
            let mut ids = vault.service_ids.clone();
            ids.push(result.id.clone());
            let mut model = vault.into_active_model();
            model.service_ids = Set(ids);
            model.version = Set(version + 1);
            model.updated_at = Set(now);
            model
                .update(&tx)
                .await
                .map_err(|e| AccessError::database("attach service to vault", project_id, e))?;
        }
        if validate_links {
            self.validate_linked_sources(&tx, None, Some(&result.id))
                .await?;
        }
        let copied = self.foundation_copied(&tx, project_id).await?;
        capture_service_audit_scope(&tx, &result.id, result.version, copied).await?;
        tx.commit()
            .await
            .map_err(|e| AccessError::database("commit service save", project_id, e))?;
        Ok(result)
    }

    async fn sandbox<C: ConnectionTrait>(
        &self,
        db: &C,
        project_id: impl Into<Option<i32>>,
        sandbox_id: &str,
        user_id: i32,
        admin: bool,
    ) -> Result<sandboxes::Model, AccessError> {
        let project_id = project_id.into();
        let mut query = sandboxes::Entity::find()
            .filter(sandboxes::Column::PublicId.eq(sandbox_id))
            .apply_if(project_id, |q, id| {
                q.filter(sandboxes::Column::ProjectId.eq(id))
            });
        if !admin {
            query = query.filter(sandboxes::Column::UserId.eq(user_id));
        }
        query
            .one(db)
            .await
            .map_err(|e| AccessError::database("find sandbox", project_id, e))?
            .ok_or_else(|| not_found("sandbox", sandbox_id.into(), project_id))
    }

    pub async fn list_grants(
        &self,
        project_id: i32,
        sandbox_id: &str,
        user_id: i32,
        admin: bool,
        query: AccessPageQuery,
    ) -> Result<ServiceGrantList, AccessError> {
        let sandbox = self
            .sandbox(self.db.as_ref(), project_id, sandbox_id, user_id, admin)
            .await?;
        let (page, page_size) = query.normalized();
        let pages = grants::Entity::find()
            .filter(grants::Column::ProjectId.eq(project_id))
            .filter(grants::Column::SandboxId.eq(sandbox.id))
            .order_by_desc(grants::Column::CreatedAt)
            .order_by_desc(grants::Column::Id)
            .find_also_related(services::Entity)
            .paginate(self.db.as_ref(), page_size);
        let total = pages
            .num_items()
            .await
            .map_err(|e| AccessError::database("count grants", project_id, e))?;
        let rows = pages
            .fetch_page(page - 1)
            .await
            .map_err(|e| AccessError::database("list grants", project_id, e))?;
        let now = Utc::now();
        let policies = self
            .grant_policies(
                self.db.as_ref(),
                &rows.iter().map(|(grant, _)| grant).collect::<Vec<_>>(),
                project_id,
            )
            .await?;
        let mut items: Vec<ServiceGrantResponse> = rows
            .into_iter()
            .map(|(grant, service)| {
                let service = service
                    .ok_or_else(|| not_found("service", grant.service_id.clone(), project_id))?;
                let policy = enforced_policy(&policies, &grant)?;
                grant_response(grant, policy, &service, sandbox_id, now)
            })
            .collect::<Result<_, _>>()?;
        self.observe_grants(project_id, sandbox.id, &mut items)
            .await?;
        Ok(ServiceGrantList {
            items,
            total,
            page,
            page_size,
        })
    }

    pub async fn request_grant(
        &self,
        project_id: i32,
        sandbox_id: &str,
        user_id: i32,
        admin: bool,
        request: RequestServiceGrant,
    ) -> Result<ServiceGrantResponse, AccessError> {
        if !(60..=86400).contains(&request.ttl_seconds) {
            return Err(invalid("ttl_seconds", "must be between 60 and 86400"));
        }
        let tx = self
            .db
            .begin()
            .await
            .map_err(|e| AccessError::database("begin grant request", project_id, e))?;
        let service = services::Entity::find_by_id(&request.service_id)
            .filter(services::Column::ProjectId.eq(project_id))
            .lock_exclusive()
            .one(&tx)
            .await
            .map_err(|e| AccessError::database("lock requested service", project_id, e))?
            .ok_or_else(|| not_found("service", request.service_id.clone(), project_id))?;
        if service.version != request.service_version {
            return Err(AccessError::Conflict {
                id: service.id,
                version: request.service_version,
            });
        }
        if !service.enabled {
            return Err(invalid("service_id", "this service is disabled"));
        }
        if request.ttl_seconds > service.max_ttl_seconds {
            return Err(invalid(
                "ttl_seconds",
                "exceeds the service maximum lifetime",
            ));
        }
        let sandbox = self
            .sandbox(&tx, project_id, sandbox_id, user_id, admin)
            .await?;
        if sandbox.status == "destroyed" {
            return Err(invalid(
                "sandbox_id",
                "a destroyed sandbox cannot request access",
            ));
        }
        let consumer = self.sandbox_consumer(&tx, sandbox.id, project_id).await?;
        let now = Utc::now();
        let grant = grants::ActiveModel {
            assignment_id: Set(None),
            id: Set(format!("grant_{}", uuid::Uuid::new_v4().simple())),
            project_id: Set(Some(project_id)),
            service_id: Set(service.id.clone()),
            sandbox_id: Set(Some(sandbox.id)),
            service_version: Set(service.version),
            policy_snapshot: Set(service.policy.clone()),
            created_by: Set(Some(user_id)),
            version: Set(1),
            created_at: Set(now),
            expires_at: Set(now + Duration::seconds(i64::from(request.ttl_seconds))),
            revoked_at: Set(None),
            access_consumer_id: Set(Some(consumer)),
        }
        .insert(&tx)
        .await
        .map_err(|e| AccessError::database("save grant request", project_id, e))?;
        // The grant enforces the revision recorded for `service.version`, which
        // holds exactly this policy.
        let result = grant_response(grant, service.policy.clone(), &service, sandbox_id, now)?;
        tx.commit()
            .await
            .map_err(|e| AccessError::database("commit grant request", project_id, e))?;
        Ok(result)
    }

    pub async fn revoke_grant(
        &self,
        project_id: i32,
        sandbox_id: &str,
        grant_id: &str,
        user_id: i32,
        admin: bool,
        version: i32,
    ) -> Result<RevokedGrant, AccessError> {
        let tx = self
            .db
            .begin()
            .await
            .map_err(|e| AccessError::database("begin request revocation", project_id, e))?;
        let sandbox = self
            .sandbox(&tx, project_id, sandbox_id, user_id, admin)
            .await?;
        let grant = grants::Entity::find_by_id(grant_id)
            .filter(grants::Column::ProjectId.eq(project_id))
            .filter(grants::Column::SandboxId.eq(sandbox.id))
            .lock_exclusive()
            .one(&tx)
            .await
            .map_err(|e| AccessError::database("lock grant request", project_id, e))?
            .ok_or_else(|| not_found("grant", grant_id.into(), project_id))?;
        if grant.assignment_id.is_some() {
            return Err(invalid(
                "grant_id",
                "revoke the owning sandbox service approval to stop automatic renewal",
            ));
        }
        if grant.version != version || version == i32::MAX {
            return Err(AccessError::Conflict {
                id: grant_id.into(),
                version,
            });
        }
        let service = services::Entity::find_by_id(&grant.service_id)
            .filter(services::Column::ProjectId.eq(project_id))
            .one(&tx)
            .await
            .map_err(|e| AccessError::database("find grant service", project_id, e))?
            .ok_or_else(|| not_found("service", grant.service_id.clone(), project_id))?;
        // The database trigger wakes reconciliation. This write is a request
        // to remove access, not a receipt that the worker has stopped traffic.
        let now = Utc::now();
        let grant = if grant.revoked_at.is_none() {
            let mut model = grant.into_active_model();
            model.revoked_at = Set(Some(now));
            model.version = Set(version + 1);
            model
                .update(&tx)
                .await
                .map_err(|e| AccessError::database("revoke grant request", project_id, e))?
        } else {
            grant
        };
        tx.commit()
            .await
            .map_err(|e| AccessError::database("commit request revocation", project_id, e))?;
        // The policy is read for the response only, after the revocation
        // commits, so a failure to read it cannot undo the revocation. The
        // recorded revision comes first, then the policy the grant copied
        // when it was saved, and a policy neither can supply still leaves
        // the caller the revoked grant's ID and version to audit.
        let id = grant.id.clone();
        let revoked_version = grant.version;
        let recorded = match self
            .grant_policies(self.db.as_ref(), &[&grant], project_id)
            .await
            .and_then(|policies| enforced_policy(&policies, &grant))
        {
            Ok(policy) => Some(policy),
            Err(error) => {
                tracing::warn!(
                    project_id,
                    grant_id,
                    service_id = %grant.service_id,
                    service_version = grant.service_version,
                    error = %error,
                    "Revoked a grant but could not read its service revision; answering with the policy copied on the grant"
                );
                None
            }
        };
        let policy = readable_policy(recorded, &grant);
        let response =
            grant_response(grant, policy, &service, sandbox_id, now).map(|mut result| {
                // This mutation acknowledges intent only. The list endpoint
                // resolves whether the worker has removed it or its signed lease
                // has expired.
                result.enforcement = GrantEnforcement::Stopping;
                result
            });
        if let Err(error) = &response {
            tracing::error!(
                project_id,
                grant_id,
                error = %error,
                "Revoked a grant but neither its service revision nor its copied policy can be decoded"
            );
        }
        Ok(RevokedGrant {
            id,
            version: revoked_version,
            response,
        })
    }
}

/// A committed revocation. The grant's ID and version are known whether or
/// not its policy can be decoded for the response, so the handler can audit
/// the revocation before it answers.
#[derive(Debug)]
pub struct RevokedGrant {
    pub id: String,
    pub version: i32,
    pub response: Result<ServiceGrantResponse, AccessError>,
}

/// The recorded revision's policy when it decodes, otherwise the policy the
/// grant copied when it was saved.
fn readable_policy(
    recorded: Option<serde_json::Value>,
    grant: &grants::Model,
) -> serde_json::Value {
    match recorded {
        Some(policy) if serde_json::from_value::<SandboxAccessPolicy>(policy.clone()).is_ok() => {
            policy
        }
        _ => grant.policy_snapshot.clone(),
    }
}

fn invalid(field: &'static str, reason: &'static str) -> AccessError {
    AccessError::Validation { field, reason }
}
fn not_found(kind: &'static str, id: String, project_id: impl Into<Option<i32>>) -> AccessError {
    AccessError::NotFound {
        kind,
        id,
        project_id: project_id.into(),
    }
}

pub fn validate_service(request: &mut SaveAccessService) -> Result<(), AccessError> {
    request.name = request.name.trim().into();
    if request.name.is_empty()
        || request.name.chars().count() > 80
        || request.name.chars().any(char::is_control)
    {
        return Err(invalid("name", "must contain 1–80 printable characters"));
    }
    if !(60..=86400).contains(&request.max_ttl_seconds) {
        return Err(invalid("max_ttl_seconds", "must be between 60 and 86400"));
    }
    if request.policy.github_repository.is_some()
        && (request.credential.is_some() || request.clear_credential)
    {
        return Err(invalid("credential", "GitHub services use the project connection; do not supply or clear a bearer credential"));
    }
    if request.clear_credential && request.credential.is_some() {
        return Err(invalid(
            "credential",
            "cannot set and clear a credential together",
        ));
    }
    let (policy, _) = crate::tokenless::compile_policy(&request.policy)?;
    request.policy = policy;
    if let Some(secret) = &request.credential {
        // A Basic credential is base64 encoded before it reaches a header, so
        // a password may contain spaces or non-ASCII letters; only control
        // characters (a stray newline from a paste) are refused. A token is
        // placed in the header as is, so it must be header-safe ASCII. The
        // planner and the authority apply the same rule to the stored value.
        let delivery = request.policy.delivery.as_ref();
        if !crate::tokenless::delivery::credential_text_is_sendable(delivery, secret.expose()) {
            return Err(
                if crate::tokenless::delivery::credential_is_encoded(delivery) {
                    invalid(
                        "credential",
                        "must be nonempty and contain no control characters such as line breaks",
                    )
                } else {
                    invalid("credential", "must be a nonempty value of at most 16384 printable ASCII bytes, without whitespace")
                },
            );
        }
    }
    if let Some(secret) = &request.credential {
        crate::tokenless::delivery::validate_credential_shape(
            request.policy.delivery.as_ref(),
            secret.expose(),
        )?;
    }
    Ok(())
}

fn service_response(model: services::Model) -> Result<AccessServiceResponse, AccessError> {
    let policy: SandboxAccessPolicy =
        serde_json::from_value(model.policy).map_err(|source| AccessError::StoredPolicy {
            id: model.id.clone(),
            project_id: model.project_id,
            source,
        })?;
    Ok(AccessServiceResponse {
        id: model.id,
        project_id: model.project_id,
        name: model.name,
        has_credential: model.credential_encrypted.is_some() || policy.github_repository.is_some(),
        catalog: catalog::reference_for_origin(&policy.origin),
        policy,
        max_ttl_seconds: model.max_ttl_seconds,
        enabled: model.enabled,
        version: model.version,
        created_at: model.created_at,
        updated_at: model.updated_at,
    })
}

/// SQL true when the service row `access_services` is visible to project
/// `$1`: it belongs to no active vault, or to one linked to the project.
/// Membership comes from the vaults' arrays until the foundation copy is
/// complete, so a vault not copied yet never makes its service look
/// standalone.
fn project_visible_service(copied: bool) -> String {
    let member = crate::foundation_copy::vault_has_service(copied, "v", "access_services.id");
    format!(
        "(NOT EXISTS (SELECT 1 FROM access_vaults v WHERE v.retired_at IS NULL AND {member}) \
         OR EXISTS (SELECT 1 FROM access_vaults v JOIN access_vault_links l ON l.vault_id=v.id \
           WHERE v.retired_at IS NULL AND {member} AND l.project_id=$1 AND l.revoked_at IS NULL))"
    )
}

/// The policy a grant enforces, as read for the page by `grant_policies`,
/// which answers for every grant it is given.
fn enforced_policy(
    policies: &std::collections::HashMap<String, serde_json::Value>,
    grant: &grants::Model,
) -> Result<serde_json::Value, AccessError> {
    policies
        .get(&grant.id)
        .cloned()
        .ok_or_else(|| AccessError::RevisionMissing {
            kind: "service",
            id: grant.service_id.clone(),
            revision: grant.service_version,
        })
}

fn grant_response(
    grant: grants::Model,
    policy: serde_json::Value,
    service: &services::Model,
    sandbox_id: &str,
    now: chrono::DateTime<Utc>,
) -> Result<ServiceGrantResponse, AccessError> {
    let (status, reason) = if grant.revoked_at.is_some() {
        (
            ServiceGrantStatus::Revoked,
            "Revocation was requested. Refresh worker status to confirm that access has stopped.",
        )
    } else if grant.expires_at <= now {
        (
            ServiceGrantStatus::Expired,
            "This saved request expired. Save a new request to choose a new lifetime.",
        )
    } else if !service.enabled {
        (
            ServiceGrantStatus::ServiceDisabled,
            "The service is disabled.",
        )
    } else if grant.service_version != service.version {
        (
            ServiceGrantStatus::PolicyChanged,
            "The service changed. Review its policy and save a new request.",
        )
    } else {
        (
            ServiceGrantStatus::PendingApproval,
            "This request has not been approved. Review the service and lifetime before granting access.",
        )
    };
    let policy = serde_json::from_value(policy).map_err(|source| AccessError::StoredPolicy {
        id: grant.id.clone(),
        project_id: grant.project_id,
        source,
    })?;
    Ok(ServiceGrantResponse {
        id: grant.id,
        service_id: service.id.clone(),
        service_name: service.name.clone(),
        sandbox_id: sandbox_id.into(),
        service_version: grant.service_version,
        policy,
        status,
        reason: reason.into(),
        enforcement: GrantEnforcement::NotRequested,
        connected: false,
        version: grant.version,
        created_at: grant.created_at,
        expires_at: grant.expires_at,
        revoked_at: grant.revoked_at,
    })
}

#[cfg(test)]
mod tests;
