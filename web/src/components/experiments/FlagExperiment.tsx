// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Link } from 'react-router'
import { Callout, Status, fmtDate, fmtDateTime } from '@temps-sdk/ds'
import { listExperimentsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ExperimentResponse, FlagResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { experimentHref } from './experiment-data'
import { flagChangedSince, lastReplacing } from './flag-experiments'

/** The "Experiment running" badge on a flag's row. */
export function ExperimentBadge({
  projectSlug,
  experiment,
}: {
  projectSlug: string
  experiment: ExperimentResponse
}) {
  return (
    <Link
      to={experimentHref(projectSlug, experiment.id)}
      onClick={(event) => event.stopPropagation()}
      className="shrink-0"
      title={experiment.name}
    >
      <Status tone="running" label="Experiment running" variant="dot" />
    </Link>
  )
}

/** The flag sheet's "Experiment" section. */
export function FlagExperimentSection({
  projectId,
  projectSlug,
  flag,
  running,
}: {
  projectId: number
  projectSlug: string
  flag: FlagResponse
  running: ExperimentResponse | undefined
}) {
  const stopped = useQuery({
    ...listExperimentsOptions({
      path: { project_id: projectId },
      query: { status: 'stopped', page_size: 100 },
    }),
    enabled: !running,
  })
  const replaced = running
    ? undefined
    : lastReplacing(stopped.data?.items, flag.key)
  const base = `/projects/${projectSlug}/analytics/experiments`
  return (
    <section className="space-y-3">
      <h3 className="text-base font-semibold tracking-tight">Experiment</h3>
      {running ? (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border p-3">
          <div className="min-w-0">
            <p className="truncate text-sm font-medium">{running.name}</p>
            <p className="text-xs text-muted-foreground">
              {running.started_at
                ? `Started ${fmtDateTime(running.started_at)}`
                : 'Starting'}
            </p>
          </div>
          <Button size="sm" variant="outline" asChild>
            <Link to={experimentHref(projectSlug, running.id)}>
              View results
            </Link>
          </Button>
        </div>
      ) : flag.variants.length >= 2 ? (
        <Button size="sm" variant="outline" asChild>
          <Link to={`${base}/new?flag=${encodeURIComponent(flag.key)}`}>
            Start experiment
          </Link>
        </Button>
      ) : (
        <p className="text-sm text-muted-foreground">
          Add two variants to run an experiment.
        </p>
      )}
      {replaced?.stopped_at ? (
        <Callout tone="warning">
          <span>
            An experiment stopped on {fmtDate(replaced.stopped_at)} and set this
            flag to serve control.{' '}
            {flagChangedSince(flag, replaced.stopped_at)
              ? 'The flag has been edited since.'
              : 'Its rules have not changed since.'}{' '}
            <Link
              className="underline"
              to={experimentHref(projectSlug, replaced.id)}
            >
              View experiment
            </Link>
          </span>
        </Callout>
      ) : null}
    </section>
  )
}
