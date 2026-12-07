// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
} from 'react'

/** What an open editor has typed but not applied yet. */
export type PendingEdit = { flush: () => void; cancel: () => void }

/**
 * Where an editor registers its pending value, so the bar decides what happens
 * to it: applied when the editor is dismissed (closed, Back, Done), dropped
 * when its filter is removed or cleared. `null` unregisters.
 */
export const PendingEditContext = createContext<
  ((edit: PendingEdit | null) => void) | null
>(null)

/**
 * Typed values apply after a pause, or on Enter. `schedule` restarts the pause,
 * `flush` applies what is pending now and `cancel` drops it. Unmounting alone
 * never applies anything: the page may be going away (Back), and a write then
 * would land on the page the user is leaving. The bar flushes on dismissal.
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

  const register = useContext(PendingEditContext)
  useEffect(() => {
    const edit = { flush, cancel }
    register?.(edit)
    return () => {
      cancel()
      register?.(null)
    }
  }, [register, flush, cancel])

  return { schedule, flush, cancel }
}
