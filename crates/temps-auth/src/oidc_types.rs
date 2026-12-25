// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use temps_core::secret_string::SecretString;
use utoipa::ToSchema;

/// Derive a stable URL slug for an OIDC provider that can be shown to
/// unauthenticated callers without leaking the internal integer primary key.
///
/// Algorithm: `lowercase-hyphenated-name` + `-` + first 4 bytes of
/// `SHA-256(id_le_bytes || name_utf8)` as lowercase hex. The hash suffix
/// makes the slug collision-resistant across providers that happen to share
/// the same display name after slugification.
pub fn derive_provider_slug(id: i32, name: &str) -> String {
    // Slugify: lowercase, replace non-alphanumeric runs with hyphens, trim.
    let base: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");

    // 4-byte hash suffix for collision resistance and to prevent reverse-
    // mapping the integer ID from the slug alone.
    let mut hasher = Sha256::new();
    hasher.update(id.to_le_bytes());
    hasher.update(name.as_bytes());
    let digest = hasher.finalize();
    let suffix = hex::encode(&digest[..4]);

    if base.is_empty() {
        // Degenerate name (all non-alphanumeric). Fall back to pure hash.
        suffix
    } else {
        format!("{base}-{suffix}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OidcProviderSummary {
    /// Stable opaque slug — use this as the path parameter when initiating
    /// OIDC login (`/auth/oidc/login/{slug}`). The integer database ID is
    /// intentionally omitted from this public endpoint to prevent provider
    /// enumeration.
    pub slug: String,
    pub name: String,
    /// The template the provider was created from — e.g. `keycloak`,
    /// `okta`, `auth0`, `google`, `azure-ad`, or `generic`. Surfaced on
    /// the public login endpoint so the unauthenticated login page can
    /// render the right brand logo on the "Sign in with X" button.
    /// Never sensitive — the template name is part of the provider's
    /// public identity, not configuration.
    pub template: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OidcProviderResponse {
    pub id: i32,
    pub name: String,
    pub issuer_url: String,
    pub client_id: String,
    /// Always masked — the secret is never returned after creation.
    pub client_secret: String,
    pub scopes: String,
    pub jit_provisioning: bool,
    pub enabled: bool,
    pub template: String,
    pub group_claim: String,
    pub role_claim: String,
    pub default_role: String,
    /// When true, the resolver skips the `email_verified` claim gate
    /// during SSO login. Only safe for IdPs where an admin controls
    /// user provisioning — see `oidc_providers::Model::trust_idp_email`.
    pub trust_idp_email: bool,
    /// ADR-045 §4: true only for the provider Temps Cloud provisions for
    /// console access. The admin UI should disable edit/delete controls for
    /// such a row — the API itself refuses those requests regardless
    /// (`OidcError::ManagedByCloudEdit`/`ManagedByCloudDelete`).
    pub managed_by_cloud: bool,
    /// When true, a sign-in never gains privileged access by itself: a
    /// privileged role resolved from its claims waits for an administrator's
    /// confirmation, and it does not link into an account that holds a
    /// privileged role until that account allows it. Always false on the
    /// Cloud-managed provider, which only admits admins.
    pub confirm_privileged_roles: bool,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CreateOidcProviderRequest {
    pub name: String,
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: SecretString,
    #[serde(default = "default_scopes")]
    pub scopes: String,
    #[serde(default = "default_true")]
    pub jit_provisioning: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_template")]
    pub template: String,
    #[serde(default = "default_group_claim")]
    pub group_claim: String,
    #[serde(default = "default_role_claim")]
    pub role_claim: String,
    #[serde(default = "default_role")]
    pub default_role: String,
    /// Defaults false. Set to true only for IdPs where an admin
    /// controls user provisioning (corporate Okta, Azure AD) and
    /// self-signup of arbitrary emails is not possible — see the
    /// `trust_idp_email` field on `oidc_providers::Model` for the
    /// security tradeoff this enables.
    #[serde(default)]
    pub trust_idp_email: bool,
    /// Defaults true. When on, a sign-in never gains privileged access by
    /// itself: a user whose claims resolve to a privileged role they do not
    /// already hold gets `default_role` (or `user`, if `default_role` is
    /// itself privileged) and the request waits for an administrator to
    /// confirm it; and a sign-in that matches, by email, an account holding
    /// a privileged role links to it only after the account's holder allows
    /// it or an administrator resets the account's link.
    #[serde(default = "default_true")]
    pub confirm_privileged_roles: bool,
}

fn default_scopes() -> String {
    "openid email profile".to_string()
}

fn default_template() -> String {
    "generic".to_string()
}

fn default_group_claim() -> String {
    "groups".to_string()
}

fn default_role_claim() -> String {
    "roles".to_string()
}

fn default_role() -> String {
    "user".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Clone, Deserialize, ToSchema)]
pub struct UpdateOidcProviderRequest {
    pub name: Option<String>,
    pub issuer_url: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<SecretString>,
    pub scopes: Option<String>,
    pub jit_provisioning: Option<bool>,
    pub enabled: Option<bool>,
    pub template: Option<String>,
    pub group_claim: Option<String>,
    pub role_claim: Option<String>,
    pub default_role: Option<String>,
    pub trust_idp_email: Option<bool>,
    /// See `CreateOidcProviderRequest::confirm_privileged_roles`.
    pub confirm_privileged_roles: Option<bool>,
    /// Accept that this change unlinks every user of the provider: they are
    /// signed out and link again at their next sign-in. Without it, a change
    /// that would do that while users are linked is refused (409) with their
    /// number in `linked_users`, and nothing is saved. `held_admins` of them
    /// are administrators of a provider that confirms admin access, who link
    /// again only once they or another administrator allow it. A change after
    /// which no administrator could sign in is refused in any case.
    pub unlink_users: Option<bool>,
}

impl UpdateOidcProviderRequest {
    /// Whether this disables the provider and asks for nothing else, so that
    /// it only takes access away. Decided from the request alone: a field sent
    /// with the value it has now could still undo a change made meanwhile.
    pub fn only_disables(&self) -> bool {
        // No `..`: a new field does not compile until it is counted here.
        let Self {
            name,
            issuer_url,
            client_id,
            client_secret,
            scopes,
            jit_provisioning,
            enabled,
            template,
            group_claim,
            role_claim,
            default_role,
            trust_idp_email,
            confirm_privileged_roles,
            unlink_users,
        } = self;
        *enabled == Some(false)
            && client_secret.is_none()
            && jit_provisioning.is_none()
            && trust_idp_email.is_none()
            && confirm_privileged_roles.is_none()
            && unlink_users.is_none()
            && [
                name,
                issuer_url,
                client_id,
                scopes,
                template,
                group_claim,
                role_claim,
                default_role,
            ]
            .into_iter()
            .all(Option::is_none)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OidcTestConnectionResponse {
    pub success: bool,
    pub message: String,
}

/// A user linked to an identity at a given OIDC provider. Used by the
/// admin "Users for provider" panel — the `oidc_subject` is the
/// IdP-side identifier we matched on, useful when diagnosing why a
/// user can or can't log in.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OidcProviderUserResponse {
    pub id: i32,
    pub name: String,
    pub email: String,
    pub email_verified: bool,
    pub mfa_enabled: bool,
    pub oidc_subject: Option<String>,
    #[schema(value_type = String, format = DateTime, example = "2024-01-15T14:30:00Z")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[schema(value_type = String, format = DateTime, example = "2024-01-15T14:30:00Z")]
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// `subject` is the user's identity at the provider being listed, which is
/// not always the one they signed in with last (`users.oidc_subject`).
pub fn provider_user_to_response(
    user: temps_entities::users::Model,
    subject: String,
) -> OidcProviderUserResponse {
    OidcProviderUserResponse {
        id: user.id,
        name: user.name,
        email: user.email,
        email_verified: user.email_verified,
        mfa_enabled: user.mfa_enabled,
        oidc_subject: Some(subject),
        created_at: user.created_at,
        updated_at: user.updated_at,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OidcRoleMappingResponse {
    pub id: i32,
    pub provider_id: i32,
    pub priority: i32,
    pub idp_group: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateOidcRoleMappingRequest {
    pub priority: i32,
    pub idp_group: String,
    pub role: String,
}

const MASKED_SECRET: &str = "***";

pub fn mask_secret() -> String {
    MASKED_SECRET.to_string()
}

pub fn provider_to_response(
    provider: &temps_entities::oidc_providers::Model,
) -> OidcProviderResponse {
    OidcProviderResponse {
        id: provider.id,
        name: provider.name.clone(),
        issuer_url: provider.issuer_url.clone(),
        client_id: provider.client_id.clone(),
        client_secret: mask_secret(),
        scopes: provider.scopes.clone(),
        jit_provisioning: provider.jit_provisioning,
        enabled: provider.enabled,
        template: provider.template.clone(),
        group_claim: provider.group_claim.clone(),
        role_claim: provider.role_claim.clone(),
        default_role: provider.default_role.clone(),
        trust_idp_email: provider.trust_idp_email,
        managed_by_cloud: provider.managed_by_cloud,
        confirm_privileged_roles: provider.confirm_privileged_roles,
    }
}

pub fn role_mapping_to_response(
    mapping: &temps_entities::oidc_role_mappings::Model,
) -> OidcRoleMappingResponse {
    OidcRoleMappingResponse {
        id: mapping.id,
        provider_id: mapping.provider_id,
        priority: mapping.priority,
        idp_group: mapping.idp_group.clone(),
        role: mapping.role.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_derive_provider_slug_basic() {
        let slug = derive_provider_slug(1, "Corp Okta");
        // Must start with slugified name
        assert!(slug.starts_with("corp-okta-"), "slug: {slug}");
        // Suffix must be 8 hex chars (4 bytes)
        let suffix = slug.split('-').next_back().unwrap();
        assert_eq!(suffix.len(), 8, "hex suffix length: {slug}");
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_derive_provider_slug_deterministic() {
        let a = derive_provider_slug(42, "Internal Keycloak");
        let b = derive_provider_slug(42, "Internal Keycloak");
        assert_eq!(a, b, "slug must be deterministic");
    }

    #[test]
    fn test_derive_provider_slug_different_ids_differ() {
        let a = derive_provider_slug(1, "Google");
        let b = derive_provider_slug(2, "Google");
        assert_ne!(
            a, b,
            "same name but different IDs must produce different slugs"
        );
    }

    #[test]
    fn test_derive_provider_slug_empty_name() {
        // All non-alphanumeric name → pure 8-char hash
        let slug = derive_provider_slug(5, "---");
        assert_eq!(slug.len(), 8, "pure hash fallback: {slug}");
    }

    #[test]
    fn create_request_trust_idp_email_defaults_false() {
        // SECURITY-CRITICAL: a missing field must default to `false`,
        // so an admin POSTing an existing payload (e.g. via the API)
        // can never accidentally end up with the email_verified gate
        // disabled. If this test ever fails because someone changed
        // the default to `true`, that change reintroduces the
        // account-takeover vector documented on `oidc_providers::Model::trust_idp_email`.
        let json = r#"{
            "name": "Corp",
            "issuer_url": "https://idp.example.com",
            "client_id": "abc",
            "client_secret": "shh"
        }"#;
        let req: CreateOidcProviderRequest = serde_json::from_str(json).unwrap();
        assert!(
            !req.trust_idp_email,
            "trust_idp_email must default to false when omitted"
        );
    }

    /// A provider created through the API withholds privileged roles from
    /// its claims until an administrator confirms them, unless the request
    /// says otherwise. (Rows that predate the column keep `false`.)
    #[test]
    fn create_request_confirm_privileged_roles_defaults_true() {
        let json = r#"{
            "name": "Corp",
            "issuer_url": "https://idp.example.com",
            "client_id": "abc",
            "client_secret": "shh"
        }"#;
        let req: CreateOidcProviderRequest = serde_json::from_str(json).unwrap();
        assert!(req.confirm_privileged_roles);

        let opted_out: CreateOidcProviderRequest = serde_json::from_str(
            r#"{"name": "Corp", "issuer_url": "https://idp.example.com",
                "client_id": "abc", "client_secret": "shh",
                "confirm_privileged_roles": false}"#,
        )
        .unwrap();
        assert!(!opted_out.confirm_privileged_roles);
    }

    #[test]
    fn create_request_trust_idp_email_round_trip_true() {
        // Confirms the field is wired through serde (typo in
        // `#[serde]` attrs would silently drop it).
        let json = r#"{
            "name": "Corp",
            "issuer_url": "https://idp.example.com",
            "client_id": "abc",
            "client_secret": "shh",
            "trust_idp_email": true
        }"#;
        let req: CreateOidcProviderRequest = serde_json::from_str(json).unwrap();
        assert!(req.trust_idp_email);
    }

    #[test]
    fn provider_to_response_round_trips_trust_idp_email() {
        let model = temps_entities::oidc_providers::Model {
            id: 7,
            name: "okta".into(),
            issuer_url: "https://example.okta.com".into(),
            client_id: "client".into(),
            client_secret_encrypted: "ciphertext".into(),
            scopes: "openid email profile".into(),
            jit_provisioning: true,
            enabled: true,
            template: "okta".into(),
            group_claim: "groups".into(),
            role_claim: "roles".into(),
            default_role: "user".into(),
            trust_idp_email: true,
            managed_by_cloud: false,
            admin_only_role_required: false,
            confirm_privileged_roles: false,
            cloud_sessions_confirmed_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let resp = provider_to_response(&model);
        assert!(resp.trust_idp_email);
        assert!(!resp.managed_by_cloud);
        // Sanity: secret is always masked.
        assert_eq!(resp.client_secret, "***");
    }

    #[test]
    fn test_oidc_provider_summary_no_id_field() {
        // Compile-time check: OidcProviderSummary has `slug` but no `id`.
        let summary = OidcProviderSummary {
            slug: "test-slug-aabbccdd".to_string(),
            name: "Test Provider".to_string(),
            template: "generic".to_string(),
        };
        assert_eq!(summary.slug, "test-slug-aabbccdd");
        // The following would be a compile error if `id` were present:
        // let _ = summary.id;
    }
}
