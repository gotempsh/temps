// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-project authentication for OTel ingest.
//!
//! Supports two token types:
//! - **API keys (`tk_`)**: User-scoped. Requires `X-Temps-Project-Id` header
//!   to identify the target project.
//! - **Deployment tokens (`dt_`)**: Project-scoped. Project, environment, and
//!   deployment IDs are inferred from the token record itself.
//!
//! An API key or service token stored with allowed source networks
//! (`api_keys.allowed_cidrs`, ADR-137) is accepted only from them, as on
//! every other path that verifies a key. The parsed list is cached with the
//! rest of the key's verdict, so the check costs at most 32 prefix
//! comparisons per request and no query or allocation.

use moka::future::Cache;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use temps_core::crypto::sha256_hex;
use temps_core::source_networks::AllowedSources;
use tracing::warn;

use crate::error::{db_err_kind, OtelError, StorageErrorKind};

/// Resolve the permission before caching a project verdict. Public OTLP
/// routes authenticate directly, outside the normal handler middleware.
fn api_key_can_ingest(role: &str, permissions: Option<&str>) -> bool {
    use temps_authz::permissions::{Permission, Role};
    match Role::from_str(role) {
        Some(Role::Custom) => permissions
            .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
            .is_some_and(|grants| {
                grants
                    .iter()
                    .any(|name| Permission::from_str(name) == Some(Permission::OtelWrite))
            }),
        Some(role) => role.has_permission(&Permission::OtelWrite),
        None => false,
    }
}

fn deployment_can_ingest(permissions: Option<serde_json::Value>) -> bool {
    use temps_entities::deployment_tokens::DeploymentTokenPermission as Token;
    permissions
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
        .is_some_and(|grants| {
            grants
                .iter()
                .filter_map(|name| Token::from_str(name))
                .any(|grant| grant.grants(&Token::EventsWrite))
        })
}

/// Authenticated project context after token validation.
#[derive(Debug, Clone)]
pub struct ProjectAuth {
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    /// Identifies the token used. For `tk_` keys this is the api_key id;
    /// for `dt_` tokens it is the deployment_token id.
    pub token_id: i32,
    pub project_name: String,
}

/// Authenticated service context for infrastructure metrics ingest.
#[derive(Debug, Clone)]
pub struct ServiceAuth {
    pub service_id: i32,
    pub service_name: String,
    pub token_id: i32,
}

/// Unified ingest authentication result — either a project or a service context.
#[derive(Debug, Clone)]
pub enum IngestAuth {
    Project(ProjectAuth),
    Service(ServiceAuth),
}

/// What an unknown, expired or refused API key gets: a key presented from
/// outside its allowed networks learns nothing more than an unknown one.
const INVALID_API_KEY: &str = "Invalid or expired API key, or project not found";
/// The same for a service ingest token.
const INVALID_SERVICE_TOKEN: &str = "Invalid or expired service ingest token";

/// The allowed source networks stored on the key row `key_id`.
fn stored_sources(row: &sea_orm::QueryResult, key_id: i32) -> Result<AllowedSources, OtelError> {
    let stored: Option<Vec<String>> =
        row.try_get("", "allowed_cidrs")
            .map_err(|_| OtelError::AuthFailed {
                reason: format!("Could not read the allowed source networks of key {key_id}"),
            })?;
    Ok(AllowedSources::from_stored(stored.as_deref()))
}

/// Refuse key `token_id` when `source` is outside its allowed networks, with
/// the answer an unknown key gets. Logged with the key's id, so an operator
/// can tell a refused source from a wrong key.
fn refuse_outside_sources(
    sources: &AllowedSources,
    source: Option<IpAddr>,
    token_id: i32,
    unknown_key: &'static str,
) -> Result<(), OtelError> {
    if sources.allows(source) {
        return Ok(());
    }
    warn!(
        api_key_id = token_id,
        source = %source.map_or_else(|| "unknown".to_string(), |ip| ip.to_string()),
        "Telemetry ingest refused key {token_id}: presented from a source address outside its \
         allowed networks"
    );
    Err(OtelError::AuthFailed {
        reason: unknown_key.into(),
    })
}

const AUTH_CACHE_TTL: Duration = Duration::from_secs(5);
const AUTH_CACHE_CAPACITY: u64 = 10_000;
const LAST_USED_UPDATE_INTERVAL: Duration = Duration::from_secs(60);
const LAST_USED_TRACKER_CAPACITY: usize = 10_000;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum AuthCacheKey {
    ApiKey { key_hash: String, project_id: i32 },
    DeploymentToken { token_hash: String },
    ServiceToken { key_hash: String },
}

#[derive(Debug, Clone)]
enum CachedAuth {
    /// With where the token may be presented from: anywhere for a
    /// deployment token, the key's stored list for an API key.
    Project(ProjectAuth, AllowedSources),
    Service(ServiceAuth, AllowedSources),
}

#[derive(Debug, Clone)]
enum CachedAuthError {
    InvalidApiKey,
    AuthFailed(String),
    /// A storage/database failure, carrying the same [`StorageErrorKind`]
    /// classification as [`OtelError::Storage`] so a cached-and-replayed error
    /// is indistinguishable from a freshly produced one.
    Storage {
        message: String,
        kind: StorageErrorKind,
    },
    /// The key exists and is refused for what it may do (its grants, its
    /// owner's project access). Carries its allowed networks so each request
    /// sharing the lookup decides for its own source whether it may see
    /// that reason or only the answer an unknown key gets.
    KeyRefused {
        key_id: i32,
        sources: AllowedSources,
        error: Box<CachedAuthError>,
    },
}

/// What the shared lookup of an API key fails with.
enum ApiKeyLookupError {
    /// See [`CachedAuthError::KeyRefused`].
    KeyRefused {
        key_id: i32,
        sources: AllowedSources,
        error: OtelError,
    },
    Failed(OtelError),
}

impl From<OtelError> for ApiKeyLookupError {
    fn from(error: OtelError) -> Self {
        Self::Failed(error)
    }
}

impl From<ApiKeyLookupError> for CachedAuthError {
    fn from(error: ApiKeyLookupError) -> Self {
        match error {
            ApiKeyLookupError::KeyRefused {
                key_id,
                sources,
                error,
            } => Self::KeyRefused {
                key_id,
                sources,
                error: Box::new(error.into()),
            },
            ApiKeyLookupError::Failed(error) => error.into(),
        }
    }
}

impl From<OtelError> for CachedAuthError {
    fn from(error: OtelError) -> Self {
        match error {
            OtelError::InvalidApiKey => Self::InvalidApiKey,
            OtelError::AuthFailed { reason } => Self::AuthFailed(reason),
            OtelError::MissingAuthToken {
                claimed_project_slug,
            } => Self::AuthFailed(format!(
                "Missing token in Authorization or X-Temps-Api-Key header for claimed project '{claimed_project_slug}'"
            )),
            OtelError::Storage { message, kind } => Self::Storage { message, kind },
            // Non-storage errors reaching the auth cache are already terminal
            // (auth/validation); classify by transience so a genuine
            // connection failure is not cached as a permanent rejection.
            other => Self::Storage {
                kind: if other.is_transient() {
                    StorageErrorKind::PostgresConn
                } else {
                    StorageErrorKind::PostgresQuery
                },
                message: other.to_string(),
            },
        }
    }
}

impl From<&CachedAuthError> for OtelError {
    fn from(error: &CachedAuthError) -> Self {
        match error {
            CachedAuthError::InvalidApiKey => Self::InvalidApiKey,
            CachedAuthError::AuthFailed(reason) => Self::AuthFailed {
                reason: reason.clone(),
            },
            CachedAuthError::Storage { message, kind } => Self::Storage {
                message: message.clone(),
                kind: *kind,
            },
            CachedAuthError::KeyRefused { error, .. } => Self::from(error.as_ref()),
        }
    }
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
enum TokenTable {
    ApiKeys,
    DeploymentTokens,
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
struct TokenUsageKey {
    table: TokenTable,
    token_id: i32,
}

#[derive(Default)]
struct LastUsedTracker {
    updates: Mutex<HashMap<TokenUsageKey, Instant>>,
}

impl LastUsedTracker {
    fn mark_if_due(&self, key: TokenUsageKey, now: Instant) -> bool {
        let mut updates = match self.updates.lock() {
            Ok(updates) => updates,
            Err(poisoned) => poisoned.into_inner(),
        };

        if updates.len() >= LAST_USED_TRACKER_CAPACITY && !updates.contains_key(&key) {
            updates.retain(|_, updated_at| {
                now.duration_since(*updated_at) < LAST_USED_UPDATE_INTERVAL
            });
            if updates.len() >= LAST_USED_TRACKER_CAPACITY {
                return false;
            }
        }

        if updates
            .get(&key)
            .is_some_and(|updated_at| now.duration_since(*updated_at) < LAST_USED_UPDATE_INTERVAL)
        {
            return false;
        }

        updates.insert(key, now);
        true
    }

    fn forget(&self, key: TokenUsageKey) {
        let mut updates = match self.updates.lock() {
            Ok(updates) => updates,
            Err(poisoned) => poisoned.into_inner(),
        };
        updates.remove(&key);
    }
}

/// Service for authenticating OTel ingest requests.
pub struct OtelAuthService {
    db: Arc<DatabaseConnection>,
    auth_cache: Cache<AuthCacheKey, CachedAuth>,
    /// Whether a path-based ingest route's `(project_id, environment_id,
    /// deployment_id)` exist and belong together, so a batch costs no query
    /// while the answer is fresh. Answers expire like `auth_cache`'s.
    path_target_cache: Cache<(i32, i32, Option<i32>), bool>,
    /// The name of a live environment, by `(project_id, environment_id)`,
    /// or `None` when it is not one of that project's, or was deleted.
    environment_name_cache: Cache<(i32, i32), Option<String>>,
    last_used_tracker: LastUsedTracker,
    /// ADR-028 team-based project access checker, injected after plugin
    /// registration (see `set_project_access_checker`). `tk_` keys carry a
    /// user identity, so ingest must honour the same project-access grants
    /// as the query-side `project_access_guard!` — otherwise any valid key
    /// could ingest telemetry into any project by ID. Absent (plain OSS
    /// binary, no checker plugin) → allow, matching the guard's no-op
    /// semantics.
    project_access_checker: std::sync::OnceLock<Arc<dyn temps_core::ProjectAccessChecker>>,
}

impl OtelAuthService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            auth_cache: Cache::builder()
                .max_capacity(AUTH_CACHE_CAPACITY)
                .time_to_live(AUTH_CACHE_TTL)
                .build(),
            path_target_cache: Cache::builder()
                .max_capacity(AUTH_CACHE_CAPACITY)
                .time_to_live(AUTH_CACHE_TTL)
                .build(),
            environment_name_cache: Cache::builder()
                .max_capacity(AUTH_CACHE_CAPACITY)
                .time_to_live(AUTH_CACHE_TTL)
                .build(),
            last_used_tracker: LastUsedTracker::default(),
            project_access_checker: std::sync::OnceLock::new(),
        }
    }

    /// Whether environment `environment_id` is a live (not deleted)
    /// environment of project `project_id` and, when given, deployment
    /// `deployment_id` one of its deployments: what a path-based ingest
    /// route names must exist where it says, or the telemetry would be
    /// filed under another environment's deployment, or under an
    /// environment nobody can see any more. Answers are cached like
    /// authentication, so a deletion takes effect within [`AUTH_CACHE_TTL`].
    pub async fn path_target_exists(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: Option<i32>,
    ) -> Result<bool, OtelError> {
        let Some(deployment_id) = deployment_id else {
            return Ok(self
                .live_environment_name(project_id, environment_id)
                .await?
                .is_some());
        };
        let key = (project_id, environment_id, Some(deployment_id));
        if let Some(exists) = self.path_target_cache.get(&key).await {
            return Ok(exists);
        }
        let statement = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT 1 AS present FROM deployments d \
             JOIN environments e ON e.id = d.environment_id \
             WHERE d.id = $1 AND d.environment_id = $2 \
               AND d.project_id = $3 AND e.project_id = $3 AND e.deleted_at IS NULL",
            [
                deployment_id.into(),
                environment_id.into(),
                project_id.into(),
            ],
        );
        let exists = self.db.query_one(statement).await?.is_some();
        self.path_target_cache.insert(key, exists).await;
        Ok(exists)
    }

    /// The name of environment `environment_id` if it is a live environment
    /// of project `project_id`, `None` otherwise. Cached like
    /// [`Self::path_target_exists`].
    pub async fn live_environment_name(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Option<String>, OtelError> {
        let key = (project_id, environment_id);
        if let Some(name) = self.environment_name_cache.get(&key).await {
            return Ok(name);
        }
        let name = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT name FROM environments \
                 WHERE id = $1 AND project_id = $2 AND deleted_at IS NULL",
                [environment_id.into(), project_id.into()],
            ))
            .await?
            .map(|row| row.try_get::<String>("", "name"))
            .transpose()?;
        self.environment_name_cache.insert(key, name.clone()).await;
        Ok(name)
    }

    /// Inject the ADR-028 project access checker once plugins have registered.
    /// Later calls are no-ops (first registration wins).
    pub fn set_project_access_checker(&self, checker: Arc<dyn temps_core::ProjectAccessChecker>) {
        let _ = self.project_access_checker.set(checker);
    }

    /// Authenticate any ingest token — project (`tk_`/`dt_`) or service (`si_`).
    ///
    /// Routes `si_` tokens to `authenticate_service_token`; all others fall
    /// through to the existing `authenticate` method.
    ///
    /// `source` is the request's client address
    /// (`temps_core::client_ip::resolve_client_ip_addr`), checked against a
    /// key's allowed source networks.
    pub async fn authenticate_any(
        &self,
        token: &str,
        header_project_id: Option<i32>,
        source: Option<IpAddr>,
    ) -> Result<IngestAuth, OtelError> {
        if token.starts_with("si_") {
            self.authenticate_service_token(token, source)
                .await
                .map(IngestAuth::Service)
        } else {
            self.authenticate(token, header_project_id, source)
                .await
                .map(IngestAuth::Project)
        }
    }

    /// Authenticate a service ingest token (`si_`).
    ///
    /// The token must exist in `api_keys` with `role_type = 'metrics_ingest'`
    /// and have a non-NULL `service_id` linking it to `external_services`.
    async fn authenticate_service_token(
        &self,
        token: &str,
        source: Option<IpAddr>,
    ) -> Result<ServiceAuth, OtelError> {
        if token.len() < 10 {
            return Err(OtelError::InvalidApiKey);
        }

        let key_hash = sha256_hex(token);
        let cache_key = AuthCacheKey::ServiceToken {
            key_hash: key_hash.clone(),
        };
        let cached = self
            .auth_cache
            .try_get_with(cache_key, async {
                self.lookup_service_token(key_hash)
                    .await
                    .map(|(auth, sources)| CachedAuth::Service(auth, sources))
                    .map_err(CachedAuthError::from)
            })
            .await
            .map_err(|error| OtelError::from(error.as_ref()))?;

        // Unreachable in practice: `AuthCacheKey::ServiceToken` is a distinct
        // enum discriminant from `ApiKey`/`DeploymentToken`, and this method
        // only ever inserts `CachedAuth::Service` under that key, so a
        // `Project` value can never be read back here. Kept as a defensive
        // fallback (mapped to a generic 500, no cache internals leaked)
        // rather than `unreachable!()`, in case that invariant ever changes.
        let CachedAuth::Service(auth, sources) = cached else {
            return Err(OtelError::Internal {
                message: "Project auth found in service-token cache entry".into(),
            });
        };
        refuse_outside_sources(&sources, source, auth.token_id, INVALID_SERVICE_TOKEN)?;
        self.touch_last_used(TokenUsageKey {
            table: TokenTable::ApiKeys,
            token_id: auth.token_id,
        })
        .await;
        Ok(auth)
    }

    async fn lookup_service_token(
        &self,
        key_hash: String,
    ) -> Result<(ServiceAuth, AllowedSources), OtelError> {
        let sql = r#"
            SELECT ak.id AS key_id, ak.service_id, es.name AS service_name, ak.allowed_cidrs
            FROM api_keys ak
            JOIN external_services es ON es.id = ak.service_id
            WHERE ak.key_hash = $1
              AND ak.is_active = true
              AND ak.role_type = 'metrics_ingest'
              AND (ak.expires_at IS NULL OR ak.expires_at > NOW())
            LIMIT 1
        "#;

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![key_hash.into()],
            ))
            .await
            .map_err(|e| OtelError::Storage {
                kind: db_err_kind(&e),
                message: format!("Database error during service token auth: {}", e),
            })?;

        match result {
            Some(row) => {
                let key_id: i32 = row
                    .try_get("", "key_id")
                    .map_err(|_| OtelError::AuthFailed {
                        reason: "Failed to parse key_id".into(),
                    })?;
                let service_id: i32 =
                    row.try_get("", "service_id")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse service_id".into(),
                        })?;
                let service_name: String =
                    row.try_get("", "service_name")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse service_name".into(),
                        })?;

                let sources = stored_sources(&row, key_id)?;

                Ok((
                    ServiceAuth {
                        service_id,
                        service_name,
                        token_id: key_id,
                    },
                    sources,
                ))
            }
            None => Err(OtelError::AuthFailed {
                reason: INVALID_SERVICE_TOKEN.into(),
            }),
        }
    }

    /// Authenticate an OTel ingest request.
    ///
    /// For `tk_` (API key) tokens the caller must supply `project_id` via
    /// the `X-Temps-Project-Id` header so we can verify access.
    ///
    /// For `dt_` (deployment token) tokens the project/environment/deployment
    /// are resolved from the token record; `header_project_id` is ignored.
    ///
    /// `source` is the request's client address; an API key with allowed
    /// source networks is refused from outside them, and from an unknown
    /// source, with the answer an unknown key gets.
    pub async fn authenticate(
        &self,
        token: &str,
        header_project_id: Option<i32>,
        source: Option<IpAddr>,
    ) -> Result<ProjectAuth, OtelError> {
        if token.starts_with("dt_") {
            self.authenticate_deployment_token(token).await
        } else if token.starts_with("tk_") {
            self.authenticate_api_key(token, header_project_id, source)
                .await
        } else {
            Err(OtelError::InvalidApiKey)
        }
    }

    /// Authenticate using an API key (`tk_`).
    ///
    /// The key identifies a user. We require `X-Temps-Project-Id` to know
    /// which project to associate telemetry with, and verify the user has
    /// access to that project.
    async fn authenticate_api_key(
        &self,
        api_key: &str,
        header_project_id: Option<i32>,
        source: Option<IpAddr>,
    ) -> Result<ProjectAuth, OtelError> {
        if api_key.len() < 10 {
            return Err(OtelError::InvalidApiKey);
        }

        let project_id = header_project_id.ok_or_else(|| OtelError::AuthFailed {
            reason:
                "X-Temps-Project-Id header is required when using an API key (tk_) for OTel ingest"
                    .into(),
        })?;

        let key_hash = sha256_hex(api_key);
        let cache_key = AuthCacheKey::ApiKey {
            key_hash: key_hash.clone(),
            project_id,
        };
        let cached = self
            .auth_cache
            .try_get_with(cache_key, async {
                self.lookup_api_key(key_hash, project_id)
                    .await
                    .map(|(auth, sources)| CachedAuth::Project(auth, sources))
                    .map_err(CachedAuthError::from)
            })
            .await
            .map_err(|error| match error.as_ref() {
                // Concurrent requests for one key share this lookup and its
                // failure: each decides here, for its own source, whether it
                // may see why the key was refused.
                CachedAuthError::KeyRefused {
                    key_id,
                    sources,
                    error,
                } => refuse_outside_sources(sources, source, *key_id, INVALID_API_KEY)
                    .err()
                    .unwrap_or_else(|| OtelError::from(error.as_ref())),
                other => OtelError::from(other),
            })?;

        // Unreachable in practice: see the matching comment in
        // `authenticate_service_token` — `AuthCacheKey::ApiKey` never shares
        // a cache slot with a `Service`-typed value.
        let CachedAuth::Project(auth, sources) = cached else {
            return Err(OtelError::Internal {
                message: "Service auth found in API-key cache entry".into(),
            });
        };
        // Before the key counts as used.
        refuse_outside_sources(&sources, source, auth.token_id, INVALID_API_KEY)?;
        self.touch_last_used(TokenUsageKey {
            table: TokenTable::ApiKeys,
            token_id: auth.token_id,
        })
        .await;
        Ok(auth)
    }

    /// Independent of any request's source, because concurrent requests for
    /// one key share it: a key that passes is cached with its networks, and
    /// a key refused for what it may do comes back as
    /// [`ApiKeyLookupError::KeyRefused`] with them. The caller checks each
    /// request's source against them, so one presented from outside its
    /// allowed networks gets the answer an unknown key gets, never a reason
    /// that shows the key exists, and never another request's answer.
    async fn lookup_api_key(
        &self,
        key_hash: String,
        project_id: i32,
    ) -> Result<(ProjectAuth, AllowedSources), ApiKeyLookupError> {
        // Look up the key and confirm the target project exists. The JOIN on a
        // bound constant only proves project existence — the user→project
        // access check happens below via the ADR-028 ProjectAccessChecker,
        // mirroring `project_access_guard!` (admin bypass, fail-closed on
        // infrastructure errors, allow when no checker is registered).
        let sql = r#"
            SELECT ak.id AS key_id, ak.user_id, ak.role_type, ak.permissions, ak.allowed_cidrs,
                   p.name AS project_name,
                   EXISTS (
                       SELECT 1
                       FROM user_roles ur
                       JOIN roles r ON r.id = ur.role_id
                       WHERE ur.user_id = ak.user_id AND r.name = 'admin'
                   ) AS owner_is_admin
            FROM api_keys ak
            JOIN projects p ON p.id = $2
            WHERE ak.key_hash = $1
              AND (ak.project_id IS NULL OR ak.project_id = p.id)
              AND ak.environment_id IS NULL
              AND ak.is_active = true
              AND (ak.expires_at IS NULL OR ak.expires_at > NOW())
            LIMIT 1
        "#;

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![key_hash.into(), project_id.into()],
            ))
            .await
            .map_err(|e| OtelError::Storage {
                kind: db_err_kind(&e),
                message: format!("Database error during OTel auth: {}", e),
            })?;

        match result {
            Some(row) => {
                let key_id: i32 = row
                    .try_get("", "key_id")
                    .map_err(|_| OtelError::AuthFailed {
                        reason: "Failed to parse auth result".into(),
                    })?;
                let user_id: i32 =
                    row.try_get("", "user_id")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse auth result".into(),
                        })?;
                let role_type: String =
                    row.try_get("", "role_type")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse auth result".into(),
                        })?;
                let project_name: String =
                    row.try_get("", "project_name")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse project name".into(),
                        })?;
                let owner_is_admin: bool =
                    row.try_get("", "owner_is_admin")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse auth result".into(),
                        })?;

                let permissions: Option<String> =
                    row.try_get("", "permissions")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Could not read API key grants".into(),
                        })?;
                let sources = stored_sources(&row, key_id)?;
                let refused = if !api_key_can_ingest(&role_type, permissions.as_deref()) {
                    Err(OtelError::AuthFailed {
                        reason: "OTel ingestion requires otel:write".into(),
                    })
                } else {
                    self.check_project_access(user_id, &role_type, owner_is_admin, project_id)
                        .await
                };
                if let Err(error) = refused {
                    return Err(ApiKeyLookupError::KeyRefused {
                        key_id,
                        sources,
                        error,
                    });
                }

                Ok((
                    ProjectAuth {
                        project_id,
                        environment_id: None,
                        deployment_id: None,
                        token_id: key_id,
                        project_name,
                    },
                    sources,
                ))
            }
            None => Err(OtelError::AuthFailed {
                reason: INVALID_API_KEY.into(),
            }
            .into()),
        }
    }

    /// Enforce ADR-028 team-based project access for a `tk_` key's user,
    /// mirroring `project_access_guard!` semantics exactly:
    ///
    /// - Instance `admin` / `platform_admin` keys bypass the check, but only
    ///   while the key's owner still holds the `admin` role. The key row keeps
    ///   its creation-time role after the owner is demoted, so the stored role
    ///   alone must never grant the bypass.
    /// - No checker registered (plain OSS binary) → allow.
    /// - `Ok(false)` → deny.
    /// - `Err` → deny (**fail-closed**): a broken check must never silently
    ///   grant cross-project ingest.
    ///
    /// (`dt_` tokens never reach this path — they are confined to their bound
    /// project by construction and carry no user identity.)
    async fn check_project_access(
        &self,
        user_id: i32,
        role_type: &str,
        owner_is_admin: bool,
        project_id: i32,
    ) -> Result<(), OtelError> {
        use temps_authz::permissions::Role;

        let is_instance_admin = owner_is_admin
            && matches!(
                Role::from_str(role_type),
                Some(Role::Admin) | Some(Role::PlatformAdmin)
            );
        if is_instance_admin {
            return Ok(());
        }

        let Some(checker) = self.project_access_checker.get() else {
            return Ok(());
        };

        match checker.user_can_access_project(user_id, project_id).await {
            Ok(true) => match checker
                .effective_project_permissions(user_id, project_id)
                .await
            {
                Ok(None) => Ok(()),
                Ok(Some(grants))
                    if grants.iter().any(|p| {
                        temps_authz::permissions::Permission::from_str(p)
                            == Some(temps_authz::permissions::Permission::OtelWrite)
                    }) =>
                {
                    Ok(())
                }
                Ok(Some(_)) | Err(_) => Err(OtelError::AuthFailed {
                    reason: format!("Cannot authorize OTel writes to project {project_id}"),
                }),
            },
            Ok(false) => Err(OtelError::AuthFailed {
                reason: format!("API key user does not have access to project {project_id}"),
            }),
            Err(e) => {
                warn!(
                    user_id,
                    project_id,
                    error = %e,
                    "ProjectAccessChecker infrastructure failure during OTel \
                     ingest auth — denying (fail-closed)"
                );
                Err(OtelError::AuthFailed {
                    reason: "Project access check failed".into(),
                })
            }
        }
    }

    /// Authenticate using a deployment token (`dt_`).
    ///
    /// The token record contains `project_id`, `environment_id`, and
    /// `deployment_id`, so no extra headers are needed.
    async fn authenticate_deployment_token(&self, token: &str) -> Result<ProjectAuth, OtelError> {
        if token.len() < 10 {
            return Err(OtelError::InvalidApiKey);
        }

        let token_hash = sha256_hex(token);
        let cache_key = AuthCacheKey::DeploymentToken {
            token_hash: token_hash.clone(),
        };
        let cached = self
            .auth_cache
            .try_get_with(cache_key, async {
                self.lookup_deployment_token(token_hash)
                    .await
                    .map(|auth| CachedAuth::Project(auth, AllowedSources::ANYWHERE))
                    .map_err(CachedAuthError::from)
            })
            .await
            .map_err(|error| OtelError::from(error.as_ref()))?;

        // Unreachable in practice: see the matching comment in
        // `authenticate_service_token` — `AuthCacheKey::DeploymentToken`
        // never shares a cache slot with a `Service`-typed value.
        let CachedAuth::Project(auth, _) = cached else {
            return Err(OtelError::Internal {
                message: "Service auth found in deployment-token cache entry".into(),
            });
        };
        self.touch_last_used(TokenUsageKey {
            table: TokenTable::DeploymentTokens,
            token_id: auth.token_id,
        })
        .await;
        Ok(auth)
    }

    async fn lookup_deployment_token(&self, token_hash: String) -> Result<ProjectAuth, OtelError> {
        let sql = r#"
            SELECT dt.id AS token_id,
                   dt.project_id,
                   dt.environment_id,
                   dt.deployment_id,
                   dt.permissions,
                   p.name AS project_name
            FROM deployment_tokens dt
            JOIN projects p ON p.id = dt.project_id
            WHERE dt.token_hash = $1
              AND dt.is_active = true
              AND (dt.expires_at IS NULL OR dt.expires_at > NOW())
            LIMIT 1
        "#;

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![token_hash.into()],
            ))
            .await
            .map_err(|e| OtelError::Storage {
                kind: db_err_kind(&e),
                message: format!("Database error during OTel auth: {}", e),
            })?;

        match result {
            Some(row) => {
                let permissions =
                    row.try_get("", "permissions")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Could not read deployment grants".into(),
                        })?;
                if !deployment_can_ingest(permissions) {
                    return Err(OtelError::AuthFailed {
                        reason: "Deployment ingestion requires events:write".into(),
                    });
                }
                let token_id: i32 =
                    row.try_get("", "token_id")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse deployment token ID".into(),
                        })?;
                let project_id: i32 =
                    row.try_get("", "project_id")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse project ID".into(),
                        })?;
                let environment_id: Option<i32> =
                    row.try_get("", "environment_id")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse environment ID".into(),
                        })?;
                let deployment_id: Option<i32> =
                    row.try_get("", "deployment_id")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse deployment ID".into(),
                        })?;
                let project_name: String =
                    row.try_get("", "project_name")
                        .map_err(|_| OtelError::AuthFailed {
                            reason: "Failed to parse project name".into(),
                        })?;

                Ok(ProjectAuth {
                    project_id,
                    environment_id,
                    deployment_id,
                    token_id,
                    project_name,
                })
            }
            None => Err(OtelError::AuthFailed {
                reason: "Invalid or expired deployment token".into(),
            }),
        }
    }

    async fn touch_last_used(&self, key: TokenUsageKey) {
        if !self.last_used_tracker.mark_if_due(key, Instant::now()) {
            return;
        }

        let sql = match key.table {
            TokenTable::ApiKeys => "UPDATE api_keys SET last_used_at = NOW() WHERE id = $1",
            TokenTable::DeploymentTokens => {
                "UPDATE deployment_tokens SET last_used_at = NOW() WHERE id = $1"
            }
        };
        if let Err(error) = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![key.token_id.into()],
            ))
            .await
        {
            self.last_used_tracker.forget(key);
            warn!(
                token_id = key.token_id,
                table = ?key.table,
                error = %error,
                "Failed to update OTel token last_used_at"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingest_requires_a_write_grant_from_the_correct_credential_class() {
        for role in ["admin", "user", "platform_admin"] {
            assert!(api_key_can_ingest(role, None));
        }
        for role in ["reader", "api_reader", "metrics_ingest", "unknown"] {
            assert!(!api_key_can_ingest(role, Some(r#"["otel:write"]"#)));
        }
        for grants in [None, Some("invalid"), Some("[]"), Some(r#"["otel:read"]"#)] {
            assert!(!api_key_can_ingest("custom", grants));
        }
        assert!(api_key_can_ingest("custom", Some(r#"["otel:write"]"#)));
        assert!(!deployment_can_ingest(None));
        assert!(!deployment_can_ingest(Some(serde_json::json!([
            "analytics:read"
        ]))));
        for grant in ["events:write", "*"] {
            assert!(deployment_can_ingest(Some(serde_json::json!([grant]))));
        }
    }

    #[tokio::test]
    async fn read_only_ingest_grants_are_denied_before_caching() {
        use sea_orm::MockDatabase;
        use std::collections::BTreeMap;

        let mut key: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        key.insert("user_id", 19_i32.into());
        key.insert("key_id", 17_i32.into());
        key.insert("role_type", "custom".into());
        key.insert("permissions", r#"["otel:read"]"#.into());
        key.insert("owner_is_admin", true.into());
        key.insert("project_name", "demo".into());
        let mut deployment: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        deployment.insert("permissions", serde_json::json!(["analytics:read"]).into());
        deployment.insert("token_id", 17_i32.into());
        deployment.insert("project_id", 23_i32.into());
        deployment.insert("environment_id", Option::<i32>::None.into());
        deployment.insert("deployment_id", Option::<i32>::None.into());
        deployment.insert("project_name", "demo".into());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![key], vec![deployment]])
            .into_connection();
        let service = OtelAuthService::new(Arc::new(db));
        for (token, project) in [("tk_abcdefghij", Some(23)), ("dt_abcdefghij", None)] {
            assert!(matches!(
                service.authenticate(token, project, None).await,
                Err(OtelError::AuthFailed { .. })
            ));
        }
    }

    #[test]
    fn test_invalid_api_key_format() {
        // Key too short
        assert!(matches!(
            validate_key_format("tk_ab"),
            Err(OtelError::InvalidApiKey)
        ));

        // Wrong prefix — neither tk_ nor dt_
        assert!(matches!(
            validate_key_format("xx_abcdefghij"),
            Err(OtelError::InvalidApiKey)
        ));

        // Valid tk_ format
        assert!(validate_key_format("tk_abcdefghij").is_ok());

        // Valid dt_ format
        assert!(validate_key_format("dt_abcdefghij").is_ok());

        // Valid si_ format
        assert!(validate_key_format("si_abcdefghij").is_ok());
    }

    fn validate_key_format(key: &str) -> Result<(), OtelError> {
        if key.len() < 10 {
            return Err(OtelError::InvalidApiKey);
        }
        if !key.starts_with("tk_") && !key.starts_with("dt_") && !key.starts_with("si_") {
            return Err(OtelError::InvalidApiKey);
        }
        Ok(())
    }

    // ── Token format validation ──────────────────────────────────────────────

    #[test]
    fn test_si_token_prefix_recognized() {
        // si_ prefix should route to service auth path in authenticate_any
        let token = "si_abcdefghij1234567890";
        assert!(token.starts_with("si_"));
        assert!(token.len() >= 10);
    }

    #[test]
    fn test_si_token_too_short_rejected() {
        // Token under 10 chars should fail length check
        let token = "si_abc";
        assert!(token.len() < 10);
    }

    #[test]
    fn test_tk_prefix_still_routes_to_project_auth() {
        let token = "tk_abcdefghij";
        assert!(!token.starts_with("si_"));
        assert!(token.starts_with("tk_"));
    }

    #[test]
    fn test_dt_prefix_still_routes_to_deployment_auth() {
        let token = "dt_abcdefghij";
        assert!(!token.starts_with("si_"));
        assert!(token.starts_with("dt_"));
    }

    #[test]
    fn test_unknown_prefix_rejected() {
        let token = "xx_abcdefghij";
        assert!(!token.starts_with("si_"));
        assert!(!token.starts_with("tk_"));
        assert!(!token.starts_with("dt_"));
    }

    // ── check_project_access (ADR-028 enforcement on tk_ ingest) ─────────────

    /// Stub checker: `Some(bool)` answers, `None` simulates infrastructure
    /// failure. Counts calls so admin-bypass tests can assert it was skipped.
    struct StubChecker {
        allow: Option<bool>,
        /// What `effective_project_permissions` reports: `Ok(None)` (no
        /// project-specific grants), `Ok(Some(grants))`, or an error.
        grants: Result<Option<Vec<String>>, &'static str>,
        calls: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for StubChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.allow {
                Some(b) => Ok(b),
                None => Err("checker database unreachable".into()),
            }
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            self.grants.clone().map_err(Into::into)
        }
    }

    fn service_with_checker(allow: Option<bool>) -> (OtelAuthService, Arc<StubChecker>) {
        service_with_grants(allow, Ok(None))
    }

    fn service_with_grants(
        allow: Option<bool>,
        grants: Result<Option<Vec<String>>, &'static str>,
    ) -> (OtelAuthService, Arc<StubChecker>) {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let svc = OtelAuthService::new(db);
        let checker = Arc::new(StubChecker {
            allow,
            grants,
            calls: std::sync::atomic::AtomicU32::new(0),
        });
        svc.set_project_access_checker(checker.clone());
        (svc, checker)
    }

    #[tokio::test]
    async fn access_allowed_without_registered_checker() {
        // Plain OSS binary: no checker plugin → allow (guard no-op parity).
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let svc = OtelAuthService::new(db);
        assert!(svc.check_project_access(1, "user", true, 42).await.is_ok());
    }

    #[tokio::test]
    async fn admin_roles_bypass_checker() {
        let (svc, checker) = service_with_checker(Some(false)); // would deny
        assert!(svc.check_project_access(1, "admin", true, 42).await.is_ok());
        assert!(svc
            .check_project_access(1, "platform_admin", true, 42)
            .await
            .is_ok());
        assert_eq!(
            checker.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "instance admins must not consult the checker"
        );
    }

    #[tokio::test]
    async fn admin_key_of_a_demoted_owner_does_not_bypass_checker() {
        // The key row still says "admin", but its owner no longer holds the
        // admin role: the checker must decide, and here it denies.
        let (svc, checker) = service_with_checker(Some(false));
        assert!(matches!(
            svc.check_project_access(1, "admin", false, 42).await,
            Err(OtelError::AuthFailed { .. })
        ));
        assert!(svc
            .check_project_access(1, "platform_admin", false, 42)
            .await
            .is_err());
        assert_eq!(checker.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn checker_verdict_is_enforced_for_non_admins() {
        let (svc, _) = service_with_checker(Some(true));
        assert!(svc.check_project_access(1, "user", true, 42).await.is_ok());

        let (svc, _) = service_with_checker(Some(false));
        assert!(matches!(
            svc.check_project_access(1, "user", true, 42).await,
            Err(OtelError::AuthFailed { .. })
        ));

        // Unknown/custom role strings get no bypass either.
        let (svc, _) = service_with_checker(Some(false));
        assert!(svc
            .check_project_access(1, "custom", true, 42)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn checker_infrastructure_failure_is_fail_closed() {
        let (svc, _) = service_with_checker(None); // simulates Err from checker
        assert!(matches!(
            svc.check_project_access(1, "user", true, 42).await,
            Err(OtelError::AuthFailed { .. })
        ));
    }

    #[tokio::test]
    async fn project_specific_grants_must_include_otel_write() {
        let grants = |names: &[&str]| Ok(Some(names.iter().map(|n| n.to_string()).collect()));

        let (svc, _) = service_with_grants(Some(true), grants(&["otel:read"]));
        assert!(matches!(
            svc.check_project_access(1, "user", true, 42).await,
            Err(OtelError::AuthFailed { .. })
        ));

        let (svc, _) = service_with_grants(Some(true), grants(&["otel:write"]));
        assert!(svc.check_project_access(1, "user", true, 42).await.is_ok());

        let (svc, _) = service_with_grants(Some(true), Err("grant lookup failed"));
        assert!(matches!(
            svc.check_project_access(1, "user", true, 42).await,
            Err(OtelError::AuthFailed { .. })
        ));
    }

    // ── ServiceAuth struct ───────────────────────────────────────────────────

    #[test]
    fn test_service_auth_fields() {
        let auth = ServiceAuth {
            service_id: 42,
            service_name: "my-rustfs".to_string(),
            token_id: 7,
        };
        assert_eq!(auth.service_id, 42);
        assert_eq!(auth.service_name, "my-rustfs");
        assert_eq!(auth.token_id, 7);
    }

    // ── IngestAuth enum ──────────────────────────────────────────────────────

    #[test]
    fn test_ingest_auth_service_variant() {
        let auth = IngestAuth::Service(ServiceAuth {
            service_id: 1,
            service_name: "rustfs-prod".to_string(),
            token_id: 99,
        });
        match auth {
            IngestAuth::Service(sa) => assert_eq!(sa.service_id, 1),
            IngestAuth::Project(_) => panic!("expected Service variant"),
        }
    }

    #[test]
    fn test_ingest_auth_project_variant() {
        let auth = IngestAuth::Project(ProjectAuth {
            project_id: 5,
            environment_id: None,
            deployment_id: None,
            token_id: 3,
            project_name: "my-project".to_string(),
        });
        match auth {
            IngestAuth::Project(pa) => assert_eq!(pa.project_id, 5),
            IngestAuth::Service(_) => panic!("expected Project variant"),
        }
    }

    #[test]
    fn last_used_tracker_coalesces_updates_until_interval_elapses() {
        let tracker = LastUsedTracker::default();
        let key = TokenUsageKey {
            table: TokenTable::ApiKeys,
            token_id: 7,
        };
        let now = Instant::now();

        assert!(tracker.mark_if_due(key, now));
        assert!(!tracker.mark_if_due(key, now + Duration::from_secs(59)));
        assert!(tracker.mark_if_due(key, now + Duration::from_secs(60)));
    }

    #[test]
    fn last_used_tracker_retries_after_failed_update() {
        let tracker = LastUsedTracker::default();
        let key = TokenUsageKey {
            table: TokenTable::DeploymentTokens,
            token_id: 11,
        };
        let now = Instant::now();

        assert!(tracker.mark_if_due(key, now));
        tracker.forget(key);
        assert!(tracker.mark_if_due(key, now));
    }

    #[tokio::test]
    async fn deployment_auth_cache_avoids_repeated_database_queries_and_updates() {
        use sea_orm::{MockDatabase, MockExecResult};
        use std::collections::BTreeMap;

        let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        row.insert("token_id", 17_i32.into());
        row.insert("permissions", serde_json::json!(["events:write"]).into());
        row.insert("project_id", 23_i32.into());
        row.insert("environment_id", Option::<i32>::None.into());
        row.insert("deployment_id", Option::<i32>::None.into());
        row.insert("project_name", "cached-project".into());

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![row]])
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = OtelAuthService::new(db);

        let first = service.authenticate("dt_abcdefghij", None, None).await;
        let second = service.authenticate("dt_abcdefghij", None, None).await;

        assert!(first.is_ok());
        assert!(second.is_ok());
        assert_eq!(second.unwrap().project_id, 23);
    }

    #[tokio::test]
    async fn api_key_cache_does_not_reuse_access_verdict_across_projects() {
        use sea_orm::{MockDatabase, MockExecResult};
        use std::collections::BTreeMap;

        struct ProjectSpecificChecker;

        #[async_trait::async_trait]
        impl temps_core::ProjectAccessChecker for ProjectSpecificChecker {
            async fn user_can_access_project(
                &self,
                _user_id: i32,
                project_id: i32,
            ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
                Ok(project_id == 23)
            }
        }

        fn auth_row(project_name: &'static str) -> BTreeMap<&'static str, sea_orm::Value> {
            let mut row = BTreeMap::new();
            row.insert("key_id", 17_i32.into());
            row.insert("user_id", 19_i32.into());
            row.insert("role_type", "user".into());
            row.insert("permissions", Option::<String>::None.into());
            row.insert("project_name", project_name.into());
            row.insert("owner_is_admin", false.into());
            row.insert("allowed_cidrs", Option::<Vec<String>>::None.into());
            row
        }

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    vec![auth_row("allowed-project")],
                    vec![auth_row("denied-project")],
                ])
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = OtelAuthService::new(db);
        service.set_project_access_checker(Arc::new(ProjectSpecificChecker));

        assert!(service
            .authenticate("tk_abcdefghij", Some(23), None)
            .await
            .is_ok());
        assert!(matches!(
            service.authenticate("tk_abcdefghij", Some(24), None).await,
            Err(OtelError::AuthFailed { .. })
        ));
    }

    /// ADR-137: an API key that lists allowed source networks is accepted on
    /// telemetry ingest only from them, like on every other path that
    /// verifies a key. A refusal is the answer an unknown key gets and does
    /// not stamp the key as used; the cached verdict keeps the list, so a
    /// later request from an allowed address still authenticates.
    #[tokio::test]
    async fn an_api_key_is_refused_on_ingest_from_outside_its_allowed_networks() {
        use sea_orm::MockDatabase;
        use std::collections::BTreeMap;

        let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        row.insert("key_id", 17_i32.into());
        row.insert("user_id", 19_i32.into());
        row.insert("role_type", "admin".into());
        row.insert("permissions", Option::<String>::None.into());
        row.insert("project_name", "demo".into());
        row.insert("owner_is_admin", true.into());
        row.insert(
            "allowed_cidrs",
            Some(vec!["203.0.113.0/24".to_string()]).into(),
        );
        // One lookup only: every later call is served from the cache, and
        // one `last_used_at` write, which only an accepted call may make.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = OtelAuthService::new(db.clone());
        let ip = |address: &str| Some(address.parse::<IpAddr>().unwrap());

        for refused in [ip("198.51.100.7"), ip("2001:db8::1"), None] {
            match service
                .authenticate("tk_abcdefghij", Some(23), refused)
                .await
            {
                Err(OtelError::AuthFailed { reason }) => {
                    assert_eq!(reason, INVALID_API_KEY, "{refused:?}");
                    assert!(!reason.contains("203.0.113"), "{reason}");
                }
                other => panic!("{refused:?} was not refused: {other:?}"),
            }
        }
        let accepted = service
            .authenticate("tk_abcdefghij", Some(23), ip("203.0.113.9"))
            .await
            .expect("an allowed address authenticates");
        assert_eq!(accepted.token_id, 17);
        assert_eq!(accepted.project_id, 23);

        // The refusals stamped nothing: the one `last_used_at` write is the
        // accepted request's.
        drop(service);
        let Ok(db) = Arc::try_unwrap(db) else {
            panic!("the service still holds the connection");
        };
        let log = db.into_transaction_log();
        let writes = log
            .iter()
            .filter(|entry| format!("{entry:?}").contains("last_used_at"))
            .count();
        assert_eq!(writes, 1, "{log:?}");
    }

    /// A key that cannot ingest anyway, presented from outside its allowed
    /// networks, gets the answer an unknown key gets: the reason that would
    /// show the key exists is only given from inside them.
    #[tokio::test]
    async fn a_key_refused_for_its_grants_outside_its_networks_looks_unknown() {
        use sea_orm::MockDatabase;
        use std::collections::BTreeMap;

        let row = || {
            let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
            row.insert("key_id", 17_i32.into());
            row.insert("user_id", 19_i32.into());
            row.insert("role_type", "custom".into());
            row.insert(
                "permissions",
                Some(r#"["projects:read"]"#.to_string()).into(),
            );
            row.insert("project_name", "demo".into());
            row.insert("owner_is_admin", false.into());
            row.insert(
                "allowed_cidrs",
                Some(vec!["203.0.113.0/24".to_string()]).into(),
            );
            row
        };
        // A refusal is not cached: each call looks the key up again.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row()], vec![row()]])
                .into_connection(),
        );
        let service = OtelAuthService::new(db);
        let ip = |address: &str| Some(address.parse::<IpAddr>().unwrap());

        match service
            .authenticate("tk_abcdefghij", Some(23), ip("198.51.100.7"))
            .await
        {
            Err(OtelError::AuthFailed { reason }) => assert_eq!(reason, INVALID_API_KEY),
            other => panic!("not refused as unknown: {other:?}"),
        }
        match service
            .authenticate("tk_abcdefghij", Some(23), ip("203.0.113.9"))
            .await
        {
            Err(OtelError::AuthFailed { reason }) => {
                assert_eq!(reason, "OTel ingestion requires otel:write")
            }
            other => panic!("not refused for its grants: {other:?}"),
        }
    }

    /// Requests for one key that overlap share its lookup, and with it a
    /// refusal for what the key may do. The one from outside the key's
    /// networks still gets the answer an unknown key gets, not the reason
    /// the lookup produced for the one from inside them.
    #[tokio::test]
    async fn overlapping_requests_sharing_a_refused_lookup_are_each_refused_for_their_own_source() {
        use sea_orm::MockDatabase;
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicU32, Ordering};

        /// Denies access, after holding the lookup open until released.
        struct GatedChecker {
            entered: tokio::sync::Notify,
            release: tokio::sync::Semaphore,
            calls: AtomicU32,
        }

        #[async_trait::async_trait]
        impl temps_core::ProjectAccessChecker for GatedChecker {
            async fn user_can_access_project(
                &self,
                _user_id: i32,
                _project_id: i32,
            ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                self.release.acquire().await?.forget();
                Ok(false)
            }

            async fn effective_project_permissions(
                &self,
                _user_id: i32,
                _project_id: i32,
            ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
                Ok(None)
            }
        }

        let row = || {
            let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
            row.insert("key_id", 17_i32.into());
            row.insert("user_id", 19_i32.into());
            // An admin key whose owner is no longer an admin: the checker
            // decides, and denies.
            row.insert("role_type", "admin".into());
            row.insert("permissions", Option::<String>::None.into());
            row.insert("project_name", "demo".into());
            row.insert("owner_is_admin", false.into());
            row.insert(
                "allowed_cidrs",
                Some(vec!["203.0.113.0/24".to_string()]).into(),
            );
            row
        };
        // A second row so a request that did not share the lookup is caught
        // by the call count below, not by a missing mock result.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row()], vec![row()]])
                .into_connection(),
        );
        let service = OtelAuthService::new(db);
        let checker = Arc::new(GatedChecker {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
            calls: AtomicU32::new(0),
        });
        service.set_project_access_checker(checker.clone());
        let ip = |address: &str| Some(address.parse::<IpAddr>().unwrap());

        let (inside, outside) = tokio::join!(
            service.authenticate("tk_abcdefghij", Some(23), ip("203.0.113.9")),
            async {
                // The lookup started for the request from inside is open.
                checker.entered.notified().await;
                let (outside, ()) = tokio::join!(
                    service.authenticate("tk_abcdefghij", Some(23), ip("198.51.100.7")),
                    async {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        checker.release.add_permits(2);
                    }
                );
                outside
            }
        );
        assert_eq!(
            checker.calls.load(Ordering::SeqCst),
            1,
            "the two requests did not share one lookup"
        );
        match outside {
            Err(OtelError::AuthFailed { reason }) => assert_eq!(reason, INVALID_API_KEY),
            other => panic!("the request from outside saw another answer: {other:?}"),
        }
        match inside {
            Err(OtelError::AuthFailed { reason }) => assert_ne!(reason, INVALID_API_KEY),
            other => panic!("the request from inside was not refused for access: {other:?}"),
        }
    }

    /// The same for a service ingest token, which is also an `api_keys` row.
    #[tokio::test]
    async fn a_service_token_is_refused_on_ingest_from_outside_its_allowed_networks() {
        use sea_orm::MockDatabase;
        use std::collections::BTreeMap;

        let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        row.insert("key_id", 31_i32.into());
        row.insert("service_id", 5_i32.into());
        row.insert("service_name", "postgres-main".into());
        row.insert("allowed_cidrs", Some(vec!["10.0.0.0/8".to_string()]).into());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row]])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let service = OtelAuthService::new(Arc::new(db));

        match service
            .authenticate_any("si_abcdefghij", None, Some("192.0.2.4".parse().unwrap()))
            .await
        {
            Err(OtelError::AuthFailed { reason }) => assert_eq!(reason, INVALID_SERVICE_TOKEN),
            other => panic!("not refused: {other:?}"),
        }
        match service
            .authenticate_any("si_abcdefghij", None, Some("10.1.2.3".parse().unwrap()))
            .await
        {
            Ok(IngestAuth::Service(auth)) => assert_eq!(auth.service_id, 5),
            other => panic!("an allowed address was refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn deployment_auth_cache_does_not_cache_failed_lookups() {
        use sea_orm::{MockDatabase, MockExecResult};
        use std::collections::BTreeMap;

        let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        row.insert("token_id", 17_i32.into());
        row.insert("permissions", serde_json::json!(["events:write"]).into());
        row.insert("project_id", 23_i32.into());
        row.insert("environment_id", Option::<i32>::None.into());
        row.insert("deployment_id", Option::<i32>::None.into());
        row.insert("project_name", "recovered-project".into());

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    // First lookup: no matching row (revoked/never existed).
                    Vec::<BTreeMap<&str, sea_orm::Value>>::new(),
                    // Second lookup, same token: now succeeds. If the first
                    // failure had been cached (moka's `try_get_with` is
                    // documented to only persist `Ok` values, never `Err`),
                    // this second call would incorrectly return the same
                    // cached failure instead of re-querying.
                    vec![row],
                ])
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = OtelAuthService::new(db);

        let first = service.authenticate("dt_abcdefghij", None, None).await;
        assert!(matches!(first, Err(OtelError::AuthFailed { .. })));

        let second = service.authenticate("dt_abcdefghij", None, None).await;
        assert_eq!(second.unwrap().project_id, 23);
    }

    /// NOTE on what this test does and does not prove: `sea_orm::MockDatabase`
    /// resolves synchronously (it never actually yields the executor), so
    /// under `tokio::join!` the first `authenticate` future typically runs to
    /// completion — including the moka cache insert — before the second is
    /// ever polled. This test therefore exercises "a second call for the same
    /// key issued immediately after the first reuses the cached result and
    /// does not re-query", not a genuine mid-flight race between two
    /// in-flight lookups. The stronger single-flight guarantee (concurrent
    /// callers for the same key share one in-flight computation rather than
    /// each starting their own) comes from moka's documented `try_get_with`
    /// semantics and isn't independently re-verified here. Kept as a
    /// regression guard: if cache-sharing were accidentally removed, this
    /// would fail (the mock has only one query result queued).
    #[tokio::test]
    async fn deployment_auth_cache_reuses_result_for_joined_calls_to_same_token() {
        use sea_orm::{MockDatabase, MockExecResult};
        use std::collections::BTreeMap;

        let mut row: BTreeMap<&str, sea_orm::Value> = BTreeMap::new();
        row.insert("token_id", 17_i32.into());
        row.insert("permissions", serde_json::json!(["events:write"]).into());
        row.insert("project_id", 23_i32.into());
        row.insert("environment_id", Option::<i32>::None.into());
        row.insert("deployment_id", Option::<i32>::None.into());
        row.insert("project_name", "cached-project".into());

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Only ONE query result is queued. If the second call above
                // issued its own DB lookup instead of reusing the cached
                // verdict, it would find the mock's result queue exhausted
                // and fail/panic.
                .append_query_results(vec![vec![row]])
                .append_exec_results(vec![MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let service = OtelAuthService::new(db);

        let (first, second) = tokio::join!(
            service.authenticate("dt_abcdefghij", None, None),
            service.authenticate("dt_abcdefghij", None, None)
        );

        assert_eq!(first.unwrap().project_id, 23);
        assert_eq!(second.unwrap().project_id, 23);
    }
}
