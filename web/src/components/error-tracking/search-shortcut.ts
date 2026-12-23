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

/** What a shortcut lookup found: the record, nothing, or a failure. */
export type LookupOutcome<T> =
  | { kind: 'found'; value: T }
  | { kind: 'missing' }
  | { kind: 'failed'; status?: number }

/**
 * Read a generated-SDK result for a shortcut lookup. The SDK returns an
 * error instead of throwing, so a refusal (403) or a server failure (500)
 * must not read as "not found": only a 404, or a successful answer that
 * names nothing, is missing.
 */
export function lookupOutcome<D, T>(
  result: { data?: D; error?: unknown; response?: { status: number } },
  pick: (data: D) => T | null | undefined
): LookupOutcome<T> {
  const status = result.response?.status
  if (result.error !== undefined || result.data === undefined) {
    return status === 404 ? { kind: 'missing' } : { kind: 'failed', status }
  }
  const value = pick(result.data)
  return value == null ? { kind: 'missing' } : { kind: 'found', value }
}

/** Where a shortcut leads, or why it leads nowhere. */
export type ShortcutTarget =
  | { kind: 'found'; href: string }
  | { kind: 'missing'; message: string }
  | { kind: 'failed'; message: string }

/** The toast for a lookup the server refused or could not answer. */
export function lookupFailedMessage(status?: number): string {
  return status === 403
    ? 'You do not have access to look that ID up in this project.'
    : 'Could not look that ID up. Try again.'
}

/** The button that opens a typed shortcut, at most three words. */
export function shortcutLabel(shortcut: SearchShortcut): string {
  return shortcut.kind === 'short_id' ? `Open ${shortcut.value}` : 'Open event'
}

/** A group as people name it: its short ID, or `#12` when it is not known. */
export function shortIdName(
  id: number,
  groups: ReadonlyArray<{ id: number; short_id?: string | null }>
): string {
  return groups.find((group) => group.id === id)?.short_id ?? `#${id}`
}
