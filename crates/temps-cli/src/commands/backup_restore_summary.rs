// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The summary `temps backup restore` ends with: what was restored, and what
//! the operator still has to do before the restored server is ready.
//!
//! A restore brings back the control-plane database, the managed services in
//! the recovery set and the instance secrets. It does not bring back what
//! lives only on the old host: application containers, the preview gateway
//! container, the Temps Cloud link. The restore never redeploys applications
//! itself, because the old server may still be running them. Instead every
//! gap it can detect is listed here, with the page or command that closes it,
//! and the restore only says plain "success" when there is none.
//!
//! Collection is best effort: a check that cannot run becomes an item asking
//! the operator to verify that part by hand, never a failed restore.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sea_orm::{ConnectionTrait, DatabaseConnection, FromQueryResult, Statement};

/// The preview domain a fresh install uses; it names no server.
const DEFAULT_PREVIEW_DOMAIN: &str = "localho.st";

const RULE: &str = "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━";

/// Where the restored instance secrets came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SecretsOutcome {
    /// Written to these files in the data directory.
    InstalledInto(PathBuf),
    /// Supplied by the environment (stateless control plane) and checked
    /// against the recovery set.
    Injected,
}

/// One application environment whose current deployment has a container on
/// this host that is missing or stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AppToRedeploy {
    pub project: String,
    pub environment: String,
    pub missing_containers: Vec<String>,
    pub stopped_containers: Vec<String>,
}

/// What this host's Docker holds under a deployment's container name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContainerPresence {
    /// Running, or paused (Docker reports a paused container as running).
    Running,
    /// Exists but is not running. Nothing starts it again on its own: a
    /// restart policy only applies when the Docker daemon starts.
    Stopped,
    Missing,
}

/// One application environment the restore could not verify from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AppToCheck {
    pub project: String,
    pub environment: String,
    pub reason: AppCheckReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AppCheckReason {
    /// Its containers run on worker nodes, which this command cannot inspect.
    OnWorkerNodes(Vec<i32>),
    /// A static site: its files are served from storage this restore does
    /// not copy.
    StaticSite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AppsCheck {
    Checked {
        to_redeploy: Vec<AppToRedeploy>,
        to_check: Vec<AppToCheck>,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GatewayCheck {
    /// Disabled, absent (the server creates it) or already the restored one.
    Ready,
    /// A container under the restored name carries another shared secret.
    OtherSecret {
        container_name: String,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CloudLinkOutcome {
    /// No local link state, or state the restored key reads.
    Untouched,
    /// The state was written under another key; it was moved aside.
    MovedAside {
        from: PathBuf,
        to: PathBuf,
    },
    /// Stateless control plane: the link state is in the restored database.
    InDatabase,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AddressCheck {
    Settings {
        external_url: Option<String>,
        preview_domain: Option<String>,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RestoreReport {
    /// Managed services restored from the recovery set, as `name (type)`.
    pub restored_services: Vec<String>,
    /// Managed services in the restored control plane whose data is not in
    /// the recovery set, as `name (type)`.
    pub services_without_data: Vec<String>,
    pub secrets: SecretsOutcome,
    pub apps: AppsCheck,
    pub gateway: GatewayCheck,
    pub cloud_link: CloudLinkOutcome,
    pub addresses: AddressCheck,
}

impl RestoreReport {
    /// Everything still to do, in the order an operator should do it. Each
    /// entry is its lines, without numbering.
    fn to_do(&self) -> Vec<Vec<String>> {
        let mut items = Vec::new();

        match &self.apps {
            AppsCheck::Checked {
                to_redeploy,
                to_check,
            } => {
                if !to_redeploy.is_empty() {
                    let any_stopped = to_redeploy
                        .iter()
                        .any(|app| !app.stopped_containers.is_empty());
                    let mut lines = vec![format!(
                        "Redeploy {}. Their projects and settings were restored, but their containers {} on this host:",
                        count(to_redeploy.len(), "app", "apps"),
                        if any_stopped {
                            "are missing or stopped"
                        } else {
                            "do not exist"
                        }
                    )];
                    for app in to_redeploy {
                        let mut detail = Vec::new();
                        if !app.missing_containers.is_empty() {
                            detail.push(format!("missing: {}", app.missing_containers.join(", ")));
                        }
                        if !app.stopped_containers.is_empty() {
                            detail.push(format!("stopped: {}", app.stopped_containers.join(", ")));
                        }
                        lines.push(format!(
                            "    - {} / {} ({})",
                            app.project,
                            app.environment,
                            detail.join("; ")
                        ));
                    }
                    lines.push(
                        "  Start Temps, then on each project's Deployments page redeploy the latest deployment."
                            .to_string(),
                    );
                    lines.push(
                        "  The restore does not redeploy them itself: the old server may still be running them."
                            .to_string(),
                    );
                    items.push(lines);
                }
                if !to_check.is_empty() {
                    let mut lines = vec![format!(
                        "Check {} the restore could not verify from this host:",
                        count(to_check.len(), "app", "apps")
                    )];
                    for app in to_check {
                        let reason = match &app.reason {
                            AppCheckReason::OnWorkerNodes(nodes) => format!(
                                "runs on worker node{} {}",
                                if nodes.len() == 1 { "" } else { "s" },
                                nodes
                                    .iter()
                                    .map(i32::to_string)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                            AppCheckReason::StaticSite => {
                                "static site; its files are not part of a backup".to_string()
                            }
                        };
                        lines.push(format!(
                            "    - {} / {} ({})",
                            app.project, app.environment, reason
                        ));
                    }
                    lines.push(
                        "  After starting Temps, open each one; redeploy it if it does not answer."
                            .to_string(),
                    );
                    items.push(lines);
                }
            }
            AppsCheck::Failed(error) => items.push(vec![
                format!("Check every app: the restore could not tell which ones need redeploying ({error})."),
                "  After starting Temps, redeploy each app whose deployment has no running container."
                    .to_string(),
            ]),
        }

        if !self.services_without_data.is_empty() {
            let one = self.services_without_data.len() == 1;
            let mut lines = vec![format!(
                "Restore the data of {}. {} in the restored control plane, but this backup holds none of {} data:",
                count(
                    self.services_without_data.len(),
                    "managed service",
                    "managed services"
                ),
                if one { "It is" } else { "They are" },
                if one { "its" } else { "their" },
            )];
            lines.extend(
                self.services_without_data
                    .iter()
                    .map(|service| format!("    - {service}")),
            );
            lines.push(
                if one {
                    "  Start Temps, then restore it from one of its own backups on its Restore page, if it has any."
                } else {
                    "  Start Temps, then restore each from one of its own backups on its Restore page, if it has any."
                }
                .to_string(),
            );
            lines.push(
                "  `temps backup restore-service` can also restore a service, but only from a scheduled recovery set that includes it."
                    .to_string(),
            );
            items.push(lines);
        }

        match &self.gateway {
            GatewayCheck::Ready => {}
            GatewayCheck::OtherSecret { container_name } => items.push(vec![
                format!(
                    "Preview gateway: the container {container_name} on this Docker host was created by another Temps install, so the restored server will leave it running and serve no previews."
                ),
                "  If it is left over from this host's earlier install, start Temps and restart the gateway: Sandboxes > Settings > Preview (/sandboxes/settings/preview) > Restart, or `bunx @temps-sdk/cli preview-gateway restart`."
                    .to_string(),
                "  If another Temps instance on this host uses it, set a different container name and host port on that page instead."
                    .to_string(),
            ]),
            GatewayCheck::Failed(error) => items.push(vec![
                format!("Preview gateway: could not be checked ({error})."),
                "  After starting Temps, open Sandboxes > Settings > Preview (/sandboxes/settings/preview) and follow what it reports."
                    .to_string(),
            ]),
        }

        match &self.cloud_link {
            CloudLinkOutcome::Untouched | CloudLinkOutcome::InDatabase => {}
            CloudLinkOutcome::MovedAside { from, to } => items.push(vec![
                format!(
                    "Temps Cloud: this host's link state ({}) was written under a different encryption key, so the restored server could not read it. It was moved to {}.",
                    from.display(),
                    to.display()
                ),
                "  To link this server, connect it again from Settings > Temps Cloud (/settings/cloud)."
                    .to_string(),
            ]),
            CloudLinkOutcome::Failed(error) => items.push(vec![
                format!("Temps Cloud: the link state could not be checked ({error})."),
                "  After starting Temps, open Settings > Temps Cloud (/settings/cloud); if it reports the state as unreadable, follow its instructions."
                    .to_string(),
            ]),
        }

        match &self.addresses {
            AddressCheck::Settings {
                external_url,
                preview_domain,
            } => {
                let mut named = Vec::new();
                if let Some(url) = external_url {
                    named.push(format!("    external_url:   {url}"));
                }
                if let Some(domain) = preview_domain {
                    named.push(format!("    preview_domain: {domain}"));
                }
                if !named.is_empty() {
                    let mut lines = vec![
                        "Addresses: these restored settings name the old server, and only work here once its DNS points at this host:"
                            .to_string(),
                    ];
                    lines.extend(named);
                    lines.push(
                        "  Point their DNS at this host, or change them in Settings (/settings) under External URL and Preview domain."
                            .to_string(),
                    );
                    items.push(lines);
                }
            }
            AddressCheck::Failed(error) => items.push(vec![
                format!("Addresses: External URL and Preview domain could not be read ({error})."),
                "  Check them in Settings (/settings) once Temps is running.".to_string(),
            ]),
        }

        items
    }

    fn has_apps_to_redeploy(&self) -> bool {
        match &self.apps {
            AppsCheck::Checked { to_redeploy, .. } => !to_redeploy.is_empty(),
            AppsCheck::Failed(_) => true,
        }
    }

    /// The summary as printed, without colour.
    pub(super) fn render(&self) -> String {
        let to_do = self.to_do();
        let mut out = Vec::new();
        out.push(RULE.to_string());
        if to_do.is_empty() {
            out.push("   ✅ Backup restored successfully!".to_string());
        } else {
            out.push(format!(
                "   ⚠️  Backup restored, but {} still {} you before this server is ready",
                count(to_do.len(), "thing", "things"),
                if to_do.len() == 1 { "needs" } else { "need" }
            ));
        }
        out.push(RULE.to_string());
        out.push(String::new());

        out.push("Restored:".to_string());
        out.push(
            "  ✓ Control plane: projects, environments, domains, variables, users and settings"
                .to_string(),
        );
        if self.restored_services.is_empty() {
            out.push("  ✓ Managed services: none in this backup".to_string());
        } else {
            out.push(format!(
                "  ✓ Managed services: {}",
                self.restored_services.join(", ")
            ));
        }
        match &self.secrets {
            SecretsOutcome::InstalledInto(dir) => out.push(format!(
                "  ✓ Instance secrets (encryption_key, auth_secret) in {}",
                dir.display()
            )),
            SecretsOutcome::Injected => {
                out.push("  ✓ Instance secrets: the injected ones match the backup".to_string())
            }
        }

        if !to_do.is_empty() {
            out.push(String::new());
            out.push("Still to do:".to_string());
            if self.has_apps_to_redeploy() {
                out.push(
                    "  First make sure the old server is stopped: if both run, they serve the same apps and domains and run the same schedules."
                        .to_string(),
                );
            }
            for (number, lines) in to_do.iter().enumerate() {
                out.push(String::new());
                for (index, line) in lines.iter().enumerate() {
                    if index == 0 {
                        out.push(format!("  {}. {}", number + 1, line));
                    } else {
                        out.push(format!("   {line}"));
                    }
                }
            }
        }

        if self.cloud_link == CloudLinkOutcome::Untouched {
            out.push(String::new());
            out.push(
                "Not in any backup: the Temps Cloud link. If the old server was connected to Temps Cloud, connect this one from Settings > Temps Cloud (/settings/cloud)."
                    .to_string(),
            );
        }
        out.push(String::new());
        out.join("\n")
    }

    /// Whether everything was restored and nothing is left to do.
    pub(super) fn is_complete(&self) -> bool {
        self.to_do().is_empty()
    }
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

// ── Collection ───────────────────────────────────────────────────────────

#[derive(Debug, FromQueryResult)]
struct CurrentDeploymentRow {
    project_name: String,
    environment_name: String,
    static_dir_location: Option<String>,
    deployment_state: String,
    container_id: Option<String>,
    container_name: Option<String>,
    node_id: Option<i32>,
}

/// Every live environment's current deployment, one row per container.
const CURRENT_DEPLOYMENTS_SQL: &str = r#"
SELECT p.name AS project_name,
       e.name AS environment_name,
       d.static_dir_location,
       d.state AS deployment_state,
       dc.container_id,
       dc.container_name,
       dc.node_id
  FROM environments e
  JOIN projects p ON p.id = e.project_id
  JOIN deployments d ON d.id = e.current_deployment_id
  LEFT JOIN deployment_containers dc
         ON dc.deployment_id = d.id AND dc.deleted_at IS NULL
 WHERE e.deleted_at IS NULL
   AND p.deleted_at IS NULL
   AND NOT p.is_deleted
 ORDER BY p.name, e.name, dc.container_name
"#;

/// Group the rows by environment and decide, for each, whether it needs a
/// redeploy here. `exists` answers whether a local container (by name, or by
/// ID when it has no name) is present on this Docker host.
async fn classify_apps<F, Fut>(
    rows: Vec<CurrentDeploymentRow>,
    mut exists: F,
) -> Result<(Vec<AppToRedeploy>, Vec<AppToCheck>), String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<ContainerPresence, String>>,
{
    type Key = (String, String);
    let mut grouped: BTreeMap<Key, Vec<CurrentDeploymentRow>> = BTreeMap::new();
    for row in rows {
        grouped
            .entry((row.project_name.clone(), row.environment_name.clone()))
            .or_default()
            .push(row);
    }

    let mut to_redeploy = Vec::new();
    let mut to_check = Vec::new();
    for ((project, environment), rows) in grouped {
        let containers: Vec<&CurrentDeploymentRow> = rows
            .iter()
            .filter(|row| row.container_id.is_some() || row.container_name.is_some())
            .collect();
        if containers.is_empty() {
            if rows.iter().any(|row| row.static_dir_location.is_some()) {
                to_check.push(AppToCheck {
                    project,
                    environment,
                    reason: AppCheckReason::StaticSite,
                });
            }
            continue;
        }
        let mut remote_nodes: Vec<i32> = containers.iter().filter_map(|row| row.node_id).collect();
        remote_nodes.sort_unstable();
        remote_nodes.dedup();
        let mut missing = Vec::new();
        let mut stopped = Vec::new();
        // Pausing a deployment stops its containers and keeps them, so a
        // stopped container is what a paused app should have. A missing one
        // still needs a redeploy: resuming only starts existing containers.
        for row in containers.iter().filter(|row| row.node_id.is_none()) {
            let paused = row.deployment_state == "paused";
            let name = row
                .container_name
                .clone()
                .filter(|name| !name.is_empty())
                .or_else(|| row.container_id.clone())
                .unwrap_or_default();
            match exists(name.clone()).await? {
                ContainerPresence::Running => {}
                ContainerPresence::Stopped if paused => {}
                ContainerPresence::Stopped => stopped.push(name),
                ContainerPresence::Missing => missing.push(name),
            }
        }
        if !missing.is_empty() || !stopped.is_empty() {
            to_redeploy.push(AppToRedeploy {
                project: project.clone(),
                environment: environment.clone(),
                missing_containers: missing,
                stopped_containers: stopped,
            });
        }
        if !remote_nodes.is_empty() {
            to_check.push(AppToCheck {
                project,
                environment,
                reason: AppCheckReason::OnWorkerNodes(remote_nodes),
            });
        }
    }
    Ok((to_redeploy, to_check))
}

async fn container_presence(
    docker: &bollard::Docker,
    name: String,
) -> Result<ContainerPresence, String> {
    match docker
        .inspect_container(
            &name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
    {
        Ok(container) => {
            let running = container
                .state
                .and_then(|state| state.running)
                .unwrap_or(false);
            Ok(if running {
                ContainerPresence::Running
            } else {
                ContainerPresence::Stopped
            })
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(ContainerPresence::Missing),
        Err(error) => Err(format!("inspecting container {name}: {error}")),
    }
}

pub(super) async fn check_apps(db: &DatabaseConnection, docker: &bollard::Docker) -> AppsCheck {
    let rows = match CurrentDeploymentRow::find_by_statement(Statement::from_string(
        db.get_database_backend(),
        CURRENT_DEPLOYMENTS_SQL,
    ))
    .all(db)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            return AppsCheck::Failed(format!("reading deployments: {error}"));
        }
    };
    match classify_apps(rows, |name| container_presence(docker, name)).await {
        Ok((to_redeploy, to_check)) => AppsCheck::Checked {
            to_redeploy,
            to_check,
        },
        Err(error) => AppsCheck::Failed(error),
    }
}

pub(super) async fn check_gateway(
    db: &DatabaseConnection,
    docker: &bollard::Docker,
) -> GatewayCheck {
    use temps_ai_agents::preview_gateway::{restored_gateway_state, RestoredGatewayState};
    match restored_gateway_state(db, docker).await {
        Ok(RestoredGatewayState::OtherSecret { container_name }) => {
            GatewayCheck::OtherSecret { container_name }
        }
        Ok(
            RestoredGatewayState::Disabled
            | RestoredGatewayState::Absent { .. }
            | RestoredGatewayState::Matches { .. },
        ) => GatewayCheck::Ready,
        Err(error) => GatewayCheck::Failed(error_chain(&error)),
    }
}

/// An error and its causes on one line, so the summary says why, not only what.
fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Settings that name the server: `external_url` when set, `preview_domain`
/// when it is not the fresh-install default.
fn addresses_from_settings(data: Option<&serde_json::Value>) -> AddressCheck {
    let text = |key: &str| {
        data.and_then(|data| data.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    AddressCheck::Settings {
        external_url: text("external_url"),
        preview_domain: text("preview_domain").filter(|domain| domain != DEFAULT_PREVIEW_DOMAIN),
    }
}

pub(super) async fn check_addresses(db: &DatabaseConnection) -> AddressCheck {
    use sea_orm::EntityTrait;
    match temps_entities::settings::Entity::find_by_id(1)
        .one(db)
        .await
    {
        Ok(row) => addresses_from_settings(row.as_ref().map(|row| &row.data)),
        Err(error) => AddressCheck::Failed(format!("reading settings: {error}")),
    }
}

#[derive(Debug, FromQueryResult)]
struct ServiceRow {
    id: i32,
    name: String,
    service_type: String,
}

/// Managed services in the restored control plane that the recovery set
/// holds no backup of, as `name (type), Restore page: /storage/<id>/restore`.
pub(super) async fn services_without_data(
    db: &DatabaseConnection,
    restored_service_ids: &[i32],
) -> Result<Vec<String>, String> {
    let rows = ServiceRow::find_by_statement(Statement::from_string(
        db.get_database_backend(),
        "SELECT id, name, service_type FROM external_services ORDER BY name",
    ))
    .all(db)
    .await
    .map_err(|error| format!("reading managed services: {error}"))?;
    Ok(rows
        .into_iter()
        .filter(|row| !restored_service_ids.contains(&row.id))
        .map(|row| {
            format!(
                "{} ({}), Restore page: /storage/{}/restore",
                row.name, row.service_type, row.id
            )
        })
        .collect())
}

/// Move this host's Cloud link state aside when the restored encryption key
/// cannot read it. The restored server would otherwise report it unreadable
/// and block every Cloud link change until someone removed it by hand. The
/// file is renamed, never deleted, so the earlier install's link can be put
/// back with its own key.
pub(super) async fn reconcile_cloud_link_state(
    data_dir: &Path,
    encryption_key: &str,
    restored_db: Option<&sea_orm::DatabaseConnection>,
) -> CloudLinkOutcome {
    let path = data_dir.join("cloud-link").join("state.json");
    let encryption = match temps_core::EncryptionService::new(encryption_key) {
        Ok(encryption) => encryption,
        Err(error) => return CloudLinkOutcome::Failed(format!("restored key: {error}")),
    };
    // The file can be sealed with a data key the restored database holds.
    if let Some(db) = restored_db {
        let local = encryption.local_key_provider();
        let opened = temps_config::data_keys::open_data_keys(
            db,
            &encryption,
            &local,
            temps_config::data_keys::Unopened::Refuse,
        )
        .await;
        if let Err(error) = opened {
            return CloudLinkOutcome::Failed(format!("restored data keys: {error}"));
        }
    }
    match temps_cloud_client::EnrollmentState::decrypts_with(&path, &encryption) {
        Ok(None | Some(true)) => CloudLinkOutcome::Untouched,
        Ok(Some(false)) => {
            let aside = path.with_file_name(format!(
                "state.json.pre-restore-{}-{}",
                chrono::Utc::now().format("%Y%m%d%H%M%S"),
                uuid::Uuid::new_v4()
            ));
            match std::fs::rename(&path, &aside) {
                Ok(()) => CloudLinkOutcome::MovedAside {
                    from: path,
                    to: aside,
                },
                Err(error) => CloudLinkOutcome::Failed(format!(
                    "{} is written under another key and could not be moved aside: {error}",
                    path.display()
                )),
            }
        }
        Err(error) => CloudLinkOutcome::Failed(error_chain(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> RestoreReport {
        RestoreReport {
            restored_services: vec!["cache (redis)".to_string()],
            services_without_data: vec![],
            secrets: SecretsOutcome::InstalledInto(PathBuf::from("/var/lib/temps")),
            apps: AppsCheck::Checked {
                to_redeploy: vec![],
                to_check: vec![],
            },
            gateway: GatewayCheck::Ready,
            cloud_link: CloudLinkOutcome::InDatabase,
            addresses: AddressCheck::Settings {
                external_url: None,
                preview_domain: None,
            },
        }
    }

    #[test]
    fn a_restore_with_nothing_left_reports_plain_success() {
        let report = report();
        assert!(report.is_complete());
        let text = report.render();
        assert!(text.contains("✅ Backup restored successfully!"), "{text}");
        assert!(!text.contains("Still to do"), "{text}");
        assert!(text.contains("✓ Managed services: cache (redis)"), "{text}");
        assert!(
            text.contains("✓ Instance secrets (encryption_key, auth_secret) in /var/lib/temps"),
            "{text}"
        );
    }

    /// A container that exists but is stopped does not run the app either,
    /// and nothing starts it again, so the restore is not complete.
    #[test]
    fn a_stopped_app_container_needs_a_redeploy() {
        let report = RestoreReport {
            apps: AppsCheck::Checked {
                to_redeploy: vec![AppToRedeploy {
                    project: "shop".to_string(),
                    environment: "production".to_string(),
                    missing_containers: vec![],
                    stopped_containers: vec!["shop-3".to_string()],
                }],
                to_check: vec![],
            },
            ..report()
        };
        assert!(!report.is_complete());
        let text = report.render();
        assert!(!text.contains("restored successfully"), "{text}");
        assert!(
            text.contains(
                "1. Redeploy 1 app. Their projects and settings were restored, but their containers are missing or stopped on this host:"
            ),
            "{text}"
        );
        assert!(
            text.contains("    - shop / production (stopped: shop-3)"),
            "{text}"
        );
    }

    /// #2485: apps without containers, a gateway created by the target
    /// host's own install, an unreadable Cloud link and addresses of the old
    /// server are all listed, and the restore never claims plain success.
    #[test]
    fn every_remaining_gap_is_listed_and_success_is_not_claimed() {
        let report = RestoreReport {
            services_without_data: vec![
                "orders-db (postgres), Restore page: /storage/12/restore".to_string()
            ],
            apps: AppsCheck::Checked {
                to_redeploy: vec![
                    AppToRedeploy {
                        project: "blog".to_string(),
                        environment: "production".to_string(),
                        missing_containers: vec!["blog-3".to_string()],
                        stopped_containers: vec![],
                    },
                    AppToRedeploy {
                        project: "shop".to_string(),
                        environment: "production".to_string(),
                        missing_containers: vec!["shop-3".to_string()],
                        stopped_containers: vec![],
                    },
                ],
                to_check: vec![AppToCheck {
                    project: "docs".to_string(),
                    environment: "production".to_string(),
                    reason: AppCheckReason::StaticSite,
                }],
            },
            gateway: GatewayCheck::OtherSecret {
                container_name: "temps-preview-gateway".to_string(),
            },
            cloud_link: CloudLinkOutcome::MovedAside {
                from: PathBuf::from("/var/lib/temps/cloud-link/state.json"),
                to: PathBuf::from("/var/lib/temps/cloud-link/state.json.pre-restore-1"),
            },
            addresses: AddressCheck::Settings {
                external_url: Some("https://temps.old.example.com".to_string()),
                preview_domain: Some("apps.old.example.com".to_string()),
            },
            ..report()
        };
        assert!(!report.is_complete());
        let text = report.render();
        assert!(!text.contains("successfully"), "{text}");
        assert!(
            text.contains("Backup restored, but 6 things still need you"),
            "{text}"
        );
        assert!(
            text.contains("First make sure the old server is stopped"),
            "{text}"
        );
        assert!(text.contains("  1. Redeploy 2 apps."), "{text}");
        assert!(
            text.contains("    - blog / production (missing: blog-3)"),
            "{text}"
        );
        assert!(
            text.contains("    - shop / production (missing: shop-3)"),
            "{text}"
        );
        assert!(text.contains("  2. Check 1 app"), "{text}");
        assert!(text.contains("docs / production (static site"), "{text}");
        assert!(
            text.contains(
                "  3. Restore the data of 1 managed service. It is in the restored control plane, but this backup holds none of its data:"
            ),
            "{text}"
        );
        assert!(
            text.contains("    - orders-db (postgres), Restore page: /storage/12/restore"),
            "{text}"
        );
        assert!(
            text.contains("restore it from one of its own backups on its Restore page"),
            "{text}"
        );
        assert!(
            text.contains("only from a scheduled recovery set that includes it"),
            "{text}"
        );
        assert!(
            text.contains("  4. Preview gateway: the container temps-preview-gateway"),
            "{text}"
        );
        assert!(
            text.contains("`bunx @temps-sdk/cli preview-gateway restart`"),
            "{text}"
        );
        assert!(
            text.contains("It was moved to /var/lib/temps/cloud-link/state.json.pre-restore-1."),
            "{text}"
        );
        assert!(text.contains("/settings/cloud"), "{text}");
        assert!(
            text.contains("external_url:   https://temps.old.example.com"),
            "{text}"
        );
        assert!(
            text.contains("preview_domain: apps.old.example.com"),
            "{text}"
        );
        // The moved-aside link is already a to-do item; no second note.
        assert!(!text.contains("Not in any backup"), "{text}");
    }

    #[test]
    fn failed_checks_ask_for_a_manual_check_instead_of_success() {
        let report = RestoreReport {
            apps: AppsCheck::Failed("Docker is not reachable".to_string()),
            gateway: GatewayCheck::Failed("Docker is not reachable".to_string()),
            cloud_link: CloudLinkOutcome::Untouched,
            ..report()
        };
        let text = report.render();
        assert!(text.contains("2 things still need you"), "{text}");
        assert!(
            text.contains("Check every app: the restore could not tell which ones need redeploying (Docker is not reachable)."),
            "{text}"
        );
        // Apps may need redeploying, so the old-server warning stays.
        assert!(
            text.contains("First make sure the old server is stopped"),
            "{text}"
        );
        assert!(
            text.contains("Not in any backup: the Temps Cloud link."),
            "{text}"
        );
    }

    #[test]
    fn only_addresses_that_name_a_server_are_listed() {
        assert_eq!(
            addresses_from_settings(Some(&serde_json::json!({
                "external_url": "  ",
                "preview_domain": "localho.st"
            }))),
            AddressCheck::Settings {
                external_url: None,
                preview_domain: None
            }
        );
        assert_eq!(
            addresses_from_settings(None),
            AddressCheck::Settings {
                external_url: None,
                preview_domain: None
            }
        );
        assert_eq!(
            addresses_from_settings(Some(&serde_json::json!({
                "external_url": "https://temps.old.example.com",
                "preview_domain": "apps.old.example.com"
            }))),
            AddressCheck::Settings {
                external_url: Some("https://temps.old.example.com".to_string()),
                preview_domain: Some("apps.old.example.com".to_string())
            }
        );
    }

    fn row(project: &str, container: Option<&str>, node: Option<i32>) -> CurrentDeploymentRow {
        CurrentDeploymentRow {
            project_name: project.to_string(),
            environment_name: "production".to_string(),
            static_dir_location: None,
            deployment_state: "completed".to_string(),
            container_id: container.map(|name| format!("id-{name}")),
            container_name: container.map(str::to_string),
            node_id: node,
        }
    }

    /// A paused app keeps its containers, stopped: that is not work left
    /// over from the restore. A paused app whose containers are gone still
    /// needs a redeploy, since resuming only starts existing containers.
    #[tokio::test]
    async fn a_paused_app_with_stopped_containers_needs_nothing() {
        let paused = |project: &str, container: &str| CurrentDeploymentRow {
            deployment_state: "paused".to_string(),
            ..row(project, Some(container), None)
        };
        let rows = vec![paused("blog", "blog-3"), paused("shop", "shop-3")];
        let (to_redeploy, to_check) = classify_apps(rows, |name| {
            let presence = if name == "blog-3" {
                ContainerPresence::Stopped
            } else {
                ContainerPresence::Missing
            };
            async move { Ok(presence) }
        })
        .await
        .expect("classified");
        assert_eq!(
            to_redeploy,
            vec![AppToRedeploy {
                project: "shop".to_string(),
                environment: "production".to_string(),
                missing_containers: vec!["shop-3".to_string()],
                stopped_containers: vec![],
            }]
        );
        assert!(to_check.is_empty());
    }

    #[tokio::test]
    async fn apps_missing_local_containers_need_a_redeploy() {
        let rows = vec![
            row("shop", Some("shop-3"), None),
            row("shop", Some("shop-4"), None),
            row("blog", Some("blog-3"), None),
            row("blog", Some("blog-4"), None),
            row("api", Some("api-1"), Some(7)),
            CurrentDeploymentRow {
                static_dir_location: Some("static/docs".to_string()),
                ..row("docs", None, None)
            },
            // A deployment with no containers and no files: nothing to say.
            row("empty", None, None),
        ];
        let (to_redeploy, to_check) = classify_apps(rows, |name| {
            let presence = match name.as_str() {
                "blog-4" => ContainerPresence::Running,
                "shop-4" => ContainerPresence::Stopped,
                _ => ContainerPresence::Missing,
            };
            async move { Ok(presence) }
        })
        .await
        .expect("classified");
        assert_eq!(
            to_redeploy,
            vec![
                AppToRedeploy {
                    project: "blog".to_string(),
                    environment: "production".to_string(),
                    missing_containers: vec!["blog-3".to_string()],
                    stopped_containers: vec![],
                },
                AppToRedeploy {
                    project: "shop".to_string(),
                    environment: "production".to_string(),
                    missing_containers: vec!["shop-3".to_string()],
                    stopped_containers: vec!["shop-4".to_string()],
                },
            ]
        );
        assert_eq!(
            to_check,
            vec![
                AppToCheck {
                    project: "api".to_string(),
                    environment: "production".to_string(),
                    reason: AppCheckReason::OnWorkerNodes(vec![7]),
                },
                AppToCheck {
                    project: "docs".to_string(),
                    environment: "production".to_string(),
                    reason: AppCheckReason::StaticSite,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_container_lookup_fails_the_app_check() {
        let result = classify_apps(vec![row("shop", Some("shop-3"), None)], |_| async {
            Err("Docker is not reachable".to_string())
        })
        .await;
        assert_eq!(result, Err("Docker is not reachable".to_string()));
    }

    #[tokio::test]
    async fn cloud_link_state_under_another_key_is_moved_aside() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = directory.path().join("cloud-link").join("state.json");
        let target_key = "a".repeat(64);
        let restored_key = "b".repeat(64);
        temps_cloud_client::EnrollmentState::new("https://cloud.example.com")
            .save_encrypted(
                &state,
                &temps_core::EncryptionService::new(&target_key).expect("key"),
            )
            .expect("write state");
        let original = std::fs::read(&state).expect("read state");

        // The key that wrote it reads it: left alone.
        assert_eq!(
            reconcile_cloud_link_state(directory.path(), &target_key, None).await,
            CloudLinkOutcome::Untouched
        );
        assert!(state.exists());

        let outcome = reconcile_cloud_link_state(directory.path(), &restored_key, None).await;
        let CloudLinkOutcome::MovedAside { from, to } = outcome else {
            panic!("expected the state to be moved aside, got {outcome:?}");
        };
        assert_eq!(from, state);
        assert!(!state.exists());
        assert!(to
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("state.json.pre-restore-")));
        assert_eq!(std::fs::read(&to).expect("moved copy"), original);

        // No state at all: nothing to do.
        assert_eq!(
            reconcile_cloud_link_state(directory.path(), &restored_key, None).await,
            CloudLinkOutcome::Untouched
        );
    }

    /// The file can be sealed with a data key, which only the restored database
    /// has. It is the same key there, so the file stays; another database cannot
    /// open it, and then it is kept under another name.
    #[tokio::test]
    async fn cloud_link_state_under_a_data_key_of_the_restored_database_stays() {
        use std::sync::Arc;
        let mut databases = Vec::new();
        for _ in 0..2 {
            match temps_test_utils::TestDatabase::with_migrations().await {
                Ok(database) => databases.push(database),
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&format!(
                        "{error:#}"
                    )) =>
                {
                    println!("Skipping: no database and no container runtime: {error:#}");
                    return;
                }
                Err(error) => panic!("could not migrate a test database: {error:#}"),
            }
        }
        let key = "a".repeat(64);
        let start = |db: Arc<sea_orm::DatabaseConnection>| {
            let encryption = Arc::new(temps_core::EncryptionService::new(&key).expect("key"));
            let provider = Arc::new(encryption.local_key_provider());
            let keys = temps_config::data_keys::DataKeys::new(db, encryption.clone(), provider);
            async move {
                keys.ensure_derivation_key().await.expect("a first start");
                encryption
            }
        };
        let (own, other) = (databases[0].connection_arc(), databases[1].connection_arc());
        let encryption = start(own.clone()).await;
        start(other.clone()).await;

        let directory = tempfile::tempdir().expect("tempdir");
        let state = directory.path().join("cloud-link").join("state.json");
        temps_cloud_client::EnrollmentState::new("https://cloud.example.com")
            .save_encrypted(&state, &encryption)
            .expect("write state");
        let original = std::fs::read_to_string(&state).expect("read state");
        assert!(original.contains("tk1:"), "{original}");

        assert_eq!(
            reconcile_cloud_link_state(directory.path(), &key, Some(own.as_ref())).await,
            CloudLinkOutcome::Untouched
        );
        assert_eq!(
            std::fs::read_to_string(&state).expect("it is there"),
            original
        );

        let outcome =
            reconcile_cloud_link_state(directory.path(), &key, Some(other.as_ref())).await;
        let CloudLinkOutcome::MovedAside { to, .. } = outcome else {
            panic!("the other database has no such key: {outcome:?}");
        };
        assert_eq!(std::fs::read_to_string(&to).expect("the copy"), original);
    }

    #[tokio::test]
    async fn corrupt_cloud_link_state_is_reported_not_moved() {
        let directory = tempfile::tempdir().expect("tempdir");
        let state = directory.path().join("cloud-link").join("state.json");
        std::fs::create_dir_all(state.parent().expect("parent")).expect("mkdir");
        std::fs::write(&state, "{not json").expect("write");
        let outcome = reconcile_cloud_link_state(directory.path(), &"b".repeat(64), None).await;
        assert!(
            matches!(outcome, CloudLinkOutcome::Failed(_)),
            "{outcome:?}"
        );
        assert!(state.exists());
    }
}
