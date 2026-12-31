// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  CreateOidcProviderRequest,
  OidcProviderResponse,
  UpdateOidcProviderRequest,
} from '@/api/client/types.gen'
import type { OidcProviderFormValues } from '@/components/settings/OidcProviderForm'

export type OidcTemplateDefaults = {
  scopes: string
  group_claim: string
  role_claim: string
  default_role: string
}

export const OIDC_TEMPLATE_DEFAULTS: Record<string, OidcTemplateDefaults> = {
  okta: {
    scopes: 'openid profile email groups',
    group_claim: 'groups',
    role_claim: 'roles',
    default_role: 'user',
  },
  auth0: {
    scopes: 'openid profile email',
    group_claim: 'https://temps.sh/groups',
    role_claim: 'https://temps.sh/roles',
    default_role: 'user',
  },
  keycloak: {
    scopes: 'openid profile email roles',
    group_claim: 'groups',
    role_claim: 'roles',
    default_role: 'user',
  },
  google: {
    scopes: 'openid profile email',
    group_claim: '',
    role_claim: '',
    default_role: 'user',
  },
  'azure-ad': {
    scopes: 'openid profile email',
    group_claim: 'groups',
    role_claim: 'roles',
    default_role: 'user',
  },
  generic: {
    scopes: 'openid profile email',
    group_claim: 'groups',
    role_claim: 'roles',
    default_role: 'user',
  },
}

export type OidcTemplatePlaceholders = {
  name: string
  issuer_url: string
  scopes: string
  role_claim: string
  group_claim: string
}

export const OIDC_TEMPLATE_PLACEHOLDERS: Record<
  string,
  OidcTemplatePlaceholders
> = {
  okta: {
    name: 'Okta — Production',
    issuer_url: 'https://<TENANT>.okta.com/oauth2/default',
    scopes: 'openid profile email groups',
    role_claim: 'roles',
    group_claim: 'groups',
  },
  auth0: {
    name: 'Auth0 — Production',
    issuer_url: 'https://<TENANT_NAME>.<REGION>.auth0.com',
    scopes: 'openid profile email',
    role_claim: 'https://temps.sh/roles',
    group_claim: 'https://temps.sh/groups',
  },
  keycloak: {
    name: 'Keycloak — Production',
    issuer_url: 'https://<KEYCLOAK_HOST>/realms/<REALM>',
    scopes: 'openid profile email roles',
    role_claim: 'roles',
    group_claim: 'groups',
  },
  google: {
    name: 'Google Workspace',
    issuer_url: 'https://accounts.google.com',
    scopes: 'openid profile email',
    role_claim: '',
    group_claim: '',
  },
  'azure-ad': {
    name: 'Azure AD — Production',
    issuer_url: 'https://login.microsoftonline.com/<TENANT_ID>/v2.0',
    scopes: 'openid profile email',
    role_claim: 'roles',
    group_claim: 'groups',
  },
  generic: {
    name: 'My SSO Provider',
    issuer_url: 'https://idp.example.com',
    scopes: 'openid profile email',
    role_claim: 'roles',
    group_claim: 'groups',
  },
}

export function getOidcTemplatePlaceholders(
  template: string
): OidcTemplatePlaceholders {
  return (
    OIDC_TEMPLATE_PLACEHOLDERS[template] ?? OIDC_TEMPLATE_PLACEHOLDERS.generic
  )
}

export const OIDC_TEMPLATE_OPTIONS = [
  {
    id: 'generic',
    name: 'Generic OIDC',
    description: 'Any OpenID Connect provider with standard claims',
  },
  {
    id: 'okta',
    name: 'Okta',
    description: 'Okta Workforce Identity with groups scope',
  },
  {
    id: 'auth0',
    name: 'Auth0',
    description: 'Auth0 tenant with custom role/group claims',
  },
  {
    id: 'keycloak',
    name: 'Keycloak',
    description: 'Self-hosted Keycloak realm',
  },
  {
    id: 'google',
    name: 'Google',
    description: 'Google OAuth — email/profile only, no group mapping',
  },
  {
    id: 'azure-ad',
    name: 'Azure AD',
    description: 'Microsoft Entra ID (Azure AD) OIDC',
  },
] as const

export type OidcTemplateId = (typeof OIDC_TEMPLATE_OPTIONS)[number]['id']

export function createDefaultOidcProviderForm(
  template: OidcTemplateId = 'generic'
): CreateOidcProviderRequest {
  const defaults =
    OIDC_TEMPLATE_DEFAULTS[template] ?? OIDC_TEMPLATE_DEFAULTS.generic
  return {
    name: '',
    issuer_url: '',
    client_id: '',
    client_secret: '',
    scopes: defaults.scopes,
    jit_provisioning: true,
    enabled: false,
    template,
    group_claim: defaults.group_claim,
    role_claim: defaults.role_claim,
    default_role: defaults.default_role,
    trust_idp_email: false,
    confirm_privileged_roles: true,
  }
}

export function providerToFormValues(
  provider: OidcProviderResponse
): OidcProviderFormValues {
  return {
    name: provider.name,
    template: provider.template,
    enabled: provider.enabled,
    issuer_url: provider.issuer_url,
    client_id: provider.client_id,
    client_secret: '',
    scopes: provider.scopes,
    default_role: provider.default_role,
    role_claim: provider.role_claim,
    group_claim: provider.group_claim,
    jit_provisioning: provider.jit_provisioning,
    trust_idp_email: provider.trust_idp_email,
    confirm_privileged_roles: provider.confirm_privileged_roles,
  }
}

/** What the provider editor saves. */
export type OidcProviderUpdateBody = {
  name: string
  issuer_url: string
  client_id: string
  client_secret?: string
  scopes: string
  enabled: boolean
  jit_provisioning: boolean
  template: string
  group_claim: string
  role_claim: string
  default_role: string
  trust_idp_email: boolean
  confirm_privileged_roles?: boolean
  unlink_users?: boolean
}

/** Who a save would unlink. */
export type UsersToUnlink = {
  users: number
  /** Administrators among them the provider will not link again by itself. */
  heldAdmins: number
}

/**
 * Who a refused save would unlink, when that is why the server refused it.
 * The server decides which changes do: it compares the issuers, and nothing
 * was saved yet.
 */
export function usersToUnlink(error: unknown): UsersToUnlink | undefined {
  if (!error || typeof error !== 'object') return undefined
  const problem = error as {
    type?: unknown
    linked_users?: unknown
    held_admins?: unknown
  }
  if (
    problem.type !==
      'https://temps.sh/probs/oidc-provider-change-unlinks-users' ||
    typeof problem.linked_users !== 'number'
  ) {
    return undefined
  }
  return {
    users: problem.linked_users,
    heldAdmins:
      typeof problem.held_admins === 'number' ? problem.held_admins : 0,
  }
}

/**
 * The update body for the provider editor. `loaded` is the form as it was
 * filled from the server. `confirm_privileged_roles` is sent only when the
 * administrator changed it from that, so saving an unrelated change (a name)
 * never undoes another administrator's change to the confirmation policy
 * made while this editor was open. The server keeps an omitted field.
 */
export function oidcProviderUpdateBody(
  form: OidcProviderFormValues,
  loaded: OidcProviderFormValues
): OidcProviderUpdateBody {
  return {
    name: form.name.trim(),
    issuer_url: form.issuer_url.trim(),
    client_id: form.client_id.trim(),
    ...(form.client_secret.trim().length > 0
      ? { client_secret: form.client_secret }
      : {}),
    scopes: form.scopes.trim(),
    enabled: form.enabled,
    jit_provisioning: form.jit_provisioning,
    template: form.template,
    group_claim: form.group_claim.trim(),
    role_claim: form.role_claim.trim(),
    default_role: form.default_role,
    trust_idp_email: form.trust_idp_email,
    ...(form.confirm_privileged_roles !== loaded.confirm_privileged_roles
      ? { confirm_privileged_roles: form.confirm_privileged_roles }
      : {}),
  }
}

/**
 * What saving the edit form sends. Disabling a provider and changing nothing
 * else is sent as only that: the server runs it at once, while a request that
 * sets anything more can wait for a second person.
 */
export function oidcProviderUpdate(
  form: OidcProviderFormValues,
  loaded: OidcProviderFormValues
): UpdateOidcProviderRequest {
  const update = oidcProviderUpdateBody(form, loaded)
  const disabled = oidcProviderUpdateBody({ ...loaded, enabled: false }, loaded)
  const onlyDisables =
    loaded.enabled && JSON.stringify(update) === JSON.stringify(disabled)
  return onlyDisables ? { enabled: false } : update
}

export function isOidcEditFormValid(form: OidcProviderFormValues): boolean {
  return (
    form.name.trim().length > 0 &&
    form.issuer_url.trim().length > 0 &&
    form.client_id.trim().length > 0
  )
}

export function applyOidcTemplate(
  form: OidcProviderFormValues,
  template: OidcTemplateId
): OidcProviderFormValues {
  const defaults =
    OIDC_TEMPLATE_DEFAULTS[template] ?? OIDC_TEMPLATE_DEFAULTS.generic
  return {
    ...form,
    template,
    scopes: defaults.scopes,
    group_claim: defaults.group_claim,
    role_claim: defaults.role_claim,
    default_role: defaults.default_role,
  }
}

export function problemMessage(error: unknown, fallback: string): string {
  if (error && typeof error === 'object' && 'detail' in error) {
    const detail = (error as { detail?: unknown }).detail
    if (typeof detail === 'string' && detail.length > 0) {
      return detail
    }
  }
  if (error instanceof Error && error.message) {
    return error.message
  }
  return fallback
}

export function getOidcRedirectUri(): string {
  return `${window.location.origin}/api/auth/oidc/callback`
}

export function isOidcFormValid(form: CreateOidcProviderRequest): boolean {
  return (
    form.name.trim().length > 0 &&
    form.issuer_url.trim().length > 0 &&
    form.client_id.trim().length > 0 &&
    form.client_secret.trim().length > 0
  )
}

export type OidcRequiredField =
  'name' | 'issuer_url' | 'client_id' | 'client_secret'

export type OidcFieldErrors = Partial<Record<OidcRequiredField, string>>

/** Required fields in the order they appear on the form. */
export const OIDC_REQUIRED_FIELDS: ReadonlyArray<{
  field: OidcRequiredField
  label: string
  inputId: string
}> = [
  { field: 'name', label: 'Name', inputId: 'oidc-name' },
  { field: 'issuer_url', label: 'Issuer URL', inputId: 'oidc-issuer' },
  { field: 'client_id', label: 'Client ID', inputId: 'oidc-client-id' },
  {
    field: 'client_secret',
    label: 'Client secret',
    inputId: 'oidc-client-secret',
  },
]

/** One message per empty required field, so none is reported only after another is fixed. */
export function oidcFormFieldErrors(
  form: CreateOidcProviderRequest
): OidcFieldErrors {
  const errors: OidcFieldErrors = {}
  for (const { field, label } of OIDC_REQUIRED_FIELDS) {
    if (form[field].trim().length === 0) {
      errors[field] = `${label} is required`
    }
  }
  return errors
}
