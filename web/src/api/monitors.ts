// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { updateMonitor, updateTargetMonitor } from './client'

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

/** Set how many failed checks in a row open an outage; 1 is the default. */
export async function updateMonitorFailureThreshold(
  monitor: { id: number; project_id: number; check?: unknown },
  failureThreshold: number
) {
  if (monitor.check == null) {
    const { data } = await updateMonitor({
      path: { monitor_id: monitor.id },
      body: { failure_threshold: failureThreshold },
      throwOnError: true,
    })
    return data
  }
  const { data } = await updateTargetMonitor({
    path: { project_id: monitor.project_id, monitor_id: monitor.id },
    body: { failure_threshold: failureThreshold },
    throwOnError: true,
  })
  return data
}
