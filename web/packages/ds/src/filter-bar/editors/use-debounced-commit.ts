// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
} from 'react'

/** What an open editor has typed but not applied yet. */
export type PendingEdit = { flush: () => void; cancel: () => void }

/**
 * The bar's hold on its open editor's pending value, so the bar decides what
 * happens to it: applied when the editor is dismissed (closed, Back, Done),
 * dropped when its filter is removed or cleared.
 */
export type PendingEditSlot = {
  /** The editor that mounted last holds the slot. */
  claim: (edit: PendingEdit) => void
  /**
   * Gives the slot up only while `edit` still holds it: an editor leaving
   * after another took over (the add menu closing as a chip opens) must not
   * clear the newer one.
   */
  release: (edit: PendingEdit) => void
  /** Applies the held value now. */
  flush: () => void
  /** Drops the held value. */
  cancel: () => void
  /**
   * Whether the bar is still mounted. An editor that unmounts under a live bar
   * (the layout switching at the phone breakpoint) applies its value; one
   * that unmounts with the bar (the page going away on Back) drops it.
   */
  barMounted: () => boolean
}

export const PendingEditContext = createContext<PendingEditSlot | null>(null)

/** The slot a `FilterBar` hands its editors. */
export function usePendingEditSlot(): PendingEditSlot {
  const held = useRef<PendingEdit | null>(null)
  const mounted = useRef(false)
  // A layout effect: its cleanup runs before any editor's passive cleanup in
  // the same commit, so an editor unmounting with the bar sees it gone.
  useLayoutEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])
  return useMemo(
    () => ({
      claim: (edit) => {
        held.current = edit
      },
      release: (edit) => {
        if (held.current === edit) held.current = null
      },
      flush: () => held.current?.flush(),
      cancel: () => held.current?.cancel(),
      barMounted: () => mounted.current,
    }),
    []
  )
}

/**
 * Typed values apply after a pause, or on Enter. `schedule` restarts the pause,
 * `flush` applies what is pending now and `cancel` drops it. An editor that
 * unmounts applies what is pending only while its bar stays mounted; with no
 * bar, or a bar that is going away with the page (Back), a write would land
 * on the page the user is leaving, so it is dropped.
 */
export function useDebouncedCommit<T>(
  apply: (value: T) => void,
  delay: number
) {
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const pending = useRef<{ value: T } | null>(null)
  const applyRef = useRef(apply)
  useEffect(() => {
    applyRef.current = apply
  })
  const flush = useCallback(() => {
    clearTimeout(timer.current)
    const next = pending.current
    pending.current = null
    if (next) applyRef.current(next.value)
  }, [])
  const schedule = useCallback(
    (value: T) => {
      clearTimeout(timer.current)
      pending.current = { value }
      timer.current = setTimeout(flush, delay)
    },
    [delay, flush]
  )
  const cancel = useCallback(() => {
    clearTimeout(timer.current)
    pending.current = null
  }, [])

  const slot = useContext(PendingEditContext)
  useEffect(() => {
    const edit = { flush, cancel }
    slot?.claim(edit)
    return () => {
      if (slot?.barMounted()) flush()
      else cancel()
      slot?.release(edit)
    }
  }, [slot, flush, cancel])

  return { schedule, flush, cancel }
}
