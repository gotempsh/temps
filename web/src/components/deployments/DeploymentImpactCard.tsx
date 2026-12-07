// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { fmtTime } from '@temps-sdk/ds'
import {
  getDeploymentImpactOptions,
  listAnalyticsGoalsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  DeploymentResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { Card, CardContent } from '@/components/ui/card'
import { ReadFailure } from '@/components/ui/read-failure'
import { SegmentedControl } from '@/components/ui/segmented-control'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { ImpactComparisonTable } from '@/components/insights/ImpactComparisonTable'
import { impactReadyAt, measuredGoalId } from './deployment-impact'

const WINDOWS = [
  { value: '1', label: '1h' },
  { value: '6', label: '6h' },
  { value: '24', label: '24h' },
  { value: '168', label: '7d' },
] as const
type WindowHours = (typeof WINDOWS)[number]['value']

/**
 * What a deployment did to the project's metrics: the same hours before and
 * after it went live, with a verdict per metric.
 */
export function DeploymentImpactCard({
  project,
  deployment,
  now,
}: {
  project: ProjectResponse
  deployment: DeploymentResponse
  /** The time the card judges "an hour of traffic" against; tests pin it. */
  now?: number
}) {
  const [clock, setClock] = useState(() => now ?? Date.now())
  const [windowHours, setWindowHours] = useState<WindowHours>('24')
  const [goalId, setGoalId] = useState<number | undefined>(undefined)
  const readyAt = impactReadyAt(deployment)
  const readyAtMs = readyAt?.getTime() ?? null
  const tooEarly = readyAtMs !== null && readyAtMs > clock
  // Move the clock past the wait when it ends, so the card loads without a
  // page reload. A pinned `now` (tests) never moves.
  useEffect(() => {
    if (now !== undefined || readyAtMs === null || readyAtMs <= clock) return
    const timer = setTimeout(
      () => setClock(Date.now()),
      readyAtMs - clock + 1_000
    )
    return () => clearTimeout(timer)
  }, [now, readyAtMs, clock])
  const goals = useQuery(
    listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    })
  )
  const impact = useQuery({
    ...getDeploymentImpactOptions({
      path: { project_id: project.id, deployment_id: deployment.id },
      query: { window_hours: Number(windowHours), goal_id: goalId },
    }),
    enabled: !tooEarly,
  })
  const goalItems = goals.data?.items ?? []
  // Without a choice the server measures its default goal: show which.
  const measuredGoal = measuredGoalId(goalId, impact.data?.comparisons)

  return (
    <Card>
      <CardContent className="space-y-4 p-6">
        <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center sm:justify-between">
          <h2 className="text-base font-semibold">Impact</h2>
          <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
            {goalItems.length > 1 ? (
              <Select
                value={measuredGoal ? String(measuredGoal) : ''}
                onValueChange={(value) => setGoalId(Number(value))}
              >
                <SelectTrigger
                  aria-label="Goal"
                  className="w-full sm:w-[200px]"
                >
                  <SelectValue placeholder="Goal" />
                </SelectTrigger>
                <SelectContent>
                  {goalItems.map((goal) => (
                    <SelectItem key={goal.id} value={String(goal.id)}>
                      {goal.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            ) : null}
            <SegmentedControl
              label="Window on each side"
              value={windowHours}
              onValueChange={setWindowHours}
              options={WINDOWS}
            />
          </div>
        </div>
        {tooEarly && readyAt ? (
          <p className="text-sm text-muted-foreground">
            Impact needs one hour of traffic. Check back after{' '}
            {fmtTime(readyAt)}.
          </p>
        ) : impact.error ? (
          <ReadFailure
            resource="Deploy impact"
            error={impact.error}
            onRetry={() => void impact.refetch()}
            retrying={impact.isFetching}
            embedded
          />
        ) : (
          <ImpactComparisonTable
            comparisons={impact.data?.comparisons ?? []}
            unavailable={impact.data?.unavailable ?? []}
            projectSlug={project.slug}
            isLoading={impact.isLoading}
            label="Deploy impact"
          />
        )}
      </CardContent>
    </Card>
  )
}
