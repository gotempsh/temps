// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ApiKeyResponse, ReportedCredential } from '@/api/client'
import { format } from 'date-fns'
import type { StatusTone } from '@temps-sdk/ds'
import { dayCount } from '@/lib/credential-policy'

/**
 * The badge for a key's status. The server computes `status` with the rule
 * validation uses, so a key past its expiry reads "Expired" even while it is
 * still enabled; the console never derives it from `is_active` itself.
 */
export function apiKeyStatusDisplay(key: Pick<ApiKeyResponse, 'status'>): {
  tone: StatusTone
  label: string
} {
  switch (key.status) {
    case 'active':
      return { tone: 'ok', label: 'Active' }
    case 'expired':
      return { tone: 'error', label: 'Expired' }
    case 'inactive':
      return { tone: 'idle', label: 'Inactive' }
    default:
      // A server older than the console (during a rollback) sends no
      // status. Say so rather than guess from `is_active`, and keep the page
      // usable.
      return { tone: 'idle', label: 'Unknown' }
  }
}

/** The longest delay `setTimeout` accepts (about 24.8 days). */
const MAX_TIMER_MS = 2 ** 31 - 1

/**
 * Milliseconds until the key's expiry, for refetching its status when it
 * passes, or null when the status cannot change by time alone (no expiry,
 * already expired, or further away than a timer can wait).
 */
export function msUntilApiKeyExpiry(
  key: Pick<ApiKeyResponse, 'status' | 'expires_at'>,
  now: number
): number | null {
  if (key.status === 'expired' || !key.expires_at) return null
  const expiresAt = Date.parse(key.expires_at)
  if (Number.isNaN(expiresAt)) return null
  const remaining = Math.max(0, expiresAt - now)
  return remaining > MAX_TIMER_MS ? null : remaining
}

/** How a key's expiry date is emphasised, from the server's flags. */
export type ApiKeyExpiryTone = 'expired' | 'expiring-soon' | 'normal'

export function apiKeyExpiryTone(
  key: Pick<ApiKeyResponse, 'status' | 'expiring_soon'>
): ApiKeyExpiryTone {
  if (key.status === 'expired') return 'expired'
  if (key.expiring_soon) return 'expiring-soon'
  return 'normal'
}

export const API_KEY_EXPIRY_TONE_CLASS: Record<ApiKeyExpiryTone, string> = {
  expired: 'text-destructive',
  'expiring-soon': 'text-warning-strong',
  normal: '',
}

/** The role of an agent key (`tkv_`), scoped to one vault access bundle. */
export const AGENT_KEY_ROLE = 'vault_launcher'

/**
 * `admin` → "Admin", `platform_admin` → "Platform admin", `custom` → "Custom";
 * an agent key reads "Agent vault access".
 */
export function apiKeyRoleLabel(roleType: string): string {
  if (roleType === AGENT_KEY_ROLE) return 'Agent vault access'
  const words = roleType.replace(/_/g, ' ').trim()
  if (words === '') return roleType
  return words.charAt(0).toUpperCase() + words.slice(1)
}

/**
 * Whether the console offers to activate a key. A revoked agent key cannot
 * be reactivated (the server refuses it, and revoking ended its sessions);
 * the admin issues a new one instead.
 */
export function apiKeyCanActivate(
  key: Pick<ApiKeyResponse, 'is_active' | 'role_type'>
): boolean {
  return !key.is_active && key.role_type !== AGENT_KEY_ROLE
}

/**
 * Whether the console offers to deactivate a key. Deactivating an agent key
 * revokes it for good (its sessions end and it cannot be reactivated), so it
 * is revoked from its vault's "Agent keys" tab, with a confirmation, instead.
 */
export function apiKeyCanDeactivate(
  key: Pick<ApiKeyResponse, 'is_active' | 'role_type'>
): boolean {
  return key.is_active && key.role_type !== AGENT_KEY_ROLE
}

export function permissionCountLabel(count: number): string {
  return `${count} ${count === 1 ? 'permission' : 'permissions'}`
}

/** What the server's credential policy points out about a working key. */
export function apiKeyNotes(
  key: Pick<ApiKeyResponse, 'outside_policy' | 'unused' | 'expires_at'>,
  unusedWarningDays?: number | null
): string[] {
  const notes: string[] = []
  if (key.outside_policy)
    notes.push(
      key.expires_at ? 'Lives longer than allowed now' : 'Never expires'
    )
  if (key.unused)
    notes.push(
      unusedWarningDays
        ? `Not used for ${dayCount(unusedWarningDays)}`
        : 'Not used for a long time'
    )
  return notes
}

/** A date of a reported credential, or "Never" for none. */
export function reportDay(value: string | null | undefined): string {
  return value ? format(new Date(value), 'MMM d, yyyy') : 'Never'
}

/**
 * Both dates of a reported credential in one line: what the report's two
 * date columns say, for under the name where a narrow table hides them.
 */
export function reportDates(
  row: Pick<ReportedCredential, 'last_used_at' | 'expires_at'>
): string {
  const lastUsed = row.last_used_at
    ? `Last used ${reportDay(row.last_used_at)}`
    : 'Never used'
  const expires = row.expires_at
    ? `expires ${reportDay(row.expires_at)}`
    : 'never expires'
  return `${lastUsed} · ${expires}`
}
