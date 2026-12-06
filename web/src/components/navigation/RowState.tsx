// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { TreeState } from '@/lib/entity-tree'
import { cn } from '@/lib/utils'

const TEXT = {
  ok: 'text-emerald-700 dark:text-emerald-400',
  idle: 'text-muted-foreground',
  warn: 'text-amber-700 dark:text-amber-400',
  bad: 'text-red-700 dark:text-red-400',
} as const

/**
 * A row's state. Working and idle are a quiet dot, filled or hollow, so the
 * name keeps the row; trouble is said in a word, read and not guessed from
 * a colour.
 *
 * A service visitors cannot get to says two things, each in its own colour:
 * whether it answers, then whether it can be reached ("Up · not reachable").
 */
export function RowState({ state }: { state: TreeState | undefined }) {
  if (!state) return null
  if (state.reach)
    return (
      <span className="ml-auto shrink-0 text-xs font-medium">
        <span className={TEXT[state.tone]}>{state.label}</span>
        <span className="text-muted-foreground"> · </span>
        <span className={TEXT[state.reach.tone]}>{state.reach.label}</span>
      </span>
    )
  if ((state.tone === 'ok' || state.tone === 'idle') && !state.said)
    return (
      <span
        title={state.label}
        className={cn(
          'ml-auto size-1.5 shrink-0 rounded-full',
          state.tone === 'ok'
            ? 'bg-emerald-500'
            : 'border border-muted-foreground/60'
        )}
      >
        <span className="sr-only">{state.label}</span>
      </span>
    )
  return (
    <span
      className={cn(
        'ml-auto shrink-0 text-xs',
        state.tone === 'idle' || state.tone === 'ok' ? '' : 'font-medium',
        TEXT[state.tone]
      )}
    >
      {state.label}
    </span>
  )
}
