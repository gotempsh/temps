// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// A DNS provider's record scope ("delegated subdomain"): the domains Temps
// may touch through it, each with the names under it. The server checks the
// same rules (`RecordScope::parse` in temps-dns); this lets the form say
// what is wrong before submitting.

import { z } from 'zod'

/** The most domains one scope may list, as the server bounds it. */
export const MAX_RECORD_SCOPE_ENTRIES = 32

/** A domain like `apps.example.com`: two or more labels, no wildcard. */
const SCOPE_NAME =
  /^(?=.{1,253}$)([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/

export interface ParsedRecordScope {
  /** Lowercase, without a trailing dot, deduplicated, in typed order. */
  entries: string[]
  /** What was typed that is not a domain name, as typed. */
  invalid: string[]
}

/**
 * The domains typed into a scope field: separated by commas, spaces or new
 * lines; case and a trailing dot do not matter.
 */
export function parseRecordScope(text: string | undefined): ParsedRecordScope {
  const entries: string[] = []
  const invalid: string[] = []
  for (const raw of (text ?? '').split(/[\s,]+/)) {
    const entry = raw.trim().replace(/\.+$/, '').toLowerCase()
    if (!entry) continue
    if (!SCOPE_NAME.test(entry)) invalid.push(raw.trim())
    else if (!entries.includes(entry)) entries.push(entry)
  }
  return { entries, invalid }
}

/** What the field holds: the domains as typed, one line. */
export const recordScopeSchema = z
  .string()
  .optional()
  .superRefine((text, ctx) => {
    const { entries, invalid } = parseRecordScope(text)
    if (invalid.length > 0)
      ctx.addIssue({
        code: 'custom',
        message: `Not a domain like apps.example.com: ${invalid.join(', ')}.`,
      })
    else if (entries.length > MAX_RECORD_SCOPE_ENTRIES)
      ctx.addIssue({
        code: 'custom',
        message: `List at most ${MAX_RECORD_SCOPE_ENTRIES} domains; ${entries.length} were given.`,
      })
  })

/** The scope as the field shows it. */
export function formatRecordScope(entries: string[] | undefined): string {
  return (entries ?? []).join(', ')
}

/** What the scope lets Temps do, in one line. */
export function describeRecordScope(entries: string[] | undefined): string {
  const list = entries ?? []
  if (list.length === 0) return 'Every record in its managed zones'
  return `Only records under ${list.join(', ')}`
}

/** Whether two scopes admit the same names, whatever their order. */
export function sameRecordScope(
  left: string[] | undefined,
  right: string[] | undefined
): boolean {
  const a = [...new Set(left ?? [])].sort()
  const b = [...new Set(right ?? [])].sort()
  return a.length === b.length && a.every((entry, i) => entry === b[i])
}

/**
 * Why a provider of this type cannot be limited to a record scope, or
 * `undefined` when it can. The server refuses the same types
 * (`RecordScopeNeedsPerRecordWrites` in temps-dns).
 */
export function recordScopeUnsupportedReason(
  providerType: string | null | undefined
): string | undefined {
  switch (providerType?.toLowerCase()) {
    case 'namecheap':
      return 'Namecheap can only rewrite every record in a zone at once, so a change to one name would also rewrite the rest: it cannot be limited to part of a zone.'
    case 'manual':
      return 'Temps writes no records through a manual provider, so there is nothing to limit.'
    default:
      return undefined
  }
}
