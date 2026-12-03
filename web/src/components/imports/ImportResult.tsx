// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { AlertCircle, CheckCircle2, CirclePause } from 'lucide-react'
import type { ExecuteImportResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import {
  OUTCOME_TITLES,
  STEP_LABELS,
  importOutcome,
  stepOutcome,
} from './import-outcome'

interface ImportResultProps {
  /** Not known yet while the new project is being looked up. */
  result: ExecuteImportResponse | undefined
  onOpenProject: (projectId: number) => void
}

/** How an executed import ended, and what to do next. */
export function ImportResult({ result, onOpenProject }: ImportResultProps) {
  if (!result) {
    return <ImportResultSkeleton />
  }
  const outcome = importOutcome(result.status)
  const steps = result.step_results
  const projectId = result.project_id
  return (
    <div className="space-y-4" role="status">
      <div className="flex items-center gap-3">
        {outcome === 'running' && (
          <CheckCircle2 className="h-6 w-6 text-success" aria-hidden="true" />
        )}
        {outcome === 'not-started' && (
          <CirclePause
            className="h-6 w-6 text-muted-foreground"
            aria-hidden="true"
          />
        )}
        {outcome === 'failed' && (
          <AlertCircle
            className="h-6 w-6 text-destructive"
            aria-hidden="true"
          />
        )}
        <p className="text-lg font-medium">{OUTCOME_TITLES[outcome]}</p>
      </div>

      {steps.length > 0 && (
        <Card>
          <CardHeader>
            <CardTitle>
              {outcome === 'not-started'
                ? 'What happened and what is next'
                : 'What happened'}
            </CardTitle>
          </CardHeader>
          <CardContent>
            <ul className="divide-y">
              {steps.map((step, index) => (
                <li
                  key={`${step.step_id}-${index}`}
                  className="space-y-1 py-3 first:pt-0 last:pb-0"
                >
                  <p className="text-sm font-medium">
                    {step.step_title}{' '}
                    <span
                      className={
                        stepOutcome(step) === 'failed'
                          ? 'text-destructive'
                          : 'text-muted-foreground'
                      }
                    >
                      ({STEP_LABELS[stepOutcome(step)]})
                    </span>
                  </p>
                  <p className="break-words text-sm text-muted-foreground">
                    {step.message}
                  </p>
                </li>
              ))}
            </ul>
          </CardContent>
        </Card>
      )}

      {projectId != null && (
        <Button onClick={() => onOpenProject(projectId)}>Open project</Button>
      )}
    </div>
  )
}

/** The layout of a result, for when there is none to show yet. */
function ImportResultSkeleton() {
  return (
    <div className="space-y-4" role="status">
      <span className="sr-only">Opening your new service...</span>
      <div className="flex items-center gap-3" aria-hidden="true">
        <Skeleton className="h-6 w-6 rounded-full" />
        <Skeleton className="h-6 w-48 max-w-full" />
      </div>
      <Card aria-hidden="true">
        <CardHeader>
          <Skeleton className="h-6 w-40 max-w-full" />
        </CardHeader>
        <CardContent>
          <div className="divide-y">
            {Array.from({ length: 3 }, (_, row) => (
              <div key={row} className="space-y-1 py-3 first:pt-0 last:pb-0">
                <Skeleton className="h-5 w-56 max-w-full" />
                <Skeleton className="h-5 w-full" />
              </div>
            ))}
          </div>
        </CardContent>
      </Card>
      <Skeleton className="h-9 w-28" aria-hidden="true" />
    </div>
  )
}
