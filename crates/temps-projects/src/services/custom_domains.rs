// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, QueryFilter, QuerySelect, Set, TransactionError, TransactionTrait,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use temps_config::{
    domain_ownership::{generated_address_conflicts, GeneratedAddress},
    AppSettings,
};
use temps_core::url_validation;
use temps_entities::{
    domain_delivery_bindings, domains, environments, project_custom_domains, settings,
};
use thiserror::Error;
use tracing::{debug, info};
use url::Url;

#[derive(Error, Debug)]
pub enum CustomDomainError {
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Custom domain not found: {0}")]
    NotFound(String),
    #[error("Project {project_id} not found")]
    ProjectNotFound { project_id: i32 },
    #[error("Invalid custom domain: {0}")]
    InvalidDomain(String),
    #[error("Duplicate domain: {0}")]
    DuplicateDomain(String),
    #[error("Internal error: {0}")]
    Internal(String),
    #[error("Circular redirect: {0}")]
    CircularRedirect(String),
    #[error("Custom domain {domain_id} has delivery binding {binding_id}; remove the delivery binding before deleting the route")]
    DeliveryBindingExists { domain_id: i32, binding_id: i32 },
    /// A change that would move a hostname away from its delivery binding
    /// (reassigning it to another project, renaming it, or pointing it at
    /// another environment) while CDN/DNS delivery still serves it. The binding
    /// records the project, environment and hostname it was created for, so
    /// the change would leave DNS/CDN serving a hostname the binding no longer
    /// describes.
    #[error(
        "Cannot {operation} custom domain {domain_id} ('{hostname}'): it has CDN/DNS delivery binding {binding_id}. Remove the domain's CDN/DNS delivery first (in the project's Domains settings, which requires DNS management permissions), then retry"
    )]
    DeliveryBindingBlocksChange {
        operation: &'static str,
        domain_id: i32,
        hostname: String,
        binding_id: i32,
    },
    #[error("Invalid redirect status code {code}: expected 301, 302, 303, 307 or 308")]
    InvalidRedirectStatusCode { code: i32 },
    /// A status code only applies to a redirect; stored alone it does nothing.
    #[error(
        "Custom domain '{domain}' would have status_code {code} but no redirect_to; a status \
         code only applies to a redirect, so set redirect_to or clear status_code (null)"
    )]
    StatusCodeWithoutRedirect { domain: String, code: i32 },
    /// `service_name` picks a Docker Compose service; other projects have none.
    #[error(
        "service_name '{service_name}' only applies to Docker Compose projects; project \
         {project_id} uses the '{preset}' preset"
    )]
    ServiceNameRequiresCompose {
        project_id: i32,
        service_name: String,
        preset: String,
    },
    #[error("Invalid redirect URL: {0}")]
    InvalidRedirectUrl(String),
    #[error(
        "Custom domain {domain_id} is no longer assigned to source project {source_project_id}"
    )]
    AssignmentChanged {
        domain_id: i32,
        source_project_id: i32,
    },
    #[error(
        "Failed to persist audit intent before reassigning custom domain {domain_id} from project {source_project_id} to project {target_project_id}: {reason}"
    )]
    AuditIntentFailed {
        domain_id: i32,
        source_project_id: i32,
        target_project_id: i32,
        reason: String,
    },
    #[error(
        "Database operation '{operation}' failed while enriching custom domain {domain_id} (certificate {certificate_id:?}, environment {environment_id})"
    )]
    EnrichmentDatabase {
        operation: &'static str,
        domain_id: i32,
        certificate_id: Option<i32>,
        environment_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error(
        "Database operation '{operation}' failed while reassigning custom domain {domain_id} from project {source_project_id} to project {target_project_id} environment {target_environment_id}"
    )]
    ReassignmentDatabase {
        operation: &'static str,
        domain_id: i32,
        source_project_id: i32,
        target_project_id: i32,
        target_environment_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
}

pub struct CustomDomainEnrichment {
    pub custom_domain: project_custom_domains::Model,
    pub certificate: Option<domains::Model>,
    pub environment: Option<environments::Model>,
}

/// The custom-domain row a hop of a redirect chain reaches.
enum ChainRow {
    /// The row being created or updated, not stored yet.
    BeingSaved,
    Stored(Box<project_custom_domains::Model>),
}

pub struct CustomDomainService {
    db: Arc<DatabaseConnection>,
}

impl CustomDomainService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Rejects anything that is not a syntactically valid hostname.
    ///
    /// The stored value is used as a proxy route key and is rendered as a link
    /// in the console, so a value that is not a hostname at all (a URL, a
    /// scheme, whitespace, a path) has no legitimate use and several harmful
    /// ones. Nothing else on this path checked it: the reserved-hostname guard
    /// only compares against the platform's own names, and the duplicate check
    /// only compares against other rows.
    fn ensure_domain_is_wellformed(domain: &str) -> Result<(), CustomDomainError> {
        let invalid = |reason: &str| {
            Err(CustomDomainError::InvalidDomain(format!(
                "Domain '{domain}' is not a valid hostname: {reason}"
            )))
        };

        if domain.is_empty() {
            return invalid("it is empty");
        }
        if domain.len() > 253 {
            return invalid("it exceeds the 253-character DNS limit");
        }
        if domain != domain.trim() {
            return invalid("it has leading or trailing whitespace");
        }

        // A wildcard is accepted only as a leading `*.` label.
        let host = domain.strip_prefix("*.").unwrap_or(domain);
        if host.contains('*') {
            return invalid("`*` is only allowed as a leading `*.` label");
        }
        if host.starts_with('.') || host.ends_with('.') {
            return invalid("it starts or ends with a dot");
        }

        let labels: Vec<&str> = host.split('.').collect();
        if labels.len() < 2 {
            return invalid("it needs at least two labels (e.g. example.com)");
        }

        for label in labels {
            if label.is_empty() {
                return invalid("it contains an empty label");
            }
            if label.len() > 63 {
                return invalid("a label exceeds the 63-character DNS limit");
            }
            if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return invalid("a label has characters outside a-z, 0-9 and '-'");
            }
            if label.starts_with('-') || label.ends_with('-') {
                return invalid("a label starts or ends with '-'");
            }
        }

        Ok(())
    }

    /// Check the currently stored addresses under the same lock used to publish
    /// tunnel hosts. Route assembly independently enforces generated precedence.
    async fn ensure_not_environment_address<C: ConnectionTrait>(
        conn: &C,
        domain: &str,
        preview_domain: &str,
    ) -> Result<(), CustomDomainError> {
        let host = domain.trim_end_matches('.').to_ascii_lowercase();
        let conflicts =
            generated_address_conflicts(conn, &HashSet::from([host.clone()]), preview_domain)
                .await?;
        if let Some(owner) = conflicts.get(&host) {
            let reason = match owner {
                GeneratedAddress::Environment => {
                    "already an environment's address; remove it there first"
                }
                GeneratedAddress::Tunnel => "published by a tunnel as an environment's address",
                GeneratedAddress::Deployment => "already a deployment's address",
            };
            return Err(CustomDomainError::DuplicateDomain(format!(
                "'{domain}' is {reason}"
            )));
        }
        // A stored deployment can be promoted again. Reserve its slug on
        // assignment, even when its fallback is absent from the current table.
        let base = temps_core::public_hostname::base_domain(preview_domain);
        if let Some(slug) = host.strip_suffix(&format!(".{base}")) {
            if temps_entities::deployments::Entity::find()
                .select_only()
                .column(temps_entities::deployments::Column::Id)
                .filter(sea_orm::sea_query::Expr::cust_with_values(
                    "LOWER(slug) = $1",
                    [slug],
                ))
                .into_tuple::<i32>()
                .one(conn)
                .await?
                .is_some()
            {
                return Err(CustomDomainError::DuplicateDomain(format!(
                    "'{domain}' is a stored deployment's address"
                )));
            }
        }
        Ok(())
    }

    /// Rejects an `environment_id` that does not belong to `project_id`.
    ///
    /// The caller is authorized against `project_id`, but `environment_id`
    /// arrives in the request body and was written through unchecked. Since
    /// custom domains are read back by `environment_id` alone (with no project
    /// filter), an unchecked value lets a caller with write access to their own
    /// project attach a domain to *another* project's environment.
    async fn ensure_environment_in_project(
        &self,
        environment_id: i32,
        project_id: i32,
    ) -> Result<(), CustomDomainError> {
        let environment = temps_entities::environments::Entity::find_by_id(environment_id)
            .filter(temps_entities::environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                CustomDomainError::InvalidDomain(format!("Environment {environment_id} not found"))
            })?;

        if environment.project_id != project_id {
            // Deliberately does not reveal which project actually owns it.
            return Err(CustomDomainError::InvalidDomain(format!(
                "Environment {environment_id} does not belong to project {project_id}"
            )));
        }

        Ok(())
    }

    /// Rejects domains that the platform itself serves (issue #478).
    ///
    /// Pointing a project at the console hostname (`external_url`) or the
    /// preview-domain apex hijacks the proxy route for the control plane, and
    /// the only way back in is the server's public IP — so the assignment is
    /// refused up front instead of being made and then undone.
    ///
    /// Exact names inside the preview zone can be assigned. Wildcards there
    /// would cover generated addresses. Return the zone for the ownership check.
    async fn ensure_domain_not_reserved(&self, domain: &str) -> Result<String, CustomDomainError> {
        let settings = settings::Entity::find()
            .one(self.db.as_ref())
            .await?
            .map(|s| AppSettings::from_json(s.data))
            .unwrap_or_default();

        Self::ensure_not_reserved_by(&settings, domain)?;

        // A hostname attached to a status page (#1412) is reserved for that
        // page; the proxy would never route it to the project anyway.
        if temps_entities::status_page_domains::attached_hostname_conflict(self.db.as_ref(), domain)
            .await?
        {
            return Err(CustomDomainError::DuplicateDomain(format!(
                "'{}' is attached to a status page; remove it there first",
                domain
            )));
        }

        Ok(settings.preview_domain)
    }

    fn ensure_not_reserved_by(
        settings: &AppSettings,
        domain: &str,
    ) -> Result<(), CustomDomainError> {
        if settings.is_reserved_project_domain(domain) {
            return Err(CustomDomainError::InvalidDomain(format!(
                "'{}' is reserved by Temps itself (control-plane hostname, preview apex or preview wildcard) and cannot be assigned to a project",
                domain
            )));
        }
        Ok(())
    }

    /// Refuse a domain that became the console's, or the ingress's, after
    /// [`Self::ensure_domain_not_reserved`]. Under the hostname lock, which a
    /// change of either takes too.
    async fn ensure_still_not_reserved<C: ConnectionTrait>(
        conn: &C,
        domain: &str,
    ) -> Result<(), CustomDomainError> {
        let settings = temps_config::ConfigService::settings_on(conn).await?;
        Self::ensure_not_reserved_by(&settings, domain)
    }

    /// Normalizes a redirect URL by adding https:// scheme if missing
    ///
    /// This handles cases where users provide just a domain name (e.g., "example.com")
    /// instead of a full URL (e.g., "https://example.com").
    fn normalize_redirect_url(redirect_url: &str) -> String {
        let trimmed = redirect_url.trim();

        // If the URL already has a scheme, return as-is.
        // This preserves invalid schemes (ftp://, file://, javascript:, etc.)
        // so that validation rejects them for their scheme.
        if trimmed.contains("://") || Self::redirect_scheme(trimmed).is_some() {
            return trimmed.to_string();
        }

        // Add https:// scheme by default for bare domains like "example.com"
        format!("https://{}", trimmed)
    }

    /// The scheme of a redirect target written without `//`, such as
    /// `javascript:alert(1)` or `mailto:ops@example.com`. A `host:port` such as
    /// `example.com:8080/path` is not a scheme: what follows its colon is a
    /// port, so it starts with a digit.
    fn redirect_scheme(target: &str) -> Option<&str> {
        let (scheme, rest) = target.split_once(':')?;
        let mut chars = scheme.chars();
        let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
        let scheme_chars = chars.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
        let rest_is_port = rest.chars().next().is_some_and(|c| c.is_ascii_digit());
        (starts_with_letter && scheme_chars && !rest_is_port && !scheme.contains('.'))
            .then_some(scheme)
    }

    /// Validates a redirect URL to prevent SSRF and circular redirects
    ///
    /// This method checks:
    /// 1. URL format is valid (HTTP/HTTPS only)
    /// 2. URL doesn't point to private IPs, localhost, or cloud metadata services
    /// 3. Self-redirects are prevented (domain redirecting to itself)
    /// 4. Circular redirect chains are detected
    ///
    /// # Arguments
    /// * `domain` - The source domain being configured
    /// * `redirect_url` - The target URL to redirect to (can be domain-only like "example.com")
    /// * `exclude_id` - Optional domain ID to exclude from circular check (for updates)
    ///
    /// # Returns
    /// * `Ok(String)` - The normalized redirect URL if valid
    /// * `Err(CustomDomainError)` if validation fails
    async fn validate_redirect_url(
        &self,
        domain: &str,
        redirect_url: &str,
        exclude_id: Option<i32>,
    ) -> Result<String, CustomDomainError> {
        // Normalize the URL by adding https:// if no scheme is present
        let normalized_url = Self::normalize_redirect_url(redirect_url);
        let scheme = normalized_url
            .split_once(':')
            .map(|(scheme, _)| scheme.to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err(CustomDomainError::InvalidRedirectUrl(format!(
                "Invalid redirect URL '{redirect_url}': the '{scheme}' scheme is not supported; \
                 use http:// or https:// (or a bare host such as example.com)"
            )));
        }

        // Validate URL format and prevent SSRF
        let parsed_url = url_validation::validate_external_url(&normalized_url).map_err(|e| {
            CustomDomainError::InvalidRedirectUrl(format!(
                "Invalid redirect URL '{}': {}",
                redirect_url, e
            ))
        })?;

        // Extract redirect target host
        let redirect_host = parsed_url
            .host_str()
            .ok_or_else(|| {
                CustomDomainError::InvalidRedirectUrl(
                    "Redirect URL must have a valid host".to_string(),
                )
            })?
            .trim_end_matches('.')
            .to_lowercase();

        // Prevent self-redirect (domain redirecting to itself)
        if domain.trim_end_matches('.').to_lowercase() == redirect_host {
            return Err(CustomDomainError::CircularRedirect(format!(
                "Domain '{}' cannot redirect to itself",
                domain
            )));
        }

        // Check for circular redirect chains (A -> B -> C -> A)
        self.detect_redirect_chain(&redirect_host, domain, exclude_id, 10)
            .await?;

        Ok(normalized_url)
    }

    /// Detects circular redirect chains by following the redirects a request
    /// takes after `original_domain` (the row being saved, whose target is
    /// `current_host`), resolving each host the way the proxy does: its own
    /// row, else the wildcard one label up (`*.example.com` covers
    /// `api.example.com`). A wildcard can therefore close a loop that no
    /// exact name repeats: `*.alpha.example.com` → `bridge.example.net` →
    /// `shop.alpha.example.com` comes back to the wildcard.
    ///
    /// A redirect to a host the redirecting row itself answers ends the chain:
    /// the proxy serves that host instead of redirecting it to itself.
    ///
    /// # Arguments
    /// * `current_host` - The target host of the domain being saved
    /// * `original_domain` - The domain being saved (possibly `*.` wildcard)
    /// * `exclude_id` - Optional domain ID to exclude from check (for updates)
    /// * `max_depth` - Maximum number of hops to follow
    ///
    /// # Returns
    /// * `Ok(())` if no circular redirect detected
    /// * `Err(CustomDomainError::CircularRedirect)` if circular redirect found
    async fn detect_redirect_chain(
        &self,
        current_host: &str,
        original_domain: &str,
        exclude_id: Option<i32>,
        max_depth: usize,
    ) -> Result<(), CustomDomainError> {
        let original_domain = original_domain.to_ascii_lowercase();
        let first_target = current_host.to_ascii_lowercase();
        let mut host = first_target.clone();
        let mut chain = vec![original_domain.clone()];
        for _ in 0..max_depth {
            let record = match self
                .redirect_row_for(&host, &original_domain, exclude_id)
                .await?
            {
                None => return Ok(()),
                // The domain being saved answers `host`: a loop, unless
                // `host` is its own target, which it serves instead.
                Some(ChainRow::BeingSaved) if host == first_target => return Ok(()),
                Some(ChainRow::BeingSaved) => {
                    chain.push(host);
                    return Err(CustomDomainError::CircularRedirect(format!(
                        "Circular redirect detected: {} (covered by {})",
                        chain.join(" -> "),
                        original_domain
                    )));
                }
                Some(ChainRow::Stored(record)) => record,
            };
            let Some(next_redirect) = &record.redirect_to else {
                return Ok(());
            };
            let next_url = Url::parse(next_redirect).map_err(|e| {
                CustomDomainError::Internal(format!(
                    "Failed to parse the redirect URL '{}' of custom domain '{}': {}",
                    next_redirect, record.domain, e
                ))
            })?;
            let next_host = next_url
                .host_str()
                .ok_or_else(|| {
                    CustomDomainError::Internal(format!(
                        "The redirect URL '{}' of custom domain '{}' has no host",
                        next_redirect, record.domain
                    ))
                })?
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if next_host == host {
                return Ok(());
            }
            chain.push(host);
            host = next_host;
        }
        Err(CustomDomainError::CircularRedirect(format!(
            "Redirect chain exceeds maximum depth of {max_depth}: {}",
            chain.join(" -> ")
        )))
    }

    /// The row a request for `host` reaches, as the proxy picks it; `None`
    /// when no custom-domain row answers it. An exact environment address
    /// answers before any wildcard does, so a chain reaching one ends there.
    async fn redirect_row_for(
        &self,
        host: &str,
        original_domain: &str,
        exclude_id: Option<i32>,
    ) -> Result<Option<ChainRow>, CustomDomainError> {
        if host == original_domain {
            return Ok(Some(ChainRow::BeingSaved));
        }
        // An environment address answers before any custom-domain row: the
        // route table skips a row whose name one holds. Spelled the way the
        // route table keys it (no trailing dot, lower case). A live
        // environment ends the chain there, even one not deployed yet, so
        // domains can be set up before the first deploy; until it is deployed
        // the route table drops a redirect that would loop through its
        // address. A deleted environment serves nothing, so the wildcard
        // answers its address.
        let environment_address = temps_entities::environment_domains::Entity::find()
            .filter(sea_orm::sea_query::Expr::cust_with_values(
                "LOWER(RTRIM(environment_domains.domain, '.')) = $1",
                [host],
            ))
            .find_also_related(temps_entities::environments::Entity)
            .one(self.db.as_ref())
            .await?;
        match environment_address {
            Some((_, Some(environment))) if environment.deleted_at.is_none() => return Ok(None),
            Some(_) => {}
            None => {
                if let Some(row) = self.stored_row(host, exclude_id).await? {
                    return Ok(Some(ChainRow::Stored(Box::new(row))));
                }
            }
        }
        let Some(pattern) = host
            .split_once('.')
            .filter(|(_, parent)| !parent.is_empty())
            .map(|(_, parent)| format!("*.{parent}"))
        else {
            return Ok(None);
        };
        if pattern == original_domain {
            return Ok(Some(ChainRow::BeingSaved));
        }
        Ok(self
            .stored_row(&pattern, exclude_id)
            .await?
            .map(|row| ChainRow::Stored(Box::new(row))))
    }

    async fn stored_row(
        &self,
        domain: &str,
        exclude_id: Option<i32>,
    ) -> Result<Option<project_custom_domains::Model>, CustomDomainError> {
        // A deleted environment's rows route nothing until they are removed.
        let mut query = project_custom_domains::Entity::find()
            .inner_join(temps_entities::environments::Entity)
            .filter(temps_entities::environments::Column::DeletedAt.is_null())
            .filter(project_custom_domains::Column::Domain.eq(domain));
        // Exclude the domain being updated: its stored row is being replaced.
        if let Some(id) = exclude_id {
            query = query.filter(project_custom_domains::Column::Id.ne(id));
        }
        Ok(query.one(self.db.as_ref()).await?)
    }

    /// Create a new custom domain for a project
    #[allow(clippy::too_many_arguments)]
    pub async fn create_custom_domain(
        &self,
        project_id: i32,
        environment_id: i32,
        domain: String,
        redirect_to: Option<String>,
        status_code: Option<i32>,
        branch: Option<String>,
        service_name: Option<String>,
    ) -> Result<project_custom_domains::Model, CustomDomainError> {
        self.create_custom_domain_with(
            project_id,
            environment_id,
            domain,
            redirect_to,
            status_code,
            branch,
            service_name,
            |_| {},
        )
        .await
    }

    /// [`Self::create_custom_domain`] for a plain domain whose row `shape`
    /// completes before it is inserted, in the same transaction. A caller
    /// that attaches an address with its gate already set (ADR 065) then
    /// never has it served open, not even between two writes.
    pub async fn create_custom_domain_shaped(
        &self,
        project_id: i32,
        environment_id: i32,
        domain: String,
        shape: impl FnOnce(&mut project_custom_domains::ActiveModel) + Send,
    ) -> Result<project_custom_domains::Model, CustomDomainError> {
        self.create_custom_domain_with(
            project_id,
            environment_id,
            domain,
            None,
            None,
            None,
            None,
            shape,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_custom_domain_with(
        &self,
        project_id: i32,
        environment_id: i32,
        domain: String,
        redirect_to: Option<String>,
        status_code: Option<i32>,
        branch: Option<String>,
        service_name: Option<String>,
        shape: impl FnOnce(&mut project_custom_domains::ActiveModel) + Send,
    ) -> Result<project_custom_domains::Model, CustomDomainError> {
        info!(
            "Creating custom domain: {} for project: {}",
            domain, project_id
        );

        if let Some(code) = status_code {
            validate_redirect_status_code(code)?;
        }

        // Must be a hostname at all before anything else looks at it.
        let domain = domain
            .strip_suffix('.')
            .unwrap_or(&domain)
            .to_ascii_lowercase();
        Self::ensure_domain_is_wellformed(&domain)?;

        if let Some(code) = status_code {
            if redirect_to.as_deref().is_none_or(str::is_empty) {
                return Err(CustomDomainError::StatusCodeWithoutRedirect { domain, code });
            }
        }

        // A missing project is a 404 for the project, not a 400 saying the
        // environment does not belong to it.
        self.require_project(project_id).await?;
        let service_name = service_name.filter(|name| !name.is_empty());
        if let Some(name) = &service_name {
            self.ensure_service_name_allowed(project_id, name).await?;
        }

        // The caller is authorized against `project_id`; `environment_id` comes
        // from the request body and must be proven to belong to it.
        self.ensure_environment_in_project(environment_id, project_id)
            .await?;

        // Protect control-plane hostnames and preview wildcards.
        let preview_domain = self.ensure_domain_not_reserved(&domain).await?;

        // Check if domain already exists
        if let Some(_existing) = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(&domain))
            .one(self.db.as_ref())
            .await?
        {
            return Err(CustomDomainError::DuplicateDomain(format!(
                "Domain {} already exists",
                domain
            )));
        }

        // Validate and normalize redirect URL if provided
        let normalized_redirect = if let Some(ref redirect_url) = redirect_to {
            if !redirect_url.is_empty() {
                Some(
                    self.validate_redirect_url(&domain, redirect_url, None)
                        .await?,
                )
            } else {
                None
            }
        } else {
            None
        };

        let mut new_custom_domain = project_custom_domains::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            domain: Set(domain.clone()),
            redirect_to: Set(normalized_redirect),
            status_code: Set(status_code),
            branch: Set(branch),
            status: Set("pending".to_string()),
            message: Set(None),
            certificate_id: Set(None),
            service_name: Set(service_name),
            ..Default::default()
        };
        shape(&mut new_custom_domain);

        // Claim under the shared hostname lock so a status page cannot attach
        // the same name between the checks above and this insert (#1412).
        let txn = self.db.begin().await?;
        let inserted = async {
            temps_entities::status_page_domains::lock_hostname_claim(&txn, &domain).await?;
            Self::ensure_still_not_reserved(&txn, &domain).await?;
            if temps_entities::status_page_domains::attached_hostname_conflict(&txn, &domain)
                .await?
            {
                return Err(CustomDomainError::DuplicateDomain(format!(
                    "'{}' is attached to a status page; remove it there first",
                    domain
                )));
            }
            // Under the hostname lock tunnel environment hosts are generated
            // under too, so neither side can claim the name in between.
            Self::ensure_not_environment_address(&txn, &domain, &preview_domain).await?;
            // The check before this transaction only catches a sequential
            // duplicate. Concurrent creates all pass it, so look again now the
            // lock is held; the unique index backs this up.
            ensure_hostname_unclaimed(&txn, &domain, None).await?;
            new_custom_domain
                .insert(&txn)
                .await
                .map_err(|e| duplicate_on_unique_violation(&domain, e))
        }
        .await;
        let custom_domain = match inserted {
            Ok(custom_domain) => {
                txn.commit().await?;
                custom_domain
            }
            Err(e) => {
                let _ = txn.rollback().await;
                return Err(e);
            }
        };

        debug!(
            "Custom domain created successfully: {} with ID: {}",
            domain, custom_domain.id
        );
        Ok(custom_domain)
    }

    /// Get custom domain by ID
    pub async fn get_custom_domain(
        &self,
        id: i32,
    ) -> Result<Option<project_custom_domains::Model>, CustomDomainError> {
        let custom_domain = project_custom_domains::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?;
        Ok(custom_domain)
    }

    /// Get custom domain by domain name
    pub async fn get_custom_domain_by_domain(
        &self,
        domain: &str,
    ) -> Result<Option<project_custom_domains::Model>, CustomDomainError> {
        let custom_domain = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(domain))
            .one(self.db.as_ref())
            .await?;
        Ok(custom_domain)
    }

    /// Look up a normalized hostname only across projects visible to the caller.
    ///
    /// Applying the caller's hidden-project set in SQL prevents the endpoint
    /// from distinguishing an inaccessible hostname from an unassigned one.
    pub async fn get_visible_custom_domain_by_hostname(
        &self,
        hostname: &str,
        hidden_project_ids: &[i32],
    ) -> Result<Option<project_custom_domains::Model>, CustomDomainError> {
        let normalized_hostname = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
        Self::ensure_domain_is_wellformed(&normalized_hostname)?;

        let mut query = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(normalized_hostname));
        if !hidden_project_ids.is_empty() {
            query = query.filter(
                project_custom_domains::Column::ProjectId
                    .is_not_in(hidden_project_ids.iter().copied()),
            );
        }
        query
            .one(self.db.as_ref())
            .await
            .map_err(CustomDomainError::from)
    }

    /// Load the certificate and environment metadata used by custom-domain responses.
    ///
    /// Keeping these queries in the service preserves the Handler -> Service ->
    /// Data Access boundary. Database sources remain attached for logs while the
    /// public error conversion exposes only operation and resource identifiers.
    pub async fn get_domain_with_info(
        &self,
        custom_domain: project_custom_domains::Model,
    ) -> Result<CustomDomainEnrichment, CustomDomainError> {
        let id = custom_domain.id;
        let mut result = self.domains_with_info(vec![custom_domain]).await?;
        result.pop().ok_or_else(|| {
            CustomDomainError::NotFound(format!(
                "Custom domain {} disappeared during enrichment",
                id
            ))
        })
    }

    /// Batch ownership, certificate and environment lookups for a response page.
    pub async fn domains_with_info(
        &self,
        rows: Vec<project_custom_domains::Model>,
    ) -> Result<Vec<CustomDomainEnrichment>, CustomDomainError> {
        let Some(first) = rows.first() else {
            return Ok(Vec::new());
        };
        let metadata_error = |operation, source| CustomDomainError::EnrichmentDatabase {
            operation,
            domain_id: first.id,
            environment_id: first.environment_id,
            certificate_id: first.certificate_id,
            source,
        };
        let settings = settings::Entity::find()
            .one(self.db.as_ref())
            .await
            .map_err(|e| metadata_error("load hostname settings", e))?
            .map(|s| AppSettings::from_json(s.data))
            .unwrap_or_default();
        let hosts = rows
            .iter()
            .map(|row| row.domain.trim_end_matches('.').to_ascii_lowercase())
            .collect();
        let conflicts =
            generated_address_conflicts(self.db.as_ref(), &hosts, &settings.preview_domain)
                .await
                .map_err(|e| metadata_error("check generated addresses", e))?;
        let certificates: HashMap<_, _> = domains::Entity::find()
            .filter(domains::Column::Id.is_in(rows.iter().filter_map(|r| r.certificate_id)))
            .all(self.db.as_ref())
            .await
            .map_err(|e| metadata_error("load certificate metadata", e))?
            .into_iter()
            .map(|c| (c.id, c))
            .collect();
        let environments: HashMap<_, _> = environments::Entity::find()
            .filter(environments::Column::Id.is_in(rows.iter().map(|r| r.environment_id)))
            .all(self.db.as_ref())
            .await
            .map_err(|e| metadata_error("load environment metadata", e))?
            .into_iter()
            .map(|e| (e.id, e))
            .collect();
        let mut enriched = Vec::with_capacity(rows.len());
        for mut custom_domain in rows {
            let host = custom_domain
                .domain
                .trim_end_matches('.')
                .to_ascii_lowercase();
            let reason = if settings.is_reserved_project_domain(&host) {
                Some("Temps reserves this hostname.")
            } else {
                conflicts.get(&host).map(|owner| match owner {
                    GeneratedAddress::Environment => "An environment owns this hostname.",
                    GeneratedAddress::Tunnel => {
                        "A tunnel publishes an environment on this hostname."
                    }
                    GeneratedAddress::Deployment => "A deployment owns this hostname.",
                })
            };
            if let Some(reason) = reason {
                custom_domain.status = "hostname_conflict".into();
                custom_domain.message = Some(format!(
                    "Domain not served. {reason} Rename or delete this domain."
                ));
            }
            enriched.push(CustomDomainEnrichment {
                certificate: custom_domain
                    .certificate_id
                    .and_then(|id| certificates.get(&id).cloned()),
                environment: environments.get(&custom_domain.environment_id).cloned(),
                custom_domain,
            });
        }
        Ok(enriched)
    }

    /// Confirm that both sides of a requested reassignment are in the caller's
    /// authorized project scopes before the handler writes its durable intent
    /// audit. The scoped predicates make foreign and absent identifiers
    /// indistinguishable.
    pub async fn validate_reassignment(
        &self,
        id: i32,
        source_project_id: i32,
        target_project_id: i32,
        target_environment_id: i32,
    ) -> Result<(), CustomDomainError> {
        let map_database_error = |operation, source| CustomDomainError::ReassignmentDatabase {
            operation,
            domain_id: id,
            source_project_id,
            target_project_id,
            target_environment_id,
            source,
        };

        let domain_exists = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Id.eq(id))
            .filter(project_custom_domains::Column::ProjectId.eq(source_project_id))
            .one(self.db.as_ref())
            .await
            .map_err(|source| map_database_error("validate source assignment", source))?
            .is_some();
        if !domain_exists {
            return Err(CustomDomainError::NotFound(format!(
                "Custom domain with ID {id} not found in source project {source_project_id}"
            )));
        }

        let environment_exists = environments::Entity::find()
            .filter(environments::Column::Id.eq(target_environment_id))
            .filter(environments::Column::ProjectId.eq(target_project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(|source| map_database_error("validate target environment", source))?
            .is_some();
        if !environment_exists {
            return Err(CustomDomainError::NotFound(format!(
                "Environment {target_environment_id} not found in target project {target_project_id}"
            )));
        }

        Ok(())
    }

    /// Atomically move a custom domain to another project environment.
    ///
    /// The row and certificate association are preserved, so the proxy keeps
    /// serving the old route until the database trigger publishes the single
    /// committed assignment change and the route table swaps in the new one.
    pub async fn reassign_custom_domain(
        &self,
        id: i32,
        source_project_id: i32,
        target_project_id: i32,
        target_environment_id: i32,
    ) -> Result<project_custom_domains::Model, CustomDomainError> {
        let database_backend = self.db.get_database_backend();
        let updated_domain = self
            .db
            .transaction::<_, project_custom_domains::Model, CustomDomainError>(|transaction| {
                Box::pin(async move {
                    let map_database_error =
                        |operation, source| CustomDomainError::ReassignmentDatabase {
                            operation,
                            domain_id: id,
                            source_project_id,
                            target_project_id,
                            target_environment_id,
                            source,
                        };

                    let query = project_custom_domains::Entity::find()
                        .filter(project_custom_domains::Column::Id.eq(id))
                        .filter(project_custom_domains::Column::ProjectId.eq(source_project_id));
                    let query = if database_backend == DatabaseBackend::Postgres {
                        query.lock_exclusive()
                    } else {
                        query
                    };
                    let custom_domain = query
                        .one(transaction)
                        .await
                        .map_err(|source| {
                            map_database_error("load and lock custom domain", source)
                        })?
                        .ok_or_else(|| {
                            CustomDomainError::NotFound(format!(
                                "Custom domain with ID {id} not found in source project {source_project_id}"
                            ))
                        })?;

                    let target_environment_exists = environments::Entity::find()
                        .filter(environments::Column::Id.eq(target_environment_id))
                        .filter(environments::Column::ProjectId.eq(target_project_id))
                        .filter(environments::Column::DeletedAt.is_null())
                        .one(transaction)
                        .await
                        .map_err(|source| {
                            map_database_error("load target environment", source)
                        })?
                        .is_some();
                    if !target_environment_exists {
                        return Err(CustomDomainError::NotFound(format!(
                            "Environment {target_environment_id} not found in target project {target_project_id}"
                        )));
                    }

                    // Checked under the row lock: a binding insert takes a
                    // key-share lock on this row through its foreign key, so
                    // it either committed before the lock (and is seen here)
                    // or waits until this move has committed.
                    if let Some(binding) = Self::find_delivery_binding(transaction, id)
                        .await
                        .map_err(|source| {
                            map_database_error("check domain delivery binding", source)
                        })?
                    {
                        return Err(CustomDomainError::DeliveryBindingBlocksChange {
                            operation: "reassign",
                            domain_id: id,
                            hostname: custom_domain.domain.clone(),
                            binding_id: binding.id,
                        });
                    }

                    let mut active_model: project_custom_domains::ActiveModel =
                        custom_domain.into();
                    active_model.project_id = Set(target_project_id);
                    active_model.environment_id = Set(target_environment_id);
                    active_model.update(transaction).await.map_err(|source| {
                        map_database_error("update domain assignment", source)
                    })
                })
            })
            .await
            .map_err(|error| match error {
                TransactionError::Connection(source) => {
                    CustomDomainError::ReassignmentDatabase {
                        operation: "begin, commit, or rollback transaction",
                        domain_id: id,
                        source_project_id,
                        target_project_id,
                        target_environment_id,
                        source,
                    }
                }
                TransactionError::Transaction(error) => error,
            })?;

        info!(
            "Reassigned custom domain {} from project {} to project {} environment {}",
            id, source_project_id, target_project_id, target_environment_id
        );
        Ok(updated_domain)
    }

    /// List all custom domains for a project
    pub async fn list_custom_domains_for_project(
        &self,
        project_id: i32,
    ) -> Result<Vec<project_custom_domains::Model>, CustomDomainError> {
        self.require_project(project_id).await?;
        let custom_domains = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await?;
        Ok(custom_domains)
    }

    /// Refuse a `service_name` on a project that is not Docker Compose: only
    /// a Compose project has services for the domain to route to.
    async fn ensure_service_name_allowed(
        &self,
        project_id: i32,
        service_name: &str,
    ) -> Result<(), CustomDomainError> {
        let project = temps_entities::projects::Entity::find_by_id(project_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(CustomDomainError::ProjectNotFound { project_id })?;
        if project.preset == temps_entities::preset::Preset::DockerCompose {
            return Ok(());
        }
        Err(CustomDomainError::ServiceNameRequiresCompose {
            project_id,
            service_name: service_name.to_string(),
            preset: project.preset.as_str().to_string(),
        })
    }

    /// [`CustomDomainError::ProjectNotFound`] unless the project exists and
    /// is not deleted.
    async fn require_project(&self, project_id: i32) -> Result<(), CustomDomainError> {
        if temps_entities::projects::live_project_exists(self.db.as_ref(), project_id).await? {
            Ok(())
        } else {
            Err(CustomDomainError::ProjectNotFound { project_id })
        }
    }

    /// List all custom domains for an environment
    pub async fn list_custom_domains_for_environment(
        &self,
        environment_id: i32,
    ) -> Result<Vec<project_custom_domains::Model>, CustomDomainError> {
        let custom_domains = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::EnvironmentId.eq(environment_id))
            .all(self.db.as_ref())
            .await?;
        Ok(custom_domains)
    }

    /// Update custom domain
    #[allow(clippy::too_many_arguments)]
    pub async fn update_custom_domain(
        &self,
        id: i32,
        domain: Option<String>,
        environment_id: Option<i32>,
        redirect_to: Option<String>,
        // `None` keeps it, `Some(None)` (or `Some(Some(0))`) clears it.
        status_code: Option<Option<i32>>,
        branch: Option<String>,
        status: Option<String>,
        message: Option<String>,
        certificate_id: Option<i32>,
        service_name: Option<String>,
    ) -> Result<project_custom_domains::Model, CustomDomainError> {
        info!("Updating custom domain ID: {}", id);

        let custom_domain = project_custom_domains::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                CustomDomainError::NotFound(format!("Custom domain with ID {} not found", id))
            })?;

        let mut active_model: project_custom_domains::ActiveModel = custom_domain.clone().into();

        // Set when the request renames the domain; used by the environment-address
        // check inside the transaction below.
        let mut preview_domain = String::new();

        let domain =
            domain.map(|host| host.strip_suffix('.').unwrap_or(&host).to_ascii_lowercase());
        // Determine the final domain name for validation
        let final_domain = if let Some(ref new_domain) = domain {
            // Must be a hostname at all before anything else looks at it.
            Self::ensure_domain_is_wellformed(new_domain)?;

            // Apply the same ownership policy as create.
            preview_domain = self.ensure_domain_not_reserved(new_domain).await?;

            // Check if new domain already exists (for a different record)
            if let Some(existing) = project_custom_domains::Entity::find()
                .filter(project_custom_domains::Column::Domain.eq(new_domain))
                .one(self.db.as_ref())
                .await?
            {
                if existing.id != id {
                    return Err(CustomDomainError::DuplicateDomain(format!(
                        "Domain {} already exists",
                        new_domain
                    )));
                }
            }
            active_model.domain = Set(new_domain.clone());
            new_domain.as_str()
        } else {
            custom_domain.domain.as_str()
        };

        if let Some(env_id) = environment_id {
            // Re-scope to the row's own project: the caller was authorized
            // against that project, so a moved domain must stay inside it.
            self.ensure_environment_in_project(env_id, custom_domain.project_id)
                .await?;
            active_model.environment_id = Set(env_id);
        }
        let redirect_after = match &redirect_to {
            Some(redirect) => !redirect.is_empty(),
            None => custom_domain.redirect_to.is_some(),
        };
        if let Some(redirect) = redirect_to {
            // Empty string means clear the field
            if redirect.is_empty() {
                active_model.redirect_to = Set(None);
            } else {
                // Validate and normalize redirect URL before updating
                let normalized_redirect = self
                    .validate_redirect_url(final_domain, &redirect, Some(id))
                    .await?;
                active_model.redirect_to = Set(Some(normalized_redirect));
            }
        } else if let Some(kept) = custom_domain
            .redirect_to
            .as_deref()
            .filter(|_| final_domain != custom_domain.domain)
        {
            // A redirect that was fine on the old name can lead back to the
            // new one.
            self.validate_redirect_url(final_domain, kept, Some(id))
                .await?;
        }
        let status_after = match status_code {
            // null or 0 clears the field
            Some(None) | Some(Some(0)) => None,
            Some(Some(code)) => {
                validate_redirect_status_code(code)?;
                Some(code)
            }
            // Clearing the redirect clears its status code with it: alone it
            // does nothing, and it must not come back with a later redirect.
            None if !redirect_after => None,
            None => custom_domain.status_code,
        };
        if let Some(code) = status_after.filter(|_| !redirect_after) {
            return Err(CustomDomainError::StatusCodeWithoutRedirect {
                domain: final_domain.to_string(),
                code,
            });
        }
        active_model.status_code = Set(status_after);
        if let Some(b) = branch {
            // Empty string means clear the field
            if b.is_empty() {
                active_model.branch = Set(None);
            } else {
                active_model.branch = Set(Some(b));
            }
        }
        if let Some(s) = status {
            active_model.status = Set(s);
        }
        if let Some(m) = message {
            active_model.message = Set(Some(m));
        }
        if let Some(cert_id) = certificate_id {
            active_model.certificate_id = Set(Some(cert_id));
        }
        if let Some(sn) = service_name {
            if sn.is_empty() {
                active_model.service_name = Set(None);
            } else {
                self.ensure_service_name_allowed(custom_domain.project_id, &sn)
                    .await?;
                active_model.service_name = Set(Some(sn));
            }
        }

        let requested_domain = domain;
        let source_project_id = custom_domain.project_id;
        let database_backend = self.db.get_database_backend();
        let updated_domain = self
            .db
            .transaction::<_, project_custom_domains::Model, CustomDomainError>(|transaction| {
                Box::pin(async move {
                    let locked =
                        Self::load_custom_domain_for_update(transaction, database_backend, id)
                            .await?
                            .ok_or_else(|| {
                                CustomDomainError::NotFound(format!(
                                    "Custom domain with ID {id} not found"
                                ))
                            })?;
                    // The environment was validated against the project read
                    // before the lock; a concurrent reassignment invalidates it.
                    if locked.project_id != source_project_id {
                        return Err(CustomDomainError::AssignmentChanged {
                            domain_id: id,
                            source_project_id,
                        });
                    }

                    // A new name is claimed under the hostname lock, as on
                    // create, so a tunnel environment host or a status page
                    // cannot take it between this check and the update.
                    if let Some(new_domain) = requested_domain
                        .as_deref()
                        .filter(|new_domain| !new_domain.eq_ignore_ascii_case(&locked.domain))
                    {
                        temps_entities::status_page_domains::lock_hostname_claim(
                            transaction,
                            new_domain,
                        )
                        .await?;
                        Self::ensure_still_not_reserved(transaction, new_domain).await?;
                        if temps_entities::status_page_domains::attached_hostname_conflict(
                            transaction,
                            new_domain,
                        )
                        .await?
                        {
                            return Err(CustomDomainError::DuplicateDomain(format!(
                                "'{new_domain}' is attached to a status page; remove it there first"
                            )));
                        }
                        Self::ensure_not_environment_address(
                            transaction,
                            new_domain,
                            &preview_domain,
                        )
                        .await?;
                        ensure_hostname_unclaimed(transaction, new_domain, Some(id)).await?;
                    }

                    let renames = requested_domain
                        .as_deref()
                        .is_some_and(|new_domain| new_domain != locked.domain);
                    let changes_environment =
                        environment_id.is_some_and(|env_id| env_id != locked.environment_id);
                    if renames || changes_environment {
                        if let Some(binding) = Self::find_delivery_binding(transaction, id).await? {
                            return Err(CustomDomainError::DeliveryBindingBlocksChange {
                                operation: if renames {
                                    "rename"
                                } else {
                                    "change the environment of"
                                },
                                domain_id: id,
                                hostname: locked.domain.clone(),
                                binding_id: binding.id,
                            });
                        }
                    }

                    let hostname = requested_domain.as_deref().unwrap_or(&locked.domain);
                    active_model
                        .update(transaction)
                        .await
                        .map_err(|e| duplicate_on_unique_violation(hostname, e))
                })
            })
            .await
            .map_err(Self::flatten_transaction_error)?;

        debug!("Custom domain updated successfully: ID {}", id);
        Ok(updated_domain)
    }

    /// Load a custom domain row and, on Postgres, hold `FOR UPDATE` on it for
    /// the rest of the transaction. A `domain_delivery_bindings` insert takes a
    /// `FOR KEY SHARE` lock on the referenced row through its foreign key, so
    /// with this lock held a binding either committed before (and is visible to
    /// [`Self::find_delivery_binding`]) or waits until this transaction ends.
    async fn load_custom_domain_for_update<C: ConnectionTrait>(
        connection: &C,
        database_backend: DatabaseBackend,
        id: i32,
    ) -> Result<Option<project_custom_domains::Model>, sea_orm::DbErr> {
        let query = project_custom_domains::Entity::find_by_id(id);
        let query = if database_backend == DatabaseBackend::Postgres {
            query.lock_exclusive()
        } else {
            query
        };
        query.one(connection).await
    }

    /// The delivery binding that currently serves custom domain `id`, if any.
    async fn find_delivery_binding<C: ConnectionTrait>(
        connection: &C,
        id: i32,
    ) -> Result<Option<domain_delivery_bindings::Model>, sea_orm::DbErr> {
        domain_delivery_bindings::Entity::find()
            .filter(domain_delivery_bindings::Column::CustomDomainId.eq(id))
            .one(connection)
            .await
    }

    fn flatten_transaction_error(error: TransactionError<CustomDomainError>) -> CustomDomainError {
        match error {
            TransactionError::Connection(source) => CustomDomainError::Database(source),
            TransactionError::Transaction(error) => error,
        }
    }

    /// Update custom domain status
    pub async fn update_custom_domain_status(
        &self,
        id: i32,
        status: String,
        message: Option<String>,
    ) -> Result<project_custom_domains::Model, CustomDomainError> {
        info!("Updating custom domain status for ID: {} to {}", id, status);

        let custom_domain = project_custom_domains::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                CustomDomainError::NotFound(format!("Custom domain with ID {} not found", id))
            })?;

        let mut active_model: project_custom_domains::ActiveModel = custom_domain.into();
        active_model.status = Set(status);
        active_model.message = Set(message);

        let updated_domain = active_model.update(self.db.as_ref()).await?;

        debug!("Custom domain status updated successfully: ID {}", id);
        Ok(updated_domain)
    }

    /// Link custom domain to certificate
    pub async fn link_certificate(
        &self,
        id: i32,
        certificate_id: i32,
    ) -> Result<project_custom_domains::Model, CustomDomainError> {
        info!(
            "Linking custom domain ID: {} to certificate ID: {}",
            id, certificate_id
        );

        let custom_domain = project_custom_domains::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                CustomDomainError::NotFound(format!("Custom domain with ID {} not found", id))
            })?;

        let mut active_model: project_custom_domains::ActiveModel = custom_domain.into();
        active_model.certificate_id = Set(Some(certificate_id));
        active_model.status = Set("active".to_string());

        let updated_domain = active_model.update(self.db.as_ref()).await?;

        debug!(
            "Custom domain linked to certificate successfully: ID {}",
            id
        );
        Ok(updated_domain)
    }

    /// Delete custom domain
    /// Delete custom domain `id` only while it is still the row that was
    /// created: in `project_id` and `environment_id`, under `hostname` (in
    /// any letter case), checked under the row's lock. An ID proves which row
    /// was created, not that it is still that address: a domain can be
    /// reassigned to another project, or renamed, keeping its ID. A row that
    /// moved or was renamed is left untouched and reported as such; one that
    /// no longer exists as [`OwnedDomainDelete::Gone`].
    pub async fn delete_owned_custom_domain(
        &self,
        id: i32,
        project_id: i32,
        environment_id: i32,
        hostname: &str,
    ) -> Result<OwnedDomainDelete, CustomDomainError> {
        let hostname = hostname.trim_end_matches('.').to_ascii_lowercase();
        let database_backend = self.db.get_database_backend();
        let outcome = self
            .db
            .transaction::<_, OwnedDomainDelete, CustomDomainError>(|transaction| {
                Box::pin(async move {
                    let Some(row) =
                        Self::load_custom_domain_for_update(transaction, database_backend, id)
                            .await?
                    else {
                        return Ok(OwnedDomainDelete::Gone);
                    };
                    if row.project_id != project_id || row.environment_id != environment_id {
                        return Ok(OwnedDomainDelete::Moved {
                            project_id: row.project_id,
                            environment_id: row.environment_id,
                        });
                    }
                    if row.domain.trim_end_matches('.').to_ascii_lowercase() != hostname {
                        return Ok(OwnedDomainDelete::Renamed { domain: row.domain });
                    }
                    if let Some(binding) = Self::find_delivery_binding(transaction, id).await? {
                        return Err(CustomDomainError::DeliveryBindingExists {
                            domain_id: id,
                            binding_id: binding.id,
                        });
                    }
                    let result = project_custom_domains::Entity::delete_many()
                        .filter(project_custom_domains::Column::Id.eq(id))
                        .filter(project_custom_domains::Column::ProjectId.eq(project_id))
                        .filter(project_custom_domains::Column::EnvironmentId.eq(environment_id))
                        .exec(transaction)
                        .await?;
                    Ok(if result.rows_affected == 0 {
                        OwnedDomainDelete::Gone
                    } else {
                        OwnedDomainDelete::Deleted
                    })
                })
            })
            .await
            .map_err(Self::flatten_transaction_error)?;
        info!(
            domain_id = id,
            project_id,
            environment_id,
            ?outcome,
            "deleted a custom domain only if still owned"
        );
        Ok(outcome)
    }

    pub async fn delete_custom_domain(&self, id: i32) -> Result<(), CustomDomainError> {
        info!("Deleting custom domain ID: {}", id);

        let database_backend = self.db.get_database_backend();
        self.db
            .transaction::<_, (), CustomDomainError>(|transaction| {
                Box::pin(async move {
                    // Lock first so a concurrent binding insert cannot slip in
                    // between the check and the delete and surface as a
                    // foreign-key violation (500) instead of this 409.
                    Self::load_custom_domain_for_update(transaction, database_backend, id)
                        .await?
                        .ok_or_else(|| {
                            CustomDomainError::NotFound(format!(
                                "Custom domain with ID {id} not found"
                            ))
                        })?;

                    if let Some(binding) = Self::find_delivery_binding(transaction, id).await? {
                        return Err(CustomDomainError::DeliveryBindingExists {
                            domain_id: id,
                            binding_id: binding.id,
                        });
                    }

                    let result = project_custom_domains::Entity::delete_by_id(id)
                        .exec(transaction)
                        .await?;
                    if result.rows_affected == 0 {
                        return Err(CustomDomainError::NotFound(format!(
                            "Custom domain with ID {id} not found"
                        )));
                    }
                    Ok(())
                })
            })
            .await
            .map_err(Self::flatten_transaction_error)?;

        debug!("Custom domain deleted successfully: ID {}", id);
        Ok(())
    }
}

/// What [`CustomDomainService::delete_owned_custom_domain`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedDomainDelete {
    Deleted,
    /// No row has the ID any more: it was removed already.
    Gone,
    /// The row now belongs elsewhere and was left untouched.
    Moved {
        project_id: i32,
        environment_id: i32,
    },
    /// The row now holds another hostname and was left untouched.
    Renamed {
        domain: String,
    },
}

/// Refuses a code that would only show up as wrong once a visitor is served it.
fn validate_redirect_status_code(code: i32) -> Result<(), CustomDomainError> {
    if project_custom_domains::REDIRECT_STATUS_CODES
        .iter()
        .any(|allowed| i32::from(*allowed) == code)
    {
        return Ok(());
    }
    Err(CustomDomainError::InvalidRedirectStatusCode { code })
}

/// Refuses a hostname another row holds. Call it under the hostname lock.
async fn ensure_hostname_unclaimed<C: ConnectionTrait>(
    conn: &C,
    domain: &str,
    own_id: Option<i32>,
) -> Result<(), CustomDomainError> {
    let mut holder = project_custom_domains::Entity::find().filter(
        sea_orm::sea_query::Expr::cust_with_values("LOWER(RTRIM(domain, '.')) = $1", [domain]),
    );
    if let Some(own_id) = own_id {
        holder = holder.filter(project_custom_domains::Column::Id.ne(own_id));
    }
    if holder.one(conn).await?.is_some() {
        return Err(CustomDomainError::DuplicateDomain(format!(
            "Domain {domain} already exists"
        )));
    }
    Ok(())
}

/// Losing the race for the unique index is the same refusal as losing the check.
fn duplicate_on_unique_violation(domain: &str, error: sea_orm::DbErr) -> CustomDomainError {
    match error.sql_err() {
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_)) => {
            CustomDomainError::DuplicateDomain(format!("Domain {domain} already exists"))
        }
        _ => CustomDomainError::Database(error),
    }
}

#[cfg(test)]
mod redirect_status_code_tests {
    use super::*;

    #[test]
    fn only_redirect_codes_are_accepted() {
        for code in project_custom_domains::REDIRECT_STATUS_CODES.map(i32::from) {
            assert!(validate_redirect_status_code(code).is_ok(), "{code}");
        }
        for code in [i32::MIN, -1, 0, 200, 300, 304, 404, 1000, i32::MAX] {
            let error = validate_redirect_status_code(code).unwrap_err();
            assert!(error.to_string().contains(&code.to_string()), "{error}");
        }
    }

    #[test]
    fn a_database_failure_is_not_reported_as_a_duplicate() {
        let error = duplicate_on_unique_violation(
            "app.example.test",
            sea_orm::DbErr::Custom("connection lost".to_string()),
        );
        assert!(matches!(error, CustomDomainError::Database(_)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    use temps_entities::{domains, environments, projects, upstream_config::UpstreamList};
    use temps_presets::PresetType;

    async fn test_database() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping");
                None
            }
            Err(error) => panic!("failed to create migrated test database: {error}"),
        }
    }

    async fn insert_project_environment(
        db: &Arc<sea_orm::DatabaseConnection>,
        name: &str,
    ) -> (projects::Model, environments::Model) {
        let slug = name.to_ascii_lowercase().replace(' ', "-");
        let project = projects::ActiveModel {
            name: Set(name.to_string()),
            slug: Set(slug.clone()),
            repo_name: Set(format!("{slug}-repo")),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(PresetType::Static),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(slug.clone()),
            host: Set(format!("{slug}.temps.dev")),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        (project, environment)
    }

    async fn setup_test_data(db: &Arc<sea_orm::DatabaseConnection>) -> (i32, i32) {
        // Create a test project
        let project = projects::ActiveModel {
            name: Set("Test Project".to_string()),
            slug: Set("test-project".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(PresetType::Nixpacks),
            ..Default::default()
        };
        let project = project.insert(db.as_ref()).await.unwrap();

        // Create a test environment
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("test-project".to_string()),
            host: Set("test-project.temps.dev".to_string()),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        };
        let environment = environment.insert(db.as_ref()).await.unwrap();

        (project.id, environment.id)
    }

    #[test]
    fn wellformed_domains_are_accepted() {
        for domain in [
            "example.com",
            "app.example.com",
            "deep.sub.example.co.uk",
            "*.example.com",
            "my-app-1.example.com",
            "127-0-0-1.sslip.io",
            "xn--80ak6aa92e.com",
        ] {
            assert!(
                CustomDomainService::ensure_domain_is_wellformed(domain).is_ok(),
                "{domain} should be accepted"
            );
        }
    }

    /// The stored value becomes a proxy route key and is rendered as a link in
    /// the console, so anything that is not a hostname must be refused at the
    /// write path rather than relied on to be harmless downstream.
    #[test]
    fn malformed_domains_are_rejected() {
        for domain in [
            "",
            " ",
            " example.com",
            "example.com ",
            "localhost",             // single label
            "example..com",          // empty label
            "-example.com",          // label starts with '-'
            "example-.com",          // label ends with '-'
            ".example.com",          // leading dot
            "example.com.",          // trailing dot
            "http://example.com",    // a URL, not a hostname
            "javascript:alert(1)",   // scheme
            "//evil.com",            // protocol-relative
            "example.com/path",      // path
            "exa mple.com",          // whitespace
            "*.*.example.com",       // wildcard not in leading label
            "ex*ample.com",          // interior wildcard
            "example.com:8080",      // port
            "user:pass@example.com", // credentials
        ] {
            let result = CustomDomainService::ensure_domain_is_wellformed(domain);
            assert!(
                matches!(result, Err(CustomDomainError::InvalidDomain(_))),
                "{domain:?} should be rejected, got {result:?}"
            );
        }
    }

    #[test]
    fn domain_length_limits_are_enforced() {
        let long_label = format!("{}.com", "a".repeat(64));
        assert!(CustomDomainService::ensure_domain_is_wellformed(&long_label).is_err());

        let ok_label = format!("{}.com", "a".repeat(63));
        assert!(CustomDomainService::ensure_domain_is_wellformed(&ok_label).is_ok());

        // 253 is the DNS name limit; build something comfortably past it.
        let too_long = format!("{}.com", vec!["a".repeat(50); 6].join("."));
        assert!(too_long.len() > 253);
        assert!(CustomDomainService::ensure_domain_is_wellformed(&too_long).is_err());
    }

    /// The caller is authorized against `project_id`, but `environment_id`
    /// arrives in the request body. Custom domains are read back by
    /// `environment_id` alone, so an unchecked value would let a caller attach
    /// a domain of their choosing to another project's environment.
    #[tokio::test]
    async fn create_rejects_an_environment_from_another_project() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (attacker_project_id, _) = setup_test_data(&test_db.db).await;

        // A second project with its own environment stands in for the victim.
        let victim_project = projects::ActiveModel {
            name: Set("Victim Project".to_string()),
            slug: Set("victim-project".to_string()),
            repo_name: Set("victim-repo".to_string()),
            repo_owner: Set("victim-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(PresetType::Static),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();

        let victim_env = environments::ActiveModel {
            project_id: Set(victim_project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set("victim-project-production".to_string()),
            host: Set(String::new()),
            upstreams: Set(UpstreamList::new()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();

        let result = service
            .create_custom_domain(
                attacker_project_id,
                victim_env.id,
                "attacker.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await;

        assert!(
            matches!(result, Err(CustomDomainError::InvalidDomain(_))),
            "a cross-project environment_id must be refused, got {result:?}"
        );
    }

    /// The same, end to end across two projects, on create and on rename.
    #[tokio::test]
    async fn another_projects_environment_address_is_refused_as_a_custom_domain() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (_, victim_env) = insert_project_environment(&test_db.db, "Victim Shop").await;
        let (attacker, attacker_env) =
            insert_project_environment(&test_db.db, "Attacker Shop").await;
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(victim_env.id),
            domain: Set("shop-staging.tunnel.example.com".to_string()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();

        let created = service
            .create_custom_domain(
                attacker.id,
                attacker_env.id,
                "shop-staging.tunnel.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(created, Err(CustomDomainError::DuplicateDomain(_))),
            "got {created:?}"
        );

        let own = service
            .create_custom_domain(
                attacker.id,
                attacker_env.id,
                "attacker.example.org".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let renamed = service
            .update_custom_domain(
                own.id,
                Some("SHOP-STAGING.tunnel.example.com".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(renamed, Err(CustomDomainError::DuplicateDomain(_))),
            "got {renamed:?}"
        );
    }

    #[tokio::test]
    async fn create_rejects_a_malformed_domain() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "javascript:alert(1)".to_string(),
                None,
                None,
                None,
                None,
            )
            .await;

        assert!(
            matches!(result, Err(CustomDomainError::InvalidDomain(_))),
            "a non-hostname must be refused, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_create_custom_domain() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(domain.domain, "example.com");
        assert_eq!(domain.project_id, project_id);
        assert_eq!(domain.environment_id, env_id);
        assert_eq!(domain.status, "pending");
    }

    /// Issue #478: assigning the console hostname to a project made the
    /// console unreachable — only the raw public IP could get the operator
    /// back in. Create and update must both refuse it.
    #[tokio::test]
    async fn test_console_domain_is_rejected() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let app_settings = AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            preview_domain: "apps.example.com".to_string(),
            ..Default::default()
        };
        settings::Entity::insert(settings::ActiveModel {
            id: Set(1),
            data: Set(app_settings.to_json()),
            ..sea_orm::ActiveModelBehavior::new()
        })
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(settings::Column::Id)
                .update_column(settings::Column::Data)
                .to_owned(),
        )
        .exec(test_db.db.as_ref())
        .await
        .unwrap();

        for reserved in [
            "console.example.com",
            "CONSOLE.example.com",
            "apps.example.com",
        ] {
            let result = service
                .create_custom_domain(
                    project_id,
                    env_id,
                    reserved.to_string(),
                    None,
                    None,
                    None,
                    None,
                )
                .await;

            match result {
                Err(CustomDomainError::InvalidDomain(msg)) => assert!(
                    msg.contains("reserved"),
                    "expected a reserved-domain message, got: {msg}"
                ),
                other => panic!("expected InvalidDomain for '{reserved}', got: {other:?}"),
            }
        }

        // A normal domain still works, and cannot be renamed onto the console.
        let created = service
            .create_custom_domain(
                project_id,
                env_id,
                "shop.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let result = service
            .update_custom_domain(
                created.id,
                Some("console.example.com".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(result, Err(CustomDomainError::InvalidDomain(_))),
            "renaming a domain onto the console hostname must be refused"
        );
    }

    #[tokio::test]
    async fn friendly_preview_names_route_until_a_generated_address_claims_them() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let app_settings = AppSettings {
            preview_domain: "apps.example.com".to_string(),
            ..Default::default()
        };
        settings::Entity::insert(settings::ActiveModel {
            id: Set(1),
            data: Set(app_settings.to_json()),
            ..sea_orm::ActiveModelBehavior::new()
        })
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(settings::Column::Id)
                .update_column(settings::Column::Data)
                .to_owned(),
        )
        .exec(test_db.db.as_ref())
        .await
        .unwrap();

        for below in [
            "apps.example.com",
            "*.sub.apps.example.com",
            "*.apps.example.com",
        ] {
            let result = service
                .create_custom_domain(
                    project_id,
                    env_id,
                    below.to_string(),
                    None,
                    None,
                    None,
                    None,
                )
                .await;
            assert!(
                matches!(&result, Err(CustomDomainError::InvalidDomain(msg)) if msg.contains("reserved")),
                "'{below}' must be refused on create: {result:?}"
            );
        }

        let db = test_db.db.as_ref();
        let connector = temps_entities::ingress_connectors::ActiveModel {
            name: Set("test-tunnel".into()),
            provider: Set("cloudflare_tunnel".into()),
            domain: Set("example.org".into()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        for (stored, connector) in [
            ("Stored", None),
            ("Full.Apps.Example.com.", None),
            ("Environment.Tunnel.Example.org.", Some(connector.id)),
        ] {
            temps_entities::environment_domains::ActiveModel {
                domain: Set(stored.into()),
                environment_id: Set(env_id),
                generated_by_connector_id: Set(connector),
                ..Default::default()
            }
            .insert(db)
            .await
            .unwrap();
        }
        let dep = temps_entities::deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(env_id),
            slug: Set("current-build".into()),
            state: Set("completed".into()),
            metadata: Set(Some(Default::default())),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        environments::ActiveModel {
            id: Set(env_id),
            current_deployment_id: Set(Some(dep.id)),
            ..Default::default()
        }
        .update(db)
        .await
        .unwrap();
        for host in [
            "stored.apps.example.com",
            "FULL.apps.example.com.",
            "environment.tunnel.example.org",
            "current-build.apps.example.com",
        ] {
            let result = service
                .create_custom_domain(project_id, env_id, host.into(), None, None, None, None)
                .await;
            assert!(
                matches!(result, Err(CustomDomainError::DuplicateDomain(_))),
                "{host}: {result:?}"
            );
        }
        // A later generated address takes priority without deleting the row.
        let created = service
            .create_custom_domain(
                project_id,
                env_id,
                "Api.Apps.Example.com.".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(created.domain, "api.apps.example.com");
        temps_entities::environment_domains::ActiveModel {
            domain: Set("API".into()),
            environment_id: Set(env_id),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        let info = service.get_domain_with_info(created.clone()).await.unwrap();
        assert_eq!(info.custom_domain.status, "hostname_conflict");
        assert!(info
            .custom_domain
            .message
            .as_deref()
            .is_some_and(|m| m.contains("Rename or delete")));
        let result = service
            .update_custom_domain(
                created.id,
                Some("test-project.apps.example.com".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(result, Err(CustomDomainError::DuplicateDomain(_))),
            "renaming onto a generated name must be refused: {result:?}"
        );
    }

    /// The console takes the name after the claim's first check and before it
    /// holds the hostname lock.
    #[tokio::test]
    async fn a_name_the_console_takes_meanwhile_is_refused() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let host = "console.create-race.example.com";
        let create = |host: &str| {
            service.create_custom_domain(
                project_id,
                env_id,
                host.to_string(),
                None,
                None,
                None,
                None,
            )
        };

        let result =
            temps_test_utils::claim_while_console_moves_to(test_db.db.as_ref(), host, create(host))
                .await
                .expect("drive the race");
        assert!(
            matches!(&result, Err(CustomDomainError::InvalidDomain(msg)) if msg.contains("reserved")),
            "{result:?}"
        );

        // A rename onto such a name is a claim too.
        let stored = create("shop.rename-race.example.com")
            .await
            .expect("create a domain to rename");
        let host = "console.rename-race.example.com";
        let result = temps_test_utils::claim_while_console_moves_to(
            test_db.db.as_ref(),
            host,
            service.update_custom_domain(
                stored.id,
                Some(host.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("drive the race");
        assert!(
            matches!(&result, Err(CustomDomainError::InvalidDomain(msg)) if msg.contains("reserved")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn test_create_duplicate_domain_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create first domain
        service
            .create_custom_domain(
                project_id,
                env_id,
                "duplicate.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Try to create duplicate
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "duplicate.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::DuplicateDomain(_) => {}
            _ => panic!("Expected DuplicateDomain error"),
        }
    }

    #[tokio::test]
    async fn test_get_custom_domain() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let created = service
            .create_custom_domain(
                project_id,
                env_id,
                "get-test.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let retrieved = service
            .get_custom_domain(created.id)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(retrieved.id, created.id);
        assert_eq!(retrieved.domain, "get-test.com");
    }

    #[tokio::test]
    async fn test_get_custom_domain_by_domain() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        service
            .create_custom_domain(
                project_id,
                env_id,
                "find-by-domain.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let found = service
            .get_custom_domain_by_domain("find-by-domain.com")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(found.domain, "find-by-domain.com");
    }

    #[tokio::test]
    async fn test_reassign_custom_domain_valid_target_moves_route_and_preserves_certificate() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (source_project_id, source_environment_id) = setup_test_data(&test_db.db).await;

        let (target_project, target_environment) =
            insert_project_environment(&test_db.db, "Target Project").await;
        let certificate = domains::ActiveModel {
            domain: Set("move.example.com".to_string()),
            status: Set("active".to_string()),
            verification_method: Set("http-01".to_string()),
            is_wildcard: Set(false),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        let custom_domain = service
            .create_custom_domain(
                source_project_id,
                source_environment_id,
                "move.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        service
            .link_certificate(custom_domain.id, certificate.id)
            .await
            .unwrap();

        let moved = service
            .reassign_custom_domain(
                custom_domain.id,
                source_project_id,
                target_project.id,
                target_environment.id,
            )
            .await
            .unwrap();

        assert_eq!(moved.project_id, target_project.id);
        assert_eq!(moved.environment_id, target_environment.id);
        assert_eq!(moved.certificate_id, Some(certificate.id));
        assert_eq!(moved.domain, "move.example.com");
        assert_eq!(moved.status, "active");
    }

    #[tokio::test]
    async fn test_reassign_custom_domain_missing_domain_returns_not_found() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (source_project_id, _) = setup_test_data(&test_db.db).await;
        let (target_project, target_environment) =
            insert_project_environment(&test_db.db, "Missing Domain Target").await;

        let result = service
            .reassign_custom_domain(
                i32::MAX,
                source_project_id,
                target_project.id,
                target_environment.id,
            )
            .await;

        assert!(matches!(
            result,
            Err(CustomDomainError::NotFound(message))
                if message.contains(&i32::MAX.to_string())
        ));
    }

    #[tokio::test]
    async fn test_validate_reassignment_hides_foreign_domain_and_environment_ownership() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (source_project_id, source_environment_id) = setup_test_data(&test_db.db).await;
        let (foreign_project, foreign_environment) =
            insert_project_environment(&test_db.db, "Foreign Assignment").await;
        let custom_domain = service
            .create_custom_domain(
                source_project_id,
                source_environment_id,
                "scoped-assignment.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let foreign_domain = service
            .validate_reassignment(
                custom_domain.id,
                foreign_project.id,
                foreign_project.id,
                foreign_environment.id,
            )
            .await;
        let missing_domain = service
            .validate_reassignment(
                i32::MAX,
                foreign_project.id,
                foreign_project.id,
                foreign_environment.id,
            )
            .await;
        assert!(matches!(
            foreign_domain,
            Err(CustomDomainError::NotFound(_))
        ));
        assert!(matches!(
            missing_domain,
            Err(CustomDomainError::NotFound(_))
        ));

        let foreign_environment_result = service
            .validate_reassignment(
                custom_domain.id,
                source_project_id,
                source_project_id,
                foreign_environment.id,
            )
            .await;
        let missing_environment_result = service
            .validate_reassignment(
                custom_domain.id,
                source_project_id,
                source_project_id,
                i32::MAX,
            )
            .await;
        assert!(matches!(
            foreign_environment_result,
            Err(CustomDomainError::NotFound(_))
        ));
        assert!(matches!(
            missing_environment_result,
            Err(CustomDomainError::NotFound(_))
        ));

        let persisted = service
            .get_custom_domain(custom_domain.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.project_id, source_project_id);
        assert_eq!(persisted.environment_id, source_environment_id);
    }

    #[tokio::test]
    async fn test_reassign_custom_domain_missing_or_deleted_target_returns_not_found_without_mutation(
    ) {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (source_project_id, source_environment_id) = setup_test_data(&test_db.db).await;
        let (target_project, target_environment) =
            insert_project_environment(&test_db.db, "Deleted Target").await;
        let custom_domain = service
            .create_custom_domain(
                source_project_id,
                source_environment_id,
                "rollback-target.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        for target_environment_id in [i32::MAX, target_environment.id] {
            if target_environment_id == target_environment.id {
                let mut deleted_environment = target_environment.clone().into_active_model();
                deleted_environment.deleted_at = Set(Some(chrono::Utc::now()));
                deleted_environment
                    .update(test_db.db.as_ref())
                    .await
                    .unwrap();
            }

            let result = service
                .reassign_custom_domain(
                    custom_domain.id,
                    source_project_id,
                    target_project.id,
                    target_environment_id,
                )
                .await;

            assert!(matches!(
                result,
                Err(CustomDomainError::NotFound(message))
                    if message.contains(&target_environment_id.to_string())
            ));
            let persisted = service
                .get_custom_domain(custom_domain.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(persisted.project_id, source_project_id);
            assert_eq!(persisted.environment_id, source_environment_id);
        }
    }

    #[tokio::test]
    async fn test_reassign_custom_domain_wrong_target_project_returns_not_found_without_mutation() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (source_project_id, source_environment_id) = setup_test_data(&test_db.db).await;
        let (actual_target_project, target_environment) =
            insert_project_environment(&test_db.db, "Actual Target").await;
        let (wrong_target_project, _) =
            insert_project_environment(&test_db.db, "Wrong Target").await;
        let custom_domain = service
            .create_custom_domain(
                source_project_id,
                source_environment_id,
                "wrong-project.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let result = service
            .reassign_custom_domain(
                custom_domain.id,
                source_project_id,
                wrong_target_project.id,
                target_environment.id,
            )
            .await;

        assert!(matches!(
            result,
            Err(CustomDomainError::NotFound(message))
                if message.contains(&target_environment.id.to_string())
                    && message.contains(&wrong_target_project.id.to_string())
        ));
        assert_ne!(actual_target_project.id, wrong_target_project.id);
        let persisted = service
            .get_custom_domain(custom_domain.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.project_id, source_project_id);
        assert_eq!(persisted.environment_id, source_environment_id);
    }

    #[tokio::test]
    async fn test_reassign_custom_domain_stale_source_returns_not_found_without_mutation() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (source_project_id, source_environment_id) = setup_test_data(&test_db.db).await;
        let (target_project, target_environment) =
            insert_project_environment(&test_db.db, "Stale Target").await;
        let custom_domain = service
            .create_custom_domain(
                source_project_id,
                source_environment_id,
                "stale.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        service
            .reassign_custom_domain(
                custom_domain.id,
                source_project_id,
                target_project.id,
                target_environment.id,
            )
            .await
            .unwrap();

        let stale_retry = service
            .reassign_custom_domain(
                custom_domain.id,
                source_project_id,
                target_project.id,
                target_environment.id,
            )
            .await;
        assert!(matches!(
            stale_retry,
            Err(CustomDomainError::NotFound(message))
                if message.contains(&custom_domain.id.to_string())
                    && message.contains(&source_project_id.to_string())
        ));
        let persisted = service
            .get_custom_domain(custom_domain.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.project_id, target_project.id);
        assert_eq!(persisted.environment_id, target_environment.id);
    }

    #[tokio::test]
    async fn test_get_visible_custom_domain_by_hostname_inaccessible_and_missing_are_indistinguishable(
    ) {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (owner_project_id, owner_environment_id) = setup_test_data(&test_db.db).await;
        let custom_domain = service
            .create_custom_domain(
                owner_project_id,
                owner_environment_id,
                "private.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let inaccessible = service
            .get_visible_custom_domain_by_hostname("private.example.com", &[owner_project_id])
            .await
            .unwrap();
        let missing = service
            .get_visible_custom_domain_by_hostname("missing.example.com", &[owner_project_id])
            .await
            .unwrap();

        assert_eq!(inaccessible, missing);
        assert!(inaccessible.is_none());

        let accessible = service
            .get_visible_custom_domain_by_hostname("PRIVATE.EXAMPLE.COM.", &[])
            .await
            .unwrap();
        assert_eq!(accessible.map(|domain| domain.id), Some(custom_domain.id));
    }

    #[tokio::test]
    async fn a_missing_project_is_project_not_found_for_list_and_create() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (_project_id, env_id) = setup_test_data(&test_db.db).await;

        let listed = service.list_custom_domains_for_project(999_999).await;
        assert!(
            matches!(
                listed,
                Err(CustomDomainError::ProjectNotFound {
                    project_id: 999_999
                })
            ),
            "{listed:?}"
        );

        let created = service
            .create_custom_domain(
                999_999,
                env_id,
                "missing-project.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await;
        assert!(
            matches!(
                created,
                Err(CustomDomainError::ProjectNotFound {
                    project_id: 999_999
                })
            ),
            "{created:?}"
        );
    }

    #[tokio::test]
    async fn test_list_custom_domains_for_project() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create multiple domains
        service
            .create_custom_domain(
                project_id,
                env_id,
                "domain1.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        service
            .create_custom_domain(
                project_id,
                env_id,
                "domain2.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let domains = service
            .list_custom_domains_for_project(project_id)
            .await
            .unwrap();

        assert_eq!(domains.len(), 2);
    }

    #[tokio::test]
    async fn test_list_custom_domains_for_environment() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        service
            .create_custom_domain(
                project_id,
                env_id,
                "env-domain.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let domains = service
            .list_custom_domains_for_environment(env_id)
            .await
            .unwrap();

        assert_eq!(domains.len(), 1);
        assert_eq!(domains[0].domain, "env-domain.com");
    }

    #[tokio::test]
    async fn test_update_custom_domain() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "update-test.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let updated = service
            .update_custom_domain(
                domain.id,
                Some("updated-domain.com".to_string()),
                None,
                Some("https://redirect.com".to_string()),
                Some(Some(301)),
                Some("main".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(updated.domain, "updated-domain.com");
        assert_eq!(
            updated.redirect_to,
            Some("https://redirect.com".to_string())
        );
        assert_eq!(updated.status_code, Some(301));
        assert_eq!(updated.branch, Some("main".to_string()));
    }

    #[tokio::test]
    async fn test_update_domain_to_duplicate_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create two domains
        service
            .create_custom_domain(
                project_id,
                env_id,
                "existing.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let domain2 = service
            .create_custom_domain(
                project_id,
                env_id,
                "another.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Try to update domain2 to duplicate domain1's name
        let result = service
            .update_custom_domain(
                domain2.id,
                Some("existing.com".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::DuplicateDomain(_) => {}
            _ => panic!("Expected DuplicateDomain error"),
        }
    }

    #[tokio::test]
    async fn test_update_custom_domain_status() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "status-test.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let updated = service
            .update_custom_domain_status(
                domain.id,
                "active".to_string(),
                Some("Successfully configured".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(updated.status, "active");
        assert_eq!(updated.message, Some("Successfully configured".to_string()));
    }

    #[tokio::test]
    async fn test_link_certificate() {
        // Note: This test would require creating a domain in the domains table first
        // which is outside the scope of this service's tests.
        // The link_certificate method is tested via integration tests instead.
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "cert-test.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Verify domain was created with null certificate
        assert_eq!(domain.certificate_id, None);
        assert_eq!(domain.status, "pending");
    }

    #[tokio::test]
    async fn test_delete_custom_domain() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "delete-test.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        service.delete_custom_domain(domain.id).await.unwrap();

        let result = service.get_custom_domain(domain.id).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_delete_nonexistent_domain_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());

        let result = service.delete_custom_domain(99999).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::NotFound(_) => {}
            _ => panic!("Expected NotFound error"),
        }
    }

    // ==================== Redirect Validation Tests ====================

    #[tokio::test]
    async fn test_create_domain_with_valid_redirect() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Valid redirect to external domain
        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "source.example.com".to_string(),
                Some("https://target.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(domain.domain, "source.example.com");
        assert_eq!(
            domain.redirect_to,
            Some("https://target.example.com".to_string())
        );
        assert_eq!(domain.status_code, Some(301));
    }

    #[tokio::test]
    async fn test_create_domain_with_redirect_without_scheme_normalizes_to_https() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Redirect URL without scheme should be normalized to https://
        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "www.example.com".to_string(),
                Some("example.com".to_string()), // No https:// prefix
                Some(301),
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(domain.domain, "www.example.com");
        // Should be normalized to include https:// scheme
        assert_eq!(domain.redirect_to, Some("https://example.com".to_string()));
        assert_eq!(domain.status_code, Some(301));
    }

    #[tokio::test]
    async fn test_normalize_redirect_url() {
        // Test without scheme - should add https://
        assert_eq!(
            CustomDomainService::normalize_redirect_url("example.com"),
            "https://example.com"
        );

        // Test with https:// - should remain unchanged
        assert_eq!(
            CustomDomainService::normalize_redirect_url("https://example.com"),
            "https://example.com"
        );

        // Test with http:// - should remain unchanged
        assert_eq!(
            CustomDomainService::normalize_redirect_url("http://example.com"),
            "http://example.com"
        );

        // Test with whitespace - should trim and add https://
        assert_eq!(
            CustomDomainService::normalize_redirect_url("  example.com  "),
            "https://example.com"
        );

        // Test with path - should add https://
        assert_eq!(
            CustomDomainService::normalize_redirect_url("example.com/path"),
            "https://example.com/path"
        );
    }

    #[tokio::test]
    async fn test_create_domain_with_self_redirect_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Self-redirect should fail
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "self-redirect.example.com".to_string(),
                Some("https://self-redirect.example.com/path".to_string()),
                Some(301),
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::CircularRedirect(msg) => {
                assert!(msg.contains("cannot redirect to itself"));
            }
            e => panic!("Expected CircularRedirect error, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_create_domain_with_circular_redirect_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create first domain: A -> B
        service
            .create_custom_domain(
                project_id,
                env_id,
                "domain-a.example.com".to_string(),
                Some("https://domain-b.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await
            .unwrap();

        // Try to create second domain: B -> A (creates circular redirect)
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "domain-b.example.com".to_string(),
                Some("https://domain-a.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::CircularRedirect(msg) => {
                assert!(msg.contains("Circular redirect detected"));
            }
            e => panic!("Expected CircularRedirect error, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_create_domain_with_three_hop_circular_redirect_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create chain: A -> B -> C
        service
            .create_custom_domain(
                project_id,
                env_id,
                "chain-a.example.com".to_string(),
                Some("https://chain-b.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await
            .unwrap();

        service
            .create_custom_domain(
                project_id,
                env_id,
                "chain-b.example.com".to_string(),
                Some("https://chain-c.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await
            .unwrap();

        // Try to create C -> A (creates circular redirect: A -> B -> C -> A)
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "chain-c.example.com".to_string(),
                Some("https://chain-a.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::CircularRedirect(msg) => {
                assert!(msg.contains("Circular redirect detected"));
            }
            e => panic!("Expected CircularRedirect error, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_create_domain_with_private_ip_redirect_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Redirect to private IP should fail
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "ssrf-test.example.com".to_string(),
                Some("http://192.168.1.1".to_string()),
                Some(301),
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::InvalidRedirectUrl(msg) => {
                assert!(msg.contains("Private IP addresses are not allowed"));
            }
            e => panic!("Expected InvalidRedirectUrl error, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_create_domain_with_localhost_redirect_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Redirect to localhost should fail
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "localhost-test.example.com".to_string(),
                Some("http://127.0.0.1:8080".to_string()),
                Some(301),
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::InvalidRedirectUrl(msg) => {
                assert!(msg.contains("Loopback addresses are not allowed"));
            }
            e => panic!("Expected InvalidRedirectUrl error, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_create_domain_with_cloud_metadata_redirect_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Redirect to cloud metadata service should fail
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "metadata-test.example.com".to_string(),
                Some("http://169.254.169.254/latest/meta-data".to_string()),
                Some(301),
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::InvalidRedirectUrl(msg) => {
                assert!(msg.contains("Cloud metadata service access is not allowed"));
            }
            e => panic!("Expected InvalidRedirectUrl error, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_create_domain_with_invalid_scheme_redirect_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Redirect with invalid scheme should fail
        let result = service
            .create_custom_domain(
                project_id,
                env_id,
                "ftp-test.example.com".to_string(),
                Some("ftp://ftp.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::InvalidRedirectUrl(msg) => {
                assert!(msg.contains("the 'ftp' scheme is not supported"), "{msg}");
            }
            e => panic!("Expected InvalidRedirectUrl error, got: {:?}", e),
        }
    }

    /// #2103: `javascript:alert(1)` used to be read as host `javascript` with
    /// an invalid port, and the error blamed the port.
    #[test]
    fn a_schemed_redirect_without_slashes_keeps_its_scheme() {
        assert_eq!(
            CustomDomainService::redirect_scheme("javascript:alert(1)"),
            Some("javascript")
        );
        assert_eq!(
            CustomDomainService::redirect_scheme("mailto:ops@example.com"),
            Some("mailto")
        );
        assert_eq!(
            CustomDomainService::redirect_scheme("example.com:8080/x"),
            None
        );
        assert_eq!(CustomDomainService::redirect_scheme("localhost:3000"), None);
        assert_eq!(CustomDomainService::redirect_scheme("example.com"), None);
        assert_eq!(
            CustomDomainService::normalize_redirect_url("target.example.com"),
            "https://target.example.com"
        );
    }

    #[tokio::test]
    async fn a_javascript_redirect_is_refused_for_its_scheme() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let error = service
            .create_custom_domain(
                project_id,
                env_id,
                "js-test.example.com".to_string(),
                Some("javascript:alert(1)".to_string()),
                None,
                None,
                None,
            )
            .await
            .expect_err("only http and https redirect");
        let CustomDomainError::InvalidRedirectUrl(message) = error else {
            panic!("expected InvalidRedirectUrl, got {error:?}");
        };
        assert!(
            message.contains("the 'javascript' scheme is not supported"),
            "{message}"
        );
        // Not mistaken for a host with a port ("javascript" : "alert(1)").
        assert!(!message.contains(" port"), "{message}");
    }

    /// #2103: a status code needs a redirect, can be cleared with null, and
    /// goes away with the redirect it belongs to.
    #[tokio::test]
    async fn a_status_code_needs_a_redirect_and_clears_with_null_or_with_it() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        let alone = service
            .create_custom_domain(
                project_id,
                env_id,
                "r3.example.com".to_string(),
                None,
                Some(301),
                None,
                None,
            )
            .await;
        assert!(
            matches!(alone, Err(CustomDomainError::StatusCodeWithoutRedirect { ref domain, code: 301 }) if domain == "r3.example.com"),
            "{alone:?}"
        );

        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "r1.example.com".to_string(),
                Some("https://target.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await
            .expect("a redirect with its status code");
        let update = |redirect: Option<&str>, status: Option<Option<i32>>| {
            service.update_custom_domain(
                domain.id,
                None,
                None,
                redirect.map(str::to_string),
                status,
                None,
                None,
                None,
                None,
                None,
            )
        };

        // `"status_code": null` clears it and keeps the redirect.
        let cleared = update(None, Some(None)).await.expect("null clears");
        assert_eq!(cleared.status_code, None);
        assert_eq!(
            cleared.redirect_to.as_deref(),
            Some("https://target.example.com")
        );

        // Clearing the redirect takes its status code with it.
        update(None, Some(Some(308))).await.expect("set again");
        let unredirected = update(Some(""), None).await.expect("clear the redirect");
        assert_eq!(unredirected.redirect_to, None);
        assert_eq!(unredirected.status_code, None);

        // And a status code alone is refused on update too.
        let refused = update(None, Some(Some(301))).await;
        assert!(
            matches!(
                refused,
                Err(CustomDomainError::StatusCodeWithoutRedirect { .. })
            ),
            "{refused:?}"
        );
    }

    /// #2505: a redirect that is kept is checked against the new name, so a
    /// rename cannot make a domain redirect to itself or close a loop.
    #[tokio::test]
    async fn a_rename_cannot_turn_a_kept_redirect_into_a_loop() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let create = |domain: &str, target: &str| {
            service.create_custom_domain(
                project_id,
                env_id,
                domain.to_string(),
                Some(target.to_string()),
                None,
                None,
                None,
            )
        };
        let first = create("old.example.com", "https://new.example.com")
            .await
            .expect("a redirect without a status code");
        assert_eq!(first.status_code, None);
        create("a.example.com", "https://b.example.com")
            .await
            .expect("a redirect");
        let second = create("c.example.com", "https://a.example.com")
            .await
            .expect("a chain");
        let rename = |id: i32, to: &str| {
            service.update_custom_domain(
                id,
                Some(to.to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        };

        for (id, to) in [(first.id, "new.example.com"), (second.id, "b.example.com")] {
            let refused = rename(id, to).await;
            assert!(
                matches!(refused, Err(CustomDomainError::CircularRedirect(_))),
                "{to}: {refused:?}"
            );
        }
        let renamed = rename(first.id, "older.example.com")
            .await
            .expect("a rename that makes no loop");
        assert_eq!(
            renamed.redirect_to.as_deref(),
            Some("https://new.example.com")
        );
    }

    /// A wildcard answers every name one label under it, so a chain can come
    /// back to it through a name no row spells out, in either order of saving.
    #[tokio::test]
    async fn a_wildcard_cannot_close_a_redirect_loop() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let create = |domain: &str, target: &str| {
            service.create_custom_domain(
                project_id,
                env_id,
                domain.to_string(),
                Some(target.to_string()),
                None,
                None,
                None,
            )
        };

        create("*.alpha.example.com", "https://bridge.example.net")
            .await
            .expect("a wildcard redirect");
        let refused = create("bridge.example.net", "https://shop.alpha.example.com").await;
        assert!(
            matches!(&refused, Err(CustomDomainError::CircularRedirect(msg)) if msg.contains("Circular redirect detected")),
            "{refused:?}"
        );

        create("gate.example.org", "https://shop.beta.example.com")
            .await
            .expect("a redirect");
        let refused = create("*.beta.example.com", "https://gate.example.org").await;
        assert!(
            matches!(&refused, Err(CustomDomainError::CircularRedirect(_))),
            "{refused:?}"
        );

        // Its own target is served, not redirected, and a name with a row of
        // its own is not the wildcard's.
        create("*.gamma.example.com", "https://www.gamma.example.com")
            .await
            .expect("a wildcard to a name under it");
        create("shop.delta.example.com", "https://elsewhere.example.net")
            .await
            .expect("a redirect");
        create("*.delta.example.com", "https://hub.example.net")
            .await
            .expect("a wildcard");
        create("hub.example.net", "https://shop.delta.example.com")
            .await
            .expect("a chain that leaves through the name's own row");

        // An environment's own address answers before the wildcard, in
        // either order of saving.
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(env_id),
            domain: Set("shop.epsilon.example.com".to_string()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        create("*.epsilon.example.com", "https://relay.example.net")
            .await
            .expect("a wildcard");
        create("relay.example.net", "https://shop.epsilon.example.com")
            .await
            .expect("a chain that ends at an environment address");
        create("relay.example.org", "https://shop.zeta.example.com")
            .await
            .expect("a redirect");
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(env_id),
            domain: Set("shop.zeta.example.com".to_string()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        create("*.zeta.example.com", "https://relay.example.org")
            .await
            .expect("a wildcard whose chain ends at an environment address");

        // Stored with capitals and a trailing dot, it is the same address.
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(env_id),
            domain: Set("Shop.Eta.Example.com.".to_string()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        create("*.eta.example.com", "https://link.example.net")
            .await
            .expect("a wildcard");
        create("link.example.net", "https://shop.eta.example.com")
            .await
            .expect("a chain that ends at an address stored as it was typed");

        // A deleted environment serves nothing, so the wildcard answers its
        // address and the chain comes back.
        let deleted = environments::ActiveModel {
            project_id: Set(project_id),
            name: Set("removed".to_string()),
            slug: Set("removed".to_string()),
            subdomain: Set("removed-env".to_string()),
            host: Set("removed-env.temps.dev".to_string()),
            upstreams: Set(UpstreamList::default()),
            deleted_at: Set(Some(chrono::Utc::now())),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(deleted.id),
            domain: Set("shop.theta.example.com".to_string()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        create("*.theta.example.com", "https://hop.example.net")
            .await
            .expect("a wildcard");
        let refused = create("hop.example.net", "https://shop.theta.example.com").await;
        assert!(
            matches!(&refused, Err(CustomDomainError::CircularRedirect(_))),
            "{refused:?}"
        );

        // A trailing dot on the target names the same host.
        create("*.iota.example.com", "https://span.example.net")
            .await
            .expect("a wildcard");
        let refused = create("span.example.net", "https://shop.iota.example.com./").await;
        assert!(
            matches!(&refused, Err(CustomDomainError::CircularRedirect(_))),
            "{refused:?}"
        );

        // An environment address answers before a custom-domain row of the
        // same name, which the route table skips.
        create("shop.example.org", "https://host.kappa.example.com")
            .await
            .expect("a redirect");
        temps_entities::environment_domains::ActiveModel {
            environment_id: Set(env_id),
            domain: Set("shop.example.org".to_string()),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        create("*.kappa.example.com", "https://shop.example.org")
            .await
            .expect("a chain that ends at the environment holding the name");

        // A deleted environment's custom domains route nothing.
        let staging = environments::ActiveModel {
            project_id: Set(project_id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            subdomain: Set("staging-env".to_string()),
            host: Set("staging-env.temps.dev".to_string()),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        service
            .create_custom_domain(
                project_id,
                staging.id,
                "*.lambda.example.com".to_string(),
                Some("https://pass.example.net".to_string()),
                None,
                None,
                None,
            )
            .await
            .expect("a wildcard on staging");
        let mut removed: environments::ActiveModel = staging.into();
        removed.deleted_at = Set(Some(chrono::Utc::now()));
        removed.update(test_db.db.as_ref()).await.unwrap();
        create("pass.example.net", "https://shop.lambda.example.com")
            .await
            .expect("a chain through a deleted environment's wildcard");
    }

    /// #2103: `service_name` routes to a Compose service; other projects have
    /// none, so it is refused instead of stored and ignored.
    #[tokio::test]
    async fn a_service_name_is_only_accepted_on_a_compose_project() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let create = |host: &str| {
            service.create_custom_domain(
                project_id,
                env_id,
                host.to_string(),
                None,
                None,
                None,
                Some("web".to_string()),
            )
        };
        let refused = create("svc.example.com").await;
        assert!(
            matches!(refused, Err(CustomDomainError::ServiceNameRequiresCompose { project_id: id, ref service_name, .. }) if id == project_id && service_name == "web"),
            "{refused:?}"
        );

        let mut project: temps_entities::projects::ActiveModel =
            temps_entities::projects::Entity::find_by_id(project_id)
                .one(test_db.db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .into();
        project.preset = Set(PresetType::DockerCompose);
        project.update(test_db.db.as_ref()).await.unwrap();
        let created = create("svc.example.com")
            .await
            .expect("a Compose project has services");
        assert_eq!(created.service_name.as_deref(), Some("web"));
    }

    #[tokio::test]
    async fn test_update_domain_redirect_to_circular_fails() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create two domains: A -> B (no redirect yet)
        let _domain_a = service
            .create_custom_domain(
                project_id,
                env_id,
                "update-a.example.com".to_string(),
                Some("https://update-b.example.com".to_string()),
                Some(301),
                None,
                None,
            )
            .await
            .unwrap();

        let domain_b = service
            .create_custom_domain(
                project_id,
                env_id,
                "update-b.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Try to update B to redirect to A (creates circular redirect)
        let result = service
            .update_custom_domain(
                domain_b.id,
                None,
                None,
                Some("https://update-a.example.com".to_string()),
                Some(Some(301)),
                None,
                None,
                None,
                None,
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            CustomDomainError::CircularRedirect(msg) => {
                assert!(msg.contains("Circular redirect detected"));
            }
            e => panic!("Expected CircularRedirect error, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_update_domain_redirect_to_valid_succeeds() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create domain without redirect
        let domain = service
            .create_custom_domain(
                project_id,
                env_id,
                "update-valid.example.com".to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Update to add valid redirect
        let updated = service
            .update_custom_domain(
                domain.id,
                None,
                None,
                Some("https://new-target.example.com".to_string()),
                Some(Some(301)),
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            updated.redirect_to,
            Some("https://new-target.example.com".to_string())
        );
        assert_eq!(updated.status_code, Some(301));
    }

    #[tokio::test]
    async fn test_redirect_chain_max_depth_prevents_loops() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;

        // Create a chain of 5 domains: 0 -> 1 -> 2 -> 3 -> 4
        for i in 0..5 {
            let domain = format!("depth-{}.example.com", i);
            let redirect = if i < 4 {
                Some(format!("https://depth-{}.example.com", i + 1))
            } else {
                None
            };
            // A status code belongs to a redirect (#2103).
            let status_code = redirect.is_some().then_some(301);

            service
                .create_custom_domain(
                    project_id,
                    env_id,
                    domain,
                    redirect,
                    status_code,
                    None,
                    None,
                )
                .await
                .unwrap();
        }

        // Try to make depth-4 redirect back to depth-0 (creates circular loop)
        let domain_4 = service
            .get_custom_domain_by_domain("depth-4.example.com")
            .await
            .unwrap()
            .unwrap();

        let circular_result = service
            .update_custom_domain(
                domain_4.id,
                None,
                None,
                Some("https://depth-0.example.com".to_string()),
                Some(Some(301)),
                None,
                None,
                None,
                None,
                None,
            )
            .await;

        // Should fail because it creates a circular redirect
        assert!(circular_result.is_err());
        match circular_result.unwrap_err() {
            CustomDomainError::CircularRedirect(msg) => {
                assert!(msg.contains("Circular redirect detected"));
            }
            e => panic!("Expected CircularRedirect error, got: {:?}", e),
        }
    }

    /// Attach a CDN/DNS delivery binding to `custom_domain`, the way the
    /// delivery service does once DNS has been written for it.
    async fn insert_delivery_binding(
        db: &Arc<sea_orm::DatabaseConnection>,
        custom_domain: &project_custom_domains::Model,
    ) -> domain_delivery_bindings::Model {
        let provider = temps_entities::dns_providers::ActiveModel {
            name: Set(format!("Manual {}", custom_domain.id)),
            provider_type: Set("manual".into()),
            credentials: Set("{}".into()),
            is_active: Set(true),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let profile = temps_entities::delivery_profiles::ActiveModel {
            name: Set(format!("Direct {}", custom_domain.id)),
            provider_kind: Set("direct".into()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        domain_delivery_bindings::ActiveModel {
            hostname: Set(custom_domain.domain.clone()),
            project_id: Set(custom_domain.project_id),
            environment_id: Set(custom_domain.environment_id),
            custom_domain_id: Set(custom_domain.id),
            profile_id: Set(profile.id),
            profile_source: Set("project".into()),
            dns_provider_id: Set(provider.id),
            zone: Set("example.com".into()),
            origin_target: Set("203.0.113.10".into()),
            record_type: Set("A".into()),
            proxied: Set(false),
            status: Set("dns_configured".into()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap()
    }

    async fn create_domain(
        service: &CustomDomainService,
        project_id: i32,
        environment_id: i32,
        hostname: &str,
    ) -> project_custom_domains::Model {
        service
            .create_custom_domain(
                project_id,
                environment_id,
                hostname.to_string(),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap()
    }

    fn assert_blocked_by_binding(
        error: CustomDomainError,
        expected_operation: &str,
        domain: &project_custom_domains::Model,
        binding: &domain_delivery_bindings::Model,
    ) {
        match &error {
            CustomDomainError::DeliveryBindingBlocksChange {
                operation,
                domain_id,
                hostname,
                binding_id,
            } => {
                assert_eq!(*operation, expected_operation);
                assert_eq!(*domain_id, domain.id);
                assert_eq!(hostname, &domain.domain);
                assert_eq!(*binding_id, binding.id);
            }
            other => panic!("expected DeliveryBindingBlocksChange, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains(&domain.domain), "{message}");
        assert!(message.contains(&binding.id.to_string()), "{message}");
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_reassign_bound_custom_domain_is_refused_without_mutation() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (source_project_id, source_environment_id) = setup_test_data(&test_db.db).await;
        let (target_project, target_environment) =
            insert_project_environment(&test_db.db, "Bound Target").await;
        let domain = create_domain(
            &service,
            source_project_id,
            source_environment_id,
            "bound-move.example.com",
        )
        .await;
        let binding = insert_delivery_binding(&test_db.db, &domain).await;

        let error = service
            .reassign_custom_domain(
                domain.id,
                source_project_id,
                target_project.id,
                target_environment.id,
            )
            .await
            .expect_err("a domain with delivery must not change project");
        assert_blocked_by_binding(error, "reassign", &domain, &binding);

        let unchanged = service.get_custom_domain(domain.id).await.unwrap().unwrap();
        assert_eq!(unchanged.project_id, source_project_id);
        assert_eq!(unchanged.environment_id, source_environment_id);
    }

    #[tokio::test]
    async fn test_rename_bound_custom_domain_is_refused_but_other_fields_update() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let domain = create_domain(&service, project_id, env_id, "bound-rename.example.com").await;
        let binding = insert_delivery_binding(&test_db.db, &domain).await;

        let error = service
            .update_custom_domain(
                domain.id,
                Some("renamed.example.com".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("a domain with delivery must not be renamed");
        assert_blocked_by_binding(error, "rename", &domain, &binding);
        let unchanged = service.get_custom_domain(domain.id).await.unwrap().unwrap();
        assert_eq!(unchanged.domain, "bound-rename.example.com");

        // Re-sending the current hostname and environment alongside an
        // unrelated field is not a rename and must still succeed.
        let updated = service
            .update_custom_domain(
                domain.id,
                Some(domain.domain.clone()),
                Some(env_id),
                None,
                None,
                Some("main".to_string()),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(updated.branch.as_deref(), Some("main"));
        assert_eq!(updated.domain, domain.domain);
    }

    #[tokio::test]
    async fn test_change_environment_of_bound_custom_domain_is_refused() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let second_env = environments::ActiveModel {
            project_id: Set(project_id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            subdomain: Set("test-project-staging".to_string()),
            host: Set("test-project-staging.temps.dev".to_string()),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        let domain = create_domain(&service, project_id, env_id, "bound-env.example.com").await;
        let binding = insert_delivery_binding(&test_db.db, &domain).await;

        let error = service
            .update_custom_domain(
                domain.id,
                None,
                Some(second_env.id),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("a domain with delivery must not change environment");
        assert_blocked_by_binding(error, "change the environment of", &domain, &binding);
        let unchanged = service.get_custom_domain(domain.id).await.unwrap().unwrap();
        assert_eq!(unchanged.environment_id, env_id);
    }

    #[tokio::test]
    async fn test_unbound_custom_domain_can_be_renamed_moved_and_deleted() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let second_env = environments::ActiveModel {
            project_id: Set(project_id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            subdomain: Set("test-project-staging".to_string()),
            host: Set("test-project-staging.temps.dev".to_string()),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
        let (target_project, target_environment) =
            insert_project_environment(&test_db.db, "Unbound Target").await;
        let domain = create_domain(&service, project_id, env_id, "unbound.example.com").await;

        let renamed = service
            .update_custom_domain(
                domain.id,
                Some("unbound-renamed.example.com".to_string()),
                Some(second_env.id),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(renamed.domain, "unbound-renamed.example.com");
        assert_eq!(renamed.environment_id, second_env.id);

        let moved = service
            .reassign_custom_domain(
                domain.id,
                project_id,
                target_project.id,
                target_environment.id,
            )
            .await
            .unwrap();
        assert_eq!(moved.project_id, target_project.id);

        service.delete_custom_domain(domain.id).await.unwrap();
        assert!(service
            .get_custom_domain(domain.id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_delete_bound_custom_domain_is_refused_with_conflict() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let service = CustomDomainService::new(test_db.db.clone());
        let (project_id, env_id) = setup_test_data(&test_db.db).await;
        let domain = create_domain(&service, project_id, env_id, "bound-delete.example.com").await;
        let binding = insert_delivery_binding(&test_db.db, &domain).await;

        let error = service
            .delete_custom_domain(domain.id)
            .await
            .expect_err("a domain with delivery must not be deleted");
        assert!(matches!(
            error,
            CustomDomainError::DeliveryBindingExists { domain_id, binding_id }
                if domain_id == domain.id && binding_id == binding.id
        ));
        let problem = temps_core::problemdetails::Problem::from(error);
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        assert!(service
            .get_custom_domain(domain.id)
            .await
            .unwrap()
            .is_some());
    }
}
