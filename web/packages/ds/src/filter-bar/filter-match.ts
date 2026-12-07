// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  FilterField,
  FilterOption,
  FilterOptionSource,
  FilterSchema,
} from './types'

/** At most this many finished filters ("Method: POST") under the fields. */
export const MAX_SHORTCUTS = 8

function matches(query: string, words: readonly (string | undefined)[]) {
  return words.some((word) => word?.toLowerCase().includes(query))
}

/** Fields whose label or keywords contain the query, in schema order. */
export function matchFields(
  schema: FilterSchema,
  query: string
): FilterField[] {
  const q = query.trim().toLowerCase()
  if (!q) return [...schema.fields]
  return schema.fields.filter((field) =>
    matches(q, [field.label, ...(field.keywords ?? [])])
  )
}

export type ValueShortcut = { field: FilterField; option: FilterOption }

/**
 * Options of enum fields with a static list matching the query, offered as
 * finished filters. Two characters at least, so a single letter does not
 * flood the list. When the page narrows a field's list (`sources`, the agents
 * of the chosen provider), the shortcuts offer what the field's editor
 * offers, never a value the other filters rule out.
 */
export function matchShortcuts(
  schema: FilterSchema,
  query: string,
  disabled: Partial<Record<string, string>> = {},
  sources: Partial<Record<string, FilterOptionSource>> = {}
): ValueShortcut[] {
  const q = query.trim().toLowerCase()
  if (q.length < 2) return []
  const found: ValueShortcut[] = []
  for (const field of schema.fields) {
    if (field.kind !== 'enum' || !field.options || disabled[field.id]) continue
    for (const option of sources[field.id]?.options ?? field.options) {
      if (
        matches(q, [option.label, option.value, ...(option.keywords ?? [])])
      ) {
        found.push({ field, option })
        if (found.length >= MAX_SHORTCUTS) return found
      }
    }
  }
  return found
}
