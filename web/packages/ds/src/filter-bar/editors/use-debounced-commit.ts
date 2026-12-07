// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useCallback, useEffect, useRef } from 'react'

/**
 * Typed values apply after a pause, on Enter and when the editor closes.
 * `schedule` restarts the pause; `flush` applies what is pending now. Anything
 * still pending when the editor unmounts (the popover closed) is applied.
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
  useEffect(() => flush, [flush])
  return { schedule, flush, cancel }
}
