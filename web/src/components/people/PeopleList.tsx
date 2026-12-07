// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { Link } from 'react-router'
import { Contact, Search } from 'lucide-react'
import {
  Callout,
  DataTable,
  PageHeader,
  PageState,
  RecordLink,
  ResponsivePagination,
  fmtDateTime,
  fmtNumber,
  fmtRelativeTime,
  useUrlSearchText,
  useUrlState,
  type DataTableColumn,
} from '@temps-sdk/ds'
import { searchAnalyticsPersonsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  PersonSearchField,
  PersonSummary,
  ProjectResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'
import { cookielessFactLine } from '@/lib/visitor-identity'
import { personHref, personName } from './person-timeline'
import { analyticsSettingsHref } from '@/lib/analytics-links'

const FIELDS: { value: PersonSearchField; label: string }[] = [
  { value: 'any', label: 'Any field' },
  { value: 'user_id', label: 'User ID' },
  { value: 'email', label: 'Email' },
  { value: 'name', label: 'Name' },
  { value: 'plan', label: 'Plan' },
  { value: 'customer_ref', label: 'Customer ID' },
]

const PAGE_SIZES = [10, 20, 50, 100]

function positive(value: string | undefined, fallback: number) {
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : fallback
}

function Seen({ at }: { at: string }) {
  return (
    <time dateTime={at} title={fmtDateTime(at)} className="whitespace-nowrap">
      {fmtRelativeTime(at)}
    </time>
  )
}

/** Find a person by email, user id, name, plan or customer id. */
export function PeopleList({ project }: { project: ProjectResponse }) {
  const urlState = useUrlState<'q' | 'field' | 'page' | 'size'>()
  const { state, patch } = urlState
  const [text, setText, committed] = useUrlSearchText('q', {
    resetKeys: ['page'],
    urlState,
  })
  const q = committed.trim()
  const field = (FIELDS.find((f) => f.value === state.field)?.value ??
    'any') as PersonSearchField
  const page = positive(state.page, 1)
  const requested = positive(state.size, 20)
  const pageSize = PAGE_SIZES.includes(requested) ? requested : 20
  const { cookieless } = useInsightsCapabilities(project.id)
  const search = useQuery({
    ...searchAnalyticsPersonsOptions({
      path: { project_id: project.id },
      query: { q, field, page, page_size: pageSize },
    }),
    enabled: q.length >= 1 && q.length <= 256,
    placeholderData: keepPreviousData,
  })
  const base = `/projects/${project.slug}/analytics/people`

  const columns: DataTableColumn<PersonSummary>[] = [
    {
      key: 'person',
      header: 'Person',
      render: (person) => (
        <div className="min-w-0">
          <RecordLink
            to={personHref(person, project.slug)}
            aria-label={`View ${personName(person)}`}
          >
            <span className="block max-w-64 truncate [overflow-wrap:anywhere]">
              {personName(person)}
            </span>
          </RecordLink>
          {/* What the hidden columns say, under the name when narrow. */}
          <p className="text-xs text-muted-foreground @2xl:hidden">
            {[person.plan, `seen ${fmtRelativeTime(person.last_seen)}`]
              .filter(Boolean)
              .join(' · ')}
          </p>
        </div>
      ),
    },
    {
      key: 'email',
      header: 'Email',
      className: 'hidden @xl:table-cell',
      render: (person) => (
        <span className="block max-w-56 truncate">{person.email || '—'}</span>
      ),
    },
    {
      key: 'plan',
      header: 'Plan',
      className: 'hidden @2xl:table-cell',
      render: (person) => person.plan || '—',
    },
    {
      key: 'devices',
      header: 'Devices',
      className: 'hidden @lg:table-cell',
      render: (person) => fmtNumber(person.visitor_count),
    },
    {
      key: 'first_seen',
      header: 'First seen',
      className: 'hidden @3xl:table-cell',
      render: (person) => <Seen at={person.first_seen} />,
    },
    {
      key: 'last_seen',
      header: 'Last seen',
      className: 'hidden @2xl:table-cell',
      render: (person) => <Seen at={person.last_seen} />,
    },
  ]

  const data = search.data
  let body
  if (!q) {
    body = (
      <PageState
        size="compact"
        variant="empty"
        icon={Search}
        title="Find a person"
        description="Search by email, user ID, name, plan or customer ID."
        action={
          <Button variant="outline" asChild>
            <Link to={analyticsSettingsHref(project.slug, 'identify-users')}>
              Identify users
            </Link>
          </Button>
        }
      />
    )
  } else if (search.error && !data) {
    body = (
      <ReadFailure
        resource="People"
        error={search.error}
        onRetry={() => void search.refetch()}
        retrying={search.isFetching}
      />
    )
  } else if (data && data.persons.length === 0) {
    body = (
      <PageState
        size="compact"
        variant="empty"
        icon={Contact}
        title={`No one matches ‘${q}’`}
        description="Try another field, or an exact email or user ID."
        action={
          <Button variant="outline" onClick={() => setText('')}>
            Clear search
          </Button>
        }
      />
    )
  } else {
    body = (
      <DataTable
        aria-label="People"
        columns={columns}
        rows={data?.persons ?? []}
        rowKey={(person) => person.user_id ?? `visitor-${person.visitor_id}`}
        isLoading={search.isLoading}
      />
    )
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        headingLevel="h2"
        title="People"
        description={
          data && q ? `${fmtNumber(data.total)} matching` : undefined
        }
        actions={
          <Button variant="outline" size="sm" asChild>
            <Link to={`${base}/deletions`}>Deletion requests</Link>
          </Button>
        }
      />
      {cookieless ? (
        <p className="text-sm text-muted-foreground">
          {cookielessFactLine('people')}
        </p>
      ) : null}
      <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap">
        <Input
          type="search"
          aria-label="Search people"
          placeholder="Full email, user ID or name"
          value={text}
          onChange={(event) => setText(event.target.value)}
          maxLength={256}
          className="w-full sm:w-[320px]"
        />
        <Select
          value={field}
          onValueChange={(value) =>
            patch({
              field: value === 'any' ? undefined : value,
              page: undefined,
            })
          }
        >
          <SelectTrigger
            aria-label="Search field"
            className="w-full sm:w-[180px]"
          >
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {FIELDS.map((f) => (
              <SelectItem key={f.value} value={f.value}>
                {f.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {data?.truncated ? (
        <Callout tone="warning">
          More than 5,000 visitors matched. Showing the most recently seen.
          Search an exact email, user ID or customer ID to reach the rest.
        </Callout>
      ) : null}
      {search.error && data ? (
        <ReadFailure
          resource="People"
          error={search.error}
          cached
          onRetry={() => void search.refetch()}
          retrying={search.isFetching}
        />
      ) : null}
      <div className="@container">{body}</div>
      {q && data && data.total > 0 ? (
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
          ariaLabel="People pagination"
          pageSizeAriaLabel="People per page"
        />
      ) : null}
    </div>
  )
}
