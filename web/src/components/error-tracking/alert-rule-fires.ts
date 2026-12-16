// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AlertRuleResponse } from '@/api/client'

export const TRIGGER_TYPES = [
  { value: 'new_issue', label: 'New issue' },
  { value: 'regression', label: 'Regression' },
  { value: 'frequency', label: 'Frequency' },
  { value: 'new_user', label: 'New user affected' },
  { value: 'user_count', label: 'User count' },
  { value: 'status_change', label: 'Status change' },
] as const

export function triggerTypeLabel(type: string): string {
  return TRIGGER_TYPES.find((t) => t.value === type)?.label ?? type
}

/** One sentence saying when the rule fires. */
export function triggerSummary(
  rule: Pick<AlertRuleResponse, 'trigger_type' | 'trigger_config'>
): string {
  const config = (rule.trigger_config ?? {}) as Record<string, unknown>
  switch (rule.trigger_type) {
    case 'new_issue':
      return 'Fires when a new issue is seen.'
    case 'regression':
      return 'Fires when a resolved issue comes back.'
    case 'frequency':
      return `Fires when an issue gets ${String(config.count ?? '?')} events in ${String(config.window_minutes ?? '?')} min.`
    case 'new_user':
      return 'Fires when an issue reaches a user it had not affected.'
    case 'user_count': {
      const count = config.count ?? config.threshold ?? '?'
      return `Fires when an issue has affected ${String(count)} users.`
    }
    case 'status_change':
      return "Fires when an issue's status changes."
    default:
      return `Fires on ${rule.trigger_type}.`
  }
}

/** How long fires are kept, for the empty state; `null` when kept for good. */
export function retentionLine(days: number | null | undefined): string | null {
  return days ? `Fires are kept for ${days} days.` : null
}

/** "12 in 24 h" next to the last fire, or nothing when none in that window. */
export function recentFiresLabel(fires24h: number): string | null {
  return fires24h > 0 ? `${fires24h.toLocaleString('en-US')} in 24 h` : null
}
