// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { AlertTriangle, CheckCircle2 } from 'lucide-react'
import { getControlPlaneReachOptions } from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Skeleton } from '@/components/ui/skeleton'
import { ROUTE_FAILURE_IGNORE } from '@/lib/route-query-failures'

/**
 * Under the External URL field: what deployed apps are given as
 * `TEMPS_API_URL` and whether they can reach it, so the field says what it
 * is for and whether the saved value works from inside a container.
 */
export function ControlPlaneReachSummary() {
  const { data: reach, isPending } = useQuery({
    ...getControlPlaneReachOptions(),
    retry: false,
    staleTime: 60_000,
    meta: { routeFailure: ROUTE_FAILURE_IGNORE },
  })
  if (isPending) return <Skeleton className="mt-2 h-4 w-72 max-w-full" />
  // An older server has no answer: say nothing rather than guess.
  if (!reach) return null

  return (
    <div className="mt-2 space-y-2">
      <p className="text-sm text-muted-foreground">
        Deployed apps call Temps, send telemetry and report errors at{' '}
        <code className="rounded bg-muted px-1 py-0.5 text-xs [overflow-wrap:anywhere]">
          {reach.api_url}
        </code>
        .
      </p>
      {reach.state === 'not_reachable' && (
        <Alert variant="warning">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>Deployed apps cannot reach Temps</AlertTitle>
          <AlertDescription>
            <p className="[overflow-wrap:anywhere]">{reach.reason}</p>
            {reach.fix && (
              <p className="mt-1 [overflow-wrap:anywhere]">{reach.fix}</p>
            )}
          </AlertDescription>
        </Alert>
      )}
      {reach.state === 'reachable' && (
        <p className="flex items-start gap-1.5 text-sm text-muted-foreground">
          <CheckCircle2
            className="mt-0.5 size-4 shrink-0 text-emerald-600"
            aria-hidden
          />
          <span className="[overflow-wrap:anywhere]">{reach.reason}</span>
        </p>
      )}
      {reach.state === 'unknown' && (
        <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
          {reach.reason}
        </p>
      )}
    </div>
  )
}
