// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Detail, PageState, Status } from '@temps-sdk/ds'
import { BellOff, SearchX } from 'lucide-react'
import { useState } from 'react'
import { Link, useParams } from 'react-router'
import type { AlertRuleFirePageResponse, AlertRuleResponse } from '@/api/client'
import {
  getAlertRuleOptions,
  listAlertRuleFiresOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { LastFired } from '@/components/error-tracking/LastFired'
import { ShortId } from '@/components/error-tracking/ShortId'
import {
  retentionLine,
  triggerSummary,
  triggerTypeLabel,
} from '@/components/error-tracking/alert-rule-fires'
import { ruleFilterBadges } from '@/components/error-tracking/alert-rule-actions'
import { TimeAgo } from '@/components/utils/TimeAgo'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { usePageTitle } from '@/hooks/usePageTitle'
import { isVerifiedNotFound } from '@/lib/read-failure'

const PAGE_SIZE = 20

/**
 * An alert rule as a record: what it watches, and every time it fired, each
 * linked to the issue it fired for. Editing stays on its own page.
 */
export function AlertRuleDetail({
  projectId,
  projectSlug,
}: {
  projectId: number
  projectSlug: string
}) {
  const { ruleId = '' } = useParams<{ ruleId: string }>()
  const id = Number(ruleId)
  // A link with no rule number in it reads nothing, so it is not found
  // here rather than left loading.
  const validId = /^\d+$/.test(ruleId) && Number.isSafeInteger(id) && id > 0
  const [page, setPage] = useState(1)
  const rule = useQuery({
    ...getAlertRuleOptions({
      path: { project_id: projectId, rule_id: id },
    }),
    enabled: validId,
  })
  const fires = useQuery({
    ...listAlertRuleFiresOptions({
      path: { project_id: projectId, rule_id: id },
      query: { page, page_size: PAGE_SIZE },
    }),
    enabled: validId,
    placeholderData: (previous) => previous,
  })
  usePageTitle(rule.data ? `Alert rule: ${rule.data.name}` : 'Alert rule')
  const rulesHref = `/projects/${projectSlug}/errors/alert-rules`

  if (!validId) {
    return <RuleNotFound title={`No alert rule ${ruleId}`} href={rulesHref} />
  }
  if (rule.isError) {
    if (isVerifiedNotFound(rule.error)) {
      return (
        <RuleNotFound
          title="This alert rule no longer exists"
          href={rulesHref}
        />
      )
    }
    return (
      <ReadFailure
        resource="Alert rule"
        error={rule.error}
        onRetry={() => void rule.refetch()}
        retrying={rule.isFetching}
      />
    )
  }
  if (!rule.data) {
    return (
      <div
        className="space-y-4"
        role="status"
        aria-label="Loading the alert rule"
      >
        <p className="text-sm text-muted-foreground">Loading the alert rule…</p>
        <Skeleton className="h-8 w-64" />
        <Skeleton className="h-20 w-full" />
        <FireRowsSkeleton />
      </div>
    )
  }
  const data = rule.data
  return (
    <Detail
      embedded
      title={data.name}
      verdict={
        <Status
          tone={data.enabled ? 'ok' : 'idle'}
          label={data.enabled ? 'Enabled' : 'Disabled'}
        />
      }
      actions={
        <Button asChild variant="outline" size="sm">
          <Link to={`${rulesHref}/${data.id}/edit`}>Edit rule</Link>
        </Button>
      }
      facts={ruleFacts(data)}
      main={
        <section aria-labelledby="recent-fires" className="space-y-3">
          <h2 id="recent-fires" className="text-base font-semibold">
            Recent fires
          </h2>
          <Fires
            rule={data}
            projectSlug={projectSlug}
            fires={fires.data}
            isPending={fires.isPending}
            error={fires.isError ? fires.error : null}
            onRetry={() => void fires.refetch()}
            retrying={fires.isFetching}
            page={page}
            onPageChange={setPage}
          />
        </section>
      }
    />
  )
}

function ruleFacts(rule: AlertRuleResponse) {
  const filters = [
    rule.environment_filter != null
      ? `environment #${rule.environment_filter}`
      : null,
    rule.error_level_filter,
    ...ruleFilterBadges(rule),
  ].filter(Boolean)
  return [
    { label: 'Trigger', value: triggerTypeLabel(rule.trigger_type) },
    { label: 'Filters', value: filters.length ? filters.join(', ') : 'None' },
    { label: 'Priority', value: rule.notification_priority },
    { label: 'Cooldown', value: `${rule.cooldown_minutes} min` },
    { label: 'Opens issue', value: rule.open_issue ? 'Yes' : 'No' },
    {
      label: 'Last fired',
      // Wraps instead of being cut off on a narrow screen.
      value: (
        <span className="block whitespace-normal">
          <LastFired rule={rule} />
        </span>
      ),
    },
  ]
}

function FireRowsSkeleton() {
  return (
    <div className="space-y-2">
      {['f1', 'f2', 'f3', 'f4', 'f5'].map((key) => (
        <Skeleton key={key} className="h-10 w-full" />
      ))}
    </div>
  )
}

function RuleNotFound({ title, href }: { title: string; href: string }) {
  return (
    <PageState
      variant="empty"
      icon={SearchX}
      title={title}
      action={
        <Button asChild variant="outline">
          <Link to={href}>All rules</Link>
        </Button>
      }
    />
  )
}

export function Fires({
  rule,
  projectSlug,
  fires,
  isPending,
  error,
  onRetry,
  retrying,
  page,
  onPageChange,
}: {
  rule: AlertRuleResponse
  projectSlug: string
  fires: AlertRuleFirePageResponse | undefined
  isPending: boolean
  error: unknown
  onRetry: () => void
  retrying: boolean
  page: number
  onPageChange: (page: number) => void
}) {
  if (error && !fires) {
    return (
      <ReadFailure
        resource="Fires"
        error={error}
        onRetry={onRetry}
        retrying={retrying}
      />
    )
  }
  if (isPending || !fires) return <FireRowsSkeleton />
  // A failed refresh keeps the last rows on screen and says they are stale.
  const stale = Boolean(error) && (
    <ReadFailure
      resource="Fires"
      error={error}
      cached
      onRetry={onRetry}
      retrying={retrying}
    />
  )
  if (fires.total_count === 0) {
    const kept = retentionLine(rule.fire_retention_days)
    return (
      <div className="space-y-3">
        {stale}
        <EmptyState
          size="compact"
          icon={BellOff}
          title="This rule has not fired yet"
          description={`${triggerSummary(rule)}${kept ? ` ${kept}` : ''}`}
        />
      </div>
    )
  }
  const totalPages = Math.max(1, Math.ceil(fires.total_count / PAGE_SIZE))
  return (
    <div className="space-y-3">
      {stale}
      <div className="@container">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Issue</TableHead>
              <TableHead>Fired</TableHead>
              <TableHead className="hidden @xl:table-cell">
                Notification
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {fires.data.map((fire) => (
              <TableRow key={fire.id}>
                <TableCell className="min-w-0">
                  <div className="flex flex-wrap items-center gap-2">
                    {fire.group_short_id && (
                      <ShortId value={fire.group_short_id} />
                    )}
                    <Link
                      className="font-medium hover:underline [overflow-wrap:anywhere]"
                      to={`/projects/${projectSlug}/errors/${fire.group_id}`}
                    >
                      {fire.group_title}
                    </Link>
                  </div>
                  <div className="mt-1 @xl:hidden">
                    <NotificationStatus
                      sent={fire.notification_sent}
                      reason={fire.notification_error}
                    />
                  </div>
                </TableCell>
                <TableCell className="whitespace-nowrap text-sm text-muted-foreground">
                  <TimeAgo date={fire.fired_at} />
                </TableCell>
                <TableCell className="hidden @xl:table-cell">
                  <NotificationStatus
                    sent={fire.notification_sent}
                    reason={fire.notification_error}
                  />
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <ResponsivePagination
        page={page}
        pageSize={PAGE_SIZE}
        total={fires.total_count}
        totalPages={totalPages}
        onPageChange={onPageChange}
        ariaLabel="Fire pages"
      />
    </div>
  )
}

/** Whether the fire's notification was sent, and why not when it was not. */
export function NotificationStatus({
  sent,
  reason,
}: {
  sent: boolean
  reason?: string | null
}) {
  return (
    <div className="space-y-0.5">
      <Status
        variant="dot"
        tone={sent ? 'ok' : 'idle'}
        label={sent ? 'Sent' : 'Not sent'}
      />
      {!sent && reason && (
        <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {reason}
        </p>
      )}
    </div>
  )
}
