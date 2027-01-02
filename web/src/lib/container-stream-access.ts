// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getContainerDetail } from '@/api/client'
import { isProxyNotFound } from '@/lib/http-error-status'
import type { StreamAccess } from '@/hooks/logStreamConnection'

const REFUSALS: Record<number, string> = {
  401: 'Your session has ended. Sign in again to follow these logs.',
  403: 'You no longer have access to these logs.',
  404: 'This container no longer exists.',
}

/** Whether the server would serve this container's logs, asked over HTTP. */
export async function checkContainerStreamAccess(
  path: { projectId: number; environmentId: number; containerId: string },
  signal: AbortSignal
): Promise<StreamAccess> {
  const { response, error } = await getContainerDetail({
    path: {
      project_id: path.projectId,
      environment_id: path.environmentId,
      container_id: path.containerId,
    },
    signal,
  })
  if (response?.ok) return { kind: 'available' }
  // A 5xx or a bare 404 is what the proxy in front of a restarting server
  // sends, and a 408 or 429 passes too.
  const reason =
    response && !isProxyNotFound(error) && REFUSALS[response.status]
  return reason ? { kind: 'refused', reason } : { kind: 'unreachable' }
}
