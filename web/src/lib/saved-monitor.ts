// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { MonitorResponse } from '@/api/client'
import { getMonitorOptions } from '@/api/client/@tanstack/react-query.gen'
import type { QueryClient } from '@tanstack/react-query'

type Field = keyof MonitorResponse

/** Per monitor, when each setting saved from this page was last shown. */
type Saves = { clock: number; shownAt: Map<number, Map<Field, number>> }

const savesOf = new WeakMap<QueryClient, Saves>()

function saves(queryClient: QueryClient): Saves {
  let found = savesOf.get(queryClient)
  if (!found) {
    found = { clock: 0, shownAt: new Map() }
    savesOf.set(queryClient, found)
  }
  return found
}

/**
 * Call when a save of one of a monitor's settings is sent, and give the
 * result to `showSavedMonitor` with the answer.
 */
export function monitorSaveStarted(queryClient: QueryClient): number {
  return saves(queryClient).clock
}

/**
 * Show the answer to a save of `fields` in the monitor's detail.
 *
 * Each form of that page saves its own setting and gets the whole monitor
 * back. The answer is the newest the page knows, also for settings saved in
 * another tab, and the forms send whole lists built from what is shown. The
 * exception is a setting another form here saved after this request was sent
 * (`started`): an answer that arrives late still carries its older value.
 */
export async function showSavedMonitor(
  queryClient: QueryClient,
  saved: MonitorResponse,
  fields: Field[],
  started: number
) {
  const queryKey = getMonitorOptions({
    path: { monitor_id: saved.id },
  }).queryKey
  // A poll that started before the save would answer with the old value.
  await queryClient.cancelQueries({ queryKey })
  const all = saves(queryClient)
  const shownAt = all.shownAt.get(saved.id) ?? new Map<Field, number>()
  all.shownAt.set(saved.id, shownAt)
  queryClient.setQueryData<MonitorResponse>(queryKey, (current) => {
    if (!current) return saved
    const newer: Partial<MonitorResponse> = {}
    for (const [field, at] of shownAt) {
      if (at > started && !fields.includes(field)) {
        Object.assign(newer, { [field]: current[field] })
      }
    }
    return { ...saved, ...newer }
  })
  all.clock += 1
  for (const field of fields) shownAt.set(field, all.clock)
}
