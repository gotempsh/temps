// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ChangeKind } from '@/api/client/types.gen'

const KINDS: ChangeKind[] = ['deployment', 'flag_change', 'alarm', 'instant']

/** The change a saved impact insight compares around, from its URL. */
export function impactParams(state: {
  change_kind?: string
  change_id?: string
  at?: string
  window_hours?: string
  goal_id?: string
  metrics?: string
}): {
  change_kind: ChangeKind
  change_id?: number
  at?: string
  window_hours?: number
  goal_id?: number
  metrics?: string
} | null {
  const kind = KINDS.find((k) => k === state.change_kind)
  if (!kind) return null
  const id = Number(state.change_id)
  const hours = Number(state.window_hours)
  const goal = Number(state.goal_id)
  const change_id = Number.isSafeInteger(id) && id > 0 ? id : undefined
  if (kind === 'instant' ? !state.at : change_id === undefined) return null
  return {
    change_kind: kind,
    change_id,
    at: kind === 'instant' ? state.at : undefined,
    window_hours:
      Number.isSafeInteger(hours) && hours >= 1 && hours <= 168
        ? hours
        : undefined,
    goal_id: Number.isSafeInteger(goal) && goal > 0 ? goal : undefined,
    metrics: state.metrics || undefined,
  }
}
