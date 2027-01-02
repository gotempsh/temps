// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { rowStateTone, type TreeState } from '@/lib/entity-tree'
import { cn } from '@/lib/utils'
import { useText } from '@/i18n'
import { rowStateText } from './row-state-text'

type Tone = TreeState['tone']

const DOT: Record<Tone, string> = {
  ok: 'bg-emerald-500',
  warn: 'bg-amber-500',
  bad: 'bg-red-500',
  idle: 'border border-muted-foreground/60',
}

const TEXT: Record<Tone, string> = {
  ok: 'text-emerald-700 dark:text-emerald-400',
  warn: 'text-amber-700 dark:text-amber-400',
  bad: 'text-red-700 dark:text-red-400',
  idle: 'text-muted-foreground',
}

/**
 * A row's state as one dot, so a long list of names stays readable: green
 * working, amber in trouble, red down, hollow idle. A service visitors cannot
 * get to takes the worse of "answers" and "reachable": "Up · not reachable"
 * is red, "Up · 1 of 2 reachable" amber. The words stay: on hover (the
 * title), for screen readers, and written beside the dot while the row has
 * keyboard focus, since a focused link never shows a title.
 *
 * A row that is not about health ("This computer only" on a Domains row) is
 * `said` and keeps its words.
 */
export function RowState({ state }: { state: TreeState | undefined }) {
  const t = useText('shell')
  if (!state) return null
  const label = rowStateText(t, state)
  if (state.said)
    return (
      <span className="ml-auto shrink-0 text-xs text-muted-foreground">
        {label}
      </span>
    )
  const tone = rowStateTone(state)
  return (
    <span
      title={label}
      data-tone={tone}
      className="ml-auto flex shrink-0 items-center gap-1.5"
    >
      <span
        className={cn(
          'sr-only text-xs font-medium in-focus-visible:not-sr-only',
          TEXT[tone]
        )}
      >
        {label}
      </span>
      <span
        aria-hidden="true"
        data-dot
        className={cn('size-2 shrink-0 rounded-full', DOT[tone])}
      />
    </span>
  )
}
