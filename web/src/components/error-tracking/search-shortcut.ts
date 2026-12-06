// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * What a search box entry jumps to when the user presses Enter.
 *
 * A 32-hex string (with or without dashes) is the event ID an SDK returned,
 * which users paste from their own logs; a `SLUG-12` string is a group's
 * short ID. Anything else stays a plain text search.
 */
export type SearchShortcut =
  { kind: 'event'; eventId: string } | { kind: 'short_id'; value: string }

const SHORT_ID = /^[A-Za-z0-9][A-Za-z0-9_-]*-(\d+)$/
const HEX32 = /^[0-9a-f]{32}$/

export function parseSearchShortcut(input: string): SearchShortcut | null {
  const trimmed = input.trim()
  if (!trimmed) return null
  const hex = trimmed.replace(/-/g, '').toLowerCase()
  if (HEX32.test(hex)) return { kind: 'event', eventId: hex }
  if (SHORT_ID.test(trimmed) && !/\s/.test(trimmed)) {
    return { kind: 'short_id', value: trimmed.toUpperCase() }
  }
  return null
}

/**
 * The group a short ID search resolves to: only an exact match counts, so
 * `SHOP-1` never opens `SHOP-12`.
 */
export function matchShortId<
  T extends { id: number; short_id?: string | null },
>(groups: readonly T[], shortId: string): T | null {
  const wanted = shortId.toUpperCase()
  return groups.find((g) => g.short_id?.toUpperCase() === wanted) ?? null
}
