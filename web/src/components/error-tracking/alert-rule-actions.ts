// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { z } from 'zod'

/** Event levels, most severe first, as the server ranks them. */
export const EVENT_LEVELS = [
  'fatal',
  'error',
  'warning',
  'info',
  'debug',
] as const
export type EventLevel = (typeof EVENT_LEVELS)[number]

/**
 * The minimum-level option's label: "error or worse", but "fatal only",
 * since nothing is worse than fatal.
 */
export function levelThresholdLabel(level: string): string {
  return level === 'fatal' ? 'fatal only' : `${level} or worse`
}

/** Highest minimum event count the server accepts. */
export const MAX_MIN_EVENT_COUNT = 1_000_000

/** Select value for "every level"; a Select item cannot be empty. */
export const ANY_LEVEL = 'any'

/** What a rule does beyond notifying, and the extra filters it applies. */
export const ruleActionsSchema = z.object({
  open_issue: z.boolean(),
  min_event_count: z
    .number({ message: 'Enter a number of events.' })
    .int('Enter a whole number of events.')
    .min(1, 'At least 1 event; leave it empty for any count.')
    .max(
      MAX_MIN_EVENT_COUNT,
      `At most ${MAX_MIN_EVENT_COUNT.toLocaleString('en-US')} events.`
    )
    .nullable(),
  min_level: z.enum(EVENT_LEVELS).nullable(),
})
export type RuleActions = z.infer<typeof ruleActionsSchema>

export const NO_RULE_ACTIONS: RuleActions = {
  open_issue: false,
  min_event_count: null,
  min_level: null,
}

/** The saved actions of a rule, tolerating a level this console does not know. */
export function ruleActionsFromRule(rule: {
  open_issue?: boolean | null
  min_event_count?: number | null
  min_level?: string | null
}): RuleActions {
  const level = EVENT_LEVELS.find((l) => l === rule.min_level) ?? null
  return {
    open_issue: rule.open_issue ?? false,
    min_event_count: rule.min_event_count ?? null,
    min_level: level,
  }
}

/** A typed count: empty means any count. */
export function parseMinEventCount(text: string): number | null {
  const trimmed = text.trim()
  return trimmed === '' ? null : Number(trimmed)
}

/** The filters a rule card names beside its trigger, in reading order. */
export function ruleFilterBadges(rule: {
  min_event_count?: number | null
  min_level?: string | null
}): string[] {
  const badges: string[] = []
  if (rule.min_event_count != null) {
    badges.push(`≥ ${rule.min_event_count.toLocaleString('en-US')} events`)
  }
  if (rule.min_level) badges.push(levelThresholdLabel(rule.min_level))
  return badges
}
