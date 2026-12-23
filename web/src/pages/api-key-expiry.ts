// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * API key expiry as the console's date inputs show it.
 *
 * The date input holds a UTC calendar date (`YYYY-MM-DD`); the server stores a
 * full timestamp. Keys created by `temps login` expire at a time of day, so a
 * date-only round trip would move their expiry to 00:00 UTC, up to 24 hours
 * earlier, every time the key is saved.
 */

import type { CredentialPolicy } from '@/api/client'
import { withinLifetime } from '@/lib/credential-policy'
import {
  API_KEY_EXPIRY_DAYS,
  API_KEY_EXPIRY_PRESETS,
  type ApiKeyExpiryPreset,
} from './api-key-link'

export const CUSTOM_DATE = 'custom'
/** The server's longest lifetime, when it is shorter than a preset. */
export const LONGEST_ALLOWED = 'longest'

/** What the "Expires in" select of a new key holds. */
export type ApiKeyExpiryChoice =
  ApiKeyExpiryPreset | typeof CUSTOM_DATE | typeof LONGEST_ALLOWED

type LifetimeLimit = Pick<CredentialPolicy, 'max_lifetime_days'> | undefined

/**
 * The presets a new key may take under the server's limit, and the limit in
 * days when it cuts a preset off: that is then a choice of its own, offered
 * whatever is selected.
 */
export function expiryChoices(policy: LifetimeLimit): {
  presets: ApiKeyExpiryPreset[]
  longestDays: number | null
} {
  const presets = API_KEY_EXPIRY_PRESETS.filter((preset) =>
    withinLifetime(policy, API_KEY_EXPIRY_DAYS[preset])
  )
  const max = policy?.max_lifetime_days
  return {
    presets,
    longestDays:
      max != null && presets.length < API_KEY_EXPIRY_PRESETS.length
        ? max
        : null,
  }
}

/**
 * The choice in effect. A preset over the limit (the form's default, or one
 * a link carries) stands for the longest lifetime allowed; without such a
 * limit, "longest" is the longest preset.
 */
export function effectiveExpiryChoice(
  choice: ApiKeyExpiryChoice,
  policy: LifetimeLimit
): ApiKeyExpiryChoice {
  if (choice === CUSTOM_DATE) return choice
  const { presets, longestDays } = expiryChoices(policy)
  const longestPreset =
    API_KEY_EXPIRY_PRESETS[API_KEY_EXPIRY_PRESETS.length - 1]
  if (choice === LONGEST_ALLOWED)
    return longestDays === null ? longestPreset : LONGEST_ALLOWED
  return presets.includes(choice) ? choice : LONGEST_ALLOWED
}

/**
 * The preset a copied link carries for a choice: none for a date, and the
 * longest preset for "longest allowed", which opens as the longest lifetime
 * the server allows then.
 */
export function linkExpiryPreset(
  choice: ApiKeyExpiryChoice
): ApiKeyExpiryPreset | null {
  if (choice === CUSTOM_DATE) return null
  if (choice === LONGEST_ALLOWED)
    return API_KEY_EXPIRY_PRESETS[API_KEY_EXPIRY_PRESETS.length - 1]
  return choice
}

/** The UTC calendar date of `date`, as a date input's value. */
function utcDate(date: Date): string {
  return date.toISOString().split('T')[0]
}

/** The date an expiry is shown as; empty for a key that never expires. */
export function expiryDateInput(expiresAt: string | null | undefined): string {
  return expiresAt ? utcDate(new Date(expiresAt)) : ''
}

/**
 * The earliest expiry date a user may pick: tomorrow (UTC). A key is refused
 * once `expires_at` has passed, and a date-only expiry means 00:00 UTC that
 * day, so today would create a key that is already expired.
 */
export function earliestExpiryDate(now: Date = new Date()): string {
  const tomorrow = new Date(now)
  tomorrow.setUTCDate(tomorrow.getUTCDate() + 1)
  return utcDate(tomorrow)
}

/** The timestamp to store for a date the user picked (00:00 UTC that day). */
export function expiryFromDateInput(date: string): string | null {
  return date ? new Date(date).toISOString() : null
}

/**
 * The expiry to send when saving an existing key. A date the user did not
 * change keeps the stored timestamp exactly, time of day included; only a
 * changed (or cleared) date replaces it.
 */
export function expiryForUpdate(
  date: string,
  storedExpiresAt: string | null | undefined
): string | null {
  if (date === expiryDateInput(storedExpiresAt)) return storedExpiresAt ?? null
  return expiryFromDateInput(date)
}
