// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_plugin_protocol::channel::{PluginActorInfo, PluginHostPermission};

use crate::scope::{PluginWriteArea, MAX_WRITE_PROJECTS};
use crate::service_runtime::ServiceBinding;
use temps_auth::permissions::Permission;
use temps_auth::{GrantedProjects, PluginReadAccess};
use thiserror::Error;

pub const MAX_PROMPT_BYTES: u32 = 65_536;
pub const MAX_SYSTEM_BYTES: usize = 16_384;
pub const MAX_OUTPUT_TOKENS: u32 = 4_096;
/// Most projects one read permission may be limited to.
pub const MAX_READ_PROJECTS: usize = 1_000;

/// The host permissions that read project data, and so can be limited to some
/// projects.
pub const LIMITABLE_PERMISSIONS: [PluginHostPermission; 5] = [
    PluginHostPermission::ProjectsRead,
    PluginHostPermission::EnvironmentsRead,
    PluginHostPermission::DeploymentsRead,
    PluginHostPermission::ApiRead,
    PluginHostPermission::EventsRead,
];

/// The projects a permission reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PluginPermissionScope {
    /// The permission: a platform permission such as
    /// `vulnerability_scans:read`, or a host permission such as
    /// `projects_read`.
    pub permission: String,
    /// The only projects it reaches. Null: every project.
    pub project_ids: Option<Vec<i32>>,
}

impl PluginPermissionScope {
    pub fn projects(&self) -> GrantedProjects {
        match &self.project_ids {
            None => GrantedProjects::All,
            Some(ids) => GrantedProjects::Only(ids.iter().copied().collect()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PluginGrantConfig {
    pub permissions: Vec<PluginHostPermission>,
    pub ai_daily_call_limit: u32,
    pub ai_max_output_tokens: u32,
    /// What a plugin granted `api_write` may change. Empty: nothing.
    #[serde(default)]
    pub write_areas: Vec<PluginWriteArea>,
    /// The only projects those changes may touch. Absent: every project.
    #[serde(default)]
    pub write_project_ids: Option<Vec<i32>>,
    /// The platform read permissions granted, each with the projects it
    /// reaches. Absent in a request: keep what is granted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_permissions: Option<Vec<PluginPermissionScope>>,
    /// Limits for entries of `permissions` that read project data. One that
    /// is not listed reaches every project. Absent in a request: keep the
    /// limits that are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_projects: Option<Vec<PluginPermissionScope>>,
}

impl PluginGrantConfig {
    /// Whether this change could give a plugin more to read than it has, so
    /// that an administrator's change is accepted only with the revision it
    /// was decided on: without it, a change decided on grants read earlier
    /// would put back a read another administrator took away since.
    ///
    /// That is a change naming any platform permission, and any change of the
    /// projects host permissions are limited to while host permissions stay
    /// granted: a limit left out, or an empty list, removes the limit, and the
    /// permission then reaches every project. Leaving both fields out keeps
    /// them as they are; an empty `api_permissions` revokes them all, and
    /// limits do not matter once no host permission is granted, so neither
    /// needs a revision.
    pub fn needs_revision(&self) -> bool {
        let names_any = self
            .api_permissions
            .as_ref()
            .is_some_and(|scopes| !scopes.is_empty());
        let changes_limits = self.permission_projects.is_some() && !self.permissions.is_empty();
        names_any || changes_limits
    }

    /// The platform permissions granted, without those no plugin may hold and
    /// those this build does not know.
    pub fn granted_api_permissions(&self) -> Vec<(Permission, GrantedProjects)> {
        self.api_permissions
            .iter()
            .flatten()
            .filter_map(|scope| {
                let permission = Permission::from_str(&scope.permission)?;
                matches!(
                    permission.plugin_read_access(),
                    PluginReadAccess::PerProject | PluginReadAccess::WholeInstance
                )
                .then(|| (permission, scope.projects()))
            })
            .collect()
    }

    /// Whether an event of `project_id` may be delivered. One that belongs to
    /// no project is not delivered to a plugin limited to some.
    pub fn delivers_event_of(&self, project_id: Option<i32>) -> bool {
        let events = PluginHostPermission::EventsRead;
        self.permissions.contains(&events)
            && match (self.projects_of(events), project_id) {
                (GrantedProjects::All, _) => true,
                (projects, Some(project_id)) => projects.contains(project_id),
                (GrantedProjects::Only(_), None) => false,
            }
    }

    /// The projects a host permission reaches, whether or not it is granted.
    pub fn projects_of(&self, permission: PluginHostPermission) -> GrantedProjects {
        self.permission_projects
            .iter()
            .flatten()
            .find(|scope| scope.permission == permission.as_str())
            .map_or(GrantedProjects::All, PluginPermissionScope::projects)
    }
}

impl Default for PluginGrantConfig {
    fn default() -> Self {
        Self {
            permissions: Vec::new(),
            ai_daily_call_limit: 100,
            ai_max_output_tokens: 1_024,
            write_areas: Vec::new(),
            write_project_ids: None,
            api_permissions: None,
            permission_projects: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PluginGrants {
    pub actor: PluginActorInfo,
    pub config: PluginGrantConfig,
    /// Changes whenever what is granted changes, so a save can be refused
    /// when it was decided on grants that are no longer current.
    pub revision: String,
}

/// SQL for the revision of the grants `grants` of actor `actor`: a digest of
/// everything a grant decides, read with the same defaults as a plugin with
/// no grants row. Writes that change nothing leave it as it was.
fn revision_sql(actor: &str, grants: &str) -> String {
    format!(
        "md5(concat_ws('|',{actor}::text,COALESCE({grants}.permissions,ARRAY[]::text[])::text,COALESCE({grants}.ai_daily_call_limit,100)::text,COALESCE({grants}.ai_max_output_tokens,1024)::text,COALESCE({grants}.write_areas,ARRAY[]::text[])::text,COALESCE({grants}.write_project_ids::text,'all'),COALESCE({grants}.api_permissions,'[]'::jsonb)::text,COALESCE({grants}.permission_projects,'[]'::jsonb)::text))"
    )
}

/// A plugin that runs as a Temps service, as its actor row records it.
#[derive(Debug, Clone)]
pub struct StoredServicePlugin {
    pub name: String,
    /// The service and environment it runs as; `None` once either has been
    /// deleted.
    pub binding: Option<ServiceBinding>,
    /// The manifest it last answered with.
    pub manifest: Option<temps_plugin_protocol::PluginManifest>,
    /// Who stands behind the plugin.
    pub tier: crate::tier::PluginTier,
    /// The build it is pinned to, and the update that waits, if any.
    pub pin: crate::updates::BuildPin,
    /// An administrator switched it off: Temps attaches to nothing.
    pub disabled: bool,
    pub disabled_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The user who switched it off, while that user exists.
    pub disabled_by: Option<i32>,
}

#[derive(Debug, Error)]
pub enum GrantError {
    #[error(
        "AI consent was saved for plugin '{plugin_name}', but publishing tools failed: {source}"
    )]
    AiToolsPublication { plugin_name: String, source: DbErr },
    #[error("Plugin actor for '{plugin_name}' was not found or is inactive")]
    NotFound { plugin_name: String },
    #[error("Invalid grant configuration for plugin '{plugin_name}': {reason}")]
    Invalid { plugin_name: String, reason: String },
    #[error("Plugin actor for '{plugin_name}' changed while grants were being approved")]
    ActorChanged { plugin_name: String },
    #[error(
        "The grants of plugin '{plugin_name}' were changed since they were read; read them again and reapply the change"
    )]
    Stale { plugin_name: String },
    #[error(
        "A change of plugin '{plugin_name}' that grants platform permissions or changes the projects its permissions are limited to must include the revision of the grants it was decided on; read them and send their revision"
    )]
    RevisionRequired { plugin_name: String },
    #[error("Database operation '{operation}' failed for plugin '{plugin_name}': {source}")]
    Database {
        plugin_name: String,
        operation: &'static str,
        source: DbErr,
    },
}

#[derive(Clone)]
pub struct PluginGrantService {
    db: Arc<DatabaseConnection>,
}

impl PluginGrantService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Bind a candidate without mutating the durable actor. Same-source
    /// upgrades reuse their actor; a different source receives a provisional,
    /// default-deny identity until activation commits it.
    pub async fn prepare_actor(
        &self,
        plugin_name: &str,
        source_identity: &str,
    ) -> Result<PluginGrants, GrantError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id::text AS id,source_identity FROM external_plugin_actors WHERE plugin_name=$1 AND active=TRUE",
                [plugin_name.into()],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "prepare candidate actor",
                source,
            })?;
        if let Some(row) = row {
            let current_source: String =
                row.try_get("", "source_identity")
                    .map_err(|source| GrantError::Database {
                        plugin_name: plugin_name.into(),
                        operation: "decode candidate actor source",
                        source,
                    })?;
            if current_source == source_identity {
                return self.get(plugin_name).await;
            }
        }
        Ok(PluginGrants {
            actor: PluginActorInfo {
                id: uuid::Uuid::new_v4().to_string(),
                name: plugin_name.into(),
                active: false,
            },
            config: PluginGrantConfig::default(),
            revision: String::new(),
        })
    }

    pub async fn ensure_actor(
        &self,
        plugin_name: &str,
        sha256: &str,
        source_identity: &str,
    ) -> Result<PluginGrants, GrantError> {
        let id = uuid::Uuid::new_v4();
        // A reinstallation never inherits the previous actor's authority.
        // Active, authenticated upgrades retain the actor but cannot expand
        // its grants; source-conflict checks happen before activation. Startup
        // also reconciles a verified binary activated before a crash: AI consent
        // belongs to that binary, even if activation's database commit was lost.
        let transaction = self
            .db
            .begin()
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "begin actor binding",
                source,
            })?;
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                [plugin_name.into()],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "lock actor identity",
                source,
            })?;
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "DELETE FROM external_plugin_actors WHERE plugin_name=$1 AND (active=FALSE OR source_identity<>$2)",
                [plugin_name.into(), source_identity.into()],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "rotate actor",
                source,
            })?;
        transaction.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "INSERT INTO external_plugin_actors (id, plugin_name, binary_sha256, source_identity, active) VALUES ($1,$2,$3,$4,TRUE) ON CONFLICT (plugin_name) DO UPDATE SET ai_tools_enabled=CASE WHEN external_plugin_actors.binary_sha256 IS DISTINCT FROM EXCLUDED.binary_sha256 THEN FALSE ELSE external_plugin_actors.ai_tools_enabled END,binary_sha256=EXCLUDED.binary_sha256,updated_at=NOW()",
            [id.into(), plugin_name.into(), sha256.into(), source_identity.into()])).await
            .map_err(|source| GrantError::Database { plugin_name: plugin_name.into(), operation: "ensure actor", source })?;
        let bound_id: String = transaction
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id::text AS id FROM external_plugin_actors WHERE plugin_name=$1 AND active=TRUE",
                [plugin_name.into()],
            ))
            .await
            .map_err(|source| GrantError::Database { plugin_name: plugin_name.into(), operation: "read bound actor", source })?
            .ok_or_else(|| GrantError::NotFound { plugin_name: plugin_name.into() })?
            .try_get("", "id")
            .map_err(|source| GrantError::Database { plugin_name: plugin_name.into(), operation: "decode bound actor", source })?;
        transaction
            .commit()
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "commit actor binding",
                source,
            })?;
        let grants = self.get(plugin_name).await?;
        if grants.actor.id != bound_id {
            return Err(GrantError::NotFound {
                plugin_name: plugin_name.into(),
            });
        }
        Ok(grants)
    }

    /// Where the active actor of `plugin_name` was installed from, or `None`
    /// when the plugin has no active actor.
    pub async fn active_source(&self, plugin_name: &str) -> Result<Option<String>, GrantError> {
        let database = |operation| {
            move |source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation,
                source,
            }
        };
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT source_identity FROM external_plugin_actors WHERE plugin_name=$1 AND active=TRUE",
                [plugin_name.into()],
            ))
            .await
            .map_err(database("read actor source"))?;
        match row {
            None => Ok(None),
            Some(row) => row
                .try_get("", "source_identity")
                .map(Some)
                .map_err(database("decode actor source")),
        }
    }

    /// Record that the active actor of `plugin_name` runs as a Temps service,
    /// the manifest it answered with, and the build Temps attached to: that
    /// build becomes the approved one, and no update waits any more.
    ///
    /// The build becomes the actor's own here too, with the pin and not
    /// before: consent to AI tools belongs to a build, so it ends when the
    /// build changes, and a build that never got as far as being attached
    /// must not have ended it for the one still approved.
    pub async fn bind_service(
        &self,
        plugin_name: &str,
        binding: ServiceBinding,
        manifest: &temps_plugin_protocol::PluginManifest,
        build: &str,
        deployment_id: i32,
    ) -> Result<(), GrantError> {
        // What an earlier build was allowed and this build no longer asks
        // for is taken away with it. Otherwise a later build that asks for
        // it again would have it at once, without anyone choosing to allow
        // it, although its review says the permission is new. A platform
        // permission must have been asked for by the build before as well: a
        // change of grants that was saved while that build was bound may have
        // put back one it dropped.
        let requested = manifest
            .host_permissions
            .iter()
            .map(|permission| permission.as_str().to_string())
            .collect::<Vec<_>>();
        let requested_api = manifest
            .api_permissions
            .iter()
            .map(|request| request.permission.clone())
            .collect::<Vec<_>>();
        let manifest = serde_json::to_value(manifest).map_err(|error| GrantError::Invalid {
            plugin_name: plugin_name.into(),
            reason: format!("its manifest cannot be stored: {error}"),
        })?;
        // Both writes or neither: a build whose pin could not be saved must
        // not have cost the approved build the permissions it was granted.
        // Dropping the transaction on any early return rolls it back.
        let transaction = self
            .db
            .begin()
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "begin binding its service",
                source,
            })?;
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE external_plugin_grants g SET permissions=ARRAY(SELECT p FROM unnest(g.permissions) AS p WHERE p = ANY($2::text[])),api_permissions=COALESCE((SELECT jsonb_agg(p) FROM jsonb_array_elements(g.api_permissions) AS p WHERE p->>'permission' = ANY($3::text[]) AND (a.manifest IS NULL OR EXISTS (SELECT 1 FROM jsonb_array_elements(COALESCE(a.manifest->'api_permissions','[]'::jsonb)) AS asked WHERE asked->>'permission' = p->>'permission'))),'[]'::jsonb) FROM external_plugin_actors a WHERE g.actor_id=a.id AND a.plugin_name=$1 AND a.active=TRUE",
                [plugin_name.into(), requested.into(), requested_api.into()],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "drop the grants its build no longer asks for",
                source,
            })?;
        let result = transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE external_plugin_actors SET isolation='service',project_id=$2,environment_id=$3,manifest=$4,tier=$5,pinned_build=$6,pinned_deployment_id=$7,ai_tools_enabled=CASE WHEN binary_sha256 IS DISTINCT FROM $6 THEN FALSE ELSE ai_tools_enabled END,binary_sha256=$6,pending_build=NULL,pending_deployment_id=NULL,pending_manifest=NULL,pending_review=NULL,pending_since=NULL,updated_at=NOW() WHERE plugin_name=$1 AND active=TRUE",
                [
                    plugin_name.into(),
                    binding.project_id.into(),
                    binding.environment_id.into(),
                    manifest.into(),
                    crate::tier::PluginTier::of_added_service().as_str().into(),
                    build.into(),
                    deployment_id.into(),
                ],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "bind service",
                source,
            })?;
        if result.rows_affected() != 1 {
            return Err(GrantError::NotFound {
                plugin_name: plugin_name.into(),
            });
        }
        transaction
            .commit()
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "save the binding of its service",
                source,
            })
    }

    /// Record that an administrator switched the active plugin `plugin_name`
    /// off (`by` is who) or on again.
    pub async fn set_disabled(
        &self,
        plugin_name: &str,
        disabled: Option<i32>,
    ) -> Result<(), GrantError> {
        let result = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE external_plugin_actors SET disabled=$2, \
                 disabled_at=CASE WHEN $2 THEN NOW() ELSE NULL END, disabled_by=$3, \
                 updated_at=NOW() \
                 WHERE plugin_name=$1 AND active=TRUE",
                [
                    plugin_name.into(),
                    disabled.is_some().into(),
                    disabled.into(),
                ],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "record whether the plugin is disabled",
                source,
            })?;
        if result.rows_affected() != 1 {
            return Err(GrantError::NotFound {
                plugin_name: plugin_name.into(),
            });
        }
        Ok(())
    }

    /// Every active plugin that runs as a Temps service, in one query.
    pub async fn service_plugins(&self) -> Result<Vec<StoredServicePlugin>, GrantError> {
        self.stored_service_plugins(None).await
    }

    /// The active plugins that run as a Temps service among `names`, in one
    /// query: what one page of the list needs, and no more.
    pub async fn service_plugins_named(
        &self,
        names: &[String],
    ) -> Result<Vec<StoredServicePlugin>, GrantError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        self.stored_service_plugins(Some(names)).await
    }

    async fn stored_service_plugins(
        &self,
        names: Option<&[String]>,
    ) -> Result<Vec<StoredServicePlugin>, GrantError> {
        let database = |source| GrantError::Database {
            plugin_name: "*".into(),
            operation: "list service plugins",
            source,
        };
        let named = if names.is_some() {
            " AND plugin_name = ANY($1)"
        } else {
            ""
        };
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT plugin_name, project_id, environment_id, tier, disabled, disabled_at, disabled_by, {} FROM external_plugin_actors WHERE active=TRUE AND isolation='service'{named} ORDER BY plugin_name",
                    crate::updates::BuildPin::COLUMNS
                ),
                names.map(|names| vec![names.to_vec().into()]).unwrap_or_default(),
            ))
            .await
            .map_err(database)?;
        let mut plugins = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get("", "plugin_name").map_err(database)?;
            let project_id: Option<i32> = row.try_get("", "project_id").map_err(database)?;
            let environment_id: Option<i32> =
                row.try_get("", "environment_id").map_err(database)?;
            let tier: String = row.try_get("", "tier").map_err(database)?;
            let pin = crate::updates::BuildPin::from_row(&row).map_err(database)?;
            plugins.push(StoredServicePlugin {
                disabled: row.try_get("", "disabled").map_err(database)?,
                disabled_at: row.try_get("", "disabled_at").map_err(database)?,
                disabled_by: row.try_get("", "disabled_by").map_err(database)?,
                tier: crate::tier::PluginTier::from_stored(&tier),
                binding: project_id
                    .zip(environment_id)
                    .map(|(project_id, environment_id)| ServiceBinding {
                        project_id,
                        environment_id,
                    }),
                // A manifest this build cannot read is the same as none: the
                // plugin answers a current one when it is next attached to.
                manifest: pin.approved.clone(),
                pin,
                name,
            });
        }
        Ok(plugins)
    }

    pub async fn get(&self, plugin_name: &str) -> Result<PluginGrants, GrantError> {
        let row = self.db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            format!("SELECT a.id::text AS id,{} AS revision,a.plugin_name,a.active,COALESCE(g.permissions,ARRAY[]::text[]) AS permissions,COALESCE(g.ai_daily_call_limit,100) AS ai_daily_call_limit,COALESCE(g.ai_max_output_tokens,1024) AS ai_max_output_tokens,COALESCE(g.write_areas,ARRAY[]::text[]) AS write_areas,g.write_project_ids,COALESCE(g.api_permissions,'[]'::jsonb) AS api_permissions,COALESCE(g.permission_projects,'[]'::jsonb) AS permission_projects FROM external_plugin_actors a LEFT JOIN external_plugin_grants g ON g.actor_id=a.id WHERE a.plugin_name=$1 AND a.active=TRUE", revision_sql("a.id", "g")),
            [plugin_name.into()])).await
            .map_err(|source| GrantError::Database { plugin_name: plugin_name.into(), operation: "read grants", source })?
            .ok_or_else(|| GrantError::NotFound { plugin_name: plugin_name.into() })?;
        let raw: Vec<String> =
            row.try_get("", "permissions")
                .map_err(|source| GrantError::Database {
                    plugin_name: plugin_name.into(),
                    operation: "decode grants",
                    source,
                })?;
        let permissions = raw
            .iter()
            .map(|value| {
                parse_permission(value).ok_or_else(|| GrantError::Invalid {
                    plugin_name: plugin_name.into(),
                    reason: format!("unknown stored permission '{value}'"),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let daily: i32 =
            row.try_get("", "ai_daily_call_limit")
                .map_err(|source| GrantError::Database {
                    plugin_name: plugin_name.into(),
                    operation: "decode daily AI limit",
                    source,
                })?;
        let output: i32 =
            row.try_get("", "ai_max_output_tokens")
                .map_err(|source| GrantError::Database {
                    plugin_name: plugin_name.into(),
                    operation: "decode AI token limit",
                    source,
                })?;
        let decode = |operation: &'static str| {
            move |source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation,
                source,
            }
        };
        let stored_areas: Vec<String> = row
            .try_get("", "write_areas")
            .map_err(decode("decode write areas"))?;
        // An area this build does not know grants nothing.
        let mut write_areas: Vec<PluginWriteArea> = stored_areas
            .iter()
            .filter_map(|value| PluginWriteArea::from_stored(value))
            .collect();
        write_areas.sort();
        let write_project_ids: Option<Vec<i32>> = row
            .try_get("", "write_project_ids")
            .map_err(decode("decode write projects"))?;
        // A stored scope this build cannot read must not be mistaken for "no
        // limit", so it fails the read, and with it the call it was for.
        let scopes = |column: &'static str| {
            let stored: serde_json::Value = row
                .try_get("", column)
                .map_err(decode("decode permission scopes"))?;
            serde_json::from_value::<Vec<PluginPermissionScope>>(stored).map_err(|error| {
                GrantError::Invalid {
                    plugin_name: plugin_name.into(),
                    reason: format!("stored {column} cannot be read: {error}"),
                }
            })
        };
        let api_permissions = scopes("api_permissions")?;
        let permission_projects = scopes("permission_projects")?;
        Ok(PluginGrants {
            actor: PluginActorInfo {
                id: row
                    .try_get("", "id")
                    .map_err(|source| GrantError::Database {
                        plugin_name: plugin_name.into(),
                        operation: "decode actor id",
                        source,
                    })?,
                name: plugin_name.into(),
                active: true,
            },
            config: PluginGrantConfig {
                permissions,
                ai_daily_call_limit: daily.max(0) as u32,
                ai_max_output_tokens: output.max(0) as u32,
                write_areas,
                write_project_ids,
                api_permissions: Some(api_permissions),
                permission_projects: Some(permission_projects),
            },
            revision: row
                .try_get("", "revision")
                .map_err(decode("decode grants revision"))?,
        })
    }

    pub async fn update(
        &self,
        plugin_name: &str,
        config: PluginGrantConfig,
    ) -> Result<PluginGrants, GrantError> {
        validate(plugin_name, &config)?;
        let current = self.get(plugin_name).await?;
        self.update_for_actor(plugin_name, &current.actor.id, config, None)
            .await
    }

    /// Replace the grants of `actor_id`. With `expected_revision`, only if
    /// they are still the grants of that revision: a decision made on grants
    /// someone has changed since is refused rather than undoing that change.
    pub async fn update_for_actor(
        &self,
        plugin_name: &str,
        actor_id: &str,
        config: PluginGrantConfig,
        expected_revision: Option<&str>,
    ) -> Result<PluginGrants, GrantError> {
        validate(plugin_name, &config)?;
        self.ensure_projects_exist(plugin_name, &config).await?;
        let encode = |scopes: &Option<Vec<PluginPermissionScope>>| {
            scopes
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|error| GrantError::Invalid {
                    plugin_name: plugin_name.into(),
                    reason: format!("the permission scopes cannot be stored: {error}"),
                })
        };
        let api_permissions = encode(&config.api_permissions)?;
        let permission_projects = encode(&config.permission_projects)?;
        let values = config
            .permissions
            .iter()
            .map(|p| p.as_str().to_string())
            .collect::<Vec<_>>();
        let areas = config
            .write_areas
            .iter()
            .map(|area| area.as_str().to_string())
            .collect::<Vec<_>>();
        // The revision is compared where the row is read and again on the
        // row a concurrent save may have written in between.
        let sql = format!(
            "INSERT INTO external_plugin_grants(actor_id,permissions,ai_daily_call_limit,ai_max_output_tokens,write_areas,write_project_ids,api_permissions,permission_projects) SELECT a.id,$3,$4,$5,$6,$7,COALESCE($8::jsonb,'[]'::jsonb),COALESCE($9::jsonb,'[]'::jsonb) FROM external_plugin_actors a LEFT JOIN external_plugin_grants g ON g.actor_id=a.id WHERE a.plugin_name=$1 AND a.id=$2::uuid AND a.active=TRUE AND ($10::text IS NULL OR {current}=$10) ON CONFLICT(actor_id) DO UPDATE SET permissions=EXCLUDED.permissions,ai_daily_call_limit=EXCLUDED.ai_daily_call_limit,ai_max_output_tokens=EXCLUDED.ai_max_output_tokens,write_areas=EXCLUDED.write_areas,write_project_ids=EXCLUDED.write_project_ids,api_permissions=COALESCE($8::jsonb,external_plugin_grants.api_permissions),permission_projects=COALESCE($9::jsonb,external_plugin_grants.permission_projects),updated_at=NOW() WHERE $10::text IS NULL OR {stored}=$10",
            current = revision_sql("a.id", "g"),
            stored = revision_sql("external_plugin_grants.actor_id", "external_plugin_grants"),
        );
        let result = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                [
                    plugin_name.into(),
                    actor_id.into(),
                    values.into(),
                    (config.ai_daily_call_limit as i32).into(),
                    (config.ai_max_output_tokens as i32).into(),
                    areas.into(),
                    config.write_project_ids.clone().into(),
                    api_permissions.into(),
                    permission_projects.into(),
                    expected_revision.map(str::to_string).into(),
                ],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: plugin_name.into(),
                operation: "update grants",
                source,
            })?;
        if result.rows_affected() != 1 {
            // Nothing was written: either the actor was replaced, or, with a
            // revision, the grants changed since they were read.
            if expected_revision.is_some() {
                if let Ok(current) = self.get(plugin_name).await {
                    if current.actor.id == actor_id {
                        return Err(GrantError::Stale {
                            plugin_name: plugin_name.into(),
                        });
                    }
                }
            }
            return Err(GrantError::ActorChanged {
                plugin_name: plugin_name.into(),
            });
        }
        self.get(plugin_name).await
    }

    /// A limit to some projects may only name projects that exist: a limit
    /// to a project that was deleted, or mistyped, would look like a limit
    /// and allow nothing.
    async fn ensure_projects_exist(
        &self,
        plugin_name: &str,
        config: &PluginGrantConfig,
    ) -> Result<(), GrantError> {
        let scoped = config
            .api_permissions
            .iter()
            .chain(&config.permission_projects)
            .flatten()
            .filter_map(|scope| scope.project_ids.as_ref())
            .flatten();
        let mut projects = config
            .write_project_ids
            .iter()
            .flatten()
            .chain(scoped)
            .copied()
            .collect::<Vec<_>>();
        if projects.is_empty() {
            return Ok(());
        }
        projects.sort_unstable();
        projects.dedup();
        let database = |source| GrantError::Database {
            plugin_name: plugin_name.into(),
            operation: "check the projects a plugin is limited to",
            source,
        };
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id FROM projects WHERE id = ANY($1) AND deleted_at IS NULL",
                [projects.clone().into()],
            ))
            .await
            .map_err(database)?;
        let mut existing = Vec::with_capacity(rows.len());
        for row in rows {
            existing.push(row.try_get::<i32>("", "id").map_err(database)?);
        }
        match projects.iter().find(|id| !existing.contains(id)) {
            None => Ok(()),
            Some(missing) => Err(GrantError::Invalid {
                plugin_name: plugin_name.into(),
                reason: format!("project {missing} does not exist, so a permission or a change cannot be limited to it"),
            }),
        }
    }

    /// Give up the name a service reserved and never got to keep: its actor
    /// was recorded when its first channel was opened, and Temps stopped
    /// before the service was saved. Nothing lists such a plugin, so nothing
    /// else could remove it. Returns whether a name was released.
    ///
    /// A plugin installed from anywhere else, and a service that was saved,
    /// are left alone.
    pub async fn release_unsaved_service(&self, plugin_name: &str) -> Result<bool, GrantError> {
        let released = self.db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "UPDATE external_plugin_actors SET active=FALSE,updated_at=NOW() WHERE plugin_name=$1 AND active=TRUE AND isolation<>'service' AND source_identity LIKE 'service:%'", [plugin_name.into()])).await
            .map_err(|source| GrantError::Database { plugin_name: plugin_name.into(), operation: "release the name of a service that was never saved", source })?;
        Ok(released.rows_affected() > 0)
    }

    /// Set the service `project_id` aside for a plugin, on behalf of the
    /// user `by`. From now on the API refuses the service's deployment
    /// tokens, whether or not it has been deployed yet. Doing it again
    /// changes nothing.
    pub async fn reserve_service(&self, project_id: i32, by: i32) -> Result<(), GrantError> {
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO plugin_service_reservations (project_id, reserved_by) \
                 VALUES ($1, $2) ON CONFLICT (project_id) DO NOTHING",
                [project_id.into(), by.into()],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: format!("service:{project_id}"),
                operation: "set a service aside for a plugin",
                source,
            })?;
        Ok(())
    }

    /// The plugin that runs as the service `project_id`, when one does.
    pub async fn plugin_of_service(&self, project_id: i32) -> Result<Option<String>, GrantError> {
        let database = |source| GrantError::Database {
            plugin_name: format!("service:{project_id}"),
            operation: "read the plugin a service runs",
            source,
        };
        self.db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT plugin_name FROM external_plugin_actors \
                 WHERE project_id=$1 AND active=TRUE AND isolation='service' LIMIT 1",
                [project_id.into()],
            ))
            .await
            .map_err(database)?
            .map(|row| row.try_get::<String>("", "plugin_name").map_err(database))
            .transpose()
    }

    /// Give back a service that was set aside for a plugin and never became
    /// one: the API takes its deployment tokens again. Returns whether it
    /// was set aside.
    pub async fn release_service(&self, project_id: i32) -> Result<bool, GrantError> {
        let released = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "DELETE FROM plugin_service_reservations WHERE project_id=$1",
                [project_id.into()],
            ))
            .await
            .map_err(|source| GrantError::Database {
                plugin_name: format!("service:{project_id}"),
                operation: "give back a service that was set aside for a plugin",
                source,
            })?;
        Ok(released.rows_affected() > 0)
    }

    /// Take a plugin's actor away. A service that was set aside for the
    /// plugin is released in the same statement: once the plugin is removed
    /// its service is an ordinary one again, deployment token included.
    pub async fn revoke_actor(&self, plugin_name: &str) -> Result<(), GrantError> {
        self.db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "WITH revoked AS (UPDATE external_plugin_actors SET active=FALSE,updated_at=NOW() WHERE plugin_name=$1 RETURNING project_id) \
             DELETE FROM plugin_service_reservations WHERE project_id IN (SELECT project_id FROM revoked WHERE project_id IS NOT NULL)", [plugin_name.into()])).await
            .map_err(|source| GrantError::Database { plugin_name: plugin_name.into(), operation: "revoke actor", source })?;
        Ok(())
    }

    pub async fn consume_ai_call(
        &self,
        grants: &PluginGrants,
        requested_tokens: u32,
    ) -> Result<bool, GrantError> {
        let row = self.db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "WITH eligible AS (SELECT a.id,g.ai_daily_call_limit AS call_limit FROM external_plugin_actors a JOIN external_plugin_grants g ON g.actor_id=a.id WHERE a.plugin_name=$1 AND a.id=$2::uuid AND a.active=TRUE AND g.permissions @> ARRAY['ai_generate']::text[] AND g.ai_max_output_tokens >= $3) INSERT INTO external_plugin_ai_usage(actor_id,usage_date,calls) SELECT id,CURRENT_DATE,1 FROM eligible WHERE call_limit>0 ON CONFLICT(actor_id,usage_date) DO UPDATE SET calls=external_plugin_ai_usage.calls+1 WHERE external_plugin_ai_usage.calls < (SELECT call_limit FROM eligible) RETURNING calls",
            [grants.actor.name.clone().into(), grants.actor.id.clone().into(), (requested_tokens as i32).into()])).await
            .map_err(|source| GrantError::Database { plugin_name: grants.actor.name.clone(), operation: "consume AI quota", source })?;
        Ok(row.is_some())
    }
}

fn validate(plugin_name: &str, config: &PluginGrantConfig) -> Result<(), GrantError> {
    if config.ai_daily_call_limit > 10_000
        || config.ai_max_output_tokens == 0
        || config.ai_max_output_tokens > MAX_OUTPUT_TOKENS
    {
        return Err(GrantError::Invalid {
            plugin_name: plugin_name.into(),
            reason: format!(
                "daily calls must be <= 10000 and output tokens must be 1..={MAX_OUTPUT_TOKENS}"
            ),
        });
    }
    let invalid = |reason: String| GrantError::Invalid {
        plugin_name: plugin_name.into(),
        reason,
    };
    let may_write = config.permissions.contains(&PluginHostPermission::ApiWrite);
    if !may_write && (!config.write_areas.is_empty() || config.write_project_ids.is_some()) {
        return Err(invalid(
            "what a plugin may change can only be chosen together with the api_write permission"
                .to_string(),
        ));
    }
    let mut areas = config.write_areas.clone();
    areas.sort();
    areas.dedup();
    if areas.len() != config.write_areas.len() {
        return Err(invalid("an area to change is listed twice".to_string()));
    }
    if let Some(projects) = &config.write_project_ids {
        if projects.is_empty() {
            return Err(invalid(
                "a limit to some projects must list at least one; omit it to allow every project"
                    .to_string(),
            ));
        }
        if projects.len() > MAX_WRITE_PROJECTS {
            return Err(invalid(format!(
                "changes can be limited to at most {MAX_WRITE_PROJECTS} projects"
            )));
        }
        let mut unique = projects.clone();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() != projects.len() || projects.iter().any(|id| *id <= 0) {
            return Err(invalid(
                "the projects to limit changes to must be distinct positive ids".to_string(),
            ));
        }
    }
    validate_scopes(config).map_err(invalid)
}

/// What is wrong with the scopes of a grant, when something is.
fn validate_scopes(config: &PluginGrantConfig) -> Result<(), String> {
    let api = config.api_permissions.as_deref().unwrap_or_default();
    let limits = config.permission_projects.as_deref().unwrap_or_default();
    for scopes in [api, limits] {
        let mut names = scopes
            .iter()
            .map(|scope| scope.permission.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        if let Some(twice) = names.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(format!("the permission '{}' is listed twice", twice[0]));
        }
    }
    for scope in api {
        let name = &scope.permission;
        match Permission::from_str(name).map(|permission| permission.plugin_read_access()) {
            None => return Err(format!("this Temps has no permission '{name}'")),
            Some(PluginReadAccess::Never(area)) => {
                return Err(format!(
                    "'{name}' can never be granted to a plugin ({area})"
                ))
            }
            Some(PluginReadAccess::NotARead) => {
                return Err(format!(
                    "'{name}' does not only read, so it cannot be granted to a plugin"
                ))
            }
            Some(PluginReadAccess::WholeInstance) => {
                if scope.project_ids.is_some() {
                    return Err(format!(
                        "'{name}' reads data of the whole installation, so it cannot be limited to some projects"
                    ));
                }
            }
            Some(PluginReadAccess::PerProject) => {}
        }
    }
    for scope in limits {
        let name = &scope.permission;
        if !parse_permission(name)
            .is_some_and(|permission| LIMITABLE_PERMISSIONS.contains(&permission))
        {
            return Err(format!("'{name}' cannot be limited to some projects"));
        }
        if scope.project_ids.is_none() {
            return Err(format!(
                "a limit of '{name}' must list projects; leave it out to allow every project"
            ));
        }
    }
    for scope in api.iter().chain(limits) {
        let Some(projects) = &scope.project_ids else {
            continue;
        };
        let name = &scope.permission;
        if projects.is_empty() {
            return Err(format!(
                "'{name}' is limited to some projects but lists none; list at least one, or do not grant it"
            ));
        }
        if projects.len() > MAX_READ_PROJECTS {
            return Err(format!(
                "'{name}' can be limited to at most {MAX_READ_PROJECTS} projects"
            ));
        }
        let mut unique = projects.clone();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() != projects.len() || projects.iter().any(|id| *id <= 0) {
            return Err(format!(
                "the projects of '{name}' must be distinct positive ids"
            ));
        }
    }
    Ok(())
}

fn parse_permission(value: &str) -> Option<PluginHostPermission> {
    match value {
        "ai_generate" => Some(PluginHostPermission::AiGenerate),
        "projects_read" => Some(PluginHostPermission::ProjectsRead),
        "environments_read" => Some(PluginHostPermission::EnvironmentsRead),
        "deployments_read" => Some(PluginHostPermission::DeploymentsRead),
        "api_read" => Some(PluginHostPermission::ApiRead),
        "api_write" => Some(PluginHostPermission::ApiWrite),
        "events_read" => Some(PluginHostPermission::EventsRead),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    #[tokio::test]
    async fn update_for_actor_rejects_a_rotated_actor_without_granting_replacement() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
                .into_connection(),
        );
        let service = PluginGrantService::new(db);

        let result = service
            .update_for_actor(
                "rotated-plugin",
                "00000000-0000-0000-0000-000000000001",
                PluginGrantConfig::default(),
                None,
            )
            .await;

        assert!(matches!(
            result,
            Err(GrantError::ActorChanged { plugin_name }) if plugin_name == "rotated-plugin"
        ));
    }
}
