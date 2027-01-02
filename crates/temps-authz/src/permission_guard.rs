// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/// Guard function that checks permission and returns early if not authorized
///
/// Usage in handler:
/// ```ignore
/// pub async fn create_api_key(
///     RequireAuth(auth): RequireAuth,
///     State(state): State<Arc<AppState>>,
///     Json(request): Json<CreateApiKeyRequest>,
/// ) -> impl IntoResponse {
///     permission_guard!(auth, ApiKeysCreate);
///
///     // Your handler logic here
/// }
/// ```
#[macro_export]
macro_rules! permission_guard {
    ($auth:expr, $permission:ident) => {
        if !$auth.has_permission(&$crate::permissions::Permission::$permission) {
            return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                $crate::__private::axum::http::StatusCode::FORBIDDEN,
            )
            .type_("https://temps.sh/probs/insufficient-permissions")
            .title("Insufficient Permissions")
            .detail($auth.missing_permission_detail(
                &$crate::permissions::Permission::$permission,
            ))
            .value(
                "required_permission",
                $crate::permissions::Permission::$permission.to_string(),
            )
            .value("user_role", $auth.effective_role.to_string())
            .permission_denial(
                $crate::__private::temps_core::problemdetails::PermissionDenialKind::InsufficientPermission,
                Some($crate::permissions::Permission::$permission.to_string()),
            )
            .build());
        }
    };
}

/// Guard that confines a deployment token to its bound project.
///
/// `permission_guard!` proves the caller holds a permission; it does NOT prove
/// the resource they're touching is theirs. A deployment token carrying
/// `FullAccess` satisfies every `permission_guard!`, so without this check it
/// can read/modify another tenant's project by passing a different `project_id`
/// in the path (cross-project IDOR). Call this immediately after the relevant
/// `permission_guard!` in every handler that takes a `project_id` and may be
/// reached by a deployment token.
///
/// For user/API-key/session/CLI auth this is a no-op (returns Ok), matching the
/// semantics of [`AuthContext::is_scoped_to_project`].
///
/// Usage in handler:
/// ```ignore
/// pub async fn get_environment_variables(
///     RequireAuth(auth): RequireAuth,
///     State(state): State<Arc<AppState>>,
///     Path(project_id): Path<i32>,
/// ) -> Result<impl IntoResponse, Problem> {
///     permission_guard!(auth, EnvironmentsRead);
///     project_scope_guard!(auth, project_id);
///
///     // Your handler logic here
/// }
/// ```
#[macro_export]
macro_rules! project_scope_guard {
    ($auth:expr, $project_id:expr) => {
        if !$auth.is_scoped_to_project($project_id) {
            return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                $crate::__private::axum::http::StatusCode::FORBIDDEN,
            )
            .type_("https://temps.sh/probs/cross-project-access-denied")
            .title("Cross-Project Access Denied")
            .detail(
                "This credential is scoped to a different project and \
                 cannot access this resource",
            )
            .permission_denial(
                $crate::__private::temps_core::problemdetails::PermissionDenialKind::CrossProjectScope,
                None,
            )
            .build());
        }
    };
}

/// Guard that rejects deployment-token auth entirely (403).
///
/// Use on endpoints that take a resource id with no `project_id` in scope to
/// confine it to the caller's project — e.g. analytics "by visitor/session id"
/// reads. A deployment token is a project-scoped machine credential; without a
/// `project_id` to compare against, the safe default is to require a real user
/// or API-key session for these by-id reads (which the console already uses).
/// No-op for user/API-key/session/CLI auth.
///
/// Usage in handler:
/// ```ignore
/// pub async fn get_visitor_by_id(
///     RequireAuth(auth): RequireAuth,
///     State(state): State<Arc<AppState>>,
///     Path(id): Path<i32>,
/// ) -> Result<impl IntoResponse, Problem> {
///     permission_guard!(auth, AnalyticsRead);
///     deny_deployment_token!(auth);
///     // ...
/// }
/// ```
#[macro_export]
macro_rules! deny_deployment_token {
    ($auth:expr) => {
        if $auth.is_deployment_token() {
            return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                $crate::__private::axum::http::StatusCode::FORBIDDEN,
            )
            .type_("https://temps.sh/probs/deployment-token-not-allowed")
            .title("Deployment Token Not Allowed")
            .detail(
                "This endpoint requires user or API-key authentication; \
                 deployment tokens are not permitted",
            )
            .permission_denial(
                $crate::__private::temps_core::problemdetails::PermissionDenialKind::DeploymentTokenNotAllowed,
                None,
            )
            .build());
        }
    };
}

/// Guard that enforces team-based project access for human sessions.
///
/// This is **distinct from** and **additional to** [`project_scope_guard!`], which
/// handles deployment-token cross-project IDOR and is a no-op for human
/// sessions. This macro enforces team-based access for those same human
/// sessions, but only when a [`temps_core::ProjectAccessChecker`] has been
/// registered (i.e. only when an optional plugin implementing that check is
/// present).
///
/// **Call order** in every project-scoped handler:
///
/// ```ignore
/// permission_guard!(auth, SomePermission);              // 1. instance-wide role
/// project_scope_guard!(auth, project_id);               // 2. deployment-token IDOR
/// project_access_guard!(auth, project_id, checker);     // 3. team-based access
/// ```
///
/// `checker` is the `Option<Arc<dyn temps_core::ProjectAccessChecker>>` field
/// stored on each handler plugin's `AppState`. It is resolved once during the
/// plugin's `configure_routes` phase via
/// `context.get_service::<dyn temps_core::ProjectAccessChecker>()`.
///
/// When `checker` is `None` (no plugin has registered a checker) this macro is
/// a **synchronous no-op** with zero overhead — OSS-only binaries are unaffected.
///
/// **Admin bypass:** callers with `Role::Admin` or `Role::PlatformAdmin` skip
/// the check entirely; instance administrators are never restricted by team
/// membership.
///
/// **Deployment tokens** bypass this guard — they are already confined to their
/// bound project by `project_scope_guard!` above and carry no user identity
/// with which to look up team membership.
///
/// **Fail semantics:**
/// - `Ok(true)` → allowed, continues.
/// - `Ok(false)` → returns `Err` with HTTP 403 (`project-access-denied`).
/// - `Err(_)` → infrastructure failure; returns `Err` with HTTP 500
///   (`project-access-check-failed`). Fail-closed: a broken check must never
///   silently allow access.
#[macro_export]
macro_rules! project_access_guard {
    ($auth:expr, $project_id:expr, $checker:expr) => {
        // A plugin's call is confined to the projects it was granted.
        if let Some(__refused) = $auth.refuse_delegated_project($project_id) {
            return Err(__refused);
        }
        // Deployment tokens are already confined by project_scope_guard! and carry
        // no user identity — skip the team-membership check entirely.
        if !$auth.is_deployment_token() {
            // Instance administrators are never restricted by team membership.
            if !$auth.bypasses_project_membership() {
                if let Some(ref __checker) = $checker {
                    if let Some(__user_id) = $auth.user_id_opt() {
                        match __checker
                            .user_can_access_project(__user_id, $project_id)
                            .await
                        {
                            Ok(true) => {}
                            Ok(false) => {
                                return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                                    $crate::__private::axum::http::StatusCode::FORBIDDEN,
                                )
                                .type_("https://temps.sh/probs/project-access-denied")
                                .title("Project Access Denied")
                                .detail(
                                    "Your team membership does not include access to \
                                     this project",
                                )
                                .permission_denial(
                                    $crate::__private::temps_core::problemdetails::PermissionDenialKind::ProjectAccess,
                                    None,
                                )
                                .build());
                            }
                            Err(__e) => {
                                $crate::__private::tracing::error!(
                                    project_id = $project_id,
                                    user_id = __user_id,
                                    error = %__e,
                                    "ProjectAccessChecker infrastructure failure \
                                     — denying access"
                                );
                                return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                                    $crate::__private::axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                )
                                .type_("https://temps.sh/probs/project-access-check-failed")
                                .title("Project Access Check Failed")
                                .detail(
                                    "Could not verify project access; please try again",
                                )
                                .build());
                            }
                        }
                    }
                    // user_id_opt() == None here is impossible: deployment tokens
                    // (the only non-user auth source) are filtered by the outer
                    // is_deployment_token() check above.
                }
                // checker is None → no plugin registered → no-op.
            }
            // Admin / PlatformAdmin → unrestricted, no check performed.
        }
    };
}

/// Guard that enforces a *specific* permission within a project's team-scoped
/// access grant, narrowing what [`permission_guard!`] alone allows.
///
/// `permission_guard!` proves the caller's **instance-wide** role has this
/// permission at all; `project_access_guard!` proves the caller can touch
/// this **project** at all, but not which actions. Neither answers "does
/// this user's *role on this specific project* include this permission" —
/// e.g. a project team member granted a read-only role should not be able to
/// deploy, even though their instance-wide role and their team membership
/// both otherwise check out. This macro is the seam that closes that gap.
///
/// This macro is **self-contained**: it performs the instance-wide
/// permission check *and* the project-scoped narrowing in one call, so a
/// single invocation is the complete gate for a project-scoped, permissioned
/// action. Do not also call [`permission_guard!`] for the same permission in
/// the same handler — that would be redundant, not incorrect, but this macro
/// already does it.
///
/// **Call order** in a handler that needs it (replaces the
/// `permission_guard!` + `project_access_guard!` pair for handlers that need
/// permission-specific project narrowing; `project_scope_guard!` for
/// deployment-token IDOR is unaffected and still runs separately):
///
/// ```ignore
/// project_permission_guard!(auth, DeploymentsCreate, project_id, checker); // 1+3 combined
/// project_scope_guard!(auth, project_id);                                 // 2. deployment-token IDOR
/// ```
///
/// `checker` is the same `Option<Arc<dyn temps_core::ProjectAccessChecker>>`
/// field `project_access_guard!` takes.
///
/// **Precedence — final = instance-wide ∩ project-scoped.** A project role
/// can only ever *remove* permissions the instance-wide role already grants;
/// it can never add one. Concretely:
///
/// 1. Instance-wide ceiling first — identical to `permission_guard!`. A
///    caller whose instance-wide role lacks the permission is rejected here,
///    before any project-scoped lookup — the existing instance-wide
///    behaviour (e.g. a `user`-role account getting 403 on delete
///    operations) is unchanged.
/// 2. Deployment tokens skip project-scoped narrowing (governed by
///    `project_scope_guard!` instead, and carry no user identity to resolve
///    project-scoped permissions for) — same as `project_access_guard!`.
/// 3. Instance Admin / PlatformAdmin bypass project-scoped narrowing
///    entirely — same bypass `project_access_guard!` grants, for the same
///    reason (an instance admin who is not a team member must not be locked
///    out).
/// 4. Otherwise, `checker.effective_project_permissions(user_id, project_id)`
///    is consulted:
///    - `Ok(None)` → no permission-specific opinion, so the guard falls back
///      to `checker.user_can_access_project(user_id, project_id)` to preserve
///      the coarse team-membership check for existing checker implementations.
///      If that coarse check allows, the instance-wide result from step 1
///      stands; if it denies, this guard returns 403.
///    - `Ok(Some(perms))` → the permission must be present in `perms`, else
///      403. An empty `perms` denies every project-scoped permission.
///    - `Err(_)` → fail-closed, 500. Never a silent allow.
///
/// `role_also: [..]` names permissions the project role must include as well,
/// for a change that touches more than its own permission covers. They are
/// checked against the same answer, and only there: an account or key without
/// them keeps working where no project role restricts it.
#[macro_export]
macro_rules! project_permission_guard {
    ($auth:expr, $permission:ident, $project_id:expr, $checker:expr) => {
        $crate::project_permission_guard!($auth, $permission, $project_id, $checker, role_also: [])
    };
    (
        $auth:expr, $permission:ident, $project_id:expr, $checker:expr,
        role_also: [$($also:ident),*]
    ) => {{
        // Step 1: instance-wide ceiling — identical to permission_guard!.
        if !$auth.has_permission(&$crate::permissions::Permission::$permission) {
            return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                $crate::__private::axum::http::StatusCode::FORBIDDEN,
            )
            .type_("https://temps.sh/probs/insufficient-permissions")
            .title("Insufficient Permissions")
            .detail($auth.missing_permission_detail(
                &$crate::permissions::Permission::$permission,
            ))
            .value(
                "required_permission",
                $crate::permissions::Permission::$permission.to_string(),
            )
            .value("user_role", $auth.effective_role.to_string())
            .permission_denial(
                $crate::__private::temps_core::problemdetails::PermissionDenialKind::InsufficientPermission,
                Some($crate::permissions::Permission::$permission.to_string()),
            )
            .build());
        }

        // A plugin's call is confined to the projects it was granted.
        if let Some(__refused) = $auth.refuse_delegated_project($project_id) {
            return Err(__refused);
        }

        // Deployment tokens are governed by project_scope_guard! instead and
        // carry no user identity — skip project-scoped narrowing entirely.
        if !$auth.is_deployment_token() {
            // Instance administrators are never restricted by team membership.
            if !$auth.bypasses_project_membership() {
                if let Some(ref __checker) = $checker {
                    if let Some(__user_id) = $auth.user_id_opt() {
                        match __checker
                            .effective_project_permissions(__user_id, $project_id)
                            .await
                        {
                            // No permission-specific opinion from this checker —
                            // preserve the legacy coarse project-access check so
                            // existing ProjectAccessChecker implementations that only
                            // implement user_can_access_project() cannot be bypassed.
                            Ok(None) => {
                                match __checker
                                    .user_can_access_project(__user_id, $project_id)
                                    .await
                                {
                                    Ok(true) => {}
                                    Ok(false) => {
                                        return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                                            $crate::__private::axum::http::StatusCode::FORBIDDEN,
                                        )
                                        .type_("https://temps.sh/probs/project-access-denied")
                                        .title("Project Access Denied")
                                        .detail(
                                            "Your team membership does not include access to \
                                             this project",
                                        )
                                        .permission_denial(
                                            $crate::__private::temps_core::problemdetails::PermissionDenialKind::ProjectAccess,
                                            None,
                                        )
                                        .build());
                                    }
                                    Err(__e) => {
                                        $crate::__private::tracing::error!(
                                            project_id = $project_id,
                                            user_id = __user_id,
                                            error = %__e,
                                            "ProjectAccessChecker::user_can_access_project \
                                             infrastructure failure after no \
                                             permission-specific opinion — denying access"
                                        );
                                        return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                                            $crate::__private::axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                        )
                                        .type_("https://temps.sh/probs/project-access-check-failed")
                                        .title("Project Access Check Failed")
                                        .detail(
                                            "Could not verify project access; please try again",
                                        )
                                        .build());
                                    }
                                }
                            }
                            Ok(Some(__perms)) => {
                                // All against the one answer: a role that changes
                                // between two lookups could pass half of each.
                                for __needed in [
                                    $crate::permissions::Permission::$permission,
                                    $($crate::permissions::Permission::$also,)*
                                ] {
                                    let __required = __needed.to_string();
                                    if __perms.iter().any(|__p| __p == &__required) {
                                        continue;
                                    }
                                    return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                                        $crate::__private::axum::http::StatusCode::FORBIDDEN,
                                    )
                                    .type_("https://temps.sh/probs/project-permission-denied")
                                    .title("Project Permission Denied")
                                    .detail(format!(
                                        "Your role on this project does not include the {} \
                                         permission",
                                        __required
                                    ))
                                    .value("required_permission", __required.clone())
                                    .permission_denial(
                                        $crate::__private::temps_core::problemdetails::PermissionDenialKind::ProjectPermission,
                                        Some(__required),
                                    )
                                    .build());
                                }
                            }
                            Err(__e) => {
                                $crate::__private::tracing::error!(
                                    project_id = $project_id,
                                    user_id = __user_id,
                                    error = %__e,
                                    "ProjectAccessChecker::effective_project_permissions \
                                     infrastructure failure — denying access"
                                );
                                return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                                    $crate::__private::axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                )
                                .type_("https://temps.sh/probs/project-permission-check-failed")
                                .title("Project Permission Check Failed")
                                .detail(
                                    "Could not verify project permissions; please try again",
                                )
                                .build());
                            }
                        }
                    } else {
                        // user_id_opt() == None here is impossible today:
                        // deployment tokens (the only non-user auth source) are
                        // filtered by the outer is_deployment_token() check
                        // above, and every other AuthSource carries a user. If
                        // a future AuthSource variant broke that invariant,
                        // fail closed rather than silently skipping the
                        // project-scoped check.
                        return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                            $crate::__private::axum::http::StatusCode::FORBIDDEN,
                        )
                        .type_("https://temps.sh/probs/insufficient-permissions")
                        .title("Insufficient Permissions")
                        .detail(
                            "Could not resolve caller identity for project permission check",
                        )
                        .permission_denial(
                            $crate::__private::temps_core::problemdetails::PermissionDenialKind::MissingPrincipal,
                            Some($crate::permissions::Permission::$permission.to_string()),
                        )
                        .build());
                    }
                }
                // checker is None → no plugin registered → no-op beyond step 1.
            }
            // Admin / PlatformAdmin → unrestricted beyond step 1.
        }
    }};
}

/// Alias for permission_guard! macro for backwards compatibility
///
/// Usage in handler:
/// ```ignore
/// pub async fn delete_provider(
///     RequireAuth(auth): RequireAuth,
///     State(state): State<Arc<AppState>>,
///     Path(provider_id): Path<i32>,
/// ) -> impl IntoResponse {
///     permission_check!(auth, GitProvidersDelete);
///
///     // Your handler logic here
/// }
/// ```
#[macro_export]
macro_rules! permission_check {
    ($auth:expr, $permission:expr) => {
        if !$auth.has_permission(&$permission) {
            return Err($crate::__private::temps_core::error_builder::ErrorBuilder::new(
                $crate::__private::axum::http::StatusCode::FORBIDDEN,
            )
            .type_("https://temps.sh/probs/insufficient-permissions")
            .title("Insufficient Permissions")
            .detail($auth.missing_permission_detail(&$permission))
            .value("required_permission", $permission.to_string())
            .value("user_role", $auth.effective_role.to_string())
            .permission_denial(
                $crate::__private::temps_core::problemdetails::PermissionDenialKind::InsufficientPermission,
                Some($permission.to_string()),
            )
            .build());
        }
    };
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use async_trait::async_trait;
    use axum::response::IntoResponse;
    use chrono::Utc;
    use temps_core::problemdetails::{PermissionDenialKind, PermissionDenialMarker, Problem};
    use temps_core::ProjectAccessChecker;
    use temps_entities::users;

    use crate::context::AuthContext;
    use crate::permissions::{Permission, Role};

    // ---------------------------------------------------------------------------
    // Test helpers
    // ---------------------------------------------------------------------------

    fn test_user(id: i32) -> users::Model {
        let now = Utc::now();
        users::Model {
            id,
            name: "Test User".to_string(),
            email: format!("user{}@example.com", id),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn user_auth(role: Role) -> AuthContext {
        AuthContext::new_session(test_user(42), role)
    }

    fn deployment_token_auth() -> AuthContext {
        AuthContext::new_deployment_token(
            7,    // project_id
            None, // environment_id
            None, // deployment_id
            1,    // token_id
            "deploy-token".to_string(),
            vec![],
        )
    }

    fn denial_marker(problem: Problem) -> Option<PermissionDenialMarker> {
        problem
            .into_response()
            .extensions()
            .get::<PermissionDenialMarker>()
            .cloned()
    }

    fn run_instance_permission_guard(auth: &AuthContext) -> Result<(), Problem> {
        permission_guard!(auth, UsersWrite);
        Ok(())
    }

    fn run_permission_check(auth: &AuthContext) -> Result<(), Problem> {
        permission_check!(auth, Permission::UsersWrite);
        Ok(())
    }

    fn run_project_scope_guard(auth: &AuthContext, project_id: i32) -> Result<(), Problem> {
        project_scope_guard!(auth, project_id);
        Ok(())
    }

    fn run_deny_deployment_token(auth: &AuthContext) -> Result<(), Problem> {
        deny_deployment_token!(auth);
        Ok(())
    }

    #[test]
    fn synchronous_guard_denials_carry_stable_markers() {
        let auth = user_auth(Role::User);
        for problem in [
            run_instance_permission_guard(&auth).expect_err("user lacks users:write"),
            run_permission_check(&auth).expect_err("user lacks users:write"),
        ] {
            let marker = denial_marker(problem).expect("permission denial marker");
            assert_eq!(marker.kind(), PermissionDenialKind::InsufficientPermission);
            assert_eq!(marker.required_permission(), Some("users:write"));
        }

        let token = deployment_token_auth();
        let marker = denial_marker(
            run_project_scope_guard(&token, 8).expect_err("token is bound to project 7"),
        )
        .expect("project scope denial marker");
        assert_eq!(marker.kind(), PermissionDenialKind::CrossProjectScope);
        assert_eq!(marker.required_permission(), None);

        let marker = denial_marker(
            run_deny_deployment_token(&token).expect_err("deployment token is denied"),
        )
        .expect("deployment token denial marker");
        assert_eq!(
            marker.kind(),
            PermissionDenialKind::DeploymentTokenNotAllowed
        );
        assert_eq!(marker.required_permission(), None);
    }

    #[test]
    fn permission_guard_denial_is_a_403_problem_naming_permission_and_role() {
        let problem = run_instance_permission_guard(&user_auth(Role::Reader))
            .expect_err("reader lacks users:write");

        assert_eq!(problem.status_code, axum::http::StatusCode::FORBIDDEN);
        let field = |key: &str| problem.body.get(key).and_then(|value| value.as_str());
        assert_eq!(
            field("type"),
            Some("https://temps.sh/probs/insufficient-permissions")
        );
        assert_eq!(field("title"), Some("Insufficient Permissions"));
        assert_eq!(
            field("detail"),
            Some("This operation requires the users:write permission")
        );
        assert_eq!(field("required_permission"), Some("users:write"));
        assert_eq!(field("user_role"), Some("reader"));
    }

    #[test]
    fn permission_guard_lets_a_permitted_caller_through() {
        assert!(run_instance_permission_guard(&user_auth(Role::Admin)).is_ok());
        assert!(run_permission_check(&user_auth(Role::Admin)).is_ok());
    }

    /// A mock [`ProjectAccessChecker`] that returns a fixed outcome.
    struct MockChecker {
        result: fn() -> Result<bool, Box<dyn std::error::Error + Send + Sync>>,
    }

    impl MockChecker {
        fn allow() -> Arc<dyn ProjectAccessChecker> {
            Arc::new(MockChecker {
                result: || Ok(true),
            })
        }

        fn deny() -> Arc<dyn ProjectAccessChecker> {
            Arc::new(MockChecker {
                result: || Ok(false),
            })
        }

        fn error() -> Arc<dyn ProjectAccessChecker> {
            Arc::new(MockChecker {
                result: || Err(Box::new(std::io::Error::other("simulated DB failure"))),
            })
        }
    }

    #[async_trait]
    impl ProjectAccessChecker for MockChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            (self.result)()
        }
    }

    /// Runs the guard macro and returns `Ok(())` or `Err(Problem)`.
    async fn run_guard(
        auth: &AuthContext,
        project_id: i32,
        checker: Option<Arc<dyn ProjectAccessChecker>>,
    ) -> Result<(), Problem> {
        project_access_guard!(auth, project_id, checker);
        Ok(())
    }

    // ---------------------------------------------------------------------------
    // (a) No checker registered → no-op, request proceeds
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn no_checker_registered_is_noop() {
        let auth = user_auth(Role::User);
        let result = run_guard(&auth, 1, None).await;
        assert!(result.is_ok(), "no checker should be a no-op");
    }

    // ---------------------------------------------------------------------------
    // (b) Checker registered, checker returns Ok(true) → proceeds
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn checker_allow_proceeds() {
        let auth = user_auth(Role::User);
        let checker = Some(MockChecker::allow());
        let result = run_guard(&auth, 1, checker).await;
        assert!(result.is_ok(), "checker returning Ok(true) should allow");
    }

    // ---------------------------------------------------------------------------
    // (c) Checker returns Ok(false) → 403
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn checker_deny_returns_403() {
        let auth = user_auth(Role::User);
        let checker = Some(MockChecker::deny());
        let result = run_guard(&auth, 1, checker).await;
        let err = result.expect_err("checker returning Ok(false) should deny");
        assert_eq!(
            err.status_code,
            axum::http::StatusCode::FORBIDDEN,
            "denial should be HTTP 403"
        );
        let marker = denial_marker(err).expect("project access denial marker");
        assert_eq!(marker.kind(), PermissionDenialKind::ProjectAccess);
        assert_eq!(marker.required_permission(), None);
    }

    // ---------------------------------------------------------------------------
    // (d) Checker returns Err → fail-closed, 500
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn checker_error_returns_500() {
        let auth = user_auth(Role::User);
        let checker = Some(MockChecker::error());
        let result = run_guard(&auth, 1, checker).await;
        let err = result.expect_err("infrastructure error should deny");
        assert_eq!(
            err.status_code,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "infrastructure failure should be HTTP 500"
        );
        assert!(
            denial_marker(err).is_none(),
            "infrastructure failures must not be marked as auth denials"
        );
    }

    // ---------------------------------------------------------------------------
    // (e) Admin bypass — Role::Admin skips the checker entirely
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn admin_bypasses_checker() {
        let auth = user_auth(Role::Admin);
        // Even with a deny-all checker, Admin must not be blocked.
        let checker = Some(MockChecker::deny());
        let result = run_guard(&auth, 1, checker).await;
        assert!(result.is_ok(), "Admin should bypass the checker");
    }

    // ---------------------------------------------------------------------------
    // (f) PlatformAdmin bypass
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn platform_admin_bypasses_checker() {
        let auth = user_auth(Role::PlatformAdmin);
        let checker = Some(MockChecker::deny());
        let result = run_guard(&auth, 1, checker).await;
        assert!(result.is_ok(), "PlatformAdmin should bypass the checker");
    }

    // ---------------------------------------------------------------------------
    // (g) Deployment token bypass — no checker call, no user identity lookup
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn deployment_token_bypasses_checker() {
        let auth = deployment_token_auth();
        // Deployment tokens are governed by project_scope_guard! instead;
        // this guard must leave them untouched even with a deny-all checker.
        let checker = Some(MockChecker::deny());
        let result = run_guard(&auth, 7, checker).await;
        assert!(
            result.is_ok(),
            "deployment tokens should bypass project_access_guard!"
        );
    }

    // ---------------------------------------------------------------------------
    // project_permission_guard! tests (permission-specific project narrowing)
    // ---------------------------------------------------------------------------

    type EffectivePermissionsResult =
        Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>>;

    /// A mock [`ProjectAccessChecker`] whose `effective_project_permissions`
    /// result is configurable, for `project_permission_guard!` tests.
    /// `user_can_access_project` is a trivial always-allow stub — these tests
    /// never exercise it.
    struct MockPermissionChecker {
        result: Box<dyn Fn() -> EffectivePermissionsResult + Send + Sync>,
    }

    impl MockPermissionChecker {
        fn unrestricted() -> Arc<dyn ProjectAccessChecker> {
            Arc::new(MockPermissionChecker {
                result: Box::new(|| Ok(None)),
            })
        }

        fn with_perms(perms: &'static [&'static str]) -> Arc<dyn ProjectAccessChecker> {
            Arc::new(MockPermissionChecker {
                result: Box::new(move || {
                    Ok(Some(perms.iter().map(|perm| perm.to_string()).collect()))
                }),
            })
        }

        fn empty() -> Arc<dyn ProjectAccessChecker> {
            Arc::new(MockPermissionChecker {
                result: Box::new(|| Ok(Some(vec![]))),
            })
        }

        fn error() -> Arc<dyn ProjectAccessChecker> {
            Arc::new(MockPermissionChecker {
                result: Box::new(|| Err(Box::new(std::io::Error::other("simulated DB failure")))),
            })
        }
    }

    #[async_trait]
    impl ProjectAccessChecker for MockPermissionChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(true)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            (self.result)()
        }
    }

    /// Runs `project_permission_guard!` requiring `DeploymentsCreate` and
    /// returns `Ok(())` or `Err(Problem)`.
    async fn run_permission_guard(
        auth: &AuthContext,
        project_id: i32,
        checker: Option<Arc<dyn ProjectAccessChecker>>,
    ) -> Result<(), Problem> {
        project_permission_guard!(auth, DeploymentsCreate, project_id, checker);
        Ok(())
    }

    #[tokio::test]
    async fn permission_guard_instance_ceiling_blocks_before_project_lookup() {
        // Role::User lacks DeploymentsDelete outright — the instance-wide
        // check must reject before any project-scoped lookup happens, exactly
        // like permission_guard! does today.
        let auth = user_auth(Role::User);
        async fn run_delete_guard(
            auth: &AuthContext,
            project_id: i32,
            checker: Option<Arc<dyn ProjectAccessChecker>>,
        ) -> Result<(), Problem> {
            project_permission_guard!(auth, DeploymentsDelete, project_id, checker);
            Ok(())
        }
        // Even a checker that would grant everything must not matter — the
        // instance ceiling is checked first.
        let checker = Some(MockPermissionChecker::unrestricted());
        let result = run_delete_guard(&auth, 1, checker).await;
        let err = result.expect_err("instance-wide ceiling must reject before project lookup");
        assert_eq!(err.status_code, axum::http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn permission_guard_project_grant_cannot_widen_past_instance_ceiling() {
        // Narrowing-only invariant: a project-scoped checker can only ever
        // remove permissions the instance-wide role grants, never add ones it
        // didn't. Role::User lacks DeploymentsDelete outright (see
        // permission_guard_instance_ceiling_blocks_before_project_lookup), so
        // even a checker that explicitly grants "deployments:delete" at the
        // project level must not resurrect it — step 1 rejects before the
        // checker is ever consulted.
        let auth = user_auth(Role::User);
        async fn run_delete_guard(
            auth: &AuthContext,
            project_id: i32,
            checker: Option<Arc<dyn ProjectAccessChecker>>,
        ) -> Result<(), Problem> {
            project_permission_guard!(auth, DeploymentsDelete, project_id, checker);
            Ok(())
        }
        let checker = Some(MockPermissionChecker::with_perms(&["deployments:delete"]));
        let result = run_delete_guard(&auth, 1, checker).await;
        let err = result.expect_err(
            "a project-level grant must never widen permissions past the instance ceiling",
        );
        assert_eq!(err.status_code, axum::http::StatusCode::FORBIDDEN);
        // Must be the instance-wide rejection, proving the checker was never
        // reached — not the project-scoped "project-permission-denied" type,
        // which would imply the checker was consulted and (correctly) denied
        // it there instead of at the ceiling.
        assert_eq!(
            err.body.get("type").and_then(|v| v.as_str()),
            Some("https://temps.sh/probs/insufficient-permissions")
        );
    }

    #[tokio::test]
    async fn permission_guard_viewer_blocked_from_deploy() {
        // The reproduced hole: instance role `user` (has DeploymentsCreate
        // instance-wide) + a project-scoped role whose resolved permission
        // set does NOT include deployments:create → must be denied.
        let auth = user_auth(Role::User);
        let checker = Some(MockPermissionChecker::with_perms(&["projects:read"]));
        let result = run_permission_guard(&auth, 1, checker).await;
        let err = result.expect_err("a project role without deployments:create must be denied");
        assert_eq!(err.status_code, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(
            err.body.get("type").and_then(|v| v.as_str()),
            Some("https://temps.sh/probs/project-permission-denied")
        );
        let marker = denial_marker(err).expect("project permission denial marker");
        assert_eq!(marker.kind(), PermissionDenialKind::ProjectPermission);
        assert_eq!(marker.required_permission(), Some("deployments:create"));
    }

    #[tokio::test]
    async fn permission_guard_deployer_allowed_deploy() {
        let auth = user_auth(Role::User);
        let checker = Some(MockPermissionChecker::with_perms(&["deployments:create"]));
        let result = run_permission_guard(&auth, 1, checker).await;
        assert!(
            result.is_ok(),
            "a project role that includes deployments:create must be allowed"
        );
    }

    #[tokio::test]
    async fn permission_guard_empty_perms_denies() {
        let auth = user_auth(Role::User);
        let checker = Some(MockPermissionChecker::empty());
        let result = run_permission_guard(&auth, 1, checker).await;
        assert!(
            result.is_err(),
            "an empty project-scoped permission set must deny every action"
        );
    }

    #[tokio::test]
    async fn permission_guard_unrestricted_falls_through_to_instance_wide() {
        // Ok(None) means "no opinion" — the instance-wide result (which
        // already passed) stands.
        let auth = user_auth(Role::User);
        let checker = Some(MockPermissionChecker::unrestricted());
        let result = run_permission_guard(&auth, 1, checker).await;
        assert!(
            result.is_ok(),
            "Ok(None) must fall through to the instance-wide result"
        );
    }

    struct LegacyDenyChecker {
        user_can_access_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ProjectAccessChecker for LegacyDenyChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            self.user_can_access_calls.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }
    }

    #[tokio::test]
    async fn permission_guard_preserves_legacy_coarse_project_denial() {
        // A checker compiled before effective_project_permissions() existed only
        // implements user_can_access_project(). The default permission-specific
        // response is Ok(None), but project_permission_guard! must still invoke
        // the legacy coarse access check and deny if it denies.
        let auth = user_auth(Role::User);
        let calls = Arc::new(AtomicUsize::new(0));
        let checker: Arc<dyn ProjectAccessChecker> = Arc::new(LegacyDenyChecker {
            user_can_access_calls: Arc::clone(&calls),
        });

        let result = run_permission_guard(&auth, 1, Some(checker)).await;
        let err = result.expect_err("legacy coarse project denial must still deny");
        assert_eq!(err.status_code, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(
            err.body.get("type").and_then(|v| v.as_str()),
            Some("https://temps.sh/probs/project-access-denied")
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "project_permission_guard! must fall back to user_can_access_project() on Ok(None)"
        );
        let marker = denial_marker(err).expect("project access denial marker");
        assert_eq!(marker.kind(), PermissionDenialKind::ProjectAccess);
        assert_eq!(marker.required_permission(), None);
    }

    /// A role that is edited while a request runs: it allows one of two
    /// permissions, and then only the other.
    #[derive(Default)]
    struct EditedRoleChecker {
        lookups: AtomicUsize,
    }

    #[async_trait]
    impl ProjectAccessChecker for EditedRoleChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(true)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            let allowed = match self.lookups.fetch_add(1, Ordering::SeqCst) {
                0 => "environments:write",
                _ => "domains:write",
            };
            Ok(Some(vec![allowed.to_string()]))
        }
    }

    async fn run_hostname_guard(
        auth: &AuthContext,
        checker: Option<Arc<dyn ProjectAccessChecker>>,
    ) -> Result<(), Problem> {
        project_permission_guard!(
            auth,
            EnvironmentsWrite,
            1,
            checker,
            role_also: [DomainsWrite]
        );
        Ok(())
    }

    #[tokio::test]
    async fn permission_guard_reads_the_role_once_for_all_it_needs() {
        let checker = Arc::new(EditedRoleChecker::default());
        let err = run_hostname_guard(&user_auth(Role::User), Some(checker.clone()))
            .await
            .expect_err("neither version of the role allows both");
        assert_eq!(checker.lookups.load(Ordering::SeqCst), 1);
        let marker = denial_marker(err).expect("project permission denial marker");
        assert_eq!(marker.required_permission(), Some("domains:write"));
    }

    /// `role_also` is about the project role. What the account or key itself
    /// may do stays with the guard's own permission.
    #[tokio::test]
    async fn permission_guard_asks_only_the_role_for_what_it_also_needs() {
        let reader = user_auth(Role::Reader);
        let err = run_hostname_guard(&reader, None)
            .await
            .expect_err("a reader changes no environment");
        let marker = denial_marker(err).expect("permission denial marker");
        assert_eq!(marker.required_permission(), Some("environments:write"));

        let both = MockPermissionChecker::with_perms(&["environments:write", "domains:write"]);
        for (auth, checker) in [
            (user_auth(Role::User), Some(both)),
            (user_auth(Role::User), None),
            (
                user_auth(Role::Admin),
                Some(MockPermissionChecker::with_perms(&["projects:read"])),
            ),
        ] {
            assert!(run_hostname_guard(&auth, checker).await.is_ok());
        }
    }

    #[tokio::test]
    async fn permission_guard_resolver_error_returns_500() {
        let auth = user_auth(Role::User);
        let checker = Some(MockPermissionChecker::error());
        let result = run_permission_guard(&auth, 1, checker).await;
        let err = result.expect_err("infrastructure error must deny, never allow");
        assert_eq!(
            err.status_code,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(
            denial_marker(err).is_none(),
            "resolver failures must not be marked as auth denials"
        );
    }

    #[tokio::test]
    async fn permission_guard_no_checker_registered_is_instance_wide_only() {
        let auth = user_auth(Role::User);
        let result = run_permission_guard(&auth, 1, None).await;
        assert!(
            result.is_ok(),
            "no checker registered must reduce to the instance-wide check only"
        );
    }

    #[tokio::test]
    async fn permission_guard_admin_bypasses_project_narrowing() {
        let auth = user_auth(Role::Admin);
        // Even a deny-everything checker must not block an instance admin.
        let checker = Some(MockPermissionChecker::empty());
        let result = run_permission_guard(&auth, 1, checker).await;
        assert!(
            result.is_ok(),
            "instance Admin must bypass project narrowing"
        );
    }

    #[tokio::test]
    async fn permission_guard_platform_admin_bypasses_project_narrowing() {
        // PlatformAdmin's instance-wide role deliberately excludes
        // Deployments{Create,Write,Delete} (read-only on deployments) — use
        // DeploymentsRead here so this test isolates the bypass behaviour
        // instead of tripping the (correct, separate) instance-wide ceiling.
        async fn run_read_guard(
            auth: &AuthContext,
            project_id: i32,
            checker: Option<Arc<dyn ProjectAccessChecker>>,
        ) -> Result<(), Problem> {
            project_permission_guard!(auth, DeploymentsRead, project_id, checker);
            Ok(())
        }
        let auth = user_auth(Role::PlatformAdmin);
        let checker = Some(MockPermissionChecker::empty());
        let result = run_read_guard(&auth, 1, checker).await;
        assert!(
            result.is_ok(),
            "instance PlatformAdmin must bypass project narrowing"
        );
    }

    #[tokio::test]
    async fn permission_guard_deployment_token_bypasses_project_narrowing() {
        // `AuthContext::has_permission` deliberately only bridges deployment
        // tokens to a small explicit whitelist of `Permission` variants
        // (AnalyticsRead/AnalyticsWrite/EmailsSend) — DeploymentsCreate is
        // not one of them by design ("no implicit bridge from
        // deployment-token permissions to general control-plane
        // permissions"), so no deployment token can ever pass step 1 for
        // that permission, with or without this macro. Use AnalyticsRead
        // (one of the bridged permissions) so this test isolates what it's
        // actually testing: that project-scoped narrowing is skipped for
        // deployment tokens, once step 1 passes.
        async fn run_analytics_guard(
            auth: &AuthContext,
            project_id: i32,
            checker: Option<Arc<dyn ProjectAccessChecker>>,
        ) -> Result<(), Problem> {
            project_permission_guard!(auth, AnalyticsRead, project_id, checker);
            Ok(())
        }
        let auth = AuthContext::new_deployment_token(
            7,
            None,
            None,
            1,
            "deploy-token".to_string(),
            vec![temps_entities::deployment_tokens::DeploymentTokenPermission::AnalyticsRead],
        );
        let checker = Some(MockPermissionChecker::empty());
        let result = run_analytics_guard(&auth, 7, checker).await;
        assert!(
            result.is_ok(),
            "deployment tokens are governed by project_scope_guard! instead"
        );
    }

    // ---------------------------------------------------------------------------
    // ADR-028 Phase B: Coverage enumeration
    //
    // Every Rust source file that contains `project_scope_guard!` must also
    // contain either `project_access_guard!` or the stricter, self-contained
    // `project_permission_guard!` — the scope guard is always paired with one
    // of these project-access checks.
    // This test scans the workspace at test time and fails if any file has one
    // without the other, catching handlers added in future crates that omit the
    // companion guard.
    // ---------------------------------------------------------------------------

    #[test]
    fn every_project_scope_guard_has_access_guard_companion() {
        // Locate the workspace crates/ directory relative to this crate.
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        // temps-auth lives at <workspace>/crates/temps-auth
        let workspace_root = manifest_dir
            .parent() // crates/
            .and_then(|p| p.parent()) // workspace root
            .expect("cannot resolve workspace root from CARGO_MANIFEST_DIR");
        let crates_dir = workspace_root.join("crates");

        let mut violations: Vec<String> = Vec::new();

        for entry in walkdir::WalkDir::new(&crates_dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("rs"))
        {
            let path = entry.path();
            let contents = match std::fs::read_to_string(path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // Use `!(` to match actual macro invocations and avoid matching
            // doc-comment references like `[`project_scope_guard!`]`.
            let has_scope_guard = contents.contains("project_scope_guard!(");
            let has_access_guard = contents.contains("project_access_guard!(");
            let has_permission_guard = contents.contains("project_permission_guard!(");
            // Skip the file that defines the macros themselves.
            let is_definition_file = contents.contains("macro_rules! project_scope_guard")
                || contents.contains("macro_rules! project_access_guard");
            if is_definition_file {
                continue;
            }
            if has_scope_guard && !has_access_guard && !has_permission_guard {
                violations.push(format!("{}", path.display()));
            }
        }

        assert!(
            violations.is_empty(),
            "The following files have `project_scope_guard!` but are missing \
             both `project_access_guard!` and `project_permission_guard!` \
             (ADR-028 requires project scope and access checks to be paired):\n{}",
            violations.join("\n")
        );
    }

    /// ADR-028 Phase B — crate coverage snapshot.
    ///
    /// Documents which crates contain `project_access_guard!` usages as of the
    /// Phase B rollout. When a new crate with project-scoped handlers is added,
    /// this list must grow to maintain the inventory. Keep it sorted.
    ///
    /// The check is **bidirectional**:
    /// - Every crate in `expected_crates` must still have at least one
    ///   `project_access_guard!` call (catches accidental removal).
    /// - Every crate that has a `project_access_guard!` call must be in
    ///   `expected_crates` (catches new crates that add guard calls without
    ///   being registered in this inventory, closing the silent-omission gap
    ///   identified in the Phase B review).
    #[test]
    fn project_access_guard_coverage_snapshot() {
        let expected_crates: &[&str] = &[
            "temps-ai-agents",
            "temps-ai-chat",
            "temps-ai-gateway",
            "temps-analytics",
            "temps-analytics-events",
            "temps-analytics-funnels",
            "temps-analytics-performance",
            "temps-analytics-session-replay",
            "temps-blob",
            // Deployment tokens belong to one project: every token handler
            // checks the caller may reach that project.
            "temps-ci-tokens",
            "temps-deployments",
            "temps-email",
            // Receiving addresses and received mail belong to a project.
            "temps-email-inbound",
            "temps-environments",
            "temps-error-tracking",
            "temps-flags",
            // The Compose preview resolves a project's environment variables
            // when it is given a project ID.
            "temps-git",
            "temps-kv",
            "temps-log-aggregator",
            // MCP regression routers exercise the same project guard as REST replay.
            "temps-mcp-server",
            "temps-monitoring",
            // Naming another project in an internal access grant (ADR 101)
            // requires being able to reach that project.
            "temps-network-policy",
            // A notification route filtered to projects sends their
            // notifications to its destinations: creating, editing or
            // deleting one, and asking coverage about a project, needs access
            // to every project it names or already forwards.
            "temps-notifications",
            "temps-observability",
            "temps-otel",
            "temps-projects",
            "temps-providers",
            "temps-revenue",
            // Creating a sandbox *from* a project reads that project's repo
            // URL and git credential, so it is gated like any other
            // project-scoped read (ADR-036).
            "temps-sandbox",
            "temps-status-page",
            // Who a project is shared with is part of that project's data:
            // the access-grant endpoints guard themselves with the very
            // checker they register.
            "temps-teams",
            "temps-vulnerability-scanner",
            "temps-webhooks",
        ];

        // Verify the snapshot is sorted (makes PR diffs easier to review).
        let mut sorted = expected_crates.to_vec();
        sorted.sort_unstable();
        assert_eq!(
            expected_crates,
            sorted.as_slice(),
            "keep the coverage snapshot sorted alphabetically"
        );

        // Scan the workspace and collect crates that actually use project_access_guard!.
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("cannot resolve workspace root");
        let crates_dir = workspace_root.join("crates");

        let mut found_crates: std::collections::BTreeSet<String> = Default::default();

        for entry in walkdir::WalkDir::new(&crates_dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("rs"))
        {
            let path = entry.path();
            let contents = match std::fs::read_to_string(path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // Skip the file that defines the macro itself, and this crate's
            // own tests of it: neither is a handler.
            if contents.contains("macro_rules! project_access_guard")
                || path.starts_with(manifest_dir)
            {
                continue;
            }
            if contents.contains("project_access_guard!(") {
                // Derive the crate name from the directory that directly contains
                // this source file's Cargo.toml — walk up until we find it.
                let mut dir = path.parent();
                while let Some(d) = dir {
                    if d.join("Cargo.toml").exists() {
                        if let Some(name) = d.file_name().and_then(|n| n.to_str()) {
                            found_crates.insert(name.to_string());
                        }
                        break;
                    }
                    dir = d.parent();
                }
            }
        }

        // Direction 1: every expected crate must still have a guard call.
        for expected in expected_crates {
            assert!(
                found_crates.contains(*expected),
                "Crate `{}` is in the coverage snapshot but no `project_access_guard!` \
                 usage was found in its source — was it accidentally removed?",
                expected
            );
        }

        // Direction 2: every crate with a guard call must be in the snapshot.
        // This catches crates that add guard calls without registering in this
        // inventory, which would otherwise silently escape the coverage check.
        let expected_set: std::collections::BTreeSet<&str> =
            expected_crates.iter().copied().collect();
        let extra_found: Vec<&str> = found_crates
            .iter()
            .filter(|c| !expected_set.contains(c.as_str()))
            .map(|s| s.as_str())
            .collect();
        assert!(
            extra_found.is_empty(),
            "These crates use `project_access_guard!` but are not listed in the coverage \
             snapshot — add them to `expected_crates` (sorted alphabetically):\n{}",
            extra_found.join("\n")
        );
    }

    /// v1 coverage snapshot for `project_permission_guard!` (permission-specific
    /// project narrowing, distinct from `project_access_guard!`'s coarser
    /// "can touch this project at all" check).
    ///
    /// v1 deliberately covers only the highest-risk project-scoped actions
    /// (deployment create/trigger, project delete/settings, environment
    /// variable create/write/delete, domain create/write/delete) — see the
    /// ADR for the full rationale on what's deferred and why. This test is
    /// the "reviewed allowlist" that ADR calls for: it does NOT enumerate
    /// every handler function (that's noted as a mechanical follow-up once
    /// the seam is proven), but it does pin which CRATES are expected to use
    /// the guard, the same granularity `project_access_guard_coverage_snapshot`
    /// already uses. Bidirectional for the same reason that one is: catches
    /// both accidental removal and silent, unreviewed expansion.
    #[test]
    fn project_permission_guard_coverage_snapshot() {
        let expected_crates: &[&str] = &[
            // A project's own AI usage and limits: reading them narrows
            // ProjectsRead to the project whose usage is requested.
            "temps-ai-gateway",
            // Per-database backups narrow backup permissions to the project
            // whose database is backed up, restored or downloaded.
            "temps-backup",
            // Uploading, copying and deleting a project's blobs narrow
            // BlobWrite/BlobDelete to that project.
            "temps-blob",
            "temps-deployments",
            "temps-dns",
            "temps-environments",
            // Feature-flag mutations are project-scoped writes: a read-only
            // member of a project could otherwise flip that project's flags
            // with the instance-wide FlagsWrite the default role carries.
            "temps-flags",
            // An image source (ADR-140) decides what one project's
            // environment deploys: reading it narrows DeploymentsRead, and
            // writing, deleting or syncing it narrows DeploymentsCreate.
            "temps-image-automation",
            // Reachability (ADR 064) reads and changes how one project's
            // environment reaches visitors.
            "temps-ingress",
            // Persons, their timelines and their deletion (ADR-126) are one
            // project's visitor data: every handler narrows AnalyticsRead,
            // AnalyticsWrite or AnalyticsPersonsDelete to that project.
            "temps-insights",
            // Setting, counting, expiring and deleting a project's keys narrow
            // KvWrite/KvDelete to that project.
            "temps-kv",
            // Internal access grants (ADR 101) are a project's own setting:
            // listing them narrows ProjectsRead, and granting or revoking
            // narrows ProjectsWrite, to the project being called.
            "temps-network-policy",
            // Reading where a Compose stack runs and moving it between nodes
            // act on one project's environment, so each handler narrows
            // EnvironmentsRead/EnvironmentsWrite to that project.
            "temps-nodes",
            // Group membership, per-member repository inheritance and path
            // routes between member services rewrite what a specific project
            // serves or inherits, so each of those handlers narrows the
            // instance-wide permission to the project(s) it touches.
            "temps-project-groups",
            "temps-projects",
            "temps-providers",
            "temps-proxy",
            // A sandbox's runtime environment carries the credentials of its
            // project's services: owning the sandbox takes only reading the
            // project, so issuing them is narrowed to a role that works in it.
            "temps-sandbox",
            // Service policies and sandbox grant requests narrow project and
            // sandbox permissions to the project whose resources they access.
            "temps-service-access",
            "temps-status-page",
            // Surveys and their results belong to one project: every handler
            // narrows `surveys:read`/`surveys:write` to that project.
            "temps-surveys",
            // Workflow runs, events, settings and credentials (ADR-106) belong
            // to one project's environment: every handler narrows its
            // workflow permission to that project.
            "temps-workflows",
        ];

        let mut sorted = expected_crates.to_vec();
        sorted.sort_unstable();
        assert_eq!(
            expected_crates,
            sorted.as_slice(),
            "keep the coverage snapshot sorted alphabetically"
        );

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("cannot resolve workspace root");
        let crates_dir = workspace_root.join("crates");

        let mut found_crates: std::collections::BTreeSet<String> = Default::default();

        for entry in walkdir::WalkDir::new(&crates_dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("rs"))
        {
            let path = entry.path();
            let contents = match std::fs::read_to_string(path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // Skip the defining crate (the macro itself and its own tests):
            // neither is a handler.
            if contents.contains("macro_rules! project_permission_guard")
                || path.starts_with(manifest_dir)
            {
                continue;
            }
            if contents.contains("project_permission_guard!(") {
                let mut dir = path.parent();
                while let Some(d) = dir {
                    if d.join("Cargo.toml").exists() {
                        if let Some(name) = d.file_name().and_then(|n| n.to_str()) {
                            found_crates.insert(name.to_string());
                        }
                        break;
                    }
                    dir = d.parent();
                }
            }
        }

        for expected in expected_crates {
            assert!(
                found_crates.contains(*expected),
                "Crate `{}` is in the project_permission_guard! coverage snapshot but no \
                 usage was found in its source — was it accidentally removed?",
                expected
            );
        }

        let expected_set: std::collections::BTreeSet<&str> =
            expected_crates.iter().copied().collect();
        let extra_found: Vec<&str> = found_crates
            .iter()
            .filter(|c| !expected_set.contains(c.as_str()))
            .map(|s| s.as_str())
            .collect();
        assert!(
            extra_found.is_empty(),
            "These crates use `project_permission_guard!` but are not listed in the coverage \
             snapshot — add them to `expected_crates` (sorted alphabetically) after reviewing \
             the new usage:\n{}",
            extra_found.join("\n")
        );
    }
}
