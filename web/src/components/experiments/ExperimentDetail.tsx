// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Link, useLocation, useParams } from 'react-router'
import {
  Callout,
  DataTable,
  Detail,
  Status,
  fmtDateTime,
  fmtNumber,
  type DataTableColumn,
} from '@temps-sdk/ds'
import {
  getEnvironmentsOptions,
  getExperimentOptions,
  getExperimentQueryKey,
  getExperimentResultsOptions,
  getExperimentResultsQueryKey,
  listAnalyticsGoalsOptions,
  listFunnelsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ExperimentResponse,
  ExperimentResultsResponse,
  ProjectResponse,
  ReplacedEnvironment,
} from '@/api/client/types.gen'
import { CodeBlock } from '@/components/ui/code-block'
import { ReadFailure } from '@/components/ui/read-failure'
import { RefreshButton } from '@/components/ui/refresh-button'
import { Skeleton } from '@/components/ui/skeleton'
import { experimentStatus } from '@/components/insights/verdict'
import { settingsSectionHref } from '@/lib/project-settings-sections'
import {
  ExperimentActions,
  RetryStopButton,
  RunAgainButton,
} from './ExperimentActions'
import { ExperimentResults } from './ExperimentResults'
import {
  endFact,
  experimentRefetchMs,
  exposureFact,
  secondaryGoalsFact,
  stopLine,
} from './experiment-data'

/** What an environment's override was before the stop replaced it. */
function overrideBefore(enabled: boolean | null | undefined): string {
  if (enabled === true) return 'On'
  if (enabled === false) return 'Off, served default'
  return 'No override'
}

function ReplacedRules({
  project,
  experiment,
}: {
  project: ProjectResponse
  experiment: ExperimentResponse
}) {
  const environments = useQuery(
    getEnvironmentsOptions({ path: { project_id: project.id } })
  )
  const nameOf = (id: number) =>
    environments.data?.find((env) => env.id === id)?.name ?? `Environment ${id}`
  if (
    experiment.replaced_rules === null ||
    experiment.replaced_rules === undefined
  )
    return (
      <p className="text-sm text-muted-foreground">
        Seeing the replaced rules needs flags:read.
      </p>
    )
  if (experiment.replaced_rules.length === 0) return null
  const columns: DataTableColumn<ReplacedEnvironment>[] = [
    {
      key: 'env',
      header: 'Environment',
      render: (r) => nameOf(r.environment_id),
    },
    {
      key: 'before',
      header: 'Before',
      render: (r) => overrideBefore(r.enabled),
    },
    {
      key: 'rules',
      header: 'Rules',
      render: (r) =>
        r.rules.length === 0 ? (
          'None'
        ) : (
          <details>
            <summary className="cursor-pointer text-sm">
              {fmtNumber(r.rules.length)}{' '}
              {r.rules.length === 1 ? 'rule' : 'rules'}
            </summary>
            <CodeBlock
              code={JSON.stringify(r.rules, null, 2)}
              language="json"
            />
          </details>
        ),
    },
    {
      key: 'value',
      header: 'Previous value',
      className: 'hidden @lg:table-cell',
      render: (r) =>
        r.value_json ? (
          <code className="text-xs">{r.value_json}</code>
        ) : (
          'Flag default'
        ),
    },
  ]
  return (
    <section className="space-y-2">
      <h3 className="text-sm font-semibold">Replaced flag rules</h3>
      <div className="@container">
        <DataTable
          aria-label="Replaced flag rules"
          columns={columns}
          rows={experiment.replaced_rules}
          rowKey={(r) => String(r.environment_id)}
        />
      </div>
    </section>
  )
}

/** An experiment's facts, its state, and its results. */
export function ExperimentView({
  project,
  experiment,
  results,
  resultsError,
  onRetryResults,
  startError,
}: {
  project: ProjectResponse
  experiment: ExperimentResponse
  results: ExperimentResultsResponse | undefined
  resultsError?: unknown
  onRetryResults?: () => void
  /** Why the start that followed its creation failed. */
  startError?: string
}) {
  const goals = useQuery(
    listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    })
  )
  const funnels = useQuery(
    listFunnelsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    })
  )
  const meta = experimentStatus(experiment.status)
  const end = endFact(experiment)
  const metric = experiment.primary_funnel_id
    ? `Funnel: ${funnels.data?.items.find((f) => f.id === experiment.primary_funnel_id)?.name ?? experiment.primary_funnel_id}`
    : `Goal: ${goals.data?.items.find((g) => g.id === experiment.primary_goal_id)?.name ?? experiment.primary_goal_id}`
  const secondary = secondaryGoalsFact(
    experiment.secondary_goal_ids,
    goals.data?.items
  )
  const stopped = stopLine(experiment)
  return (
    <Detail
      embedded
      title={experiment.name}
      description={experiment.hypothesis ?? undefined}
      verdict={<Status tone={meta.tone} label={meta.label} />}
      actions={
        <div className="flex flex-wrap items-center gap-2">
          {experiment.status === 'running' ? (
            <RefreshButton
              queryKeys={[
                getExperimentQueryKey({
                  path: {
                    project_id: project.id,
                    experiment_id: experiment.id,
                  },
                }),
                getExperimentResultsQueryKey({
                  path: {
                    project_id: project.id,
                    experiment_id: experiment.id,
                  },
                }),
              ]}
            />
          ) : null}
          <ExperimentActions project={project} experiment={experiment} />
        </div>
      }
      facts={[
        {
          label: 'Flag',
          value: (
            <Link
              to={settingsSectionHref(
                project.slug,
                'delivery',
                'feature-flags'
              )}
              className="font-mono hover:text-primary"
            >
              {experiment.flag_key}
            </Link>
          ),
        },
        {
          label: 'Control',
          value: (
            <span className="font-mono">{experiment.control_variant}</span>
          ),
        },
        { label: 'Primary metric', value: metric },
        ...(secondary ? [{ label: 'Secondary goals', value: secondary }] : []),
        {
          label: 'Started',
          value: experiment.started_at
            ? fmtDateTime(experiment.started_at)
            : 'Not started',
        },
        end,
        { label: 'Exposure', value: exposureFact(experiment) },
      ]}
      main={
        <div className="space-y-6">
          {startError && experiment.status === 'draft' ? (
            <Callout
              tone="error"
              title="Saved as a draft, but it did not start"
            >
              {startError}
            </Callout>
          ) : null}
          {experiment.status === 'stopping' ? (
            <Callout tone="warning" title="A stop did not finish.">
              <div className="flex flex-wrap items-center gap-3">
                <span>
                  Retry it to restore the flag and end exposure recording.
                </span>
                <RetryStopButton experiment={experiment} />
              </div>
            </Callout>
          ) : null}
          {stopped ? (
            <Callout
              tone={
                experiment.stop_source === 'safety_check' ? 'warning' : 'info'
              }
              title={stopped}
            >
              <div className="flex flex-wrap items-center gap-3">
                <span>{experiment.stop_reason ?? 'No reason was given.'}</span>
                <RunAgainButton
                  project={project}
                  experiment={experiment}
                  variant="link"
                />
              </div>
            </Callout>
          ) : null}
          {experiment.status === 'draft' ? (
            <p className="text-sm text-muted-foreground">
              Results start once the experiment is started.
            </p>
          ) : resultsError ? (
            <ReadFailure
              resource="Experiment results"
              error={resultsError}
              onRetry={onRetryResults}
              embedded
            />
          ) : results ? (
            <ExperimentResults results={results} />
          ) : (
            <div className="space-y-3" aria-busy>
              <Skeleton className="h-6 w-48" />
              <Skeleton className="h-40 w-full" />
            </div>
          )}
          {experiment.status === 'stopped' ||
          experiment.status === 'completed' ? (
            <ReplacedRules project={project} experiment={experiment} />
          ) : null}
        </div>
      }
    />
  )
}

/** `analytics/experiments/:experimentId` */
export function ExperimentDetail({ project }: { project: ProjectResponse }) {
  const { experimentId } = useParams<{ experimentId: string }>()
  const location = useLocation()
  const startError = (location.state as { startError?: string } | null)
    ?.startError
  const id = Number(experimentId)
  const valid = Number.isSafeInteger(id) && id > 0
  const path = { project_id: project.id, experiment_id: id }
  const experiment = useQuery({
    ...getExperimentOptions({ path }),
    enabled: valid,
    refetchInterval: (query) => experimentRefetchMs(query.state.data?.status),
  })
  const status = experiment.data?.status
  const results = useQuery({
    ...getExperimentResultsOptions({ path }),
    enabled: valid && !!status && status !== 'draft',
    // Results move while it runs.
    refetchInterval: status === 'running' ? 60_000 : false,
  })
  if (!valid || (experiment.error && !experiment.data)) {
    return (
      <ReadFailure
        resource="Experiment"
        error={
          experiment.error ?? {
            status: 404,
            detail: `No experiment ${experimentId}`,
          }
        }
        onRetry={() => void experiment.refetch()}
        retrying={experiment.isFetching}
      />
    )
  }
  if (!experiment.data) {
    return (
      <div className="space-y-4" aria-busy>
        <Skeleton className="h-8 w-64" />
        <Skeleton className="h-20 w-full" />
        <Skeleton className="h-64 w-full" />
      </div>
    )
  }
  return (
    <ExperimentView
      project={project}
      experiment={experiment.data}
      results={results.data}
      resultsError={results.error}
      onRetryResults={() => void results.refetch()}
      startError={startError}
    />
  )
}
