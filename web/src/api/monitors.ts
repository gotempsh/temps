// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { updateMonitor } from './client'

/** Update a monitor without replacing it or discarding its uptime history. */
export async function updateMonitorPath(monitorId: number, checkPath: string) {
  const { data } = await updateMonitor({
    path: { monitor_id: monitorId },
    body: { check_path: checkPath },
    throwOnError: true,
  })
  return data
}

/** Set the status codes a monitor counts as healthy; empty for the default. */
export async function updateMonitorAcceptedStatuses(
  monitorId: number,
  acceptedStatuses: string[]
) {
  const { data } = await updateMonitor({
    path: { monitor_id: monitorId },
    body: { accepted_statuses: acceptedStatuses },
    throwOnError: true,
  })
  return data
}
