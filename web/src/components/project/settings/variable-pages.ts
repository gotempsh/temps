// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { clampPage } from '@temps-sdk/ds'

export const VARIABLES_PER_PAGE = 50

/** The page a `?page=` value asks for, held inside the pages there are. */
export function variablePage(value: string | null, total: number) {
  const totalPages = Math.max(1, Math.ceil(total / VARIABLES_PER_PAGE))
  return { page: clampPage(Number(value ?? 1), totalPages), totalPages }
}

/** One page of a list, given how many rows other lists put before it. */
export function rowsOnPage<T>(rows: T[], page: number, rowsBefore = 0): T[] {
  const start = (page - 1) * VARIABLES_PER_PAGE - rowsBefore
  return rows.slice(Math.max(0, start), Math.max(0, start + VARIABLES_PER_PAGE))
}

/**
 * The rows to keep mounted: those on the page, and those that were on it since
 * `scope` (the page and filters asked for) last changed. The list refreshes on
 * its own, and a variable added elsewhere can push a row to the next page while
 * it is being edited; that must not close the editor.
 */
export function useKeptRows(
  scope: string,
  idsOnPage: number[]
): ReadonlySet<number> {
  const [kept, setKept] = useState(() => ({ scope, ids: new Set(idsOnPage) }))
  const sameScope = kept.scope === scope
  if (sameScope && idsOnPage.every((id) => kept.ids.has(id))) return kept.ids
  const ids = new Set(sameScope ? [...kept.ids, ...idsOnPage] : idsOnPage)
  setKept({ scope, ids })
  return ids
}
