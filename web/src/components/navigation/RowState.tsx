// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { rowStateLabel, rowStateTone, type TreeState } from '@/lib/entity-tree'
import { cn } from '@/lib/utils'

type Tone = TreeState['tone']

const DOT: Record<Tone, string> = {
  ok: 'bg-emerald-500',
  warn: 'bg-amber-500',
  bad: 'bg-red-500',
  idle: 'border border-muted-foreground/60',
}

/**
 * A row's state as one dot, so a long list of names stays readable: green
 * working, amber in trouble, red down, hollow idle. A service visitors cannot
 * get to takes the worse of "answers" and "reachable": "Up · not reachable"
 * is red, "Up · 1 of 2 reachable" amber. The words stay on hover and for
 * screen readers.
 *
 * A row that is not about health ("This computer only" on a Domains row) is
 * `said` and keeps its words.
 */
export function RowState({ state }: { state: TreeState | undefined }) {
  if (!state) return null
  if (state.said)
    return (
      <span className="ml-auto shrink-0 text-xs text-muted-foreground">
        {state.label}
      </span>
    )
  const label = rowStateLabel(state)
  const tone = rowStateTone(state)
  return (
    <span
      title={label}
      data-tone={tone}
      className={cn('ml-auto size-2 shrink-0 rounded-full', DOT[tone])}
    >
      <span className="sr-only">{label}</span>
    </span>
  )
}
