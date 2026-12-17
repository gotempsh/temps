// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

export const DEPLOYMENT_TOKEN_PERMISSIONS = [
  {
    value: '*',
    label: 'Full access',
    description: 'Allow every deployment-token capability.',
  },
  {
    value: 'analytics:read',
    label: 'Read analytics',
    description: 'Read service analytics data.',
  },
  {
    value: 'events:write',
    label: 'Write events',
    description: 'Send analytics events.',
  },
  {
    value: 'visitors:enrich',
    label: 'Enrich visitors',
    description: 'Add server-side visitor properties.',
  },
  {
    value: 'emails:send',
    label: 'Send email',
    description: 'Send email for this service.',
  },
  {
    value: 'errors:read',
    label: 'Read errors',
    description: 'Read error tracking data.',
  },
  {
    value: 'ai_gateway:execute',
    label: 'Use AI Gateway',
    description: 'Make requests through AI Gateway.',
  },
  {
    value: 'flags:read',
    label: 'Read feature flags',
    description: 'Evaluate service feature flags.',
  },
  {
    value: 'blob:read',
    label: 'Read blobs',
    description: 'Read Blob storage objects.',
  },
  {
    value: 'blob:write',
    label: 'Write blobs',
    description: 'Create and update Blob storage objects.',
  },
  {
    value: 'blob:delete',
    label: 'Delete blobs',
    description: 'Delete Blob storage objects.',
  },
  { value: 'kv:read', label: 'Read KV', description: 'Read KV entries.' },
  {
    value: 'kv:write',
    label: 'Write KV',
    description: 'Create and update KV entries.',
  },
  { value: 'kv:delete', label: 'Delete KV', description: 'Delete KV entries.' },
] as const

export function validateDeploymentTokenInput(
  name: string,
  expiresAt: string,
  permissions: string[]
) {
  if (!name.trim()) return 'Name is required.'
  if (expiresAt) {
    const expirationTime = new Date(expiresAt).getTime()
    if (!Number.isFinite(expirationTime) || expirationTime <= Date.now()) {
      return 'Expiration must be in the future.'
    }
  }
  if (permissions.length === 0) return 'Select at least one permission.'
  return null
}

export function deploymentTokenErrorMessage(error: unknown): string {
  if (typeof error === 'object' && error !== null) {
    const problem = error as { detail?: unknown; message?: unknown }
    if (typeof problem.detail === 'string' && problem.detail)
      return problem.detail
    if (typeof problem.message === 'string' && problem.message)
      return problem.message
  }
  return 'Failed to create deployment token.'
}

/** The fields of a token that say whether deploys inject it. */
export interface InjectedTokenState {
  auto_injected: boolean
  is_active: boolean
  expires_at?: string | null
}

/**
 * What the token list says under the token deploys inject as
 * `TEMPS_API_TOKEN`, or `null` for any other token. Deploys respect its
 * state: while it is inactive or expired they inject no token at all.
 */
export function injectedTokenNote(
  token: InjectedTokenState,
  now: number = Date.now()
): string | null {
  if (!token.auto_injected) return null
  const expired =
    token.expires_at != null && new Date(token.expires_at).getTime() <= now
  if (!token.is_active || expired) {
    return 'Deploys get no TEMPS_API_TOKEN while this is inactive'
  }
  return 'Injected into deploys as TEMPS_API_TOKEN'
}

/** What deleting a token does, for its confirmation dialog. */
export function deploymentTokenDeleteConsequences(
  token: Pick<InjectedTokenState, 'auto_injected'> | null
): string {
  const revoked =
    'The token is permanently revoked. Any deployed application still using it will lose API access immediately.'
  if (!token?.auto_injected) return revoked
  return `${revoked} The next deploy mints a new full-access TEMPS_API_TOKEN; deactivate the token instead to stop injecting one.`
}

/** The tooltip of a token's Activate / Deactivate button. */
export function activeToggleTitle(
  token: Pick<InjectedTokenState, 'auto_injected' | 'is_active'>
): string {
  if (token.is_active) {
    return token.auto_injected
      ? 'Stop the token working; later deploys get no TEMPS_API_TOKEN until it is activated again'
      : 'Stop the token working until it is activated again'
  }
  return token.auto_injected
    ? 'Let the token work again; later deploys inject it again'
    : 'Let the token work again'
}
