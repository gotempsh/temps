// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button, Callout } from '@temps-sdk/ds'
import type { ServiceReadiness } from '@/api/client/types.gen'

export interface ServiceFailedCalloutProps {
  status: string
  topology?: string | null
  errorMessage?: string | null
  readiness?: ServiceReadiness | null
  /** Start the service, which creates a missing container. */
  onStart: () => void
  startPending?: boolean
  /** Open the delete dialog; the operator confirms there. */
  onDelete: () => void
}

/**
 * Why a standalone service is `failed` and what the operator can do, for a
 * failure the readiness panel does not explain: a creation that was
 * interrupted before it finished, or a start that failed before its
 * readiness check. Renders nothing otherwise. A cluster has its own callout.
 */
export function ServiceFailedCallout({
  status,
  topology,
  errorMessage,
  readiness,
  onStart,
  startPending = false,
  onDelete,
}: ServiceFailedCalloutProps) {
  if (status !== 'failed' || topology === 'cluster' || readiness?.failure) {
    return null
  }
  return (
    <Callout tone="error" title="Service failed">
      <div className="space-y-2">
        <p className="[overflow-wrap:anywhere]">
          {errorMessage || 'No reason was recorded.'}
        </p>
        <div className="flex flex-wrap gap-2">
          <Button
            size="sm"
            variant="outline"
            busy={startPending}
            busyLabel="Starting…"
            onClick={onStart}
          >
            Start
          </Button>
          <Button size="sm" variant="outline" onClick={onDelete}>
            Delete
          </Button>
        </div>
      </div>
    </Callout>
  )
}
