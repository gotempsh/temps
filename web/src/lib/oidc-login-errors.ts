// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Maps opaque SSO error codes (from `login_error_code_for` in
 * `oidc_handler.rs`) to user-facing messages. Server returns codes
 * instead of raw IdP text so we don't leak IdP error descriptions
 * into the browser URL / history / Referer. Unknown codes fall
 * through to a generic message.
 */
export const OIDC_ERROR_MESSAGES: Record<string, string> = {
  idp_error:
    'Your identity provider rejected the login. Check that your account is allowed.',
  idp_unreachable:
    "We couldn't reach your identity provider. Try again in a moment.",
  idp_rejected_code:
    'Your identity provider rejected the authorization code. Try signing in again.',
  state_invalid:
    'This SSO link is invalid or has already been used. Start sign-in again.',
  state_expired: 'This SSO link expired. Start sign-in again.',
  id_token_invalid:
    'Your identity provider returned an invalid token. Contact your administrator.',
  callback_invalid: 'The SSO callback was malformed. Start sign-in again.',
  email_missing:
    'Your identity provider did not return an email address. Grant the "email" scope and try again.',
  email_not_verified:
    'Your identity provider has not confirmed your email. Verify it at the IdP, then try again.',
  user_not_provisioned:
    'No Temps account exists for this email. Ask an administrator to create one.',
  provider_disabled: 'This SSO provider is currently disabled.',
  credentials_changed:
    'Your password was reset by an administrator while you were signing in. Start sign-in again.',
  provider_not_found: 'The SSO provider configuration was not found.',
  no_provider_configured:
    'No SSO provider is configured on this Temps instance.',
  issuer_invalid: 'The SSO provider URL is invalid.',
  return_to_invalid: 'Invalid post-login redirect target.',
  role_invalid: 'The role assigned by the SSO provider is invalid.',
  role_mapping_not_found: 'No matching SSO role mapping.',
  provider_conflict: 'SSO provider configuration conflict.',
  provider_managed_by_cloud:
    'This SSO provider is managed by Temps Cloud and cannot be edited here.',
  insufficient_role:
    "Your Temps Cloud account doesn't have the owner or admin role on this instance. Ask an instance owner or admin to grant it, then try again.",
  issuer_managed_by_cloud:
    'This issuer is already used by the Temps Cloud-managed sign-in provider. Use "Continue with Temps Cloud" to sign in, or remove the Cloud link before adding a custom provider with this issuer.',
  provider_revoked:
    'This SSO provider was changed, disabled or removed while you were signing in. Start sign-in again, or use another way to sign in.',
  link_reset:
    'Your SSO link was reset while you were signing in. Sign in with SSO again.',
  role_changed:
    'You were given an admin role while you were signing in, and admins need two-factor authentication. Sign in with SSO again to set it up.',
  identity_mismatch:
    'This Temps account is linked to a different identity at your provider. Ask an administrator to reset your SSO link under Users, then sign in again.',
  link_not_allowed:
    'This is an admin account, so single sign-on does not link to it by itself. Sign in another way, choose "Allow next link" for this provider under Single sign-on on your Account page, then sign in with SSO again.',
  account_deleted:
    'The Temps account linked to this identity was deleted. Ask an administrator to restore it.',
  user_unavailable:
    'Your Temps account could not be found or is no longer active. Ask an administrator.',
  role_request_unavailable:
    'This role request was replaced or its provider is off. Ask an administrator.',
  internal_error:
    'An internal error occurred while processing the SSO callback.',
}

export function oidcErrorMessage(reason: string | null): string {
  if (!reason) return 'SSO sign-in failed.'
  return OIDC_ERROR_MESSAGES[reason] ?? 'SSO sign-in failed.'
}
