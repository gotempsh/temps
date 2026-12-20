// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getCronByIdOptions,
  getCronByIdQueryKey,
  getCronExecutionsOptions,
  getCronExecutionsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { RefreshButton } from '@/components/ui/refresh-button'
import { queryKeyPrefix } from '@/lib/refresh'
import type { CronExecutionInfo, ProjectResponse } from '@/api/client'
import { useQuery } from '@tanstack/react-query'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
  Skeleton,
} from '@temps-sdk/ui'
import { Clock, ArrowLeft, AlertCircle } from 'lucide-react'
import {
  Button,
  Callout,
  DataTable,
  PageState,
  Status,
  fmtDateTime,
  fmtDuration,
  type DataTableColumn,
} from '@temps-sdk/ds'
import { useParams } from 'react-router'
import { useGoBack } from '@/hooks/useGoBack'
import {
  executionAnswered,
  executionStatus,
  executionsPollInterval,
} from './cronExecutionStatus'

const executionColumns: DataTableColumn<CronExecutionInfo>[] = [
  {
    key: 'time',
    header: 'Time',
    render: (execution) => fmtDateTime(execution.executed_at),
  },
  {
    key: 'status',
    header: 'Status',
    render: (execution) => <Status {...executionStatus(execution)} />,
  },
  {
    key: 'duration',
    header: 'Response Time',
    render: (execution) =>
      executionAnswered(execution)
        ? fmtDuration(execution.response_time_ms)
        : '-',
  },
  {
    key: 'details',
    header: 'Details',
    render: (execution) => (
      <div className="space-y-1">
        {execution.workflow_run_id ? (
          <div>
            Workflow run{' '}
            <code className="text-xs break-all">
              {execution.workflow_run_id}
            </code>
          </div>
        ) : execution.workload_id == null && execution.status_code > 0 ? (
          <div>Status: {execution.status_code}</div>
        ) : null}
        {execution.error_message && (
          <div className="text-destructive whitespace-normal break-words">
            {execution.error_message}
          </div>
        )}
      </div>
    ),
  },
]

interface CronJobDetailProps {
  project: ProjectResponse
}

export function CronJobDetail({ project }: CronJobDetailProps) {
  const goBack = useGoBack(`/projects/${project.slug}/cron-jobs`)
  const { environmentId, cronId } = useParams<{
    environmentId: string
    cronId: string
  }>()
  const cronPath = {
    project_id: project.id,
    env_id: Number(environmentId),
    cron_id: Number(cronId),
  }
  const cronQuery = useQuery({
    ...getCronByIdOptions({ path: cronPath }),
  })

  const executionsQuery = useQuery({
    ...getCronExecutionsOptions({
      path: cronPath,
      query: {
        page: 1,
        per_page: 10,
      },
    }),
    // A run still going ends on the server; read the history again until
    // none is. React Query stops the interval when the page unmounts.
    refetchInterval: (query) => executionsPollInterval(query.state.data),
  })

  const cronJob = cronQuery.data
  const executions = executionsQuery.data

  return (
    <div className="space-y-6">
      <div className="flex items-center gap-4">
        <Button
          variant="ghost"
          size="icon"
          aria-label="Back to cron jobs"
          onClick={() => goBack()}
        >
          <ArrowLeft className="size-4" />
        </Button>
        <div className="min-w-0 flex-1">
          <h2 className="text-lg font-medium">Cron job details</h2>
          <p className="text-sm text-muted-foreground">
            View cron job configuration and execution history
          </p>
        </div>
        <RefreshButton
          queryKeys={[
            getCronByIdQueryKey({ path: cronPath }),
            queryKeyPrefix(getCronExecutionsQueryKey, { path: cronPath }),
          ]}
        />
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Configuration</CardTitle>
        </CardHeader>
        <CardContent className="space-y-4">
          {cronQuery.isError && cronJob && (
            <Callout tone="error" title="Couldn't refresh cron job">
              Showing the last loaded configuration.{' '}
              <Button
                variant="outline"
                size="sm"
                onClick={() => void cronQuery.refetch()}
                busy={cronQuery.isFetching}
                busyLabel="Retrying…"
              >
                Retry configuration
              </Button>
            </Callout>
          )}
          {cronQuery.isLoading ? (
            <div
              role="status"
              className="grid gap-4 md:grid-cols-2"
              aria-label="Loading cron job configuration"
            >
              {[0, 1, 2, 3].map((index) => (
                <div key={index} className="space-y-2">
                  <Skeleton className="h-4 w-20" />
                  <Skeleton className="h-5 w-40" />
                </div>
              ))}
            </div>
          ) : !cronJob ? (
            <PageState
              variant="failed"
              size="compact"
              icon={AlertCircle}
              title="Couldn't load cron job"
              description="The configuration could not be loaded. Retry to check this cron job's schedule."
              action={
                <Button
                  onClick={() => void cronQuery.refetch()}
                  busy={cronQuery.isFetching}
                  busyLabel="Retrying…"
                >
                  Retry configuration
                </Button>
              }
            />
          ) : (
            <dl className="grid gap-4 md:grid-cols-2">
              {cronJob.mode === 'workflow' ? (
                <div>
                  <dt className="text-sm font-medium">Starts workflow</dt>
                  <dd>
                    <code className="text-sm break-all">
                      {cronJob.workflow}
                    </code>
                    <span className="block text-xs text-muted-foreground">
                      Each run is a durable workflow run
                      {cronJob.has_workflow_input
                        ? ', with the input set in .temps.yaml'
                        : ''}
                      ; concurrency policy {cronJob.concurrency_policy}.
                    </span>
                  </dd>
                </div>
              ) : (
                <div>
                  <dt className="text-sm font-medium">Path</dt>
                  <dd>
                    <code className="text-sm break-all">{cronJob.path}</code>
                  </dd>
                </div>
              )}
              <div>
                <dt className="text-sm font-medium">Schedule</dt>
                <dd>
                  <code className="text-sm">{cronJob.schedule}</code>
                </dd>
              </div>
              <div>
                <dt className="text-sm font-medium">Next Run</dt>
                <dd className="text-sm text-muted-foreground">
                  {cronJob.next_run
                    ? fmtDateTime(cronJob.next_run)
                    : 'Not scheduled'}
                </dd>
              </div>
              <div>
                <dt className="text-sm font-medium">Created</dt>
                <dd className="text-sm text-muted-foreground">
                  {fmtDateTime(cronJob.created_at)}
                </dd>
              </div>
            </dl>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Recent executions</CardTitle>
          <CardDescription>Last 10 executions of this cron job</CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          {executionsQuery.isError && executions && executions.length > 0 && (
            <Callout tone="error" title="Couldn't refresh executions">
              Showing the last loaded executions.{' '}
              <Button
                variant="outline"
                size="sm"
                onClick={() => void executionsQuery.refetch()}
                busy={executionsQuery.isFetching}
                busyLabel="Retrying…"
              >
                Retry executions
              </Button>
            </Callout>
          )}
          {executionsQuery.isError && !executions?.length ? (
            <PageState
              variant="failed"
              size="compact"
              icon={AlertCircle}
              title="Couldn't load executions"
              description="Execution history is unavailable. Retry to see recent runs."
              action={
                <Button
                  onClick={() => void executionsQuery.refetch()}
                  busy={executionsQuery.isFetching}
                  busyLabel="Retrying…"
                >
                  Retry executions
                </Button>
              }
            />
          ) : !executionsQuery.isLoading && !executions?.length ? (
            <PageState
              variant="empty"
              size="compact"
              icon={Clock}
              title="No executions yet"
              description="Execution history will appear after this cron job runs."
            />
          ) : (
            <DataTable
              aria-label="Recent cron job executions"
              columns={executionColumns}
              rows={executions ?? []}
              rowKey={(execution) => execution.id}
              isLoading={executionsQuery.isLoading}
            />
          )}
        </CardContent>
      </Card>
    </div>
  )
}
