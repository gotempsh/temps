// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may have a source archive inspected (`POST /drop/inspect`).

use std::sync::Arc;

use temps_auth::{permission_guard, project_permission_guard, AuthContext};
use temps_core::problemdetails::Problem;
use temps_core::ProjectAccessChecker;

/// The inspection reads only the archive the request carries. It is the step
/// before creating a project from that archive, hence `projects:create`.
///
/// An API key confined to a project can create none: it inspects what it is
/// about to deploy into its own project, so it needs what that deploy needs,
/// `deployments:create` there, and its owner must still have it. An
/// account-wide caller is held to `projects:create` as before.
pub(super) async fn require_drop_inspection(
    auth: &AuthContext,
    project_access_checker: &Option<Arc<dyn ProjectAccessChecker>>,
) -> Result<(), Problem> {
    match auth.api_key_scope() {
        Some(scope) => {
            project_permission_guard!(
                auth,
                DeploymentsCreate,
                scope.project_id,
                project_access_checker
            );
        }
        None => permission_guard!(auth, ProjectsCreate),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use temps_auth::{context::ApiKeyScope, Permission};

    /// The key's owner has these permissions in project 7 and is no member of any other.
    struct InProjectSeven(Vec<Permission>);

    #[temps_core::async_trait::async_trait]
    impl ProjectAccessChecker for InProjectSeven {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(project_id == 7)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            let held = if project_id == 7 { &self.0[..] } else { &[] };
            Ok(Some(held.iter().map(ToString::to_string).collect()))
        }
    }

    fn owner_with(permissions: Vec<Permission>) -> Option<Arc<dyn ProjectAccessChecker>> {
        Some(Arc::new(InProjectSeven(permissions)))
    }

    fn key(project_id: Option<i32>, permissions: Vec<Permission>) -> AuthContext {
        let now = chrono::Utc::now();
        let user = temps_entities::users::Model {
            id: 42,
            name: "Test User".into(),
            email: "test@example.com".into(),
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
        };
        AuthContext::new_api_key(user, None, Some(permissions), "key".into(), 1)
            .with_api_key_scope(ApiKeyScope::from_ids(project_id, None).expect("a scope"))
    }

    async fn answer(
        auth: &AuthContext,
        checker: Option<Arc<dyn ProjectAccessChecker>>,
    ) -> Result<(), StatusCode> {
        require_drop_inspection(auth, &checker)
            .await
            .map_err(|problem| problem.status_code)
    }

    #[tokio::test]
    async fn a_deploy_only_key_of_a_project_may_inspect_what_it_deploys() {
        let auth = key(Some(7), vec![Permission::DeploymentsCreate]);
        assert_eq!(answer(&auth, None).await, Ok(()));
        let member = owner_with(vec![Permission::DeploymentsCreate]);
        assert_eq!(answer(&auth, member).await, Ok(()));
    }

    #[tokio::test]
    async fn a_project_key_that_may_not_deploy_there_is_refused() {
        // Creating projects is nothing a confined key can do.
        for held in [
            vec![],
            vec![Permission::ProjectsCreate],
            vec![Permission::DeploymentsRead],
        ] {
            let auth = key(Some(7), held);
            assert_eq!(answer(&auth, None).await, Err(StatusCode::FORBIDDEN));
        }
    }

    /// The owner's own role in the project still bounds the key, and a key of
    /// a project its owner is not a member of gets nothing from a role in
    /// another one.
    #[tokio::test]
    async fn the_key_is_held_to_its_owners_role_in_its_own_project() {
        let reading_owner = owner_with(vec![Permission::DeploymentsRead]);
        let auth = key(Some(7), vec![Permission::DeploymentsCreate]);
        assert!(answer(&auth, reading_owner).await.is_err());

        let deploying_owner = owner_with(vec![Permission::DeploymentsCreate]);
        let auth = key(Some(8), vec![Permission::DeploymentsCreate]);
        assert!(answer(&auth, deploying_owner).await.is_err());
    }

    #[tokio::test]
    async fn an_account_wide_key_still_needs_to_create_projects() {
        let deploys = key(None, vec![Permission::DeploymentsCreate]);
        assert_eq!(answer(&deploys, None).await, Err(StatusCode::FORBIDDEN));
        let creates = key(None, vec![Permission::ProjectsCreate]);
        assert_eq!(answer(&creates, None).await, Ok(()));
    }
}
