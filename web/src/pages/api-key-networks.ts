// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The source networks an API key may be used from, as the console's text
 * field holds them: one IP address or CIDR per line (commas and spaces also
 * separate). The server validates and stores the canonical form; the check
 * here only catches a typo before the request is sent.
 */

import { z } from 'zod'

/** The server refuses a longer list. */
export const MAX_ALLOWED_NETWORKS = 32

const IPV4 = /^(25[0-5]|2[0-4]\d|1?\d?\d)(\.(25[0-5]|2[0-4]\d|1?\d?\d)){3}$/

function isIpv6(address: string): boolean {
  if (!/^[0-9a-fA-F:.]+$/.test(address) || !address.includes(':')) return false
  if (address.includes(':::')) return false
  const halves = address.split('::')
  if (halves.length > 2) return false
  const groups = halves.flatMap((half) => (half === '' ? [] : half.split(':')))
  // An embedded IPv4 tail (`::ffff:192.0.2.1`) stands for two groups.
  const last = groups[groups.length - 1]
  const tail = last !== undefined && last.includes('.')
  if (tail && !IPV4.test(last)) return false
  const hex = tail ? groups.slice(0, -1) : groups
  if (!hex.every((group) => /^[0-9a-fA-F]{1,4}$/.test(group))) return false
  const count = hex.length + (tail ? 2 : 0)
  return halves.length === 2 ? count < 8 : count === 8
}

/** Whether `entry` is an IPv4/IPv6 address or CIDR. */
export function isNetwork(entry: string): boolean {
  const slash = entry.indexOf('/')
  const address = slash === -1 ? entry : entry.slice(0, slash)
  const v4 = IPV4.test(address)
  if (!v4 && !isIpv6(address)) return false
  if (slash === -1) return true
  const prefix = entry.slice(slash + 1)
  if (!/^\d{1,3}$/.test(prefix)) return false
  return Number(prefix) <= (v4 ? 32 : 128)
}

export interface ParsedNetworks {
  /** Every distinct entry, in the order typed. */
  entries: string[]
  /** Entries that are not an address or CIDR. */
  invalid: string[]
  /** Why the list cannot be sent, if it cannot. */
  error: string | null
}

/** Splits the field's text into entries and says what is wrong with them. */
export function parseAllowedNetworks(text: string): ParsedNetworks {
  const entries = [
    ...new Set(
      text
        .split(/[\s,]+/)
        .map((entry) => entry.trim())
        .filter((entry) => entry !== '')
    ),
  ]
  const invalid = entries.filter((entry) => !isNetwork(entry))
  const error =
    invalid.length > 0
      ? `Not an IP address or CIDR: ${invalid.slice(0, 3).join(', ')}${
          invalid.length > 3 ? ` and ${invalid.length - 3} more` : ''
        }`
      : entries.length > MAX_ALLOWED_NETWORKS
        ? `A key lists at most ${MAX_ALLOWED_NETWORKS} networks`
        : null
  return { entries, invalid, error }
}

/** The text field in a form schema: fails with what is wrong with the list. */
export const allowedNetworksField = z.string().superRefine((text, context) => {
  const { error } = parseAllowedNetworks(text)
  if (error !== null) context.addIssue({ code: 'custom', message: error })
})

/** The field's text for a stored list. */
export function networksText(allowed: readonly string[] | null | undefined) {
  return (allowed ?? []).join('\n')
}

/**
 * What to send when saving an existing key: nothing when the list was not
 * changed (the server keeps the stored one), otherwise the new list. An
 * empty list removes the restriction.
 */
export function networksForUpdate(
  text: string,
  stored: readonly string[] | null | undefined
): string[] | undefined {
  const { entries } = parseAllowedNetworks(text)
  const before = stored ?? []
  const same =
    entries.length === before.length &&
    entries.every((entry, index) => entry === before[index])
  return same ? undefined : entries
}

/** How a key's allowed networks read on its detail page. */
export function networksSummary(
  allowed: readonly string[] | null | undefined
): string {
  return allowed && allowed.length > 0 ? allowed.join(', ') : 'Any address'
}
