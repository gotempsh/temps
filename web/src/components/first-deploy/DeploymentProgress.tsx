// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentResponse } from '@/api/client'
import { getDeploymentJobsOptions } from '@/api/client/@tanstack/react-query.gen'
import { deploymentSteps, type ProgressStep } from '@/lib/deployment-progress'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { getErrorMessage } from '@/utils/errorHandling'
import { useQuery } from '@tanstack/react-query'
import { CircleCheck, CircleX, LoaderCircle } from 'lucide-react'

const POLL_INTERVAL_MS = 2_000

/** What a running deployment is doing, step by step, without its logs. */
export function DeploymentProgress({
  deployment,
}: {
  deployment: Pick<DeploymentResponse, 'id' | 'project_id'>
}) {
  const jobs = useQuery({
    ...getDeploymentJobsOptions({
      path: {
        project_id: deployment.project_id,
        deployment_id: deployment.id,
      },
    }),
    refetchInterval: POLL_INTERVAL_MS,
    retry: false,
  })
  const steps = deploymentSteps(jobs.data?.jobs ?? [])
  if (steps.length === 0 && jobs.isError)
    return (
      <ErrorAlert
        title="The progress of this deployment could not be loaded"
        description={`${getErrorMessage(jobs.error, 'Temps did not answer.')} The deployment itself goes on.`}
        retry={() => void jobs.refetch()}
        retrying={jobs.isFetching}
      />
    )
  if (steps.length === 0)
    return (
      <div
        role="status"
        aria-label="Loading deployment progress"
        className="space-y-3"
      >
        <Skeleton className="h-5 w-48" />
        <Skeleton className="h-5 w-40" />
        <Skeleton className="h-5 w-44" />
      </div>
    )
  return (
    <ol className="space-y-3" aria-label="Deployment progress">
      {steps.map((step) => (
        <Step key={step.id} step={step} />
      ))}
    </ol>
  )
}

const STATE_WORDS = {
  done: 'done',
  active: 'in progress',
  failed: 'failed',
  waiting: 'waiting',
} as const

function StepIcon({ state }: { state: ProgressStep['state'] }) {
  switch (state) {
    case 'done':
      return (
        <CircleCheck
          className="mt-0.5 size-4 shrink-0 text-success"
          aria-hidden
        />
      )
    case 'active':
      return (
        <LoaderCircle
          className="mt-0.5 size-4 shrink-0 animate-spin text-primary motion-reduce:animate-none"
          aria-hidden
        />
      )
    case 'failed':
      return (
        <CircleX
          className="mt-0.5 size-4 shrink-0 text-destructive"
          aria-hidden
        />
      )
    case 'waiting':
      return (
        <span
          className="m-0.5 mt-1 size-3 shrink-0 rounded-full border-2 border-muted-foreground/40"
          aria-hidden
        />
      )
  }
}

function Step({ step }: { step: ProgressStep }) {
  return (
    <li className="flex items-start gap-3">
      <StepIcon state={step.state} />
      <div className="min-w-0">
        <p
          className={
            step.state === 'waiting'
              ? 'text-sm text-muted-foreground'
              : 'text-sm font-medium'
          }
        >
          {step.label}
          <span className="sr-only"> ({STATE_WORDS[step.state]})</span>
        </p>
        {step.state === 'active' && step.detail && (
          <p className="mt-0.5 text-sm text-muted-foreground">{step.detail}</p>
        )}
      </div>
    </li>
  )
}
