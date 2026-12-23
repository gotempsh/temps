// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { formatQuietPeriod } from './automation-settings'

/** The group header line for a group the auto-resolve sweep resolved. */
export function autoResolvedLine(hours: number): string {
  return `Resolved automatically after ${formatQuietPeriod(hours)} without events. A new event reopens it.`
}

/** How many quiet issues the onboarding hint waits for before it speaks. */
export const AUTO_RESOLVE_HINT_MIN = 20

/** The window the hint previews: a week. */
export const AUTO_RESOLVE_HINT_HOURS = 168

/** The hint's sentence, or `null` when it should stay quiet. */
export function autoResolveHint(preview: {
  after_hours?: number | null
  would_resolve?: number | null
}): string | null {
  if (preview.after_hours != null) return null
  const count = preview.would_resolve ?? 0
  if (count < AUTO_RESOLVE_HINT_MIN) return null
  const period = formatQuietPeriod(AUTO_RESOLVE_HINT_HOURS)
  return `${count.toLocaleString('en-US')} issues have had no events for ${period}. Auto-resolve would close them, and any issue quiet for ${period} from now on; a new event reopens it.`
}

/** Added to the toast that turns auto-resolve on: the sweep runs every 10 min. */
export const NEXT_PASS_NOTE = 'The next pass runs within 10 minutes.'
