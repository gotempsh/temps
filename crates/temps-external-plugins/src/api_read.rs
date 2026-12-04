// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading the platform's API with the permissions an administrator granted
//! (ADR-125).
//!
//! This module decides whether a read goes to the platform's router at all,
//! and with what. What the call may read once it is there is decided by the
//! handlers' own guards, through
//! [`temps_auth::AuthContext::delegated_to_plugin`]: there is no list of
//! readable paths here, and a new endpoint needs no change to be readable.

use axum::http::{header, HeaderMap, StatusCode};
use temps_auth::permissions::Permission;
use temps_auth::{DelegationDenial, GrantedProjects, PluginDelegation};
use temps_core::problemdetails::{PermissionDenialKind, PermissionDenialMarker};
use temps_plugin_protocol::channel::{
    ApiCall, ChannelError, ChannelErrorCode, DenialReason, PluginHostPermission,
};
use temps_plugin_protocol::ApiPermissionRequest;

use crate::grants::PluginGrantConfig;
use crate::scope::WriteTarget;

/// How long one read may take, its response body included. A stream that never
/// ends would otherwise hold the plugin's channel.
pub(crate) const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

const MAX_PATH_BYTES: usize = 2_048;
const MAX_QUERY_BYTES: usize = 4_096;

/// What a call to the platform's API may use.
#[derive(Debug, Clone)]
pub enum ApiAccess {
    /// Everything the user the plugin acts for may do. Kept for the paths
    /// `api_read` and `api_write` have always covered.
    Caller,
    /// What was granted, within what that user may do.
    Granted(ApiReadGrant),
}

/// The platform permissions one read may use.
#[derive(Debug, Clone, Default)]
pub struct ApiReadGrant {
    /// What the approved manifest asks for.
    pub requested: Vec<Permission>,
    /// What an administrator granted of it.
    pub granted: Vec<(Permission, GrantedProjects)>,
}

/// What one plugin may read, when it makes a call.
pub(crate) struct ReadAuthority<'a> {
    pub config: &'a PluginGrantConfig,
    /// The requests of the approved manifest.
    pub requested: &'a [ApiPermissionRequest],
    /// `api_read` is requested, granted and declared as a capability.
    pub api_read: bool,
}

/// How a read of the platform's API is to be made.
///
/// A path `api_read` has always covered is answered as it always was, unless
/// an administrator limited that permission to some projects. Everything else
/// needs a permission the manifest requests by name.
pub(crate) fn access_for(
    plugin: &str,
    call: &ApiCall,
    authority: &ReadAuthority<'_>,
) -> Result<ApiAccess, ChannelError> {
    let covered = WriteTarget::of_path(&call.path).is_some();
    let reach = authority.config.projects_of(PluginHostPermission::ApiRead);
    let limited = match reach {
        GrantedProjects::Only(_) if covered && authority.api_read => Some(reach),
        _ => None,
    };
    if covered && authority.api_read && limited.is_none() {
        return Ok(ApiAccess::Caller);
    }
    if authority.requested.is_empty() && limited.is_none() {
        // As before this plugin could ask for more: `api_read` decides, and
        // the paths it does not cover are refused.
        if covered {
            return Ok(ApiAccess::Caller);
        }
        return Err(ChannelError::denied(
            DenialReason::NotRequested,
            format!(
                "Plugin '{plugin}' cannot delegate the protected API path '{}': its manifest requests no platform permission",
                call.path
            ),
        ));
    }
    if !is_readable(call) {
        return Err(ChannelError::denied(
            DenialReason::NeverDelegable,
            format!(
                "Plugin '{plugin}' cannot delegate the protected API path '{}'",
                call.path
            ),
        ));
    }

    // A name this Temps does not know grants nothing and breaks nothing.
    let mut requested = authority
        .requested
        .iter()
        .filter_map(|request| Permission::from_str(&request.permission))
        .collect::<Vec<_>>();
    let mut granted = authority
        .config
        .granted_api_permissions()
        .into_iter()
        .filter(|(permission, _)| requested.contains(permission))
        .collect::<Vec<_>>();
    if let Some(limited) = limited {
        // What `api_read` reads on these paths, in the projects it is limited
        // to, beside whatever was granted by name.
        for permission in [
            Permission::ProjectsRead,
            Permission::EnvironmentsRead,
            Permission::DeploymentsRead,
        ] {
            requested.push(permission);
            match granted.iter_mut().find(|(name, _)| *name == permission) {
                Some((_, projects)) => *projects = projects.clone().union(limited.clone()),
                None => granted.push((permission, limited.clone())),
            }
        }
    }
    Ok(ApiAccess::Granted(ApiReadGrant { requested, granted }))
}

/// Whether a path and query can only mean what they say.
///
/// The router decides what a path reaches, and the guards decide whether that
/// may be read. This keeps out spellings that could reach a route other than
/// the one they look like, and the namespace of other plugins.
fn is_readable(call: &ApiCall) -> bool {
    let path = call.path.as_str();
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    if path.len() > MAX_PATH_BYTES
        || path.contains("..")
        || !path
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'%' | b'?' | b'#' | b'\\'))
    {
        return false;
    }
    let mut segments = rest.split('/');
    let area = segments.next().unwrap_or_default();
    let names_an_area = area.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && area.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        });
    if !names_an_area || area == "x" || segments.any(|segment| segment.is_empty() || segment == ".")
    {
        return false;
    }
    call.query.as_ref().is_none_or(|query| {
        query.len() <= MAX_QUERY_BYTES
            && query
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b'#')
    })
}

/// The refusal a plugin is shown for `denial`.
///
/// Names the permission, and never the project: for a record read by its own
/// id, saying which project it belongs to would tell the plugin something it
/// was not granted.
pub(crate) fn refusal(plugin: &str, path: &str, denial: &DelegationDenial) -> ChannelError {
    let (reason, why) = match denial {
        DelegationDenial::NotRequested(permission) => (
            DenialReason::NotRequested,
            format!("it needs '{permission}', which the manifest of the plugin does not request"),
        ),
        DelegationDenial::NotGranted(permission) => (
            DenialReason::NotGranted,
            format!("it needs '{permission}', which an administrator has not granted"),
        ),
        DelegationDenial::NotGrantedForProject { permission, .. } => (
            DenialReason::NotGrantedForProject,
            format!("'{permission}' is not granted for the project this data belongs to"),
        ),
        DelegationDenial::NeverDelegable(area) => (
            DenialReason::NeverDelegable,
            format!("this is never available to plugins ({area})"),
        ),
        DelegationDenial::CallerLacks(Some(permission)) => (
            DenialReason::CallerLacks,
            format!("the user it acts for lacks '{permission}'"),
        ),
        DelegationDenial::CallerLacks(None) => (
            DenialReason::CallerLacks,
            "the user it acts for may not read this".to_string(),
        ),
        DelegationDenial::NotTiedToAProject(permission) => (
            DenialReason::NotGrantedForProject,
            format!(
                "it answers for all projects at once, and '{permission}' is granted for some projects only; ask for one project at a time"
            ),
        ),
        DelegationDenial::NoPermissionChecked => (
            DenialReason::NeverDelegable,
            "this endpoint is not protected by a permission an administrator could grant"
                .to_string(),
        ),
    };
    ChannelError::denied(
        reason,
        format!("Plugin '{plugin}' may not read {path}: {why}"),
    )
}

/// What to do with the platform's answer to a narrowed read.
#[derive(Debug)]
pub(crate) enum Verdict {
    /// Hand it to the plugin.
    Answer,
    /// Hand over the status alone: nothing showed the body to be within what
    /// was granted.
    StatusOnly,
    Refuse(ChannelError),
}

/// Judge the platform's answer by what the guards of its handler saw.
pub(crate) fn judge(
    plugin: &str,
    path: &str,
    status: StatusCode,
    headers: &HeaderMap,
    marker: Option<&PermissionDenialMarker>,
    delegation: &PluginDelegation,
) -> Verdict {
    let refuse = |denial: &DelegationDenial| Verdict::Refuse(refusal(plugin, path, denial));
    if status == StatusCode::UNAUTHORIZED {
        // The call carries a user, so what is missing is a person who is
        // there to confirm.
        return refuse(&DelegationDenial::NeverDelegable(
            "it needs a person to confirm",
        ));
    }
    if status == StatusCode::FORBIDDEN {
        return refuse(&why_forbidden(marker, delegation));
    }
    let verified = delegation.verify();
    if status.is_client_error() || status.is_server_error() {
        return match verified {
            Ok(()) => Verdict::Answer,
            Err(_) => Verdict::StatusOnly,
        };
    }
    if let Err(denial) = verified {
        return refuse(&denial);
    }
    let holds = |name: header::HeaderName, text: &str| {
        headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.to_ascii_lowercase().contains(text))
    };
    // How the platform marks an answer that carries a credential.
    if holds(header::CACHE_CONTROL, "no-store") {
        return refuse(&DelegationDenial::NeverDelegable(
            "the answer may carry a credential",
        ));
    }
    if holds(header::CONTENT_TYPE, "text/event-stream") {
        return Verdict::Refuse(ChannelError::new(
            ChannelErrorCode::InvalidParams,
            format!("Plugin '{plugin}' cannot read {path}: it streams, and a plugin reads one answer at a time"),
        ));
    }
    Verdict::Answer
}

/// Which step refused a call the platform answered with 403.
fn why_forbidden(
    marker: Option<&PermissionDenialMarker>,
    delegation: &PluginDelegation,
) -> DelegationDenial {
    match marker.map(PermissionDenialMarker::kind) {
        Some(PermissionDenialKind::ProjectAccess | PermissionDenialKind::ProjectPermission) => {
            return DelegationDenial::CallerLacks(None)
        }
        Some(PermissionDenialKind::InsufficientPermission) => {
            let missing = marker
                .and_then(PermissionDenialMarker::required_permission)
                .and_then(Permission::from_str);
            if let Some(denial) =
                missing.and_then(|permission| delegation.decide(&permission).err())
            {
                return denial;
            }
        }
        Some(
            PermissionDenialKind::CrossProjectScope
            | PermissionDenialKind::DeploymentTokenNotAllowed
            | PermissionDenialKind::MissingPrincipal
            | PermissionDenialKind::CrossOriginRequest,
        )
        | None => {}
    }
    delegation
        .last_denial()
        .unwrap_or(DelegationDenial::CallerLacks(None))
}

#[cfg(test)]
mod end_to_end;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::PluginPermissionScope;
    use temps_plugin_protocol::channel::{ActorToken, HttpMethod};

    fn read(path: &str) -> ApiCall {
        ApiCall {
            method: HttpMethod::Get,
            path: path.to_string(),
            query: None,
            body: None,
            actor: ActorToken::new("token"),
        }
    }

    fn asks(permission: &str) -> ApiPermissionRequest {
        ApiPermissionRequest {
            permission: permission.to_string(),
            reason: "Because".to_string(),
        }
    }

    fn scope(permission: &str, project_ids: Option<Vec<i32>>) -> PluginPermissionScope {
        PluginPermissionScope {
            permission: permission.to_string(),
            project_ids,
        }
    }

    fn access(
        path: &str,
        config: &PluginGrantConfig,
        requested: &[ApiPermissionRequest],
        api_read: bool,
    ) -> Result<ApiAccess, ChannelError> {
        access_for(
            "reports",
            &read(path),
            &ReadAuthority {
                config,
                requested,
                api_read,
            },
        )
    }

    #[test]
    fn api_read_keeps_its_paths_and_gains_none() {
        let config = PluginGrantConfig::default();
        for path in [
            "/projects",
            "/projects/7",
            "/environments/3",
            "/deployments/9",
            "/projects/7/environments",
        ] {
            assert!(matches!(
                access(path, &config, &[], true),
                Ok(ApiAccess::Caller)
            ));
            // Asking for more by name does not change what it already had.
            assert!(matches!(
                access(path, &config, &[asks("vulnerability_scans:read")], true),
                Ok(ApiAccess::Caller)
            ));
        }
        for path in ["/settings", "/projects/7/vulnerability-scans", "/api-keys"] {
            let refused = access(path, &config, &[], true).expect_err(path);
            assert_eq!(refused.reason, Some(DenialReason::NotRequested), "{path}");
            assert_eq!(refused.code, ChannelErrorCode::PermissionDenied);
        }
    }

    #[test]
    fn only_what_the_manifest_asks_for_is_carried_into_a_call() {
        let config = PluginGrantConfig {
            api_permissions: Some(vec![
                scope("vulnerability_scans:read", Some(vec![7])),
                // Granted to an earlier version, not asked for by this one.
                scope("error_tracking:read", None),
                // Stored by a later build, or by hand.
                scope("secrets:read", None),
                scope("not_a_permission:read", None),
            ]),
            ..Default::default()
        };
        let requested = [
            asks("vulnerability_scans:read"),
            asks("secrets:read"),
            asks("not_a_permission:read"),
        ];
        let Ok(ApiAccess::Granted(grant)) =
            access("/vulnerability-scans/4", &config, &requested, false)
        else {
            panic!("the read is narrowed");
        };
        assert_eq!(
            grant.granted,
            vec![(
                Permission::VulnerabilityScansRead,
                GrantedProjects::Only([7].into())
            )]
        );
        assert_eq!(
            grant.requested,
            vec![Permission::VulnerabilityScansRead, Permission::SecretsRead]
        );
    }

    #[test]
    fn a_limit_on_api_read_narrows_the_paths_it_covers() {
        let config = PluginGrantConfig {
            permission_projects: Some(vec![scope("api_read", Some(vec![7]))]),
            ..Default::default()
        };
        let Ok(ApiAccess::Granted(grant)) = access("/projects/7", &config, &[], true) else {
            panic!("a limited read is narrowed");
        };
        assert!(grant
            .granted
            .iter()
            .all(|(_, projects)| *projects == GrantedProjects::Only([7].into())));
        // And opens nothing else.
        assert!(access("/vulnerability-scans/4", &config, &[], true).is_err());
        // Beside a grant by name, both count.
        let config = PluginGrantConfig {
            api_permissions: Some(vec![scope("projects:read", Some(vec![9]))]),
            ..config
        };
        let Ok(ApiAccess::Granted(grant)) =
            access("/projects/7", &config, &[asks("projects:read")], true)
        else {
            panic!("a limited read is narrowed");
        };
        assert!(grant.granted.contains(&(
            Permission::ProjectsRead,
            GrantedProjects::Only([7, 9].into())
        )));
    }

    #[test]
    fn a_path_that_could_mean_something_else_is_refused() {
        let config = PluginGrantConfig {
            api_permissions: Some(vec![scope("vulnerability_scans:read", None)]),
            ..Default::default()
        };
        let requested = [asks("vulnerability_scans:read")];
        for path in [
            "",
            "/",
            "vulnerability-scans/4",
            "//vulnerability-scans/4",
            "/vulnerability-scans//4",
            "/vulnerability-scans/4/",
            "/vulnerability-scans/../api-keys",
            "/vulnerability-scans/./4",
            "/vulnerability-scans/..",
            "/vulnerability-scans/%2e%2e/api-keys",
            "/vulnerability-scans/4?x=1",
            "/vulnerability-scans/4#x",
            "/vulnerability-scans\\4",
            "/vulnerability-scans/4 ",
            "/vulnerability-scans/4\n",
            "/vulnerability-scans/é",
            "/Vulnerability-scans/4",
            "/VULNERABILITY-SCANS/4",
            "/.well-known/temps.json",
            "/x/plugins",
            "/x/reports/data",
            "/X/plugins",
            "/api/../x/plugins",
            "http://example.com/vulnerability-scans/4",
        ] {
            let refused = access(path, &config, &requested, false).expect_err(path);
            assert_eq!(refused.reason, Some(DenialReason::NeverDelegable), "{path}");
        }
        let long = format!("/vulnerability-scans/{}", "4".repeat(MAX_PATH_BYTES));
        assert!(access(&long, &config, &requested, false).is_err());

        for query in ["a=1#b", "a=1 2", "a=\n", "a=é"] {
            let call = ApiCall {
                query: Some(query.to_string()),
                ..read("/vulnerability-scans/4")
            };
            assert!(!is_readable(&call), "{query}");
        }
        let call = ApiCall {
            query: Some("page=1&search=a%20b".to_string()),
            ..read("/vulnerability-scans/4")
        };
        assert!(is_readable(&call));
    }

    #[test]
    fn a_refusal_never_names_the_project() {
        let text = refusal(
            "reports",
            "/vulnerability-scans/4",
            &DelegationDenial::NotGrantedForProject {
                permission: Permission::VulnerabilityScansRead,
                project_id: 8_675,
            },
        );
        assert_eq!(text.reason, Some(DenialReason::NotGrantedForProject));
        assert!(!text.message.contains("8675"), "{}", text.message);
    }
}
