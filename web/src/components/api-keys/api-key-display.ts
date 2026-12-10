// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ApiKeyResponse } from '@/api/client'
import type { StatusTone } from '@temps-sdk/ds'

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

/** `admin` → "Admin", `platform_admin` → "Platform admin", `custom` → "Custom". */
export function apiKeyRoleLabel(roleType: string): string {
  const words = roleType.replace(/_/g, ' ').trim()
  if (words === '') return roleType
  return words.charAt(0).toUpperCase() + words.slice(1)
}

export function permissionCountLabel(count: number): string {
  return `${count} ${count === 1 ? 'permission' : 'permissions'}`
}
