// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { useParams } from 'react-router'
import { ShieldCheck } from 'lucide-react'
import {
  Callout,
  DataTable,
  Detail,
  HelpPopover,
  PageHeader,
  PageState,
  RecordLink,
  ResponsivePagination,
  Status,
  fmtDateTime,
  fmtNumber,
  fmtRelativeTime,
  fmtTime,
  useUrlState,
  type DataTableColumn,
} from '@temps-sdk/ds'
import {
  getAnalyticsPersonDeletionOptions,
  listAnalyticsPersonDeletionsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  PersonDeletionResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { deletionStatus } from '@/components/insights/verdict'
import { deletionCounts, deletionInFlight, deletionSubject } from './deletion'

const PAGE_SIZES = [10, 20, 50, 100]
/** The service retries a failed step this many times before it gives up. */
const MAX_ATTEMPTS = 5

function positive(value: string | undefined, fallback: number) {
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : fallback
}

function DeletionStatus({ record }: { record: PersonDeletionResponse }) {
  const meta = deletionStatus(record.status)
  return <Status tone={meta.tone} label={meta.label} variant="dot" />
}

/** Every deletion requested in a project, newest first. */
export function PersonDeletionList({ project }: { project: ProjectResponse }) {
  const { state, patch } = useUrlState<'page' | 'size'>()
  const page = positive(state.page, 1)
  const requested = positive(state.size, 20)
  const pageSize = PAGE_SIZES.includes(requested) ? requested : 20
  const list = useQuery({
    ...listAnalyticsPersonDeletionsOptions({
      path: { project_id: project.id },
      query: { page, page_size: pageSize },
    }),
    refetchInterval: (query) =>
      query.state.data?.deletions.some(deletionInFlight) ? 3000 : false,
  })
  const base = `/projects/${project.slug}/analytics/people/deletions`
  const columns: DataTableColumn<PersonDeletionResponse>[] = [
    {
      key: 'request',
      header: 'Request',
      render: (record) => (
        <div className="min-w-0">
          <RecordLink to={`${base}/${record.id}`}>#{record.id}</RecordLink>
          <p className="text-xs text-muted-foreground @lg:hidden">
            {deletionSubject(record)} · {fmtRelativeTime(record.created_at)}
          </p>
        </div>
      ),
    },
    {
      key: 'subject',
      header: 'Subject',
      className: 'hidden @lg:table-cell',
      render: deletionSubject,
    },
    {
      key: 'status',
      header: 'Status',
      render: (record) => <DeletionStatus record={record} />,
    },
    {
      key: 'visitors',
      header: 'Visitors',
      className: 'hidden @xl:table-cell',
      render: (record) =>
        `${fmtNumber(record.visitors_deleted)} of ${fmtNumber(record.visitors_requested)}`,
    },
    {
      key: 'requested',
      header: 'Requested',
      className: 'hidden @lg:table-cell',
      render: (record) => (
        <time
          dateTime={record.created_at}
          title={fmtDateTime(record.created_at)}
        >
          {fmtRelativeTime(record.created_at)}
        </time>
      ),
    },
  ]
  const data = list.data
  let body
  if (list.error && !data) {
    body = (
      <ReadFailure
        resource="Deletion requests"
        error={list.error}
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    )
  } else if (data && data.total === 0) {
    body = (
      <PageState
        size="compact"
        variant="empty"
        icon={ShieldCheck}
        title="No deletion requests"
        description="Delete a person from their profile in People. The request and what it removed are recorded here."
      />
    )
  } else {
    body = (
      <DataTable
        aria-label="Deletion requests"
        columns={columns}
        rows={data?.deletions ?? []}
        rowKey={(record) => String(record.id)}
        isLoading={list.isLoading}
      />
    )
  }
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader headingLevel="h2" title="Deletion requests" />
      <div className="@container">{body}</div>
      {data && data.total > 0 ? (
        <ResponsivePagination
          page={page}
          pageSize={pageSize}
          total={data.total}
          totalPages={Math.max(1, data.total_pages)}
          onPageChange={(value) =>
            patch({ page: value > 1 ? value : undefined })
          }
          onPageSizeChange={(value) =>
            patch({ size: value === 20 ? undefined : value, page: undefined })
          }
          pageSizeOptions={PAGE_SIZES}
          ariaLabel="Deletion requests pagination"
          pageSizeAriaLabel="Deletion requests per page"
        />
      ) : null}
    </div>
  )
}

export function DeletionRecord({ record }: { record: PersonDeletionResponse }) {
  const meta = deletionStatus(record.status)
  return (
    <Detail
      embedded
      title={`Deletion request #${record.id}`}
      verdict={<Status tone={meta.tone} label={meta.label} />}
      facts={[
        { label: 'Requested', value: fmtDateTime(record.created_at) },
        {
          label: 'Started',
          value: record.started_at ? fmtDateTime(record.started_at) : '—',
        },
        {
          label: 'Completed',
          value: record.completed_at ? fmtDateTime(record.completed_at) : '—',
        },
        { label: 'Subject', value: deletionSubject(record) },
        { label: 'Attempts', value: fmtNumber(record.attempts) },
        {
          label: 'Next retry',
          value:
            record.retry_after && record.status !== 'completed'
              ? fmtDateTime(record.retry_after)
              : '—',
        },
        ...(record.replica_sweep_after
          ? [
              {
                label: 'Final sweep',
                value: (
                  <span className="inline-flex items-center gap-1">
                    {fmtDateTime(record.replica_sweep_after)}
                    <HelpPopover label="Why a final sweep">
                      The proxy may still write request logs under the
                      person&apos;s ids until its id cache expires, so
                      ClickHouse is cleared of them once more after that.
                    </HelpPopover>
                  </span>
                ),
              },
            ]
          : []),
      ]}
      main={
        <div className="space-y-4">
          {record.replica_visitors_pending > 0 ? (
            <Callout tone="info">
              ClickHouse copies of {fmtNumber(record.replica_visitors_pending)}{' '}
              {record.replica_visitors_pending === 1
                ? 'visitor are'
                : 'visitors are'}{' '}
              still being removed.
            </Callout>
          ) : null}
          {record.last_error ? (
            <Callout tone="error" title={record.last_error}>
              {record.status === 'failed'
                ? `Failed after ${fmtNumber(record.attempts || MAX_ATTEMPTS)} attempts.`
                : record.retry_after
                  ? `Retries at ${fmtTime(record.retry_after)}.`
                  : 'Retries shortly.'}
            </Callout>
          ) : null}
          <section className="rounded-md border">
            <h2 className="border-b px-4 py-2 text-sm font-semibold">
              What was removed
            </h2>
            <dl className="divide-y text-sm">
              {deletionCounts(record).map((row) => (
                <div
                  key={row.label}
                  className="flex items-center justify-between gap-3 px-4 py-2"
                >
                  <dt className="text-muted-foreground">{row.label}</dt>
                  <dd className="tabular-nums">{row.value}</dd>
                </div>
              ))}
            </dl>
          </section>
        </div>
      }
    />
  )
}

/** One deletion request: its status, what it removed, and why it waits. */
export function PersonDeletionDetail({
  project,
}: {
  project: ProjectResponse
}) {
  const { deletionId } = useParams<{ deletionId: string }>()
  const id = Number(deletionId)
  const valid = Number.isSafeInteger(id) && id > 0
  const record = useQuery({
    ...getAnalyticsPersonDeletionOptions({
      path: { project_id: project.id, deletion_id: id },
    }),
    enabled: valid,
    refetchInterval: (query) =>
      deletionInFlight(query.state.data) ? 3000 : false,
  })
  if (!valid || (record.error && !record.data)) {
    return (
      <ReadFailure
        resource="Deletion request"
        error={
          record.error ?? {
            status: 404,
            detail: `No deletion request ${deletionId}`,
          }
        }
        onRetry={() => void record.refetch()}
        retrying={record.isFetching}
      />
    )
  }
  if (!record.data) {
    return (
      <div className="space-y-4" aria-busy>
        <Skeleton className="h-8 w-64" />
        <Skeleton className="h-20 w-full" />
        <Skeleton className="h-64 w-full" />
      </div>
    )
  }
  return <DeletionRecord record={record.data} />
}
