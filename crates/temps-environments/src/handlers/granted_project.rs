// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may write to a project whose containers get the host's Docker socket.

use temps_core::problemdetails::Problem;

/// ADR 045: an environment variable is delivered into a granted project's
/// container verbatim, and a secret is materialised as a file under
/// `/run/secrets/<KEY>` -- either is enough to get arbitrary code execution
/// in most runtimes once a shell reads it (`NODE_OPTIONS`, `PYTHONSTARTUP`,
/// `BASH_ENV`, ...). That makes writing one here the same "plant the input a
/// later deployment executes as host root" attack the runtime-write and
/// source-field guards in `temps-projects` close -- through a channel neither
/// of those covers, since env vars and secrets are never part of the same
/// request as either. `Role::User` holds `EnvironmentsCreate`/
/// `EnvironmentsWrite`, and OSS never registers a `ProjectAccessChecker`
/// (`project_access_guard!` is a no-op), so this is reachable against any
/// project -- including one an admin just created for host Docker access,
/// which "carries no restrictive access grants of its own" (ADR 045).
pub(super) async fn require_granted_project_write_authority(
    environment_service: &crate::services::environment_service::EnvironmentService,
    auth: &temps_auth::AuthContext,
    project_id: i32,
    field: &str,
) -> Result<(), Problem> {
    require_granted_project_write_authority_against(
        environment_service,
        temps_core::docker_socket_grant::process_grant(),
        auth,
        project_id,
        field,
    )
    .await
}

/// [`require_granted_project_write_authority`] with the grant injected,
/// rather than read from the process-wide `OnceLock`, so it is testable
/// without mutating global state — same reasoning as
/// `ProjectService::guard_granted_project_write_against` in `temps-projects`.
pub(super) async fn require_granted_project_write_authority_against(
    environment_service: &crate::services::environment_service::EnvironmentService,
    grant: &temps_core::docker_socket_grant::DockerSocketGrant,
    auth: &temps_auth::AuthContext,
    project_id: i32,
    field: &str,
) -> Result<(), Problem> {
    let project = environment_service.get_project(project_id).await?;
    let caller = temps_core::docker_socket_grant::DeployCaller::from_instance_admin(
        auth.is_instance_admin(),
    );
    if temps_core::docker_socket_grant::deploy_requires_instance_admin(grant, &project.slug, caller)
    {
        return Err(temps_core::error_builder::forbidden()
            .title("Host Docker Access Write Requires An Admin")
            .detail(
                temps_core::docker_socket_grant::granted_project_write_reason(&project.slug, field),
            )
            .build());
    }
    Ok(())
}
