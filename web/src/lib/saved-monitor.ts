// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { MonitorResponse } from '@/api/client'
import { getMonitorOptions } from '@/api/client/@tanstack/react-query.gen'
import type { QueryClient } from '@tanstack/react-query'

type Field = keyof MonitorResponse

/** The save a shown setting came from: when it was sent and when it answered. */
type Shown = { sent: number; at: number }

/** One clock for saves sent and answers shown, and per monitor what is shown. */
type Saves = { clock: number; shown: Map<number, Map<Field, Shown>> }

const savesOf = new WeakMap<QueryClient, Saves>()

function saves(queryClient: QueryClient): Saves {
  let found = savesOf.get(queryClient)
  if (!found) {
    found = { clock: 0, shown: new Map() }
    savesOf.set(queryClient, found)
  }
  return found
}

/**
 * Call when a save of one of a monitor's settings is sent, and give the
 * result to `showSavedMonitor` with the answer.
 */
export function monitorSaveStarted(queryClient: QueryClient): number {
  const all = saves(queryClient)
  all.clock += 1
  return all.clock
}

/**
 * Show the answer to a save of `fields` in the monitor's detail.
 *
 * Each control of that page saves its own setting and gets the whole monitor
 * back. The answer is the newest the page knows, also for settings saved in
 * another tab, and the controls send whole lists built from what is shown.
 * Two things an answer that arrives late (`started` says when its save was
 * sent) must not put back:
 *
 * - a setting another control saved meanwhile, which the answer may predate;
 * - its own setting, when a save of it sent later has already answered.
 *
 * Whenever something shown is kept over the answer, the monitor is read
 * again: the server may have taken two saves of one setting in either order,
 * and the answer's value of another setting may be newer than the one kept
 * (another tab saved it meanwhile), which nothing here can tell apart from
 * an older one.
 *
 * Returns the monitor as it is shown now, which is what a form goes back to:
 * not always what its own save was answered with.
 */
export async function showSavedMonitor(
  queryClient: QueryClient,
  saved: MonitorResponse,
  fields: Field[],
  started: number
): Promise<MonitorResponse> {
  const queryKey = getMonitorOptions({
    path: { monitor_id: saved.id },
  }).queryKey
  // A poll that started before the save would answer with the old value.
  await queryClient.cancelQueries({ queryKey })
  const all = saves(queryClient)
  const shown = all.shown.get(saved.id) ?? new Map<Field, Shown>()
  all.shown.set(saved.id, shown)
  all.clock += 1

  const current = queryClient.getQueryData<MonitorResponse>(queryKey)
  const kept: Partial<MonitorResponse> = {}
  for (const [field, last] of current ? shown : []) {
    const own = fields.includes(field)
    if (own ? last.sent > started : last.at > started) {
      Object.assign(kept, { [field]: current?.[field] })
    }
  }
  for (const field of fields) {
    if (!(field in kept)) shown.set(field, { sent: started, at: all.clock })
  }
  const shownNow = { ...saved, ...kept }
  queryClient.setQueryData<MonitorResponse>(queryKey, shownNow)
  if (Object.keys(kept).length > 0) {
    void queryClient.invalidateQueries({ queryKey })
  }
  return shownNow
}
