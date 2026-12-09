// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { Bot } from 'lucide-react'
import { useState } from 'react'
import {
  Callout,
  DataTable,
  type DataTableColumn,
  PageHeader,
  RecordLink,
  useUrlState,
} from '@temps-sdk/ds'
import { listAiCostByCustomerOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  AiCostByCustomerResponse,
  CustomerAiCost,
  PersonSummary,
  ProjectResponse,
} from '@/api/client/types.gen'
import { InsightUnavailable } from '@/components/insights/InsightUnavailable'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'
import { personHref } from '@/components/people/person-timeline'
import { Card, CardContent } from '@/components/ui/card'
import { CopyButton } from '@/components/ui/copy-button'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { SegmentedControl } from '@/components/ui/segmented-control'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { fmtMajorMoney, fmtMinorMoney, fmtRatio } from '@/lib/insights-format'
import { lastDays } from '@/components/errors/report-windows'

const WINDOWS = [
  { value: '30', label: '30d' },
  { value: '7', label: '7d' },
  { value: '90', label: '90d' },
] as const

const USER_TAG = 'x-tags: user:<user id>'
const EXAMPLE =
  'Tag each request with x-tags: user:<user id> to see cost per person, per plan and per paying customer.'
const ALL_PLANS = '__all__'

const usd = (amount: number) => fmtMajorMoney(amount, 'USD')

function Tile({ label, value }: { label: string; value: string }) {
  return (
    <Card>
      <CardContent className="space-y-1 p-4">
        <p className="text-xs text-muted-foreground">{label}</p>
        <p className="text-xl font-semibold tabular-nums">{value}</p>
      </CardContent>
    </Card>
  )
}

function customerColumns(
  projectSlug: string
): DataTableColumn<CustomerAiCost>[] {
  return [
    {
      key: 'person',
      header: 'Person',
      render: (c) => (
        <div className="min-w-0">
          <RecordLink
            to={personHref(
              { user_id: c.user_id } as PersonSummary,
              projectSlug
            )}
          >
            <span className="[overflow-wrap:anywhere]">{c.user_id}</span>
          </RecordLink>
          <p className="text-xs text-muted-foreground @lg:hidden">
            {c.plan ?? 'No plan'}
          </p>
        </div>
      ),
    },
    {
      key: 'plan',
      header: 'Plan',
      className: 'hidden @lg:table-cell',
      render: (c) => c.plan ?? '—',
    },
    {
      key: 'requests',
      header: 'Requests',
      className: 'hidden @xl:table-cell',
      render: (c) => (
        <span
          title={
            c.requests_without_price
              ? `${c.requests_without_price} without a known price`
              : undefined
          }
        >
          {c.requests.toLocaleString('en-US')}
        </span>
      ),
    },
    {
      key: 'cost',
      header: 'Cost',
      render: (c) => <span className="tabular-nums">{usd(c.cost_usd)}</span>,
    },
    {
      key: 'mrr',
      header: 'MRR',
      className: 'hidden @lg:table-cell',
      render: (c) =>
        c.mrr.length === 0
          ? '—'
          : c.mrr
              .map((m) => fmtMinorMoney(m.amount_minor, m.currency))
              .join(', '),
    },
    {
      key: 'share',
      header: 'Share of MRR',
      render: (c) => fmtRatio(c.cost_share_of_mrr),
    },
  ]
}

export function AiCostReport({
  project,
  data,
  page,
  pageSize,
  onPage,
}: {
  project: ProjectResponse
  data: AiCostByCustomerResponse
  page: number
  pageSize: number
  onPage: (page: number, pageSize: number) => void
}) {
  const nothingAttributed =
    data.attributed_cost_usd === 0 && data.unattributed_cost_usd > 0
  return (
    <div className="space-y-6">
      <div className="grid grid-cols-2 gap-4 md:grid-cols-4">
        <Tile label="Attributed cost" value={usd(data.attributed_cost_usd)} />
        <Tile
          label="Unattributed cost"
          value={usd(data.unattributed_cost_usd)}
        />
        <Tile
          label="Paying customers' cost"
          value={usd(data.paying_customers_cost_usd)}
        />
        <Tile
          label="Cost per paying customer"
          value={
            data.cost_per_paying_customer_usd == null
              ? '—'
              : usd(data.cost_per_paying_customer_usd)
          }
        />
      </div>
      {nothingAttributed ? (
        <Callout tone="info">
          <span className="flex flex-wrap items-center gap-2">
            Requests carry no user tag, so {usd(data.unattributed_cost_usd)} is
            unattributed.
            <code className="rounded bg-muted px-1 font-mono text-xs">
              {USER_TAG}
            </code>
            <CopyButton value={USER_TAG} minimal label="Copy tag" />
          </span>
        </Callout>
      ) : null}
      {data.plans.length > 0 ? (
        <section className="space-y-2" aria-label="Cost by plan">
          <h3 className="text-sm font-semibold">Plans</h3>
          <div className="@container">
            <DataTable
              aria-label="Cost by plan"
              columns={[
                {
                  key: 'plan',
                  header: 'Plan',
                  render: (p) => p.plan ?? 'No plan',
                },
                {
                  key: 'customers',
                  header: 'Customers',
                  render: (p) => p.customers.toLocaleString('en-US'),
                },
                { key: 'cost', header: 'Cost', render: (p) => usd(p.cost_usd) },
                {
                  key: 'per',
                  header: 'Cost per customer',
                  render: (p) => usd(p.cost_per_customer_usd),
                },
              ]}
              rows={data.plans}
              rowKey={(p) => p.plan ?? ''}
            />
          </div>
        </section>
      ) : null}
      <section className="space-y-2" aria-label="Cost by customer">
        <h3 className="text-sm font-semibold">Customers</h3>
        {data.customers.length === 0 ? (
          <p className="text-sm text-muted-foreground">{data.attribution}</p>
        ) : (
          <div className="@container space-y-3">
            <DataTable
              aria-label="Cost by customer"
              columns={customerColumns(project.slug)}
              rows={data.customers}
              rowKey={(c) => c.user_id}
            />
            <ResponsivePagination
              page={page}
              total={data.total}
              totalPages={Math.max(1, data.total_pages)}
              pageSize={pageSize}
              onPageChange={(next) => onPage(next, pageSize)}
              onPageSizeChange={(size) => onPage(1, size)}
            />
          </div>
        )}
      </section>
      {data.not_included.length > 0 ? (
        <ul className="list-disc space-y-1 pl-5 text-xs text-muted-foreground">
          {data.not_included.map((line) => (
            <li key={line}>{line}</li>
          ))}
        </ul>
      ) : null}
    </div>
  )
}

/** `analytics/insights/ai-cost` */
export function AiCost({
  project,
  now,
}: {
  project: ProjectResponse
  now?: number
}) {
  const { state, patch } = useUrlState<'days' | 'plan' | 'page' | 'size'>()
  const days = WINDOWS.find((w) => w.value === state.days)?.value ?? '30'
  const page = Math.max(1, Number(state.page) || 1)
  const pageSize = [10, 20, 50, 100].includes(Number(state.size))
    ? Number(state.size)
    : 20
  const { capability, query: caps } = useInsightsCapabilities(project.id)
  const feature = capability('ai_cost_per_customer')
  const blocked = feature ? !feature.ready : false
  const [clock] = useState(() => now ?? Date.now())
  const range = lastDays(Number(days), clock)
  const report = useQuery({
    ...listAiCostByCustomerOptions({
      path: { project_id: project.id },
      query: {
        ...range,
        plan: state.plan || undefined,
        page,
        page_size: pageSize,
      },
    }),
    enabled: !caps.isPending && !blocked,
    placeholderData: keepPreviousData,
  })

  let body
  if (blocked) {
    body = (
      <InsightUnavailable
        feature="ai_cost_per_customer"
        projectSlug={project.slug}
        title="What does AI cost per customer?"
        icon={Bot}
        reason={feature?.reason ?? null}
        supported={feature?.supported ?? true}
        example={EXAMPLE}
      />
    )
  } else if (report.error) {
    body = (
      <ReadFailure
        resource="AI cost"
        error={report.error}
        onRetry={() => void report.refetch()}
        retrying={report.isFetching}
      />
    )
  } else if (!report.data) {
    body = (
      <div className="space-y-4" aria-busy>
        <div className="grid grid-cols-2 gap-4 md:grid-cols-4">
          {['a', 'b', 'c', 'd'].map((key) => (
            <Skeleton key={key} className="h-20" />
          ))}
        </div>
        <Skeleton className="h-48 w-full" />
      </div>
    )
  } else {
    body = (
      <AiCostReport
        project={project}
        data={report.data}
        page={page}
        pageSize={pageSize}
        onPage={(next, size) =>
          patch({ page: String(next), size: String(size) })
        }
      />
    )
  }

  const plans = report.data?.plans ?? []
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader headingLevel="h2" title="AI cost per customer" />
      {blocked ? null : (
        <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
          <SegmentedControl
            label="Window"
            value={days}
            onValueChange={(value) => patch({ days: value, page: undefined })}
            options={WINDOWS}
          />
          <Select
            value={state.plan || ALL_PLANS}
            onValueChange={(value) =>
              patch({
                plan: value === ALL_PLANS ? undefined : value,
                page: undefined,
              })
            }
          >
            <SelectTrigger className="w-full sm:w-[180px]" aria-label="Plan">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value={ALL_PLANS}>All plans</SelectItem>
              {plans
                .filter((p) => p.plan)
                .map((p) => (
                  <SelectItem key={p.plan} value={p.plan ?? ''}>
                    {p.plan}
                  </SelectItem>
                ))}
            </SelectContent>
          </Select>
        </div>
      )}
      {body}
    </div>
  )
}
