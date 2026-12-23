// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useCallback, useEffect, useMemo, useRef } from 'react'
import { useLocation, useNavigationType } from 'react-router'
import { useComposedSearchParams, useUrlBoundText } from '../url-state'
import { normalizeValue, parseFilters, sameValue, writeFilters } from './codec'
import { chipText, filterSummary } from './format'
import type {
  ActiveFilter,
  AnyFilterValue,
  FilterField,
  FilterOptionSource,
  FilterSchema,
  FilterValues,
  TextValue,
} from './types'

export type FilterStateOptions = {
  /** Cleared in the same navigation as any filter change. Default `['page']`. */
  resetParams?: readonly string[]
  /** Legacy parameters removed at the first write (`filters=open`). */
  dropParams?: readonly string[]
  /** Pause before typed values apply. Default 300. */
  debounceMs?: number
}

export type FilterPatch = Record<string, AnyFilterValue | undefined>

/** The active filters of `values`, in schema order, and how the bar shows each. */
export function describeFilters(
  schema: FilterSchema,
  values: Record<string, unknown>,
  optionSources?: Partial<Record<string, FilterOptionSource>>
): { active: ActiveFilter[]; summary: string } {
  const active: ActiveFilter[] = []
  for (const field of schema.fields) {
    const value = values[field.id] as AnyFilterValue | undefined
    if (value === undefined) continue
    const preset = schema.presets.some(
      (item) => item.field === field.id && sameValue(item.value, value)
    )
    const search =
      schema.search?.field === field.id &&
      (value as TextValue).op === schema.search.operator
    active.push({
      field,
      value,
      text: chipText(field, value, optionSources?.[field.id]?.options),
      shownBy: preset ? 'preset' : search ? 'search' : 'chip',
    })
  }
  return { active, summary: filterSummary(active.map(({ text }) => text)) }
}

/**
 * Filter state that lives in the URL, under the parameter names the schema
 * declares. Every change is one `replace` navigation that also clears
 * `resetParams`; parameters the schema does not own are never touched.
 */
export function useFilterState<Fields extends readonly FilterField[]>(
  schema: FilterSchema<Fields>,
  {
    resetParams = ['page'],
    dropParams = [],
    debounceMs = 300,
  }: FilterStateOptions = {}
) {
  const [params, update] = useComposedSearchParams()
  const values = useMemo(() => parseFilters(schema, params), [schema, params])
  const resets = resetParams.join('\u0000')
  const drops = dropParams.join('\u0000')

  const write = useCallback(
    (patch: FilterPatch | null) => {
      update((current) => {
        const before = parseFilters(schema, current) as Record<string, unknown>
        let next: Record<string, unknown> = {}
        if (patch) {
          next = { ...before }
          for (const [id, value] of Object.entries(patch)) {
            const field = schema.byId.get(id)
            if (!field) continue
            if (sameValue(before[id], normalizeValue(field, value))) continue
            // A dependent field (an environment under a service) stops
            // meaning anything once its parent changes.
            for (const dependent of field.resets ?? []) {
              if (!(dependent in patch)) delete next[dependent]
            }
          }
          for (const [id, value] of Object.entries(patch)) {
            if (schema.byId.has(id)) next[id] = value
          }
        }
        const written = writeFilters(
          schema,
          current,
          next as FilterValues<Fields>
        )
        for (const key of resets ? resets.split('\u0000') : [])
          written.delete(key)
        for (const key of drops ? drops.split('\u0000') : [])
          written.delete(key)
        return written
      })
    },
    [update, schema, resets, drops]
  )

  const set = useCallback(
    (id: Fields[number]['id'], value: AnyFilterValue | undefined) =>
      write({ [id]: value }),
    [write]
  )
  const setMany = useCallback((patch: FilterPatch) => write(patch), [write])

  // The search box: a local draft, written to its field after a pause.
  const search = schema.search
  const searchValue = search
    ? (values as Record<string, unknown>)[search.field]
    : undefined
  const urlSearch =
    search && (searchValue as TextValue | undefined)?.op === search.operator
      ? (searchValue as TextValue).value
      : ''
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const pending = useRef<string | null>(null)
  const commitSearchNow = useCallback(
    (text: string) => {
      clearTimeout(timer.current)
      pending.current = null
      if (!search) return
      write({
        [search.field]: text.trim()
          ? { op: search.operator, value: text }
          : undefined,
      })
    },
    [search, write]
  )
  // The timer calls the commit of the render it fires in, not the one it was
  // set in: the router's setter carries the parameters of its own render, so
  // an older one would undo a preset or time range chosen during the pause.
  const commitLatest = useRef(commitSearchNow)
  useEffect(() => {
    commitLatest.current = commitSearchNow
  })
  const commitSearch = useCallback(
    (text: string) => {
      clearTimeout(timer.current)
      pending.current = text
      timer.current = setTimeout(() => commitLatest.current(text), debounceMs)
    },
    [debounceMs]
  )
  useEffect(() => () => clearTimeout(timer.current), [])

  const [searchText, setSearchText, resetSearchText] = useUrlBoundText(
    urlSearch,
    commitSearch
  )

  // Back or Forward during the pause restores another state of the page; the
  // abandoned text must not be written over it, and the box shows the restored
  // text at once (two entries can share a search, so the URL may not change).
  const { key } = useLocation()
  const navigationType = useNavigationType()
  const restored = useRef(urlSearch)
  useEffect(() => {
    restored.current = urlSearch
  })
  useEffect(() => {
    if (navigationType !== 'POP') return
    const abandoned = pending.current !== null
    clearTimeout(timer.current)
    pending.current = null
    if (abandoned) resetSearchText(restored.current)
  }, [key, navigationType, resetSearchText])
  /** Clears every filter, preset and the search text; never the time range. */
  const clear = useCallback(() => {
    clearTimeout(timer.current)
    pending.current = null
    resetSearchText('')
    write(null)
  }, [write, resetSearchText])
  /** Applies typed search text now (Enter) instead of after the pause. */
  const flushSearch = useCallback(() => {
    if (pending.current !== null) commitSearchNow(pending.current)
  }, [commitSearchNow])

  const { active, summary } = useMemo(
    () => describeFilters(schema, values as Record<string, unknown>),
    [schema, values]
  )

  return {
    schema,
    values,
    active,
    activeCount: active.length,
    summary,
    /** The summary with option labels a page loads (a service's name, not its id). */
    summaryWith: (
      optionSources?: Partial<Record<string, FilterOptionSource>>
    ) =>
      describeFilters(schema, values as Record<string, unknown>, optionSources)
        .summary,
    set,
    setMany,
    clear,
    searchText,
    setSearchText,
    flushSearch,
    debounceMs,
  }
}

export type FilterState<
  Fields extends readonly FilterField[] = readonly FilterField[],
> = ReturnType<typeof useFilterState<Fields>>
