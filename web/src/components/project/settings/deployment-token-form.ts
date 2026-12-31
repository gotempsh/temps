// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CredentialLimits, DeploymentTokenResponse } from '@/api/client'
import {
  dayCount,
  expiryRequired,
  unusedNote,
  withinLifetime,
} from '@/lib/credential-limits'

/**
 * The note under the status of a token the server marks unused: somebody
 * made it, it works, and nobody used it for the warning period. `null` for
 * every other token.
 */
export function unusedTokenNote(
  token: Pick<DeploymentTokenResponse, 'unused'>,
  unusedWarningDays?: number | null
): string | null {
  return token.unused ? unusedNote(unusedWarningDays) : null
}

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
    value: 'source_maps:write',
    label: 'Upload source maps',
    description: 'Upload source maps, as a build or sentry-cli does.',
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
  permissions: string[],
  limits?: CredentialLimits
) {
  if (!name.trim()) return 'Name is required.'
  if (!expiresAt && expiryRequired(limits)) return 'Expiration is required.'
  if (expiresAt) {
    const expirationTime = new Date(expiresAt).getTime()
    if (!Number.isFinite(expirationTime) || expirationTime <= Date.now()) {
      return 'Expiration must be in the future.'
    }
    const days = (expirationTime - Date.now()) / (24 * 60 * 60 * 1000)
    if (limits?.max_lifetime_days != null && !withinLifetime(limits, days)) {
      return `Expiration must be within ${dayCount(limits.max_lifetime_days)}.`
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
  /**
   * `telemetry` for the send-only token of an environment's exporter, and
   * `telemetry_replaced` for one that another took the place of.
   * `api_replaced` for such an earlier `TEMPS_API_TOKEN`.
   */
  managed_purpose?: string | null
  auto_injected: boolean
  is_active: boolean
  environment_id?: number | null
  expires_at?: string | null
  unreadable?: boolean
}

/** Whether the token's expiry has passed (a revoked token's has). */
export function deploymentTokenExpired(
  token: Pick<InjectedTokenState, 'expires_at'>,
  now: number = Date.now()
): boolean {
  return token.expires_at != null && new Date(token.expires_at).getTime() <= now
}

/** The status badge of a token: an expired one says so whatever `is_active` says. */
export function deploymentTokenStatus(
  token: Pick<InjectedTokenState, 'is_active' | 'expires_at'>,
  now: number = Date.now()
): {
  label: 'Active' | 'Inactive' | 'Expired'
  variant: 'default' | 'secondary'
} {
  if (deploymentTokenExpired(token, now)) {
    return { label: 'Expired', variant: 'secondary' }
  }
  return token.is_active
    ? { label: 'Active', variant: 'default' }
    : { label: 'Inactive', variant: 'secondary' }
}

/**
 * What the token list says under the tokens Temps manages, or `null` for any
 * other token: the one deploys inject as `TEMPS_API_TOKEN`, and the one that
 * only carries telemetry. Deploys respect its
 * state: while it is inactive or expired Temps injects no token (a
 * `TEMPS_API_TOKEN` the project set itself is left in place).
 */
export function injectedTokenNote(
  token: InjectedTokenState,
  now: number = Date.now()
): string | null {
  if (token.managed_purpose === 'api_replaced') {
    return 'Replaced: only deployments from before that still use it as TEMPS_API_TOKEN'
  }
  if (token.managed_purpose === 'telemetry_replaced') {
    return 'Replaced: only deployments from before that still send telemetry with it'
  }
  if (token.managed_purpose === 'telemetry') {
    return token.is_active && !deploymentTokenExpired(token, now)
      ? 'Sends the environment’s telemetry, and nothing else'
      : 'The environment’s telemetry is not accepted while this is inactive'
  }
  if (!token.auto_injected) return null
  if (deploymentTokenExpired(token, now)) {
    return 'Expired: Temps injects no TEMPS_API_TOKEN into deploys'
  }
  if (!token.is_active) {
    return 'Temps injects no TEMPS_API_TOKEN into deploys while this is inactive'
  }
  if (token.unreadable) {
    return 'Stored with another encryption key: deploys get no TEMPS_API_TOKEN until one of them replaces it'
  }
  return 'Injected into deploys as TEMPS_API_TOKEN'
}

/**
 * What deploys of `token`'s scope fall back to once it is deleted: the
 * project-wide injected token for an environment's token, when there is one
 * (`true`); otherwise a newly minted one (`false`). `null` when `tokens` is
 * only part of the project's list and holds no project-wide injected token,
 * which may then be among the rest.
 */
function hasProjectWideFallback(
  token: InjectedTokenState,
  tokens: readonly InjectedTokenState[],
  listComplete: boolean
): boolean | null {
  if (token.environment_id == null) return false
  if (
    tokens.some((other) => other.auto_injected && other.environment_id == null)
  ) {
    return true
  }
  return listComplete ? false : null
}

/** What deleting a token does, for its confirmation dialog. */
export function deploymentTokenDeleteConsequences(
  token: InjectedTokenState | null,
  tokens: readonly InjectedTokenState[] = [],
  listComplete = true
): string {
  const revoked =
    'The token is permanently revoked. Any deployed application still using it will lose API access immediately.'
  if (token?.managed_purpose && token.managed_purpose !== 'api_replaced') {
    const silent =
      'The token is permanently revoked. Running deployments that send telemetry with it are no longer heard until they are deployed again.'
    return token.managed_purpose === 'telemetry'
      ? `${silent} The next deploy of its environment makes a new one; deactivate the token instead to stop accepting the environment’s telemetry.`
      : silent
  }
  if (!token?.auto_injected) return revoked
  const fallback = hasProjectWideFallback(token, tokens, listComplete)
  const next =
    fallback === null
      ? 'Later deploys of its environment use the project-wide injected token if the project has one, and otherwise mint a new TEMPS_API_TOKEN with the access the project allows, or none if it allows no access'
      : fallback
        ? 'Later deploys of its environment use the project-wide injected token instead'
        : 'The next deploy mints a new TEMPS_API_TOKEN with the access the project allows, or none if it allows no access'
  return `${revoked} ${next}; deactivate the token instead to stop injecting one.`
}

/** The tooltip of the note under a token Temps manages in the token list. */
export function injectedTokenTitle(
  token: InjectedTokenState,
  tokens: readonly InjectedTokenState[] = [],
  listComplete = true,
  now: number = Date.now()
): string {
  if (token.managed_purpose === 'api_replaced') {
    return 'Deploys inject a newer token. This one can do what the project allows its apps; delete it once everything was deployed again.'
  }
  if (token.managed_purpose) {
    return 'It is in OTEL_EXPORTER_OTLP_HEADERS of the environment’s deployments and can only send telemetry, whatever the project allows its apps.'
  }
  // The token may have expired since the list was read.
  if (
    token.unreadable &&
    token.is_active &&
    !deploymentTokenExpired(token, now)
  ) {
    return 'The token still works for running deployments. Once the encryption key of this installation is settled, the next deploy that would inject it replaces it. Until then such deploys get no TEMPS_API_TOKEN from Temps.'
  }
  const fallback = hasProjectWideFallback(token, tokens, listComplete)
  const afterDelete =
    fallback === null
      ? 'once deleted, deploys of its environment use the project-wide injected token if the project has one, or else a new one is minted with the access the project allows, or none if it allows no access'
      : fallback
        ? 'once deleted, deploys of its environment use the project-wide injected token'
        : 'delete it to have a new one, with the access the project allows, minted on the next deploy. If it allows no access, none is minted'
  return `Temps injects this token into the project's deployments as TEMPS_API_TOKEN. Narrowed permissions are kept. Deactivate it to stop injecting a token; ${afterDelete}.`
}

/**
 * Whether the Activate / Deactivate button applies. An expired token stays
 * unusable whatever `is_active` says, so activating it is not offered.
 */
export function canToggleActive(
  token: Pick<InjectedTokenState, 'is_active' | 'expires_at'>,
  now: number = Date.now()
): boolean {
  return token.is_active || !deploymentTokenExpired(token, now)
}

/**
 * What to say after a token was activated or deactivated. `shownAsInjected`
 * says whether the page still showed it as the token deploys inject: a deploy
 * may have replaced it since, and later deploys then inject the new one, which
 * this change did not touch.
 */
export function activeChangeNotice(
  token: Pick<InjectedTokenState, 'auto_injected' | 'is_active'>,
  shownAsInjected: boolean
): { level: 'success' | 'warning'; message: string } {
  const message = token.is_active
    ? 'Deployment token activated'
    : 'Deployment token deactivated'
  return shownAsInjected && !token.auto_injected
    ? {
        level: 'warning',
        message: `${message}. A deploy had already replaced it: later deploys inject the new token, which this did not change.`,
      }
    : { level: 'success', message }
}

/** The tooltip of a token's Activate / Deactivate button. */
export function activeToggleTitle(
  token: Pick<InjectedTokenState, 'auto_injected' | 'is_active' | 'expires_at'>,
  now: number = Date.now()
): string {
  if (token.is_active) {
    return token.auto_injected
      ? 'Stop the token working; Temps injects no TEMPS_API_TOKEN into later deploys until it is activated again'
      : 'Stop the token working until it is activated again'
  }
  if (deploymentTokenExpired(token, now)) {
    return 'The token has expired; activating it would not make it work again'
  }
  return token.auto_injected
    ? 'Let the token work again; later deploys inject it again'
    : 'Let the token work again'
}
