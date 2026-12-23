// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

export interface ProxyLogDrilldown {
  projectId: number
  clientIp: string
  method: string
  path: string
  startDate: string
  endDate: string
  environmentId?: number
}

/**
 * Build a project-scoped Proxy Logs URL that preserves the exact analytics
 * window, in the canonical `time_range=custom:<from>/<to>` encoding. The
 * global Proxy Logs table includes bot traffic unless `is_bot` is explicitly
 * set, matching API Traffic's default scope.
 */
export function apiTrafficProxyLogsUrl({
  projectId,
  clientIp,
  method,
  path,
  startDate,
  endDate,
  environmentId,
}: ProxyLogDrilldown): string {
  const params = new URLSearchParams({
    project_id: String(projectId),
    client_ip: clientIp,
    method,
    path_exact: path,
    exclude_synthetic: 'true',
    time_range: `custom:${startDate}/${endDate}`,
  })
  if (environmentId !== undefined) {
    params.set('environment_id', String(environmentId))
  }

  return `/proxy-logs?${params.toString()}`
}
