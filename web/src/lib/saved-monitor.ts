// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { MonitorResponse } from '@/api/client'
import { getMonitorOptions } from '@/api/client/@tanstack/react-query.gen'
import type { QueryClient } from '@tanstack/react-query'

/**
 * Show a saved monitor setting in the monitor's detail. Each form of that
 * page saves its own setting, so only `fields` are taken from the answer: one
 * that arrives late still carries what another form replaced meanwhile.
 *
 * The rest of the answer may be newer than what is shown, though (a setting
 * saved in another tab), and the forms send whole lists built from what is
 * shown. So the monitor is read again: that read starts after every save
 * answered so far, and a later save cancels it.
 */
export async function showSavedMonitor(
  queryClient: QueryClient,
  saved: MonitorResponse,
  fields: (keyof MonitorResponse)[]
) {
  const queryKey = getMonitorOptions({
    path: { monitor_id: saved.id },
  }).queryKey
  // A poll that started before the save would answer with the old value.
  await queryClient.cancelQueries({ queryKey })
  const changed = Object.fromEntries(
    fields.map((field) => [field, saved[field]])
  ) as Partial<MonitorResponse>
  queryClient.setQueryData<MonitorResponse>(queryKey, (current) =>
    current ? { ...current, ...changed } : saved
  )
  void queryClient.invalidateQueries({ queryKey })
}
